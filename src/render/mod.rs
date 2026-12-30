//! Renderer-neutral graphical display data.
//!
//! Browser/layout code emits logical geometry and simple paint primitives.
//! Backends own device scaling and raster/GPU resources. Vello-specific types
//! are confined to [`vello_cpu`] and [`vello_hybrid`]. Vello CPU is the
//! deterministic reference/fallback; Hybrid consumes the same [`Scene`] and
//! owns wgpu surface/device recovery without feeding capabilities back into
//! DOM, style, layout, hit testing, or paint-order construction.

use std::collections::{HashMap, HashSet};
use std::sync::{Arc, RwLock};

use crate::core::{BrowserSnapshot, CssPoint, CssSize, PhysicalSize, ViewportMetrics};
use crate::doc::Link;

mod command_panel;
mod context_menu;
pub mod documents;
pub mod drag;
#[cfg(test)]
mod editor_scopes_tests;
pub mod filter_graph;
mod frame_images;
pub mod headless;
pub(crate) mod hit_geometry;
pub use hit_geometry::HitGeometry;
mod hit_index;
mod observer_clip;
pub(crate) use observer_clip::observer_clip_bounds;
pub(crate) mod matrix3d;
pub(crate) mod media_controls;
pub mod picker;
pub mod selection;
mod tab_strip;
mod touch_input;
mod unload_prompt;
pub use command_panel::{CommandPanelGeometry, CommandResponse};
pub use context_menu::{ContextMenuGeometry, ContextMenuIcon, ContextMenuItem, paint_context_menu};
pub use filter_graph::FilterGraph;
pub(crate) use hit_index::PageHitIndex;
pub use selection::{
    HighlightPaint, PageSelection, RunSelection, SelectionSegments, TextSourceSpan,
};
pub use tab_strip::{
    TAB_STRIP_HEIGHT, TabStripGeometry, TabStripPart, TabStripState, TabStripTab, paint_tab_strip,
};
pub use touch_input::TouchTarget;
pub use unload_prompt::{
    UnloadPromptButton, UnloadPromptGeometry, UnloadPromptState, paint_unload_prompt,
};
pub mod vello_cpu;
pub mod vello_hybrid;
mod video_gpu;

#[cfg(test)]
mod effect_raster_tests;
#[cfg(test)]
mod image_raster_tests;
#[cfg(test)]
mod mask_raster_tests;
#[cfg(test)]
mod text_raster_tests;
#[cfg(test)]
mod video_raster_tests;

#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub struct CssRect {
    pub x: f32,
    pub y: f32,
    pub width: f32,
    pub height: f32,
}

impl CssRect {
    pub const fn new(x: f32, y: f32, width: f32, height: f32) -> Self {
        Self {
            x,
            y,
            width,
            height,
        }
    }

    pub fn contains(self, point: CssPoint) -> bool {
        point.x >= self.x
            && point.y >= self.y
            && point.x < self.x + self.width
            && point.y < self.y + self.height
    }

    pub fn translate(self, dx: f32, dy: f32) -> Self {
        Self::new(self.x + dx, self.y + dy, self.width, self.height)
    }
}

/// The initial `color` (CSS Color 4 #propdef-color: CanvasText). Gecko,
/// Blink and WebKit render CanvasText as black in the light color scheme,
/// and 3D border relief special-cases exactly that black.
pub const CANVAS_TEXT: PaintColor = PaintColor::Rgba(0, 0, 0, 255);

/// Small initial palette. It remains TRust-owned so backend color APIs do not
/// escape the adapter; arbitrary page colors can extend this display contract.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum PaintColor {
    Window,
    Chrome,
    Content,
    Surface,
    Muted,
    Foreground,
    Accent,
    Loading,
    Rgba(u8, u8, u8, u8),
}

/// A TRust-owned 2D affine matrix in CSS coordinates. Its six coefficients
/// follow CSS/DOMMatrix order: `[a b c d e f]`, mapping `(x,y)` to
/// `(a*x+c*y+e, b*x+d*y+f)`.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Affine2d(pub [f32; 6]);

impl Affine2d {
    pub const IDENTITY: Self = Self([1.0, 0.0, 0.0, 1.0, 0.0, 0.0]);

    pub const fn translate(x: f32, y: f32) -> Self {
        Self([1.0, 0.0, 0.0, 1.0, x, y])
    }

    pub const fn scale(x: f32, y: f32) -> Self {
        Self([x, 0.0, 0.0, y, 0.0, 0.0])
    }

    /// Matrix product `self * rhs`, matching CSS transform-list
    /// post-multiplication.
    pub fn then(self, rhs: Self) -> Self {
        let [a, b, c, d, e, f] = self.0;
        let [g, h, i, j, k, l] = rhs.0;
        Self([
            a * g + c * h,
            b * g + d * h,
            a * i + c * j,
            b * i + d * j,
            a * k + c * l + e,
            b * k + d * l + f,
        ])
    }

    pub fn is_identity(self) -> bool {
        self == Self::IDENTITY
    }

    pub fn map_point(self, point: CssPoint) -> CssPoint {
        let [a, b, c, d, e, f] = self.0;
        CssPoint::new(a * point.x + c * point.y + e, b * point.x + d * point.y + f)
    }

    pub fn inverse(self) -> Option<Self> {
        let [a, b, c, d, e, f] = self.0;
        let determinant = a * d - b * c;
        if !determinant.is_finite() || determinant.abs() < 1.0e-8 {
            return None;
        }
        let inverse = determinant.recip();
        Some(Self([
            d * inverse,
            -b * inverse,
            -c * inverse,
            a * inverse,
            (c * f - d * e) * inverse,
            (b * e - a * f) * inverse,
        ]))
    }
}

impl Default for Affine2d {
    fn default() -> Self {
        Self::IDENTITY
    }
}

#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub struct CornerRadii {
    /// Horizontal and vertical radius for TL, TR, BR, BL.
    pub corners: [(f32, f32); 4],
}

#[derive(Clone, Debug, PartialEq)]
pub enum PathElement {
    MoveTo(CssPoint),
    LineTo(CssPoint),
    QuadTo(CssPoint, CssPoint),
    CurveTo(CssPoint, CssPoint, CssPoint),
    Close,
}

#[derive(Clone, Debug, PartialEq)]
pub enum PaintShape {
    Rect(CssRect),
    RoundedRect {
        rect: CssRect,
        radii: CornerRadii,
    },
    Path(Vec<PathElement>),
    Polygon {
        points: Vec<CssPoint>,
        evenodd: bool,
    },
    /// Clip geometry beyond one nonzero outline (CSS Masking 1
    /// #the-clip-path, #ClipPathElement): an even-odd path, the union of a
    /// `clipPath`'s children, or its intersection with a nested clip.
    Geometry(Arc<ClipGeometry>),
}

/// CSS Masking 1 #ClipPathElement: "the silhouettes of the child elements
/// are logically OR'd together", each by its own `clip-rule`, and a clipping
/// path referenced by the `clipPath` (or by one of its children) intersects
/// it (or that child).
#[derive(Clone, Debug, PartialEq)]
pub enum ClipGeometry {
    Path {
        elements: Vec<PathElement>,
        evenodd: bool,
    },
    Union(Vec<ClipGeometry>),
    Intersection(Vec<ClipGeometry>),
}

impl ClipGeometry {
    /// The outline when this geometry is one path, which backends clip to
    /// natively; anything else is clipped by coverage.
    pub fn single_path(&self) -> Option<(&[PathElement], bool)> {
        match self {
            Self::Path { elements, evenodd } => Some((elements, *evenodd)),
            Self::Union(parts) | Self::Intersection(parts) if parts.len() == 1 => {
                parts[0].single_path()
            }
            _ => None,
        }
    }

    /// Conservative bounds: `None` when the geometry covers nothing.
    pub fn bounds(&self) -> Option<CssRect> {
        match self {
            Self::Path { elements, .. } => path_bounds(elements),
            Self::Union(parts) => parts.iter().filter_map(Self::bounds).reduce(union_rect),
            Self::Intersection(parts) => {
                let mut bounds = parts.first()?.bounds()?;
                for part in &parts[1..] {
                    bounds = intersect_css_rect(bounds, part.bounds()?)?;
                }
                Some(bounds)
            }
        }
    }

    /// Whether `point` is inside, evaluating each path's fill rule.
    pub fn contains(&self, point: CssPoint) -> bool {
        match self {
            Self::Path { elements, evenodd } => {
                let winding = path_winding(elements, point);
                if *evenodd {
                    winding % 2 != 0
                } else {
                    winding != 0
                }
            }
            Self::Union(parts) => parts.iter().any(|part| part.contains(point)),
            Self::Intersection(parts) => {
                !parts.is_empty() && parts.iter().all(|part| part.contains(point))
            }
        }
    }

    fn retained_bytes(&self) -> usize {
        match self {
            Self::Path { elements, .. } => elements.capacity() * std::mem::size_of::<PathElement>(),
            Self::Union(parts) | Self::Intersection(parts) => parts
                .iter()
                .map(Self::retained_bytes)
                .sum::<usize>()
                .saturating_add(parts.capacity() * std::mem::size_of::<Self>()),
        }
    }
}

fn path_bounds(elements: &[PathElement]) -> Option<CssRect> {
    css_point_bounds(elements.iter().flat_map(|element| {
        match element {
            PathElement::MoveTo(point) | PathElement::LineTo(point) => [Some(*point), None, None],
            PathElement::QuadTo(a, b) => [Some(*a), Some(*b), None],
            PathElement::CurveTo(a, b, c) => [Some(*a), Some(*b), Some(*c)],
            PathElement::Close => [None, None, None],
        }
        .into_iter()
        .flatten()
    }))
}

/// SVG 2 #FillRuleProperty and CSS Masking 1 #clipping-paths. Split
/// curves at their extrema for ray crossings. A two-element borrowed
/// path lets kurbo evaluate each segment without an allocation. Close
/// all open subpaths for filling, including the last.
fn path_winding(elements: &[PathElement], point: CssPoint) -> i32 {
    use ::vello_cpu::kurbo::{PathEl, Point, Shape};
    let position = |p: CssPoint| Point::new(f64::from(p.x), f64::from(p.y));
    let sample = position(point);
    let mut winding = 0;
    let mut start = None;
    let mut current = Point::ZERO;
    let mut edge = |a, b| {
        winding += [PathEl::MoveTo(a), b].as_slice().winding(sample);
    };
    for element in elements {
        match *element {
            PathElement::MoveTo(p) => {
                let p = position(p);
                if let Some(first) = start.replace(p) {
                    edge(current, PathEl::LineTo(first));
                }
                current = p;
            }
            PathElement::LineTo(p) => {
                start.get_or_insert(current);
                let p = position(p);
                edge(current, PathEl::LineTo(p));
                current = p;
            }
            PathElement::QuadTo(a, p) => {
                start.get_or_insert(current);
                let p = position(p);
                edge(current, PathEl::QuadTo(position(a), p));
                current = p;
            }
            PathElement::CurveTo(a, b, p) => {
                start.get_or_insert(current);
                let p = position(p);
                edge(current, PathEl::CurveTo(position(a), position(b), p));
                current = p;
            }
            PathElement::Close => {
                if let Some(first) = start.take() {
                    edge(current, PathEl::LineTo(first));
                    current = first;
                }
            }
        }
    }
    if let Some(first) = start {
        edge(current, PathEl::LineTo(first));
    }
    winding
}

#[derive(Clone, Copy, Debug, PartialEq)]
pub struct GradientStop {
    pub offset: f32,
    /// Preserve the original color space and missing components until
    /// interpolation; mapping stops to sRGB first changes the gradient.
    pub color: color::DynamicColor,
}

#[derive(Clone, Copy, Debug, PartialEq)]
pub struct GradientInterpolation {
    pub space: color::ColorSpaceTag,
    pub hue: color::HueDirection,
}

impl Default for GradientInterpolation {
    fn default() -> Self {
        // CSS Images 4 #coloring-gradient-line / CSS Color 4 #interpolation.
        Self {
            space: color::ColorSpaceTag::Oklab,
            hue: color::HueDirection::Shorter,
        }
    }
}

#[derive(Clone, Debug, PartialEq)]
pub enum PaintBrush {
    Solid(PaintColor),
    /// The stops run from `start` to `end`, padded beyond them, or tiled
    /// along the line when `repeat` (CSS Images 3 #repeating-gradients).
    LinearGradient {
        start: CssPoint,
        end: CssPoint,
        stops: Vec<GradientStop>,
        interpolation: GradientInterpolation,
        repeat: bool,
    },
    /// The stops run from `start_radius` to `radius` along the horizontal
    /// ray; `aspect` scales the vertical radii of the elliptical shape.
    RadialGradient {
        center: CssPoint,
        start_radius: f32,
        radius: f32,
        aspect: f32,
        stops: Vec<GradientStop>,
        interpolation: GradientInterpolation,
        repeat: bool,
    },
    /// The stops run clockwise around `center` from `start_angle` to
    /// `end_angle` (radians), measured from the gradient's 0deg ray: up,
    /// turned clockwise by `rotation` (CSS Images 4 #conic-gradients).
    /// Outside that range they are padded, or tiled around when `repeat`.
    ConicGradient {
        center: CssPoint,
        rotation: f32,
        start_angle: f32,
        end_angle: f32,
        stops: Vec<GradientStop>,
        interpolation: GradientInterpolation,
        repeat: bool,
    },
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum LineCap {
    Butt,
    Round,
    Square,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum LineJoin {
    Miter,
    Round,
    Bevel,
}

#[derive(Clone, Debug, PartialEq)]
pub struct StrokeStyle {
    pub width: f32,
    pub dash: Vec<f32>,
    pub dash_offset: f32,
    pub cap: LineCap,
    pub join: LineJoin,
}

impl StrokeStyle {
    pub fn solid(width: f32) -> Self {
        Self {
            width,
            dash: Vec::new(),
            dash_offset: 0.0,
            cap: LineCap::Butt,
            join: LineJoin::Round,
        }
    }
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum BlendMode {
    #[default]
    Normal,
    Multiply,
    Screen,
    Overlay,
    Darken,
    Lighten,
    ColorDodge,
    ColorBurn,
    HardLight,
    SoftLight,
    Difference,
    Exclusion,
    Hue,
    Saturation,
    Color,
    Luminosity,
    /// CSS Compositing 2 #mix-blend-mode `plus-lighter`: no blending, and the
    /// plus-lighter Porter-Duff operator (#porterduffcompositingoperators_plus_lighter)
    /// in place of source-over: `co = min(1, αs·Cs + αb·Cb)`.
    PlusLighter,
}

/// CSS Compositing 1 #porterduffcompositingoperators: how a group's pixels
/// combine with the backdrop inside its parent group. Masking is the only
/// user of the operators other than source-over: CSS Masking 1 #MaskValues
/// multiplies the masked group by the mask's alpha (destination-in), and
/// #the-mask-composite combines mask layers with the others.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum CompositeOperator {
    /// #porterduffcompositingoperators_srcover (and `mask-composite: add`).
    #[default]
    SourceOver,
    /// #porterduffcompositingoperators_srcin (`mask-composite: intersect`).
    SourceIn,
    /// #porterduffcompositingoperators_srcout (`mask-composite: subtract`).
    SourceOut,
    /// #porterduffcompositingoperators_dstin: the backdrop's alpha is
    /// multiplied by the group's, and its color is kept.
    DestinationIn,
    /// #porterduffcompositingoperators_xor (`mask-composite: exclude`).
    Xor,
}

#[derive(Clone, Debug, PartialEq)]
pub struct CompositingLayer {
    pub opacity: f32,
    pub blend: BlendMode,
    /// Ordered CSS filter functions, applied before group opacity.
    pub filters: Arc<[CssFilter]>,
    /// The Porter-Duff operator that composites the group, with `blend` as
    /// its mixing function.
    pub compose: CompositeOperator,
    /// A paint-only clip in the layer's local coordinates: group pixels
    /// outside it are discarded. Unlike `PushClip` it does not restrict hit
    /// testing, as CSS Masking 1 #the-mask-image-rendering-model requires
    /// for a mask (whose painting areas this bounds).
    pub clip: Option<CssRect>,
    /// Filter Effects 2 #BackdropFilterProperty: the filtered Backdrop Root
    /// Image, clipped to the element's border box, painted first inside this
    /// group (and therefore under its filters, mask and opacity).
    pub backdrop: Option<Arc<BackdropFilter>>,
    /// Filter Effects 2 #BackdropRoot: this group's element is a Backdrop
    /// Root, so backdrop filters inside it see only content painted within
    /// the group.
    pub backdrop_root: bool,
}

/// One element's `backdrop-filter` (Filter Effects 2 #backdrop-filter-operation).
#[derive(Clone, Debug, PartialEq)]
pub struct BackdropFilter {
    /// The `<filter-value-list>`, resolved like `filter`.
    pub filters: Arc<[CssFilter]>,
    /// The border box, including border-radius, in the layer's coordinates.
    pub shape: PaintShape,
}

impl CompositingLayer {
    /// A source-over group with this opacity, blend mode and filters.
    pub fn new(opacity: f32, blend: BlendMode, filters: Arc<[CssFilter]>) -> Self {
        Self {
            opacity,
            blend,
            filters,
            compose: CompositeOperator::SourceOver,
            clip: None,
            backdrop: None,
            backdrop_root: false,
        }
    }

    /// Whether a backend must rasterize this group's content offscreen and
    /// filter it on the CPU (an SVG filter reference) instead of using its
    /// native filter layers.
    pub fn needs_offscreen_filters(&self) -> bool {
        self.filters
            .iter()
            .any(|filter| matches!(filter, CssFilter::Graph(_)))
    }
}

/// One CSS Filter Effects 1 filter function, in the element's local CSS px.
#[derive(Clone, Debug, PartialEq)]
pub enum CssFilter {
    /// A straight-alpha sRGB color matrix, clamped after it applies.
    ColorMatrix([f32; 20]),
    /// A Gaussian blur of this standard deviation.
    Blur(f32),
    /// The input's alpha, offset, blurred and colored, under the input.
    DropShadow {
        dx: f32,
        dy: f32,
        std_deviation: f32,
        color: PaintColor,
    },
    /// A reference to an SVG `filter` element, resolved for the element
    /// (Filter Effects 1 #FilterProperty `<url>`).
    Graph(Arc<FilterGraph>),
    /// An unresolved `<url>` filter reference (its fragment). Graphical
    /// paint resolves it into `Graph`; backends ignore it.
    Reference(Arc<str>),
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct ImageHandle(pub u64);

impl ImageHandle {
    /// Deterministic FNV-1a key. The source string is retained once alongside
    /// this key in `ImageRequest`, while draw operations carry only the handle.
    pub fn for_source(source: &str) -> Self {
        let mut hash = 0xcbf2_9ce4_8422_2325u64;
        for byte in source.as_bytes() {
            hash ^= u64::from(*byte);
            hash = hash.wrapping_mul(0x0000_0100_0000_01b3);
        }
        // Keep author-controlled URLs disjoint from internal canvas identities.
        Self(hash & !(1 << 63))
    }

    pub(crate) fn for_canvas() -> Self {
        static NEXT: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(1);
        Self((1 << 63) | NEXT.fetch_add(1, std::sync::atomic::Ordering::Relaxed))
    }

    /// The current frame of the media player surface `surface`
    /// (`crate::media::player::surface`): a video element's paint source.
    pub(crate) fn for_video(surface: u64) -> Self {
        Self((1 << 63) | (1 << 62) | (surface & ((1 << 62) - 1)))
    }

    /// The media surface a video handle names.
    pub fn video_surface(self) -> Option<u64> {
        (self.0 >> 62 == 0b11).then_some(self.0 & ((1 << 62) - 1))
    }
}

/// The serial of the frame a video handle's surface shows now (its image
/// revision), while its player exists.
pub fn video_frame_serial(handle: ImageHandle) -> Option<u64> {
    crate::media::player::surface(handle.video_surface()?).map(|surface| surface.serial())
}

/// A video element's current frame as an image: converted to RGBA once per
/// frame (keyed by surface and frame serial) and shared by every draw of it.
#[cfg(test)]
pub(crate) fn video_frame_image(handle: ImageHandle) -> Option<(ImageResource, u64)> {
    let surface_id = handle.video_surface()?;
    let surface = crate::media::player::surface(surface_id)?;
    let (frame, serial) = surface.current()?;
    video_frame_pixels(surface_id, &frame, serial).map(|image| (image, serial))
}

fn video_frame_pixels(
    surface_id: u64,
    frame: &crate::media::frame::VideoFrame,
    serial: u64,
) -> Option<ImageResource> {
    use std::sync::{Mutex, OnceLock};
    type Cache = Mutex<HashMap<u64, (u64, ImageResource)>>;
    static CACHE: OnceLock<Cache> = OnceLock::new();
    let cache = CACHE.get_or_init(Default::default);
    if let Some((cached_serial, image)) = cache.lock().ok()?.get(&surface_id)
        && *cached_serial == serial
    {
        return Some(image.clone());
    }
    let (rgba, width, height) = frame.to_rgba(1)?;
    let image = ImageResource {
        svg_source: None,
        width,
        height,
        rgba: Arc::from(rgba),
        has_alpha: false,
    };
    let mut cache = cache.lock().ok()?;
    // Forget surfaces whose players are gone.
    cache.retain(|id, _| *id == surface_id || crate::media::player::surface(*id).is_some());
    cache.insert(surface_id, (serial, image.clone()));
    Some(image)
}

impl PagePaint {
    /// Whether scene composition must advance a document paint timeline even
    /// when no DOM/layout mutation occurred (CSS Animations or `<marquee>`).
    pub fn has_css_animations(&self) -> bool {
        let has = |commands: &[Primitive]| {
            commands.iter().any(|command| {
                matches!(
                    command,
                    Primitive::BeginCssAnimation(_) | Primitive::BeginMarquee(_)
                )
            })
        };
        has(&self.primitives)
            || has(&self.fixed_under_primitives)
            || has(&self.fixed_primitives)
            || self.top_layer.iter().any(|entry| has(&entry.primitives))
    }

    /// The document timeline's current time (seconds) now, when a page actor
    /// timed this paint's animations; `None` leaves the frontend to start a
    /// timeline for a script-free document when it first presents it.
    pub fn timeline_seconds(&self) -> Option<f32> {
        let origin = self.timeline_origin_ms?;
        Some(((crate::performance::now_ms() - origin) / 1000.0).max(0.0) as f32)
    }

    /// How many seconds after `elapsed_seconds` on the document timeline the
    /// paint next changes: `Some(0.0)` while a CSS animation is in play or a
    /// marquee moves, the time until a delayed animation's active phase
    /// begins, and `None` once nothing can change without a new paint.
    ///
    /// Web Animations 1 #animation-effect-phases-and-states: only an effect
    /// in its active phase has an active time that changes each frame. In the
    /// after phase its value is constant (filled or absent), and a before
    /// phase ends at the before-active boundary time. Each running animation
    /// plays at rate 1 from its own start time, and a paused one holds its
    /// current time, so a paused animation never needs a frame.
    pub fn css_animation_wake(&self, elapsed_seconds: f32) -> Option<f32> {
        let mut wake: Option<f32> = None;
        let mut visit = |commands: &[Primitive]| {
            for command in commands {
                let next = match command {
                    Primitive::BeginCssAnimation(scope) => scope
                        .animations
                        .iter()
                        .filter_map(|animation| css_animation_wake(animation, elapsed_seconds))
                        .chain(
                            scope
                                .composition
                                .as_ref()
                                .and_then(|composition| {
                                    composition
                                        .stack
                                        .transition_wake(f64::from(elapsed_seconds))
                                })
                                .map(|wake| wake as f32),
                        )
                        .reduce(f32::min),
                    Primitive::BeginMarquee(scope) => scope.running.then_some(0.0),
                    _ => None,
                };
                if let Some(next) = next {
                    wake = Some(wake.map_or(next, |wake| wake.min(next)));
                }
            }
        };
        visit(&self.primitives);
        visit(&self.fixed_under_primitives);
        visit(&self.fixed_primitives);
        for entry in &self.top_layer {
            visit(&entry.primitives);
        }
        wake
    }

    // The TRust JS host visitor consumes this inventory.
    pub(crate) fn retained_memory(&self) -> (usize, bool) {
        let PagePaint {
            width,
            height,
            user_scroll_size,
            background,
            lines,
            primitives,
            fixed_under_primitives,
            fixed_primitives,
            fixed_interleaved,
            top_layer,
            browser_media,
            media_targets,
            image_requests,
            image_owners,
            canvas_images,
            scroll_containers,
            sticky_constraints,
            timeline_origin_ms,
            replaced_images,
        } = self;
        let _ = (
            width,
            height,
            user_scroll_size,
            timeline_origin_ms,
            background,
            fixed_interleaved,
        );
        let mut bytes = lines
            .capacity()
            .saturating_mul(std::mem::size_of::<PaintLine>())
            .saturating_add(
                primitives
                    .capacity()
                    .saturating_mul(std::mem::size_of::<Primitive>()),
            )
            .saturating_add(
                fixed_under_primitives
                    .capacity()
                    .saturating_mul(std::mem::size_of::<Primitive>()),
            )
            .saturating_add(
                fixed_primitives
                    .capacity()
                    .saturating_mul(std::mem::size_of::<Primitive>()),
            )
            .saturating_add(
                top_layer
                    .capacity()
                    .saturating_mul(std::mem::size_of::<TopLayerEntry>()),
            )
            .saturating_add(
                image_requests
                    .capacity()
                    .saturating_mul(std::mem::size_of::<ImageRequest>()),
            )
            .saturating_add(
                image_owners
                    .capacity()
                    .saturating_mul(size_of::<ImageOwner>()),
            )
            .saturating_add(
                scroll_containers
                    .capacity()
                    .saturating_mul(std::mem::size_of::<ScrollContainer>()),
            )
            .saturating_add(
                scroll_containers
                    .iter()
                    .map(|c| c.ancestors.capacity() * std::mem::size_of::<usize>())
                    .sum::<usize>(),
            )
            .saturating_add(
                sticky_constraints
                    .capacity()
                    .saturating_mul(std::mem::size_of::<StickyConstraint>()),
            )
            .saturating_add(
                replaced_images
                    .capacity()
                    .saturating_mul(std::mem::size_of::<usize>() * 2),
            )
            .saturating_add(
                media_targets
                    .values()
                    .map(|url| std::mem::size_of::<(usize, url::Url)>() + url.as_str().len())
                    .sum::<usize>(),
            );
        let mut opaque = false;
        bytes = bytes.saturating_add(browser_media.capacity() * std::mem::size_of::<Primitive>());
        for commands in [
            primitives,
            fixed_under_primitives,
            fixed_primitives,
            browser_media,
        ] {
            for command in commands {
                let (retained, command_opaque) = command.retained_memory();
                bytes = bytes.saturating_add(retained);
                opaque |= command_opaque;
            }
        }
        for entry in top_layer {
            let TopLayerEntry { fixed, primitives } = entry;
            let _ = fixed;
            bytes = bytes.saturating_add(primitives.capacity() * std::mem::size_of::<Primitive>());
            for command in primitives {
                let (retained, command_opaque) = command.retained_memory();
                bytes = bytes.saturating_add(retained);
                opaque |= command_opaque;
            }
        }
        for request in image_requests {
            bytes = bytes.saturating_add(request.source.capacity());
        }
        bytes = bytes
            .saturating_add(canvas_images.capacity() * std::mem::size_of::<(usize, CanvasImage)>());
        for (_, canvas) in canvas_images {
            // Conservative, as with retained glyph/image resources: the live
            // DOM and an older paint may also hold these immutable Arcs.
            bytes = bytes.saturating_add(canvas.retained_bytes());
        }
        (bytes, opaque)
    }
}

impl PaintShape {
    pub(crate) fn retained_bytes(&self) -> usize {
        match self {
            PaintShape::Polygon { points, .. } => {
                points.capacity() * std::mem::size_of::<CssPoint>()
            }
            PaintShape::Path(elements) => elements.capacity() * std::mem::size_of::<PathElement>(),
            PaintShape::Geometry(geometry) => geometry.retained_bytes(),
            PaintShape::Rect(_) | PaintShape::RoundedRect { .. } => 0,
        }
    }
}

impl PaintBrush {
    fn retained_bytes(&self) -> usize {
        match self {
            PaintBrush::LinearGradient { stops, .. }
            | PaintBrush::RadialGradient { stops, .. }
            | PaintBrush::ConicGradient { stops, .. } => {
                stops.capacity() * std::mem::size_of::<GradientStop>()
            }
            PaintBrush::Solid(_) => 0,
        }
    }
}

impl DisplayCommand {
    fn retained_memory(&self) -> (usize, bool) {
        let mut opaque = false;
        let bytes = match self {
            DisplayCommand::Fill { shape, brush } => shape
                .retained_bytes()
                .saturating_add(brush.retained_bytes()),
            DisplayCommand::Stroke {
                shape,
                brush,
                style,
            } => shape
                .retained_bytes()
                .saturating_add(brush.retained_bytes())
                .saturating_add(style.dash.capacity() * std::mem::size_of::<f32>()),
            DisplayCommand::PushClip(shape) | DisplayCommand::Shadow { shape, .. } => {
                shape.retained_bytes()
            }
            DisplayCommand::BeginCssAnimation(scope) => {
                let mut bytes =
                    scope.animations.capacity() * std::mem::size_of::<CssPaintAnimation>();
                bytes += scope
                    .composition
                    .as_ref()
                    .map_or(0, |composition| composition.stack.retained_bytes());
                for animation in &scope.animations {
                    bytes = bytes
                        .saturating_add(animation.name.capacity())
                        .saturating_add(animation.direction.capacity())
                        .saturating_add(animation.fill_mode.capacity())
                        .saturating_add(animation.timing_function.capacity())
                        .saturating_add(
                            animation.position.capacity()
                                * std::mem::size_of::<CssAnimationPoint>(),
                        )
                        .saturating_add(
                            animation.opacity.capacity() * std::mem::size_of::<CssAnimationPoint>(),
                        )
                        .saturating_add(
                            animation.transform.capacity()
                                * std::mem::size_of::<CssTransformFrame>()
                                + animation
                                    .transform
                                    .iter()
                                    .map(|frame| {
                                        frame.steps.capacity()
                                            * std::mem::size_of::<TransformStep>()
                                    })
                                    .sum::<usize>(),
                        );
                }
                bytes
            }
            DisplayCommand::HitRegion(region) => {
                let mut bytes = region.cursor.as_ref().map_or(0, String::capacity);
                if let Some(geometry) = &region.geometry {
                    bytes = bytes.saturating_add(geometry.retained_bytes());
                }
                if let Some(link) = &region.link {
                    let (link_bytes, link_opaque) = link.retained_memory();
                    bytes = bytes.saturating_add(link_bytes);
                    opaque |= link_opaque;
                }
                bytes
            }
            DisplayCommand::FillPolygon { points, .. } => {
                points.capacity() * std::mem::size_of::<CssPoint>()
            }
            DisplayCommand::GlyphRun {
                shaped,
                shadows,
                link,
                selection,
                ..
            } => {
                let mut bytes = shaped
                    .retained_bytes()
                    .saturating_add(shadows.capacity() * std::mem::size_of::<TextShadowPaint>())
                    .saturating_add(std::mem::size_of_val(selection.spans()));
                if let Some(sources) = &selection.paint_timing_sources {
                    bytes = bytes.saturating_add(std::mem::size_of_val(sources.as_ref()));
                }
                if let Some(original) = &selection.original {
                    bytes = bytes
                        .saturating_add(std::mem::size_of_val(original.as_ref()))
                        .saturating_add(
                            original
                                .iter()
                                .map(|source| source.text.capacity())
                                .sum::<usize>(),
                        );
                }
                if let Some(link) = link {
                    let (link_bytes, link_opaque) = link.retained_memory();
                    bytes = bytes.saturating_add(link_bytes);
                    opaque |= link_opaque;
                }
                bytes
            }
            DisplayCommand::Image { link, .. } => {
                if let Some(link) = link {
                    let (bytes, link_opaque) = link.retained_memory();
                    opaque |= link_opaque;
                    bytes
                } else {
                    0
                }
            }
            DisplayCommand::PopClip
            | DisplayCommand::TouchScope(_)
            | DisplayCommand::ControlBorderBox { .. }
            | DisplayCommand::RangeControl { .. }
            | DisplayCommand::BeginInputText { .. }
            | DisplayCommand::EndInputText(_)
            | DisplayCommand::BeginTextareaText { .. }
            | DisplayCommand::EndTextareaText(_)
            | DisplayCommand::PushTransform(_)
            | DisplayCommand::PopTransform
            | DisplayCommand::PushLayer(_)
            | DisplayCommand::PopLayer
            | DisplayCommand::BeginSticky(_)
            | DisplayCommand::EndSticky
            | DisplayCommand::BeginScroll(_)
            | DisplayCommand::EndScroll
            | DisplayCommand::BeginFixed
            | DisplayCommand::EndFixed
            | DisplayCommand::EndCssAnimation
            | DisplayCommand::BeginMarquee(_)
            | DisplayCommand::EndMarquee
            | DisplayCommand::FillRect { .. } => 0,
        };
        (bytes, opaque)
    }
}

/// The original source of a paint request, including an image that
/// cannot make a drawing command yet (for example an unloaded mask).
/// No element handle, stylesheet text or authorization state is retained.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ImageOwner {
    Element(usize),
    Css {
        node: usize,
        pseudo: Option<crate::dom::PseudoEl>,
        property: &'static str,
    },
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ImageRequest {
    pub handle: ImageHandle,
    pub source: String,
}

#[derive(Clone, Debug)]
pub struct ImageResource {
    /// Bounded SVG source retained for rasterization at the painted device size.
    /// `width`/`height` remain layout dimensions, independent of raster density.
    pub svg_source: Option<Arc<[u8]>>,
    pub width: u32,
    pub height: u32,
    /// Straight-alpha RGBA8 pixels. Conversion to a backend's native storage
    /// happens once in that backend's retained cache.
    pub rgba: Arc<[u8]>,
    pub has_alpha: bool,
}

/// HTML #rel-icon. Keep a tiny decoded surface with the page. Its
/// internal handle is disjoint from URL-derived author image handles,
/// even when different documents request the same URL.
#[derive(Clone, Debug)]
pub struct TabIcon {
    handle: ImageHandle,
    pixels: ImageResource,
}
impl PartialEq for TabIcon {
    fn eq(&self, other: &Self) -> bool {
        self.handle == other.handle
    }
}
impl TabIcon {
    pub(crate) fn new(pixels: ImageResource) -> Self {
        Self {
            handle: ImageHandle::for_canvas(),
            pixels,
        }
    }
    pub fn install(&self, store: &ImageStore) {
        if !store.contains(self.handle) {
            store.insert(self.handle, self.pixels.clone());
        }
    }
}

/// An immutable canvas presentation, delivered with its paint commands rather
/// than through the asynchronous image loader. HTML's canvas paint source is
/// the element's bitmap (local HTML snapshot e5071a20c856, canvas section).
#[derive(Clone, Debug)]
pub struct CanvasImage {
    pub(crate) handle: ImageHandle,
    pub(crate) generation: u64,
    pub(crate) image: ImageResource,
    encoded: Arc<std::sync::OnceLock<Option<String>>>,
    terminal_frame: Arc<std::sync::OnceLock<Arc<[u8]>>>,
}

impl PartialEq for CanvasImage {
    fn eq(&self, other: &Self) -> bool {
        self.handle == other.handle && self.generation == other.generation
    }
}

impl CanvasImage {
    pub(crate) fn new(handle: ImageHandle, generation: u64, image: ImageResource) -> Self {
        Self {
            handle,
            generation,
            image,
            encoded: Arc::default(),
            terminal_frame: Arc::default(),
        }
    }

    /// The key under which the terminal image pipeline loads this
    /// presentation's raw pixels (`crate::img::canvas_frame`), so a canvas
    /// that changes every frame is neither PNG- nor base64-encoded per frame.
    pub(crate) fn terminal_url(&self) -> String {
        crate::img::register_canvas_frame(self.handle.0, self.generation, || {
            self.terminal_frame
                .get_or_init(|| {
                    crate::img::canvas_frame(
                        self.image.width,
                        self.image.height,
                        self.image.has_alpha,
                        &self.image.rgba,
                    )
                })
                .clone()
        })
    }

    /// Serialization remains lazy: only toDataURL/terminal graphics need PNG.
    pub(crate) fn data_url(&self) -> Option<String> {
        self.encoded
            .get_or_init(|| {
                let encoded =
                    crate::canvas::png8(&self.image.rgba, self.image.width, self.image.height, 0)?;
                Some(format!(
                    "data:image/png;base64,{}",
                    crate::img::base64_encode(&encoded)
                ))
            })
            .clone()
    }

    pub(crate) fn retained_bytes(&self) -> usize {
        self.image.rgba.len()
            + self
                .encoded
                .get()
                .and_then(Option::as_ref)
                .map_or(0, String::capacity)
            + self.terminal_frame.get().map_or(0, |frame| frame.len())
    }
}

// The byte ceiling is the primary decoded-image memory bound. A separate,
// higher entry ceiling prevents tiny thumbnail/icon grids from evicting live
// resources merely because a page contains more than 256 images.
const MAX_IMAGE_RESOURCES: usize = 2_048;
const MAX_IMAGE_RESOURCE_BYTES: usize = 256 * 1024 * 1024;

#[derive(Debug, Default)]
struct ImageStoreState {
    svg_source_bytes: usize,
    entries: HashMap<ImageHandle, StoredImageResource>,
    /// Least and most recently used entries of the intrusive list in
    /// `entries`. A page can draw thousands of images per frame; a linear
    /// scan to move each image to the back makes that work quadratic.
    oldest: Option<ImageHandle>,
    newest: Option<ImageHandle>,
    bytes: usize,
    next_revision: u64,
}

#[derive(Debug)]
struct StoredImageResource {
    image: ImageResource,
    /// Monotonic content identity. Animation replaces pixels under the stable
    /// layout handle; retained backends compare this cheap integer and upload
    /// only when a frame actually changes.
    revision: u64,
    older: Option<ImageHandle>,
    newer: Option<ImageHandle>,
}

impl ImageStoreState {
    /// Unlink an existing entry. No image data or revision is changed.
    fn unlink(&mut self, handle: ImageHandle) {
        let entry = self.entries.get_mut(&handle).expect("image entry missing");
        let older = entry.older.take();
        let newer = entry.newer.take();
        if let Some(older) = older {
            self.entries
                .get_mut(&older)
                .expect("older image missing")
                .newer = newer;
        } else {
            self.oldest = newer;
        }
        if let Some(newer) = newer {
            self.entries
                .get_mut(&newer)
                .expect("newer image missing")
                .older = older;
        } else {
            self.newest = older;
        }
    }

    /// Link an existing detached entry as the most recently used.
    fn append_newest(&mut self, handle: ImageHandle) {
        let entry = self.entries.get_mut(&handle).expect("image entry missing");
        debug_assert!(entry.older.is_none() && entry.newer.is_none());
        entry.older = self.newest;
        if let Some(newest) = self.newest {
            self.entries
                .get_mut(&newest)
                .expect("newest image missing")
                .newer = Some(handle);
        } else {
            self.oldest = Some(handle);
        }
        self.newest = Some(handle);
    }

    fn touch(&mut self, handle: ImageHandle) {
        if self.newest != Some(handle) {
            self.unlink(handle);
            self.append_newest(handle);
        }
    }

    /// Remove an entry from both the list and the byte accounting.
    fn remove(&mut self, handle: ImageHandle) -> Option<StoredImageResource> {
        if !self.entries.contains_key(&handle) {
            return None;
        }
        self.unlink(handle);
        let old = self.entries.remove(&handle).expect("image entry missing");
        self.bytes = self.bytes.saturating_sub(old.image.rgba.len());
        self.svg_source_bytes = self
            .svg_source_bytes
            .saturating_sub(old.image.svg_source.as_ref().map_or(0, |s| s.len()));
        Some(old)
    }

    #[cfg(test)]
    fn lru_order(&self) -> Vec<ImageHandle> {
        let mut order = Vec::with_capacity(self.entries.len());
        let mut cursor = self.oldest;
        while let Some(handle) = cursor {
            assert!(order.len() < self.entries.len(), "cycle in image LRU");
            let entry = self.entries.get(&handle).expect("image LRU entry missing");
            assert_eq!(entry.older, order.last().copied());
            order.push(handle);
            cursor = entry.newer;
        }
        assert_eq!(order.last().copied(), self.newest);
        assert_eq!(order.len(), self.entries.len());
        order
    }
}

#[derive(Clone, Debug, Default)]
pub struct ImageStore(Arc<RwLock<ImageStoreState>>);

impl ImageStore {
    pub fn insert(&self, handle: ImageHandle, image: ImageResource) -> Vec<ImageHandle> {
        let mut store = self.0.write().expect("image store poisoned");
        store.remove(handle);
        store.next_revision = store.next_revision.wrapping_add(1).max(1);
        let revision = store.next_revision;
        store.bytes = store.bytes.saturating_add(image.rgba.len());
        store.svg_source_bytes = store
            .svg_source_bytes
            .saturating_add(image.svg_source.as_ref().map_or(0, |s| s.len()));
        store.entries.insert(
            handle,
            StoredImageResource {
                image,
                revision,
                older: None,
                newer: None,
            },
        );
        store.append_newest(handle);
        let mut evicted = Vec::new();
        while store.entries.len() > MAX_IMAGE_RESOURCES
            || store.bytes.saturating_add(store.svg_source_bytes) > MAX_IMAGE_RESOURCE_BYTES
        {
            let Some(oldest) = store.oldest else {
                break;
            };
            if store.remove(oldest).is_some() {
                evicted.push(oldest);
            }
        }
        evicted
    }

    pub fn get(&self, handle: ImageHandle) -> Option<ImageResource> {
        self.get_with_revision(handle).map(|(image, _)| image)
    }

    /// Read the content and its identity under the same lock. A decoder may
    /// replace a shared image while a renderer is building a presentation.
    fn get_with_revision(&self, handle: ImageHandle) -> Option<(ImageResource, u64)> {
        let mut store = self.0.write().expect("image store poisoned");
        let image = store
            .entries
            .get(&handle)
            .map(|entry| (entry.image.clone(), entry.revision));
        if image.is_some() {
            // Explicit LRU ownership: the shared decoded store is touched by
            // display-list construction/backends, while each backend owns its
            // own independent atlas eviction policy.
            store.touch(handle);
        }
        image
    }

    #[cfg(test)]
    pub(crate) fn revision(&self, handle: ImageHandle) -> Option<u64> {
        self.0
            .read()
            .expect("image store poisoned")
            .entries
            .get(&handle)
            .map(|entry| entry.revision)
    }

    /// Monotonic identity for the decoded contents of the whole store.
    ///
    /// A `Scene` intentionally shares its image store with the frontend, so a
    /// retained old scene cannot discover image changes by comparing the two
    /// `ImageStore` handles. Frontends use this generation to reject partial
    /// raster damage whenever an image (including an animation frame) changed
    /// since the last presentation.
    pub fn generation(&self) -> u64 {
        self.0.read().expect("image store poisoned").next_revision
    }

    pub fn contains(&self, handle: ImageHandle) -> bool {
        self.0
            .read()
            .expect("image store poisoned")
            .entries
            .contains_key(&handle)
    }

    pub fn len(&self) -> usize {
        self.0.read().expect("image store poisoned").entries.len()
    }

    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }

    /// Decoded pixel payloads charged to the current page's image cache.
    /// This reads the existing eviction counter and excludes the two browser
    /// heart assets with fixed lookups. It neither scans images nor touches
    /// their LRU order. GPU copies, decoder workspaces, canvas snapshots and
    /// other page allocations are outside this cache's accounting.
    fn desktop_page_image_bytes(&self) -> usize {
        let store = self.0.read().expect("image store poisoned");
        [false, true]
            .into_iter()
            .fold(store.bytes, |bytes, active| {
                bytes.saturating_sub(
                    store
                        .entries
                        .get(&desktop_heart_image_handle(active))
                        .map_or(0, |entry| entry.image.rgba.len()),
                )
            })
    }

    pub fn remove(&self, handle: ImageHandle) -> Option<ImageResource> {
        let mut store = self.0.write().expect("image store poisoned");
        store.remove(handle).map(|old| old.image)
    }

    pub fn clear(&self) {
        let mut store = self.0.write().expect("image store poisoned");
        store.entries.clear();
        store.oldest = None;
        store.newest = None;
        store.bytes = 0;
        store.svg_source_bytes = 0;
    }
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum ImageSampling {
    Nearest,
    #[default]
    Smooth,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum ImageFit {
    Fill,
    #[default]
    Contain,
    Cover,
    None,
    ScaleDown,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum DecorationStyle {
    #[default]
    Solid,
    Double,
    Dotted,
    Dashed,
    Wavy,
}

#[derive(Clone, Copy, Debug, PartialEq)]
pub struct TextDecorationPaint {
    pub color: PaintColor,
    pub style: DecorationStyle,
    /// `text-decoration-thickness` in CSS px; `None` is the renderer's
    /// automatic thickness.
    pub thickness: Option<f32>,
    /// `text-underline-offset` from the alphabetic baseline in CSS px;
    /// `None` is the automatic position.
    pub underline_offset: Option<f32>,
}

/// One computed `text-shadow` layer retained with a shaped glyph run. Text
/// shadows are ink only: they share the glyph geometry and never participate
/// in layout, selection, or hit testing (CSS Text Decoration 4 §4).
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct TextShadowPaint {
    pub color: PaintColor,
    pub offset: CssPoint,
    pub blur_radius: f32,
    pub spread: f32,
    pub inset: bool,
}

#[derive(Clone, Debug, PartialEq)]
pub struct HitRegion {
    pub rect: CssRect,
    /// Optional precise geometry inside an inclusive bound. Ordinary CSS
    /// boxes use the rectangle directly and retain no path data.
    pub geometry: Option<Arc<HitGeometry>>,
    pub node: usize,
    /// Inclusive nearest scrollport in the hit box's containing-block chain.
    pub scroll_target: Option<usize>,
    /// Live page-actor identity serialized into the presentation DOM. Layout
    /// node ids are deliberately not sent to JavaScript.
    pub actor: Option<usize>,
    pub link: Option<Link>,
    /// Computed CSS `cursor` value for this pointer target. Relative URL
    /// resolution and image fallback remain frontend-neutral until the native
    /// cursor backend selects the first decoded source.
    pub cursor: Option<String>,
}

impl HitRegion {
    fn contains(&self, point: CssPoint) -> bool {
        let Some(geometry) = self.geometry.as_deref() else {
            return self.rect.contains(point);
        };
        // Like the spatial index, allow for the f32 conversion of an edge.
        point.x >= self.rect.x.next_down()
            && point.y >= self.rect.y.next_down()
            && point.x <= (self.rect.x + self.rect.width).next_up()
            && point.y <= (self.rect.y + self.rect.height).next_up()
            && geometry.contains(point)
    }

    fn page_hit(&self, transform: Affine2d) -> PageHit {
        PageHit {
            rect: transformed_bounds(self.rect, transform),
            node: self.node,
            actor: self.actor,
            link: self.link.clone(),
            cursor: self.cursor.clone(),
        }
    }
}

/// A range control's geometry in the current, composed page scene.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct RangeControl {
    pub vertical: bool,
    pub reversed: bool,
    local_from_window: Affine2d,
    minimum: CssPoint,
    maximum: CssPoint,
    track: Option<(CssRect, Affine2d)>,
    fill: Option<(CssRect, Affine2d)>,
    thumb: Option<(CssRect, Affine2d)>,
}

impl RangeControl {
    /// The pointer's fraction along the thumb's travel. Pointer capture can
    /// carry it beyond the track, so the result may fall outside zero to one.
    pub fn unit_at(self, point: CssPoint) -> Option<f64> {
        self.unit_at_local(self.local_from_window.map_point(point))
    }

    /// The value depicted by the laid thumb, independent of its own CSS
    /// transform. The actor's form value can already be ahead of this scene.
    pub fn thumb_fraction(self) -> Option<f64> {
        let (thumb, _) = self.thumb?;
        self.unit_at_local(CssPoint::new(
            thumb.x + thumb.width / 2.0,
            thumb.y + thumb.height / 2.0,
        ))
    }

    fn unit_at_local(self, local: CssPoint) -> Option<f64> {
        let (position, minimum, maximum) = if self.vertical {
            (local.y, self.minimum.y, self.maximum.y)
        } else {
            (local.x, self.minimum.x, self.maximum.x)
        };
        let travel = f64::from(maximum) - f64::from(minimum);
        let position = f64::from(position) - f64::from(minimum);
        if travel == 0.0 || !position.is_finite() {
            return None;
        }
        Some(position / travel)
    }

    pub fn is_on_thumb(self, point: CssPoint) -> bool {
        self.part_contains(self.thumb, point)
    }

    pub fn is_on_track(self, point: CssPoint) -> bool {
        self.part_contains(self.track, point)
    }

    pub fn is_on_fill(self, point: CssPoint) -> bool {
        self.part_contains(self.fill, point)
    }

    fn part_contains(self, part: Option<(CssRect, Affine2d)>, point: CssPoint) -> bool {
        let local = self.local_from_window.map_point(point);
        part.is_some_and(|(rect, transform)| {
            transform
                .inverse()
                .is_some_and(|inverse| rect.contains(inverse.map_point(local)))
        })
    }
}

/// Input policy at an element's painted coordinate space. This metadata is
/// retained even when pointer-events or visibility suppress its own hit box:
/// an eligible descendant still uses the ancestor's touch-action.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct TouchScope {
    pub node: usize,
    pub action: crate::touch::TouchAction,
    pub scroll_container: bool,
    pub document_root: bool,
}

// The anonymous select popup has no DOM identity. Give its scrolling
// property a private namespace so a button with overflow and its popup
// can coexist. Arena indices fit in isize (Vec allocation limit). Only
// scroll messages, clip chains and scroll containers carry tagged keys.
// Event targets, DOM geometry and JS-visible IDs always keep real indices.
const PICKER_SCROLL: usize = 1 << (usize::BITS - 1);

pub(crate) fn picker_scroll_key(owner: usize) -> usize {
    debug_assert!(owner < isize::MAX as usize);
    owner | PICKER_SCROLL
}

/// Arena ownership for ordinary and anonymous scroll properties.
/// Trace and transfer the originating element, never a compositor key.
pub(crate) fn scroll_owner(key: usize) -> usize {
    key & !PICKER_SCROLL
}

pub(crate) fn picker_scroll_owner(key: usize) -> Option<usize> {
    (key & PICKER_SCROLL != 0 && key != usize::MAX).then_some(scroll_owner(key))
}

#[derive(Clone, Debug, Default, PartialEq)]
pub struct ScrollContainer {
    pub node: usize,
    pub actor: Option<usize>,
    pub viewport: CssRect,
    pub content: CssSize,
    /// A native textarea lays out a window of its value. Its full extent is
    /// resolved when input needs the bounds of that window.
    pub textarea: Option<TextareaScrollContent>,
    pub offset: CssPoint,
    /// CSSOM View's physical scroll coordinates can be negative when the
    /// scrolling area's origin is a right or bottom edge.
    pub reverse: [bool; 2],
    pub horizontal: bool,
    pub vertical: bool,
    /// The main content scrollport eligible for the browser's vertical heart
    /// when CSS Overflow 3 #overflow-propagation locks viewport scrolling.
    pub principal: bool,
    /// Attached to the viewport's pinned layer rather than document scroll.
    pub fixed: bool,
    /// Nearest-first scrollports in the containing-block chain.
    pub ancestors: Vec<usize>,
    /// CSS Overscroll Behavior: suppress chaining on x/y independently.
    pub contain_overscroll: [bool; 2],
}

#[derive(Clone, Debug)]
pub struct TextareaScrollContent {
    pub(crate) value: Option<std::sync::Arc<crate::layout2::ControlText>>,
    pub(crate) padding: CssSize,
}

impl PartialEq for TextareaScrollContent {
    fn eq(&self, other: &Self) -> bool {
        self.padding == other.padding
            && match (&self.value, &other.value) {
                (Some(a), Some(b)) => std::sync::Arc::ptr_eq(a, b) || a.same_scroll_extent(b),
                (None, None) => true,
                _ => false,
            }
    }
}

impl ScrollContainer {
    pub fn content_size(&self) -> CssSize {
        self.textarea.as_ref().map_or(self.content, |textarea| {
            let [width, height] = textarea
                .value
                .as_ref()
                .map_or([0.0; 2], |value| value.extent());
            CssSize::new(
                self.content.width.max(width + textarea.padding.width),
                self.content.height.max(height + textarea.padding.height),
            )
        })
    }

    /// CSSOM View #scroll-an-element clamps offsets to the physical axis
    /// limits, including negative coordinates for leftward or upward overflow.
    pub fn scroll_limits(&self) -> [(f32, f32); 2] {
        let axis = |extent: f32, reverse: bool| {
            let extent = extent.max(0.);
            if reverse { (-extent, 0.) } else { (0., extent) }
        };
        let content = self.content_size();
        [
            axis(content.width - self.viewport.width, self.reverse[0]),
            axis(content.height - self.viewport.height, self.reverse[1]),
        ]
    }

    pub fn clamp_offset(&self, offset: CssPoint) -> CssPoint {
        let [(min_x, max_x), (min_y, max_y)] = self.scroll_limits();
        let finite = |value: f32| if value.is_finite() { value } else { 0. };
        CssPoint::new(
            finite(offset.x).clamp(min_x, max_x),
            finite(offset.y).clamp(min_y, max_y),
        )
    }
}

#[derive(Clone, Debug, PartialEq)]
pub struct StickyConstraint {
    pub node: usize,
    pub rect: CssRect,
    /// Nearest vertical scroll container; `None` means the page viewport.
    pub container: Option<usize>,
    /// CSS Position 3 permits a different nearest scrollport in each axis.
    pub horizontal_container: Option<usize>,
    /// Computed top/right/bottom/left insets in CSS pixels when definite.
    pub insets: [Option<f32>; 4],
    /// Allowed TRBL movement of the position box inside its containing block.
    /// Distinct from the (possibly much larger) nearest scroll container.
    pub movement: [f32; 4],
    /// Whether the writing-mode end edge is the physical low edge (x/y).
    pub reverse: [bool; 2],
}

impl StickyConstraint {
    #[cfg(test)]
    pub(crate) fn offset(&self, scroll: CssPoint, viewport: CssRect) -> CssPoint {
        self.offset_with_parent(scroll, viewport, CssPoint::default())
    }

    pub(crate) fn offset_with_parent(
        &self,
        scroll: CssPoint,
        viewport: CssRect,
        parent: CssPoint,
    ) -> CssPoint {
        // CSS Position 3 §3.4: fit the border box in the sticky view rectangle,
        // reducing the writing-mode end inset if necessary, then limit each
        // inward shift so the position box does not escape its containing block.
        let axis = |position: f32,
                    size: f32,
                    view_start: f32,
                    view_size: f32,
                    low: Option<f32>,
                    high: Option<f32>,
                    min: f32,
                    max: f32,
                    reverse: bool| {
            if low.is_none() && high.is_none() {
                return 0.;
            }
            let mut start = view_start + low.unwrap_or(0.);
            let mut end = view_start + view_size - high.unwrap_or(0.);
            if end - start < size {
                if reverse {
                    start = end - size;
                } else {
                    end = start + size;
                }
            }
            let mut delta: f32 = 0.;
            if low.is_some() && position < start {
                delta = (start - position).min(max.max(0.));
            }
            if high.is_some() && position + size + delta > end {
                delta = (end - position - size).max(min.min(0.));
            }
            delta
        };
        CssPoint::new(
            axis(
                self.rect.x + parent.x,
                self.rect.width,
                scroll.x + viewport.x,
                viewport.width,
                self.insets[3],
                self.insets[1],
                self.movement[3],
                self.movement[1],
                self.reverse[0],
            ),
            axis(
                self.rect.y + parent.y,
                self.rect.height,
                scroll.y + viewport.y,
                viewport.height,
                self.insets[0],
                self.insets[2],
                self.movement[0],
                self.movement[2],
                self.reverse[1],
            ),
        )
    }
}

/// Stable renderer-neutral display-list command. Commands are ordered and
/// stateful; every push is paired with its corresponding pop by the producer.
/// No command contains device pixels, terminal cells, Vello, or winit types.
#[derive(Clone, Debug, PartialEq)]
pub enum DisplayCommand {
    Fill {
        shape: PaintShape,
        brush: PaintBrush,
    },
    Stroke {
        shape: PaintShape,
        brush: PaintBrush,
        style: StrokeStyle,
    },
    PushClip(PaintShape),
    PopClip,
    PushTransform(Affine2d),
    PopTransform,
    PushLayer(CompositingLayer),
    PopLayer,
    /// Layout-owned sticky scope. Scene composition resolves it against the
    /// current viewport/container scroll and replaces it with a plain affine
    /// transform before a raster backend sees the list.
    BeginSticky(StickyConstraint),
    EndSticky,
    /// Layout-owned scrolling-box scope. Scene composition resolves the
    /// current retained offset by node id, so a user scroll updates pixels
    /// immediately without rebuilding layout or waiting for a DOM render.
    BeginScroll(usize),
    EndScroll,
    /// Layout-owned scope for a viewport-fixed stacking context interleaved
    /// with document paint. Scene composition cancels the document scroll
    /// inside the scope before a raster backend sees the list.
    BeginFixed,
    EndFixed,
    /// CSS Animations sampling scope. Layout resolves supported keyframe
    /// values into CSS-pixel translations; scene composition samples the
    /// document clock and emits an ordinary transform before rasterization.
    BeginCssAnimation(CssAnimationScope),
    EndCssAnimation,
    /// HTML marquee content animation. Layout leaves the element's border,
    /// background, and clipping viewport fixed; only descendant paint enters
    /// this sampled translation scope (HTML Rendering §15.5.13).
    BeginMarquee(MarqueeScope),
    EndMarquee,
    /// A renderer may use a native blur/filter, or fall back to an expanded
    /// translucent shape. The geometry and CSS semantics remain TRust-owned.
    /// `shape` is the border box of an outer shadow and the padding box of
    /// an inset one (CSS Backgrounds 3 #shadow-shape).
    Shadow {
        shape: PaintShape,
        color: PaintColor,
        offset: CssPoint,
        blur_radius: f32,
        spread: f32,
        inset: bool,
    },
    HitRegion(HitRegion),
    /// Non-raster input metadata, transformed alongside the element's paint.
    TouchScope(TouchScope),
    /// The principal border box of a select or range in its local paint space,
    /// including controls whose pointer-events suppress hit regions.
    ControlBorderBox {
        node: usize,
        rect: CssRect,
    },
    /// HTML #the-input-element-as-a-range-control. The track endpoints
    /// follow the thumb's travel in the widget's own paint coordinates.
    RangeControl {
        node: usize,
        minimum: CssPoint,
        maximum: CssPoint,
        vertical: bool,
        reversed: bool,
        track: Option<(CssRect, Affine2d)>,
        fill: Option<(CssRect, Affine2d)>,
        thumb: Option<(CssRect, Affine2d)>,
    },
    /// A single-line control whose laid value overflows. Native
    /// feedback replaces the value and its scroll transform together.
    BeginInputText {
        node: usize,
        origin: CssPoint,
        clip: CssRect,
    },
    EndInputText(usize),
    /// The laid-out value and its placeholder share this textarea paint slot.
    /// Native editor feedback uses the same local coordinates and scopes.
    BeginTextareaText {
        node: usize,
        origin: CssPoint,
        clip: CssRect,
    },
    EndTextareaText(usize),
    // Compact chrome operations retained as sugar. Page paint uses `Fill` and
    // `Stroke`; backends treat these exactly like their general equivalents.
    FillRect {
        rect: CssRect,
        color: PaintColor,
    },
    FillPolygon {
        points: Vec<CssPoint>,
        color: PaintColor,
    },
    GlyphRun {
        origin: CssPoint,
        shaped: crate::text::ShapedText,
        color: PaintColor,
        decoration: TextDecorationPaint,
        /// Author order, frontmost first. Backends paint this list in reverse
        /// below the decorations/text, as required by CSS Text Decoration 4.
        shadows: Vec<TextShadowPaint>,
        clip: Option<CssRect>,
        /// DOM/layout identity retained for selection, hit testing, and links.
        node: usize,
        link: Option<Link>,
        /// The DOM text this run lays out and its `::selection` paint.
        selection: RunSelection,
    },
    Image {
        rect: CssRect,
        handle: ImageHandle,
        /// Source crop in intrinsic image pixels; `None` selects the full image.
        source_rect: Option<CssRect>,
        fit: ImageFit,
        sampling: ImageSampling,
        clip: Option<CssRect>,
        node: usize,
        link: Option<Link>,
    },
}

/// Compatibility name used by the Phase-1 chrome and older tests. It aliases
/// the permanent display command rather than creating a second paint model.
pub type Primitive = DisplayCommand;

#[derive(Clone, Debug, PartialEq)]
pub struct CssAnimationScope {
    pub animations: Vec<CssPaintAnimation>,
    pub(crate) composition: Option<ComposedPaint>,
}

impl CssAnimationScope {
    pub(crate) fn owns_transform(&self) -> bool {
        self.composition.is_some()
            || self
                .animations
                .iter()
                .any(|animation| !animation.transform.is_empty())
    }

    pub(crate) fn owns_opacity(&self) -> bool {
        self.composition.is_some()
            || self
                .animations
                .iter()
                .any(|animation| !animation.opacity.is_empty())
    }
}

#[derive(Clone, Debug)]
pub(crate) struct ComposedPaint {
    pub stack: Arc<crate::dom::CompositorStack>,
    pub units: crate::layout2::Units,
    pub viewport: crate::layout2::value::Vp,
    pub reference: CssRect,
    pub origin: CssPoint,
    pub origin_z: f32,
    pub individuals: matrix3d::Matrix3d,
}

impl PartialEq for ComposedPaint {
    fn eq(&self, other: &Self) -> bool {
        self.stack == other.stack
            && self.reference == other.reference
            && self.origin == other.origin
            && self.origin_z == other.origin_z
            && self.individuals == other.individuals
            && self.viewport == other.viewport
            && self.units.fs == other.units.fs
            && self.units.root == other.units.root
            && self.units.ch == other.units.ch
    }
}

#[derive(Clone, Debug, PartialEq)]
pub struct CssPaintAnimation {
    pub name: String,
    pub duration_seconds: f32,
    pub delay_seconds: f32,
    /// `None` is the CSS `infinite` keyword.
    pub iteration_count: Option<f32>,
    pub direction: String,
    pub fill_mode: String,
    pub timing_function: String,
    pub running: bool,
    /// Web Animations 1 #the-current-time-of-an-animation: the document
    /// timeline time (seconds) at which this animation's current time was
    /// zero. A page actor resolves it when the animation becomes ready (the
    /// sample after it was created or resumed), not at the document's start.
    pub start_seconds: f32,
    /// The held current time while paused (CSS Animations 1
    /// #animation-play-state), which the timeline does not advance.
    pub hold_seconds: Option<f32>,
    /// Translation contributed by an animated inset such as `top`.
    pub position: Vec<CssAnimationPoint>,
    /// `transform` keyframes, which replace the element's static transform
    /// about `transform_origin` while the animation applies.
    pub transform: Vec<CssTransformFrame>,
    pub transform_origin: CssPoint,
    pub transform_origin_z: f32,
    /// Individual transforms precede the animated transform list.
    pub individual_transform: [f32; 16],
    /// The fallback matrix before/after an unfilled transform animation.
    pub static_transform: Affine2d,
    /// Fallback opacity before/after an unfilled opacity animation.
    pub static_opacity: f32,
    /// Absolute group opacity, stored in each point's `x`.
    pub opacity: Vec<CssAnimationPoint>,
}

impl CssPaintAnimation {
    /// The current time (seconds) at `timeline` seconds on the document
    /// timeline: the held time while paused, else measured from the start.
    fn current_time(&self, timeline: f32) -> f32 {
        match self.hold_seconds {
            Some(hold) => hold,
            None if self.running => timeline - self.start_seconds,
            None => 0.0,
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq)]
pub struct CssAnimationPoint {
    pub offset: f32,
    pub value: CssPoint,
}

#[derive(Clone, Debug, PartialEq)]
pub struct CssTransformFrame {
    pub offset: f32,
    pub steps: Vec<TransformStep>,
}

/// One transform function resolved to CSS px and radians, interpolable per
/// CSS Transforms 1 #interpolation-of-transforms and Transforms 2
/// #interpolation-of-transform-functions.
#[derive(Clone, Copy, Debug, PartialEq)]
pub enum TransformStep {
    Translate(f32, f32),
    Rotate(f32),
    Scale(f32, f32),
    Skew(f32, f32),
    Matrix(Affine2d),
    /// `translate3d()` and its derivatives with a z component.
    Translate3d(f32, f32, f32),
    /// `scale3d()` and its derivatives with a z factor.
    Scale3d(f32, f32, f32),
    /// `rotate3d()` about an axis other than ±z (`rotateX()`, `rotateY()`).
    Rotate3d([f32; 3], f32),
    /// `perspective()`: its depth in px (infinite for `none`).
    Perspective(f32),
    Matrix3d(matrix3d::Matrix3d),
}

/// The transform primitives (Transforms 2 #transform-primitives) that
/// decide which functions interpolate pairwise.
#[derive(Clone, Copy, PartialEq, Eq)]
enum TransformPrimitive {
    Translate,
    Scale,
    Rotate,
    Skew,
    Matrix,
    Perspective,
}

impl TransformStep {
    fn matrix(self) -> Affine2d {
        match self {
            Self::Translate(x, y) => Affine2d::translate(x, y),
            Self::Rotate(angle) => {
                let (sin, cos) = matrix3d::sin_cos(angle);
                Affine2d([cos, sin, -sin, cos, 0., 0.])
            }
            Self::Scale(x, y) => Affine2d::scale(x, y),
            Self::Skew(x, y) => Affine2d([1., y.tan(), x.tan(), 1., 0., 0.]),
            Self::Matrix(matrix) => matrix,
            three_d => matrix3d::flatten(&three_d.matrix3d(), crate::core::CssPoint::default()),
        }
    }

    /// Transforms 2 #mathematical-description.
    fn matrix3d(self) -> matrix3d::Matrix3d {
        match self {
            Self::Translate3d(x, y, z) => matrix3d::translate(x, y, z),
            Self::Scale3d(x, y, z) => matrix3d::scale(x, y, z),
            Self::Rotate3d([x, y, z], angle) => matrix3d::rotate(x, y, z, angle),
            Self::Perspective(depth) => matrix3d::perspective(depth),
            Self::Matrix3d(matrix) => matrix,
            two_d => matrix3d::from_affine(two_d.matrix()),
        }
    }

    fn three_dimensional(self) -> bool {
        matches!(
            self,
            Self::Translate3d(..)
                | Self::Scale3d(..)
                | Self::Rotate3d(..)
                | Self::Perspective(_)
                | Self::Matrix3d(_)
        )
    }

    fn primitive(self) -> TransformPrimitive {
        match self {
            Self::Translate(..) | Self::Translate3d(..) => TransformPrimitive::Translate,
            Self::Scale(..) | Self::Scale3d(..) => TransformPrimitive::Scale,
            Self::Rotate(_) | Self::Rotate3d(..) => TransformPrimitive::Rotate,
            Self::Skew(..) => TransformPrimitive::Skew,
            Self::Matrix(_) | Self::Matrix3d(_) => TransformPrimitive::Matrix,
            Self::Perspective(_) => TransformPrimitive::Perspective,
        }
    }

    /// The identity transform function of the same type (#none-transform).
    fn identity(self) -> Self {
        match self {
            Self::Translate(..) => Self::Translate(0., 0.),
            Self::Rotate(_) => Self::Rotate(0.),
            Self::Scale(..) => Self::Scale(1., 1.),
            Self::Skew(..) => Self::Skew(0., 0.),
            Self::Matrix(_) => Self::Matrix(Affine2d::IDENTITY),
            Self::Translate3d(..) => Self::Translate3d(0., 0., 0.),
            Self::Scale3d(..) => Self::Scale3d(1., 1., 1.),
            Self::Rotate3d(axis, _) => Self::Rotate3d(axis, 0.),
            Self::Perspective(_) => Self::Perspective(f32::INFINITY),
            Self::Matrix3d(_) => Self::Matrix3d(matrix3d::IDENTITY),
        }
    }

    /// Transforms 2 #interpolation-of-transform-functions for two functions
    /// of one primitive: numerically in their common primitive, matrices by
    /// decomposition. `None` for different primitives.
    fn interpolate(self, other: Self, t: f32) -> Option<matrix3d::Matrix3d> {
        let mix = |a: f32, b: f32| a + (b - a) * t;
        if self.primitive() != other.primitive() {
            return None;
        }
        let three_d = self.three_dimensional() || other.three_dimensional();
        Some(match (self, other) {
            (Self::Translate(x0, y0), Self::Translate(x1, y1)) => {
                matrix3d::translate(mix(x0, x1), mix(y0, y1), 0.)
            }
            (Self::Scale(x0, y0), Self::Scale(x1, y1)) => {
                matrix3d::scale(mix(x0, x1), mix(y0, y1), 1.)
            }
            (Self::Rotate(a0), Self::Rotate(a1)) => Self::Rotate(mix(a0, a1)).matrix3d(),
            (Self::Skew(x0, y0), Self::Skew(x1, y1)) => {
                Self::Skew(mix(x0, x1), mix(y0, y1)).matrix3d()
            }
            (Self::Matrix(a), Self::Matrix(b)) => {
                matrix3d::from_affine(interpolate_matrices(a, b, t))
            }
            _ if self.primitive() == TransformPrimitive::Translate && three_d => {
                let [x0, y0, z0] = self.translation3d();
                let [x1, y1, z1] = other.translation3d();
                matrix3d::translate(mix(x0, x1), mix(y0, y1), mix(z0, z1))
            }
            _ if self.primitive() == TransformPrimitive::Scale && three_d => {
                let [x0, y0, z0] = self.scale3d();
                let [x1, y1, z1] = other.scale3d();
                matrix3d::scale(mix(x0, x1), mix(y0, y1), mix(z0, z1))
            }
            _ if self.primitive() == TransformPrimitive::Rotate => {
                // Normalized axes that differ, with both angles non-zero,
                // interpolate as matrices; otherwise the angle does, about
                // the non-zero angle's axis ([0, 0, 1] if both are zero).
                let (axis0, a0) = self.rotation3d();
                let (axis1, a1) = other.rotation3d();
                let normalize = |[x, y, z]: [f32; 3]| {
                    let length = (x * x + y * y + z * z).sqrt();
                    if length == 0. {
                        [0., 0., 1.]
                    } else {
                        [x / length, y / length, z / length]
                    }
                };
                let (n0, n1) = (normalize(axis0), normalize(axis1));
                let same = n0.iter().zip(n1).all(|(a, b)| (a - b).abs() < 1e-6);
                if !same && a0 != 0. && a1 != 0. {
                    return matrix3d::interpolate(&self.matrix3d(), &other.matrix3d(), t);
                }
                let axis = if a0 != 0. {
                    n0
                } else if a1 != 0. {
                    n1
                } else {
                    [0., 0., 1.]
                };
                let [x, y, z] = axis;
                matrix3d::rotate(x, y, z, mix(a0, a1))
            }
            // `matrix()`, `matrix3d()` and `perspective()` interpolate as
            // 4x4 matrices (Transforms 2 #matrix-interpolation).
            _ => return matrix3d::interpolate(&self.matrix3d(), &other.matrix3d(), t),
        })
    }

    fn translation3d(self) -> [f32; 3] {
        match self {
            Self::Translate(x, y) => [x, y, 0.],
            Self::Translate3d(x, y, z) => [x, y, z],
            _ => [0.; 3],
        }
    }

    fn scale3d(self) -> [f32; 3] {
        match self {
            Self::Scale(x, y) => [x, y, 1.],
            Self::Scale3d(x, y, z) => [x, y, z],
            _ => [1.; 3],
        }
    }

    fn rotation3d(self) -> ([f32; 3], f32) {
        match self {
            Self::Rotate(angle) => ([0., 0., 1.], angle),
            Self::Rotate3d(axis, angle) => (axis, angle),
            _ => ([0., 0., 1.], 0.),
        }
    }
}

/// CSS Transforms 1 #interpolation-of-transforms for two remainders that
/// interpolate as matrices: each composes into a 4x4 matrix, and the two
/// interpolate by decomposition (two 2D matrices in two dimensions,
/// #decomposing-a-2d-matrix); a matrix that cannot be decomposed animates
/// discretely.
pub(crate) fn interpolate_composed(
    a: &matrix3d::Matrix3d,
    b: &matrix3d::Matrix3d,
    t: f32,
) -> matrix3d::Matrix3d {
    let rest = if matrix3d::is_2d(a) && matrix3d::is_2d(b) {
        let flat = |m: &matrix3d::Matrix3d| Affine2d([m[0], m[1], m[4], m[5], m[12], m[13]]);
        Some(matrix3d::from_affine(interpolate_matrices(
            flat(a),
            flat(b),
            t,
        )))
    } else {
        matrix3d::interpolate(a, b, t)
    };
    rest.unwrap_or(if t < 0.5 { *a } else { *b })
}

/// The 4x4 matrix of a list of resolved transform steps.
pub(crate) fn compose_transform_steps(steps: &[TransformStep]) -> matrix3d::Matrix3d {
    steps.iter().fold(matrix3d::IDENTITY, |matrix, step| {
        matrix3d::multiply(&matrix, &step.matrix3d())
    })
}

#[cfg(test)]
pub(crate) fn interpolate_transform_steps_for_test(
    from: &[TransformStep],
    to: &[TransformStep],
    t: f32,
) -> Affine2d {
    interpolate_transform_steps(from, to, t)
}

/// CSS Transforms 1 #interpolation-of-transforms: the shorter list (`none`
/// is empty) is extended with the identity functions matching the longer
/// list; pairs of one primitive interpolate function by function until the
/// first pair that does not, after which the remaining functions of each
/// list are composed into matrices and interpolated by decomposition. The
/// box is then flattened into its parent's plane (Transforms 2).
#[cfg(test)]
fn interpolate_transform_steps(from: &[TransformStep], to: &[TransformStep], t: f32) -> Affine2d {
    matrix3d::flatten(
        &interpolate_transform_matrix(from, to, t),
        crate::core::CssPoint::default(),
    )
}

fn interpolate_transform_matrix(
    from: &[TransformStep],
    to: &[TransformStep],
    t: f32,
) -> matrix3d::Matrix3d {
    let length = from.len().max(to.len());
    let pad = |steps: &[TransformStep], other: &[TransformStep]| -> Vec<TransformStep> {
        (0..length)
            .map(|i| steps.get(i).copied().unwrap_or_else(|| other[i].identity()))
            .collect()
    };
    let (from, to) = (pad(from, to), pad(to, from));
    let mut matrix = matrix3d::IDENTITY;
    for index in 0..length {
        match from[index].interpolate(to[index], t) {
            Some(step) => matrix = matrix3d::multiply(&matrix, &step),
            None => {
                let rest = interpolate_composed(
                    &compose_transform_steps(&from[index..]),
                    &compose_transform_steps(&to[index..]),
                    t,
                );
                matrix = matrix3d::multiply(&matrix, &rest);
                break;
            }
        }
    }
    matrix
}

/// A 2D matrix decomposed by CSS Transforms 1 #decomposing-a-2d-matrix.
struct Decomposed2d {
    translate: [f32; 2],
    scale: [f32; 2],
    /// Radians.
    angle: f32,
    /// The remaining 2x2 matrix.
    matrix: [f32; 4],
}

/// CSS Transforms 1 #decomposing-a-2d-matrix, or `None` when singular.
fn decompose_2d(matrix: Affine2d) -> Option<Decomposed2d> {
    let [mut r0x, mut r0y, mut r1x, mut r1y, tx, ty] = matrix.0;
    let determinant = r0x * r1y - r0y * r1x;
    if !determinant.is_finite() || determinant.abs() < 1.0e-8 {
        return None;
    }
    let mut scale = [r0x.hypot(r0y), r1x.hypot(r1y)];
    if determinant < 0. {
        if r0x < r1y {
            scale[0] = -scale[0];
        } else {
            scale[1] = -scale[1];
        }
    }
    if scale[0] != 0. {
        r0x /= scale[0];
        r0y /= scale[0];
    }
    if scale[1] != 0. {
        r1x /= scale[1];
        r1y /= scale[1];
    }
    let angle = r0y.atan2(r0x);
    if angle != 0. {
        let (sn, cs) = (-r0y, r0x);
        let (m11, m12, m21, m22) = (r0x, r0y, r1x, r1y);
        r0x = cs * m11 + sn * m21;
        r0y = cs * m12 + sn * m22;
        r1x = -sn * m11 + cs * m21;
        r1y = -sn * m12 + cs * m22;
    }
    Some(Decomposed2d {
        translate: [tx, ty],
        scale,
        angle,
        matrix: [r0x, r0y, r1x, r1y],
    })
}

/// #interpolation-of-decomposed-2d-matrix-values and
/// #recomposing-to-a-2d-matrix; a singular endpoint animates discretely.
pub(crate) fn interpolate_matrices(from: Affine2d, to: Affine2d, t: f32) -> Affine2d {
    let (Some(a), Some(b)) = (decompose_2d(from), decompose_2d(to)) else {
        return if t < 0.5 { from } else { to };
    };
    let Decomposed2d {
        translate: translate_a,
        scale: mut scale_a,
        angle: mut angle_a,
        matrix: m_a,
    } = a;
    let Decomposed2d {
        translate: translate_b,
        scale: scale_b,
        angle: mut angle_b,
        matrix: m_b,
    } = b;
    use std::f32::consts::PI;
    if (scale_a[0] < 0. && scale_b[1] < 0.) || (scale_a[1] < 0. && scale_b[0] < 0.) {
        scale_a = [-scale_a[0], -scale_a[1]];
        angle_a += if angle_a < 0. { PI } else { -PI };
    }
    if angle_a == 0. {
        angle_a = 2. * PI;
    }
    if angle_b == 0. {
        angle_b = 2. * PI;
    }
    if (angle_a - angle_b).abs() > PI {
        if angle_a > angle_b {
            angle_a -= 2. * PI;
        } else {
            angle_b -= 2. * PI;
        }
    }
    let mix = |x: f32, y: f32| x + (y - x) * t;
    let m = std::array::from_fn::<f32, 4, _>(|i| mix(m_a[i], m_b[i]));
    Affine2d::translate(
        mix(translate_a[0], translate_b[0]),
        mix(translate_a[1], translate_b[1]),
    )
    .then(TransformStep::Rotate(mix(angle_a, angle_b)).matrix())
    .then(Affine2d([m[0], m[1], m[2], m[3], 0., 0.]))
    .then(Affine2d::scale(
        mix(scale_a[0], scale_b[0]),
        mix(scale_a[1], scale_b[1]),
    ))
}

#[derive(Clone, Debug, PartialEq)]
pub struct MarqueeScope {
    pub viewport: CssRect,
    pub content: CssRect,
    pub behavior: MarqueeBehavior,
    pub direction: MarqueeDirection,
    pub scroll_interval_seconds: f32,
    pub scroll_distance: f32,
    /// `None` is HTML's infinite (`-1`) loop count.
    pub loop_count: Option<u32>,
    pub running: bool,
    pub paused_at_seconds: Option<f32>,
    pub paused_total_seconds: f32,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum MarqueeBehavior {
    #[default]
    Scroll,
    Slide,
    Alternate,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum MarqueeDirection {
    #[default]
    Left,
    Right,
    Up,
    Down,
}

/// One entry in the document's ordered top layer. Entries cannot be flattened
/// into separate absolute/fixed lists: CSS Positioned Layout paints the
/// ordered set as a whole, so an absolute entry may appear between two fixed
/// entries (or vice versa).
#[derive(Clone, Debug, PartialEq)]
pub struct TopLayerEntry {
    pub fixed: bool,
    pub primitives: Vec<Primitive>,
}

/// A canonical line box in document CSS pixels. This is deliberately kept
/// beside the display list: selection and hit testing need the real baseline
/// and typographic extents even when a line has no visible glyphs.
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub struct PaintLine {
    pub rect: CssRect,
    pub baseline: f32,
    pub ascent: f32,
    pub descent: f32,
}

/// Renderer-neutral page display list in document CSS pixels. Device scaling
/// is applied only by the backend; terminal cells never enter this structure.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct PagePaint {
    pub width: f32,
    pub height: f32,
    /// User scrolling can be disabled by viewport overflow:hidden while
    /// programmatic scrolling and CSSOM retain the full scrolling area.
    pub user_scroll_size: Option<CssSize>,
    /// Page canvas color. HTML currently uses the default white canvas while
    /// protocol and VT adapters supply their own frontend-neutral theme.
    pub background: Option<PaintColor>,
    pub lines: Vec<PaintLine>,
    pub primitives: Vec<Primitive>,
    /// Viewport-fixed commands that paint below the scrolling document. These
    /// are still pinned to the viewport, but remain behind later content in
    /// the same stacking context (CSS 2.1 Appendix E §E.2 tree order).
    pub fixed_under_primitives: Vec<Primitive>,
    /// Viewport-fixed commands are composed after the scrolled document list.
    pub fixed_primitives: Vec<Primitive>,
    /// Whether `primitives` already contains fixed scopes in CSS tree order.
    /// Legacy protocol paints still use `fixed_primitives` as a separate layer.
    pub fixed_interleaved: bool,
    /// Document top-layer entries, in the specification's ordered-set order.
    /// Absolute entries retain document scrolling; fixed entries are viewport-
    /// pinned. Every entry paints after the root stacking context.
    pub top_layer: Vec<TopLayerEntry>,
    /// The user agent's playback controls of inline media elements. These
    /// never participate in document painting or CSSOM hit testing.
    /// Frontends compose them above page content, below browser chrome,
    /// with retained spatial scopes.
    pub browser_media: Vec<Primitive>,
    /// The external playback target (mpv) of each media element with a hit
    /// region, by node: what its context menu offers
    /// (`Scene::media_target_at`).
    pub media_targets: HashMap<usize, url::Url>,
    pub image_requests: Vec<ImageRequest>,
    /// Same order as `image_requests` in an HTML page. Native protocol
    /// adapters that supply their own resources can leave this empty.
    pub image_owners: Vec<ImageOwner>,
    /// Node-associated canvas snapshots. No URLs, fetches, or intrinsic-size
    /// round trip is needed; retained old paint keeps its own complete pixels.
    pub canvas_images: Vec<(usize, CanvasImage)>,
    pub scroll_containers: Vec<ScrollContainer>,
    pub sticky_constraints: Vec<StickyConstraint>,
    /// Web Animations 1 #document-timelines: where the document timeline's
    /// zero (the time origin) lies on the process-wide `performance::now_ms`
    /// clock, when a page actor timed this paint's animations. Frontends
    /// sample paint-composited animations on that same timeline.
    pub timeline_origin_ms: Option<f64>,
    /// Elements whose `Image` commands paint replaced content (not a
    /// background or border image): what a selection's highlight washes
    /// (CSS Pseudo 4 #highlight-replaced).
    pub replaced_images: HashSet<usize>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ControlId {
    TerminalInput,
    Find,
    Command,
    CommandPanel,
    FileSave,
    FileOpen,
    FileCancel,
    VerticalRail,
    HorizontalRail,
    VerticalHeart,
    HorizontalHeart,
}

#[derive(Clone, Debug, Default)]
pub struct EditorVisual {
    pub text: String,
    pub selection: Vec<CssRect>,
    pub caret: Option<CssRect>,
}

#[derive(Clone, Debug, Default)]
pub struct ChromeModel {
    pub command: Option<EditorVisual>,
    pub response: Option<CommandResponse>,
    pub download: Option<DownloadVisual>,
    pub status: String,
    pub status_label: String,
    pub link_preview: String,
    pub terminal_session: bool,
    pub terminal_input_top: Option<f32>,
    pub find: Option<EditorVisual>,
    pub find_count: Option<(usize, usize)>,
    pub heart: HeartVisual,
    /// Fullscreen API: the page is shown fullscreen, so the browse hints and
    /// heart scrollbars are hidden (prompts the user opens still overlay it).
    pub page_fullscreen: bool,
    /// The height of the tab strip over the page (zero without one).
    pub tab_strip_height: f32,
}

#[derive(Clone, Debug, Default)]
pub struct DownloadVisual {
    pub summary: String,
    pub origin: String,
    pub selected: usize,
}

/// Dynamic state for the two overlay heart scrollbars. Fractions are visual
/// positions; document scroll remains authoritative in the controller.
#[derive(Clone, Copy, Debug, Default)]
pub struct HeartVisual {
    pub vertical_visible: bool,
    pub vertical_fraction: Option<f32>,
    pub horizontal_fraction: Option<f32>,
    pub energy: f32,
    pub vertical_engaged: bool,
    pub horizontal_engaged: bool,
    pub dragging: Option<ScrollbarAxis>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ScrollbarAxis {
    Vertical,
    Horizontal,
}

#[derive(Clone, Copy, Debug, PartialEq)]
pub struct ControlRegion {
    pub id: ControlId,
    pub rect: CssRect,
    pub enabled: bool,
}

/// A renderer-neutral frame description in logical coordinates.
#[derive(Clone, Debug)]
pub struct Scene {
    pub viewport: ViewportMetrics,
    pub primitives: Vec<Primitive>,
    pub controls: Vec<ControlRegion>,
    pub content_viewport: CssRect,
    pub image_store: ImageStore,
    /// Frame-owned pixels are not evictable by the ordinary decoded-image LRU.
    /// The Arcs share the page's bounded canvas snapshots without copying pixels.
    pub canvas_images: HashMap<ImageHandle, CanvasImage>,
    pub page_scroll_containers: Vec<ScrollContainer>,
    pub page_size: CssSize,
}

/// A conservative raster-only crop of a complete [`Scene`]. The display list
/// remains complete and is translated beneath a smaller physical target, so
/// normal transform/clip/paint ordering is preserved while backend culling
/// avoids constructing work outside the damaged rectangle.
#[derive(Clone, Debug)]
pub struct RasterDamage {
    pub scene: Scene,
    pub x: u32,
    pub y: u32,
}

/// Result of comparing two renderer-neutral display lists.
#[derive(Clone, Copy, Debug, PartialEq)]
pub enum SceneDamage {
    /// The rasterized commands are identical.
    Unchanged,
    /// Only ordinary paint commands changed within this conservative bound.
    Partial(CssRect),
    /// Stateful paint ordering or viewport geometry changed; repaint fully.
    Full,
}

/// Compute damage for a retained scene without weakening CSS painting order.
///
/// CSS 2.2 Appendix E, CSS Transforms, and CSS Overflow make transforms,
/// clips, and compositing scopes stateful. Balanced local structural changes
/// damage their complete scopes; unsupported effects retain a full-frame
/// fallback. Aligned transform/clip/opacity changes damage all paint
/// inside their scopes, using both the old and new coordinates. We
/// replay both complete lists to recover their active transforms and clips,
/// then union the old and new painted bounds. Removed paint is included so
/// stale pixels are always cleared by the replacement crop.
/// Equal-length lists can contain separated leaf changes with identical
/// paint scopes between them. Compare those commands individually: an
/// unchanged clip between two edits does not invalidate the whole canvas.
pub fn scene_damage(old: &Scene, new: &Scene) -> SceneDamage {
    scene_damage_with_image_changes(old, new, &HashSet::new())
}

/// Include decoded-image and canvas-bitmap replacements under stable
/// display-list handles.
/// CSS Images 3 #the-object-fit and CSS Overflow 3 #overflow-control bound
/// their paint to the replaced content box and its ancestor clips. Updating
/// an avatar or an offscreen animation need not repaint the entire viewport.
pub fn scene_damage_with_image_changes(
    old: &Scene,
    new: &Scene,
    changed_images: &HashSet<ImageHandle>,
) -> SceneDamage {
    if old.viewport != new.viewport {
        return SceneDamage::Full;
    }
    // Canvas snapshots live on the scene, not in the decoded image store.
    // Include added, removed, or replaced bitmaps as ordinary image damage;
    // changed_command_bounds replays their transforms and clips and retains
    // the full-frame fallback for effects that can spread beyond the box.
    // HTML #the-canvas-element paints the context's output bitmap (local
    // snapshot e5071a20c856); keep the complete display-list order.
    let changed_canvas = (old.canvas_images != new.canvas_images).then(|| {
        let mut all = changed_images.clone();
        all.extend(old.canvas_images.iter().filter_map(|(handle, canvas)| {
            (new.canvas_images.get(handle) != Some(canvas)).then_some(*handle)
        }));
        all.extend(
            new.canvas_images
                .keys()
                .filter_map(|handle| (!old.canvas_images.contains_key(handle)).then_some(*handle)),
        );
        all
    });
    let changed_images = changed_canvas.as_ref().unwrap_or(changed_images);
    let (old_commands, old_reads_beyond) = raster_commands(&old.primitives);
    let (new_commands, new_reads_beyond) = raster_commands(&new.primitives);
    let prefix = old_commands
        .iter()
        .zip(&new_commands)
        .take_while(|(old, new)| old == new)
        .count();
    if prefix == old_commands.len() && prefix == new_commands.len() && changed_images.is_empty() {
        return SceneDamage::Unchanged;
    }
    // Filter Effects 2 #BackdropRoot. A backdrop can depend on any
    // preceding paint, and an SVG filter can fill its entire filter region.
    if old_reads_beyond || new_reads_beyond {
        return SceneDamage::Full;
    }
    let suffix = old_commands[prefix..]
        .iter()
        .rev()
        .zip(new_commands[prefix..].iter().rev())
        .take_while(|(old, new)| old == new)
        .count();
    let mut old_changed = prefix..old_commands.len() - suffix;
    let mut new_changed = prefix..new_commands.len() - suffix;
    let mut aligned = old_commands.len() == new_commands.len();
    let state_changed = if aligned {
        old_commands[old_changed.clone()]
            .iter()
            .zip(&new_commands[new_changed.clone()])
            .any(|(old, new)| {
                (command_changes_paint_state(old) || command_changes_paint_state(new))
                    && old != new
                    && !bounded_scope_change(old, new)
            })
    } else {
        old_commands[old_changed.clone()]
            .iter()
            .chain(&new_commands[new_changed.clone()])
            .any(|command| command_changes_paint_state(command))
    };
    let gap = if !aligned && state_changed {
        balanced_command_gap(&old_commands, &new_commands, prefix)
    } else {
        None
    };
    if let Some(gap) = gap {
        // A repeated close command may have made the common suffix appear to
        // start inside the inserted scope. Compare through its actual end.
        let short_end = (old_commands.len().min(new_commands.len()) - suffix).max(gap.start);
        if gap.in_new {
            old_changed.end = short_end;
            new_changed.end = short_end + gap.length;
        } else {
            old_changed.end = short_end + gap.length;
            new_changed.end = short_end;
        }
        aligned = true;
    } else if state_changed {
        let Some((a, b)) = balanced_damage_ranges(&old_commands, &new_commands, prefix, suffix)
        else {
            return SceneDamage::Full;
        };
        old_changed = a;
        new_changed = b;
        aligned = false;
    }
    let Some(old_bounds) = changed_command_bounds(
        old,
        &old_commands,
        old_changed,
        aligned.then_some(CommandPeers {
            commands: &new_commands,
            gap,
            is_new: false,
        }),
        changed_images,
    ) else {
        return SceneDamage::Full;
    };
    let Some(new_bounds) = changed_command_bounds(
        new,
        &new_commands,
        new_changed,
        aligned.then_some(CommandPeers {
            commands: &old_commands,
            gap,
            is_new: true,
        }),
        changed_images,
    ) else {
        return SceneDamage::Full;
    };
    let bounds = match (old_bounds, new_bounds) {
        (Some(old), Some(new)) => union_rect(old, new),
        (Some(bounds), None) | (None, Some(bounds)) => bounds,
        (None, None) => return SceneDamage::Unchanged,
    };
    // Cover antialiasing, synthetic font skew/emboldening, and backend filter
    // kernels at the integer damage edge. Command-specific effects are already
    // included below; this is the final device-independent safety gutter.
    let bounds = expand_rect(bounds, 2.0);
    intersect_css_rect(
        bounds,
        CssRect::new(0.0, 0.0, new.viewport.css.width, new.viewport.css.height),
    )
    .map_or(SceneDamage::Unchanged, SceneDamage::Partial)
}

/// CSS Color 4 #transparency applies opacity to the complete group after
/// filtering. A zero-opacity source-over group cannot change the backdrop;
/// its descendants and hit regions must not turn a control update into damage.
/// Keep the original list for hit testing (opacity does not affect it), and
/// only omit balanced groups. Other Porter-Duff operators can erase pixels
/// even with a transparent source and must retain their ordinary rendering.
fn raster_commands(commands: &[DisplayCommand]) -> (Vec<&DisplayCommand>, bool) {
    let mut paint = Vec::with_capacity(commands.len());
    let mut reads_beyond = false;
    let mut index = 0;
    while let Some(command) = commands.get(index) {
        if let DisplayCommand::PushLayer(layer) = command {
            if transparent_source_over(layer)
                && let Some(end) = clipped_layer_end(commands, index)
            {
                index = end + 1;
                continue;
            }
            // Only retained layers count. Check while the command is hot
            // instead of walking both display lists again on every scroll.
            reads_beyond |= layer.backdrop.is_some() || layer.needs_offscreen_filters();
        }
        if !matches!(
            command,
            DisplayCommand::HitRegion(_)
                | DisplayCommand::TouchScope(_)
                | DisplayCommand::ControlBorderBox { .. }
                | DisplayCommand::RangeControl { .. }
                | DisplayCommand::BeginInputText { .. }
                | DisplayCommand::EndInputText(_)
                | DisplayCommand::BeginTextareaText { .. }
                | DisplayCommand::EndTextareaText(_)
        ) {
            paint.push(command);
        }
        index += 1;
    }
    (paint, reads_beyond)
}

fn transparent_source_over(layer: &CompositingLayer) -> bool {
    layer.opacity <= 0.0 && layer.compose == CompositeOperator::SourceOver
}

#[derive(Clone, Copy)]
struct CommandGap {
    start: usize,
    length: usize,
    in_new: bool,
}

struct CommandPeers<'a> {
    commands: &'a [&'a DisplayCommand],
    gap: Option<CommandGap>,
    is_new: bool,
}

impl CommandPeers<'_> {
    fn at(&self, index: usize) -> Option<&DisplayCommand> {
        let other = match self.gap {
            Some(gap) if index >= gap.start && gap.in_new == self.is_new => {
                (index >= gap.start + gap.length).then(|| index - gap.length)?
            }
            Some(gap) if index >= gap.start => index + gap.length,
            _ => index,
        };
        self.commands.get(other).copied()
    }
}

/// CSS2 Appendix E, CSS Masking 1 #clipping-paths, and Compositing 1
/// #groups. Pair the scopes in paint order. One inserted or removed block
/// may affect its own leaves, but can leave the clips, transforms and groups
/// active before and after it unchanged. Common-value closing commands
/// alone cannot establish that their opening scopes correspond.
///
/// Bound the attempt to small edits. Complex or unproved topology changes
/// still close the change over all crossed scopes.
fn balanced_command_gap(
    old: &[&DisplayCommand],
    new: &[&DisplayCommand],
    prefix: usize,
) -> Option<CommandGap> {
    const MAX_GAP: usize = 16;
    let in_new = new.len() > old.len();
    let (short, long) = if in_new { (old, new) } else { (new, old) };
    let length = long.len() - short.len();
    if !(1..=MAX_GAP).contains(&length) {
        return None;
    }
    let compatible = |a: &DisplayCommand, b: &DisplayCommand| {
        (!command_changes_paint_state(a) && !command_changes_paint_state(b))
            || a == b
            || bounded_scope_change(a, b)
    };
    let mismatch = short
        .iter()
        .zip(long)
        .enumerate()
        .skip(prefix)
        .find_map(|(index, (&a, &b))| (!compatible(a, b)).then_some(index))
        .unwrap_or(short.len());
    for start in (mismatch.saturating_sub(length - 1).max(prefix)..=mismatch).rev() {
        let end = start + length;
        if locally_balanced_commands(&long[start..end])
            && short[start..]
                .iter()
                .zip(&long[end..])
                .all(|(&a, &b)| compatible(a, b))
        {
            return Some(CommandGap {
                start,
                length,
                in_new,
            });
        }
    }
    None
}

fn locally_balanced_commands(commands: &[&DisplayCommand]) -> bool {
    let mut depths = [0usize; 3];
    for &command in commands {
        let (kind, opens) = match command {
            DisplayCommand::PushClip(_) => (0, true),
            DisplayCommand::PopClip => (0, false),
            DisplayCommand::PushTransform(_) => (1, true),
            DisplayCommand::PopTransform => (1, false),
            DisplayCommand::PushLayer(_) => (2, true),
            DisplayCommand::PopLayer => (2, false),
            _ if command_changes_paint_state(command) => return false,
            _ => continue,
        };
        if opens {
            if !bounded_scope_change(command, command) {
                return false;
            }
            depths[kind] += 1;
        } else if let Some(next) = depths[kind].checked_sub(1) {
            depths[kind] = next;
        } else {
            return false;
        }
    }
    depths == [0; 3]
}

/// CSS 2 Appendix E / CSS Masking 1 #clipping-paths: inserting or removing
/// a balanced local clip/transform/group can only affect paint inside that
/// scope. Close the edit over every scope it crosses, preserving the common
/// prefix and suffix in both lists. This also covers a progress bar whose
/// zero width removes its paint commands, or a transparent group appearing.
/// Each command is visited at most once after matching the scope endpoints.
fn balanced_damage_ranges(
    old: &[&DisplayCommand],
    new: &[&DisplayCommand],
    prefix: usize,
    suffix: usize,
) -> Option<(std::ops::Range<usize>, std::ops::Range<usize>)> {
    fn partners(commands: &[&DisplayCommand]) -> Option<Vec<Option<usize>>> {
        let mut pairs = vec![None; commands.len()];
        let mut stacks: [Vec<usize>; 3] = Default::default();
        for (index, command) in commands.iter().enumerate() {
            let (kind, open) = match command {
                DisplayCommand::PushClip(_) => (0, true),
                DisplayCommand::PopClip => (0, false),
                DisplayCommand::PushTransform(_) => (1, true),
                DisplayCommand::PopTransform => (1, false),
                DisplayCommand::PushLayer(_) => (2, true),
                DisplayCommand::PopLayer => (2, false),
                _ => continue,
            };
            if open {
                stacks[kind].push(index);
            } else {
                let start = stacks[kind].pop()?;
                pairs[start] = Some(index);
                pairs[index] = Some(start);
            }
        }
        stacks.iter().all(Vec::is_empty).then_some(pairs)
    }

    struct Edit {
        start: usize,
        end: usize,
        scanned_start: usize,
        scanned_end: usize,
    }
    impl Edit {
        fn new(start: usize, end: usize) -> Self {
            Self {
                start,
                end,
                scanned_start: start,
                scanned_end: start,
            }
        }

        fn close(&mut self, pairs: &[Option<usize>]) {
            loop {
                let range = if self.start < self.scanned_start {
                    let range = self.start..self.scanned_start;
                    self.scanned_start = self.start;
                    range
                } else if self.scanned_end < self.end {
                    let range = self.scanned_end..self.end;
                    self.scanned_end = self.end;
                    range
                } else {
                    break;
                };
                for partner in pairs[range].iter().flatten() {
                    self.start = self.start.min(*partner);
                    self.end = self.end.max(*partner + 1);
                }
            }
        }
    }

    let old_pairs = partners(old)?;
    let new_pairs = partners(new)?;
    let (old_suffix, new_suffix) = (old.len() - suffix, new.len() - suffix);
    let mut a = Edit::new(prefix, old_suffix);
    let mut b = Edit::new(prefix, new_suffix);
    loop {
        a.close(&old_pairs);
        b.close(&new_pairs);
        let start = a.start.min(b.start);
        let consumed_suffix = (a.end - old_suffix).max(b.end - new_suffix);
        let ends = (old_suffix + consumed_suffix, new_suffix + consumed_suffix);
        if a.start == start && b.start == start && (a.end, b.end) == ends {
            break;
        }
        (a.start, b.start) = (start, start);
        (a.end, b.end) = ends;
    }
    // Filters and destructive compositing can affect pixels beyond ordinary
    // leaf bounds. Non-raster scope markers have not been composed yet either.
    for command in old[a.start..a.end].iter().chain(&new[b.start..b.end]) {
        if command_changes_paint_state(command)
            && !matches!(
                command,
                DisplayCommand::PopClip | DisplayCommand::PopTransform | DisplayCommand::PopLayer
            )
            && !bounded_scope_change(command, command)
        {
            return None;
        }
    }
    Some((a.start..a.end, b.start..b.end))
}

fn bounded_scope_change(old: &DisplayCommand, new: &DisplayCommand) -> bool {
    // CSS Transforms 1 #transform-rendering and CSS Color 4 #transparency:
    // transforms and group opacity affect the group's descendant paint.
    // CSS Overflow 3 #overflow-control: changing a clip affects the clipped
    // descendants, bounded by the union of their old and new visible paint.
    // Unbalanced scopes and unsupported blending/filter changes retain the
    // full fallback.
    match (old, new) {
        (DisplayCommand::PushClip(a), DisplayCommand::PushClip(b)) => [a, b].iter().all(|shape| {
            shape_css_bounds(shape).is_some_and(|rect| {
                [rect.x, rect.y, rect.width, rect.height]
                    .iter()
                    .all(|value| value.is_finite())
            })
        }),
        (DisplayCommand::PushTransform(a), DisplayCommand::PushTransform(b)) => {
            a.0.iter().chain(&b.0).all(|value| value.is_finite())
        }
        (DisplayCommand::PushLayer(a), DisplayCommand::PushLayer(b)) => {
            a.blend == BlendMode::Normal
                && b.blend == BlendMode::Normal
                && a.filters.is_empty()
                && b.filters.is_empty()
                && a.compose == CompositeOperator::SourceOver
                && b.compose == CompositeOperator::SourceOver
                && a.clip.iter().chain(&b.clip).all(|rect| {
                    [rect.x, rect.y, rect.width, rect.height]
                        .iter()
                        .all(|value| value.is_finite())
                })
        }
        _ => false,
    }
}

/// Quantize a logical damage rectangle outward exactly once and create the
/// smaller scene a raster backend can paint into a retained full-size target.
pub fn raster_damage(scene: &Scene, rect: CssRect) -> Option<RasterDamage> {
    let viewport = CssRect::new(
        0.0,
        0.0,
        scene.viewport.css.width,
        scene.viewport.css.height,
    );
    let rect = intersect_css_rect(rect, viewport)?;
    let scale = scene.viewport.scale_factor.get() as f32;
    let left = (rect.x * scale).floor().max(0.0) as u32;
    let top = (rect.y * scale).floor().max(0.0) as u32;
    let right = ((rect.x + rect.width) * scale)
        .ceil()
        .min(scene.viewport.physical.width as f32) as u32;
    let bottom = ((rect.y + rect.height) * scale)
        .ceil()
        .min(scene.viewport.physical.height as f32) as u32;
    if right <= left || bottom <= top {
        return None;
    }
    let physical = PhysicalSize::new(right - left, bottom - top);
    let metrics = ViewportMetrics::from_physical(physical, scene.viewport.scale_factor);
    let origin = CssPoint::new(left as f32 / scale, top as f32 / scale);
    let mut primitives = Vec::with_capacity(scene.primitives.len() + 2);
    primitives.push(DisplayCommand::PushTransform(Affine2d::translate(
        -origin.x, -origin.y,
    )));
    primitives.extend(scene.primitives.iter().cloned());
    primitives.push(DisplayCommand::PopTransform);
    Some(RasterDamage {
        scene: Scene {
            viewport: metrics,
            primitives,
            controls: Vec::new(),
            content_viewport: scene.content_viewport.translate(-origin.x, -origin.y),
            image_store: scene.image_store.clone(),
            canvas_images: scene.canvas_images.clone(),
            page_scroll_containers: Vec::new(),
            page_size: scene.page_size,
        },
        x: left,
        y: top,
    })
}

fn command_changes_paint_state(command: &DisplayCommand) -> bool {
    matches!(
        command,
        DisplayCommand::PushClip(_)
            | DisplayCommand::PopClip
            | DisplayCommand::PushTransform(_)
            | DisplayCommand::PopTransform
            | DisplayCommand::PushLayer(_)
            | DisplayCommand::PopLayer
            | DisplayCommand::BeginSticky(_)
            | DisplayCommand::EndSticky
            | DisplayCommand::BeginScroll(_)
            | DisplayCommand::EndScroll
            | DisplayCommand::BeginFixed
            | DisplayCommand::EndFixed
            | DisplayCommand::BeginCssAnimation(_)
            | DisplayCommand::EndCssAnimation
            | DisplayCommand::BeginMarquee(_)
            | DisplayCommand::EndMarquee
    )
}

fn changed_command_bounds(
    scene: &Scene,
    commands: &[&DisplayCommand],
    changed: std::ops::Range<usize>,
    aligned_other: Option<CommandPeers<'_>>,
    changed_images: &HashSet<ImageHandle>,
) -> Option<Option<CssRect>> {
    // CSS Masking 1 #clipping-paths and Compositing 1 #groups. Each
    // coordinate space, clip and group has its own lifetime. Save the
    // inherited flags alongside the geometry on each push, keeping the
    // active state local for the many leaves between scope changes.
    let mut transforms = Vec::new();
    let mut clips = Vec::new();
    let mut layers = Vec::new();
    let (mut transform, mut transform_changed) = (Affine2d::IDENTITY, false);
    let viewport = CssRect::new(
        0.0,
        0.0,
        scene.viewport.css.width,
        scene.viewport.css.height,
    );
    let (mut clip, mut clip_changed) = (viewport, false);
    let (mut layer_clip, mut layer_changed, mut filtered) = (viewport, false, false);
    let mut bounds = None;
    let gap_aligned = aligned_other
        .as_ref()
        .is_some_and(|peers| peers.gap.is_some());
    for (index, &command) in commands.iter().enumerate() {
        let differs = (changed.contains(&index)
            && aligned_other.as_ref().and_then(|peers| peers.at(index)) != Some(command))
            || matches!(command, DisplayCommand::Image { handle, .. } if changed_images.contains(handle));
        let affected = differs || transform_changed || clip_changed || layer_changed;
        if affected && let Some(command_bounds) = leaf_command_bounds(command) {
            // Filter Effects 1 #FilterProperty: a filter can spread a
            // change beyond the command's bounds.
            if filtered {
                return None;
            }
            let command_bounds = transformed_bounds(command_bounds, transform);
            if let Some(visible) = intersect_css_rect(command_bounds, clip)
                .and_then(|visible| intersect_css_rect(visible, layer_clip))
            {
                bounds = Some(bounds.map_or(visible, |old| union_rect(old, visible)));
            }
        }
        match command {
            DisplayCommand::PushTransform(next) => {
                transforms.push((transform, transform_changed));
                transform = transform.then(*next);
                transform_changed |= differs;
            }
            DisplayCommand::PopTransform => {
                (transform, transform_changed) = transforms.pop()?;
            }
            DisplayCommand::PushClip(shape) => {
                clips.push((clip, clip_changed));
                let transformed = transformed_bounds(shape_css_bounds(shape)?, transform);
                clip = intersect_css_rect(clip, transformed).unwrap_or_default();
                // The clip captures this transform. Keep its damage active
                // even if PopTransform precedes the corresponding PopClip.
                clip_changed = affected;
            }
            DisplayCommand::PopClip => {
                (clip, clip_changed) = clips.pop()?;
            }
            DisplayCommand::PushLayer(layer) => {
                layers.push((layer_clip, layer_changed, filtered));
                // An inserted leaf in a destructive compositing group can
                // change the result beyond the leaf's own bounds.
                let destructive_gap = gap_aligned && layer.compose != CompositeOperator::SourceOver;
                filtered |= !layer.filters.is_empty() || destructive_gap;
                layer_changed = affected;
                if let Some(rect) = layer.clip {
                    layer_clip =
                        intersect_css_rect(layer_clip, transformed_bounds(rect, transform))
                            .unwrap_or_default();
                }
            }
            DisplayCommand::PopLayer => {
                (layer_clip, layer_changed, filtered) = layers.pop()?;
            }
            _ => {}
        }
    }
    if !transforms.is_empty() || !clips.is_empty() || !layers.is_empty() {
        return None;
    }
    Some(bounds)
}

fn leaf_command_bounds(command: &DisplayCommand) -> Option<CssRect> {
    match command {
        DisplayCommand::Fill { shape, .. } => shape_css_bounds(shape),
        DisplayCommand::Stroke { shape, style, .. } => {
            shape_css_bounds(shape).map(|rect| expand_rect(rect, style.width.max(0.0) / 2.0))
        }
        DisplayCommand::Shadow {
            shape,
            offset,
            blur_radius,
            spread,
            inset,
            ..
        } => shape_css_bounds(shape).map(|rect| {
            if *inset {
                rect
            } else {
                expand_rect(
                    rect.translate(offset.x, offset.y),
                    spread.abs() + blur_radius.max(0.0) * 2.0,
                )
            }
        }),
        DisplayCommand::FillRect { rect, .. } => Some(*rect),
        DisplayCommand::FillPolygon { points, .. } => css_point_bounds(points.iter().copied()),
        DisplayCommand::GlyphRun {
            origin,
            shaped,
            clip,
            ..
        } => {
            let overflow = shaped.line_height.max(1.0);
            let glyphs = CssRect::new(
                origin.x - overflow,
                origin.y - overflow,
                shaped.advance.max(1.0) + overflow * 2.0,
                shaped.line_height.max(1.0) + overflow * 2.0,
            );
            clip.and_then(|clip| intersect_css_rect(glyphs, clip))
                .or_else(|| clip.is_none().then_some(glyphs))
        }
        DisplayCommand::Image { rect, clip, .. } => clip
            .and_then(|clip| intersect_css_rect(*rect, clip))
            .or_else(|| clip.is_none().then_some(*rect)),
        DisplayCommand::HitRegion(_)
        | DisplayCommand::TouchScope(_)
        | DisplayCommand::ControlBorderBox { .. }
        | DisplayCommand::RangeControl { .. }
        | DisplayCommand::BeginInputText { .. }
        | DisplayCommand::EndInputText(_)
        | DisplayCommand::BeginTextareaText { .. }
        | DisplayCommand::EndTextareaText(_)
        | DisplayCommand::PushClip(_)
        | DisplayCommand::PopClip
        | DisplayCommand::PushTransform(_)
        | DisplayCommand::PopTransform
        | DisplayCommand::PushLayer(_)
        | DisplayCommand::PopLayer
        | DisplayCommand::BeginSticky(_)
        | DisplayCommand::EndSticky
        | DisplayCommand::BeginScroll(_)
        | DisplayCommand::EndScroll
        | DisplayCommand::BeginFixed
        | DisplayCommand::EndFixed
        | DisplayCommand::BeginCssAnimation(_)
        | DisplayCommand::EndCssAnimation
        | DisplayCommand::BeginMarquee(_)
        | DisplayCommand::EndMarquee => None,
    }
}

/// CSS Masking 1 #clipping-paths intersects clipping regions; Compositing 1
/// #groups composites the resulting group as one element. An entirely clipped
/// group cannot contribute pixels, even with filters. Skip its backend work
/// only if its independent clip/transform stacks are balanced: malformed or
/// cross-scope lists retain the ordinary replay path.
fn clipped_layer_end(commands: &[DisplayCommand], start: usize) -> Option<usize> {
    let (mut layers, mut clips, mut transforms) = (1usize, 0usize, 0usize);
    for (index, command) in commands.iter().enumerate().skip(start + 1) {
        match command {
            DisplayCommand::PushLayer(_) => layers += 1,
            DisplayCommand::PopLayer => {
                layers -= 1;
                if layers == 0 {
                    return (clips == 0 && transforms == 0).then_some(index);
                }
            }
            DisplayCommand::PushClip(_) => clips += 1,
            DisplayCommand::PopClip => clips = clips.checked_sub(1)?,
            DisplayCommand::PushTransform(_) => transforms += 1,
            DisplayCommand::PopTransform => transforms = transforms.checked_sub(1)?,
            _ => {}
        }
    }
    None
}

pub(crate) fn shape_css_bounds(shape: &PaintShape) -> Option<CssRect> {
    match shape {
        PaintShape::Polygon { points, .. } => css_point_bounds(points.iter().copied()),
        PaintShape::Rect(rect) | PaintShape::RoundedRect { rect, .. } => Some(*rect),
        PaintShape::Path(elements) => css_point_bounds(elements.iter().flat_map(|element| {
            match element {
                PathElement::MoveTo(point) | PathElement::LineTo(point) => {
                    [Some(*point), None, None]
                }
                PathElement::QuadTo(a, b) => [Some(*a), Some(*b), None],
                PathElement::CurveTo(a, b, c) => [Some(*a), Some(*b), Some(*c)],
                PathElement::Close => [None, None, None],
            }
            .into_iter()
            .flatten()
        })),
        // An empty clip geometry still clips: it covers no area.
        PaintShape::Geometry(geometry) => Some(geometry.bounds().unwrap_or_default()),
    }
}

fn css_point_bounds(points: impl Iterator<Item = CssPoint>) -> Option<CssRect> {
    let mut min_x = f32::INFINITY;
    let mut min_y = f32::INFINITY;
    let mut max_x = f32::NEG_INFINITY;
    let mut max_y = f32::NEG_INFINITY;
    let mut any = false;
    for point in points {
        any = true;
        min_x = min_x.min(point.x);
        min_y = min_y.min(point.y);
        max_x = max_x.max(point.x);
        max_y = max_y.max(point.y);
    }
    any.then(|| CssRect::new(min_x, min_y, max_x - min_x, max_y - min_y))
}

// CSS Transforms 1 #transform-rendering. For a translation or axis-aligned
// scale, opposite corners provide both extrema even for a reflection.
// Map both endpoints before subtraction to keep the four-corner rounding.
fn transformed_bounds(rect: CssRect, transform: Affine2d) -> CssRect {
    let right = rect.x + rect.width;
    let bottom = rect.y + rect.height;
    let first = transform.map_point(CssPoint::new(rect.x, rect.y));
    let last = transform.map_point(CssPoint::new(right, bottom));
    let [_, b, c, _, _, _] = transform.0;
    if b == 0.
        && c == 0.
        && first.x.is_finite()
        && first.y.is_finite()
        && last.x.is_finite()
        && last.y.is_finite()
    {
        return CssRect::new(
            first.x.min(last.x),
            first.y.min(last.y),
            (last.x - first.x).abs(),
            (last.y - first.y).abs(),
        );
    }
    css_point_bounds(
        [
            first,
            transform.map_point(CssPoint::new(right, rect.y)),
            transform.map_point(CssPoint::new(rect.x, bottom)),
            last,
        ]
        .into_iter(),
    )
    .unwrap_or_default()
}

pub(crate) fn intersect_css_rect(a: CssRect, b: CssRect) -> Option<CssRect> {
    let left = a.x.max(b.x);
    let top = a.y.max(b.y);
    let right = (a.x + a.width).min(b.x + b.width);
    let bottom = (a.y + a.height).min(b.y + b.height);
    (right > left && bottom > top).then(|| CssRect::new(left, top, right - left, bottom - top))
}

/// The smallest rectangle containing both.
pub fn union_css_rects(a: CssRect, b: CssRect) -> CssRect {
    union_rect(a, b)
}

pub(crate) fn union_rect(a: CssRect, b: CssRect) -> CssRect {
    let left = a.x.min(b.x);
    let top = a.y.min(b.y);
    let right = (a.x + a.width).max(b.x + b.width);
    let bottom = (a.y + a.height).max(b.y + b.height);
    CssRect::new(left, top, right - left, bottom - top)
}

fn expand_rect(rect: CssRect, amount: f32) -> CssRect {
    CssRect::new(
        rect.x - amount,
        rect.y - amount,
        rect.width + amount * 2.0,
        rect.height + amount * 2.0,
    )
}

#[derive(Clone, Debug, PartialEq)]
pub struct PageHit {
    pub rect: CssRect,
    pub node: usize,
    pub actor: Option<usize>,
    pub link: Option<Link>,
    pub cursor: Option<String>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub struct TextPosition {
    pub command: usize,
    pub byte: usize,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct TextSelection {
    pub anchor: TextPosition,
    pub focus: TextPosition,
}

#[derive(Clone, Copy)]
struct PrimitiveState {
    transform: Affine2d,
}

#[derive(Clone, Copy)]
struct ScrollProperty {
    offset: CssPoint,
    viewport: CssRect,
}

fn scroll_container_index(
    page: &PagePaint,
    offsets: &HashMap<usize, CssPoint>,
) -> HashMap<usize, ScrollProperty> {
    let mut index = HashMap::with_capacity(page.scroll_containers.len());
    for container in &page.scroll_containers {
        index.entry(container.node).or_insert(ScrollProperty {
            offset: offsets
                .get(&container.actor.unwrap_or(container.node))
                .copied()
                .unwrap_or(container.offset),
            viewport: container.viewport,
        });
    }
    index
}

impl Scene {
    /// Snapshot identities only for images that can paint in this viewport.
    /// Use the composed scroll/fixed transforms and overflow clips, rather
    /// than the larger lazy-fetch look-ahead area. Missing images are retained
    /// as `None` so decoding or cache eviction also invalidates their pixels.
    pub fn visible_image_revisions(&self) -> HashMap<ImageHandle, Option<u64>> {
        let mut transforms = vec![Affine2d::IDENTITY];
        let mut clips = vec![CssRect::new(
            0.0,
            0.0,
            self.viewport.css.width,
            self.viewport.css.height,
        )];
        let mut visible = HashMap::new();
        for command in &self.primitives {
            let transform = *transforms.last().unwrap();
            let clip = *clips.last().unwrap();
            match command {
                DisplayCommand::PushTransform(next) => transforms.push(transform.then(*next)),
                DisplayCommand::PopTransform if transforms.len() > 1 => {
                    transforms.pop();
                }
                DisplayCommand::PushClip(shape) => {
                    clips.push(shape_css_bounds(shape).map_or(clip, |bounds| {
                        intersect_css_rect(clip, transformed_bounds(bounds, transform))
                            .unwrap_or_default()
                    }));
                }
                DisplayCommand::PopClip if clips.len() > 1 => {
                    clips.pop();
                }
                DisplayCommand::Image { handle, .. }
                    if leaf_command_bounds(command).is_some_and(|bounds| {
                        intersect_css_rect(clip, transformed_bounds(bounds, transform)).is_some()
                    }) =>
                {
                    visible.insert(*handle, None);
                }
                _ => {}
            }
        }
        let store = self.image_store.0.read().expect("image store poisoned");
        for (handle, revision) in &mut visible {
            *revision = match handle.video_surface() {
                Some(surface) => crate::media::player::surface(surface).map(|s| s.serial()),
                None => store.entries.get(handle).map(|entry| entry.revision),
            };
        }
        visible
    }

    #[cfg(test)]
    pub(crate) fn image(&self, handle: ImageHandle) -> Option<ImageResource> {
        if handle.video_surface().is_some() {
            return video_frame_image(handle).map(|(image, _)| image);
        }
        self.canvas_images
            .get(&handle)
            .map(|canvas| canvas.image.clone())
            .or_else(|| self.image_store.get(handle))
    }

    pub fn control_at(&self, point: CssPoint) -> Option<ControlId> {
        self.controls
            .iter()
            .rev()
            .find(|control| control.enabled && control.rect.contains(point))
            .map(|control| control.id)
    }

    fn control_in_paint_space<T>(
        &self,
        find: impl Fn(&Primitive, Affine2d) -> Option<T>,
    ) -> Option<T> {
        let mut transforms = vec![Affine2d::IDENTITY];
        for command in &self.primitives {
            let transform = *transforms.last()?;
            match command {
                Primitive::PushTransform(next) => transforms.push(transform.then(*next)),
                Primitive::PopTransform if transforms.len() > 1 => {
                    transforms.pop();
                }
                Primitive::ControlBorderBox { .. } | Primitive::RangeControl { .. } => {
                    if let Some(found) = find(command, transform) {
                        return Some(found);
                    }
                }
                _ => {}
            }
        }
        None
    }

    /// CSS Anchor Positioning 1 #determining: the anchor is the transformed
    /// principal border box. A label's ink and ancestor clipping do not size it.
    pub fn control_border_rect(&self, node: usize) -> Option<CssRect> {
        self.control_in_paint_space(|command, transform| match command {
            Primitive::ControlBorderBox { node: owner, rect } if *owner == node => {
                Some(transformed_bounds(*rect, transform))
            }
            _ => None,
        })
    }

    /// Resolve the same transforms that paint and hit-test the range's parts.
    /// Capture can continue outside any clip that constrained the press.
    pub fn range_control(&self, node: usize) -> Option<RangeControl> {
        self.control_in_paint_space(|command, transform| match command {
            Primitive::RangeControl {
                node: owner,
                minimum,
                maximum,
                vertical,
                reversed,
                track,
                fill,
                thumb,
            } if *owner == node => Some(RangeControl {
                vertical: *vertical,
                reversed: *reversed,
                local_from_window: transform.inverse()?,
                minimum: *minimum,
                maximum: *maximum,
                track: *track,
                fill: *fill,
                thumb: *thumb,
            }),
            _ => None,
        })
    }

    /// CSS hit testing is based on retained semantic regions, not rasterized
    /// glyph pixels. Commands are interpreted in reverse paint order while
    /// respecting the transform and clip stacks that were active when each
    /// region was emitted (Pointer Events §4.1.3.2 target determination).
    pub fn page_hit_at(&self, point: CssPoint) -> Option<PageHit> {
        let (region, transform) = self.topmost_region_at(point, |region| {
            region.link.is_some() || region.actor.is_some() || region.cursor.is_some()
        })?;
        Some(region.page_hit(transform))
    }

    fn element_region_at(&self, point: CssPoint) -> Option<(&HitRegion, Affine2d)> {
        if !self.content_viewport.contains(point) {
            return None;
        }
        // CSS UI 4 #pointer-events-control and Pointer Events #events-wheelevents:
        // the topmost eligible box owns the gesture, even without a listener.
        self.topmost_region_at(point, |region| region.node != crate::layout2::NO_NODE)
    }

    fn topmost_region_at(
        &self,
        point: CssPoint,
        eligible: impl Fn(&HitRegion) -> bool,
    ) -> Option<(&HitRegion, Affine2d)> {
        let mut hit = None;
        self.visit_at(point, |_, command, transform, local| {
            if let DisplayCommand::HitRegion(region) = command
                && eligible(region)
                && region.contains(local)
            {
                hit = Some((region, transform));
            }
        });
        hit
    }

    /// CSSOM View #dom-document-elementsfrompoint and CSS Transforms 1
    /// #current-transformation-matrix-computation. Map a single query
    /// point once per coordinate space. Clips capture the point in the
    /// space where they were pushed, independently of later transforms.
    /// Keep only the active scopes, even on long, deeply clipped pages.
    fn visit_at<'a>(
        &'a self,
        point: CssPoint,
        mut visit: impl FnMut(usize, &'a DisplayCommand, Affine2d, CssPoint),
    ) {
        let root = (Affine2d::IDENTITY, Some(point));
        let (mut transform, mut local) = root;
        let mut transforms = Vec::new();
        let mut clips = Vec::new();
        let mut visible = true;
        for (index, command) in self.primitives.iter().enumerate() {
            match command {
                DisplayCommand::PushTransform(next) => {
                    transforms.push((transform, local));
                    transform = transform.then(*next);
                    local = transform.inverse().map(|inverse| inverse.map_point(point));
                }
                DisplayCommand::PopTransform => {
                    (transform, local) = transforms.pop().unwrap_or(root);
                }
                DisplayCommand::PushClip(shape) => {
                    clips.push(visible);
                    visible = visible && local.is_some_and(|p| shape_contains(shape, p));
                }
                DisplayCommand::PopClip => visible = clips.pop().unwrap_or(true),
                DisplayCommand::HitRegion(_) | DisplayCommand::GlyphRun { .. } if visible => {
                    if let Some(local) = local {
                        visit(index, command, transform, local);
                    }
                }
                _ => {}
            }
        }
    }

    /// The external playback target (`PagePaint::media_targets`) of the
    /// topmost media element among every box at `point` of `page`, so that
    /// a player's own layers over its video (a poster copy, a click
    /// catcher, controls) do not hide it.
    pub fn media_target_at(&self, page: &PagePaint, point: CssPoint) -> Option<url::Url> {
        if page.media_targets.is_empty() {
            return None;
        }
        self.page_element_hits_at(point)
            .into_iter()
            .find_map(|hit| page.media_targets.get(&hit.node).cloned())
    }

    /// Every CSS box at `point`, in topmost-first paint order, for CSSOM View's
    /// `elementsFromPoint()` algorithm. Unlike the UI's activation hit test,
    /// ordinary non-interactive elements remain candidates. Multiple fragments
    /// associated with the same element collapse to its first (topmost) entry.
    fn page_element_hits_at(&self, point: CssPoint) -> Vec<PageHit> {
        let mut hits = Vec::new();
        self.visit_at(point, |_, command, transform, local| {
            if let DisplayCommand::HitRegion(region) = command
                && region.contains(local)
            {
                hits.push((region, transform));
            }
        });
        let mut seen = HashSet::new();
        hits.into_iter()
            .rev()
            .filter(|(region, _)| seen.insert(region.node))
            .map(|(region, transform)| region.page_hit(transform))
            .collect()
    }

    /// Semantic interactive regions in document paint order. Unlike pointer
    /// hit testing this intentionally retains regions outside the current
    /// viewport clip so keyboard traversal can move focus to them and then
    /// scroll them into view.
    pub fn interactive_hits(&self) -> Vec<PageHit> {
        let states = primitive_states(&self.primitives);
        self.primitives
            .iter()
            .enumerate()
            .filter_map(|(index, primitive)| {
                let DisplayCommand::HitRegion(region) = primitive else {
                    return None;
                };
                (region.link.is_some() || region.actor.is_some())
                    .then(|| region.page_hit(states[index].transform))
            })
            .collect()
    }

    /// HTML sequential focus order is independent of paint order. Retain
    /// transformed, offscreen geometry and one anchor per focusable area.
    pub fn ordered_focus_hits(&self, order: &[usize]) -> Vec<PageHit> {
        let states = primitive_states(&self.primitives);
        // Most nodes occur once, even when their box is fragmented. A
        // shared image map deliberately repeats each area's node in the
        // order. Keep one result per requested occurrence without cloning
        // page hits for every unrelated text and background box.
        let mut wanted = std::collections::HashMap::with_capacity(order.len());
        let mut next = vec![None; order.len()];
        let mut hits = vec![None; order.len()];
        for (i, &node) in order.iter().enumerate().rev() {
            next[i] = wanted.insert(node, i);
        }
        for (index, primitive) in self.primitives.iter().enumerate() {
            if let DisplayCommand::HitRegion(region) = primitive
                && let Some(slot) = wanted.get_mut(&region.node)
                && *slot != usize::MAX
            {
                hits[*slot] = Some(region.page_hit(states[index].transform));
                *slot = next[*slot].unwrap_or(usize::MAX);
            }
        }
        hits.into_iter().flatten().collect()
    }

    /// Return the closest Parley cluster boundary under a pointer.
    pub fn text_position_at(&self, point: CssPoint) -> Option<TextPosition> {
        let mut hit = None;
        self.visit_at(point, |index, command, _, local| {
            if let DisplayCommand::GlyphRun { origin, shaped, .. } = command {
                let bounds = CssRect::new(
                    origin.x,
                    origin.y,
                    shaped.advance.max(1.0),
                    shaped.line_height.max(1.0),
                );
                if bounds.contains(local) {
                    hit = Some((index, shaped, local.x - origin.x));
                }
            }
        });
        let (command, shaped, x) = hit?;
        let cluster = shaped.clusters.iter().min_by(|left, right| {
            let left_distance = distance_to_cluster(x, left.x, left.advance);
            let right_distance = distance_to_cluster(x, right.x, right.advance);
            left_distance.total_cmp(&right_distance)
        });
        let byte = cluster.map_or(0, |cluster| {
            let after = x >= cluster.x + cluster.advance / 2.0;
            match (cluster.rtl, after) {
                (false, false) | (true, true) => cluster.text_range.start,
                _ => cluster.text_range.end,
            }
        });
        Some(TextPosition { command, byte })
    }

    pub fn selected_text(&self, selection: TextSelection) -> String {
        let (start, end) = ordered_selection(selection);
        let mut output = String::new();
        let mut previous_y: Option<f32> = None;
        for (index, primitive) in self
            .primitives
            .iter()
            .enumerate()
            .take(end.command.saturating_add(1))
            .skip(start.command)
        {
            let DisplayCommand::GlyphRun { origin, shaped, .. } = primitive else {
                continue;
            };
            let from = if index == start.command {
                start.byte
            } else {
                0
            };
            let to = if index == end.command {
                end.byte
            } else {
                shaped.text.len()
            };
            let Some(text) = shaped
                .text
                .get(from.min(shaped.text.len())..to.min(shaped.text.len()))
            else {
                continue;
            };
            if previous_y.is_some_and(|y| (origin.y - y).abs() > shaped.line_height * 0.5)
                && !output.ends_with('\n')
            {
                output.push('\n');
            }
            output.push_str(text);
            previous_y = Some(origin.y);
        }
        output
    }

    pub fn find_text(&self, query: &str) -> Vec<TextSelection> {
        if query.is_empty() {
            return Vec::new();
        }
        let folded_query = query.to_lowercase();
        let mut matches = Vec::new();
        for (command, primitive) in self.primitives.iter().enumerate() {
            let DisplayCommand::GlyphRun { shaped, .. } = primitive else {
                continue;
            };
            let folded = shaped.text.to_lowercase();
            if folded.len() == shaped.text.len() && folded_query.len() == query.len() {
                for (start, _) in folded.match_indices(&folded_query) {
                    matches.push(TextSelection {
                        anchor: TextPosition {
                            command,
                            byte: start,
                        },
                        focus: TextPosition {
                            command,
                            byte: start + query.len(),
                        },
                    });
                }
            } else {
                for (start, _) in shaped.text.match_indices(query) {
                    matches.push(TextSelection {
                        anchor: TextPosition {
                            command,
                            byte: start,
                        },
                        focus: TextPosition {
                            command,
                            byte: start + query.len(),
                        },
                    });
                }
            }
        }
        matches
    }

    pub fn selection_rects(&self, selection: TextSelection) -> Vec<CssRect> {
        let mut rects = Vec::new();
        self.collect_selection_rects(selection, &primitive_states(&self.primitives), &mut rects);
        rects
    }

    /// HTML #find-in-page. The matches all refer to the original scene.
    /// Their order can differ from paint order after merging hidden results.
    /// Compute the transform table once and preserve caller order, including
    /// the active match. Appending fills leaves existing command indices valid.
    pub fn append_text_highlights(
        &mut self,
        highlights: impl IntoIterator<Item = (TextSelection, PaintColor)>,
    ) {
        let mut highlights = highlights.into_iter().peekable();
        if highlights.peek().is_none() {
            return;
        }
        let states = primitive_states(&self.primitives);
        let mut rects = Vec::new();
        for (selection, color) in highlights {
            self.collect_selection_rects(selection, &states, &mut rects);
            self.primitives.extend(
                rects
                    .drain(..)
                    .map(|rect| DisplayCommand::FillRect { rect, color }),
            );
        }
    }

    fn collect_selection_rects(
        &self,
        selection: TextSelection,
        states: &[PrimitiveState],
        rects: &mut Vec<CssRect>,
    ) {
        let (start, end) = ordered_selection(selection);
        for (index, state) in states
            .iter()
            .enumerate()
            .take(end.command.saturating_add(1))
            .skip(start.command)
        {
            let DisplayCommand::GlyphRun { origin, shaped, .. } = &self.primitives[index] else {
                continue;
            };
            let from = if index == start.command {
                start.byte
            } else {
                0
            };
            let to = if index == end.command {
                end.byte
            } else {
                shaped.text.len()
            };
            for cluster in &shaped.clusters {
                if cluster.text_range.end <= from || cluster.text_range.start >= to {
                    continue;
                }
                rects.push(transformed_bounds(
                    CssRect::new(
                        origin.x + cluster.x,
                        origin.y,
                        cluster.advance.max(1.0),
                        shaped.line_height.max(1.0),
                    ),
                    state.transform,
                ));
            }
        }
    }

    pub fn scroll_container_at(&self, point: CssPoint) -> Option<&ScrollContainer> {
        let (hit, _) = self.element_region_at(point)?;
        self.scrollport_for_hit(hit)
    }

    fn scrollport_for_hit(&self, hit: &HitRegion) -> Option<&ScrollContainer> {
        let node = hit.scroll_target?;
        self.page_scroll_containers.iter().find(|c| c.node == node)
    }

    pub fn scroll_chain_at(&self, point: CssPoint) -> Vec<ScrollContainer> {
        self.wheel_target_at(point).1
    }

    /// The wheel event and its default scroll action start at the same hit.
    pub fn wheel_target_at(&self, point: CssPoint) -> (Option<usize>, Vec<ScrollContainer>) {
        let Some((hit, _)) = self.element_region_at(point) else {
            return (None, Vec::new());
        };
        let chain = self.scrollport_for_hit(hit).map_or_else(Vec::new, |first| {
            std::iter::once(first)
                .chain(first.ancestors.iter().filter_map(|node| {
                    self.page_scroll_containers.iter().find(|c| c.node == *node)
                }))
                .cloned()
                .collect()
        });
        (hit.actor, chain)
    }

    /// The page's main content scrollport when its viewport is locked.
    pub fn principal_scrollport(&self) -> Option<&ScrollContainer> {
        self.page_scroll_containers
            .iter()
            .find(|container| container.principal)
    }

    pub fn vertical_heart_fraction(&self, viewport_offset: f32) -> Option<f32> {
        if let Some(container) = self.principal_scrollport() {
            let [_, (min, max)] = container.scroll_limits();
            return Some(((container.offset.y - min) / (max - min)).clamp(0.0, 1.0));
        }
        scrollbar_fraction(
            viewport_offset,
            self.page_size.height,
            self.content_viewport.height,
        )
    }

    /// Overlay canonical page paint into the chrome's content viewport.
    pub fn append_page(&mut self, page: &PagePaint, scroll: CssPoint) {
        self.append_page_at(page, scroll, 0.0);
    }

    /// Overlay page paint while sampling CSS Animations at `elapsed_seconds`
    /// on the document timeline. Keeping the time parameter in scene
    /// composition preserves a stable layout/display list between frames.
    pub fn append_page_at(&mut self, page: &PagePaint, scroll: CssPoint, elapsed_seconds: f32) {
        self.append_page_with_scroll_offsets(page, scroll, elapsed_seconds, &HashMap::new());
    }

    /// CSSOM View #scrolling: native scrolling changes composition properties,
    /// independently of page tasks. Keep the immutable layout shared with the
    /// actor; changing an offset must not copy its entire display list.
    pub fn append_page_with_scroll_offsets(
        &mut self,
        page: &PagePaint,
        scroll: CssPoint,
        elapsed_seconds: f32,
        offsets: &HashMap<usize, CssPoint>,
    ) {
        self.append_page_with_selection(page, scroll, elapsed_seconds, offsets, None);
    }

    /// Compose page paint with a selection's highlight painted in paint
    /// order (CSS Pseudo 4 #highlight-painting): each selected run's
    /// highlight background directly below its text, so content painted
    /// later (a sticky header, a positioned overlay) still covers it, and
    /// clips and transforms apply to it as to the text.
    pub fn append_page_with_selection(
        &mut self,
        page: &PagePaint,
        scroll: CssPoint,
        elapsed_seconds: f32,
        offsets: &HashMap<usize, CssPoint>,
        selection: Option<&PageSelection>,
    ) {
        // A scroll composes the display list again. Grow once to the same
        // power-of-two capacity that repeated pushes would reach, retaining
        // headroom for fixed layers, highlights and browser chrome.
        let commands = page.primitives.len() + 5; // background, clip and transform pairs
        let total = self.primitives.len() + commands;
        if total > self.primitives.capacity() {
            self.primitives
                .reserve(total.next_power_of_two() - self.primitives.len());
        }
        let mut cursor = selection.and_then(|selection| selection::cursor(page, selection));
        let scroll_containers = scroll_container_index(page, offsets);
        self.canvas_images.extend(
            page.canvas_images
                .iter()
                .map(|(_, canvas)| (canvas.handle, canvas.clone())),
        );
        self.page_size = page
            .user_scroll_size
            .unwrap_or(CssSize::new(page.width, page.height));
        self.page_scroll_containers = page
            .scroll_containers
            .iter()
            .cloned()
            .map(|mut container| {
                if let Some(property) = scroll_containers.get(&container.node) {
                    container.offset = property.offset;
                }
                let ancestor_scroll = container
                    .ancestors
                    .iter()
                    .filter_map(|node| scroll_containers.get(node))
                    .fold(CssPoint::default(), |sum, c| {
                        CssPoint::new(sum.x + c.offset.x, sum.y + c.offset.y)
                    });
                let document_scroll = if container.fixed {
                    CssPoint::default()
                } else {
                    scroll
                };
                container.viewport = container.viewport.translate(
                    self.content_viewport.x - document_scroll.x - ancestor_scroll.x,
                    self.content_viewport.y - document_scroll.y - ancestor_scroll.y,
                );
                container
            })
            .collect();
        self.primitives.push(Primitive::FillRect {
            rect: self.content_viewport,
            color: page
                .background
                .unwrap_or(PaintColor::Rgba(255, 255, 255, 255)),
        });
        self.primitives
            .push(Primitive::PushClip(PaintShape::Rect(self.content_viewport)));
        // A fixed box is not automatically a topmost overlay. CSS Positioned
        // Layout §2.2 makes it a stacking context, while CSS 2.1 Appendix E
        // §E.2 still orders z-index:auto siblings in tree order. Backdrop
        // fixed boxes therefore paint in a viewport-pinned underlay slot.
        if !page.fixed_under_primitives.is_empty() {
            self.primitives
                .push(Primitive::PushTransform(Affine2d::translate(
                    self.content_viewport.x,
                    self.content_viewport.y,
                )));
            self.append_sticky_commands(
                &page.fixed_under_primitives,
                &scroll_containers,
                CssPoint::default(),
                elapsed_seconds,
                &mut cursor,
                &page.replaced_images,
            );
            self.primitives.push(Primitive::PopTransform);
        }
        self.primitives
            .push(Primitive::PushTransform(Affine2d::translate(
                self.content_viewport.x - scroll.x,
                self.content_viewport.y - scroll.y,
            )));
        self.append_sticky_commands(
            &page.primitives,
            &scroll_containers,
            scroll,
            elapsed_seconds,
            &mut cursor,
            &page.replaced_images,
        );
        self.primitives.push(Primitive::PopTransform);

        // Fixed-position descendants use the viewport as their containing
        // block: chrome offset applies, document scroll deliberately does not.
        if !page.fixed_interleaved && !page.fixed_primitives.is_empty() {
            self.primitives
                .push(Primitive::PushTransform(Affine2d::translate(
                    self.content_viewport.x,
                    self.content_viewport.y,
                )));
            self.append_sticky_commands(
                &page.fixed_primitives,
                &scroll_containers,
                CssPoint::default(),
                elapsed_seconds,
                &mut cursor,
                &page.replaced_images,
            );
            self.primitives.push(Primitive::PopTransform);
        }
        // Top-layer boxes are painted after the document's root stacking
        // context. Absolute entries use document coordinates; fixed entries
        // use viewport coordinates, but both escape ancestor clips/transforms.
        for entry in &page.top_layer {
            let entry_scroll = if entry.fixed {
                CssPoint::default()
            } else {
                scroll
            };
            self.primitives
                .push(Primitive::PushTransform(Affine2d::translate(
                    self.content_viewport.x - entry_scroll.x,
                    self.content_viewport.y - entry_scroll.y,
                )));
            self.append_sticky_commands(
                &entry.primitives,
                &scroll_containers,
                entry_scroll,
                elapsed_seconds,
                &mut cursor,
                &page.replaced_images,
            );
            self.primitives.push(Primitive::PopTransform);
        }
        self.primitives.push(Primitive::PopClip);
    }

    fn append_sticky_commands(
        &mut self,
        commands: &[Primitive],
        scroll_containers: &HashMap<usize, ScrollProperty>,
        viewport_scroll: CssPoint,
        elapsed_seconds: f32,
        selection: &mut Option<selection::SelectionCursor<'_>>,
        replaced_images: &HashSet<usize>,
    ) {
        // CSS Overflow scroll scopes retain their offsets between paints.
        // Resolve each scope by identity, without scanning every unrelated
        // scrollport for every command on a large page.
        let mut animation_layers = Vec::new();
        let mut sticky_movements: Vec<CssPoint> = Vec::new();
        let mut fixed_depth = 0usize;
        for command in commands {
            // A new coordinate space ends the line a highlight could join.
            if let Some(cursor) = selection.as_mut()
                && matches!(
                    command,
                    Primitive::PushTransform(_)
                        | Primitive::PopTransform
                        | Primitive::BeginSticky(_)
                        | Primitive::EndSticky
                        | Primitive::BeginScroll(_)
                        | Primitive::EndScroll
                        | Primitive::BeginFixed
                        | Primitive::EndFixed
                        | Primitive::BeginCssAnimation(_)
                        | Primitive::EndCssAnimation
                        | Primitive::BeginMarquee(_)
                        | Primitive::EndMarquee
                )
            {
                cursor.line_tail = None;
            }
            match command {
                Primitive::BeginSticky(constraint) => {
                    let resolve = |node: Option<usize>| {
                        node.and_then(|node| scroll_containers.get(&node))
                            .map(|container| (container.offset, container.viewport))
                            .unwrap_or((
                                if fixed_depth == 0 {
                                    viewport_scroll
                                } else {
                                    CssPoint::default()
                                },
                                CssRect::new(
                                    0.0,
                                    0.0,
                                    self.content_viewport.width,
                                    self.content_viewport.height,
                                ),
                            ))
                    };
                    let (x_scroll, x_view) = resolve(constraint.horizontal_container);
                    let (y_scroll, y_view) = resolve(constraint.container);
                    let scroll = CssPoint::new(x_scroll.x, y_scroll.y);
                    let viewport = CssRect::new(x_view.x, y_view.y, x_view.width, y_view.height);
                    let parent = sticky_movements.last().copied().unwrap_or_default();
                    let offset = constraint.offset_with_parent(scroll, viewport, parent);
                    sticky_movements.push(CssPoint::new(parent.x + offset.x, parent.y + offset.y));
                    self.primitives
                        .push(Primitive::PushTransform(Affine2d::translate(
                            offset.x, offset.y,
                        )));
                }
                Primitive::EndSticky => {
                    sticky_movements.pop();
                    self.primitives.push(Primitive::PopTransform);
                }
                Primitive::BeginScroll(node) => {
                    let offset = scroll_containers
                        .get(node)
                        .map(|container| container.offset)
                        .unwrap_or_default();
                    self.primitives
                        .push(Primitive::PushTransform(Affine2d::translate(
                            -offset.x, -offset.y,
                        )));
                }
                Primitive::EndScroll => self.primitives.push(Primitive::PopTransform),
                Primitive::BeginFixed => {
                    fixed_depth += 1;
                    self.primitives
                        .push(Primitive::PushTransform(Affine2d::translate(
                            viewport_scroll.x,
                            viewport_scroll.y,
                        )))
                }
                Primitive::EndFixed => {
                    fixed_depth = fixed_depth.saturating_sub(1);
                    self.primitives.push(Primitive::PopTransform);
                }
                Primitive::BeginCssAnimation(scope) => {
                    self.primitives
                        .push(Primitive::PushTransform(sample_css_animation_scope(
                            scope,
                            elapsed_seconds,
                        )));
                    let opacity = sample_css_animation_opacity(scope, elapsed_seconds);
                    if let Some(opacity) = opacity {
                        let mut layer =
                            CompositingLayer::new(opacity, BlendMode::Normal, Arc::from([]));
                        layer.backdrop_root =
                            css_animation_opacity_backdrop_root(scope, elapsed_seconds, opacity);
                        self.primitives.push(Primitive::PushLayer(layer));
                    }
                    animation_layers.push(opacity.is_some());
                }
                Primitive::EndCssAnimation => {
                    if animation_layers.pop().unwrap_or(false) {
                        self.primitives.push(Primitive::PopLayer);
                    }
                    self.primitives.push(Primitive::PopTransform);
                }
                Primitive::BeginMarquee(scope) => {
                    let translation = sample_marquee_scope(scope, elapsed_seconds);
                    self.primitives
                        .push(Primitive::PushTransform(Affine2d::translate(
                            translation.x,
                            translation.y,
                        )));
                }
                Primitive::EndMarquee => self.primitives.push(Primitive::PopTransform),
                Primitive::GlyphRun {
                    shaped,
                    selection: run,
                    ..
                } if let Some(cursor) = selection.as_mut() => {
                    let selected = cursor.next_run(&shaped.text, run);
                    self.push_highlighted_run(command, &selected, &mut cursor.line_tail);
                }
                Primitive::Image {
                    rect, clip, node, ..
                } if replaced_images.contains(node)
                    && let Some(cursor) = selection.as_mut() =>
                {
                    self.primitives.push(command.clone());
                    if cursor.next_replaced(*node)
                        && let Some(rect) =
                            clip.map_or(Some(*rect), |clip| intersect_css_rect(*rect, clip))
                    {
                        self.primitives.push(Primitive::FillRect {
                            rect,
                            color: cursor.wash(),
                        });
                    }
                }
                other => self.primitives.push(other.clone()),
            }
        }
    }
}

/// Resolve CSSOM View hit-test candidates against the same composed display
/// list used by the graphical frontend. `point` is viewport-relative and
/// `scroll` is the top-level viewport scroll in CSS pixels.
pub fn page_element_hits_at(
    page: &PagePaint,
    viewport: CssSize,
    scroll: CssPoint,
    point: CssPoint,
) -> Vec<PageHit> {
    chromeless_scene(page, viewport, scroll).page_element_hits_at(point)
}

/// The graphical frontend's activation hit test ([`Scene::page_hit_at`])
/// against a page without browser chrome, for frontends that retain no
/// scene (headless click replay). `point` is viewport-relative.
pub fn page_activation_hit_at(
    page: &PagePaint,
    viewport: CssSize,
    scroll: CssPoint,
    point: CssPoint,
) -> Option<PageHit> {
    chromeless_scene(page, viewport, scroll).page_hit_at(point)
}

/// Compose the same page coordinates used for rendered layout, without a
/// native window or browser chrome.
pub fn chromeless_scene(page: &PagePaint, viewport: CssSize, scroll: CssPoint) -> Scene {
    compose_chromeless(
        page,
        viewport,
        ImageStore::default(),
        scroll,
        &HashMap::new(),
        0.,
    )
}

/// Compose the controller's current viewport. Native input and a snapshot
/// must apply the same scroll properties, including actor-only scroll updates
/// delivered without a new display list (CSSOM View §5).
pub fn chromeless_interactive_scene(
    page: &PagePaint,
    viewport: CssSize,
    interaction: &crate::core::InteractionState,
) -> Scene {
    compose_chromeless(
        page,
        viewport,
        ImageStore::default(),
        interaction.scroll,
        &interaction.nested_scroll,
        0.,
    )
}

fn compose_chromeless(
    page: &PagePaint,
    viewport: CssSize,
    store: ImageStore,
    scroll: CssPoint,
    offsets: &HashMap<usize, CssPoint>,
    elapsed_seconds: f32,
) -> Scene {
    let physical = PhysicalSize::new(
        viewport.width.ceil().max(1.0) as u32,
        viewport.height.ceil().max(1.0) as u32,
    );
    let metrics = ViewportMetrics::from_physical(physical, Default::default());
    let mut scene = Scene {
        viewport: metrics,
        primitives: Vec::new(),
        controls: Vec::new(),
        content_viewport: CssRect::new(0.0, 0.0, viewport.width, viewport.height),
        image_store: store,
        canvas_images: Default::default(),
        page_scroll_containers: Vec::new(),
        page_size: CssSize::default(),
    };
    scene.append_page_with_scroll_offsets(page, scroll, elapsed_seconds, offsets);
    scene
}

/// Sample HTML's discrete marquee motion. The scroll interval and distance
/// define a maximum movement per frame (HTML §16.3.1); quantizing the elapsed
/// document timeline to that interval preserves the legacy stepped cadence
/// without timers or DOM relayout.
fn sample_marquee_scope(scope: &MarqueeScope, elapsed_seconds: f32) -> CssPoint {
    if scope.scroll_distance <= 0.0 || scope.scroll_interval_seconds <= 0.0 {
        return CssPoint::default();
    }
    let sampled_at = if scope.running {
        elapsed_seconds
    } else {
        scope.paused_at_seconds.unwrap_or(0.0)
    };
    let elapsed_seconds = (sampled_at.max(0.0) - scope.paused_total_seconds.max(0.0)).max(0.0);
    let horizontal = matches!(
        scope.direction,
        MarqueeDirection::Left | MarqueeDirection::Right
    );
    let (viewport_start, viewport_end, content_start, content_end) = if horizontal {
        (
            scope.viewport.x,
            scope.viewport.x + scope.viewport.width,
            scope.content.x,
            scope.content.x + scope.content.width,
        )
    } else {
        (
            scope.viewport.y,
            scope.viewport.y + scope.viewport.height,
            scope.content.y,
            scope.content.y + scope.content.height,
        )
    };
    let forward = matches!(
        scope.direction,
        MarqueeDirection::Left | MarqueeDirection::Up
    );
    let (mut start, mut end) = match scope.behavior {
        MarqueeBehavior::Scroll => {
            if forward {
                (viewport_end - content_start, viewport_start - content_end)
            } else {
                (viewport_start - content_end, viewport_end - content_start)
            }
        }
        MarqueeBehavior::Slide => {
            if forward {
                (viewport_end - content_start, viewport_start - content_start)
            } else {
                (viewport_start - content_end, viewport_end - content_end)
            }
        }
        MarqueeBehavior::Alternate => {
            if forward {
                (viewport_end - content_end, viewport_start - content_start)
            } else {
                (viewport_start - content_start, viewport_end - content_end)
            }
        }
    };
    let distance = (end - start).abs();
    if distance <= f32::EPSILON {
        return CssPoint::default();
    }
    let steps = (distance / scope.scroll_distance).ceil().max(1.0) as u64;
    let frame = (elapsed_seconds.max(0.0) / scope.scroll_interval_seconds).floor() as u64;
    // A resetting traversal needs a distinct terminal sample. Otherwise the
    // modulo wraps on the very tick that reaches the far edge, so up to one
    // whole scroll-distance of content remains visible forever. Alternate
    // motion can share that boundary sample with the next, reversed leg.
    let frames_per_loop = if scope.behavior == MarqueeBehavior::Alternate {
        steps
    } else {
        steps.saturating_add(1)
    };
    let loop_index = frame / frames_per_loop;
    if let Some(count) = scope.loop_count
        && loop_index >= u64::from(count)
    {
        // HTML Rendering §15.5.13 turns a finite marquee off only after the
        // current traversal has ended. Its contents therefore remain at that
        // traversal's end edge; snapping a scroll marquee back to its start
        // edge made the last frame visibly jump.
        let value = if scope.behavior == MarqueeBehavior::Alternate && count % 2 == 0 {
            start
        } else {
            end
        };
        return if horizontal {
            CssPoint::new(value, 0.0)
        } else {
            CssPoint::new(0.0, value)
        };
    }
    if scope.behavior == MarqueeBehavior::Alternate && loop_index % 2 == 1 {
        std::mem::swap(&mut start, &mut end);
    }
    let progress = ((frame % frames_per_loop) as f32 * scope.scroll_distance / distance).min(1.0);
    let value = start + (end - start) * progress;
    if horizontal {
        CssPoint::new(value, 0.0)
    } else {
        CssPoint::new(0.0, value)
    }
}

/// The transform a CSS animation scope applies around the element's paint.
/// CSS Animations 1 §4.2: later animations override earlier animations that
/// affect the same property. An animated `top` translates; an animated
/// `transform` owns the group's matrix, including its unfilled fallback.
fn sample_css_animation_scope(scope: &CssAnimationScope, elapsed_seconds: f32) -> Affine2d {
    if let Some(composed) = &scope.composition {
        return composed
            .stack
            .sample("transform", f64::from(elapsed_seconds))
            .and_then(|value| {
                crate::layout2::transform::animation_steps(
                    &value,
                    composed.units,
                    composed.viewport,
                    composed.reference,
                )
            })
            .map_or(Affine2d::IDENTITY, |steps| {
                transform_about_origin(
                    compose_transform_steps(&steps),
                    composed.individuals,
                    composed.origin,
                    composed.origin_z,
                )
            });
    }
    let mut position = None;
    let mut transform = scope
        .animations
        .iter()
        .find(|animation| !animation.transform.is_empty())
        .map(|animation| animation.static_transform);
    for animation in &scope.animations {
        let Some(progress) = css_animation_progress(animation, elapsed_seconds) else {
            continue;
        };
        if !animation.position.is_empty() {
            position = Some(sample_css_animation_track(
                &animation.position,
                progress,
                &animation.timing_function,
            ));
        }
        if !animation.transform.is_empty() {
            transform = Some(transform_about_origin(
                sample_transform_track(&animation.transform, progress, &animation.timing_function),
                animation.individual_transform,
                animation.transform_origin,
                animation.transform_origin_z,
            ));
        }
    }
    let position = position.unwrap_or_default();
    Affine2d::translate(position.x, position.y).then(transform.unwrap_or(Affine2d::IDENTITY))
}

/// CSS Transforms 2 #ctm: origin depth, individual transforms, and the
/// complete animated list are composed before flattening. Applying an
/// inverse of the initial matrix would prevent a singular start from ever
/// becoming visible (CSS Transforms 1 #transform-function-lists).
fn transform_about_origin(
    transform: matrix3d::Matrix3d,
    individuals: matrix3d::Matrix3d,
    origin: CssPoint,
    depth: f32,
) -> Affine2d {
    let matrix = matrix3d::multiply(
        &matrix3d::translate(origin.x, origin.y, depth),
        &individuals,
    );
    let matrix = matrix3d::multiply(&matrix, &transform);
    let matrix = matrix3d::multiply(&matrix, &matrix3d::translate(-origin.x, -origin.y, -depth));
    matrix3d::flatten(&matrix, origin)
}

/// The transform list's matrix at `progress`, each keyframe interval eased
/// by the animation's timing function.
fn sample_transform_track(
    track: &[CssTransformFrame],
    progress: f32,
    timing_function: &str,
) -> matrix3d::Matrix3d {
    let compose = |frame: &CssTransformFrame| compose_transform_steps(&frame.steps);
    let (Some(first), Some(last)) = (track.first(), track.last()) else {
        return matrix3d::IDENTITY;
    };
    if progress <= first.offset {
        return compose(first);
    }
    if progress >= last.offset {
        return compose(last);
    }
    let Some(window) = track
        .windows(2)
        .find(|window| progress >= window[0].offset && progress <= window[1].offset)
    else {
        return compose(last);
    };
    let span = (window[1].offset - window[0].offset).max(f32::EPSILON);
    let t = css_timing_progress(timing_function, (progress - window[0].offset) / span);
    interpolate_transform_matrix(&window[0].steps, &window[1].steps, t)
}

/// The absolute group opacity of a scope's last active opacity animation
/// (CSS Animations 1 §4.2, CSS Color 4 #transparency).
fn sample_css_animation_opacity(scope: &CssAnimationScope, elapsed_seconds: f32) -> Option<f32> {
    if let Some(composed) = &scope.composition {
        return composed
            .stack
            .sample("opacity", f64::from(elapsed_seconds))?
            .parse::<f32>()
            .ok()
            .map(|v| v.clamp(0., 1.));
    }
    scope
        .animations
        .iter()
        .filter(|animation| !animation.opacity.is_empty())
        .filter_map(|animation| {
            let progress = css_animation_progress(animation, elapsed_seconds)?;
            Some(
                sample_css_animation_track(
                    &animation.opacity,
                    progress,
                    &animation.timing_function,
                )
                .x,
            )
        })
        .next_back()
        .or_else(|| {
            scope
                .animations
                .iter()
                .find(|animation| !animation.opacity.is_empty())
                .map(|animation| animation.static_opacity)
        })
        .map(|opacity| opacity.clamp(0.0, 1.0))
}

/// Filter Effects 2 #BackdropRoot and CSS Animations 1 #animations: a
/// transform alone is not a backdrop root. Opacity animation acts as an
/// implicit will-change hint before it finishes and while it fills forwards;
/// an underlying transition only needs the root while opacity is below one.
fn css_animation_opacity_backdrop_root(
    scope: &CssAnimationScope,
    seconds: f32,
    opacity: f32,
) -> bool {
    opacity < 1.
        || scope.animations.iter().any(|animation| {
            !animation.opacity.is_empty()
                && (matches!(animation.fill_mode.as_str(), "forwards" | "both")
                    || animation.current_time(seconds)
                        < (animation.delay_seconds
                            + animation.duration_seconds
                                * animation.iteration_count.unwrap_or(f32::INFINITY))
                        .max(0.))
        })
}

/// When one animation's sampled value next changes; see
/// [`PagePaint::css_animation_wake`]. Mirrors `css_animation_progress`: an
/// effect without a positive duration or iteration count never applies, and
/// the active interval spans `duration * iteration count` after the delay.
fn css_animation_wake(animation: &CssPaintAnimation, elapsed_seconds: f32) -> Option<f32> {
    if !animation.running || animation.hold_seconds.is_some() || animation.duration_seconds <= 0.0 {
        return None;
    }
    let local = animation.current_time(elapsed_seconds) - animation.delay_seconds;
    if local < 0.0 {
        // Before phase: constant until the before-active boundary time.
        return Some(-local);
    }
    match animation.iteration_count {
        // `infinite`: the active phase never ends.
        None => Some(0.0),
        Some(count) if count <= 0.0 => None,
        Some(count) => (local < animation.duration_seconds * count).then_some(0.0),
    }
}

fn css_animation_progress(animation: &CssPaintAnimation, elapsed_seconds: f32) -> Option<f32> {
    if animation.duration_seconds <= 0.0 {
        return None;
    }
    let local = animation.current_time(elapsed_seconds) - animation.delay_seconds;
    let fills_backwards = matches!(animation.fill_mode.as_str(), "backwards" | "both");
    let fills_forwards = matches!(animation.fill_mode.as_str(), "forwards" | "both");
    let (iteration, mut progress) = if local < 0.0 {
        if !fills_backwards {
            return None;
        }
        (0u64, 0.0)
    } else if let Some(count) = animation.iteration_count {
        if count <= 0.0 {
            return None;
        }
        let total = animation.duration_seconds * count;
        if local >= total {
            if !fills_forwards {
                return None;
            }
            let whole = count.floor();
            let fraction = count - whole;
            if fraction > 0.0 {
                (whole as u64, fraction)
            } else {
                (whole.max(1.0) as u64 - 1, 1.0)
            }
        } else {
            let overall = local / animation.duration_seconds;
            (overall.floor() as u64, overall.fract())
        }
    } else {
        let overall = local / animation.duration_seconds;
        (overall.floor() as u64, overall.fract())
    };
    let reverse = match animation.direction.as_str() {
        "reverse" => true,
        "alternate" => iteration % 2 == 1,
        "alternate-reverse" => iteration % 2 == 0,
        _ => false,
    };
    if reverse {
        progress = 1.0 - progress;
    }
    Some(progress.clamp(0.0, 1.0))
}

fn sample_css_animation_track(
    track: &[CssAnimationPoint],
    progress: f32,
    timing_function: &str,
) -> CssPoint {
    let Some(first) = track.first() else {
        return CssPoint::default();
    };
    if progress <= first.offset {
        return first.value;
    }
    let Some(last) = track.last() else {
        return first.value;
    };
    if progress >= last.offset {
        return last.value;
    }
    let Some(window) = track
        .windows(2)
        .find(|window| progress >= window[0].offset && progress <= window[1].offset)
    else {
        return last.value;
    };
    let span = (window[1].offset - window[0].offset).max(f32::EPSILON);
    let t = css_timing_progress(timing_function, (progress - window[0].offset) / span);
    CssPoint::new(
        window[0].value.x + (window[1].value.x - window[0].value.x) * t,
        window[0].value.y + (window[1].value.y - window[0].value.y) * t,
    )
}

fn css_timing_progress(value: &str, x: f32) -> f32 {
    let value = value.trim().to_ascii_lowercase();
    if value == "linear" {
        return x;
    }
    let control = match value.as_str() {
        "ease" => Some((0.25, 0.1, 0.25, 1.0)),
        "ease-in" => Some((0.42, 0.0, 1.0, 1.0)),
        "ease-out" => Some((0.0, 0.0, 0.58, 1.0)),
        "ease-in-out" => Some((0.42, 0.0, 0.58, 1.0)),
        _ => value
            .strip_prefix("cubic-bezier(")
            .and_then(|body| body.strip_suffix(')'))
            .and_then(|body| {
                let values = body
                    .split(',')
                    .map(|part| part.trim().parse::<f32>().ok())
                    .collect::<Option<Vec<_>>>()?;
                (values.len() == 4
                    && (0.0..=1.0).contains(&values[0])
                    && (0.0..=1.0).contains(&values[2]))
                .then_some((values[0], values[1], values[2], values[3]))
            }),
    };
    let Some((x1, y1, x2, y2)) = control else {
        return x;
    };
    // Invert the x component of the cubic Bézier monotonically. CSS Easing 1
    // restricts x1/x2 to [0,1], so bounded bisection is deterministic.
    let bezier = |t: f32, a: f32, b: f32| {
        let mt = 1.0 - t;
        3.0 * mt * mt * t * a + 3.0 * mt * t * t * b + t * t * t
    };
    let mut low = 0.0;
    let mut high = 1.0;
    for _ in 0..16 {
        let mid = (low + high) * 0.5;
        if bezier(mid, x1, x2) < x {
            low = mid;
        } else {
            high = mid;
        }
    }
    bezier((low + high) * 0.5, y1, y2).clamp(0.0, 1.0)
}

fn ordered_selection(selection: TextSelection) -> (TextPosition, TextPosition) {
    if selection.anchor <= selection.focus {
        (selection.anchor, selection.focus)
    } else {
        (selection.focus, selection.anchor)
    }
}

fn distance_to_cluster(x: f32, start: f32, advance: f32) -> f32 {
    if x < start {
        start - x
    } else if x > start + advance {
        x - start - advance
    } else {
        0.0
    }
}

fn primitive_states(primitives: &[Primitive]) -> Vec<PrimitiveState> {
    let mut result = Vec::with_capacity(primitives.len());
    let mut transform = Affine2d::IDENTITY;
    let mut stack = Vec::new();
    for primitive in primitives {
        result.push(PrimitiveState { transform });
        match primitive {
            Primitive::PushTransform(next) => {
                stack.push(transform);
                transform = transform.then(*next);
            }
            Primitive::PopTransform => transform = stack.pop().unwrap_or(Affine2d::IDENTITY),
            _ => {}
        }
    }
    result
}

fn shape_contains(shape: &PaintShape, point: CssPoint) -> bool {
    match shape {
        // CSS Shapes 1 #funcdef-polygon: close the last edge and evaluate
        // the specified SVG fill rule, including concave/self-crossing paths.
        PaintShape::Polygon { points, evenodd } => {
            if points.len() < 3 {
                return false;
            }
            let mut winding: i32 = 0;
            for (&a, &b) in points
                .iter()
                .zip(points.iter().cycle().skip(1))
                .take(points.len())
            {
                let side = (b.x - a.x) * (point.y - a.y) - (point.x - a.x) * (b.y - a.y);
                if side == 0.
                    && (a.x != b.x || a.y != b.y)
                    && point.x >= a.x.min(b.x)
                    && point.x <= a.x.max(b.x)
                    && point.y >= a.y.min(b.y)
                    && point.y <= a.y.max(b.y)
                {
                    return true;
                }
                if a.y <= point.y && b.y > point.y && side > 0. {
                    winding += 1;
                } else if a.y > point.y && b.y <= point.y && side < 0. {
                    winding -= 1;
                }
            }
            if *evenodd {
                winding % 2 != 0
            } else {
                winding != 0
            }
        }
        PaintShape::Rect(rect) => rect.contains(point),
        PaintShape::RoundedRect { rect, radii } => {
            if !rect.contains(point) {
                return false;
            }
            for (i, &(rx, ry)) in radii.corners.iter().enumerate() {
                if rx <= 0.0 || ry <= 0.0 {
                    continue;
                }
                let right = i == 1 || i == 2;
                let bottom = i >= 2;
                let cx = if right {
                    rect.x + rect.width - rx
                } else {
                    rect.x + rx
                };
                let cy = if bottom {
                    rect.y + rect.height - ry
                } else {
                    rect.y + ry
                };
                if (if right { point.x > cx } else { point.x < cx })
                    && (if bottom { point.y > cy } else { point.y < cy })
                {
                    let dx = (point.x - cx) / rx;
                    let dy = (point.y - cy) / ry;
                    return dx * dx + dy * dy <= 1.0;
                }
            }
            true
        }
        PaintShape::Path(elements) => path_winding(elements, point) != 0,
        PaintShape::Geometry(geometry) => geometry.contains(point),
    }
}

pub const COMMAND_PANEL_HEIGHT: f32 = 122.0;
pub const FIND_PANEL_HEIGHT: f32 = 64.0;
const HEART_SIZE: f32 = 30.0;
const HEART_HIT_SIZE: f32 = 34.0;
// The thumb remains forgiving to grab, but an invisible full-height track
// must not mask page controls placed at the viewport edge (carousel arrows are
// a common example). Only the track's narrow visual interaction strip owns
// pointer input outside the thumb.
const HEART_RAIL_HIT_SIZE: f32 = 6.0;
const HEART_EDGE_INSET: f32 = 17.0;
const HEART_IDLE_SOURCE: &str = "trust:ui/heart/idle-v1";
const HEART_ACTIVE_SOURCE: &str = "trust:ui/heart/active-v1";

const fn theme_color(rgb: crate::theme::Rgb) -> PaintColor {
    PaintColor::Rgba(rgb[0], rgb[1], rgb[2], 255)
}

const UI_BG: PaintColor = theme_color(crate::theme::BG);
const UI_PINK: PaintColor = theme_color(crate::theme::NEON_PINK);
const UI_CYAN: PaintColor = theme_color(crate::theme::NEON_CYAN);
const UI_AMBER: PaintColor = theme_color(crate::theme::AMBER);
const UI_DIM: PaintColor = theme_color(crate::theme::DIM);
const HEART_DEPTH: PaintColor = PaintColor::Rgba(98, 17, 104, 255);
const HEART_LIGHT: PaintColor = PaintColor::Rgba(255, 232, 246, 255);

/// Stable retained-image identity for the two embedded desktop heart states.
/// The animation clock selects a state and changes only its destination rect;
/// neither backend decodes or uploads pixels per frame.
pub fn desktop_heart_image_handle(active: bool) -> ImageHandle {
    ImageHandle::for_source(if active {
        HEART_ACTIVE_SOURCE
    } else {
        HEART_IDLE_SOURCE
    })
}

/// The two-frame desktop jewel is intentionally retained across scene frames.
/// A heartbeat displays only one handle at a time, so treating the other as a
/// stale page image would destroy and re-upload the pair on every state change.
pub(crate) fn is_desktop_heart_image_handle(handle: ImageHandle) -> bool {
    handle == desktop_heart_image_handle(false) || handle == desktop_heart_image_handle(true)
}

/// Build the chrome-free desktop surface. Browse mode gives the page the full
/// client area. COMMAND overlays it; FIND and file actions reserve a panel.
pub fn desktop_shell(viewport: ViewportMetrics, browser: &BrowserSnapshot) -> Scene {
    desktop_chrome(
        viewport,
        browser,
        &ChromeModel {
            status: browser.status.clone(),
            ..ChromeModel::default()
        },
    )
}

pub fn desktop_chrome(
    viewport: ViewportMetrics,
    _browser: &BrowserSnapshot,
    model: &ChromeModel,
) -> Scene {
    // CSS Values 4 #viewport-variants explicitly permits UA interfaces that
    // overlay content without affecting viewport units. COMMAND is such an
    // interface: CSS fixed positioning and CSSOM View retain the page viewport.
    // Local CSSWG snapshot 81c27f686901 (2026-09-06).
    let panel_height = if model.command.is_some() {
        0.0
    } else if model.download.is_some() {
        COMMAND_PANEL_HEIGHT
    } else if model.find.is_some() {
        FIND_PANEL_HEIGHT
    } else {
        0.0
    }
    .min(viewport.css.height);
    let top = model.tab_strip_height.clamp(0.0, viewport.css.height);
    let content = CssRect::new(
        0.0,
        top,
        viewport.css.width,
        (viewport.css.height - top - panel_height).max(0.0),
    );
    Scene {
        viewport,
        primitives: vec![Primitive::FillRect {
            rect: CssRect::new(0.0, 0.0, viewport.css.width, viewport.css.height),
            color: UI_BG,
        }],
        controls: Vec::new(),
        content_viewport: content,
        image_store: ImageStore::default(),
        canvas_images: Default::default(),
        page_scroll_containers: Vec::new(),
        page_size: CssSize::default(),
    }
}

/// Paint the lightweight TRust-owned overlay after the page display list. The
/// hearts use the scrolling ranges retained by [`Scene::append_page`]. The
/// vertical heart can control the main content's scrollport on a page with a
/// locked viewport. CSSOM View #scrolling applies to each scrolling box.
pub fn paint_desktop_overlay(scene: &mut Scene, browser: &BrowserSnapshot, model: &ChromeModel) {
    if let Some(command) = &model.command {
        // The command surface occludes page scrollbars as well as page paint.
        paint_heart_scrollbars(scene, model.heart);
        command_panel::paint(scene, browser, command, model);
        return;
    } else if let Some(download) = &model.download {
        paint_download_panel(scene, download);
    } else if let Some(find) = &model.find {
        paint_find_panel(scene, find, model.find_count);
    } else if model.page_fullscreen {
        return;
    } else {
        paint_browse_hints(scene, model);
    }
    paint_heart_scrollbars(scene, model.heart);
}

fn paint_download_panel(scene: &mut Scene, download: &DownloadVisual) {
    let panel = CssRect::new(
        0.0,
        scene.content_viewport.y + scene.content_viewport.height,
        scene.viewport.css.width,
        COMMAND_PANEL_HEIGHT.min(scene.viewport.css.height),
    );
    scene.primitives.push(Primitive::FillRect {
        rect: panel,
        color: UI_BG,
    });
    let border_y = panel.y + 9.5;
    scene.primitives.push(Primitive::Stroke {
        shape: PaintShape::Path(vec![
            PathElement::MoveTo(CssPoint::new(8.0, border_y)),
            PathElement::LineTo(CssPoint::new(18.0, border_y)),
            PathElement::MoveTo(CssPoint::new(88.0, border_y)),
            PathElement::LineTo(CssPoint::new((panel.width - 8.0).max(88.0), border_y)),
        ]),
        brush: PaintBrush::Solid(UI_CYAN),
        style: StrokeStyle::solid(1.0),
    });
    let plate = PaintShape::Path(vec![
        PathElement::MoveTo(CssPoint::new(18.0, panel.y + 1.0)),
        PathElement::LineTo(CssPoint::new(81.0, panel.y + 1.0)),
        PathElement::LineTo(CssPoint::new(88.0, panel.y + 8.0)),
        PathElement::LineTo(CssPoint::new(81.0, panel.y + 19.0)),
        PathElement::LineTo(CssPoint::new(18.0, panel.y + 19.0)),
        PathElement::Close,
    ]);
    scene.primitives.push(Primitive::Fill {
        shape: plate,
        brush: PaintBrush::Solid(UI_PINK),
    });
    paint_ui_text(
        &mut scene.primitives,
        "FILE",
        CssPoint::new(29.0, panel.y + 2.5),
        UI_BG,
        48.0,
        command_text_style(),
    );
    paint_ui_text(
        &mut scene.primitives,
        &download.summary,
        CssPoint::new(20.0, panel.y + 31.0),
        UI_CYAN,
        (panel.width - 40.0).max(1.0),
        command_text_style(),
    );
    paint_ui_text(
        &mut scene.primitives,
        &download.origin,
        CssPoint::new(20.0, panel.y + 55.0),
        UI_DIM,
        (panel.width - 40.0).max(1.0),
        command_text_style(),
    );

    let labels = ["SAVE", "OPEN", "CANCEL"];
    let ids = [
        ControlId::FileSave,
        ControlId::FileOpen,
        ControlId::FileCancel,
    ];
    let mut x = 20.0;
    for (index, (label, id)) in labels.into_iter().zip(ids).enumerate() {
        let width = if index == 2 { 88.0 } else { 76.0 };
        let rect = CssRect::new(x, panel.y + 80.0, width, 27.0);
        scene.controls.push(ControlRegion {
            id,
            rect,
            enabled: true,
        });
        scene.primitives.push(Primitive::Stroke {
            shape: PaintShape::Rect(rect),
            brush: PaintBrush::Solid(if download.selected == index {
                UI_PINK
            } else {
                UI_CYAN
            }),
            style: StrokeStyle::solid(if download.selected == index { 2.0 } else { 1.0 }),
        });
        paint_ui_text(
            &mut scene.primitives,
            label,
            CssPoint::new(x + 12.0, panel.y + 84.0),
            if download.selected == index {
                UI_PINK
            } else {
                UI_CYAN
            },
            width - 20.0,
            command_text_style(),
        );
        x += width + 12.0;
    }
    paint_ui_text(
        &mut scene.primitives,
        "←→ choose  ENTER activate  TAB command",
        CssPoint::new((x + 8.0).min(panel.width - 250.0), panel.y + 85.0),
        UI_AMBER,
        (panel.width - x - 24.0).max(1.0),
        command_text_style(),
    );
}

/// Normalized scrollbar position over the actual scrollable range. A fixed-size
/// jewel can use this fraction without pretending its size is the viewport to
/// document ratio.
pub fn scrollbar_fraction(position: f32, content: f32, viewport: f32) -> Option<f32> {
    let range = (content - viewport).max(0.0);
    (range > f32::EPSILON).then(|| (position / range).clamp(0.0, 1.0))
}

/// Inverse of [`scrollbar_fraction`], used by heart dragging.
pub fn scrollbar_position(fraction: f32, content: f32, viewport: f32) -> f32 {
    fraction.clamp(0.0, 1.0) * (content - viewport).max(0.0)
}

/// Convert a thumb-center or rail-click coordinate into the same normalized
/// range used for scroll state. CSSOM View's eventual position clamp is
/// mirrored here so clicks outside the two end centers land exactly at an end.
pub fn scrollbar_track_fraction(coordinate: f32, start: f32, end: f32) -> f32 {
    if end > start {
        ((coordinate - start) / (end - start)).clamp(0.0, 1.0)
    } else {
        0.0
    }
}

fn paint_find_panel(scene: &mut Scene, editor: &EditorVisual, count: Option<(usize, usize)>) {
    let panel = CssRect::new(
        0.0,
        scene.content_viewport.y + scene.content_viewport.height,
        scene.viewport.css.width,
        FIND_PANEL_HEIGHT.min(scene.viewport.css.height),
    );
    scene.primitives.push(Primitive::FillRect {
        rect: panel,
        color: UI_BG,
    });
    scene.primitives.push(Primitive::FillRect {
        rect: CssRect::new(0.0, panel.y, panel.width, 1.0),
        color: UI_CYAN,
    });
    paint_ui_text(
        &mut scene.primitives,
        "FIND>",
        CssPoint::new(20.0, panel.y + 13.0),
        UI_PINK,
        55.0,
        command_text_style(),
    );
    let input = CssRect::new(76.0, panel.y + 10.0, (panel.width - 160.0).max(1.0), 25.0);
    scene.controls.push(ControlRegion {
        id: ControlId::Find,
        rect: CssRect::new(14.0, panel.y + 7.0, (panel.width - 28.0).max(1.0), 31.0),
        enabled: true,
    });
    paint_command_editor(&mut scene.primitives, editor, input);
    let count = count.map_or_else(
        || String::from("0/0"),
        |(at, total)| format!("{at}/{total}"),
    );
    paint_ui_text(
        &mut scene.primitives,
        &count,
        CssPoint::new((panel.width - 68.0).max(8.0), panel.y + 13.0),
        UI_CYAN,
        60.0,
        command_text_style(),
    );
    paint_ui_text(
        &mut scene.primitives,
        "ENTER/↓ next  SHIFT+ENTER/↑ previous  TAB command  ESC stop",
        CssPoint::new(20.0, panel.y + 39.0),
        UI_AMBER,
        (panel.width - 40.0).max(1.0),
        command_text_style(),
    );
}

fn paint_browse_hints(scene: &mut Scene, model: &ChromeModel) {
    let bottom = scene.content_viewport.y + scene.content_viewport.height;
    if !model.link_preview.is_empty() {
        let style = command_text_style_with_size(12.0);
        let shaped = crate::text::shape(&model.link_preview, &style);
        let width = (shaped.advance + 18.0).min((scene.viewport.css.width - 24.0).max(1.0));
        let rect = CssRect::new(6.0, (bottom - 27.0).max(0.0), width, 23.0);
        scene
            .primitives
            .push(Primitive::FillRect { rect, color: UI_BG });
        scene.primitives.push(Primitive::FillRect {
            rect: CssRect::new(rect.x, rect.y, 2.0, rect.height),
            color: UI_CYAN,
        });
        paint_ui_text(
            &mut scene.primitives,
            &model.link_preview,
            CssPoint::new(rect.x + 9.0, rect.y + 3.0),
            UI_CYAN,
            (rect.width - 13.0).max(1.0),
            style,
        );
    }
    if model.link_preview.is_empty() {
        let hint_bottom = model.terminal_input_top.unwrap_or(bottom);
        paint_ui_text(
            &mut scene.primitives,
            if model.terminal_session {
                "CTRL + ] · COMMAND"
            } else {
                "TAB · COMMAND"
            },
            CssPoint::new(10.0, (hint_bottom - 14.0).max(0.0)),
            UI_DIM,
            108.0,
            command_text_style_with_size(9.0),
        );
    }
}

fn paint_heart_scrollbars(scene: &mut Scene, heart: HeartVisual) {
    let viewport = scene.content_viewport;
    let vertical_range = scene.vertical_heart_fraction(0.0);
    let horizontal_range =
        scrollbar_fraction(0.0, scene.page_size.width, scene.content_viewport.width);
    if heart.vertical_visible || vertical_range.is_some() {
        let actual = vertical_range.unwrap_or(0.0);
        let fraction = heart.vertical_fraction.unwrap_or(actual).clamp(0.0, 1.0);
        let (start, end) = vertical_heart_track(viewport, horizontal_range.is_some());
        let center = CssPoint::new(
            viewport.x + viewport.width - HEART_EDGE_INSET,
            start + (end - start) * fraction,
        );
        let engaged = heart.vertical_engaged || heart.dragging == Some(ScrollbarAxis::Vertical);
        if vertical_range.is_some() {
            if engaged {
                scene.primitives.push(Primitive::Stroke {
                    shape: PaintShape::Path(vec![
                        PathElement::MoveTo(CssPoint::new(center.x, start)),
                        PathElement::LineTo(CssPoint::new(center.x, end)),
                    ]),
                    brush: PaintBrush::Solid(if heart.dragging == Some(ScrollbarAxis::Vertical) {
                        UI_CYAN
                    } else {
                        UI_DIM
                    }),
                    style: StrokeStyle::solid(1.0),
                });
            }
            scene.controls.push(ControlRegion {
                id: ControlId::VerticalRail,
                rect: CssRect::new(
                    center.x - HEART_RAIL_HIT_SIZE / 2.0,
                    start,
                    HEART_RAIL_HIT_SIZE,
                    (end - start).max(1.0),
                ),
                enabled: true,
            });
        }
        paint_heart(
            &mut scene.primitives,
            &scene.image_store,
            center,
            HEART_SIZE
                * (1.0 + heart.energy.clamp(0.0, 1.0) * 0.08)
                * if engaged { 1.04 } else { 1.0 },
            heart.energy.max(if engaged { 0.65 } else { 0.0 }),
        );
        scene.controls.push(ControlRegion {
            id: ControlId::VerticalHeart,
            rect: CssRect::new(
                center.x - HEART_HIT_SIZE / 2.0,
                center.y - HEART_HIT_SIZE / 2.0,
                HEART_HIT_SIZE,
                HEART_HIT_SIZE,
            ),
            // Even a non-scrolling document owns the visible overlay pixels;
            // it simply cannot begin a drag until a real range exists.
            enabled: true,
        });
    }
    if let Some(actual) = horizontal_range {
        let fraction = heart.horizontal_fraction.unwrap_or(actual).clamp(0.0, 1.0);
        let (start, end) =
            horizontal_heart_track(viewport, heart.vertical_visible || vertical_range.is_some());
        let center = CssPoint::new(
            start + (end - start) * fraction,
            viewport.y + viewport.height - HEART_EDGE_INSET,
        );
        let engaged = heart.horizontal_engaged || heart.dragging == Some(ScrollbarAxis::Horizontal);
        if engaged {
            scene.primitives.push(Primitive::Stroke {
                shape: PaintShape::Path(vec![
                    PathElement::MoveTo(CssPoint::new(start, center.y)),
                    PathElement::LineTo(CssPoint::new(end, center.y)),
                ]),
                brush: PaintBrush::Solid(if heart.dragging == Some(ScrollbarAxis::Horizontal) {
                    UI_CYAN
                } else {
                    UI_DIM
                }),
                style: StrokeStyle::solid(1.0),
            });
        }
        scene.controls.push(ControlRegion {
            id: ControlId::HorizontalRail,
            rect: CssRect::new(
                start,
                center.y - HEART_RAIL_HIT_SIZE / 2.0,
                (end - start).max(1.0),
                HEART_RAIL_HIT_SIZE,
            ),
            enabled: true,
        });
        paint_heart(
            &mut scene.primitives,
            &scene.image_store,
            center,
            HEART_SIZE
                * (1.0 + heart.energy.clamp(0.0, 1.0) * 0.08)
                * if engaged { 1.04 } else { 1.0 },
            heart.energy.max(if engaged { 0.65 } else { 0.0 }),
        );
        scene.controls.push(ControlRegion {
            id: ControlId::HorizontalHeart,
            rect: CssRect::new(
                center.x - HEART_HIT_SIZE / 2.0,
                center.y - HEART_HIT_SIZE / 2.0,
                HEART_HIT_SIZE,
                HEART_HIT_SIZE,
            ),
            enabled: true,
        });
    }
}

pub fn vertical_heart_track(viewport: CssRect, reserve_corner: bool) -> (f32, f32) {
    let start = viewport.y + HEART_HIT_SIZE / 2.0;
    let end = (viewport.y + viewport.height
        - HEART_HIT_SIZE / 2.0
        - if reserve_corner {
            HEART_HIT_SIZE + 2.0
        } else {
            0.0
        })
    .max(start);
    (start, end)
}

pub fn horizontal_heart_track(viewport: CssRect, reserve_corner: bool) -> (f32, f32) {
    let start = viewport.x + HEART_HIT_SIZE / 2.0;
    let end = (viewport.x + viewport.width
        - HEART_HIT_SIZE / 2.0
        - if reserve_corner {
            HEART_HIT_SIZE + 2.0
        } else {
            0.0
        })
    .max(start);
    (start, end)
}

fn paint_heart(
    primitives: &mut Vec<Primitive>,
    image_store: &ImageStore,
    center: CssPoint,
    size: f32,
    energy: f32,
) {
    let handle = desktop_heart_image_handle(energy > 0.45);
    if image_store.contains(handle) {
        primitives.push(Primitive::Image {
            rect: CssRect::new(center.x - size / 2.0, center.y - size / 2.0, size, size),
            handle,
            source_rect: None,
            fit: ImageFit::Fill,
            sampling: ImageSampling::Smooth,
            clip: None,
            node: 0,
            link: None,
        });
    } else {
        // An embedded-asset decode failure must not remove the scrollbar. Keep
        // the original tiny vector as a dependency-free degraded path.
        paint_fallback_heart(primitives, center, size * (14.0 / HEART_SIZE), energy);
    }
}

fn paint_fallback_heart(primitives: &mut Vec<Primitive>, center: CssPoint, size: f32, energy: f32) {
    let scale = size / 14.0;
    let point = |x: f32, y: f32| CssPoint::new(center.x + x * scale, center.y + y * scale);
    let outer = PaintShape::Path(vec![
        PathElement::MoveTo(point(0.0, -2.5)),
        PathElement::LineTo(point(-3.6, -6.6)),
        PathElement::LineTo(point(-6.8, -4.7)),
        PathElement::LineTo(point(-6.8, -1.0)),
        PathElement::LineTo(point(0.0, 6.8)),
        PathElement::LineTo(point(6.8, -1.0)),
        PathElement::LineTo(point(6.8, -4.7)),
        PathElement::LineTo(point(3.6, -6.6)),
        PathElement::Close,
    ]);
    primitives.push(Primitive::Fill {
        shape: outer.clone(),
        brush: PaintBrush::Solid(UI_PINK),
    });
    primitives.push(Primitive::Fill {
        shape: PaintShape::Path(vec![
            PathElement::MoveTo(point(-6.8, -1.0)),
            PathElement::LineTo(point(0.0, 6.8)),
            PathElement::LineTo(point(0.0, -2.5)),
            PathElement::Close,
        ]),
        brush: PaintBrush::Solid(HEART_DEPTH),
    });
    primitives.push(Primitive::Fill {
        shape: PaintShape::Path(vec![
            PathElement::MoveTo(point(0.0, -2.5)),
            PathElement::LineTo(point(3.6, -6.6)),
            PathElement::LineTo(point(6.8, -4.7)),
            PathElement::LineTo(point(4.6, -1.0)),
            PathElement::Close,
        ]),
        brush: PaintBrush::Solid(if energy > 0.45 { UI_CYAN } else { UI_PINK }),
    });
    primitives.push(Primitive::Stroke {
        shape: outer,
        brush: PaintBrush::Solid(UI_CYAN),
        style: StrokeStyle::solid((0.75 + energy.clamp(0.0, 1.0) * 0.45) * scale),
    });
    primitives.push(Primitive::Fill {
        shape: PaintShape::Path(vec![
            PathElement::MoveTo(point(-4.5, -4.4)),
            PathElement::LineTo(point(-3.1, -5.2)),
            PathElement::LineTo(point(-2.3, -3.9)),
            PathElement::Close,
        ]),
        brush: PaintBrush::Solid(HEART_LIGHT),
    });
}

/// CSS UI 4 #the-insertion-caret: focus adds an insertion indicator, not a
/// replacement native textbox. Canonical DOM paint already contains the rich
/// text, generated placeholder, backgrounds, borders, and author focus rules.
pub fn paint_rich_editor_overlay(
    primitives: &mut Vec<Primitive>,
    editor: &EditorVisual,
    rect: CssRect,
    presentation: &crate::layout2::RichEditorPresentation,
) {
    let origin = CssPoint::new(
        rect.x + presentation.origin.x,
        rect.y + presentation.origin.y,
    );
    primitives.push(Primitive::PushClip(PaintShape::Rect(rect)));
    for selection in &editor.selection {
        primitives.push(Primitive::FillRect {
            rect: selection.translate(origin.x, origin.y),
            color: PaintColor::Rgba(88, 148, 255, 90),
        });
    }
    if let Some(caret) = editor.caret {
        primitives.push(Primitive::FillRect {
            rect: caret.translate(origin.x, origin.y),
            color: presentation.caret_color,
        });
    }
    primitives.push(Primitive::PopClip);
}

/// HTML #the-input-element-as-a-text-entry-widget / CSS UI #the-insertion-caret:
/// edit the existing control's text in its original paint/clip/transform scope.
/// Its CSS background, border, padding, and stacking order remain authoritative.
/// Glyphs, selection and caret all come from the same shaped editor line.
pub fn paint_native_input(
    primitives: &mut Vec<Primitive>,
    line: &crate::text::EditorLine,
    presentation: &crate::layout2::RichEditorPresentation,
    scroll_x: &mut f32,
) {
    let Some(input) = &presentation.native_input else {
        return;
    };
    let Some(index) = primitives.iter().position(
        |command| matches!(command, Primitive::GlyphRun { node, .. } if *node == input.node),
    ) else {
        return;
    };
    let Primitive::GlyphRun {
        mut origin,
        shaped: old,
        decoration,
        shadows,
        clip,
        node,
        link,
        ..
    } = primitives[index].clone()
    else {
        return;
    };
    // HTML #the-input-element-as-a-text-entry-widget and CSS
    // Overflow 3 #scrolling. For an overflowing value the stationary
    // clip encloses the scroll transform. Replacing just the run would
    // scroll the new text twice and leave the caret outside the field.
    let (clip, mut span) = if let Some(clip) = clip {
        (clip, index..=index)
    } else {
        let Some((begin, clip)) =
            primitives[..index]
                .iter()
                .enumerate()
                .rev()
                .find_map(|(i, p)| match p {
                    Primitive::BeginInputText {
                        node: owner, clip, ..
                    } if *owner == node => Some((i, *clip)),
                    _ => None,
                })
        else {
            return;
        };
        let Some(end) = (index + 1..primitives.len())
            .find(|&i| matches!(primitives[i], Primitive::EndInputText(owner) if owner==node))
        else {
            return;
        };
        (clip, begin..=end)
    };
    // CSS Pseudo 4 #placeholder-pseudo: an empty value presents the
    // control's ::placeholder text in that pseudo-element's style; typed
    // text has the control's own color, whichever text the canonical paint
    // last showed.
    let placeholder = line.shaped.text.is_empty() && !input.placeholder.is_empty();
    let color = if placeholder {
        input.placeholder_color
    } else {
        input.text_color
    };
    // Canonical paint groups a translucent placeholder in its own opacity
    // layer. The editor's caret, selection and typed text are not part of
    // that group: replace the whole group, keeping its hit regions.
    let mut hits = Vec::new();
    if *span.start() == index
        && input.placeholder_opacity < 1.0
        && let Some(start) = (0..index).rev().find(|&i| {
            !matches!(
                primitives[i],
                Primitive::FillRect { .. } | Primitive::PushClip(_) | Primitive::PopClip
            )
        })
        && matches!(primitives[start], Primitive::PushLayer(_))
        && let Some(end) = (index + 1..primitives.len()).find(|&i| {
            !matches!(
                primitives[i],
                Primitive::HitRegion(_)
                    | Primitive::Stroke { .. }
                    | Primitive::PushClip(_)
                    | Primitive::PopClip
            )
        })
        && matches!(primitives[end], Primitive::PopLayer)
    {
        hits.extend(
            primitives[index + 1..end]
                .iter()
                .filter(|command| matches!(command, Primitive::HitRegion(_)))
                .cloned(),
        );
        span = start..=end;
    }
    // The label's canonical line is vertically centered in the content box.
    // Preserve that center if editing/preedit supplies different font metrics.
    let shaped = if placeholder {
        let mut shaped = crate::text::shape(&input.placeholder, &input.placeholder_style);
        crate::text::center_in_line(&mut shaped, line.shaped.line_height);
        shaped
    } else {
        line.shaped.clone()
    };
    origin.y += (old.line_height - line.shaped.line_height) / 2.0;
    origin.x = clip.x + input.inset(clip.width, shaped.advance, placeholder);
    // CSSOM View #scroll-an-element. The range shrinks on deletion,
    // and a reversed inline axis can have negative scroll offsets.
    let left = (origin.x - clip.x).min(0.);
    let right = (origin.x + shaped.advance - clip.x - clip.width).max(0.);
    *scroll_x = scroll_x.max(left).min(right);
    if let Some(caret) = line.caret {
        let left = origin.x + caret.x;
        let right = left + caret.width;
        *scroll_x = scroll_x.max(right - clip.x - clip.width).min(left - clip.x);
    }
    origin.x -= *scroll_x;
    let mut replacement = vec![Primitive::PushClip(PaintShape::Rect(clip))];
    for selection in &line.selection {
        replacement.push(Primitive::FillRect {
            rect: CssRect::new(
                origin.x + selection.x,
                origin.y + selection.y,
                selection.width,
                selection.height,
            ),
            color: PaintColor::Rgba(88, 148, 255, 90),
        });
    }
    let layer = placeholder && input.placeholder_opacity < 1.0;
    if layer {
        replacement.push(Primitive::PushLayer(CompositingLayer::new(
            input.placeholder_opacity,
            BlendMode::Normal,
            Arc::from([]),
        )));
    }
    replacement.push(Primitive::GlyphRun {
        origin,
        shaped,
        color,
        decoration,
        shadows,
        clip: Some(clip),
        node,
        link,
        selection: Default::default(),
    });
    if layer {
        replacement.push(Primitive::PopLayer);
    }
    for underline in &line.underlines {
        replacement.push(Primitive::FillRect {
            rect: CssRect::new(
                origin.x + underline.x,
                origin.y + underline.y,
                underline.width,
                underline.height,
            ),
            color,
        });
    }
    if let Some(caret) = line.caret {
        replacement.push(Primitive::FillRect {
            rect: CssRect::new(
                origin.x + caret.x,
                origin.y + caret.y,
                caret.width,
                caret.height,
            ),
            color: presentation.caret_color,
        });
    }
    replacement.push(Primitive::PopClip);
    replacement.extend(hits);
    primitives.splice(span, replacement);
}

/// Present only the pending glyphs of a plain editing paragraph. Its CSS
/// surface remains in the retained scene; rich markup uses canonical paint.
/// The actor remains authoritative and replaces this preview after input's
/// microtask checkpoint and rendering acknowledgement (HTML editing model).
pub fn paint_pending_editor_text(
    primitives: &mut Vec<Primitive>,
    text: &str,
    rect: CssRect,
    presentation: &crate::layout2::RichEditorPresentation,
) -> bool {
    let Some(pending) = &presentation.pending_text else {
        return false;
    };
    if pending.text == text {
        return false;
    }
    primitives.retain(|command| {
        !matches!(command,
        Primitive::GlyphRun { node, .. } if pending.nodes.contains(node))
    });
    primitives.push(Primitive::PushClip(PaintShape::Rect(rect)));
    let origin = CssPoint::new(
        rect.x + presentation.origin.x,
        rect.y + presentation.origin.y,
    );
    paint_pending_editor_runs(
        primitives,
        text,
        origin,
        None,
        presentation,
        pending,
        crate::text::TextBreakStyle {
            wrap: true,
            ..Default::default()
        },
    );
    primitives.push(Primitive::PopClip);
    true
}

fn paint_pending_editor_runs(
    primitives: &mut Vec<Primitive>,
    text: &str,
    mut origin: CssPoint,
    clip: Option<CssRect>,
    presentation: &crate::layout2::RichEditorPresentation,
    pending: &crate::layout2::PendingEditorText,
    breaks: crate::text::TextBreakStyle,
) {
    for shaped in crate::text::wrapped_lines(
        text,
        &presentation.style,
        presentation.width,
        presentation.width,
        breaks,
    ) {
        let height = shaped.line_height;
        if let Some(clip) = clip {
            if origin.y >= clip.y + clip.height {
                break;
            }
            if origin.y + height <= clip.y {
                origin.y += height;
                continue;
            }
        }
        primitives.push(Primitive::GlyphRun {
            origin,
            shaped,
            color: pending.color,
            decoration: TextDecorationPaint {
                color: pending.color,
                style: DecorationStyle::Solid,
                thickness: None,
                underline_offset: None,
            },
            shadows: Vec::new(),
            clip: None,
            node: pending.nodes[0],
            link: None,
            selection: Default::default(),
        });
        origin.y += height;
    }
}

#[derive(Default)]
struct EditorPaintScopes {
    transforms: Vec<Affine2d>,
    clips: Vec<(PaintShape, Affine2d)>,
    layer_clips: Vec<Option<(PaintShape, Affine2d)>>,
}

impl EditorPaintScopes {
    fn advance(&mut self, command: &Primitive) -> Option<()> {
        let transform = self.transform();
        match command {
            Primitive::PushTransform(next) => self.transforms.push(transform.then(*next)),
            Primitive::PopTransform => {
                self.transforms.pop()?;
            }
            Primitive::PushClip(shape) => self.clips.push((shape.clone(), transform)),
            Primitive::PopClip => {
                self.clips.pop()?;
            }
            Primitive::PushLayer(layer) => self
                .layer_clips
                .push(layer.clip.map(|clip| (PaintShape::Rect(clip), transform))),
            Primitive::PopLayer => {
                self.layer_clips.pop()?;
            }
            // Layout's transforms must be resolved by scene composition.
            Primitive::BeginSticky(_)
            | Primitive::EndSticky
            | Primitive::BeginScroll(_)
            | Primitive::EndScroll
            | Primitive::BeginFixed
            | Primitive::EndFixed
            | Primitive::BeginCssAnimation(_)
            | Primitive::EndCssAnimation
            | Primitive::BeginMarquee(_)
            | Primitive::EndMarquee => return None,
            _ => {}
        }
        Some(())
    }

    fn transform(&self) -> Affine2d {
        self.transforms.last().copied().unwrap_or_default()
    }

    fn active_clips(&self) -> Vec<(PaintShape, Affine2d)> {
        self.clips
            .iter()
            .chain(self.layer_clips.iter().flatten())
            .cloned()
            .collect()
    }

    fn is_balanced(&self) -> bool {
        self.transforms.is_empty() && self.clips.is_empty() && self.layer_clips.is_empty()
    }
}

/// Map a native caret into window coordinates for the IME. Use conservative
/// clip bounds for nonrectangular shapes. Rasterization keeps the exact clips.
fn editor_caret_in_window(
    caret: CssRect,
    clip: Option<CssRect>,
    transform: Affine2d,
    clips: &[(PaintShape, Affine2d)],
) -> Option<CssRect> {
    let caret = if let Some(clip) = clip {
        intersect_css_rect(caret, clip)?
    } else {
        caret
    };
    clips.iter().try_fold(
        transformed_bounds(caret, transform),
        |rect, (shape, transform)| {
            intersect_css_rect(
                rect,
                transformed_bounds(shape_css_bounds(shape)?, *transform),
            )
        },
    )
}

struct TextareaPaintScope {
    value: std::ops::Range<usize>,
    origin: CssPoint,
    clip: CssRect,
    transform: Affine2d,
    clips: Vec<(PaintShape, Affine2d)>,
}

fn textarea_paint_scope(primitives: &[Primitive], node: usize) -> Option<TextareaPaintScope> {
    let mut scopes = EditorPaintScopes::default();
    for (index, command) in primitives.iter().enumerate() {
        if let Primitive::BeginTextareaText {
            node: owner,
            origin,
            clip,
        } = command
            && *owner == node
        {
            let start = index + 1;
            let end = start + primitives[start..].iter().position(|command| {
                matches!(command, Primitive::EndTextareaText(owner) if *owner == node)
            })?;
            return Some(TextareaPaintScope {
                value: start..end,
                origin: *origin,
                clip: *clip,
                transform: scopes.transform(),
                clips: scopes.active_clips(),
            });
        }
        scopes.advance(command)?;
    }
    None
}

/// CSS Transforms 1 #current-transformation-matrix-computation.
/// Work from the composed run, including any native preview offset.
fn input_paint_scope(
    primitives: &[Primitive],
    node: usize,
) -> Option<(CssPoint, Option<CssRect>, EditorPaintScopes)> {
    let mut scopes = EditorPaintScopes::default();
    for p in primitives {
        if let Primitive::GlyphRun {
            node: owner,
            origin,
            clip,
            ..
        } = p
            && *owner == node
        {
            return Some((*origin, *clip, scopes));
        }
        scopes.advance(p)?;
    }
    None
}

pub fn input_editor_point(
    primitives: &[Primitive],
    node: usize,
    point: CssPoint,
) -> Option<CssPoint> {
    let (origin, _, scopes) = input_paint_scope(primitives, node)?;
    let local = scopes.transform().inverse()?.map_point(point);
    Some(CssPoint::new(local.x - origin.x, local.y - origin.y))
}

pub fn input_editor_ime_area(
    primitives: &[Primitive],
    node: usize,
    area: crate::text::EditorRect,
) -> Option<CssRect> {
    let (origin, clip, scopes) = input_paint_scope(primitives, node)?;
    editor_caret_in_window(
        CssRect::new(
            origin.x + area.x,
            origin.y + area.y,
            area.width,
            area.height,
        ),
        clip,
        scopes.transform(),
        &scopes.active_clips(),
    )
}

/// Map a window-space pointer to the textarea's unscrolled editor coordinates.
/// CSS Transforms 1 #current-transformation-matrix-computation includes both
/// the control's transform and every enclosing transformed or scrolled box.
pub fn textarea_editor_point(
    primitives: &[Primitive],
    node: usize,
    point: CssPoint,
) -> Option<CssPoint> {
    let scope = textarea_paint_scope(primitives, node)?;
    let point = scope.transform.inverse()?.map_point(point);
    Some(CssPoint::new(
        point.x - scope.origin.x,
        point.y - scope.origin.y,
    ))
}

/// Paint native textarea editing feedback inside the laid-out control's text
/// slot, even if that slot currently contains only a placeholder or no glyphs.
/// The text, selection and caret inherit its transform and clipping (CSS
/// Transforms 1 #transform-rendering, CSS Overflow 3 #scrolling).
pub fn paint_textarea(
    primitives: &mut Vec<Primitive>,
    node: usize,
    editor: &EditorVisual,
    presentation: &crate::layout2::RichEditorPresentation,
    replace_text: bool,
) -> Option<CssRect> {
    // The actor lays a long value for the scrollport. Avoid a second full
    // shaping pass during native feedback, and keep its caret with its value.
    const MAX_PREVIEW_BYTES: usize = 16 * 1024;
    let replacement = if replace_text {
        if editor.text.len() > MAX_PREVIEW_BYTES {
            return None;
        }
        Some(presentation.pending_text.as_ref()?)
    } else {
        None
    };
    let scope = textarea_paint_scope(primitives, node)?;
    let selection = editor
        .selection
        .iter()
        .map(|selection| Primitive::FillRect {
            rect: selection.translate(scope.origin.x, scope.origin.y),
            color: PaintColor::Rgba(88, 148, 255, 90),
        });
    let caret = editor
        .caret
        .map(|caret| caret.translate(scope.origin.x, scope.origin.y));
    let caret_command = caret.map(|rect| Primitive::FillRect {
        rect,
        color: presentation.caret_color,
    });
    let clip = || Primitive::PushClip(PaintShape::Rect(scope.clip));
    if let Some(pending) = replacement {
        let mut commands = vec![clip()];
        commands.extend(selection);
        if !editor.text.is_empty() {
            paint_pending_editor_runs(
                &mut commands,
                &editor.text,
                scope.origin,
                Some(scope.clip),
                presentation,
                pending,
                presentation.textarea.as_ref()?.breaks,
            );
        }
        commands.extend(caret_command);
        commands.push(Primitive::PopClip);
        // Keep the canonical control's hit identity even when replacing
        // placeholder glyphs and their paint effects.
        commands.extend(
            primitives[scope.value.clone()]
                .iter()
                .filter(|p| matches!(p, Primitive::HitRegion(_)))
                .cloned(),
        );
        primitives.splice(scope.value, commands);
    } else {
        let end = scope.value.end;
        if let Some(caret) = caret_command {
            primitives.splice(end..end, [clip(), caret, Primitive::PopClip]);
        }
        let start = scope.value.start;
        if !editor.selection.is_empty() {
            primitives.splice(
                start..start,
                std::iter::once(clip())
                    .chain(selection)
                    .chain(std::iter::once(Primitive::PopClip)),
            );
        }
    }
    caret.and_then(|rect| {
        editor_caret_in_window(rect, Some(scope.clip), scope.transform, &scope.clips)
    })
}

/// The caret's composed window coordinates after a scoped editor paint,
/// conservatively intersected with the available clip bounds.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct ScopedEditorPaint {
    pub caret: Option<CssRect>,
}

struct ScopedEditorAnchor {
    index: usize,
    origin: CssPoint,
    clip: Option<CssRect>,
    transform: Affine2d,
    clips: Vec<(PaintShape, Affine2d)>,
    /// A conservative right edge in the untransformed text coordinates.
    right: f32,
}

/// Resolve an existing single-line, plain editing run in the *composed*
/// display list. CSS Transforms 1 #current-transformation-matrix-computation
/// and CSS Overflow 3 #overflow-properties require the replacement to stay
/// in the same transform, scroll, clip and compositing scope as the text.
///
/// Empty editors can paint authored pseudo-content which cannot be identified
/// as an ephemeral placeholder from the display list alone. Multiple runs,
/// rich/bidi text, and ambiguous geometry likewise stay actor-painted.
fn scoped_editor_anchor(
    primitives: &[Primitive],
    node: usize,
    presentation: &crate::layout2::RichEditorPresentation,
    editor_text: &str,
) -> Option<ScopedEditorAnchor> {
    let pending = presentation.pending_text.as_ref()?;
    if pending.nodes.first().copied() != Some(node)
        || !simple_editor_text(&pending.text, pending.preserves_edge_spaces)
        || !simple_editor_text(editor_text, pending.preserves_edge_spaces)
    {
        return None;
    }
    let mut scopes = EditorPaintScopes::default();
    let mut host = None;
    let mut anchor = None;
    for (index, command) in primitives.iter().enumerate() {
        scopes.advance(command)?;
        match command {
            Primitive::HitRegion(hit) if hit.node == node => {
                // A fragmented host needs fragment-aware editing placement.
                if host
                    .replace(hit.rect)
                    .is_some_and(|previous| previous != hit.rect)
                {
                    return None;
                }
            }
            Primitive::GlyphRun {
                node: owner,
                origin,
                shaped,
                clip,
                link,
                selection,
                ..
            } if pending.nodes.contains(owner) => {
                // GlyphRun.node names the styling element, not its Text
                // source. Generated ::before/::after content has no source
                // spans, even when its glyphs happen to match the edit text.
                let sources = selection
                    .sources
                    .as_deref()
                    .or(selection.paint_timing_sources.as_deref())?;
                // A resident editor can carry its own script click target.
                // Keep it on the replacement run just like the original hit
                // paint. Actual hyperlinks and other targets stay canonical.
                let host_click = matches!(link, Some(Link::JsClick { node: target, href })
                    if *target == node && href.is_empty());
                if anchor.is_some()
                    || sources.is_empty()
                    || sources
                        .iter()
                        .any(|span| !pending.text_nodes.contains(&span.node))
                    || (link.is_some() && !host_click)
                    || (shaped.text != pending.text && shaped.text != editor_text)
                    || *shaped != crate::text::shape(&shaped.text, &presentation.style)
                {
                    return None;
                }
                anchor = Some((
                    index,
                    *origin,
                    *clip,
                    scopes.transform(),
                    scopes.active_clips(),
                ));
            }
            _ => {}
        }
    }
    if !scopes.is_balanced() {
        return None;
    }
    let host = host?;
    let (index, origin, clip, transform, clips) = anchor?;
    if ![host.x, host.y, host.width, host.height, origin.x, origin.y]
        .iter()
        .all(|value| value.is_finite())
        || origin.x < host.x - 1.0
        || origin.y < host.y - 1.0
    {
        return None;
    }
    // A single-line preview only: crossing the existing content/clip edge
    // would require re-running authored wrapping and inline layout.
    let line_right = pending.line_right.filter(|right| right.is_finite())?;
    let right = clip
        .map_or(host.x + host.width, |clip| {
            (host.x + host.width).min(clip.x + clip.width)
        })
        .min(line_right);
    Some(ScopedEditorAnchor {
        index,
        origin,
        clip,
        transform,
        clips,
        right,
    })
}

fn simple_editor_text(text: &str, preserves_edge_spaces: bool) -> bool {
    !text.is_empty()
        && text.is_ascii()
        && (preserves_edge_spaces
            || (!text.starts_with(' ') && !text.ends_with(' ') && !text.contains("  ")))
        && text
            .bytes()
            .all(|byte| byte == b' ' || byte.is_ascii_graphic())
}

fn scoped_editor_replacement(
    anchor: &ScopedEditorAnchor,
    presentation: &crate::layout2::RichEditorPresentation,
    text: &str,
) -> Option<crate::text::ShapedText> {
    if !simple_editor_text(
        text,
        presentation.pending_text.as_ref()?.preserves_edge_spaces,
    ) {
        return None;
    }
    let shaped = crate::text::shape(text, &presentation.style);
    (shaped.advance.is_finite()
        && shaped.advance <= presentation.width
        && anchor.origin.x + shaped.advance + 2.0 <= anchor.right)
        .then_some(shaped)
}

/// Whether a prospective key's complete text can be painted in the retained
/// scene's unambiguous single-line scope. `editor_text` is the current local
/// state; `prospective_text` includes the key that has not yet been applied.
pub fn can_paint_scoped_editor(
    primitives: &[Primitive],
    node: usize,
    presentation: &crate::layout2::RichEditorPresentation,
    editor_text: &str,
    prospective_text: &str,
) -> bool {
    if !presentation
        .style
        .allows_scoped_editor_preview(editor_text, prospective_text)
    {
        return false;
    }
    scoped_editor_anchor(primitives, node, presentation, editor_text)
        .and_then(|anchor| scoped_editor_replacement(&anchor, presentation, prospective_text))
        .is_some()
}

/// Paint a plain editor's speculative text, selection and caret at the
/// original glyph's position in the composed scene. The page actor remains
/// authoritative; unsupported cases return `None` without changing the scene.
/// The caret result includes viewport offsets, nested scrolling and transforms.
pub fn paint_scoped_editor(
    primitives: &mut Vec<Primitive>,
    node: usize,
    editor: &EditorVisual,
    presentation: &crate::layout2::RichEditorPresentation,
    replace_text: bool,
) -> Option<ScopedEditorPaint> {
    if !presentation
        .style
        .allows_scoped_editor_preview(&editor.text, &editor.text)
    {
        return None;
    }
    let anchor = scoped_editor_anchor(primitives, node, presentation, &editor.text)?;
    let Primitive::GlyphRun {
        origin,
        color,
        decoration,
        shadows,
        clip,
        node,
        link,
        selection,
        ..
    } = primitives[anchor.index].clone()
    else {
        return None;
    };
    let replacement = if replace_text {
        Some(scoped_editor_replacement(
            &anchor,
            presentation,
            &editor.text,
        )?)
    } else {
        None
    };
    let mut commands = Vec::new();
    if !editor.selection.is_empty() {
        if let Some(clip) = clip {
            commands.push(Primitive::PushClip(PaintShape::Rect(clip)));
        }
        for selection in &editor.selection {
            commands.push(Primitive::FillRect {
                rect: selection.translate(origin.x, origin.y),
                color: PaintColor::Rgba(88, 148, 255, 90),
            });
        }
        if clip.is_some() {
            commands.push(Primitive::PopClip);
        }
    }
    if let Some(shaped) = replacement {
        commands.push(Primitive::GlyphRun {
            origin,
            shaped,
            // The run may use -webkit-text-fill-color instead of CSS color.
            color,
            decoration,
            shadows,
            clip,
            node,
            link,
            // Keep source *identity* for a later preview probe, but do not
            // expose stale character offsets to document selection while the
            // actor has not committed these speculative bytes.
            selection: RunSelection {
                paint_timing_sources: selection.sources.or(selection.paint_timing_sources),
                unselectable: selection.unselectable,
                ..Default::default()
            },
        });
    } else {
        commands.push(primitives[anchor.index].clone());
    }
    let mut caret_window = None;
    if let Some(caret) = editor.caret {
        let caret = caret.translate(anchor.origin.x, anchor.origin.y);
        if let Some(clip) = clip {
            commands.push(Primitive::PushClip(PaintShape::Rect(clip)));
        }
        commands.push(Primitive::FillRect {
            rect: caret,
            color: presentation.caret_color,
        });
        if clip.is_some() {
            commands.push(Primitive::PopClip);
        }
        caret_window = editor_caret_in_window(caret, anchor.clip, anchor.transform, &anchor.clips);
    }
    primitives.splice(anchor.index..=anchor.index, commands);
    Some(ScopedEditorPaint {
        caret: caret_window,
    })
}

pub fn paint_text_editor(
    primitives: &mut Vec<Primitive>,
    editor: &EditorVisual,
    rect: CssRect,
    color: PaintColor,
) {
    let origin = CssPoint::new(rect.x + 9.0, rect.y + 8.0);
    primitives.push(Primitive::PushClip(PaintShape::Rect(rect)));
    for selection in &editor.selection {
        primitives.push(Primitive::FillRect {
            rect: selection.translate(origin.x, origin.y),
            color: PaintColor::Rgba(88, 148, 255, 90),
        });
    }
    paint_chrome_text(
        primitives,
        &editor.text,
        origin,
        15.0,
        color,
        (rect.width - 18.0).max(1.0),
    );
    if let Some(caret) = editor.caret {
        primitives.push(Primitive::FillRect {
            rect: caret.translate(origin.x, origin.y),
            color,
        });
    }
    primitives.push(Primitive::PopClip);
}

fn paint_command_editor(primitives: &mut Vec<Primitive>, editor: &EditorVisual, rect: CssRect) {
    let origin = CssPoint::new(rect.x, rect.y + 3.0);
    primitives.push(Primitive::PushClip(PaintShape::Rect(rect)));
    for selection in &editor.selection {
        primitives.push(Primitive::FillRect {
            rect: selection.translate(origin.x, origin.y),
            color: UI_CYAN,
        });
    }
    paint_ui_text(
        primitives,
        &editor.text,
        origin,
        UI_PINK,
        rect.width.max(1.0),
        command_text_style(),
    );
    if let Some(caret) = editor.caret {
        primitives.push(Primitive::FillRect {
            rect: caret.translate(origin.x, origin.y),
            color: HEART_LIGHT,
        });
    }
    primitives.push(Primitive::PopClip);
}

fn paint_chrome_text(
    primitives: &mut Vec<Primitive>,
    text: &str,
    origin: CssPoint,
    size: f32,
    color: PaintColor,
    width: f32,
) {
    if text.is_empty() || width <= 0.0 {
        return;
    }
    let style = crate::text::TextStyle {
        size,
        ..crate::text::TextStyle::default()
    };
    let end = crate::text::first_line_end(
        text,
        &style,
        width,
        crate::text::TextBreakStyle {
            wrap: false,
            ..crate::text::TextBreakStyle::default()
        },
    );
    let shaped = crate::text::shape(text.get(..end).unwrap_or(text), &style);
    primitives.push(Primitive::GlyphRun {
        origin,
        shaped,
        color,
        decoration: TextDecorationPaint {
            color,
            style: DecorationStyle::Solid,
            thickness: None,
            underline_offset: None,
        },
        shadows: Vec::new(),
        clip: None,
        node: 0,
        link: None,
        selection: Default::default(),
    });
}

fn paint_ui_text(
    primitives: &mut Vec<Primitive>,
    text: &str,
    origin: CssPoint,
    color: PaintColor,
    width: f32,
    style: crate::text::TextStyle,
) {
    if text.is_empty() || width <= 0.0 {
        return;
    }
    let end = crate::text::first_line_end(
        text,
        &style,
        width,
        crate::text::TextBreakStyle {
            wrap: false,
            ..crate::text::TextBreakStyle::default()
        },
    );
    let shaped = crate::text::shape(text.get(..end).unwrap_or(text), &style);
    primitives.push(Primitive::GlyphRun {
        origin,
        shaped,
        color,
        decoration: TextDecorationPaint {
            color,
            style: DecorationStyle::Solid,
            thickness: None,
            underline_offset: None,
        },
        shadows: Vec::new(),
        clip: None,
        node: 0,
        link: None,
        selection: Default::default(),
    });
}

fn command_text_style() -> crate::text::TextStyle {
    command_text_style_with_size(crate::theme::TERMINAL_FONT_SIZE_CSS_PX)
}

fn command_text_style_with_size(size: f32) -> crate::text::TextStyle {
    crate::text::TextStyle {
        family: crate::theme::TERMINAL_FONT_FAMILY.to_string(),
        size,
        weight: crate::theme::TERMINAL_FONT_WEIGHT,
        ..crate::text::TextStyle::default()
    }
}

#[derive(Debug)]
pub struct RasterFrame<'a> {
    pub size: PhysicalSize,
    /// Softbuffer-compatible `0x00RRGGBB` pixels.
    pub pixels: &'a [u32],
}

/// Window-free backend contract used by the CPU reference, Hybrid
/// differential tests, snapshots, and diagnostics. Native Hybrid presentation
/// uses the same [`Scene`] but writes directly to its retained wgpu surface.
pub trait RasterBackend {
    fn render<'a>(&'a mut self, scene: &Scene) -> Result<RasterFrame<'a>, String>;
}

/// Renderer requested by the desktop command line. `Auto` is deliberately a
/// frontend policy: it probes Hybrid once and retains the CPU backend if GPU
/// initialization is unavailable. Browser/layout behavior never depends on
/// this choice.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum RendererPreference {
    Cpu,
    Hybrid,
    #[default]
    Auto,
}

impl std::str::FromStr for RendererPreference {
    type Err = String;

    fn from_str(value: &str) -> Result<Self, Self::Err> {
        match value.trim().to_ascii_lowercase().as_str() {
            "cpu" => Ok(Self::Cpu),
            "hybrid" => Ok(Self::Hybrid),
            "auto" => Ok(Self::Auto),
            _ => Err(format!(
                "unknown renderer {value:?}; expected cpu, hybrid, or auto"
            )),
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum RendererKind {
    Cpu,
    Hybrid,
}

impl RendererKind {
    pub const fn name(self) -> &'static str {
        match self {
            Self::Cpu => "cpu",
            Self::Hybrid => "hybrid",
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn wheel_uses_the_painted_targets_scroll_chain_through_a_transparent_overlay() {
        let size = CssSize::new(400.0, 300.0);
        for live in [false, true] {
            let mut dom = crate::dom::Dom::parse_document(
                "<!doctype html><style>html,body{height:100%;margin:0;overflow:hidden}
                 main{position:relative;overflow:auto;height:240px}
                 article{height:800px}aside{position:fixed;inset:0;overflow:hidden;pointer-events:none}
                 button{position:absolute;top:50px;left:50px;width:80px;height:40px;pointer-events:auto}
                 </style><main id=sc><article id=article><span>Readable text</span></article></main>
                 <aside id=overlay><button id=button></button></aside>",
            );
            dom.set_render_clickables(Default::default(), live);
            let layout = crate::layout2::lay_out_graphical(
                &dom,
                &url::Url::parse("https://example.test/").unwrap(),
                crate::layout2::Viewport::new(size.width, size.height),
                &[],
                &Default::default(),
                &Default::default(),
            );
            let scene = chromeless_scene(&layout.paint, size, CssPoint::default());
            let sc = dom.get_by_id("sc").unwrap();
            let article = dom.get_by_id("article").unwrap();
            let (actor, chain) = scene.wheel_target_at(CssPoint::new(220., 160.));
            assert_eq!(actor, live.then_some(article));
            assert_eq!(chain[0].node, sc);
            assert!(chain[0].content.height > chain[0].viewport.height);
            assert_eq!(
                scene
                    .scroll_container_at(CssPoint::new(5., 8.))
                    .unwrap()
                    .node,
                sc
            );
            // A descendant can opt back into hit testing. Wheel input on it
            // belongs to the overlay's chain, which cannot scroll the article.
            let (actor, chain) = scene.wheel_target_at(CssPoint::new(70., 70.));
            assert_eq!(actor, live.then(|| dom.get_by_id("button").unwrap()));
            assert_eq!(chain[0].node, dom.get_by_id("overlay").unwrap());
            assert!(chain.iter().all(|c| !c.vertical));
        }
    }

    /// UAX #9 reorders a line's pieces visually, but they stay in logical
    /// paint order, so hit testing finds the piece under the pointer and a
    /// selection between two points is logical text (CSS Writing Modes 4
    /// #bidi-algo: reordering is presentation only).
    #[test]
    fn selection_over_a_reordered_line_is_logical() {
        let dom = crate::dom::Dom::parse_document(
            "<body style='margin:0;font:16px sans-serif'><p style='margin:0'>abc <b>\u{5d0}\u{5d1}\u{5d2}</b> <i>\u{5d3}\u{5d4}\u{5d5}</i> xyz</p>",
        );
        let layout = crate::layout2::lay_out_graphical(
            &dom,
            &url::Url::parse("http://e.com/").unwrap(),
            crate::layout2::Viewport::new(600.0, 400.0),
            &[],
            &Default::default(),
            &Default::default(),
        );
        let scene = chromeless_scene(
            &layout.paint,
            CssSize::new(600.0, 400.0),
            CssPoint::default(),
        );
        let run = |text: &str| {
            scene
                .primitives
                .iter()
                .enumerate()
                .find_map(|(index, primitive)| match primitive {
                    DisplayCommand::GlyphRun { origin, shaped, .. }
                        if shaped.text.trim() == text =>
                    {
                        Some((index, *origin, shaped.advance))
                    }
                    _ => None,
                })
                .unwrap_or_else(|| panic!("no glyph run {text:?}"))
        };
        let (abc, abc_origin, _) = run("abc");
        let (first, first_origin, _) = run("\u{5d0}\u{5d1}\u{5d2}");
        let (second, second_origin, second_width) = run("\u{5d3}\u{5d4}\u{5d5}");
        // Painted logically, placed visually: the second Hebrew word is left
        // of the first.
        assert!(abc < first && first < second);
        assert!(second_origin.x < first_origin.x);
        // A point on the right half of the visually left word is in its
        // logically first character.
        let point = CssPoint::new(second_origin.x + second_width * 0.9, second_origin.y + 4.0);
        let hit = scene
            .text_position_at(point)
            .expect("text under the pointer");
        assert_eq!(hit.command, second);
        assert!(hit.byte <= "\u{5d3}".len());
        let selection = TextSelection {
            anchor: TextPosition {
                command: abc,
                byte: 0,
            },
            focus: hit,
        };
        let text = scene.selected_text(selection);
        assert!(text.starts_with("abc"), "{text:?}");
        assert!(text.contains("\u{5d0}\u{5d1}\u{5d2}"), "{text:?}");
        assert!(!text.contains("xyz"), "{text:?}");
        let _ = abc_origin;
        assert!(!scene.selection_rects(selection).is_empty());
    }
    use crate::core::{BrowserSnapshot, CssSize, ScaleFactor};

    #[test]
    fn sticky_view_rectangle_supports_both_edges_and_containing_limits() {
        let mut sticky = StickyConstraint {
            node: 1,
            rect: CssRect::new(150., 150., 80., 80.),
            container: None,
            horizontal_container: None,
            insets: [None, Some(10.), Some(20.), None],
            movement: [-150., 400., 400., -150.],
            reverse: [false, false],
        };
        let viewport = CssRect::new(0., 0., 200., 200.);
        assert_eq!(
            sticky.offset(CssPoint::default(), viewport),
            CssPoint::new(-40., -50.)
        );
        sticky.insets = [Some(20.), None, None, Some(10.)];
        sticky.movement[1] = 50.;
        sticky.movement[2] = 60.;
        assert_eq!(
            sticky.offset(CssPoint::new(300., 300.), viewport),
            CssPoint::new(50., 60.)
        );
        // A tall sticky box reduces its effective end inset rather than being
        // pulled upward by a contradictory bottom constraint.
        sticky.rect = CssRect::new(0., 0., 80., 300.);
        sticky.insets = [Some(20.), None, Some(20.), None];
        assert_eq!(sticky.offset(CssPoint::default(), viewport).y, 20.);
        // Two auto insets disable that axis entirely.
        sticky.insets = [None; 4];
        assert_eq!(
            sticky.offset(CssPoint::new(300., 300.), viewport),
            CssPoint::default()
        );
    }

    pub(super) fn snapshot() -> BrowserSnapshot {
        BrowserSnapshot {
            address: String::from("https://example.com/"),
            status: String::from("Ready"),
            loading: false,
            can_go_back: true,
            can_go_forward: false,
            focused: false,
            viewport: CssSize::new(800.0, 600.0),
            page_revision: 0,
        }
    }

    #[test]
    fn retained_page_paint_inventory_covers_nested_command_payloads() {
        let mut paint = PagePaint::default();
        paint.primitives.push(DisplayCommand::FillPolygon {
            points: vec![CssPoint::new(1.0, 2.0), CssPoint::new(3.0, 4.0)],
            color: PaintColor::Foreground,
        });
        paint.primitives.push(DisplayCommand::HitRegion(HitRegion {
            geometry: None,
            rect: CssRect::default(),
            node: 1,
            scroll_target: None,
            actor: Some(1),
            link: Some(Link::JsClick {
                node: 1,
                href: String::from("/retained-target"),
            }),
            cursor: Some(String::from("pointer")),
        }));
        paint.image_requests.push(ImageRequest {
            handle: ImageHandle(1),
            source: String::from("https://example.com/image.png"),
        });

        let (bytes, opaque) = paint.retained_memory();
        assert!(bytes >= 2 * std::mem::size_of::<Primitive>());
        assert!(!opaque);

        if let DisplayCommand::HitRegion(region) = &mut paint.primitives[1] {
            region.link = Some(Link::Http(
                url::Url::parse("https://example.com/opaque-capacity").unwrap(),
            ));
        }
        assert!(paint.retained_memory().1);
    }

    #[test]
    fn leaf_paint_change_produces_transformed_clipped_damage() {
        let viewport =
            ViewportMetrics::from_physical(PhysicalSize::new(200, 120), ScaleFactor::default());
        let mut old = desktop_shell(viewport, &snapshot());
        old.primitives
            .push(DisplayCommand::PushClip(PaintShape::Rect(CssRect::new(
                20.0, 10.0, 40.0, 40.0,
            ))));
        old.primitives
            .push(DisplayCommand::PushTransform(Affine2d::translate(
                10.0, 5.0,
            )));
        old.primitives.push(DisplayCommand::FillRect {
            rect: CssRect::new(15.0, 10.0, 50.0, 20.0),
            color: PaintColor::Rgba(10, 20, 30, 255),
        });
        old.primitives.push(DisplayCommand::PopTransform);
        old.primitives.push(DisplayCommand::PopClip);
        let mut new = old.clone();
        let DisplayCommand::FillRect { color, .. } = &mut new.primitives[3] else {
            panic!("expected test fill")
        };
        *color = PaintColor::Rgba(30, 20, 10, 255);

        assert_eq!(
            scene_damage(&old, &new),
            SceneDamage::Partial(CssRect::new(23.0, 13.0, 39.0, 24.0))
        );
    }

    #[test]
    fn separated_leaf_changes_preserve_unchanged_scopes_and_limit_damage() {
        // CSS 2 Appendix E / CSS Masking #clipping-paths: replay the full
        // paint order and cumulative clips, but unchanged intervening drawing
        // contributes no damage. Clip edits are bounded; unsupported blend
        // changes and unbalanced edits retain the conservative fallback.
        let viewport =
            ViewportMetrics::from_physical(PhysicalSize::new(200, 120), ScaleFactor::default());
        let mut old = desktop_shell(viewport, &snapshot());
        old.primitives = vec![
            DisplayCommand::FillRect {
                rect: CssRect::new(0.0, 0.0, 200.0, 120.0),
                color: PaintColor::Window,
            },
            DisplayCommand::PushClip(PaintShape::Rect(CssRect::new(20.0, 10.0, 40.0, 40.0))),
            DisplayCommand::PushTransform(Affine2d::translate(10.0, 5.0)),
            DisplayCommand::FillRect {
                rect: CssRect::new(15.0, 10.0, 5.0, 5.0),
                color: PaintColor::Accent,
            },
            DisplayCommand::PopTransform,
            DisplayCommand::PopClip,
            DisplayCommand::PushClip(PaintShape::Rect(CssRect::new(100.0, 80.0, 80.0, 40.0))),
            DisplayCommand::FillRect {
                rect: CssRect::new(100.0, 80.0, 80.0, 40.0),
                color: PaintColor::Accent,
            },
            DisplayCommand::PopClip,
            DisplayCommand::PushLayer(CompositingLayer::new(
                0.6,
                BlendMode::Multiply,
                Default::default(),
            )),
            DisplayCommand::FillRect {
                rect: CssRect::new(40.0, 15.0, 3.0, 16.0),
                color: PaintColor::Accent,
            },
            DisplayCommand::PopLayer,
        ];
        let mut new = old.clone();
        if let DisplayCommand::FillRect { color, .. } = &mut new.primitives[3] {
            *color = PaintColor::Rgba(20, 30, 40, 255);
        }
        if let DisplayCommand::FillRect { rect, .. } = &mut new.primitives[10] {
            rect.x = 45.0;
        }
        let expected = SceneDamage::Partial(CssRect::new(23.0, 13.0, 27.0, 20.0));
        assert_eq!(scene_damage(&old, &new), expected);
        assert_eq!(scene_damage(&new, &old), expected, "include removed pixels");

        let mut changed_clip = new.clone();
        changed_clip.primitives[6] =
            DisplayCommand::PushClip(PaintShape::Rect(CssRect::new(110.0, 80.0, 70.0, 40.0)));
        assert!(matches!(
            scene_damage(&old, &changed_clip),
            SceneDamage::Partial(_)
        ));
        let mut changed_layer = new.clone();
        if let DisplayCommand::PushLayer(layer) = &mut changed_layer.primitives[9] {
            layer.opacity = 0.4;
        }
        assert_eq!(scene_damage(&old, &changed_layer), SceneDamage::Full);
        new.primitives.remove(7);
        let removal = SceneDamage::Partial(CssRect::new(23.0, 13.0, 159.0, 107.0));
        assert_eq!(scene_damage(&old, &new), removal);
        assert_eq!(scene_damage(&new, &old), removal);

        new.primitives.remove(6);
        assert_eq!(scene_damage(&old, &new), SceneDamage::Full);
    }

    #[test]
    fn transformed_scope_damage_includes_old_and_new_descendant_positions() {
        let viewport =
            ViewportMetrics::from_physical(PhysicalSize::new(200, 120), ScaleFactor::default());
        let mut old = desktop_shell(viewport, &snapshot());
        old.primitives
            .push(DisplayCommand::PushTransform(Affine2d::translate(
                10.0, 5.0,
            )));
        old.primitives.push(DisplayCommand::FillRect {
            rect: CssRect::new(0.0, 0.0, 20.0, 20.0),
            color: PaintColor::Accent,
        });
        old.primitives.push(DisplayCommand::PopTransform);
        let mut new = old.clone();
        new.primitives[1] = DisplayCommand::PushTransform(Affine2d::translate(11.0, 5.0));
        assert_eq!(
            scene_damage(&old, &new),
            SceneDamage::Partial(CssRect::new(8., 3., 25., 24.))
        );
        new.primitives.remove(1);
        assert_eq!(scene_damage(&old, &new), SceneDamage::Full);
    }

    #[test]
    fn transparent_control_updates_have_no_raster_damage_or_lost_hit_regions() {
        // CSS Color 4 #transparency: descendants cannot override group
        // opacity, while transparent boxes remain hit-testable.
        let viewport =
            ViewportMetrics::from_physical(PhysicalSize::new(200, 120), ScaleFactor::default());
        let mut old = desktop_shell(viewport, &snapshot());
        old.primitives.extend([
            DisplayCommand::PushLayer(CompositingLayer::new(
                0.,
                BlendMode::Normal,
                Default::default(),
            )),
            DisplayCommand::PushClip(PaintShape::Rect(CssRect::new(20., 80., 100., 20.))),
            DisplayCommand::FillRect {
                rect: CssRect::new(20., 80., 30., 20.),
                color: PaintColor::Accent,
            },
            DisplayCommand::HitRegion(HitRegion {
                geometry: None,
                rect: CssRect::new(20., 80., 30., 20.),
                node: 9,
                scroll_target: None,
                actor: Some(9),
                link: None,
                cursor: None,
            }),
            DisplayCommand::PopClip,
            DisplayCommand::PopLayer,
        ]);
        let mut new = old.clone();
        new.primitives[2] =
            DisplayCommand::PushClip(PaintShape::Rect(CssRect::new(20., 80., 140., 20.)));
        if let DisplayCommand::HitRegion(hit) = &mut new.primitives[4] {
            hit.rect.width = 70.;
        }
        new.primitives.insert(
            4,
            DisplayCommand::FillRect {
                rect: CssRect::new(50., 80., 40., 20.),
                color: PaintColor::Foreground,
            },
        );
        assert_eq!(scene_damage(&old, &new), SceneDamage::Unchanged);
        assert!(new.primitives.iter().any(
            |command| matches!(command, DisplayCommand::HitRegion(hit) if hit.rect.width == 70.)
        ));
        let mut renderer = vello_cpu::VelloCpuRenderer::new();
        let hidden = renderer.render_rgba(&new).unwrap();
        assert_eq!(hidden.pixels, renderer.render_rgba(&old).unwrap().pixels);
        if let DisplayCommand::PushLayer(layer) = &mut new.primitives[1] {
            layer.opacity = 1.;
        }
        assert_ne!(scene_damage(&old, &new), SceneDamage::Unchanged);
        assert_ne!(hidden.pixels, renderer.render_rgba(&new).unwrap().pixels);
    }

    #[test]
    fn transparent_dom_controls_keep_geometry_and_reveal_current_text() {
        // CSS Color 4 #transparency and CSS Display 3 #visibility separate
        // paint from layout and interaction. Exercise actual layout output,
        // including the progress control's changing clip and hit region.
        let _inputs = crate::layout2::stable_global_layout_inputs();
        let mut dom = crate::dom::Dom::parse_document(
            "<style>body{margin:0}#controls{position:absolute;left:20px;top:70px;width:150px;height:30px;opacity:0}\
             #bar{display:block;width:30px;height:10px;overflow:hidden;border-radius:4px;background:red}\
             #time{position:absolute;left:0;top:12px}</style>\
             <div style='width:200px;height:120px;background:navy'></div>\
             <div id=controls><a id=bar href='/control'>progress</a><span id=time>0:00</span></div>",
        );
        let controls = dom.get_by_id("controls").unwrap();
        let bar = dom.get_by_id("bar").unwrap();
        let time = dom.get_by_id("time").unwrap();
        let text = dom.child_iter(time).next().unwrap();
        let render = |dom: &crate::dom::Dom| {
            let layout = crate::layout2::lay_out_graphical(
                dom,
                &url::Url::parse("https://example.test/").unwrap(),
                crate::layout2::Viewport::new(200., 120.),
                &[],
                &Default::default(),
                &Default::default(),
            );
            let scene =
                chromeless_scene(&layout.paint, CssSize::new(200., 120.), CssPoint::default());
            (layout, scene)
        };
        let (before_layout, before) = render(&dom);
        dom.set_attr(bar, "style", "width:75px");
        dom.set_text(text, "0:15");
        let (updated_layout, updated) = render(&dom);
        assert_eq!(before_layout.boxes[&bar].width, 30.);
        assert_eq!(updated_layout.boxes[&bar].width, 75.);
        assert!(dom.point_hit_testable(bar));
        assert!(updated.primitives.iter().any(|command| matches!(command, DisplayCommand::HitRegion(hit) if hit.node == bar && hit.rect.width >= 75.)));
        assert_eq!(scene_damage(&before, &updated), SceneDamage::Unchanged);
        let mut renderer = vello_cpu::VelloCpuRenderer::new();
        let hidden = renderer.render_rgba(&updated).unwrap();
        assert_eq!(hidden.pixels, renderer.render_rgba(&before).unwrap().pixels);
        dom.set_attr(controls, "style", "opacity:1");
        let (_, shown) = render(&dom);
        assert!(matches!(
            scene_damage(&updated, &shown),
            SceneDamage::Partial(_)
        ));
        assert_ne!(hidden.pixels, renderer.render_rgba(&shown).unwrap().pixels);
        assert!(shown.primitives.iter().any(|command| matches!(command, DisplayCommand::GlyphRun { shaped, .. } if shaped.text.contains("0:15"))));
        let mut previous = shown;
        for width in [95, 0, 1, 70] {
            dom.set_attr(bar, "style", &format!("width:{width}px"));
            let (_, current) = render(&dom);
            let SceneDamage::Partial(rect) = scene_damage(&previous, &current) else {
                panic!("a visible control update to {width}px must remain local")
            };
            assert!(rect.width < 110. && rect.height < 30., "{rect:?}");
            previous = current;
        }
    }

    #[test]
    fn balanced_paint_gap_does_not_claim_an_unrelated_outer_clip() {
        // CSS Masking 1 #clipping-paths and Compositing 1 #groups: both
        // scenes retain the earlier page clip and opacity group. The new
        // clip after the page is just for the extra caret fill. The two
        // PopClip values are identical, even though they close different
        // openings. Compute bounds using the opening/closing order.
        let viewport =
            ViewportMetrics::from_physical(PhysicalSize::new(200, 120), ScaleFactor::default());
        let page = CssRect::new(0., 0., 200., 120.);
        let fill = |x, y, width, height, color| DisplayCommand::FillRect {
            rect: CssRect::new(x, y, width, height),
            color,
        };
        let mut old = desktop_shell(viewport, &snapshot());
        old.primitives = vec![
            DisplayCommand::PushLayer(CompositingLayer::new(
                0.625,
                BlendMode::Normal,
                Default::default(),
            )),
            DisplayCommand::PushClip(PaintShape::Rect(page)),
            fill(0., 0., 200., 120., PaintColor::Window),
            DisplayCommand::PushTransform(Affine2d::translate(10., 5.)),
            fill(70., 85., 28., 13., PaintColor::Foreground),
            DisplayCommand::PopTransform,
            DisplayCommand::PopClip,
            fill(7., 5., 12., 4., PaintColor::Foreground),
            DisplayCommand::PopLayer,
        ];
        let mut new = old.clone();
        new.primitives[4] = fill(70., 85., 39., 13., PaintColor::Accent);
        new.primitives.splice(
            7..7,
            [
                DisplayCommand::PushClip(PaintShape::Rect(CssRect::new(77., 88., 64., 20.))),
                fill(119., 91., 1.5, 16., PaintColor::Foreground),
                DisplayCommand::PopClip,
            ],
        );
        let expected = CssRect::new(78., 88., 44.5, 21.);
        for (before, after) in [(&old, &new), (&new, &old)] {
            assert_eq!(scene_damage(before, after), SceneDamage::Partial(expected));
            let crop = raster_damage(after, expected).unwrap();
            let mut renderer = vello_cpu::VelloCpuRenderer::new();
            let mut composed = renderer.render_rgba(before).unwrap();
            let patch = renderer.render_rgba(&crop.scene).unwrap();
            for y in 0..patch.size.height as usize {
                let from = y * patch.size.width as usize * 4;
                let to =
                    ((y + crop.y as usize) * composed.size.width as usize + crop.x as usize) * 4;
                let len = patch.size.width as usize * 4;
                composed.pixels[to..to + len].copy_from_slice(&patch.pixels[from..from + len]);
            }
            assert_eq!(composed.pixels, renderer.render_rgba(after).unwrap().pixels);
        }

        let mut opacity_changed = new.clone();
        let DisplayCommand::PushLayer(layer) = &mut opacity_changed.primitives[0] else {
            unreachable!();
        };
        layer.opacity = 0.375;
        assert_eq!(
            scene_damage(&old, &opacity_changed),
            SceneDamage::Partial(page)
        );

        let mut unbalanced = new.clone();
        unbalanced.primitives.remove(9);
        assert_eq!(scene_damage(&old, &unbalanced), SceneDamage::Full);

        let mut mask = CompositingLayer::new(1., BlendMode::Normal, Default::default());
        mask.compose = CompositeOperator::DestinationIn;
        let mut masked_old = old.clone();
        let mut masked_new = new.clone();
        masked_old.primitives[0] = DisplayCommand::PushLayer(mask.clone());
        masked_new.primitives[0] = DisplayCommand::PushLayer(mask.clone());
        assert_eq!(scene_damage(&masked_old, &masked_new), SceneDamage::Full);

        let mut filter =
            CompositingLayer::new(1., BlendMode::Normal, Arc::from([CssFilter::Blur(3.)]));
        let mut backdrop = filter.clone();
        backdrop.filters = Default::default();
        backdrop.backdrop = Some(Arc::new(BackdropFilter {
            filters: filter.filters.clone(),
            shape: PaintShape::Rect(page),
        }));
        filter.clip = Some(page);
        for layer in [mask, filter, backdrop] {
            let mut unsafe_gap = new.clone();
            unsafe_gap.primitives[7] = DisplayCommand::PushLayer(layer);
            unsafe_gap.primitives[9] = DisplayCommand::PopLayer;
            assert_eq!(scene_damage(&old, &unsafe_gap), SceneDamage::Full);
        }
    }

    #[test]
    fn balanced_paint_insertions_and_removals_repaint_only_the_local_scope() {
        let viewport =
            ViewportMetrics::from_physical(PhysicalSize::new(200, 120), ScaleFactor::default());
        let mut present = desktop_shell(viewport, &snapshot());
        present.primitives.extend([
            DisplayCommand::PushClip(PaintShape::Rect(CssRect::new(0., 0., 200., 120.))),
            DisplayCommand::FillRect {
                rect: CssRect::new(150., 80., 20., 20.),
                color: PaintColor::Foreground,
            },
            DisplayCommand::PushTransform(Affine2d::translate(30., 40.)),
            DisplayCommand::PushLayer(CompositingLayer::new(
                1.,
                BlendMode::Normal,
                Default::default(),
            )),
            DisplayCommand::PushClip(PaintShape::Rect(CssRect::new(0., 0., 30., 20.))),
            DisplayCommand::FillRect {
                rect: CssRect::new(-50., -50., 200., 120.),
                color: PaintColor::Accent,
            },
            DisplayCommand::PopClip,
            DisplayCommand::PopLayer,
            DisplayCommand::PopTransform,
            DisplayCommand::PopClip,
        ]);
        let mut absent = present.clone();
        absent.primitives.drain(3..10);
        // The same number of commands can change scope topology too. This
        // moves the clip outside the translation, relocating the visible
        // portion of the oversized child into the untransformed clip.
        let mut reordered = present.clone();
        reordered.primitives.swap(3, 5);
        reordered.primitives.swap(7, 9);
        for (before, after, expected) in [
            (&present, &absent, CssRect::new(28., 38., 34., 24.)),
            (&absent, &present, CssRect::new(28., 38., 34., 24.)),
            (&present, &reordered, CssRect::new(0., 0., 62., 62.)),
            (&reordered, &present, CssRect::new(0., 0., 62., 62.)),
        ] {
            let SceneDamage::Partial(rect) = scene_damage(before, after) else {
                panic!("a balanced local insertion/removal needs only local damage")
            };
            assert_eq!(rect, expected);
            let crop = raster_damage(after, rect).unwrap();
            let mut renderer = vello_cpu::VelloCpuRenderer::new();
            let mut composed = renderer.render_rgba(before).unwrap();
            let patch = renderer.render_rgba(&crop.scene).unwrap();
            for y in 0..patch.size.height as usize {
                let from = y * patch.size.width as usize * 4;
                let to =
                    ((y + crop.y as usize) * composed.size.width as usize + crop.x as usize) * 4;
                let len = patch.size.width as usize * 4;
                composed.pixels[to..to + len].copy_from_slice(&patch.pixels[from..from + len]);
            }
            assert!(composed.pixels == renderer.render_rgba(after).unwrap().pixels);
        }
    }

    #[test]
    fn local_clip_changes_repaint_old_and_new_pixels_without_touching_the_whole_window() {
        // CSS Overflow 3 #overflow-control / CSS Color 4 #transparency:
        // clip edits and group-opacity edits affect only their descendants.
        for scale in [1.0, 1.5, 2.0] {
            let viewport = ViewportMetrics::from_physical(
                PhysicalSize::new(200, 120),
                ScaleFactor::new(scale),
            );
            let mut old = desktop_shell(viewport, &snapshot());
            old.primitives.extend([
                DisplayCommand::PushTransform(Affine2d::translate(7., 5.)),
                DisplayCommand::PushClip(PaintShape::RoundedRect {
                    rect: CssRect::new(10., 10., 30., 20.),
                    radii: CornerRadii {
                        corners: [(4., 4.); 4],
                    },
                }),
                DisplayCommand::PushLayer(CompositingLayer {
                    clip: Some(CssRect::new(10., 10., 80., 20.)),
                    ..CompositingLayer::new(0.6, BlendMode::Normal, Default::default())
                }),
                DisplayCommand::FillRect {
                    rect: CssRect::new(0., 0., 150., 100.),
                    color: PaintColor::Accent,
                },
                DisplayCommand::PopLayer,
                DisplayCommand::PopClip,
                DisplayCommand::PopTransform,
            ]);
            let mut new = old.clone();
            new.primitives[2] = DisplayCommand::PushClip(PaintShape::RoundedRect {
                rect: CssRect::new(20., 10., 50., 20.),
                radii: CornerRadii {
                    corners: [(7., 7.); 4],
                },
            });
            if let DisplayCommand::PushLayer(layer) = &mut new.primitives[3] {
                layer.clip = Some(CssRect::new(25., 10., 30., 20.));
            }
            for (before, after) in [(&old, &new), (&new, &old)] {
                let SceneDamage::Partial(rect) = scene_damage(before, after) else {
                    panic!("local clip edit must have bounded damage")
                };
                assert!(rect.width < 65. && rect.height < 30., "{rect:?}");
                let crop = raster_damage(after, rect).unwrap();
                let mut renderer = vello_cpu::VelloCpuRenderer::new();
                let mut composed = renderer.render_rgba(before).unwrap();
                let patch = renderer.render_rgba(&crop.scene).unwrap();
                for y in 0..patch.size.height as usize {
                    let from = y * patch.size.width as usize * 4;
                    let to = ((y + crop.y as usize) * composed.size.width as usize
                        + crop.x as usize)
                        * 4;
                    let len = patch.size.width as usize * 4;
                    composed.pixels[to..to + len].copy_from_slice(&patch.pixels[from..from + len]);
                }
                let full = renderer.render_rgba(after).unwrap();
                // The crop shifts Vello's tile boundaries. Fractional group
                // opacity can round the same channel one 8-bit step either
                // way; lost pixels or incorrectly bounded damage cannot.
                let difference = composed
                    .pixels
                    .iter()
                    .zip(&full.pixels)
                    .enumerate()
                    .find(|(_, (a, b))| a.abs_diff(**b) > 1)
                    .map(|(index, (a, b))| {
                        (
                            index / 4 % full.size.width as usize,
                            index / 4 / full.size.width as usize,
                            *a,
                            *b,
                        )
                    });
                assert!(
                    difference.is_none(),
                    "scale {scale}, damage {rect:?}, pixel {difference:?}"
                );
            }
        }
    }

    #[test]
    fn damage_restores_the_outer_filter_and_clip_after_nested_layers() {
        let viewport =
            ViewportMetrics::from_physical(PhysicalSize::new(200, 120), ScaleFactor::default());
        let mut old = desktop_shell(viewport, &snapshot());
        let outer = CompositingLayer::new(1., BlendMode::Normal, Arc::from([CssFilter::Blur(2.)]));
        let mut inner = CompositingLayer::new(0.5, BlendMode::Normal, Default::default());
        inner.clip = Some(CssRect::new(0., 0., 8., 8.));
        let fill = |color| DisplayCommand::FillRect {
            rect: CssRect::new(20., 30., 40., 50.),
            color,
        };
        old.primitives = vec![
            DisplayCommand::PushLayer(outer),
            DisplayCommand::PushLayer(inner),
            fill(PaintColor::Accent),
            DisplayCommand::PopLayer,
            fill(PaintColor::Accent),
            DisplayCommand::PopLayer,
            fill(PaintColor::Accent),
        ];
        for index in [2, 4] {
            let mut new = old.clone();
            new.primitives[index] = fill(PaintColor::Foreground);
            assert_eq!(scene_damage(&old, &new), SceneDamage::Full);
        }
        let mut new = old.clone();
        new.primitives[6] = fill(PaintColor::Foreground);
        assert_eq!(
            scene_damage(&old, &new),
            SceneDamage::Partial(CssRect::new(18., 28., 44., 54.))
        );
    }

    #[test]
    fn a_clip_keeps_damage_from_the_transform_at_its_definition() {
        // CSS Masking 1 #clipping-paths: a clip retains its defining coordinate
        // system after the transform stack returns to the parent's space.
        let viewport =
            ViewportMetrics::from_physical(PhysicalSize::new(200, 120), ScaleFactor::default());
        for layer_clip in [false, true] {
            let clip = CssRect::new(0., 0., 30., 20.);
            let mut old = desktop_shell(viewport, &snapshot());
            old.primitives.extend([
                DisplayCommand::PushTransform(Affine2d::translate(30., 40.)),
                if layer_clip {
                    DisplayCommand::PushLayer(CompositingLayer {
                        clip: Some(clip),
                        ..CompositingLayer::new(1., BlendMode::Normal, Default::default())
                    })
                } else {
                    DisplayCommand::PushClip(PaintShape::Rect(clip))
                },
                DisplayCommand::PopTransform,
                DisplayCommand::FillRect {
                    rect: CssRect::new(0., 0., 150., 100.),
                    color: PaintColor::Accent,
                },
                if layer_clip {
                    DisplayCommand::PopLayer
                } else {
                    DisplayCommand::PopClip
                },
            ]);
            let mut new = old.clone();
            new.primitives[1] = DisplayCommand::PushTransform(Affine2d::translate(50., 40.));
            let SceneDamage::Partial(rect) = scene_damage(&old, &new) else {
                panic!("moving a clip must damage paint in its saved coordinate system")
            };
            assert_eq!(rect, CssRect::new(28., 38., 54., 24.));
            let crop = raster_damage(&new, rect).unwrap();
            let mut renderer = vello_cpu::VelloCpuRenderer::new();
            let mut composed = renderer.render_rgba(&old).unwrap();
            let patch = renderer.render_rgba(&crop.scene).unwrap();
            for y in 0..patch.size.height as usize {
                let from = y * patch.size.width as usize * 4;
                let to =
                    ((y + crop.y as usize) * composed.size.width as usize + crop.x as usize) * 4;
                let len = patch.size.width as usize * 4;
                composed.pixels[to..to + len].copy_from_slice(&patch.pixels[from..from + len]);
            }
            assert!(composed.pixels == renderer.render_rgba(&new).unwrap().pixels);
        }
    }

    #[test]
    fn transparent_destructive_operators_and_unbalanced_groups_are_not_discarded() {
        let clear = CompositingLayer {
            compose: CompositeOperator::DestinationIn,
            ..CompositingLayer::new(0., BlendMode::Normal, Default::default())
        };
        assert!(!transparent_source_over(&clear));
        let mut commands = vec![
            DisplayCommand::PushLayer(CompositingLayer::new(
                0.,
                BlendMode::Normal,
                Default::default(),
            )),
            DisplayCommand::PushClip(PaintShape::Rect(CssRect::new(0., 0., 20., 20.))),
            DisplayCommand::PopLayer,
            DisplayCommand::PopClip,
        ];
        assert_eq!(
            raster_commands(&commands).0.len(),
            commands.len(),
            "cross-scope clips must be replayed"
        );
        commands.swap(2, 3);
        assert!(raster_commands(&commands).0.is_empty());
        commands[0] = DisplayCommand::PushLayer(clear);
        assert_eq!(raster_commands(&commands).0.len(), commands.len());
    }

    #[test]
    fn offscreen_opacity_and_transform_animation_has_no_raster_damage() {
        let viewport =
            ViewportMetrics::from_physical(PhysicalSize::new(200, 120), ScaleFactor::default());
        let mut old = desktop_shell(viewport, &snapshot());
        old.primitives.extend([
            DisplayCommand::PushLayer(CompositingLayer::new(
                0.5,
                BlendMode::Normal,
                Default::default(),
            )),
            DisplayCommand::PushTransform(Affine2d::translate(0., 500.)),
            DisplayCommand::PushClip(PaintShape::Rect(CssRect::new(0., 0., 30., 30.))),
            DisplayCommand::FillRect {
                rect: CssRect::new(0., 0., 100., 100.),
                color: PaintColor::Accent,
            },
            DisplayCommand::PopClip,
            DisplayCommand::PopTransform,
            DisplayCommand::PopLayer,
        ]);
        let mut new = old.clone();
        if let DisplayCommand::PushLayer(layer) = &mut new.primitives[1] {
            layer.opacity = 0.75;
        }
        new.primitives[2] = DisplayCommand::PushTransform(Affine2d::translate(10., 510.));
        assert_eq!(scene_damage(&old, &new), SceneDamage::Unchanged);
        new.primitives[2] = DisplayCommand::PushTransform(Affine2d::translate(10., 10.));
        assert_eq!(
            scene_damage(&old, &new),
            SceneDamage::Partial(CssRect::new(8., 8., 34., 34.))
        );
        let SceneDamage::Partial(rect) = scene_damage(&old, &new) else {
            unreachable!()
        };
        let crop = raster_damage(&new, rect).unwrap();
        let mut renderer = vello_cpu::VelloCpuRenderer::new();
        let mut composed = renderer.render_rgba(&old).unwrap();
        let patch = renderer.render_rgba(&crop.scene).unwrap();
        for y in 0..patch.size.height as usize {
            let from = y * patch.size.width as usize * 4;
            let to = ((y + crop.y as usize) * composed.size.width as usize + crop.x as usize) * 4;
            let len = patch.size.width as usize * 4;
            composed.pixels[to..to + len].copy_from_slice(&patch.pixels[from..from + len]);
        }
        assert_eq!(composed.pixels, renderer.render_rgba(&new).unwrap().pixels);
    }

    #[test]
    fn transform_lists_interpolate_by_function_or_decomposed_matrix() {
        // CSS Transforms 1 #interpolation-of-transforms.
        let close = |a: Affine2d, b: Affine2d| {
            assert!(
                a.0.iter().zip(b.0).all(|(x, y)| (x - y).abs() < 1.0e-4),
                "{a:?} != {b:?}"
            );
        };
        let turn = std::f32::consts::TAU;
        // Function-wise: a full turn keeps its three quarter-turn steps.
        close(
            interpolate_transform_steps(
                &[TransformStep::Rotate(0.)],
                &[TransformStep::Rotate(turn)],
                0.25,
            ),
            TransformStep::Rotate(turn / 4.).matrix(),
        );
        // `none` interpolates against the identity of the other's functions.
        close(
            interpolate_transform_steps(
                &[],
                &[
                    TransformStep::Translate(40., 0.),
                    TransformStep::Scale(3., 3.),
                ],
                0.5,
            ),
            Affine2d::translate(20., 0.).then(Affine2d::scale(2., 2.)),
        );
        // Mismatched lists: decomposed matrices (a quarter turn halves).
        close(
            interpolate_transform_steps(
                &[TransformStep::Translate(0., 0.)],
                &[
                    TransformStep::Rotate(turn / 4.),
                    TransformStep::Translate(0., 0.),
                ],
                0.5,
            ),
            TransformStep::Rotate(turn / 8.).matrix(),
        );
    }

    #[test]
    fn animated_transforms_replace_the_static_transform_about_the_origin() {
        // CSS Animations 1 §4.2: the animated value replaces the static
        // `transform: translateX(100px)` the paint already applies.
        let static_transform = Affine2d::translate(100., 0.);
        let scope = CssAnimationScope {
            composition: None,
            animations: vec![CssPaintAnimation {
                name: "spin".into(),
                duration_seconds: 4.0,
                delay_seconds: 0.0,
                iteration_count: None,
                direction: "normal".into(),
                fill_mode: "none".into(),
                timing_function: "linear".into(),
                running: true,
                start_seconds: 0.0,
                hold_seconds: None,
                opacity: Vec::new(),
                position: Vec::new(),
                transform: vec![
                    CssTransformFrame {
                        offset: 0.0,
                        steps: vec![TransformStep::Rotate(0.)],
                    },
                    CssTransformFrame {
                        offset: 1.0,
                        steps: vec![TransformStep::Rotate(std::f32::consts::TAU)],
                    },
                ],
                transform_origin: CssPoint::new(50., 50.),
                transform_origin_z: 0.,
                individual_transform: matrix3d::IDENTITY,
                static_transform,
                static_opacity: 1.,
            }],
        };
        // A quarter of the way: 90 degrees about (50, 50), and no
        // translateX, so (100, 50) maps to (50, 100).
        let applied = sample_css_animation_scope(&scope, 1.0);
        let point = applied.map_point(CssPoint::new(100., 50.));
        assert!(
            (point.x - 50.).abs() < 1.0e-3 && (point.y - 100.).abs() < 1.0e-3,
            "{point:?}"
        );
    }

    #[test]
    fn css_animation_tracks_sample_timing_direction_and_composition() {
        let scope = CssAnimationScope {
            composition: None,
            animations: vec![
                CssPaintAnimation {
                    name: "fall".into(),
                    duration_seconds: 10.0,
                    delay_seconds: 0.0,
                    iteration_count: None,
                    direction: "normal".into(),
                    fill_mode: "none".into(),
                    timing_function: "linear".into(),
                    running: true,
                    start_seconds: 0.0,
                    hold_seconds: None,
                    opacity: Vec::new(),
                    position: vec![
                        CssAnimationPoint {
                            offset: 0.0,
                            value: CssPoint::new(0.0, 0.0),
                        },
                        CssAnimationPoint {
                            offset: 1.0,
                            value: CssPoint::new(0.0, 660.0),
                        },
                    ],
                    transform: Vec::new(),
                    transform_origin: CssPoint::default(),
                    transform_origin_z: 0.,
                    individual_transform: matrix3d::IDENTITY,
                    static_transform: Affine2d::IDENTITY,
                    static_opacity: 1.,
                },
                CssPaintAnimation {
                    name: "shake".into(),
                    duration_seconds: 4.0,
                    delay_seconds: 0.0,
                    iteration_count: None,
                    direction: "alternate".into(),
                    fill_mode: "none".into(),
                    timing_function: "linear".into(),
                    running: true,
                    start_seconds: 0.0,
                    hold_seconds: None,
                    opacity: Vec::new(),
                    position: Vec::new(),
                    transform: vec![
                        CssTransformFrame {
                            offset: 0.0,
                            steps: vec![TransformStep::Translate(0.0, 0.0)],
                        },
                        CssTransformFrame {
                            offset: 1.0,
                            steps: vec![TransformStep::Translate(80.0, 0.0)],
                        },
                    ],
                    transform_origin: CssPoint::default(),
                    transform_origin_z: 0.,
                    individual_transform: matrix3d::IDENTITY,
                    static_transform: Affine2d::IDENTITY,
                    static_opacity: 1.,
                },
            ],
        };
        assert_eq!(
            sample_css_animation_scope(&scope, 2.0),
            Affine2d::translate(40.0, 132.0)
        );
        // Second alternate iteration runs backwards: 5s is 75% directed
        // progress, while the independent fall track is halfway through.
        assert_eq!(
            sample_css_animation_scope(&scope, 5.0),
            Affine2d::translate(60.0, 330.0)
        );
    }

    #[test]
    fn css_animations_start_when_they_become_ready_not_at_document_start() {
        // Web Animations 1 #playing-an-animation-section and
        // #document-timelines, CSS Animations 1 #animation-play-state (local
        // CSSWG snapshot 81c27f686901): an animation created (or resumed) at
        // timeline time t gets its start time at the sample when it becomes
        // ready, so its current time is ~0 at its first frame, not t. Paint
        // sampled by a frontend must agree with the page actor's clock.
        // reflection.ai's hero intro starts its `both`-filled animations
        // about 2.3 s in and was presented part-way through.
        let html = "<style>@keyframes slide { from { transform:translateX(0) } to { transform:translateX(400px) } } \
                    #box { width:10px; height:10px } \
                    .go { animation:slide 4s linear } \
                    .delayed { animation:slide 4s linear 1s both } \
                    .early { animation:slide 4s linear -1s } \
                    .held { animation:slide 4s linear paused }</style><div id=box>x</div>";
        let base = url::Url::parse("http://e.com/").unwrap();
        let scope_of = |dom: &crate::dom::Dom| {
            let (forms, controls) = crate::http::extract_forms_arena(dom, &base, None);
            let layout = crate::layout2::lay_out_graphical(
                dom,
                &base,
                crate::layout2::Viewport::new(800.0, 600.0),
                &forms,
                &controls,
                &crate::layout2::ImageSizes::new(),
            );
            let scope = layout
                .paint
                .primitives
                .iter()
                .find_map(|command| match command {
                    Primitive::BeginCssAnimation(scope) => Some(scope.clone()),
                    _ => None,
                })
                .expect("the animated box has a paint scope");
            (scope, layout.paint.timeline_origin_ms)
        };
        let x = |scope: &CssAnimationScope, timeline: f32| {
            sample_css_animation_scope(scope, timeline)
                .map_point(CssPoint::default())
                .x
        };
        let close = |actual: f32, expected: f32| {
            assert!((actual - expected).abs() < 0.01, "{actual} != {expected}");
        };
        let mut dom = crate::dom::Dom::parse_document(html);
        let node = dom.get_by_id("box").unwrap();
        dom.set_document_timeline_origin(12_345.0);
        dom.update_css_animations(0.0);

        // Added two seconds into the document: current time 0 at its first
        // sample, a quarter of the way one second later.
        dom.set_attr(node, "class", "go");
        dom.update_css_animations(2.0);
        let (scope, origin) = scope_of(&dom);
        assert_eq!(origin, Some(12_345.0), "paint carries the actor's timeline");
        assert_eq!(scope.animations[0].start_seconds, 2.0);
        close(x(&scope, 2.0), 0.0);
        close(x(&scope, 3.0), 100.0);
        assert_eq!(dom.css_animation_clock(node, "slide", 0), Some((2.0, None)));

        // CSS Animations 1 #animations: changed animation properties of the
        // same-named animation apply as if specified from its start, keeping
        // its start time; removing it and adding a new one starts afresh.
        dom.set_attr(node, "class", "go delayed");
        dom.update_css_animations(4.0);
        assert_eq!(dom.css_animation_clock(node, "slide", 0), Some((2.0, None)));
        dom.set_attr(node, "class", "");
        dom.update_css_animations(4.5);
        assert_eq!(dom.css_animation_clock(node, "slide", 0), None);

        // A positive delay starts the active interval after the start time;
        // `backwards` fill holds the first keyframe until then.
        dom.set_attr(node, "class", "delayed");
        dom.update_css_animations(5.0);
        let (scope, _) = scope_of(&dom);
        close(x(&scope, 5.5), 0.0);
        close(x(&scope, 6.0), 0.0);
        close(x(&scope, 8.0), 200.0);
        assert_eq!(PagePaint::default().css_animation_wake(0.0), None);

        // A negative delay starts part-way into the first iteration.
        dom.set_attr(node, "class", "");
        dom.update_css_animations(9.0);
        dom.set_attr(node, "class", "early");
        dom.update_css_animations(10.0);
        let (scope, _) = scope_of(&dom);
        close(x(&scope, 10.0), 100.0);

        // A paused animation holds its current time; resuming resolves a new
        // start time so that it continues from the held time.
        dom.set_attr(node, "class", "");
        dom.update_css_animations(19.0);
        dom.set_attr(node, "class", "held");
        dom.update_css_animations(20.0);
        let (scope, _) = scope_of(&dom);
        assert_eq!(scope.animations[0].hold_seconds, Some(0.0));
        close(x(&scope, 25.0), 0.0);
        dom.set_attr(node, "style", "animation-play-state:running");
        dom.update_css_animations(30.0);
        let (scope, _) = scope_of(&dom);
        assert_eq!(scope.animations[0].hold_seconds, None);
        close(x(&scope, 31.0), 100.0);
    }

    #[test]
    fn additive_animation_compositor_matches_actor_without_per_frame_layout() {
        // A global font change also expires the compositor's layout epoch.
        let _inputs = crate::layout2::stable_global_layout_inputs();
        let html = r#"<style>body{margin:0}#box{width:50px;height:30px;transform:translateX(10px);opacity:0;
            animation:move 2s linear infinite,fade 2s linear infinite;animation-composition:add,accumulate}
            @keyframes move{from{transform:translateX(0)}to{transform:translateX(40px)}}
            @keyframes fade{from{opacity:0}to{opacity:.8}}</style><div id=box></div>"#;
        let mut dom = crate::dom::Dom::parse_document(html);
        let id = dom.get_by_id("box").unwrap();
        dom.update_css_animations(0.);
        let base = url::Url::parse("https://animation.test/").unwrap();
        let layout = crate::layout2::lay_out_graphical(
            &dom,
            &base,
            crate::layout2::Viewport::new(400., 200.),
            &[],
            &Default::default(),
            &Default::default(),
        );
        let scope = layout
            .paint
            .primitives
            .iter()
            .find_map(|command| match command {
                Primitive::BeginCssAnimation(scope) if scope.composition.is_some() => Some(scope),
                _ => None,
            })
            .expect("the complete additive stack is retained");
        assert!(dom.css_animation_frame_targets().is_empty());
        let epoch = dom.layout_presentation_epoch();
        for frame in 1..=60 {
            let seconds = f64::from(frame) / 60.;
            dom.update_css_animations_for_paint(seconds);
            assert_eq!(dom.layout_presentation_epoch(), epoch);
            let opacity = dom
                .computed_value_resolved(id, "opacity")
                .unwrap()
                .parse::<f32>()
                .unwrap();
            assert!(
                (sample_css_animation_opacity(scope, seconds as f32).unwrap() - opacity).abs()
                    < 0.0002
            );
            let composed = scope.composition.as_ref().unwrap();
            let matrix = sample_css_animation_scope(scope, seconds as f32);
            let css = dom.computed_value_resolved(id, "transform").unwrap();
            let steps = crate::layout2::transform::animation_steps(
                &css,
                composed.units,
                composed.viewport,
                composed.reference,
            )
            .unwrap();
            let expected = Affine2d::translate(composed.origin.x, composed.origin.y)
                .then(interpolate_transform_steps(&steps, &steps, 0.))
                .then(Affine2d::translate(-composed.origin.x, -composed.origin.y));
            assert!(
                matrix
                    .0
                    .iter()
                    .zip(expected.0)
                    .all(|(a, b)| (*a - b).abs() < 0.001)
            );
        }
        // A geometry read refreshes the actor's retained geometry on demand.
        dom.update_css_animations(1.);
        assert!(dom.layout_presentation_epoch() > epoch);
        // The opacity belongs to the compositor's group. A zero initial
        // value must not leave a second static zero-alpha layer underneath.
        assert!(
            !layout
                .paint
                .primitives
                .iter()
                .any(|command| matches!(command,
            Primitive::PushLayer(layer) if layer.opacity == 0.))
        );
    }

    fn compositor_followup_paint(dom: &crate::dom::Dom) -> PagePaint {
        crate::layout2::lay_out_graphical(
            dom,
            &url::Url::parse("https://animation.test/").unwrap(),
            crate::layout2::Viewport::new(400., 200.),
            &[],
            &Default::default(),
            &Default::default(),
        )
        .paint
    }

    fn compositor_followup_scope(paint: &PagePaint) -> &CssAnimationScope {
        paint
            .primitives
            .iter()
            .find_map(|command| match command {
                Primitive::BeginCssAnimation(scope) => Some(scope),
                _ => None,
            })
            .expect("animated element has a retained scope")
    }

    fn compositor_followup_matrix(actual: Affine2d, expected: Affine2d) {
        assert!(
            actual
                .0
                .iter()
                .zip(expected.0)
                .all(|(a, b)| (*a - b).abs() < 0.001),
            "{actual:?} != {expected:?}"
        );
    }

    #[test]
    fn compositor_followup_singular_initial_transforms_can_become_visible() {
        // CSS Transforms 1 #transform-function-lists: a singular *current*
        // transform is invisible; a singular initial transform must not
        // prevent later non-singular animation samples from being painted.
        for composition in ["replace", "accumulate"] {
            let (from, to) = if composition == "accumulate" {
                (1, 3)
            } else {
                (0, 2)
            };
            let mut dom = crate::dom::Dom::parse_document(&format!(
                r#"<style>body{{margin:0}}
                #box{{width:50px;height:30px;background:red;transform:scale(0);transform-origin:0 0;
                animation:grow 2s linear both;animation-composition:{composition}}}
                @keyframes grow{{from{{transform:scale({from})}}to{{transform:scale({to})}}}}</style><div id=box></div>"#
            ));
            dom.set_viewport_px(400., 200.);
            dom.update_css_animations(0.);
            assert!(
                dom.css_composition_can_composite(dom.get_by_id("box").unwrap()),
                "{composition}: {:?}",
                dom.css_animation_definitions(dom.get_by_id("box").unwrap())
            );
            let paint = compositor_followup_paint(&dom);
            let scope = paint
                .primitives
                .iter()
                .find_map(|command| match command {
                    Primitive::BeginCssAnimation(scope) => Some(scope),
                    _ => None,
                })
                .unwrap_or_else(|| {
                    panic!(
                        "{composition} has no retained scope; cells={:?}",
                        crate::text::cell_metrics()
                    )
                });
            assert!(scope.owns_transform());
            assert!(!paint.primitives.iter().any(|command| matches!(command, Primitive::PushTransform(matrix) if matrix.inverse().is_none())));
            compositor_followup_matrix(
                sample_css_animation_scope(scope, 0.),
                Affine2d::scale(0., 0.),
            );
            compositor_followup_matrix(
                sample_css_animation_scope(scope, 1.),
                Affine2d::scale(1., 1.),
            );
            compositor_followup_matrix(
                sample_css_animation_scope(scope, 2.),
                Affine2d::scale(2., 2.),
            );
            let mut scene = chromeless_scene(
                &PagePaint::default(),
                CssSize::new(400., 200.),
                CssPoint::default(),
            );
            scene.append_page_at(&paint, CssPoint::default(), 1.);
            let node = dom.get_by_id("box").unwrap();
            assert!(
                scene
                    .page_element_hits_at(CssPoint::new(10., 10.))
                    .iter()
                    .any(|hit| hit.node == node)
            );
            dom.update_css_timeline_for_paint(1.);
            dom.update_css_animations(1.);
            let measured = crate::layout2::measure_retained_layout(
                &dom,
                &url::Url::parse("https://animation.test/").unwrap(),
                crate::layout2::Viewport::new(400., 200.),
                &[],
                &Default::default(),
                &Default::default(),
            );
            assert!(
                (measured.boxes[&node].width - 50.).abs() < 0.001,
                "CSSOM geometry must re-read the sampled transform"
            );
        }
    }

    #[test]
    fn compositor_followup_affine_3d_composes_depth_and_individual_transforms_before_flattening() {
        // A global font change also expires the compositor's layout epoch.
        let _inputs = crate::layout2::stable_global_layout_inputs();
        let mut dom = crate::dom::Dom::parse_document(
            r#"<style>body{margin:0}
            #box{width:50px;height:30px;opacity:.4;transform:translate3d(10px,0,30px);
            translate:5px 7px 3px;rotate:y 20deg;scale:1.2 .8 1;transform-origin:10px 20px 40px;
            animation:turn 2s linear both;animation-composition:add}
            @keyframes turn{from{transform:rotateY(0deg) translateZ(0)}to{transform:rotateY(60deg) translateZ(20px)}}
            </style><div id=box></div>"#,
        );
        dom.set_viewport_px(400., 200.);
        dom.update_css_animations(0.);
        let paint = compositor_followup_paint(&dom);
        let scope = compositor_followup_scope(&paint);
        assert!(scope.composition.is_some());
        assert!(dom.css_animation_frame_targets().is_empty());
        let epoch = dom.layout_presentation_epoch();
        dom.update_css_timeline_for_paint(1.);
        assert_eq!(dom.layout_presentation_epoch(), epoch);
        let mut matrix = matrix3d::translate(10., 20., 40.);
        for operation in [
            matrix3d::translate(5., 7., 3.),
            matrix3d::rotate(0., 1., 0., 20_f32.to_radians()),
            matrix3d::scale(1.2, 0.8, 1.),
            matrix3d::translate(10., 0., 30.),
            matrix3d::rotate(0., 1., 0., 30_f32.to_radians()),
            matrix3d::translate(0., 0., 10.),
            matrix3d::translate(-10., -20., -40.),
        ] {
            matrix = matrix3d::multiply(&matrix, &operation);
        }
        compositor_followup_matrix(
            sample_css_animation_scope(scope, 1.),
            matrix3d::flatten(&matrix, CssPoint::new(10., 20.)),
        );
        assert!((sample_css_animation_opacity(scope, 1.).unwrap() - 0.4).abs() < 0.001);
        assert!(!paint.primitives.iter().any(|command| matches!(command, Primitive::PushLayer(layer) if (layer.opacity - 0.4).abs() < 0.001)));
    }

    #[test]
    fn compositor_followup_mixed_layout_tracks_keep_actor_layout_and_compositor_values() {
        // A global font change also expires the compositor's layout epoch.
        let _inputs = crate::layout2::stable_global_layout_inputs();
        let mut dom = crate::dom::Dom::parse_document(
            r#"<style>body{margin:0}
            #box{width:50px;height:30px;animation:grow 2s linear both,move 2s linear both;animation-composition:replace,add}
            @keyframes grow{from{width:50px}to{width:150px}}
            @keyframes move{from{transform:translateX(0)}to{transform:translateX(100px)}}
            </style><div id=box></div>"#,
        );
        dom.set_viewport_px(400., 200.);
        let node = dom.get_by_id("box").unwrap();
        dom.update_css_animations(0.);
        let paint = compositor_followup_paint(&dom);
        let scope = compositor_followup_scope(&paint);
        assert!(scope.composition.is_some());
        assert!(
            scope
                .composition
                .as_ref()
                .unwrap()
                .stack
                .sample("width", 1.)
                .is_none()
        );
        let targets = dom.css_animation_frame_targets();
        assert!(
            targets
                .iter()
                .any(|target| target.node == node && !target.paint_only)
        );
        let epoch = dom.layout_presentation_epoch();
        dom.update_css_timeline_for_paint(1.);
        assert!(
            dom.layout_presentation_epoch() > epoch,
            "width still requires layout"
        );
        assert_eq!(
            dom.computed_value_resolved(node, "width").as_deref(),
            Some("100px")
        );
        compositor_followup_matrix(
            sample_css_animation_scope(scope, 1.),
            Affine2d::translate(50., 0.),
        );

        let mut dom = crate::dom::Dom::parse_document(
            r#"<style>body{margin:0}
            #box{position:relative;top:10px;width:50px;height:30px;animation:motion 2s linear both;animation-composition:add}
            @keyframes motion{from{top:0;transform:translateY(0)}to{top:100px;transform:translateY(20px)}}
            </style><div id=box></div>"#,
        );
        dom.set_viewport_px(400., 200.);
        dom.update_css_animations(0.);
        let _ = compositor_followup_paint(&dom);
        dom.update_css_timeline_for_paint(1.);
        let paint = compositor_followup_paint(&dom);
        let scope = compositor_followup_scope(&paint);
        assert!(
            scope
                .animations
                .iter()
                .all(|animation| animation.position.is_empty())
        );
        assert_eq!(
            dom.computed_value_resolved(dom.get_by_id("box").unwrap(), "top")
                .as_deref(),
            Some("60px")
        );
        compositor_followup_matrix(
            sample_css_animation_scope(scope, 1.),
            Affine2d::translate(0., 10.),
        );
    }

    #[test]
    fn compositor_followup_underlying_transition_clocks_remain_live_and_cssom_flushes_geometry() {
        // A global font change also expires the compositor's layout epoch.
        let _inputs = crate::layout2::stable_global_layout_inputs();
        let mut dom = crate::dom::Dom::parse_document(
            r#"<style>body{margin:0}
            #box{width:50px;height:30px;transform:translateX(10px);opacity:.5;transition:transform 4s linear,opacity 4s linear}
            #box.on{transform:translateX(90px);opacity:1}
            #box.animate{animation:delta 2s linear both;animation-composition:add}
            @keyframes delta{from{transform:translateX(0)}to{transform:translateX(20px)}}
            </style><div id=box></div>"#,
        );
        dom.set_viewport_px(400., 200.);
        let node = dom.get_by_id("box").unwrap();
        dom.update_css_transitions(0.);
        dom.set_attr(node, "class", "on");
        dom.update_css_transitions(1.);
        dom.update_css_transitions(1.5);
        dom.set_attr(node, "class", "on animate");
        dom.update_css_transitions(1.5);
        dom.update_css_animations(1.5);
        let paint = compositor_followup_paint(&dom);
        let scope = compositor_followup_scope(&paint);
        assert!(scope.composition.is_some());
        let epoch = dom.layout_presentation_epoch();
        dom.update_css_timeline_for_paint(2.5);
        assert_eq!(dom.layout_presentation_epoch(), epoch);
        compositor_followup_matrix(
            sample_css_animation_scope(scope, 2.5),
            Affine2d::translate(50., 0.),
        );
        assert!((sample_css_animation_opacity(scope, 2.5).unwrap() - 0.6875).abs() < 0.001);
        assert_eq!(
            paint.css_animation_wake(4.),
            Some(0.),
            "transition continues after the animation fills"
        );
        assert_eq!(paint.css_animation_wake(5.), None);
        assert!(!css_animation_opacity_backdrop_root(
            scope,
            5.,
            sample_css_animation_opacity(scope, 5.).unwrap()
        ));
        dom.update_css_animations(2.5);
        assert!(dom.layout_presentation_epoch() > epoch);
        let css = dom.computed_value_resolved(node, "transform").unwrap();
        let composition = scope.composition.as_ref().unwrap();
        let steps = crate::layout2::transform::animation_steps(
            &css,
            composition.units,
            composition.viewport,
            composition.reference,
        )
        .unwrap();
        compositor_followup_matrix(
            matrix3d::flatten(&compose_transform_steps(&steps), CssPoint::default()),
            Affine2d::translate(50., 0.),
        );
    }

    #[test]
    fn compositor_followup_html_svg_wrappers_keep_resource_dependent_tracks_on_the_actor() {
        let mut dom = crate::dom::Dom::parse_document(
            r#"<style>body{margin:0}
            #wrapper{width:50px;height:30px;color:red;animation:move 2s linear both,shade 2s linear both;animation-composition:add,replace}
            #inner{animation:move 2s linear both;animation-composition:add}
            @keyframes move{from{transform:translateX(0)}to{transform:translateX(20px)}}
            @keyframes shade{from{color:red}to{color:blue}}</style>
            <div id=wrapper><svg id=inner width=20 height=20><rect width=20 height=20 fill=currentColor /></svg></div>"#,
        );
        dom.set_viewport_px(400., 200.);
        dom.update_css_animations(0.);
        let wrapper = dom.get_by_id("wrapper").unwrap();
        let inner = dom.get_by_id("inner").unwrap();
        assert!(dom.css_composition_can_composite(wrapper));
        assert!(!dom.css_composition_can_composite(inner));
        let paint = compositor_followup_paint(&dom);
        assert!(compositor_followup_scope(&paint).composition.is_some());
        let targets = dom.css_animation_frame_targets();
        assert!(
            targets
                .iter()
                .any(|target| target.node == wrapper && !target.paint_only)
        );
        assert!(targets.iter().any(|target| target.node == inner));
    }

    #[test]
    fn compositor_followup_ancestor_overflow_clip_stays_outside_the_moving_group() {
        let mut dom = crate::dom::Dom::parse_document(
            r#"<style>body{margin:0}#clip{width:100px;height:40px;overflow:hidden}
            #box{display:block;width:50px;height:30px;animation:move 2s linear both;animation-composition:add}
            @keyframes move{from{transform:translateX(0)}to{transform:translateX(160px)}}
            </style><div id=clip><a id=box href=/next></a></div>"#,
        );
        dom.set_viewport_px(400., 200.);
        dom.update_css_animations(0.);
        let paint = compositor_followup_paint(&dom);
        let mut scene = chromeless_scene(
            &PagePaint::default(),
            CssSize::new(400., 200.),
            CssPoint::default(),
        );
        scene.append_page_at(&paint, CssPoint::default(), 1.);
        let node = dom.get_by_id("box").unwrap();
        assert!(
            scene
                .page_element_hits_at(CssPoint::new(90., 10.))
                .iter()
                .any(|hit| hit.node == node)
        );
        assert!(
            !scene
                .page_element_hits_at(CssPoint::new(110., 10.))
                .iter()
                .any(|hit| hit.node == node),
            "the ancestor's clip must not move with its child"
        );
    }

    #[test]
    fn compositor_followup_projective_stacks_keep_the_actor_sampling_path() {
        let mut dom = crate::dom::Dom::parse_document(
            r#"<style>
            #box{width:50px;height:30px;animation:turn 2s linear both;animation-composition:add}
            @keyframes turn{from{transform:perspective(400px) rotateY(0deg)}to{transform:perspective(400px) rotateY(60deg)}}
            </style><div id=box></div>"#,
        );
        dom.set_viewport_px(400., 200.);
        dom.update_css_animations(0.);
        let node = dom.get_by_id("box").unwrap();
        assert!(!dom.css_composition_can_composite(node));
        assert!(
            dom.css_animation_frame_targets()
                .iter()
                .any(|target| target.node == node)
        );
        assert!(
            !compositor_followup_paint(&dom)
                .primitives
                .iter()
                .any(|command| matches!(command, Primitive::BeginCssAnimation(_)))
        );

        for frames in [
            "from{opacity:0}to{opacity:1}",
            "from{transform:translateX(0)}to{transform:translateX(20px)}",
        ] {
            let mut dom = crate::dom::Dom::parse_document(&format!(
                r#"<style>
                #box{{width:50px;height:30px;transform:perspective(400px) rotateY(30deg);animation:turn 2s linear both}}
                @keyframes turn{{{frames}}}</style><div id=box></div>"#
            ));
            dom.set_viewport_px(400., 200.);
            dom.update_css_animations(0.);
            assert!(!dom.css_composition_can_composite(dom.get_by_id("box").unwrap()));
            assert!(
                !compositor_followup_paint(&dom)
                    .primitives
                    .iter()
                    .any(|command| matches!(command, Primitive::BeginCssAnimation(_)))
            );
        }

        let mut dom = crate::dom::Dom::parse_document(
            r#"<style>
            #box{width:50px;height:30px;transform:translateX(5px)!important;opacity:.6!important;animation:move 2s linear both}
            @keyframes move{from{transform:translateX(100px);opacity:0}to{transform:translateX(200px);opacity:1}}
            </style><div id=box></div>"#,
        );
        dom.set_viewport_px(400., 200.);
        dom.update_css_animations(1.);
        assert!(
            !compositor_followup_paint(&dom)
                .primitives
                .iter()
                .any(|command| matches!(command, Primitive::BeginCssAnimation(_)))
        );
        assert!(
            (dom.computed_value_resolved(dom.get_by_id("box").unwrap(), "opacity")
                .unwrap()
                .parse::<f32>()
                .unwrap()
                - 0.6)
                .abs()
                < 0.001
        );
    }

    #[test]
    fn compositor_followup_replace_opacity_owns_one_absolute_group_and_restores_the_base() {
        // CSS Color 4 #transparency: the element and all descendants receive
        // opacity once. Dividing by a static layer cannot represent a rise
        // from a low/zero static opacity to a higher animated opacity.
        for base in [0., 0.2, 1.] {
            let mut dom = crate::dom::Dom::parse_document(&format!(
                r#"<style>body{{margin:0}}
                #box{{width:50px;height:30px;opacity:{base};animation:fade 2s linear 1s}}
                @keyframes fade{{from{{opacity:.8}}to{{opacity:1}}}}</style><div id=box></div>"#
            ));
            dom.set_viewport_px(400., 200.);
            dom.update_css_animations(0.);
            let paint = compositor_followup_paint(&dom);
            let scope = compositor_followup_scope(&paint);
            assert!(scope.composition.is_some());
            assert!(scope.owns_opacity());
            assert!((sample_css_animation_opacity(scope, 0.).unwrap() - base).abs() < 0.001);
            assert!((sample_css_animation_opacity(scope, 2.).unwrap() - 0.9).abs() < 0.001);
            assert!((sample_css_animation_opacity(scope, 4.).unwrap() - base).abs() < 0.001);
            assert!(
                css_animation_opacity_backdrop_root(scope, 0., base),
                "an unfinished opacity animation implies will-change"
            );
            assert_eq!(
                css_animation_opacity_backdrop_root(scope, 4., base),
                base < 1.
            );
            let mut scene = chromeless_scene(
                &PagePaint::default(),
                CssSize::new(400., 200.),
                CssPoint::default(),
            );
            scene.append_page_at(&paint, CssPoint::default(), 2.);
            let layers: Vec<_> = scene
                .primitives
                .iter()
                .filter_map(|command| match command {
                    Primitive::PushLayer(layer) => Some(layer.opacity),
                    _ => None,
                })
                .collect();
            assert_eq!(layers.len(), 1, "{layers:?}");
            assert!((layers[0] - 0.9).abs() < 0.001);
            dom.update_css_timeline_for_paint(4.);
            assert!(!dom.css_animation_definitions(dom.get_by_id("box").unwrap())[0].will_change);
            let finished = compositor_followup_paint(&dom);
            if base == 1. {
                assert!(
                    !finished
                        .primitives
                        .iter()
                        .any(|command| matches!(command, Primitive::BeginCssAnimation(_))),
                    "an unfilled finished opacity effect no longer creates a stacking context"
                );
            }
        }
    }

    #[test]
    fn css_animation_wake_follows_the_effect_phases() {
        // Web Animations 1 #animation-effect-phases-and-states: only the
        // active phase changes each frame; a before phase ends at the
        // before-active boundary, and the after phase is constant whatever
        // the fill. reflection.ai's finished `both`-filled hero intro kept
        // trust-desktop presenting identical frames at 60 Hz.
        let animation =
            |delay: f32, count: Option<f32>, fill: &str, running: bool| CssPaintAnimation {
                name: "intro".into(),
                duration_seconds: 4.0,
                delay_seconds: delay,
                iteration_count: count,
                direction: "normal".into(),
                fill_mode: fill.into(),
                timing_function: "ease".into(),
                running,
                start_seconds: 0.0,
                hold_seconds: None,
                opacity: vec![
                    CssAnimationPoint {
                        offset: 0.0,
                        value: CssPoint::new(0.0, 0.0),
                    },
                    CssAnimationPoint {
                        offset: 1.0,
                        value: CssPoint::new(1.0, 0.0),
                    },
                ],
                position: Vec::new(),
                transform: Vec::new(),
                transform_origin: CssPoint::default(),
                transform_origin_z: 0.,
                individual_transform: matrix3d::IDENTITY,
                static_transform: Affine2d::IDENTITY,
                static_opacity: 1.,
            };
        let page = |animations: Vec<CssPaintAnimation>| PagePaint {
            primitives: vec![
                Primitive::BeginCssAnimation(CssAnimationScope {
                    animations,
                    composition: None,
                }),
                Primitive::EndCssAnimation,
            ],
            ..PagePaint::default()
        };
        let both = page(vec![animation(1.2, Some(1.0), "both", true)]);
        assert_eq!(both.css_animation_wake(0.2), Some(1.0), "before phase");
        assert_eq!(
            both.css_animation_wake(1.2),
            Some(0.0),
            "active phase start"
        );
        assert_eq!(both.css_animation_wake(5.19), Some(0.0), "still active");
        assert_eq!(both.css_animation_wake(5.25), None, "after phase, filled");
        assert_eq!(both.css_animation_wake(60.0), None);
        // A paused animation is held at time zero; nothing advances.
        let paused = page(vec![animation(1.2, Some(1.0), "both", false)]);
        assert_eq!(paused.css_animation_wake(2.0), None);
        // `infinite` never leaves the active phase; fractional counts end.
        let infinite = page(vec![animation(0.0, None, "none", true)]);
        assert_eq!(infinite.css_animation_wake(1_000.0), Some(0.0));
        let partial = page(vec![animation(0.0, Some(1.5), "forwards", true)]);
        assert_eq!(partial.css_animation_wake(5.9), Some(0.0));
        assert_eq!(partial.css_animation_wake(6.0), None);
        // Zero iterations never apply.
        assert_eq!(
            page(vec![animation(0.0, Some(0.0), "both", true)]).css_animation_wake(0.0),
            None
        );
        // The earliest demand of several effects wins.
        let mixed = page(vec![
            animation(3.0, Some(1.0), "none", true),
            animation(0.0, Some(1.0), "none", true),
        ]);
        assert_eq!(mixed.css_animation_wake(1.0), Some(0.0));
        assert_eq!(mixed.css_animation_wake(4.5), Some(0.0));
        assert_eq!(mixed.css_animation_wake(7.5), None);
        assert!(PagePaint::default().css_animation_wake(0.0).is_none());
    }

    #[test]
    fn marquee_sampling_obeys_interval_distance_direction_and_pause() {
        let mut scope = MarqueeScope {
            viewport: CssRect::new(0.0, 0.0, 100.0, 20.0),
            content: CssRect::new(0.0, 0.0, 20.0, 20.0),
            behavior: MarqueeBehavior::Scroll,
            direction: MarqueeDirection::Left,
            scroll_interval_seconds: 0.1,
            scroll_distance: 6.0,
            loop_count: None,
            running: true,
            paused_at_seconds: None,
            paused_total_seconds: 0.0,
        };
        assert_eq!(sample_marquee_scope(&scope, 0.0), CssPoint::new(100.0, 0.0));
        assert_eq!(
            sample_marquee_scope(&scope, 0.09),
            CssPoint::new(100.0, 0.0)
        );
        assert_eq!(sample_marquee_scope(&scope, 0.1), CssPoint::new(94.0, 0.0));
        assert_eq!(
            sample_marquee_scope(&scope, 1.9),
            CssPoint::new(-14.0, 0.0),
            "the last stepped sample may still expose at most scrollAmount pixels"
        );
        assert_eq!(
            sample_marquee_scope(&scope, 2.0),
            CssPoint::new(-20.0, 0.0),
            "scroll paints a fully exited terminal frame before repeating"
        );
        assert_eq!(
            sample_marquee_scope(&scope, 2.11),
            CssPoint::new(100.0, 0.0),
            "the next interval starts the following traversal"
        );
        scope.running = false;
        scope.paused_at_seconds = Some(0.2);
        assert_eq!(sample_marquee_scope(&scope, 10.0), CssPoint::new(88.0, 0.0));
        scope.running = true;
        scope.paused_total_seconds = 0.8;
        assert_eq!(
            sample_marquee_scope(&scope, 1.0),
            CssPoint::new(94.0, 0.0),
            "resuming subtracts the accumulated pause"
        );

        scope.loop_count = Some(1);
        scope.paused_total_seconds = 0.0;
        assert_eq!(
            sample_marquee_scope(&scope, 100.0),
            CssPoint::new(-20.0, 0.0),
            "a finite scroll marquee remains at the completed traversal's end"
        );

        scope.behavior = MarqueeBehavior::Slide;
        assert_eq!(
            sample_marquee_scope(&scope, 100.0),
            CssPoint::new(0.0, 0.0),
            "slide leaves the contents flush with the destination edge"
        );

        scope.behavior = MarqueeBehavior::Alternate;
        scope.loop_count = Some(2);
        assert_eq!(
            sample_marquee_scope(&scope, 100.0),
            CssPoint::new(80.0, 0.0),
            "an even number of alternate traversals finishes back at its start"
        );
    }

    #[test]
    fn scene_samples_the_current_nested_scroll_offset_without_relayout() {
        let viewport =
            ViewportMetrics::from_physical(PhysicalSize::new(200, 120), ScaleFactor::default());
        let mut page = PagePaint {
            width: 200.0,
            height: 300.0,
            primitives: vec![
                DisplayCommand::BeginScroll(7),
                DisplayCommand::FillRect {
                    rect: CssRect::new(0.0, 40.0, 20.0, 20.0),
                    color: PaintColor::Accent,
                },
                DisplayCommand::EndScroll,
            ],
            scroll_containers: vec![ScrollContainer {
                node: 7,
                actor: Some(77),
                viewport: CssRect::new(0.0, 0.0, 100.0, 50.0),
                content: CssSize::new(100.0, 300.0),
                offset: CssPoint::new(0.0, 24.0),
                horizontal: false,
                vertical: true,
                ..Default::default()
            }],
            ..PagePaint::default()
        };
        let mut first = desktop_shell(viewport, &snapshot());
        first.append_page(&page, CssPoint::default());
        assert!(first.primitives.iter().any(|command| matches!(
            command,
            DisplayCommand::PushTransform(matrix) if matrix.0[5] == -24.0
        )));

        page.scroll_containers[0].offset.y = 80.0;
        let mut second = desktop_shell(viewport, &snapshot());
        second.append_page(&page, CssPoint::default());
        assert!(second.primitives.iter().any(|command| matches!(
            command,
            DisplayCommand::PushTransform(matrix) if matrix.0[5] == -80.0
        )));
        assert!(!second.primitives.iter().any(|command| matches!(
            command,
            DisplayCommand::BeginScroll(_) | DisplayCommand::EndScroll
        )));
        let retained = Arc::new(page);
        let shared = retained.clone();
        let mut native = desktop_shell(viewport, &snapshot());
        native.append_page_with_scroll_offsets(
            &retained,
            CssPoint::default(),
            0.,
            &HashMap::from([(77, CssPoint::new(0., 100.))]),
        );
        assert_eq!(native.page_scroll_containers[0].offset.y, 100.);
        assert!(Arc::ptr_eq(&retained, &shared));
        assert_eq!(retained.scroll_containers[0].offset.y, 80.);
        assert!(native.primitives.iter().any(|command| matches!(command,
            DisplayCommand::PushTransform(matrix) if matrix.0[5] == -100.)));
    }

    #[test]
    fn raster_damage_quantizes_outward_at_device_scale() {
        let viewport =
            ViewportMetrics::from_physical(PhysicalSize::new(400, 240), ScaleFactor::new(2.0));
        let scene = desktop_shell(viewport, &snapshot());
        let damage = raster_damage(&scene, CssRect::new(10.25, 5.25, 20.1, 10.1)).unwrap();
        assert_eq!((damage.x, damage.y), (20, 10));
        assert_eq!(damage.scene.viewport.physical, PhysicalSize::new(41, 21));
        assert!(matches!(
            damage.scene.primitives.first(),
            Some(DisplayCommand::PushTransform(transform))
                if *transform == Affine2d::translate(-10.0, -5.0)
        ));
    }

    #[test]
    fn image_store_generation_changes_with_replaced_pixels() {
        let store = ImageStore::default();
        let handle = ImageHandle(7);
        assert_eq!(store.generation(), 0);
        for value in [1, 2] {
            store.insert(
                handle,
                ImageResource {
                    svg_source: None,
                    width: 1,
                    height: 1,
                    rgba: Arc::from([value, value, value, 255]),
                    has_alpha: false,
                },
            );
        }
        assert_eq!(store.generation(), 2);
    }

    #[test]
    fn canvas_bitmap_damage_respects_clips_and_matches_full_raster() {
        for scale in [1.0, 1.5, 2.0] {
            let viewport = ViewportMetrics::from_physical(
                PhysicalSize::new(200, 120),
                ScaleFactor::new(scale),
            );
            let mut old = desktop_shell(viewport, &snapshot());
            let visible = ImageHandle::for_canvas();
            let offscreen = ImageHandle::for_canvas();
            let command = |handle| DisplayCommand::Image {
                rect: CssRect::new(0., 0., 100., 100.),
                handle,
                source_rect: None,
                fit: ImageFit::Fill,
                sampling: ImageSampling::Nearest,
                clip: None,
                node: 1,
                link: None,
            };
            old.primitives.extend([
                DisplayCommand::PushTransform(Affine2d::translate(10., 10.)),
                DisplayCommand::PushClip(PaintShape::Rect(CssRect::new(0., 0., 20., 20.))),
                command(visible),
                DisplayCommand::PopClip,
                DisplayCommand::PopTransform,
                DisplayCommand::PushTransform(Affine2d::translate(0., 500.)),
                command(offscreen),
                DisplayCommand::PopTransform,
            ]);
            let canvas = |handle, generation, rgba| {
                CanvasImage::new(
                    handle,
                    generation,
                    ImageResource {
                        svg_source: None,
                        width: 1,
                        height: 1,
                        rgba: Arc::from(rgba),
                        has_alpha: true,
                    },
                )
            };
            old.canvas_images
                .insert(visible, canvas(visible, 1, [255, 0, 0, 255]));
            old.canvas_images
                .insert(offscreen, canvas(offscreen, 1, [255, 0, 0, 255]));
            let mut new = old.clone();
            new.canvas_images
                .insert(visible, canvas(visible, 2, [0, 0, 255, 128]));
            new.canvas_images
                .insert(offscreen, canvas(offscreen, 2, [0, 0, 255, 128]));
            assert_eq!(
                scene_damage(&old, &new),
                SceneDamage::Partial(CssRect::new(8., 8., 24., 24.))
            );
            let mut renderer = vello_cpu::VelloCpuRenderer::new();
            let mut old_pixels = renderer.render_rgba(&old).unwrap();
            let original_pixels = old_pixels.pixels.clone();
            let SceneDamage::Partial(rect) = scene_damage(&old, &new) else {
                unreachable!()
            };
            let crop = raster_damage(&new, rect).unwrap();
            let patch = renderer.render_rgba(&crop.scene).unwrap();
            for y in 0..patch.size.height as usize {
                let from = y * patch.size.width as usize * 4;
                let to =
                    ((y + crop.y as usize) * old_pixels.size.width as usize + crop.x as usize) * 4;
                let len = patch.size.width as usize * 4;
                old_pixels.pixels[to..to + len].copy_from_slice(&patch.pixels[from..from + len]);
            }
            let full_pixels = renderer.render_rgba(&new).unwrap().pixels;
            assert_ne!(
                original_pixels, full_pixels,
                "the canvas update must change pixels"
            );
            assert_eq!(old_pixels.pixels, full_pixels);

            // Removing or first publishing a bitmap under an existing command is
            // also a pixel change, even though the command itself is unchanged.
            let mut missing = new.clone();
            missing.canvas_images.remove(&visible);
            assert_eq!(scene_damage(&missing, &new), SceneDamage::Partial(rect));
            assert_eq!(scene_damage(&new, &missing), SceneDamage::Partial(rect));
            let mut retained = renderer.render_rgba(&new).unwrap();
            let crop = raster_damage(&missing, rect).unwrap();
            let patch = renderer.render_rgba(&crop.scene).unwrap();
            for y in 0..patch.size.height as usize {
                let from = y * patch.size.width as usize * 4;
                let to =
                    ((y + crop.y as usize) * retained.size.width as usize + crop.x as usize) * 4;
                let len = patch.size.width as usize * 4;
                retained.pixels[to..to + len].copy_from_slice(&patch.pixels[from..from + len]);
            }
            assert_eq!(
                retained.pixels,
                renderer.render_rgba(&missing).unwrap().pixels
            );
            let mut only_offscreen = old.clone();
            only_offscreen
                .canvas_images
                .insert(offscreen, canvas(offscreen, 3, [0, 255, 0, 255]));
            assert_eq!(scene_damage(&old, &only_offscreen), SceneDamage::Unchanged);

            // A filter can spread output beyond the replaced element's own box.
            let layer = DisplayCommand::PushLayer(CompositingLayer::new(
                1.0,
                BlendMode::Normal,
                Arc::from([CssFilter::Blur(3.0)]),
            ));
            old.primitives.insert(1, layer.clone());
            old.primitives.push(DisplayCommand::PopLayer);
            new.primitives.insert(1, layer);
            new.primitives.push(DisplayCommand::PopLayer);
            assert_eq!(scene_damage(&old, &new), SceneDamage::Full);
        }
    }

    #[test]
    fn image_replacement_damage_respects_transformed_clips_and_matches_full_raster() {
        let viewport =
            ViewportMetrics::from_physical(PhysicalSize::new(200, 120), ScaleFactor::default());
        let mut scene = desktop_shell(viewport, &snapshot());
        let visible = ImageHandle(1);
        let offscreen = ImageHandle(2);
        let image = |handle| DisplayCommand::Image {
            rect: CssRect::new(0., 0., 100., 100.),
            handle,
            source_rect: None,
            fit: ImageFit::Fill,
            sampling: ImageSampling::Nearest,
            clip: None,
            node: 1,
            link: None,
        };
        scene.primitives.extend([
            DisplayCommand::PushTransform(Affine2d::translate(10., 10.)),
            DisplayCommand::PushClip(PaintShape::Rect(CssRect::new(0., 0., 20., 20.))),
            image(visible),
            DisplayCommand::PopClip,
            DisplayCommand::PopTransform,
            DisplayCommand::PushTransform(Affine2d::translate(0., 500.)),
            image(offscreen),
            DisplayCommand::PopTransform,
        ]);
        assert_eq!(
            scene.visible_image_revisions(),
            HashMap::from([(visible, None)])
        );
        let resource = |rgba| ImageResource {
            svg_source: None,
            width: 1,
            height: 1,
            rgba: Arc::from(rgba),
            has_alpha: true,
        };
        scene
            .image_store
            .insert(visible, resource([255, 0, 0, 255]));
        let revisions = scene.visible_image_revisions();
        assert!(revisions[&visible].is_some());
        let mut renderer = vello_cpu::VelloCpuRenderer::new();
        let mut previous_pixels = renderer.render_rgba(&scene).unwrap();
        scene
            .image_store
            .insert(visible, resource([0, 0, 255, 128]));
        assert_ne!(revisions, scene.visible_image_revisions());
        let damage = scene_damage_with_image_changes(&scene, &scene, &HashSet::from([visible]));
        assert_eq!(damage, SceneDamage::Partial(CssRect::new(8., 8., 24., 24.)));
        let SceneDamage::Partial(rect) = damage else {
            unreachable!()
        };
        let crop = raster_damage(&scene, rect).unwrap();
        let patch = renderer.render_rgba(&crop.scene).unwrap();
        for y in 0..patch.size.height as usize {
            let from = y * patch.size.width as usize * 4;
            let to =
                ((y + crop.y as usize) * previous_pixels.size.width as usize + crop.x as usize) * 4;
            let len = patch.size.width as usize * 4;
            previous_pixels.pixels[to..to + len].copy_from_slice(&patch.pixels[from..from + len]);
        }
        assert_eq!(
            previous_pixels.pixels,
            renderer.render_rgba(&scene).unwrap().pixels
        );
        scene
            .image_store
            .insert(offscreen, resource([0, 255, 0, 255]));
        assert_eq!(
            scene_damage_with_image_changes(&scene, &scene, &HashSet::from([offscreen])),
            SceneDamage::Unchanged
        );
        scene.image_store.remove(visible);
        assert_eq!(
            scene.visible_image_revisions(),
            HashMap::from([(visible, None)])
        );
    }

    #[test]
    fn visible_images_follow_nested_scroll_transforms_and_ancestor_clips() {
        let viewport =
            ViewportMetrics::from_physical(PhysicalSize::new(200, 120), ScaleFactor::default());
        let mut scene = desktop_shell(viewport, &snapshot());
        let image = |handle, y| DisplayCommand::Image {
            rect: CssRect::new(0., y, 20., 20.),
            handle: ImageHandle(handle),
            source_rect: None,
            fit: ImageFit::Fill,
            sampling: ImageSampling::Nearest,
            clip: None,
            node: 1,
            link: None,
        };
        scene.primitives.extend([
            DisplayCommand::PushClip(PaintShape::Rect(CssRect::new(0., 0., 60., 40.))),
            DisplayCommand::PushTransform(Affine2d::translate(0., -100.)),
            image(1, 0.),
            image(2, 100.),
            image(3, 160.), // Inside the viewport, but outside its scrollport.
            DisplayCommand::PopTransform,
            DisplayCommand::PopClip,
            image(4, 80.), // A fixed sibling escapes that scroll transform/clip.
        ]);
        assert_eq!(
            scene
                .visible_image_revisions()
                .into_keys()
                .collect::<HashSet<_>>(),
            HashSet::from([ImageHandle(2), ImageHandle(4)])
        );
    }

    #[test]
    fn browse_mode_has_no_placeholder_chrome_at_any_device_scale() {
        let viewport =
            ViewportMetrics::from_physical(PhysicalSize::new(1600, 1200), ScaleFactor::new(2.0));
        let scene = desktop_shell(viewport, &snapshot());
        assert_eq!(scene.content_viewport, CssRect::new(0.0, 0.0, 800.0, 600.0));
        assert!(scene.controls.is_empty());
    }

    #[test]
    fn command_mode_overlays_the_full_page_viewport() {
        let viewport =
            ViewportMetrics::from_physical(PhysicalSize::new(800, 600), ScaleFactor::default());
        let model = ChromeModel {
            command: Some(EditorVisual::default()),
            ..ChromeModel::default()
        };
        let mut scene = desktop_chrome(viewport, &snapshot(), &model);
        assert_eq!(scene.content_viewport.y, 0.0);
        assert_eq!(scene.content_viewport.height, 600.0);
        paint_desktop_overlay(&mut scene, &snapshot(), &model);
        let input = CommandPanelGeometry::new(viewport.css).input;
        assert_eq!(
            scene.control_at(CssPoint::new(input.x + 100.0, input.y + 20.0)),
            Some(ControlId::Command)
        );
    }

    #[test]
    fn download_prompt_uses_command_height_and_exposes_three_actions() {
        let viewport =
            ViewportMetrics::from_physical(PhysicalSize::new(800, 600), ScaleFactor::default());
        let model = ChromeModel {
            download: Some(DownloadVisual {
                summary: String::from("report.pdf · application/pdf · 4.0 KiB"),
                origin: String::from("https://example.test"),
                selected: 1,
            }),
            ..ChromeModel::default()
        };
        let mut scene = desktop_chrome(viewport, &snapshot(), &model);
        assert_eq!(scene.content_viewport.height, 600.0 - COMMAND_PANEL_HEIGHT);
        paint_desktop_overlay(&mut scene, &snapshot(), &model);
        for control in [
            ControlId::FileSave,
            ControlId::FileOpen,
            ControlId::FileCancel,
        ] {
            assert!(scene.controls.iter().any(|region| region.id == control));
        }
    }

    #[test]
    fn heart_and_clickable_rail_map_to_the_scroll_range() {
        let viewport =
            ViewportMetrics::from_physical(PhysicalSize::new(800, 600), ScaleFactor::default());
        let mut scene = desktop_shell(viewport, &snapshot());
        scene.page_size = CssSize::new(800.0, 1_800.0);
        for active in [false, true] {
            scene.image_store.insert(
                desktop_heart_image_handle(active),
                ImageResource {
                    svg_source: None,
                    width: 30,
                    height: 30,
                    rgba: Arc::from(vec![0; 30 * 30 * 4]),
                    has_alpha: true,
                },
            );
        }
        let model = ChromeModel {
            heart: HeartVisual {
                vertical_visible: true,
                vertical_fraction: Some(0.5),
                ..HeartVisual::default()
            },
            ..ChromeModel::default()
        };
        paint_desktop_overlay(&mut scene, &snapshot(), &model);
        let heart = scene
            .controls
            .iter()
            .find(|control| control.id == ControlId::VerticalHeart)
            .expect("scrollable pages expose the heart thumb");
        assert_eq!(HEART_SIZE, 30.0);
        assert_eq!((heart.rect.width, heart.rect.height), (34.0, 34.0));
        assert_eq!(heart.rect.y + heart.rect.height / 2.0, 300.0);
        assert!(scene.primitives.iter().any(|primitive| matches!(
            primitive,
            Primitive::Image { handle, rect, .. }
                if *handle == desktop_heart_image_handle(false)
                    && rect.width == 30.0
                    && rect.height == 30.0
        )));
        let active_model = ChromeModel {
            heart: HeartVisual {
                vertical_visible: true,
                vertical_fraction: Some(0.5),
                energy: 1.0,
                ..HeartVisual::default()
            },
            ..ChromeModel::default()
        };
        paint_desktop_overlay(&mut scene, &snapshot(), &active_model);
        assert!(scene.primitives.iter().any(|primitive| matches!(
            primitive,
            Primitive::Image { handle, rect, .. }
                if *handle == desktop_heart_image_handle(true)
                    && (rect.width - 32.4).abs() < 0.01
                    && (rect.height - 32.4).abs() < 0.01
        )));
        assert_eq!(
            scene.control_at(CssPoint::new(783.0, 100.0)),
            Some(ControlId::VerticalRail)
        );
        assert_eq!(
            scene.control_at(CssPoint::new(770.0, 100.0)),
            None,
            "the invisible rail must not mask edge-aligned page controls"
        );
        assert_eq!(
            scene.control_at(CssPoint::new(788.0, 300.0)),
            Some(ControlId::VerticalHeart),
            "the jewel must win hit testing over its rail"
        );
        assert_eq!(scrollbar_fraction(600.0, 1_800.0, 600.0), Some(0.5));
        assert_eq!(scrollbar_position(0.5, 1_800.0, 600.0), 600.0);
        assert_eq!(scrollbar_track_fraction(300.0, 17.0, 583.0), 0.5);
        assert_eq!(scrollbar_track_fraction(-20.0, 17.0, 583.0), 0.0);
        assert_eq!(scrollbar_track_fraction(900.0, 17.0, 583.0), 1.0);
        assert!(
            !scene
                .controls
                .iter()
                .any(|control| control.id == ControlId::HorizontalHeart),
            "a fitting page must not grow a horizontal scrollbar"
        );
    }

    #[test]
    fn genuine_horizontal_overflow_gets_a_clickable_rail_and_heart() {
        let viewport =
            ViewportMetrics::from_physical(PhysicalSize::new(800, 600), ScaleFactor::default());
        let mut scene = desktop_shell(viewport, &snapshot());
        scene.page_size = CssSize::new(1_600.0, 1_800.0);
        let model = ChromeModel {
            heart: HeartVisual {
                vertical_visible: true,
                vertical_fraction: Some(0.5),
                horizontal_fraction: Some(0.5),
                ..HeartVisual::default()
            },
            ..ChromeModel::default()
        };
        paint_desktop_overlay(&mut scene, &snapshot(), &model);
        assert_eq!(
            scene.control_at(CssPoint::new(100.0, 583.0)),
            Some(ControlId::HorizontalRail)
        );
        assert_eq!(scene.control_at(CssPoint::new(100.0, 570.0)), None);
        assert!(
            scene
                .controls
                .iter()
                .any(|control| control.id == ControlId::HorizontalHeart)
        );
    }

    #[test]
    fn vertical_heart_reflects_the_principal_scrollports_signed_offset() {
        let viewport =
            ViewportMetrics::from_physical(PhysicalSize::new(800, 600), ScaleFactor::default());
        let mut scene = desktop_shell(viewport, &snapshot());
        let page = PagePaint {
            width: 800.0,
            height: 1_200.0,
            user_scroll_size: Some(CssSize::new(800.0, 600.0)),
            scroll_containers: vec![ScrollContainer {
                node: 7,
                actor: Some(77),
                viewport: CssRect::new(0.0, 40.0, 800.0, 560.0),
                content: CssSize::new(800.0, 1_560.0),
                reverse: [false, true],
                vertical: true,
                principal: true,
                ..ScrollContainer::default()
            }],
            ..PagePaint::default()
        };
        scene.append_page_with_scroll_offsets(
            &page,
            CssPoint::new(0.0, 40.0),
            0.0,
            &HashMap::from([(77, CssPoint::new(0.0, -750.0))]),
        );
        assert_eq!(scene.page_size.height, 600.0);
        assert_eq!(scene.vertical_heart_fraction(40.0), Some(0.25));
        paint_desktop_overlay(&mut scene, &snapshot(), &ChromeModel::default());
        let (start, end) = vertical_heart_track(scene.content_viewport, false);
        assert_eq!(
            scene.control_at(CssPoint::new(783.0, start + (end - start) / 4.0)),
            Some(ControlId::VerticalHeart)
        );
        assert_eq!(
            scene.control_at(CssPoint::new(783.0, (start + end) / 2.0)),
            Some(ControlId::VerticalRail)
        );
    }

    #[test]
    fn path_clip_hit_testing_closes_curved_subpaths_and_checks_the_actual_outline() {
        let point = CssPoint::new;
        let shape = PaintShape::Path(vec![
            PathElement::MoveTo(point(0., 0.)),
            PathElement::QuadTo(point(50., 100.), point(100., 0.)),
            PathElement::MoveTo(point(200., 0.)),
            PathElement::CurveTo(point(200., 100.), point(300., 100.), point(300., 0.)),
        ]);
        assert!(shape_contains(&shape, point(50., 49.99)));
        assert!(!shape_contains(&shape, point(50., 50.01)));
        assert!(!shape_contains(&shape, point(1., 25.)));
        assert!(!shape_contains(&shape, point(150., 1.)));
        assert!(shape_contains(&shape, point(250., 74.99)));
        assert!(!shape_contains(&shape, point(250., 75.01)));
    }

    #[test]
    fn polygon_clip_hit_testing_uses_winding_instead_of_bounding_rectangles() {
        let points = [
            (0., 0.),
            (40., 0.),
            (40., 40.),
            (0., 40.),
            (0., 0.),
            (10., 10.),
            (30., 10.),
            (30., 30.),
            (10., 30.),
            (10., 10.),
            (0., 0.),
        ]
        .map(|(x, y)| CssPoint::new(x, y))
        .to_vec();
        let evenodd = PaintShape::Polygon {
            points: points.clone(),
            evenodd: true,
        };
        let nonzero = PaintShape::Polygon {
            points,
            evenodd: false,
        };
        assert!(
            !shape_contains(&evenodd, CssPoint::new(20., 20.)),
            "same-orientation inner ring creates an evenodd hole"
        );
        assert!(shape_contains(&nonzero, CssPoint::new(20., 20.)));
        assert!(shape_contains(&evenodd, CssPoint::new(5., 20.)));
        assert!(!shape_contains(&nonzero, CssPoint::new(50., 20.)));
        let triangle = PaintShape::Polygon {
            points: vec![
                CssPoint::new(0., 0.),
                CssPoint::new(40., 0.),
                CssPoint::new(0., 40.),
            ],
            evenodd: false,
        };
        assert!(
            !shape_contains(&triangle, CssPoint::new(30., 30.)),
            "inside bounds, outside triangle"
        );
        assert!(
            shape_contains(&triangle, CssPoint::new(20., 20.)),
            "closing edge belongs to clip"
        );
    }

    #[test]
    fn transform_bounds_match_four_corners_across_scroll_zoom_and_rotation() {
        for rect in [
            CssRect::new(-2.5, 0.75, 1.1, 8.2),
            CssRect::new(125., 1., 0., 0.),
            CssRect::new(10., 30., -7., -15.),
            CssRect::new(16777216., 1., 1., 0.25),
        ] {
            for matrix in [
                Affine2d::translate(0.5, -40.25),
                Affine2d::scale(-1.5, 2.),
                Affine2d::scale(0., 1.),
                Affine2d([0., 1., -1., 0., 30., 0.]),
                Affine2d([1., -0.1, 0.2, 1., 0.5, 3.]),
            ] {
                let corners = [rect.x, rect.x + rect.width].into_iter().flat_map(|x| {
                    [rect.y, rect.y + rect.height].map(|y| matrix.map_point(CssPoint::new(x, y)))
                });
                assert_eq!(
                    transformed_bounds(rect, matrix),
                    css_point_bounds(corners).unwrap()
                );
            }
        }
    }

    #[test]
    fn point_queries_keep_defining_clips_and_topmost_fragment_per_node() {
        let region = |node| {
            DisplayCommand::HitRegion(HitRegion {
                rect: CssRect::new(0., 0., 100., 30.),
                geometry: None,
                node,
                scroll_target: None,
                actor: Some(node),
                link: None,
                cursor: None,
            })
        };
        let mut scene = chromeless_scene(
            &PagePaint::default(),
            CssSize::new(200., 50.),
            CssPoint::default(),
        );
        scene.primitives = vec![
            region(7),
            region(8),
            DisplayCommand::PushTransform(Affine2d::translate(30., 0.)),
            DisplayCommand::PushClip(PaintShape::Rect(CssRect::new(0., 0., 10., 20.))),
            DisplayCommand::PopTransform,
            DisplayCommand::PushTransform(Affine2d::translate(12., 0.)),
            region(7),
            DisplayCommand::PushTransform(Affine2d::scale(0., 1.)),
            region(9),
            DisplayCommand::PopTransform,
            DisplayCommand::PopTransform,
            DisplayCommand::PopClip,
        ];
        let point = CssPoint::new(33., 3.);
        let hits = scene.page_element_hits_at(point);
        assert_eq!(hits.iter().map(|hit| hit.node).collect::<Vec<_>>(), [7, 8]);
        assert_eq!(hits[0].rect.x, 12.);
        assert_eq!(scene.page_hit_at(point).unwrap(), hits[0]);
        let outside = CssPoint::new(15., 3.);
        let hits = scene.page_element_hits_at(outside);
        assert_eq!(hits.iter().map(|hit| hit.node).collect::<Vec<_>>(), [8, 7]);
        assert_eq!(hits[1].rect.x, 0.);
        assert_eq!(scene.page_hit_at(outside).unwrap(), hits[0]);
    }

    #[test]
    fn text_hits_keep_run_clips_and_selectability_separate_from_geometry() {
        let mut scene = headless::scene_for_html(
            "<body style='margin:0'>example</body>",
            &url::Url::parse("https://example.org/").unwrap(),
            CssSize::new(300., 100.),
        );
        let mut glyph = scene.primitives.iter().find(|cmd| matches!(cmd, DisplayCommand::GlyphRun{ selection,.. } if selection.selectable())).unwrap().clone();
        let DisplayCommand::GlyphRun { origin, .. } = &mut glyph else {
            unreachable!()
        };
        *origin = CssPoint::default();
        let point = CssPoint::new(33., 3.);
        scene.primitives = vec![
            DisplayCommand::PushTransform(Affine2d::translate(30., 0.)),
            glyph.clone(),
            DisplayCommand::PushClip(PaintShape::Rect(CssRect::new(4., 0., 10., 10.))),
            glyph.clone(),
            DisplayCommand::PopClip,
            DisplayCommand::PushTransform(Affine2d::scale(0., 1.)),
            glyph.clone(),
            DisplayCommand::PopTransform,
            DisplayCommand::PopTransform,
        ];
        assert!(scene.selectable_text_at(point));
        assert_eq!(scene.text_position_at(point).unwrap().command, 1);
        assert_eq!(
            scene
                .text_position_at(CssPoint::new(36., 3.))
                .unwrap()
                .command,
            3
        );
        let DisplayCommand::GlyphRun { clip, .. } = &mut scene.primitives[1] else {
            unreachable!()
        };
        *clip = Some(CssRect::new(10., 0., 12., 18.));
        assert!(!scene.selectable_text_at(point));
        let DisplayCommand::GlyphRun { selection, .. } = &mut glyph else {
            unreachable!()
        };
        selection.sources = None;
        scene.primitives[1] = glyph;
        assert!(!scene.selectable_text_at(point));
        assert!(scene.selectable_text_at(CssPoint::new(36., 3.)));
    }

    #[test]
    fn batched_find_keeps_match_order_and_transformed_cluster_rectangles() {
        let mut scene = headless::scene_for_html(
            "<div>alpha beta</div><div style='transform:translate(10px,20px)'>alpha beta</div>",
            &url::Url::parse("https://example.org/").unwrap(),
            CssSize::new(320., 180.),
        );
        let matches = scene.find_text("alpha");
        assert_eq!(matches.len(), 2);
        let reversed = TextSelection {
            anchor: matches[1].focus,
            focus: matches[0].anchor,
        };
        let items = [
            (matches[1], PaintColor::Foreground),
            (matches[0], PaintColor::Rgba(255, 0, 0, 128)),
            (reversed, PaintColor::Rgba(0, 0, 255, 127)),
        ];
        let mut expected = scene.primitives.clone();
        for (range, color) in items {
            for rect in scene.selection_rects(range) {
                expected.push(DisplayCommand::FillRect { rect, color });
            }
        }
        assert!(expected.len() > scene.primitives.len());
        scene.append_text_highlights(items);
        scene.append_text_highlights([]);
        assert_eq!(scene.primitives, expected);
    }

    #[test]
    fn semantic_hit_testing_obeys_page_transforms_and_clips() {
        let viewport =
            ViewportMetrics::from_physical(PhysicalSize::new(800, 600), ScaleFactor::default());
        let mut scene = desktop_shell(viewport, &snapshot());
        let mut page = PagePaint {
            width: 800.0,
            height: 1000.0,
            ..PagePaint::default()
        };
        page.primitives
            .push(DisplayCommand::PushClip(PaintShape::Rect(CssRect::new(
                0.0, 0.0, 50.0, 50.0,
            ))));
        page.primitives
            .push(DisplayCommand::PushTransform(Affine2d::translate(
                20.0, 10.0,
            )));
        page.primitives.push(DisplayCommand::HitRegion(HitRegion {
            geometry: None,
            rect: CssRect::new(0.0, 0.0, 100.0, 20.0),
            node: 7,
            scroll_target: None,
            actor: Some(42),
            link: None,
            cursor: None,
        }));
        page.primitives.push(DisplayCommand::PopTransform);
        page.primitives.push(DisplayCommand::PopClip);
        scene.append_page(&page, CssPoint::default());

        let hit = scene
            .page_hit_at(CssPoint::new(25.0, scene.content_viewport.y + 15.0))
            .expect("transformed region should be interactive");
        assert_eq!((hit.node, hit.actor), (7, Some(42)));
        assert!(
            scene
                .page_hit_at(CssPoint::new(60.0, scene.content_viewport.y + 15.0))
                .is_none(),
            "the active page clip must constrain hit testing"
        );
    }

    #[test]
    fn ordered_focus_hits_include_non_pointer_targets_and_deduplicate_fragments() {
        let viewport =
            ViewportMetrics::from_physical(PhysicalSize::new(800, 600), ScaleFactor::default());
        let mut scene = desktop_shell(viewport, &snapshot());
        let mut page = PagePaint::default();
        for (node, y) in [(7, 2000.0), (8, 0.0), (7, 2010.0), (9, 10.0)] {
            page.primitives.push(DisplayCommand::HitRegion(HitRegion {
                geometry: None,
                rect: CssRect::new(10.0, y, 40.0, 30.0),
                node,
                scroll_target: None,
                actor: None,
                link: None,
                cursor: None,
            }));
        }
        scene.append_page(&page, CssPoint::default());
        let hits = scene.ordered_focus_hits(&[9, 7, 8]);
        assert_eq!(
            hits.iter().map(|hit| hit.node).collect::<Vec<_>>(),
            [9, 7, 8]
        );
        assert_eq!(hits[1].rect.y, 2000.0 + scene.content_viewport.y);
    }

    #[test]
    fn decorative_hit_region_does_not_mask_the_button_beneath_it() {
        let viewport =
            ViewportMetrics::from_physical(PhysicalSize::new(800, 600), ScaleFactor::default());
        let mut scene = desktop_shell(viewport, &snapshot());
        let mut page = PagePaint::default();
        let rect = CssRect::new(10.0, 10.0, 40.0, 30.0);
        page.primitives.push(DisplayCommand::HitRegion(HitRegion {
            geometry: None,
            rect,
            node: 7,
            scroll_target: None,
            actor: Some(42),
            link: None,
            cursor: None,
        }));
        // A later-painted anonymous glyph/SVG box has geometry but no semantic
        // identity. The button remains the pointer target through that paint.
        page.primitives.push(DisplayCommand::HitRegion(HitRegion {
            geometry: None,
            rect,
            node: crate::layout2::NO_NODE,
            scroll_target: None,
            actor: None,
            link: None,
            cursor: None,
        }));
        scene.append_page(&page, CssPoint::default());

        let point = CssPoint::new(20.0, scene.content_viewport.y + 20.0);
        let hit = scene
            .page_hit_at(point)
            .expect("button should remain hittable");
        assert_eq!((hit.node, hit.actor), (7, Some(42)));
    }

    #[test]
    fn selection_retains_logical_text_at_parley_cluster_boundaries() {
        let viewport =
            ViewportMetrics::from_physical(PhysicalSize::new(800, 600), ScaleFactor::default());
        let mut scene = desktop_shell(viewport, &snapshot());
        let shaped = crate::text::shape("a👨‍👩‍👧‍👦b", &crate::text::TextStyle::default());
        let family = shaped
            .clusters
            .iter()
            .find(|cluster| cluster.text_range.start == 1)
            .expect("emoji family should have a shaped cluster")
            .text_range
            .clone();
        let mut page = PagePaint::default();
        page.primitives.push(DisplayCommand::GlyphRun {
            origin: CssPoint::new(0.0, 0.0),
            shaped,
            color: PaintColor::Foreground,
            decoration: TextDecorationPaint {
                color: PaintColor::Foreground,
                style: DecorationStyle::Solid,
                thickness: None,
                underline_offset: None,
            },
            shadows: Vec::new(),
            clip: None,
            node: 1,
            link: None,
            selection: Default::default(),
        });
        scene.append_page(&page, CssPoint::default());
        let command = scene
            .primitives
            .iter()
            .position(|primitive| matches!(primitive, DisplayCommand::GlyphRun { shaped, .. } if shaped.text.starts_with('a')))
            .unwrap();
        let selection = TextSelection {
            anchor: TextPosition {
                command,
                byte: family.start,
            },
            focus: TextPosition {
                command,
                byte: family.end,
            },
        };
        assert_eq!(scene.selected_text(selection), "👨‍👩‍👧‍👦");
        assert!(!scene.selection_rects(selection).is_empty());
    }

    #[test]
    fn selection_in_empty_display_list_returns_empty_text() {
        let viewport =
            ViewportMetrics::from_physical(PhysicalSize::new(800, 600), ScaleFactor::default());
        let mut scene = desktop_shell(viewport, &snapshot());
        scene.primitives.clear();
        let position = TextPosition {
            command: 0,
            byte: 0,
        };
        let selection = TextSelection {
            anchor: position,
            focus: position,
        };
        assert!(scene.selected_text(selection).is_empty());
    }

    #[test]
    fn svg_source_memory_is_bounded_and_released_with_image_entries() {
        let store = ImageStore::default();
        let handle = ImageHandle::for_source("test:svg-cache");
        let mut image = crate::img::decode_graphical(
            br#"<svg xmlns="http://www.w3.org/2000/svg" width="1" height="1"/>"#,
        )
        .unwrap();
        let source_bytes = image.svg_source.as_ref().unwrap().len();
        store.insert(handle, image.clone());
        assert_eq!(store.0.read().unwrap().svg_source_bytes, source_bytes);
        assert_eq!(store.desktop_page_image_bytes(), 4);
        store.insert(handle, image.clone());
        assert_eq!(store.0.read().unwrap().svg_source_bytes, source_bytes);
        store.remove(handle);
        assert_eq!(store.0.read().unwrap().svg_source_bytes, 0);
        // A shared source is conservatively charged for each stored entry.
        image.svg_source = Some(Arc::from(vec![0; 1024 * 1024]));
        for n in 0..257 {
            store.insert(ImageHandle(n), image.clone());
        }
        let retained = store.0.read().unwrap();
        assert!(retained.bytes + retained.svg_source_bytes <= MAX_IMAGE_RESOURCE_BYTES);
        assert!(retained.entries.len() < 257);
        drop(retained);
        store.clear();
        assert_eq!(store.0.read().unwrap().svg_source_bytes, 0);
    }

    #[test]
    fn command_image_cache_bytes_follow_pixels_and_exclude_chrome() {
        let store = ImageStore::default();
        let image = |width, height| ImageResource {
            svg_source: None,
            width,
            height,
            rgba: vec![0; width as usize * height as usize * 4].into(),
            has_alpha: true,
        };
        assert_eq!(store.desktop_page_image_bytes(), 0);
        for active in [false, true] {
            store.insert(desktop_heart_image_handle(active), image(30, 30));
        }
        assert_eq!(store.desktop_page_image_bytes(), 0);
        store.insert(ImageHandle(1), image(16, 8));
        store.insert(ImageHandle(2), image(8, 8));
        let generation = store.generation();
        let order = store.0.read().unwrap().lru_order();
        assert_eq!(store.desktop_page_image_bytes(), 768);
        assert_eq!(store.generation(), generation);
        assert_eq!(store.0.read().unwrap().lru_order(), order);

        // Animation/redecoding replaces the current cached pixels under the
        // same handle; an old retained frame is no longer charged here.
        store.insert(ImageHandle(1), image(16, 16));
        assert_eq!(store.desktop_page_image_bytes(), 1_280);
        store.remove(ImageHandle(2));
        assert_eq!(store.desktop_page_image_bytes(), 1_024);
        store.remove(desktop_heart_image_handle(true));
        assert_eq!(store.desktop_page_image_bytes(), 1_024);
        store.clear();
        assert_eq!(store.desktop_page_image_bytes(), 0);
    }

    #[test]
    fn image_store_is_bounded_and_evicts_least_recently_used_resources() {
        let store = ImageStore::default();
        for index in 0..MAX_IMAGE_RESOURCES {
            store.insert(
                ImageHandle(index as u64),
                ImageResource {
                    svg_source: None,
                    width: 1,
                    height: 1,
                    rgba: Arc::from([index as u8, 0, 0, 255]),
                    has_alpha: false,
                },
            );
        }
        assert_eq!(store.desktop_page_image_bytes(), MAX_IMAGE_RESOURCES * 4);
        assert!(store.get(ImageHandle(0)).is_some(), "get touches the LRU");
        store.insert(
            ImageHandle(MAX_IMAGE_RESOURCES as u64),
            ImageResource {
                svg_source: None,
                width: 2,
                height: 1,
                rgba: Arc::from([0, 0, 0, 255, 0, 0, 0, 255]),
                has_alpha: false,
            },
        );
        assert_eq!(store.len(), MAX_IMAGE_RESOURCES);
        assert!(store.contains(ImageHandle(0)));
        assert!(!store.contains(ImageHandle(1)));
        assert!(store.contains(ImageHandle(MAX_IMAGE_RESOURCES as u64)));
        assert_eq!(
            store.desktop_page_image_bytes(),
            MAX_IMAGE_RESOURCES * 4 + 4
        );
    }

    #[test]
    fn image_store_lru_tracks_replacement_removal_and_reuse() {
        let store = ImageStore::default();
        let image = |value| ImageResource {
            svg_source: Some(Arc::from([value; 3])),
            width: 1,
            height: 1,
            rgba: Arc::from([value, 0, 0, 255]),
            has_alpha: false,
        };
        let order = || store.0.read().unwrap().lru_order();
        for id in 1..=4 {
            store.insert(ImageHandle(id), image(id as u8));
        }
        assert_eq!(
            order(),
            vec![
                ImageHandle(1),
                ImageHandle(2),
                ImageHandle(3),
                ImageHandle(4)
            ]
        );
        assert!(store.get(ImageHandle(2)).is_some());
        assert_eq!(
            order(),
            vec![
                ImageHandle(1),
                ImageHandle(3),
                ImageHandle(4),
                ImageHandle(2)
            ]
        );
        // Touching the tail or an absent handle does not disturb the list.
        assert!(store.get(ImageHandle(2)).is_some());
        assert!(store.get(ImageHandle(99)).is_none());
        assert_eq!(
            order(),
            vec![
                ImageHandle(1),
                ImageHandle(3),
                ImageHandle(4),
                ImageHandle(2)
            ]
        );
        let revision = store.revision(ImageHandle(3));
        store.insert(ImageHandle(3), image(33));
        assert_ne!(store.revision(ImageHandle(3)), revision);
        assert_eq!(
            order(),
            vec![
                ImageHandle(1),
                ImageHandle(4),
                ImageHandle(2),
                ImageHandle(3)
            ]
        );
        assert_eq!(store.remove(ImageHandle(1)).unwrap().rgba[0], 1); // head
        assert_eq!(store.remove(ImageHandle(2)).unwrap().rgba[0], 2); // middle
        assert_eq!(store.remove(ImageHandle(3)).unwrap().rgba[0], 33); // tail
        assert_eq!(order(), vec![ImageHandle(4)]);
        assert!(store.remove(ImageHandle(99)).is_none());
        {
            let state = store.0.read().unwrap();
            assert_eq!((state.bytes, state.svg_source_bytes), (4, 3));
        }
        assert!(store.remove(ImageHandle(4)).is_some()); // only entry
        assert!(order().is_empty());
        store.insert(ImageHandle(5), image(5));
        store.clear();
        assert!(order().is_empty());
        store.insert(ImageHandle(6), image(6));
        assert_eq!(order(), vec![ImageHandle(6)]);
    }

    #[test]
    fn replacing_pixels_under_a_stable_image_handle_advances_its_revision() {
        let store = ImageStore::default();
        let handle = ImageHandle(42);
        let image = |red| ImageResource {
            svg_source: None,
            width: 1,
            height: 1,
            rgba: Arc::from([red, 0, 0, 255]),
            has_alpha: false,
        };
        store.insert(handle, image(10));
        let first = store.revision(handle).unwrap();
        assert!(store.get(handle).is_some());
        assert_eq!(
            store.revision(handle),
            Some(first),
            "an LRU touch is not a mutation"
        );
        store.insert(handle, image(20));
        assert_ne!(store.revision(handle), Some(first));
        assert_eq!(store.remove(handle).unwrap().rgba[0], 20);
        assert_eq!(store.revision(handle), None);
    }
}
