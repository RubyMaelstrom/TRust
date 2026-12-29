//! Native Canvas 2D backing storage, owned by the canonical DOM.
//!
//! HTML canvas / pixel manipulation / drawing state (local WHATWG snapshot
//! e5071a20, 2026-09-06). Pixel loops stay native: ImageData is never expanded
//! into a JS array or JSON. Presentation encodes at most once per changed bitmap,
//! lazily, through the same image pipeline as other replaced content.

mod bitmap;
mod brush;
mod composite;
mod effects;
mod encode;
pub(crate) use encode::png8;
mod raster;
pub(crate) use bitmap::{Bitmap, Format};
use std::sync::Arc;

use resvg::tiny_skia as sk;
use vello_cpu::color::{ColorSpaceTag, DynamicColor};
use vello_cpu::kurbo::{
    Affine, Arc as EllipseArc, BezPath, ParamCurveNearest, PathEl, Point, Rect, Shape,
};

const MAX_BITMAP_BYTES: usize = 256 * 1024 * 1024;

/// Canvas-neutral gradient data. The API keeps the live JS object; a paint
/// operation snapshots its stops into native memory. Saving native state shares
/// this immutable snapshot instead of duplicating stop arrays.
pub(crate) struct Gradient {
    kind: u8,
    coordinates: [f64; 6],
    stops: Vec<[f32; 5]>,
}

impl Gradient {
    pub fn convert_to(&mut self, canvas: &Canvas) {
        for stop in &mut self.stops {
            let [offset, r, g, b, a] = *stop;
            let [r, g, b, a] = canvas.paint_color([r, g, b, a]);
            *stop = [offset, r, g, b, a];
        }
    }
    fn vello_paint(&self) -> vello_common::paint::PaintType {
        use vello_cpu::color::{AlphaColor, Srgb};
        use vello_cpu::peniko::{ColorStop, Gradient as PaintGradient, InterpolationAlphaSpace};
        let c = self.coordinates;
        if self.stops.is_empty()
            || (self.kind == 0 && c[0] == c[2] && c[1] == c[3])
            || (self.kind == 1
                && ((c[0] == c[3] && c[1] == c[4] && c[2] == c[5]) || (c[2] == 0. && c[5] == 0.)))
        {
            return AlphaColor::<Srgb>::new([0.; 4]).into();
        }
        let mut stops: Vec<_> = self
            .stops
            .iter()
            .map(|s| ColorStop {
                offset: s[0],
                color: DynamicColor::from_alpha_color(AlphaColor::<Srgb>::new([
                    s[1], s[2], s[3], s[4],
                ])),
            })
            .collect();
        if stops.len() == 1 {
            let color = stops[0].color;
            stops = vec![
                ColorStop { offset: 0., color },
                ColorStop { offset: 1., color },
            ];
        }
        let mut gradient = match self.kind {
            0 => PaintGradient::new_linear((c[0], c[1]), (c[2], c[3])),
            1 => PaintGradient::new_two_point_radial(
                (c[0], c[1]),
                c[2] as f32,
                (c[3], c[4]),
                c[5] as f32,
            ),
            // Rotate a full sweep via its paint transform. Extending the
            // angular interval past 2pi makes Vello pad, not wrap, its seam.
            _ => PaintGradient::new_sweep((c[1], c[2]), 0., std::f32::consts::TAU),
        }
        .with_stops(stops.as_slice());
        gradient.interpolation_alpha_space = InterpolationAlphaSpace::Unpremultiplied;
        gradient.into()
    }

    fn vello_transform(&self) -> Affine {
        let c = self.coordinates;
        if self.kind == 2 {
            Affine::translate((c[1], c[2]))
                * Affine::rotate(c[0])
                * Affine::translate((-c[1], -c[2]))
        } else {
            Affine::IDENTITY
        }
    }

    pub fn from_numbers(numbers: &[f64]) -> Option<Self> {
        if numbers.len() < 7
            || !(numbers.len() - 7).is_multiple_of(5)
            || numbers.iter().any(|n| !n.is_finite())
        {
            return None;
        }
        let kind = numbers[0] as u8;
        if kind > 2 {
            return None;
        }
        let mut coordinates = [0.; 6];
        coordinates.copy_from_slice(&numbers[1..7]);
        let mut stops: Vec<[f32; 5]> = numbers[7..]
            .as_chunks::<5>()
            .0
            .iter()
            .map(|s| {
                [
                    s[0] as f32,
                    s[1] as f32,
                    s[2] as f32,
                    s[3] as f32,
                    s[4] as f32,
                ]
            })
            .collect();
        // Stable order is required for coincident color stops.
        stops.sort_by(|a, b| a[0].total_cmp(&b[0]));
        Some(Self {
            kind,
            coordinates,
            stops,
        })
    }

    fn shader(&self, transform: Affine, alpha: f32) -> sk::Shader<'static> {
        let c = self.coordinates;
        let transparent = sk::Shader::SolidColor(sk::Color::TRANSPARENT);
        // HTML #dom-context-2d-createLinearGradient / -createRadialGradient.
        // Skia's degenerate pad fallback differs, so handle these before it.
        if self.stops.is_empty()
            || (self.kind == 0 && c[0] == c[2] && c[1] == c[3])
            || (self.kind == 1
                && ((c[0] == c[3] && c[1] == c[4] && c[2] == c[5]) || (c[2] == 0. && c[5] == 0.)))
        {
            return transparent;
        }
        let mut stops: Vec<_> = self
            .stops
            .iter()
            .map(|s| {
                sk::GradientStop::new(
                    s[0],
                    sk::Color::from_rgba(s[1], s[2], s[3], s[4] * alpha)
                        .unwrap_or(sk::Color::TRANSPARENT),
                )
            })
            .collect();
        if stops.len() == 1 {
            // A solid shader would incorrectly fill OUTSIDE a radial cone.
            let color = &self.stops[0];
            let color = sk::Color::from_rgba(color[1], color[2], color[3], color[4] * alpha)
                .unwrap_or(sk::Color::TRANSPARENT);
            stops = vec![
                sk::GradientStop::new(0., color),
                sk::GradientStop::new(1., color),
            ];
        }
        let point = |x: f64, y: f64| sk::Point::from_xy(x as f32, y as f32);
        let shader = match self.kind {
            0 => sk::LinearGradient::new(
                point(c[0], c[1]),
                point(c[2], c[3]),
                stops,
                sk::SpreadMode::Pad,
                sk_transform(transform),
            ),
            1 => sk::RadialGradient::new(
                point(c[0], c[1]),
                c[2] as f32,
                point(c[3], c[4]),
                c[5] as f32,
                stops,
                sk::SpreadMode::Pad,
                sk_transform(transform),
            ),
            _ => {
                // HTML conic starts at +x, clockwise, and accepts radians.
                // Rotate the full-turn shader, not its clamped color interval.
                let rotation = Affine::translate((c[1], c[2]))
                    * Affine::rotate(c[0].rem_euclid(std::f64::consts::TAU))
                    * Affine::translate((-c[1], -c[2]));
                sk::SweepGradient::new(
                    point(c[1], c[2]),
                    0.,
                    360.,
                    stops,
                    sk::SpreadMode::Pad,
                    sk_transform(transform * rotation),
                )
            }
        };
        shader.unwrap_or(transparent)
    }
}

/// HTML #canvaspattern: a snapshot of the image (so later changes to the
/// source do not affect it), its repetition behavior and its transformation
/// matrix. Contexts painting with the pattern share it; `setTransform()`
/// therefore affects every later paint, as it does through the JS object.
pub(crate) struct Pattern {
    image: Bitmap,
    repeat_x: bool,
    repeat_y: bool,
    pub origin_clean: bool,
    matrix: std::sync::Mutex<Affine>,
    vello: std::sync::OnceLock<Option<Arc<vello_common::pixmap::Pixmap>>>,
}

impl Pattern {
    pub fn new(image: Bitmap, repetition: &str, origin_clean: bool) -> Option<Self> {
        let (repeat_x, repeat_y) = match repetition {
            "repeat" => (true, true),
            "repeat-x" => (true, false),
            "repeat-y" => (false, true),
            "no-repeat" => (false, false),
            _ => return None,
        };
        Some(Self {
            image,
            repeat_x,
            repeat_y,
            origin_clean,
            matrix: std::sync::Mutex::new(Affine::IDENTITY),
            vello: std::sync::OnceLock::new(),
        })
    }

    pub fn set_matrix(&self, matrix: Affine) {
        *self.matrix.lock().unwrap_or_else(|e| e.into_inner()) = matrix;
    }

    fn matrix(&self) -> Affine {
        *self.matrix.lock().unwrap_or_else(|e| e.into_inner())
    }

    pub fn retained_bytes(&self) -> usize {
        self.image.data().len()
    }

    /// The pattern's mapping to device space under `ctm`, or None when it is
    /// singular: such a pattern renders transparent black.
    fn device(&self, ctm: Affine) -> Option<Affine> {
        let device = ctm * self.matrix();
        (device.determinant() != 0. && device.as_coeffs().iter().all(|n| n.is_finite()))
            .then_some(device)
    }

    /// Filtering wraps to the image's dimensions whatever the repetition.
    fn shader(&self, to_device: Affine, alpha: f32, quality: sk::FilterQuality) -> sk::Shader<'_> {
        let Some(source) = self.image.pixmap() else {
            return sk::Shader::SolidColor(sk::Color::TRANSPARENT);
        };
        sk::Pattern::new(
            source.as_ref(),
            sk::SpreadMode::Repeat,
            quality,
            alpha,
            sk_transform(to_device * self.matrix()),
        )
    }

    /// "Replace any part of the image outside the area in which the pattern
    /// is to be rendered with transparent black": the device coverage of the
    /// image's copies along the axes it does not repeat, or None when it
    /// repeats in both directions.
    fn domain(&self, device: Affine, width: u32, height: u32) -> Option<sk::Mask> {
        if self.repeat_x && self.repeat_y {
            return None;
        }
        let mut mask = sk::Mask::new(width.max(1), height.max(1))?;
        let bounds = device
            .inverse()
            .transform_rect_bbox(Rect::new(0., 0., f64::from(width), f64::from(height)))
            .inflate(1., 1.);
        let (w, h) = (
            f64::from(self.image.width()),
            f64::from(self.image.height()),
        );
        let x = if self.repeat_x {
            (bounds.x0, bounds.x1)
        } else {
            (0., w)
        };
        let y = if self.repeat_y {
            (bounds.y0, bounds.y1)
        } else {
            (0., h)
        };
        if x.0 < x.1 && y.0 < y.1 {
            let area = device * Rect::new(x.0, y.0, x.1, y.1).to_path(0.1);
            if let Some(path) = sk_path(&area) {
                mask.fill_path(
                    &path,
                    sk::FillRule::Winding,
                    true,
                    sk::Transform::identity(),
                );
            }
        }
        Some(mask)
    }

    fn vello_paint(
        &self,
        quality: vello_cpu::peniko::ImageQuality,
    ) -> Option<vello_common::paint::PaintType> {
        use vello_common::paint::{Image, ImageSource};
        use vello_cpu::peniko::{Extend, ImageSampler};
        let pixmap = self
            .vello
            .get_or_init(|| {
                let width = u16::try_from(self.image.width()).ok()?;
                let height = u16::try_from(self.image.height()).ok()?;
                Some(Arc::new(vello_common::pixmap::Pixmap::from_parts(
                    self.image.pixmap()?.data().to_vec(),
                    width,
                    height,
                    vello_common::pixmap::PixelMetadata::new(
                        vello_cpu::peniko::ImageAlphaType::AlphaPremultiplied,
                        true,
                    ),
                )))
            })
            .clone()?;
        Some(
            Image {
                image: ImageSource::Pixmap(pixmap),
                sampler: ImageSampler {
                    x_extend: Extend::Repeat,
                    y_extend: Extend::Repeat,
                    quality,
                    alpha: 1.,
                },
            }
            .into(),
        )
    }
}

/// Multiply `mask` into `into` (coverage intersection).
fn intersect_mask(into: &mut sk::Mask, mask: &sk::Mask) {
    for (out, other) in into.data_mut().iter_mut().zip(mask.data()) {
        *out = ((u32::from(*out) * u32::from(*other) + 127) / 255) as u8;
    }
}

/// Multiply `mask` into a premultiplied pixmap of the same size.
fn apply_mask(pixmap: &mut sk::Pixmap, mask: &sk::Mask) {
    for (pixel, coverage) in pixmap
        .data_mut()
        .as_chunks_mut::<4>()
        .0
        .iter_mut()
        .zip(mask.data())
    {
        for channel in pixel {
            *channel = ((u32::from(*channel) * u32::from(*coverage) + 127) / 255) as u8;
        }
    }
}

/// HTML #trace-a-path first prunes zero-length line segments, then
/// removes point-only subpaths. A curve returning to its start can
/// still enclose area, so every control point has to coincide too.
/// Compact the trace copy, leaving the author's current path untouched.
fn prune_empty_segments(path: &mut BezPath) {
    let elements = path.elements_mut();
    let mut written = 0;
    let mut start = Point::ZERO;
    let mut current = start;
    let mut pending = false;
    let mut drew = false;
    for index in 0..elements.len() {
        let element = elements[index];
        let end = match element {
            PathEl::MoveTo(p) => {
                start = p;
                current = p;
                pending = true;
                drew = false;
                continue;
            }
            PathEl::LineTo(p) if current == p => continue,
            PathEl::QuadTo(a, p) if current == p && current == a => continue,
            PathEl::CurveTo(a, b, p) if current == p && current == a && current == b => continue,
            PathEl::LineTo(p) | PathEl::QuadTo(_, p) | PathEl::CurveTo(_, _, p) => p,
            PathEl::ClosePath if !drew => continue,
            PathEl::ClosePath => start,
        };
        if pending {
            elements[written] = PathEl::MoveTo(start);
            written += 1;
            pending = false;
        }
        drew = !matches!(element, PathEl::ClosePath);
        elements[written] = element;
        written += 1;
        current = end;
    }
    path.truncate(written);
}

/// A copy of `path` with every subpath closed, as the fill rules require.
fn closed_path(path: &BezPath) -> BezPath {
    let mut closed = BezPath::new();
    let mut open = false;
    for element in path.elements() {
        match element {
            PathEl::MoveTo(_) if open => {
                closed.close_path();
                closed.push(*element);
            }
            PathEl::MoveTo(_) => {
                open = true;
                closed.push(*element);
            }
            PathEl::ClosePath => {
                open = false;
                closed.close_path();
            }
            _ => closed.push(*element),
        }
    }
    if open {
        closed.close_path();
    }
    closed
}

/// HTML #is-point-in-path: inside under the fill rule, or on the path itself.
fn path_contains(path: &BezPath, point: Point, evenodd: bool) -> bool {
    let mut closed = closed_path(path);
    // A finite scale can overflow an endpoint when applied to a finite
    // coordinate. Keep those edges on their respective sides of the
    // query and leave headroom for the winding calculation's products.
    if !closed.is_finite() {
        if closed.is_nan() {
            return false;
        }
        let limit = f64::MAX.sqrt() / 4.;
        let finite = |p: &mut Point| {
            p.x = p.x.clamp(-limit, limit);
            p.y = p.y.clamp(-limit, limit);
        };
        for el in closed.elements_mut() {
            match el {
                PathEl::MoveTo(p) | PathEl::LineTo(p) => finite(p),
                PathEl::QuadTo(a, p) => {
                    finite(a);
                    finite(p);
                }
                PathEl::CurveTo(a, b, p) => {
                    finite(a);
                    finite(b);
                    finite(p);
                }
                PathEl::ClosePath => {}
            }
        }
    }
    prune_empty_segments(&mut closed);
    let winding = closed.winding(point);
    let inside = if evenodd {
        winding % 2 != 0
    } else {
        winding != 0
    };
    inside
        || closed
            .segments()
            .any(|segment| segment.nearest(point, 1e-9).distance_sq <= 1e-12)
}

fn bez_from_sk(path: &sk::Path) -> BezPath {
    let mut out = BezPath::new();
    let p = |point: sk::Point| Point::new(f64::from(point.x), f64::from(point.y));
    for segment in path.segments() {
        match segment {
            sk::PathSegment::MoveTo(a) => out.move_to(p(a)),
            sk::PathSegment::LineTo(a) => out.line_to(p(a)),
            sk::PathSegment::QuadTo(a, b) => out.quad_to(p(a), p(b)),
            sk::PathSegment::CubicTo(a, b, c) => out.curve_to(p(a), p(b), p(c)),
            sk::PathSegment::Close => out.close_path(),
        }
    }
    out
}

#[derive(Clone)]
pub(crate) struct State {
    pub transform: Affine,
    pub fill: [f32; 4],
    pub stroke_color: [f32; 4],
    pub fill_text: String,
    pub stroke_text: String,
    pub gradients: [Option<Arc<Gradient>>; 2],
    pub patterns: [Option<Arc<Pattern>>; 2],
    pub text: crate::canvas_text::TextState,
    pub shadow: crate::canvas_shadow::Shadow,
    pub alpha: f32,
    pub composite: String,
    // HTML #canvaspathdrawingstyles uses unrestricted doubles. Keep the
    // original values for IDL and vector operations alongside the f32
    // raster stroke so drawing never has to clone its dash buffer.
    pub stroke: sk::Stroke,
    line_width: f64,
    miter_limit: f64,
    pub dash: Vec<f64>,
    pub dash_offset: f64,
    pub smoothing: bool,
    /// ImageSmoothingQuality: 0 low, 1 medium, 2 high.
    pub smoothing_quality: u8,
    pub clip: Option<Arc<sk::Mask>>,
    /// HTML #concept-canvas-current-filter; None is "none".
    pub filter: Option<Arc<crate::canvas_filter::Filter>>,
}

impl State {
    pub fn line_width(&self) -> f64 {
        self.line_width
    }

    pub fn miter_limit(&self) -> f64 {
        self.miter_limit
    }

    pub fn set_line_width(&mut self, width: f64) {
        if width.is_finite() && width > 0. {
            self.line_width = width;
            self.stroke.width = (width as f32).clamp(f32::MIN_POSITIVE, f32::MAX);
        }
    }

    pub fn set_miter_limit(&mut self, limit: f64) {
        if limit.is_finite() && limit > 0. {
            self.miter_limit = limit;
            self.stroke.miter_limit = (limit as f32).clamp(f32::MIN_POSITIVE, f32::MAX);
        }
    }

    /// HTML #image-smoothing: nearest-neighbor when smoothing is disabled;
    /// otherwise imageSmoothingQuality guides the filter.
    pub fn filter_quality(&self) -> sk::FilterQuality {
        match (self.smoothing, self.smoothing_quality) {
            (false, _) => sk::FilterQuality::Nearest,
            (true, 0) => sk::FilterQuality::Bilinear,
            (true, _) => sk::FilterQuality::Bicubic,
        }
    }

    fn vello_quality(&self) -> vello_cpu::peniko::ImageQuality {
        use vello_cpu::peniko::ImageQuality;
        match (self.smoothing, self.smoothing_quality) {
            (false, _) => ImageQuality::Low,
            (true, 0) => ImageQuality::Medium,
            (true, _) => ImageQuality::High,
        }
    }
}

impl Default for State {
    fn default() -> Self {
        Self {
            transform: Affine::IDENTITY,
            fill: [0., 0., 0., 1.],
            stroke_color: [0., 0., 0., 1.],
            fill_text: "#000000".into(),
            stroke_text: "#000000".into(),
            gradients: [None, None],
            patterns: [None, None],
            text: crate::canvas_text::TextState::default(),
            shadow: crate::canvas_shadow::Shadow::default(),
            alpha: 1.,
            composite: "source-over".into(),
            // HTML #dom-context-2d-miterlimit specifies 10. tiny-skia's
            // default of 4 would bevel even moderately acute corners.
            stroke: sk::Stroke {
                miter_limit: 10.,
                ..Default::default()
            },
            line_width: 1.,
            miter_limit: 10.,
            dash: Vec::new(),
            dash_offset: 0.,
            smoothing: true,
            smoothing_quality: 0,
            clip: None,
            filter: None,
        }
    }
}

/// How a canvas element's natural dimensions are determined (HTML
/// #the-canvas-element, #concept-canvas-context-mode).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(crate) enum Sizing {
    /// None, 2d, webgl: the width and height content attributes.
    #[default]
    Attributes,
    /// placeholder: the bitmap last committed by its OffscreenCanvas.
    Placeholder,
    /// bitmaprenderer, bitmap mode blank: a transparent bitmap that follows
    /// the content attributes.
    Blank,
    /// bitmaprenderer, bitmap mode valid: the transferred ImageBitmap's data.
    Valid,
}

pub(crate) struct Canvas {
    pub width: u32,
    pub height: u32,
    pub alpha: bool,
    pub origin_clean: bool,
    pub webgl: bool,
    pub sizing: Sizing,
    /// HTML #offscreencanvas-placeholder: the committed-frame mailbox of the
    /// OffscreenCanvas this element is a placeholder for.
    pub placeholder: Option<Arc<crate::canvas_offscreen::Placeholder>>,
    /// The context lost steps have fired `contextlost` for the current loss.
    pub lost_notified: bool,
    /// The current filter with its references resolved for the drawing
    /// operation in progress (HTML #drawing-model step 4); set by the host.
    pub filter_chain: Option<crate::canvas_filter::Chain>,
    /// Captured at Realm bootstrap, independent of author-controlled <base>.
    pub document_origin: String,
    pub state: State,
    stack: Vec<State>,
    path: BezPath,
    current: Option<Point>,
    start: Option<Point>,
    pub format: Format,
    bitmap: Option<Bitmap>,
    presentation: Option<crate::render::CanvasImage>,
    webgl_front: Option<crate::render::CanvasImage>,
    image_handle: crate::render::ImageHandle,
    bitmap_revision: u64,
    /// Only presentation is deferred. Script reads the current bitmap.
    outside_view: bool,
    paint_pending: bool,
    pub generation: u64,
}

impl Canvas {
    pub(crate) fn defer_offscreen_paint(&mut self) -> bool {
        self.paint_pending = self.outside_view;
        self.outside_view
    }

    /// Request one catch-up paint even if drawing stopped while offscreen.
    pub(crate) fn set_outside_view(&mut self, outside: bool) -> bool {
        self.outside_view = outside;
        !outside && std::mem::take(&mut self.paint_pending)
    }

    pub fn new(width: u32, height: u32, alpha: bool) -> Option<Self> {
        let mut out = Self {
            width,
            height,
            alpha,
            origin_clean: true,
            webgl: false,
            sizing: Sizing::Attributes,
            placeholder: None,
            lost_notified: false,
            filter_chain: None,
            document_origin: String::new(),
            state: State::default(),
            stack: Vec::new(),
            path: BezPath::new(),
            current: None,
            start: None,
            format: Format::default(),
            bitmap: None,
            presentation: None,
            webgl_front: None,
            image_handle: crate::render::ImageHandle::for_canvas(),
            bitmap_revision: 0,
            outside_view: false,
            paint_pending: false,
            generation: 0,
        };
        out.resize(width, height)?;
        Some(out)
    }

    pub fn resize(&mut self, width: u32, height: u32) -> Option<()> {
        self.width = width;
        self.height = height;
        self.bitmap = None;
        self.presentation = None;
        self.webgl_front = None;
        self.bitmap_revision = self.bitmap_revision.wrapping_add(1);
        self.origin_clean = true;
        self.state = State::default();
        self.stack.clear();
        self.begin();
        self.generation = self.generation.wrapping_add(1);
        if width != 0 && height != 0 {
            self.bitmap = Some(Bitmap::new(width, height, self.format, self.alpha)?);
        }
        // New backing storage ends an earlier loss.
        self.lost_notified = false;
        Some(())
    }

    /// Install `pixels` (premultiplied) as the bitmap: a committed placeholder
    /// frame or a bitmaprenderer's transferred ImageBitmap. With alpha off the
    /// bitmap is presented composited onto opaque black.
    pub(crate) fn adopt(
        &mut self,
        width: u32,
        height: u32,
        pixels: Option<Bitmap>,
        origin_clean: bool,
    ) {
        self.width = width;
        self.height = height;
        self.bitmap = pixels.filter(|p| p.width() == width && p.height() == height);
        self.format = self
            .bitmap
            .as_ref()
            .map_or_else(Format::default, |b| b.format);
        if self.bitmap.is_none() {
            self.bitmap = Bitmap::new(width, height, self.format, self.alpha);
        }
        self.webgl_front = None;
        self.origin_clean = origin_clean;
        self.changed();
    }

    /// HTML #dom-offscreencanvas-transfertoimagebitmap: hand over the bitmap
    /// and continue with a new one of the same dimensions, transparent black
    /// or (alpha off) opaque black. The drawing state is unaffected.
    pub(crate) fn take_bitmap(&mut self) -> Option<(Bitmap, bool)> {
        let bitmap = self.bitmap.take()?;
        let clean = self.origin_clean;
        self.bitmap = Bitmap::new(self.width, self.height, self.format, self.alpha);
        self.origin_clean = true;
        self.webgl_front = None;
        self.changed();
        Some((bitmap, clean))
    }

    pub fn lost(&self) -> bool {
        self.width != 0 && self.height != 0 && self.bitmap.is_none()
    }

    pub fn retained_bytes(&self) -> usize {
        let mut gradients = std::collections::HashSet::new();
        let gradient_bytes: usize = std::iter::once(&self.state)
            .chain(self.stack.iter())
            .flat_map(|state| state.gradients.iter().flatten())
            .filter(|gradient| gradients.insert(Arc::as_ptr(gradient)))
            .map(|gradient| {
                std::mem::size_of::<Gradient>()
                    + gradient.stops.capacity() * std::mem::size_of::<[f32; 5]>()
            })
            .sum();
        self.bitmap.as_ref().map_or(0, |p| p.data().len())
            + self
                .presentation
                .as_ref()
                .map_or(0, crate::render::CanvasImage::retained_bytes)
            + self
                .webgl_front
                .as_ref()
                .filter(|front| self.presentation.as_ref().is_none_or(|back| *front != back))
                .map_or(0, crate::render::CanvasImage::retained_bytes)
            + std::mem::size_of_val(self.path.elements())
            + self.stack.capacity() * std::mem::size_of::<State>()
            + self.state.clip.as_ref().map_or(0, |m| m.data().len())
            + self.document_origin.capacity()
            + gradient_bytes
            + self
                .placeholder
                .as_ref()
                .map_or(0, |placeholder| placeholder.pending_bytes())
            + std::iter::once(&self.state)
                .chain(self.stack.iter())
                .map(|state| {
                    state.text.retained_bytes()
                        + state.shadow.serialized.capacity()
                        + state
                            .filter
                            .as_ref()
                            .map_or(0, |filter| filter.text.capacity())
                })
                .sum::<usize>()
    }

    pub fn save(&mut self) {
        self.stack.push(self.state.clone());
    }
    /// Empty the drawing state stack (resetting the rendering context).
    pub fn restore_all(&mut self) {
        self.stack.clear();
    }
    pub fn restore(&mut self) {
        if let Some(state) = self.stack.pop() {
            self.state = state;
        }
    }
    pub fn begin(&mut self) {
        self.path = BezPath::new();
        self.current = None;
        self.start = None;
    }

    fn point(&self, x: f64, y: f64) -> Point {
        self.state.transform * Point::new(x, y)
    }
    fn move_point(&mut self, p: Point) {
        self.path.move_to(p);
        self.current = Some(p);
        self.start = Some(p);
    }
    fn line_point(&mut self, p: Point) {
        if self.current.is_none() {
            self.move_point(p);
        } else {
            self.path.line_to(p);
            self.current = Some(p);
        }
    }

    pub fn path_command(&mut self, op: &str, n: &[f64]) {
        if n.iter().any(|v| !v.is_finite()) {
            return;
        }
        match op {
            "moveTo" => self.move_point(self.point(n[0], n[1])),
            "lineTo" => self.line_point(self.point(n[0], n[1])),
            "closePath" => {
                if let Some(start) = self.start {
                    self.path.close_path();
                    self.move_point(start);
                }
            }
            "quadraticCurveTo" => {
                let p = self.point(n[0], n[1]);
                if self.current.is_none() {
                    self.move_point(p);
                }
                let end = self.point(n[2], n[3]);
                self.path.quad_to(p, end);
                self.current = Some(end);
            }
            "bezierCurveTo" => {
                let p = self.point(n[0], n[1]);
                if self.current.is_none() {
                    self.move_point(p);
                }
                let end = self.point(n[4], n[5]);
                self.path.curve_to(p, self.point(n[2], n[3]), end);
                self.current = Some(end);
            }
            "rect" => {
                self.move_point(self.point(n[0], n[1]));
                self.line_point(self.point(n[0] + n[2], n[1]));
                self.line_point(self.point(n[0] + n[2], n[1] + n[3]));
                self.line_point(self.point(n[0], n[1] + n[3]));
                self.path_command("closePath", &[]);
            }
            "ellipse" => self.ellipse(n),
            "arcTo" => self.arc_to(n),
            "roundRect" => {
                let old = self.state.transform;
                let (w, h) = (n[2].abs(), n[3].abs());
                self.state.transform *= Affine::translate((n[0], n[1]))
                    * Affine::scale_non_uniform(
                        if n[2] < 0. { -1. } else { 1. },
                        if n[3] < 0. { -1. } else { 1. },
                    );
                let p = std::f64::consts::PI;
                self.path_command("moveTo", &[n[4], 0.]);
                for (cx, cy, rx, ry, start, end) in [
                    (w - n[6], n[7], n[6], n[7], -p / 2., 0.),
                    (w - n[8], h - n[9], n[8], n[9], 0., p / 2.),
                    (n[10], h - n[11], n[10], n[11], p / 2., p),
                    (n[4], n[5], n[4], n[5], p, p * 1.5),
                ] {
                    self.ellipse(&[cx, cy, rx, ry, 0., start, end, 0.]);
                }
                self.path_command("closePath", &[]);
                self.state.transform = old;
                self.move_point(self.point(n[0], n[1]));
            }
            _ => {}
        }
    }

    fn ellipse(&mut self, n: &[f64]) {
        let tau = std::f64::consts::TAU;
        let delta = n[6] - n[5];
        let ccw = n[7] != 0.;
        let sweep = if !ccw && delta >= tau {
            tau
        } else if ccw && -delta >= tau {
            -tau
        } else if ccw {
            -(-delta).rem_euclid(tau)
        } else {
            delta.rem_euclid(tau)
        };
        // HTML #dom-context-2d-ellipse: distinct angles a whole
        // number of turns apart follow the circumference once in the
        // chosen direction. Truly equal angles have no arc length.
        let sweep = if sweep == 0. && delta != 0. {
            if ccw { -tau } else { tau }
        } else {
            sweep
        };
        let arc = EllipseArc::new((n[0], n[1]), (n[2], n[3]), n[5] % tau, sweep, n[4] % tau);
        // Bounded approximation in device space, including enormous author radii.
        let scale = self.state.transform.as_coeffs()[..4]
            .iter()
            .fold(1f64, |a, b| a.max(b.abs()));
        let tolerance = ((1. / 256.) / scale).max(n[2].max(n[3]) / 1e8);
        for el in arc.path_elements(tolerance) {
            match self.state.transform * el {
                PathEl::MoveTo(p) => self.line_point(p),
                PathEl::CurveTo(a, b, p) => {
                    self.path.curve_to(a, b, p);
                    self.current = Some(p);
                }
                _ => {}
            }
        }
    }

    fn arc_to(&mut self, n: &[f64]) {
        let corner = Point::new(n[0], n[1]);
        if self.current.is_none() {
            self.move_point(self.state.transform * corner);
        }
        if n[4] < 0. || self.state.transform.determinant() == 0. {
            return;
        }
        let current = self.state.transform.inverse() * self.current.unwrap();
        let a = current - corner;
        let b = Point::new(n[2], n[3]) - corner;
        let cross = a.cross(b);
        if n[4] == 0. || a.hypot() == 0. || b.hypot() == 0. || cross == 0. {
            self.line_point(self.state.transform * corner);
            return;
        }
        let (a, b) = (a / a.hypot(), b / b.hypot());
        let angle = a.dot(b).clamp(-1., 1.).acos();
        let distance = n[4] / (angle / 2.).tan();
        let start = corner + a * distance;
        let end = corner + b * distance;
        let bisector = a + b;
        let center = corner + bisector / bisector.hypot() * (n[4] / (angle / 2.).sin());
        self.ellipse(&[
            center.x,
            center.y,
            n[4],
            n[4],
            0.,
            (start.y - center.y).atan2(start.x - center.x),
            (end.y - center.y).atan2(end.x - center.x),
            if cross > 0. { 1. } else { 0. },
        ]);
    }

    pub fn update_dash(&mut self) {
        self.state.stroke.dash = sk::StrokeDash::new(
            self.state.dash.iter().map(|v| *v as f32).collect(),
            self.state.dash_offset as f32,
        );
    }

    /// HTML #dom-context-2d-fillstyle, #dom-context-2d-strokestyle,
    /// #dom-context-2d-shadowcolor and #dom-canvasgradient-addcolorstop.
    /// Resolve against the element at assignment. A gradient stop or
    /// OffscreenCanvas has no associated element for this operation.
    pub fn css_color(
        value: &str,
        element: Option<(&crate::dom::Dom, usize)>,
    ) -> Option<([f32; 4], String)> {
        let value = value.trim_matches(['\t', '\n', '\x0c', '\r', ' ']);
        if value.is_empty() || value.trim() != value {
            return None;
        }
        // Direct conversion avoids rounding high-precision channels twice.
        // Hex and simple named colors require neither style nor a token
        // stream. The color library is permissive for legacy mixtures.
        if (!value.contains(',') || crate::dom::valid_legacy_color(value))
            && let Some(paint) = Self::color(value)
        {
            return Some(paint);
        }
        // CSS Color 4 #parse-a-css-color-value uses the element's
        // properties only where CSS Cascade supplies them. Resolve
        // currentColor, system colors, and relative lengths consistently.
        let element = element.filter(|(dom, id)| dom.has_css_context(*id));
        let current = || {
            element
                .and_then(|(dom, id)| dom.computed_value_resolved(id, "color"))
                .filter(|s| !s.eq_ignore_ascii_case("currentcolor"))
                .unwrap_or_else(|| "CanvasText".into())
        };
        let mut text = std::borrow::Cow::Borrowed(value);
        if value.to_ascii_lowercase().contains("currentcolor") {
            text =
                std::borrow::Cow::Owned(crate::dom::replace_css_current_color(value, &current()));
        }
        let computed = crate::dom::canvas_color(&text, element)?;
        if computed.eq_ignore_ascii_case("currentcolor") {
            return Self::color(&crate::dom::canvas_color(&current(), element)?);
        }
        Self::color(&computed)
    }

    pub fn color(value: &str) -> Option<([f32; 4], String)> {
        // CSS Color 4 #converting-colors and #serializing-color-values.
        // Preserve unbounded RGB until conversion to the canvas space.
        // The color crate supports linear sRGB but not linear P3. Reuse
        // its color() grammar, applying P3 primaries to those coordinates.
        let value = value.trim();
        let mut replacement;
        let linear_p3 = value
            .get(..6)
            .is_some_and(|h| h.eq_ignore_ascii_case("color("))
            && value[6..]
                .trim_start()
                .split_ascii_whitespace()
                .next()
                .is_some_and(|name| name.eq_ignore_ascii_case("display-p3-linear"));
        let css = if linear_p3 {
            let start = value.len() - value[6..].trim_start().len();
            replacement = value.to_owned();
            replacement.replace_range(start..start + "display-p3-linear".len(), "srgb-linear");
            &replacement
        } else {
            value
        };
        let parsed: DynamicColor = css.parse().ok()?;
        let legacy = matches!(
            parsed.cs,
            ColorSpaceTag::Srgb | ColorSpaceTag::Hsl | ColorSpaceTag::Hwb
        ) && !value
            .get(..6)
            .is_some_and(|v| v.eq_ignore_ascii_case("color("));
        let mut rgba = if linear_p3 {
            Format::default().straight_from(3, parsed.components)
        } else {
            parsed.convert(ColorSpaceTag::Srgb).components
        };
        rgba[3] = rgba[3].clamp(0., 1.);
        if legacy {
            rgba = rgba.map(|v| v.clamp(0., 1.));
        }
        let text = if legacy && rgba[3] == 1. {
            let [r, g, b, _] = rgba.map(bitmap::byte);
            format!("#{r:02x}{g:02x}{b:02x}")
        } else {
            let text = crate::dom::resolved_color(css)?;
            if linear_p3 {
                text.replacen("srgb-linear", "display-p3-linear", 1)
            } else {
                text
            }
        };
        Some((rgba, text))
    }

    pub fn paint_color(&self, color: [f32; 4]) -> [f32; 4] {
        let color = self.format.straight_from(0, color);
        if self.format.half {
            color
        } else {
            color.map(|v| v.clamp(0., 1.))
        }
    }

    pub fn paint_path(&mut self, stroke: bool, evenodd: bool) {
        self.paint(self.path.clone(), stroke, evenodd, false);
    }

    pub fn external_path(&mut self, commands: &str, op: &str, evenodd: bool) {
        let Ok(commands) = serde_json::from_str::<serde_json::Value>(commands) else {
            return;
        };
        let mut builder = Canvas::new(0, 0, true).unwrap();
        builder.read_path_commands(&commands, 0);
        let path = self.state.transform * builder.path;
        if op == "clipPath" {
            let old = std::mem::replace(&mut self.path, path);
            self.clip(evenodd);
            self.path = old;
        } else {
            self.paint(path, op == "strokePath", evenodd, false);
        }
    }

    fn read_path_commands(&mut self, commands: &serde_json::Value, depth: usize) {
        if depth > 64 {
            return;
        }
        let Some(commands) = commands.as_array() else {
            return;
        };
        for command in commands {
            let Some(op) = command.get(0).and_then(|s| s.as_str()) else {
                continue;
            };
            if op == "svg" {
                let Some(svg) = command.get(1).and_then(|s| s.as_str()) else {
                    continue;
                };
                use svgtypes::SimplePathSegment as S;
                for segment in svgtypes::SimplifyingPathParser::from(svg) {
                    let Ok(segment) = segment else {
                        break;
                    }; // SVG keeps the valid prefix.
                    match segment {
                        S::MoveTo { x, y } => self.path_command("moveTo", &[x, y]),
                        S::LineTo { x, y } => self.path_command("lineTo", &[x, y]),
                        S::CurveTo {
                            x1,
                            y1,
                            x2,
                            y2,
                            x,
                            y,
                        } => self.path_command("bezierCurveTo", &[x1, y1, x2, y2, x, y]),
                        S::Quadratic { x1, y1, x, y } => {
                            self.path_command("quadraticCurveTo", &[x1, y1, x, y])
                        }
                        S::ClosePath => self.path_command("closePath", &[]),
                    }
                }
                if let Some(current) = self.current {
                    self.move_point(current);
                }
            } else if op == "add" {
                let mut child_path = Canvas::new(0, 0, true).unwrap();
                child_path.state.transform = self.state.transform;
                if let Some(matrix) = command.get(2).and_then(|m| m.as_array())
                    && matrix.len() == 6
                {
                    let values = std::array::from_fn(|i| matrix[i].as_f64().unwrap_or(f64::NAN));
                    if values.iter().all(|v| v.is_finite()) {
                        child_path.state.transform *= Affine::new(values);
                    } else {
                        continue;
                    }
                }
                if let Some(child) = command.get(1) {
                    child_path.read_path_commands(child, depth + 1);
                }
                self.path.extend(child_path.path.elements().iter().copied());
                if let Some(current) = child_path.current {
                    self.move_point(current);
                }
            } else if let Some(values) = command.get(1).and_then(|v| v.as_array()) {
                let values: Vec<_> = values
                    .iter()
                    .map(|v| v.as_f64().unwrap_or(f64::NAN))
                    .collect();
                let length = match op {
                    "closePath" => 0,
                    "moveTo" | "lineTo" => 2,
                    "quadraticCurveTo" | "rect" => 4,
                    "arcTo" => 5,
                    "bezierCurveTo" => 6,
                    "ellipse" => 8,
                    "roundRect" => 12,
                    _ => continue,
                };
                if values.len() == length {
                    self.path_command(op, &values);
                }
            }
        }
    }

    pub fn rectangle(&mut self, op: &str, n: &[f64]) {
        if n.iter().any(|v| !v.is_finite()) {
            return;
        }
        let [x, y, w, h] = [n[0], n[1], n[2], n[3]];
        if (w == 0. && h == 0.) || (op != "strokeRect" && (w == 0. || h == 0.)) {
            return;
        }
        if self.format.half && self.solid_rectangle(op, Rect::new(x, y, x + w, y + h)) {
            return;
        }
        let mut path = BezPath::new();
        path.move_to(self.point(x, y));
        if op == "strokeRect" && (w == 0. || h == 0.) {
            path.line_to(self.point(x + w, y + h));
        } else {
            path.line_to(self.point(x + w, y));
            path.line_to(self.point(x + w, y + h));
            path.line_to(self.point(x, y + h));
        }
        // HTML #dom-context-2d-strokerect and #trace-a-path. A rectangle
        // collapsed on one axis still outlines a closed box. Supply its
        // one nonzero edge, then let tracing close it and join its ends.
        path.close_path();
        self.paint(path, op == "strokeRect", false, op == "clearRect");
    }

    pub fn draw_text(&mut self, text: &crate::canvas_text::PreparedText, n: &[f64], stroke: bool) {
        if n.len() < 2
            || n.iter().any(|x| !x.is_finite())
            || n.get(2).is_some_and(|x| *x <= 0.)
            || text.shaped.runs.is_empty()
            || self.state.transform.determinant() == 0.
        {
            return;
        }
        self.apply_filter_privacy();
        if self.precision_source(stroke) {
            if let Some(mut raster) = self.raster() {
                raster.text(text, n, stroke);
                self.invalidate_presentation();
            }
            return;
        }
        let Some(bitmap) = self.bitmap.as_mut().and_then(Bitmap::pixmap_mut) else {
            return;
        };
        if let Some(chain) = self.filter_chain.as_deref() {
            let bounds = Self::text_bounds(&self.state, text, n, stroke);
            if bounds.is_none() {
                return;
            }
            let state = &self.state;
            crate::canvas_filter::draw(bitmap, state, chain, bounds, &mut |layer, shift| {
                Self::text_source(layer, state, text, n, stroke, shift);
            });
            self.changed();
            return;
        }
        crate::canvas_shadow::paint(bitmap, &self.state, |layer, shift| {
            Self::text_source(layer, &self.state, text, n, stroke, shift);
        });
        let mode = blend(&self.state.composite).unwrap_or_default();
        // Operators that discard the destination outside the source composite
        // a full transparent source. Under every other operator a transparent
        // source leaves the destination unchanged, so only pixels the text's
        // ink can reach are rasterized and composited.
        let region = if needs_full_source(mode) {
            Some((0, 0, self.width, self.height))
        } else {
            Self::text_region(&self.state, text, n, stroke, self.width, self.height)
        };
        if let Some((left, top, width, height)) = region {
            let Some(mut layer) = sk::Pixmap::new(width, height) else {
                return;
            };
            let shift = Affine::translate((-f64::from(left), -f64::from(top)));
            Self::text_source(&mut layer, &self.state, text, n, stroke, shift);
            composite_region(bitmap, &layer, left, top, mode, self.state.clip.as_deref());
        }
        self.changed();
    }

    /// The current transform and the text's glyph-to-device transform.
    fn text_transforms(
        state: &State,
        text: &crate::canvas_text::PreparedText,
        n: &[f64],
        shift: Affine,
    ) -> (Affine, Affine) {
        let ctm = shift * state.transform;
        let scale = n
            .get(2)
            .filter(|width| **width < f64::from(text.shaped.advance))
            .map_or(1., |width| *width / f64::from(text.shaped.advance));
        let transform = ctm
            * Affine::translate((n[0] - text.anchor_x * scale, n[1] + text.baseline_y))
            * Affine::scale_non_uniform(scale, 1.);
        (ctm, transform)
    }

    /// The device-space bounds of the text's ink, antialiasing included.
    fn text_bounds(
        state: &State,
        text: &crate::canvas_text::PreparedText,
        n: &[f64],
        stroke: bool,
    ) -> Option<Rect> {
        let (_, transform) = Self::text_transforms(state, text, n, Affine::IDENTITY);
        let mut rect = transform.transform_rect_bbox(text.ink_bounds()?);
        if stroke {
            let (x, y) = stroke_reach(state);
            rect = rect.inflate(x, y);
        }
        // Antialiased coverage reaches past the geometric edge.
        Some(rect.inflate(2., 2.))
    }

    /// The canvas pixels the text's ink can cover, as (left, top, width,
    /// height), or None when it covers none.
    fn text_region(
        state: &State,
        text: &crate::canvas_text::PreparedText,
        n: &[f64],
        stroke: bool,
        width: u32,
        height: u32,
    ) -> Option<(u32, u32, u32, u32)> {
        let rect = Self::text_bounds(state, text, n, stroke)?;
        let left = rect.x0.floor().max(0.);
        let top = rect.y0.floor().max(0.);
        let right = rect.x1.ceil().min(f64::from(width));
        let bottom = rect.y1.ceil().min(f64::from(height));
        (right > left && bottom > top).then_some((
            left as u32,
            top as u32,
            (right - left) as u32,
            (bottom - top) as u32,
        ))
    }

    fn text_source(
        layer: &mut sk::Pixmap,
        state: &State,
        text: &crate::canvas_text::PreparedText,
        n: &[f64],
        stroke: bool,
        shift: Affine,
    ) {
        use vello_cpu::kurbo::{Cap, Diagonal2, Join, Stroke};
        use vello_cpu::{RenderContext, Resources};
        let (width, height) = (layer.width(), layer.height());
        let (ctm, transform) = Self::text_transforms(state, text, n, shift);
        let color = if stroke {
            state.stroke_color
        } else {
            state.fill
        };
        let transparent =
            || vello_cpu::color::AlphaColor::<vello_cpu::color::Srgb>::new([0.; 4]).into();
        let pattern = state.patterns[usize::from(stroke)].as_ref();
        let paint: vello_common::paint::PaintType =
            if let Some(gradient) = &state.gradients[usize::from(stroke)] {
                gradient.vello_paint()
            } else if let Some(pattern) = pattern {
                // HTML #canvaspattern; a singular matrix is transparent black.
                pattern
                    .device(ctm)
                    .and_then(|_| pattern.vello_paint(state.vello_quality()))
                    .unwrap_or_else(transparent)
            } else {
                vello_cpu::color::AlphaColor::<vello_cpu::color::Srgb>::new(color).into()
            };
        let paint_transform = transform.inverse()
            * ctm
            * match (&state.gradients[usize::from(stroke)], pattern) {
                (Some(gradient), _) => gradient.vello_transform(),
                (None, Some(pattern)) => pattern.matrix(),
                (None, None) => Affine::IDENTITY,
            };
        let cap = match state.stroke.line_cap {
            sk::LineCap::Butt => Cap::Butt,
            sk::LineCap::Round => Cap::Round,
            sk::LineCap::Square => Cap::Square,
        };
        let join = match state.stroke.line_join {
            sk::LineJoin::Round => Join::Round,
            sk::LineJoin::Bevel => Join::Bevel,
            _ => Join::Miter,
        };
        let pen = Stroke::new(state.line_width)
            .with_caps(cap)
            .with_join(join)
            .with_miter_limit(state.miter_limit)
            .with_dashes(state.dash_offset, state.dash.iter().copied());
        let mut resources = Resources::new();
        let mut stroke_cache = glifo::GlyphPrepCache::default();
        // Vello uses u16 surfaces. Tile instead of silently omitting text on a
        // wide canvas; each scratch surface is bounded to 16 MiB of RGBA pixels.
        for top in (0..height).step_by(2048) {
            for left in (0..width).step_by(2048) {
                let w = (width - left).min(2048) as u16;
                let h = (height - top).min(2048) as u16;
                let mut context = RenderContext::new(w, h);
                let local = Affine::translate((-(left as f64), -(top as f64))) * transform;
                context.set_transform(local);
                context.set_paint(paint.clone());
                context.set_paint_transform(paint_transform);
                context.set_stroke(pen.clone());
                for run in &text.shaped.runs {
                    if stroke {
                        crate::canvas_text::stroke_run(
                            &mut context,
                            &mut stroke_cache,
                            run,
                            text.shaped.baseline,
                            Affine::translate((-(left as f64), -(top as f64))) * ctm,
                        );
                        continue;
                    }
                    let mut builder = context
                        .glyph_run(&mut resources, run.font.data())
                        .font_size(run.font_size)
                        .normalized_coords(&run.normalized_coords)
                        .hint(false);
                    if run.synth_bold {
                        let amount = f64::from(run.font_size) * 0.025;
                        builder = builder.font_embolden(glifo::FontEmbolden::new(Diagonal2::new(
                            amount, amount,
                        )));
                    }
                    if let Some(skew) = run.synthetic_oblique_skew() {
                        builder = builder.glyph_transform(Affine::skew(skew, 0.));
                    }
                    let glyphs = run.glyphs.iter().map(|glyph| vello_cpu::Glyph {
                        id: glyph.id,
                        x: glyph.x,
                        y: glyph.y - text.shaped.baseline,
                    });
                    // Unrenderable glyphs are skipped; the rest of the run paints.
                    let _ = builder.fill_glyphs(glyphs);
                }
                let mut pixels = vello_common::pixmap::Pixmap::new(w, h);
                context.render(&mut pixels, &mut resources);
                for (y, row) in pixels
                    .data_as_u8_slice()
                    .chunks_exact(w as usize * 4)
                    .enumerate()
                {
                    let start = ((top as usize + y) * width as usize + left as usize) * 4;
                    layer.data_mut()[start..start + row.len()].copy_from_slice(row);
                }
            }
        }
        if let Some(pattern) = pattern
            && let Some(device) = pattern.device(ctm)
            && let Some(domain) = pattern.domain(device, width, height)
        {
            apply_mask(layer, &domain);
        }
        if state.alpha != 1. {
            for byte in layer.data_mut() {
                *byte = (f32::from(*byte) * state.alpha).round() as u8;
            }
        }
    }

    // HTML #drawing-model, #security-with-canvas-elements and Filter
    // Effects 1 #tainted-filter-primitives. Resolve on every draw, and
    // only change the bitmap after the operation's early returns.
    fn apply_filter_privacy(&mut self) {
        if self
            .filter_chain
            .as_ref()
            .is_some_and(|chain| chain.sensitive)
        {
            self.origin_clean = false;
        }
    }

    fn paint(&mut self, mut path: BezPath, stroke: bool, evenodd: bool, clear: bool) {
        if stroke {
            prune_empty_segments(&mut path);
            if path.elements().is_empty() {
                return;
            }
        }
        if !clear && !path.elements().is_empty() && self.state.transform.determinant() != 0. {
            self.apply_filter_privacy();
        }
        if self.precision_source(stroke) {
            if let Some(mut raster) = self.raster() {
                raster.path(path, stroke, evenodd, clear);
                self.invalidate_presentation();
            }
            return;
        }
        let device_bounds = path.bounding_box();
        let pattern = if clear {
            None
        } else {
            self.state.patterns[usize::from(stroke)].clone()
        };
        let pattern_device = pattern
            .as_ref()
            .map(|pattern| pattern.device(self.state.transform));
        let Some(bitmap) = self.bitmap.as_mut().and_then(Bitmap::pixmap_mut) else {
            return;
        };
        let mut paint = sk::Paint::default();
        let color = if stroke {
            self.state.stroke_color
        } else {
            self.state.fill
        };
        paint.set_color(
            sk::Color::from_rgba(color[0], color[1], color[2], color[3] * self.state.alpha)
                .unwrap_or(sk::Color::TRANSPARENT),
        );
        if !clear && let Some(gradient) = &self.state.gradients[usize::from(stroke)] {
            // Strokes are sent to tiny-skia in local coordinates; its painter
            // transforms BOTH geometry and shader. Fills already use device
            // paths, so only their shader needs the current transform here.
            let transform = if stroke {
                Affine::IDENTITY
            } else {
                self.state.transform
            };
            paint.shader = gradient.shader(transform, self.state.alpha);
        }
        // HTML #canvaspattern rendering; a singular matrix is transparent black.
        let mut domain = None;
        if let (Some(pattern), Some(device)) = (&pattern, pattern_device) {
            match device {
                Some(device) => {
                    let to_device = if stroke {
                        Affine::IDENTITY
                    } else {
                        self.state.transform
                    };
                    paint.shader =
                        pattern.shader(to_device, self.state.alpha, self.state.filter_quality());
                    domain = pattern.domain(device, self.width, self.height);
                }
                None => paint.set_color(sk::Color::TRANSPARENT),
            }
        }
        // tiny-skia masks modulate source alpha; Clear ignores source alpha,
        // so express rectangle erasure as DestinationOut with an opaque source.
        // This also keeps clearRect independent of the drawing color/alpha.
        if clear {
            paint.set_color(sk::Color::BLACK);
        }
        paint.blend_mode = if clear {
            sk::BlendMode::DestinationOut
        } else {
            blend(&self.state.composite).unwrap_or_default()
        };
        let rule = if evenodd {
            sk::FillRule::EvenOdd
        } else {
            sk::FillRule::Winding
        };
        let pattern_mask = domain.as_ref();
        let clipped_domain = match (pattern_mask, self.state.clip.as_deref()) {
            (Some(domain), Some(clip)) => {
                let mut combined = domain.clone();
                intersect_mask(&mut combined, clip);
                Some(combined)
            }
            _ => None,
        };
        let clip = clipped_domain
            .as_ref()
            .or(pattern_mask)
            .or(self.state.clip.as_deref());
        // Canvas default paths already contain transformed coordinates. Stroke
        // thickness is transformed at paint time, even for an old default path.
        let (path, transform) = if stroke {
            if self.state.transform.determinant() == 0. {
                return;
            }
            (
                self.state.transform.inverse() * path,
                sk_transform(self.state.transform),
            )
        } else {
            (path, sk::Transform::identity())
        };
        let Some(path) = sk_path(&path) else {
            return;
        };
        if !clear && (self.state.shadow.drawn() || self.filter_chain.is_some()) {
            let mut source_paint = paint.clone();
            source_paint.blend_mode = sk::BlendMode::SourceOver;
            let state = &self.state;
            // HTML #drawing-model step 1: render the shape onto a layer, A,
            // mapped through `shift` (a shadow's or filter region's offset).
            let mut render = |layer: &mut sk::Pixmap, shift: Affine| {
                let matrix = if stroke {
                    shift * state.transform
                } else {
                    shift
                };
                // The shadow is cast by the pattern's rendered area.
                let shifted = match (&pattern, pattern_device) {
                    (Some(pattern), Some(Some(device))) => {
                        pattern.domain(shift * device, layer.width(), layer.height())
                    }
                    _ => None,
                };
                if stroke {
                    layer.stroke_path(
                        &path,
                        &source_paint,
                        &state.stroke,
                        sk_transform(matrix),
                        shifted.as_ref(),
                    );
                } else {
                    layer.fill_path(
                        &path,
                        &source_paint,
                        rule,
                        sk_transform(matrix),
                        shifted.as_ref(),
                    );
                }
            };
            if let Some(chain) = self.filter_chain.as_deref() {
                let bounds = if stroke {
                    let (x, y) = stroke_reach(state);
                    device_bounds.inflate(x, y)
                } else {
                    device_bounds
                }
                .inflate(1., 1.);
                crate::canvas_filter::draw(bitmap, state, chain, Some(bounds), &mut render);
                self.changed();
                return;
            }
            crate::canvas_shadow::paint(bitmap, state, &mut render);
        }
        // Operators that discard the destination outside the source must see a
        // full transparent source bitmap, not just the shape's covered pixels.
        let full_source = needs_full_source(paint.blend_mode);
        if full_source && !clear {
            let Some(mut layer) = sk::Pixmap::new(self.width, self.height) else {
                return;
            };
            let mode = paint.blend_mode;
            paint.blend_mode = sk::BlendMode::SourceOver;
            if stroke {
                layer.stroke_path(&path, &paint, &self.state.stroke, transform, pattern_mask);
            } else {
                layer.fill_path(&path, &paint, rule, transform, pattern_mask);
            }
            composite_full(bitmap, &layer, mode, self.state.clip.as_deref());
        } else if stroke {
            bitmap.stroke_path(&path, &paint, &self.state.stroke, transform, clip);
        } else {
            bitmap.fill_path(&path, &paint, rule, transform, clip);
        }
        self.changed();
    }

    /// The intended path: a Path2D's commands transformed by the current
    /// transformation matrix, or the current default path (already in
    /// canvas coordinates).
    pub fn intended_path(&self, commands: Option<&str>) -> Option<BezPath> {
        let Some(commands) = commands else {
            return Some(self.path.clone());
        };
        let commands = serde_json::from_str::<serde_json::Value>(commands).ok()?;
        let mut builder = Canvas::new(0, 0, true)?;
        builder.read_path_commands(&commands, 0);
        Some(self.state.transform * builder.path)
    }

    /// HTML #is-point-in-path: the point is in canvas coordinates, unaffected
    /// by the current transformation.
    pub fn point_in_path(&self, path: &BezPath, x: f64, y: f64, evenodd: bool) -> bool {
        x.is_finite() && y.is_finite() && path_contains(path, Point::new(x, y), evenodd)
    }

    /// HTML #is-point-in-stroke: trace the path with the line styles (under
    /// the current transformation, as stroke() paints it) and test the
    /// nonzero outline, its own edges included.
    pub fn point_in_stroke(&self, path: &BezPath, x: f64, y: f64) -> bool {
        if !x.is_finite() || !y.is_finite() || self.state.transform.determinant() == 0. {
            return false;
        }
        let mut local = self.state.transform.inverse() * path.clone();
        prune_empty_segments(&mut local);
        let Some(mut traced) = sk_path(&local) else {
            return false;
        };
        let [a, b, c, d, _, _] = self.state.transform.as_coeffs();
        let scale = (a.hypot(b).max(c.hypot(d)) as f32).max(1.);
        if let Some(dash) = &self.state.stroke.dash {
            let Some(dashed) = traced.dash(dash, scale) else {
                return false;
            };
            traced = dashed;
        }
        let Some(outline) = traced.stroke(&self.state.stroke, scale) else {
            return false;
        };
        let outline = self.state.transform * bez_from_sk(&outline);
        path_contains(&outline, Point::new(x, y), false)
    }

    /// HTML #draw-focus-if-needed: a focus ring along the path, subject only
    /// to the clipping region: no shadow, global alpha, compositing operator,
    /// fill or stroke style, or line styles.
    pub fn focus_ring(&mut self, path: &BezPath) {
        let Some(path) = sk_path(path) else {
            return;
        };
        let mut paint = sk::Paint::default();
        paint.set_color(sk::Color::from_rgba8(0, 95, 204, 255));
        paint.anti_alias = true;
        let ring = sk::Stroke {
            width: 2.,
            ..sk::Stroke::default()
        };
        if self.format.half || self.format.space != 0 {
            if let Some(mut raster) = self.raster() {
                raster.focus(&path, &ring);
                self.invalidate_presentation();
            }
            return;
        }
        let Some(bitmap) = self.bitmap.as_mut().and_then(Bitmap::pixmap_mut) else {
            return;
        };
        bitmap.stroke_path(
            &path,
            &paint,
            &ring,
            sk::Transform::identity(),
            self.state.clip.as_deref(),
        );
        self.changed();
    }

    pub fn clip(&mut self, evenodd: bool) {
        let Some(mut mask) = sk::Mask::new(self.width, self.height) else {
            return;
        };
        let rule = if evenodd {
            sk::FillRule::EvenOdd
        } else {
            sk::FillRule::Winding
        };
        if let Some(path) = sk_path(&self.path) {
            mask.fill_path(&path, rule, true, sk::Transform::identity());
        }
        if let Some(old) = &self.state.clip {
            for (out, old) in mask.data_mut().iter_mut().zip(old.data()) {
                *out = ((*out as u32 * *old as u32 + 127) / 255) as u8;
            }
        }
        self.state.clip = Some(Arc::new(mask));
    }

    fn invalidate_presentation(&mut self) {
        self.bitmap_revision = self.bitmap_revision.wrapping_add(1);
        self.presentation = None;
    }
    fn changed(&mut self) {
        self.invalidate_presentation();
        if !self.alpha
            && let Some(bitmap) = self.bitmap.as_mut()
        {
            bitmap.opaque();
        }
    }

    /// HTML put-pixels algorithm: dirty-rectangle clipping in source coordinates;
    /// no transform, compositing, clipping path, or global alpha.
    pub fn put(
        &mut self,
        bytes: &[u8],
        width: u32,
        height: u32,
        n: &[f64],
        half: bool,
        color_space: u8,
    ) {
        let Some(bitmap) = self.bitmap.as_mut() else {
            return;
        };
        let input = Format::new(color_space, half);
        let stride = input.stride();
        if input.len(width, height) != Some(bytes.len()) || n.len() < 6 {
            return;
        }
        let (dx, dy, mut x, mut y, mut w, mut h) = (
            n[0] as i64,
            n[1] as i64,
            n[2] as i64,
            n[3] as i64,
            n[4] as i64,
            n[5] as i64,
        );
        if w < 0 {
            x += w;
            w = -w;
        }
        if h < 0 {
            y += h;
            h = -h;
        }
        let right = (x + w).min(width as i64).min(self.width as i64 - dx);
        let bottom = (y + h).min(height as i64).min(self.height as i64 - dy);
        x = x.max(0).max(-dx);
        y = y.max(0).max(-dy);
        if x >= right || y >= bottom {
            return;
        }
        if half && self.format.half && color_space == self.format.space {
            let len = (right - x) as usize * 8;
            for sy in y..bottom {
                let source = (sy * width as i64 + x) as usize * 8;
                let target = ((sy + dy) * self.width as i64 + x + dx) as usize * 8;
                let from = &bytes[source..source + len];
                let to = &mut bitmap.data_mut()[target..target + len];
                if input.opaque_row(from) {
                    to.copy_from_slice(from);
                } else if !self.alpha {
                    to.copy_from_slice(from);
                    for p in to.as_chunks_mut::<8>().0 {
                        p[6..].copy_from_slice(&half::f16::ONE.to_ne_bytes());
                    }
                } else {
                    for (src, dst) in from
                        .as_chunks::<8>()
                        .0
                        .iter()
                        .zip(to.as_chunks_mut::<8>().0)
                    {
                        let mut pixel = input.load(src);
                        pixel[3] = pixel[3].clamp(0., 1.);
                        input.store(dst, bitmap::premultiply(pixel));
                    }
                }
            }
            self.invalidate_presentation();
            return;
        }
        if !half && !self.format.half && color_space == self.format.space {
            // Same-space 8-bit ImageData: no color conversion, so premultiplying by the 8-bit alpha
            // is the whole job. round(c * a / 255) in integers is exactly what the float
            // path below computes, since c * a / 255 is never within 1/510 of a half-integer
            // (the f32 error is far smaller); x -> (t + (t >> 8)) >> 8 with t = x + 128 is the
            // exact rounded division by 255 on 0..=255*255.
            {
                let columns = (right - x) as usize;
                let opaque = !self.alpha;
                for sy in y..bottom {
                    let source = (sy * width as i64 + x) as usize * 4;
                    let target = (((sy + dy) * self.width as i64 + x + dx) * 4) as usize;
                    let from = &bytes[source..source + columns * 4];
                    let to = &mut bitmap.data_mut()[target..target + columns * 4];
                    // Opaque rows (video, emulators, games) are a straight copy; a canvas
                    // without an alpha channel only has to force its alpha bytes.
                    if opaque_alpha(from) {
                        to.copy_from_slice(from);
                        continue;
                    }
                    if opaque {
                        to.copy_from_slice(from);
                        to.as_chunks_mut::<4>()
                            .0
                            .iter_mut()
                            .for_each(|pixel| pixel[3] = 255);
                        continue;
                    }
                    for (out, pixel) in to
                        .as_chunks_mut::<4>()
                        .0
                        .iter_mut()
                        .zip(from.as_chunks::<4>().0)
                    {
                        let alpha = u32::from(pixel[3]);
                        if alpha == 255 {
                            out.copy_from_slice(&[pixel[0], pixel[1], pixel[2], 255]);
                        } else {
                            let premultiply = |c: u8| {
                                let t = u32::from(c) * alpha + 128;
                                ((t + (t >> 8)) >> 8) as u8
                            };
                            out[0] = premultiply(pixel[0]);
                            out[1] = premultiply(pixel[1]);
                            out[2] = premultiply(pixel[2]);
                            out[3] = alpha as u8;
                        }
                    }
                }
            }
            self.invalidate_presentation();
            return;
        }
        for sy in y..bottom {
            for sx in x..right {
                let source = (sy * width as i64 + sx) as usize * stride;
                let target = ((sy + dy) * self.width as i64 + sx + dx) as usize;
                let mut pixel = self
                    .format
                    .straight_from(color_space, input.load(&bytes[source..source + stride]));
                pixel[3] = if self.alpha {
                    pixel[3].clamp(0., 1.)
                } else {
                    1.
                };
                if !self.format.half {
                    pixel = pixel.map(|v| v.clamp(0., 1.));
                    pixel[3] = f32::from(bitmap::byte(pixel[3])) / 255.;
                }
                bitmap.store(target, bitmap::premultiply(pixel));
            }
        }
        self.invalidate_presentation();
    }

    pub fn get(&self, x: i64, y: i64, width: u32, height: u32) -> Option<Vec<u8>> {
        self.straight_rgba(x, y, width, height)
            .map(|(rgba, _)| rgba)
    }

    /// The straight-alpha RGBA of a rectangle (transparent black outside the
    /// bitmap) and whether any copied pixel is translucent.
    fn straight_rgba(&self, x: i64, y: i64, width: u32, height: u32) -> Option<(Vec<u8>, bool)> {
        let len = (width as usize)
            .checked_mul(height as usize)?
            .checked_mul(4)?;
        if len > MAX_BITMAP_BYTES {
            return None;
        }
        let mut out = vec![0; len];
        let translucent = self.write_straight_rgba(x, y, width, height, &mut out);
        Some((out, translucent))
    }

    /// The whole bitmap as shared straight-alpha RGBA, written once into its final allocation
    /// (a canvas that changes every frame presents its pixels without an intermediate copy).
    fn straight_rgba_shared(&self) -> Option<(Arc<[u8]>, bool)> {
        let len = (self.width as usize)
            .checked_mul(self.height as usize)?
            .checked_mul(4)?;
        if len > MAX_BITMAP_BYTES {
            return None;
        }
        // SAFETY: all-zero bytes are a valid `[u8]`.
        let mut out: Arc<[u8]> = unsafe { Arc::<[u8]>::new_zeroed_slice(len).assume_init() };
        let bytes = Arc::get_mut(&mut out).expect("a fresh Arc is unique");
        let translucent = self.write_straight_rgba(0, 0, self.width, self.height, bytes);
        Some((out, translucent))
    }

    /// Writes the straight-alpha RGBA of a rectangle into `out` (zeroed, `width * height * 4`
    /// bytes: transparent black outside the bitmap) and returns whether any pixel is
    /// translucent.
    fn write_straight_rgba(&self, x: i64, y: i64, width: u32, height: u32, out: &mut [u8]) -> bool {
        let len = out.len();
        let Some(bitmap) = &self.bitmap else {
            return len > 0;
        };
        let Some(bitmap) = bitmap.pixmap().filter(|_| bitmap.format.space == 0) else {
            return bitmap.read((x, y, width, height), Format::default(), out);
        };
        let (x0, x1) = (x.max(0), (x + width as i64).min(self.width as i64));
        let mut translucent = x1 - x0 < width as i64;
        if x1 <= x0 {
            return len > 0;
        }
        let pixels = bitmap.pixels();
        let (y0, y1) = (y.max(0), (y + height as i64).min(self.height as i64));
        translucent |= y1 - y0 < height as i64;
        for sy in y0..y1 {
            let row = (sy * self.width as i64) as usize;
            let source = &pixels[row + x0 as usize..row + x1 as usize];
            let target = (((sy - y) * width as i64 + x0 - x) * 4) as usize;
            let target = &mut out[target..target + source.len() * 4];
            // An opaque row needs no demultiplying: copy its bytes.
            let source_bytes = &bitmap.data()[(row + x0 as usize) * 4..(row + x1 as usize) * 4];
            if opaque_alpha(source_bytes) {
                target.copy_from_slice(source_bytes);
                continue;
            }
            let target = target.as_chunks_mut::<4>().0;
            for (pixel, out) in source.iter().zip(target) {
                *out = if pixel.alpha() == 255 {
                    [pixel.red(), pixel.green(), pixel.blue(), 255]
                } else {
                    translucent = true;
                    let straight = pixel.demultiply();
                    [
                        straight.red(),
                        straight.green(),
                        straight.blue(),
                        straight.alpha(),
                    ]
                };
            }
        }
        translucent
    }

    pub fn backing(&self) -> Option<&Bitmap> {
        self.bitmap.as_ref()
    }

    pub fn snapshot(&self) -> Option<Bitmap> {
        self.bitmap.clone()
    }

    /// Adopts a WebGL drawing buffer as this canvas's premultiplied bitmap.
    /// `opaque` frames (every alpha 255, as WebGL guarantees for `alpha:
    /// false`) are presented from the same pixels, which are then also their
    /// straight-alpha values.
    pub(crate) fn publish_webgl(
        &mut self,
        width: u32,
        height: u32,
        pixels: Vec<u8>,
        opaque: bool,
        present: bool,
    ) {
        self.width = width;
        self.height = height;
        let straight: Option<Arc<[u8]>> = (present && opaque).then(|| pixels.as_slice().into());
        self.format = Format::default();
        self.bitmap = Bitmap::from_bytes(width, height, self.format, pixels);
        // The snapshot already made an `alpha: false` frame opaque, so this is
        // `changed()` without its alpha pass.
        self.bitmap_revision = self.bitmap_revision.wrapping_add(1);
        self.presentation = None;
        if let Some(rgba) = straight
            && self.bitmap.is_some()
        {
            self.presentation = Some(crate::render::CanvasImage::new(
                self.image_handle,
                self.bitmap_revision,
                crate::render::ImageResource {
                    svg_source: None,
                    width,
                    height,
                    has_alpha: false,
                    rgba,
                },
            ));
        }
        if present {
            self.webgl_front = self.backing_image();
        }
    }

    pub fn get_converted(
        &self,
        x: i64,
        y: i64,
        width: u32,
        height: u32,
        half: bool,
        color_space: u8,
    ) -> Option<Vec<u8>> {
        if !half && color_space == 0 {
            return self.get(x, y, width, height);
        }
        let dst = Format::new(color_space, half);
        let mut out = vec![0; dst.len(width, height)?];
        if let Some(bitmap) = &self.bitmap {
            bitmap.read((x, y, width, height), dst, &mut out);
        }
        Some(out)
    }

    pub fn draw(&mut self, source: &Bitmap, n: &[f64]) {
        if n.iter().any(|n| !n.is_finite()) {
            return;
        }
        let mut r = [n[0], n[1], n[2], n[3], n[4], n[5], n[6], n[7]];
        for (p, d) in [(0, 2), (1, 3), (4, 6), (5, 7)] {
            if r[d] < 0. {
                r[p] += r[d];
                r[d] = -r[d];
            }
        }
        let [sx, sy, sw, sh, dx, dy, dw, dh] = r;
        if sw == 0. || sh == 0. || dw == 0. || dh == 0. {
            return;
        }
        let x0 = sx.max(0.);
        let y0 = sy.max(0.);
        let x1 = (sx + sw).min(source.width() as f64);
        let y1 = (sy + sh).min(source.height() as f64);
        if x0 >= x1 || y0 >= y1 {
            return;
        }
        let mapping = Affine::translate((dx, dy))
            * Affine::scale_non_uniform(dw / sw, dh / sh)
            * Affine::translate((-sx, -sy));
        let transform = self.state.transform * mapping;
        let Some(rect) = sk::Rect::from_ltrb(x0 as f32, y0 as f32, x1 as f32, y1 as f32) else {
            return;
        };
        self.apply_filter_privacy();
        if self.format.half
            || source.format.half
            || self.format.space != source.format.space
            || self.use_filter_graph()
        {
            if let Some(mut raster) = self.raster() {
                raster.image(source, transform, rect);
                self.invalidate_presentation();
            }
            return;
        }
        let Some(source) = source.pixmap() else {
            return;
        };
        let Some(bitmap) = self.bitmap.as_mut().and_then(Bitmap::pixmap_mut) else {
            return;
        };
        let quality = self.state.filter_quality();
        let mut paint = sk::Paint {
            shader: sk::Pattern::new(
                source.as_ref(),
                sk::SpreadMode::Pad,
                quality,
                self.state.alpha,
                sk::Transform::identity(),
            ),
            blend_mode: blend(&self.state.composite).unwrap_or_default(),
            ..Default::default()
        };
        if let Some(chain) = self.filter_chain.as_deref() {
            let mut source_paint = paint.clone();
            source_paint.blend_mode = sk::BlendMode::SourceOver;
            let bounds = transform
                .transform_rect_bbox(Rect::new(x0, y0, x1, y1))
                .inflate(1., 1.);
            crate::canvas_filter::draw(
                bitmap,
                &self.state,
                chain,
                Some(bounds),
                &mut |layer, shift| {
                    layer.fill_rect(rect, &source_paint, sk_transform(shift * transform), None);
                },
            );
            self.changed();
            return;
        }
        if self.state.shadow.drawn() {
            let mut source_paint = paint.clone();
            source_paint.blend_mode = sk::BlendMode::SourceOver;
            crate::canvas_shadow::paint(bitmap, &self.state, |layer, shift| {
                layer.fill_rect(rect, &source_paint, sk_transform(shift * transform), None);
            });
        }
        if needs_full_source(paint.blend_mode) {
            let Some(mut layer) = sk::Pixmap::new(self.width, self.height) else {
                return;
            };
            let mode = paint.blend_mode;
            paint.blend_mode = sk::BlendMode::SourceOver;
            layer.fill_rect(rect, &paint, sk_transform(transform), None);
            composite_full(bitmap, &layer, mode, self.state.clip.as_deref());
        } else {
            bitmap.fill_rect(
                rect,
                &paint,
                sk_transform(transform),
                self.state.clip.as_deref(),
            );
        }
        self.changed();
    }

    /// Capturing a paint never treats a readback or a state-only
    /// change as new pixels (Media Capture from DOM Elements).
    pub(crate) fn capture_key(&self) -> (u64, u64) {
        self.webgl_front
            .as_ref()
            .map_or((self.image_handle.0, self.bitmap_revision), |front| {
                (front.handle.0, front.generation)
            })
    }

    pub(crate) fn image(&mut self) -> Option<crate::render::CanvasImage> {
        // WebGL §2.2: clearing an unpreserved drawing buffer after presentation
        // does not clear the frame that the compositor is currently displaying.
        self.webgl_front.clone().or_else(|| self.backing_image())
    }

    fn backing_image(&mut self) -> Option<crate::render::CanvasImage> {
        if let Some(image) = &self.presentation {
            return Some(image.clone());
        }
        self.bitmap.as_ref()?;
        let (rgba, has_alpha) = self.straight_rgba_shared()?;
        let image = crate::render::CanvasImage::new(
            self.image_handle,
            self.bitmap_revision,
            crate::render::ImageResource {
                svg_source: None,
                width: self.width,
                height: self.height,
                has_alpha,
                rgba,
            },
        );
        self.presentation = Some(image.clone());
        Some(image)
    }
}

/// Whether every RGBA8 pixel of `rgba` has alpha 255. A bitwise AND over all of them (no early
/// exit), which the compiler vectorizes; the answer equals "all alpha bytes are 255".
fn opaque_alpha(rgba: &[u8]) -> bool {
    rgba.as_chunks::<4>()
        .0
        .iter()
        .fold(255u8, |all, pixel| all & pixel[3])
        == 255
}

// CSS Color 4 color-conversion algorithm, relative-colorimetric; all four
// predefined canvas spaces use D65. Linear P3 shares the sRGB transfer curve.
pub(crate) fn convert(mut rgb: [f32; 3], source: u8, destination: u8) -> [f32; 3] {
    if source == destination {
        return rgb;
    }
    let tag = |space| match space {
        1 => ColorSpaceTag::LinearSrgb,
        2 | 3 => ColorSpaceTag::DisplayP3,
        _ => ColorSpaceTag::Srgb,
    };
    if source == 3 {
        rgb = rgb.map(|v| {
            if v.abs() <= 0.0031308 {
                12.92 * v
            } else {
                v.signum() * (1.055 * v.abs().powf(1. / 2.4) - 0.055)
            }
        });
    }
    rgb = tag(source).convert(tag(destination), rgb);
    if destination == 3 {
        rgb = rgb.map(|v| {
            if v.abs() <= 0.04045 {
                v / 12.92
            } else {
                v.signum() * ((v.abs() + 0.055) / 1.055).powf(2.4)
            }
        });
    }
    rgb
}

/// How far a stroke reaches past its path in device space, along x and y.
/// The pen is applied under the current transform. Miter joins reach
/// miterLimit half-widths from the outline; square caps reach a diagonal
/// half-width.
fn stroke_reach(state: &State) -> (f64, f64) {
    let pen = &state.stroke;
    let reach = state.line_width
        * 0.5
        * if matches!(pen.line_join, sk::LineJoin::Miter | sk::LineJoin::MiterClip) {
            state.miter_limit.max(std::f64::consts::SQRT_2)
        } else {
            std::f64::consts::SQRT_2
        };
    let [a, b, c, d, _, _] = state.transform.as_coeffs();
    (reach * a.hypot(c), reach * b.hypot(d))
}

fn sk_transform(matrix: Affine) -> sk::Transform {
    let [a, b, c, d, e, f] = matrix.as_coeffs().map(|v| v as f32);
    sk::Transform::from_row(a, b, c, d, e, f)
}

pub(crate) fn needs_full_source(mode: sk::BlendMode) -> bool {
    matches!(
        mode,
        sk::BlendMode::Clear
            | sk::BlendMode::Source
            | sk::BlendMode::SourceIn
            | sk::BlendMode::SourceOut
            | sk::BlendMode::DestinationIn
            | sk::BlendMode::DestinationAtop
    )
}

fn composite_full(
    bitmap: &mut sk::Pixmap,
    layer: &sk::Pixmap,
    mode: sk::BlendMode,
    clip: Option<&sk::Mask>,
) {
    composite_region(bitmap, layer, 0, 0, mode, clip);
}

/// Composite a disjoint source region. Coverage interpolates the composited
/// result with the original destination, not merely the source alpha (important
/// for copy/source-in/etc.). Scratch copies are bounded by the source tile.
pub(crate) fn composite_region(
    bitmap: &mut sk::Pixmap,
    layer: &sk::Pixmap,
    left: u32,
    top: u32,
    mode: sk::BlendMode,
    clip: Option<&sk::Mask>,
) {
    debug_assert!(left + layer.width() <= bitmap.width());
    debug_assert!(top + layer.height() <= bitmap.height());
    let stride = bitmap.width() as usize;
    let width = layer.width() as usize;
    let height = layer.height() as usize;
    let original = clip.map(|_| {
        let mut saved = Vec::with_capacity(width * height * 4);
        for y in top as usize..top as usize + height {
            let start = (y * stride + left as usize) * 4;
            saved.extend_from_slice(&bitmap.data()[start..start + width * 4]);
        }
        saved
    });
    bitmap.draw_pixmap(
        left as i32,
        top as i32,
        layer.as_ref(),
        &sk::PixmapPaint {
            blend_mode: mode,
            ..Default::default()
        },
        sk::Transform::identity(),
        None,
    );
    if let (Some(clip), Some(original)) = (clip, original) {
        for (y, original) in original.chunks_exact(width * 4).enumerate() {
            let start = (top as usize + y) * stride + left as usize;
            let row = &mut bitmap.data_mut()[start * 4..(start + width) * 4];
            for ((out, original), &coverage) in row
                .as_chunks_mut::<4>()
                .0
                .iter_mut()
                .zip(original.as_chunks::<4>().0.iter())
                .zip(&clip.data()[start..start + width])
            {
                for channel in 0..4 {
                    out[channel] = ((out[channel] as u32 * coverage as u32
                        + original[channel] as u32 * (255 - coverage as u32)
                        + 127)
                        / 255) as u8;
                }
            }
        }
    }
}

fn sk_path(path: &BezPath) -> Option<sk::Path> {
    let mut out = sk::PathBuilder::new();
    for el in path.elements() {
        match *el {
            PathEl::MoveTo(p) => out.move_to(p.x as f32, p.y as f32),
            PathEl::LineTo(p) => out.line_to(p.x as f32, p.y as f32),
            PathEl::QuadTo(a, p) => out.quad_to(a.x as f32, a.y as f32, p.x as f32, p.y as f32),
            PathEl::CurveTo(a, b, p) => out.cubic_to(
                a.x as f32, a.y as f32, b.x as f32, b.y as f32, p.x as f32, p.y as f32,
            ),
            PathEl::ClosePath => out.close(),
        }
    }
    out.finish()
}

pub(crate) fn blend(name: &str) -> Option<sk::BlendMode> {
    use sk::BlendMode::*;
    Some(match name {
        "source-over" => SourceOver,
        "destination-over" => DestinationOver,
        "source-in" => SourceIn,
        "destination-in" => DestinationIn,
        "source-out" => SourceOut,
        "destination-out" => DestinationOut,
        "source-atop" => SourceAtop,
        "destination-atop" => DestinationAtop,
        "clear" => Clear,
        "copy" => Source,
        "xor" => Xor,
        "lighter" => Plus,
        "multiply" => Multiply,
        "screen" => Screen,
        "overlay" => Overlay,
        "darken" => Darken,
        "lighten" => Lighten,
        "color-dodge" => ColorDodge,
        "color-burn" => ColorBurn,
        "hard-light" => HardLight,
        "soft-light" => SoftLight,
        "difference" => Difference,
        "exclusion" => Exclusion,
        "hue" => Hue,
        "saturation" => Saturation,
        "color" => Color,
        "luminosity" => Luminosity,
        _ => return None,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The full-canvas text layer that bounded layers replace.
    fn draw_text_full_layer(
        canvas: &mut Canvas,
        text: &crate::canvas_text::PreparedText,
        n: &[f64],
        stroke: bool,
    ) {
        let mut layer = sk::Pixmap::new(canvas.width, canvas.height).unwrap();
        Canvas::text_source(&mut layer, &canvas.state, text, n, stroke, Affine::IDENTITY);
        let mode = blend(&canvas.state.composite).unwrap_or_default();
        let clip = canvas.state.clip.clone();
        composite_full(
            canvas.bitmap.as_mut().unwrap().pixmap_mut().unwrap(),
            &layer,
            mode,
            clip.as_deref(),
        );
    }

    /// HTML #dom-context-2d-putimagedata ("put pixels"): the 8-bit sRGB path premultiplies by
    /// the integer alpha. It must equal the float formula for every channel/alpha pair, with
    /// and without a canvas alpha channel, clipped by a dirty rectangle and a destination offset.
    #[test]
    fn put_image_data_integer_premultiply_matches_the_float_formula() {
        let (width, height) = (37u32, 23u32);
        let mut bytes = Vec::with_capacity((width * height * 4) as usize);
        let mut seed = 0x9e3779b9u32;
        for i in 0..width * height {
            seed = seed.wrapping_mul(1664525).wrapping_add(1013904223);
            // Cover every alpha against every channel value over the whole image.
            let alpha = (i % 256) as u8;
            let c = (seed >> 24) as u8;
            bytes.extend_from_slice(&[c, (i / 3 % 256) as u8, 255 - c, alpha]);
        }
        for alpha_channel in [true, false] {
            let mut canvas = Canvas::new(40, 30, alpha_channel).unwrap();
            // dx, dy, dirty x, y, w, h (negative extents flip), then half = false, sRGB.
            let n = [3., 2., 5., -4., 20., 30.];
            canvas.put(&bytes, width, height, &n, false, 0);
            let reference = |c: u8, a: u8| {
                let alpha = if alpha_channel { a } else { 255 };
                ((c as f32 / 255. * alpha as f32).round()) as u8
            };
            let (dx, dy) = (3i64, 2i64);
            // Dirty x = 5, y = -4 (clipped to the image and the destination offset).
            let x0 = 5i64.max(-dx);
            let y0 = 0i64.max(-dy);
            let x1 = (5 + 20).min(width as i64).min(40 - dx);
            let y1 = (-4 + 30).min(height as i64).min(30 - dy);
            let pixels = canvas.bitmap.as_ref().unwrap().data().to_vec();
            let mut written = 0;
            for sy in y0..y1 {
                for sx in x0..x1 {
                    let source = ((sy * width as i64 + sx) * 4) as usize;
                    let target = (((sy + dy) * 40 + sx + dx) * 4) as usize;
                    let px = &bytes[source..source + 4];
                    let a = if alpha_channel { px[3] } else { 255 };
                    let expected = [
                        reference(px[0], px[3]),
                        reference(px[1], px[3]),
                        reference(px[2], px[3]),
                        a,
                    ];
                    assert_eq!(&pixels[target..target + 4], &expected, "({sx},{sy})");
                    written += 1;
                }
            }
            assert!(written > 100, "the dirty rectangle covers pixels");
            // Pixels outside the destination rectangle stay transparent (or opaque black).
            let untouched = &pixels[..4];
            assert_eq!(
                untouched,
                if alpha_channel {
                    [0, 0, 0, 0]
                } else {
                    [0, 0, 0, 255]
                }
            );
        }
    }

    /// The presentation image is the straight-alpha RGBA of the bitmap, whichever of the
    /// copy (opaque rows) and demultiply (translucent rows) paths each row takes.
    #[test]
    fn presentation_image_equals_the_straight_alpha_read_back() {
        let (width, height) = (33u32, 17u32);
        let mut bytes = Vec::new();
        for i in 0..width * height {
            let row = i / width;
            // Rows 3 and 9 are translucent, the rest opaque; row 5 mixes both.
            let alpha = match row {
                3 | 9 => (i * 37 % 251) as u8,
                5 if i % 2 == 0 => 128,
                _ => 255,
            };
            bytes.extend_from_slice(&[(i * 7) as u8, (i * 13) as u8, (i * 29) as u8, alpha]);
        }
        let mut canvas = Canvas::new(width, height, true).unwrap();
        canvas.put(
            &bytes,
            width,
            height,
            &[0., 0., 0., 0., width as f64, height as f64],
            false,
            0,
        );
        let read = canvas.get(0, 0, width, height).unwrap();
        let image = canvas.image().unwrap();
        assert_eq!(&*image.image.rgba, &read[..]);
        assert!(image.image.has_alpha);
        // A fully opaque frame presents as opaque pixels and the same bytes.
        let opaque: Vec<u8> = bytes
            .as_chunks::<4>()
            .0
            .iter()
            .flat_map(|p| [p[0], p[1], p[2], 255])
            .collect();
        let mut canvas = Canvas::new(width, height, true).unwrap();
        canvas.put(
            &opaque,
            width,
            height,
            &[0., 0., 0., 0., width as f64, height as f64],
            false,
            0,
        );
        let image = canvas.image().unwrap();
        assert_eq!(&*image.image.rgba, &opaque[..]);
        assert!(!image.image.has_alpha);
    }

    #[test]
    fn bounded_text_layers_paint_exactly_what_full_canvas_layers_paint() {
        #[derive(Clone, Copy)]
        struct Case {
            font: &'static str,
            text: &'static str,
            transform: Affine,
            n: &'static [f64],
            stroke: Option<(f32, sk::LineJoin, f32)>,
            align: &'static str,
            alpha: f32,
            composite: &'static str,
            clip: bool,
        }
        let base = Case {
            font: "24px sans-serif",
            text: "Ag Wy\u{fc}\u{301}",
            transform: Affine::IDENTITY,
            n: &[20., 60.],
            stroke: None,
            align: "start",
            alpha: 1.,
            composite: "source-over",
            clip: false,
        };
        let cases = [
            Case { ..base },
            Case {
                font: "italic bold 30px serif",
                transform: Affine::rotate(0.7),
                n: &[60., 10.],
                ..base
            },
            Case {
                transform: Affine::skew(0.6, 0.2) * Affine::scale(1.7),
                n: &[5., 30.],
                ..base
            },
            Case {
                n: &[20., 60., 40.],
                align: "center",
                ..base
            },
            Case {
                stroke: Some((9., sk::LineJoin::Miter, 10.)),
                font: "40px serif",
                text: "VAMW",
                ..base
            },
            Case {
                stroke: Some((6., sk::LineJoin::Round, 4.)),
                transform: Affine::scale_non_uniform(2., 0.5),
                ..base
            },
            Case {
                n: &[30., 10.],
                align: "right",
                ..base
            },
            Case {
                n: &[150., 125.],
                ..base
            },
            Case {
                alpha: 0.5,
                composite: "multiply",
                ..base
            },
            Case {
                composite: "xor",
                clip: true,
                ..base
            },
            Case {
                composite: "source-in",
                ..base
            },
        ];
        for (index, case) in cases.iter().enumerate() {
            let mut bounded = Canvas::new(160, 120, true).unwrap();
            let mut full = Canvas::new(160, 120, true).unwrap();
            let mut untouched = Canvas::new(160, 120, true).unwrap();
            for canvas in [&mut bounded, &mut full, &mut untouched] {
                canvas.state.text.set_test_font(case.font);
                canvas.state.text.align = case.align.into();
                canvas.state.transform = case.transform;
                canvas.state.alpha = case.alpha;
                canvas.state.composite = case.composite.into();
                canvas.state.fill = [0.1, 0.4, 0.8, 0.9];
                canvas.state.stroke_color = [0.7, 0.2, 0.1, 1.];
                if let Some((width, join, miter)) = case.stroke {
                    canvas.state.set_line_width(f64::from(width));
                    canvas.state.stroke.line_join = join;
                    canvas.state.set_miter_limit(f64::from(miter));
                }
                if case.clip {
                    let mut mask = sk::Mask::new(160, 120).unwrap();
                    mask.fill_path(
                        &sk::PathBuilder::from_circle(70., 55., 40.).unwrap(),
                        sk::FillRule::Winding,
                        true,
                        sk::Transform::identity(),
                    );
                    canvas.state.clip = Some(Arc::new(mask));
                }
                canvas
                    .bitmap
                    .as_mut()
                    .unwrap()
                    .pixmap_mut()
                    .unwrap()
                    .fill(sk::Color::from_rgba8(200, 180, 40, 160));
            }
            let text = bounded
                .state
                .text
                .prepare(case.text, &crate::canvas_text::TextEnvironment::default());
            bounded.draw_text(&text, case.n, case.stroke.is_some());
            draw_text_full_layer(&mut full, &text, case.n, case.stroke.is_some());
            let (bounded, full) = (bounded.bitmap.unwrap(), full.bitmap.unwrap());
            assert!(
                full.data() != untouched.bitmap.unwrap().data(),
                "case {index} painted nothing"
            );
            assert!(bounded.data() == full.data(), "case {index} differs");
        }
    }
}
