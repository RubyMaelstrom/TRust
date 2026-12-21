//! Geometry behind the SVG 2 `SVGGraphicsElement`, `SVGGeometryElement` and
//! `SVGTextContentElement` DOM interfaces.
//!
//! TRust paints inline SVG by serializing it for usvg (`Dom::svg_image_data`).
//! These queries reuse that geometry engine instead of keeping a second one:
//! each builds a small *geometry document* holding a copy of the queried
//! subtree, parses it with usvg using the inline SVG's font environment, and
//! reads the converted shapes, paths and laid-out text back. The copy keeps
//! what determines geometry (attributes, cascaded declarations, the inherited
//! context of every SVG ancestor, the nearest viewport's size and the resources
//! the subtree references) and drops what must not affect the answer:
//!
//! - SVG 2 coords.html#BoundingBoxes: a bounding box is computed in the
//!   element's user space ("using the element's user coordinate system"), so
//!   the element's own `transform` is not applied. The opacity, visibility,
//!   fill and dash properties have no effect on it, and an element that is not
//!   in the rendering tree (display:none, inside `<defs>`, not in the document)
//!   "still has a bounding box ... as if the element were rendered".
//! - SVG 2 types.html#__svg__SVGGeometryElement__isPointInFill and
//!   #__svg__SVGGeometryElement__isPointInStroke: the result is "independent of
//!   any visual CSS property but" `fill-rule` respectively the stroke geometry
//!   properties, so the copy paints both fill and stroke.
//! - SVG 2 text.html#__svg__SVGTextContentElement__getSubStringLength: lengths
//!   are sums of typographic character advances, without `x`/`y`/`dx`/`dy`
//!   positioning, so the copy drops those attributes.
//! - #__svg__SVGTextContentElement__getExtentOfChar uses usvg's retained
//!   shaping-cluster source ranges and positioned full glyph cells. Its copy
//!   keeps positioning and rotation, and removes transforms outside the
//!   queried element's user coordinate system.
//!
//! Text content children (`tspan`, `textPath`) are only laid out inside their
//! `text` element. Their queries copy the whole `text` with every other
//! character hidden: usvg excludes `visibility: hidden` clusters from the text
//! bounding box and layout output while keeping the layout of the rest.

mod hit;
mod transforms;
pub(super) use transforms::ReferenceBoxes;

use std::borrow::Cow;
use std::collections::HashSet;

use html5ever::ns;
use resvg::usvg;
use vello_cpu::kurbo::{
    self, Affine, BezPath, ParamCurve, ParamCurveArclen, PathEl, Point, Rect, Shape,
};

use super::{
    Dom, NodeData, NodeId, SVG_PRESENTATION_PROPERTIES, SvgImageRefs, escape_attr, escape_text,
};

const SVG_NS: &str = "http://www.w3.org/2000/svg";
/// The id of the group that holds the copied subtree in a geometry document.
const TARGET_ID: &str = "trust-svg-geometry-target";
/// Referenced resources copied into one geometry document, bounding the work a
/// reference chain can cause.
const MAX_RESOURCES: usize = 64;
const MAX_RESOURCE_BYTES: usize = 4 << 20;
/// Accuracy (user units) of arc-length measurement along curves.
const ARC_LENGTH_ACCURACY: f64 = 1e-6;

/// A subpixel dash interval can generate an unbounded stroke outline,
/// including for a short path when the author length is very large.
/// Stay within the software rasterizer's expansion limit and use a
/// continuous stroke for both the calibrated image and its hit geometry.
fn bounded_dashes(length: f64, pattern: &[f64]) -> bool {
    const MAX_DASHES: f64 = 1_000_000.;
    let period = pattern.iter().sum::<f64>();
    period > 0.
        && period.is_finite()
        && length * (pattern.len() as f64 * 0.5) <= period * MAX_DASHES
}

/// Inherited properties that can change an element's geometry, stroke shape
/// or text layout (SVG 2 property index and CSS Fonts/Text/Writing Modes). The
/// SVG ancestors of a copied subtree contribute these, as presentation
/// attributes or cascaded declarations, through one wrapper group each.
const INHERITED_GEOMETRY_PROPERTIES: &[&str] = &[
    "text-transform",
    "font",
    "font-family",
    "font-size",
    "font-size-adjust",
    "font-stretch",
    "font-style",
    "font-variant",
    "font-variant-caps",
    "font-variant-east-asian",
    "font-variant-ligatures",
    "font-variant-numeric",
    "font-weight",
    "font-kerning",
    "font-feature-settings",
    "font-variation-settings",
    "font-optical-sizing",
    "letter-spacing",
    "word-spacing",
    "text-anchor",
    "direction",
    "writing-mode",
    "text-orientation",
    "glyph-orientation-vertical",
    "white-space",
    "white-space-collapse",
    "dominant-baseline",
    "text-rendering",
    "fill",
    "fill-rule",
    "stroke",
    "stroke-width",
    "stroke-linecap",
    "stroke-linejoin",
    "stroke-miterlimit",
    "stroke-dasharray",
    "stroke-dashoffset",
    "paint-order",
    "clip-rule",
    "marker",
    "marker-start",
    "marker-mid",
    "marker-end",
];

/// SVG 2 styling.html#PresentationAttributes and geometry.html#Sizing.
/// SVG viewport dimensions have their own sizing rules. In particular,
/// the width and height attributes on a use are viewport overrides.
pub(super) fn geometry_properties(tag: &str) -> &'static [&'static str] {
    match tag {
        "rect" => &["x", "y", "width", "height", "rx", "ry"],
        "circle" => &["cx", "cy", "r"],
        "ellipse" => &["cx", "cy", "rx", "ry"],
        "image" | "foreignObject" => &["x", "y", "width", "height"],
        "use" | "symbol" | "svg" => &["x", "y"],
        _ => &[],
    }
}

/// SVG 2 types.html#presentation-attribute-css-value adds <number>
/// with the property's range. Avoid a full CSS parse for the ordinary
/// presentation attribute consisting of a single number in user units.
pub(super) fn geometry_hint<'a>(name: &str, text: &'a str) -> Option<Cow<'a, str>> {
    let value = text.trim_ascii();
    if value.is_empty() {
        return None;
    }
    let nonnegative = matches!(name, "r" | "rx" | "ry");
    // CSS comments can surround a number but cannot join separate tokens.
    {
        let mut p = cssparser::Parser::new(value);
        if let Ok(n) = p.expect_number()
            && n.is_finite()
            && p.is_exhausted()
        {
            return (!nonnegative || n >= 0.).then(|| Cow::Owned(format!("{n}px")));
        }
    }
    if !super::cssom::supports(name, value) {
        return None;
    }
    let (_, parsed, false) = super::parse_decl(&format!("{name}:{value}"))? else {
        return None;
    };
    Some(Cow::Owned(parsed))
}

/// Single-length attributes of the copied elements that may hold CSS units
/// usvg does not resolve (see `Dom::usvg_length`).
pub(super) const GEOMETRY_LENGTH_ATTRIBUTES: &[&str] = &[
    "x",
    "y",
    "width",
    "height",
    "cx",
    "cy",
    "r",
    "rx",
    "ry",
    "x1",
    "y1",
    "x2",
    "y2",
    "fx",
    "fy",
    "fr",
    "refX",
    "refY",
    "markerWidth",
    "markerHeight",
    "startOffset",
    "textLength",
    "stroke-width",
    "stroke-dashoffset",
    "letter-spacing",
    "word-spacing",
];

/// CSS properties an outermost `<svg>` inherits from its HTML ancestors that
/// affect text layout. Paint inheritance is `Dom::svg_inherited_paint_style`.
const HTML_INHERITED_TEXT_PROPERTIES: &[&str] = &[
    "text-transform",
    "font-family",
    "font-size",
    "font-stretch",
    "font-style",
    "font-variant",
    "font-weight",
    "letter-spacing",
    "word-spacing",
    "direction",
    "writing-mode",
    "white-space",
];

/// The `SVGBoundingBoxOptions` dictionary (SVG 2 types.html#SVGBoundingBoxOptions).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct BoundingBoxOptions {
    pub(crate) fill: bool,
    pub(crate) stroke: bool,
    pub(crate) markers: bool,
    pub(crate) clipped: bool,
}

impl BoundingBoxOptions {
    /// The dictionary defaults: the object bounding box.
    pub(crate) const OBJECT: Self = Self {
        fill: true,
        stroke: false,
        markers: false,
        clipped: false,
    };
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Purpose {
    BoundingBox(BoundingBoxOptions),
    Path,
    Text,
    TextCells,
    // One paint-order tree for all the interaction areas in a viewport.
    Hit,
}

impl Purpose {
    fn markers(self) -> bool {
        matches!(self, Self::BoundingBox(options) if options.markers)
    }

    fn clipped(self) -> bool {
        self == Self::Hit || matches!(self, Self::BoundingBox(options) if options.clipped)
    }
}

#[derive(Clone, Copy)]
pub(super) enum Axis {
    X,
    Y,
    Other,
}

/// The equivalent path of a geometry element with the properties its hit
/// tests use, in the element's user space.
pub(crate) struct GeometryPath {
    path: BezPath,
    even_odd: bool,
    stroke: Option<kurbo::Stroke>,
    /// Map user coordinates into the coordinate system of the pen.
    /// This is the identity unless a vector effect changes it.
    pen_space: Affine,
}

impl GeometryPath {
    pub(super) fn elements(&self) -> &[PathEl] {
        self.path.elements()
    }

    fn empty() -> Self {
        Self {
            path: BezPath::new(),
            even_odd: false,
            stroke: None,
            pen_space: Affine::IDENTITY,
        }
    }

    /// SVG 2 #__svg__SVGGeometryElement__getTotalLength: the user agent's
    /// computed length of the path in user units.
    pub(crate) fn total_length(&self) -> f64 {
        self.path
            .segments()
            .map(|segment| segment.arclen(ARC_LENGTH_ACCURACY))
            .sum()
    }

    /// SVG 2 #__svg__SVGGeometryElement__getPointAtLength steps 2-4: clamp
    /// `distance` to [0, length] and return the point at that distance.
    pub(crate) fn point_at_length(&self, distance: f64) -> (f64, f64) {
        let total = self.total_length();
        let mut remaining = distance.clamp(0.0, total);
        let mut last = None;
        for segment in self.path.segments() {
            let length = segment.arclen(ARC_LENGTH_ACCURACY);
            if remaining <= length {
                let t = segment.inv_arclen(remaining, ARC_LENGTH_ACCURACY);
                let point = segment.eval(t);
                return (point.x, point.y);
            }
            remaining -= length;
            last = Some(segment.end());
        }
        // An empty path is positioned at its first moveto, or at (0, 0)
        // (SVG 2 coords.html#BoundingBoxes on elements with no position).
        let point = last
            .or_else(|| first_point(&self.path))
            .unwrap_or(Point::ZERO);
        (point.x, point.y)
    }

    /// SVG 2 #__svg__SVGGeometryElement__isPointInFill: inside per `fill-rule`
    /// with open subpaths implicitly closed; points on the path are inside.
    pub(crate) fn contains_in_fill(&self, x: f64, y: f64) -> bool {
        if !x.is_finite() || !y.is_finite() {
            return false;
        }
        let point = Point::new(x, y);
        let closed = implicitly_closed(&self.path);
        let winding = closed.winding(point);
        let inside = if self.even_odd {
            winding % 2 != 0
        } else {
            winding != 0
        };
        inside || crate::render::hit_geometry::on_path(&closed, point)
    }

    /// SVG 2 #__svg__SVGGeometryElement__isPointInStroke: in or on the stroke
    /// outline computed from the stroke width, caps, joins, miter limit and
    /// dash pattern (painting.html#StrokeShape).
    pub(crate) fn contains_in_stroke(&self, x: f64, y: f64) -> bool {
        if !x.is_finite() || !y.is_finite() {
            return false;
        }
        let point = self.pen_space * Point::new(x, y);
        let Some(outline) = self.stroke_outline() else {
            return false;
        };
        outline.winding(point) != 0 || crate::render::hit_geometry::on_path(&outline, point)
    }

    /// SVG 2 #non-scaling-stroke and #StrokeShape. Keep the outline in
    /// pen space so point tests need no inverse or extra rounding.
    fn stroke_outline(&self) -> Option<BezPath> {
        let stroke = self.stroke.as_ref()?;
        let stroke_path = |path: &BezPath, pen: &kurbo::Stroke| {
            kurbo::stroke(path.iter(), pen, &kurbo::StrokeOpts::default(), 0.01)
        };
        if self.pen_space == Affine::IDENTITY {
            return Some(stroke_path(&self.path, stroke));
        }
        if !self.pen_space.is_finite() || self.pen_space.determinant() == 0. {
            return None;
        }
        let path = self.pen_space * &self.path;
        if !stroke.dash_pattern.is_empty() {
            // Bound dash expansion after a potentially large scale.
            let length = path.segments().map(|segment| segment.arclen(0.01)).sum();
            if !bounded_dashes(length, &stroke.dash_pattern) {
                let mut solid = stroke.clone();
                solid.dash_pattern.clear();
                return Some(stroke_path(&path, &solid));
            }
        }
        Some(stroke_path(&path, stroke))
    }
}

fn first_point(path: &BezPath) -> Option<Point> {
    path.elements().iter().find_map(|element| match element {
        PathEl::MoveTo(point) => Some(*point),
        _ => None,
    })
}

/// A copy of `path` with each open subpath closed, as filling requires.
fn implicitly_closed(path: &BezPath) -> BezPath {
    let mut closed = BezPath::new();
    let mut open = false;
    for element in path.elements() {
        match element {
            PathEl::MoveTo(_) => {
                if open {
                    closed.close_path();
                }
                open = true;
            }
            PathEl::ClosePath => open = false,
            _ => {}
        }
        closed.push(*element);
    }
    if open {
        closed.close_path();
    }
    closed
}

/// Typographic characters of a text content element, in logical order, with
/// the index of each one's first addressable character (UTF-16 code units).
pub(crate) struct TextMetrics {
    characters: u32,
    clusters: Vec<(u32, f64)>,
}

impl TextMetrics {
    fn empty() -> Self {
        Self {
            characters: 0,
            clusters: Vec::new(),
        }
    }

    /// SVG 2 #__svg__SVGTextContentElement__getNumberOfChars.
    pub(crate) fn number_of_chars(&self) -> u32 {
        self.characters
    }

    /// SVG 2 #__svg__SVGTextContentElement__getComputedTextLength: the
    /// substring length of every addressable character.
    pub(crate) fn computed_length(&self) -> f64 {
        self.substring_length(0, self.characters).unwrap_or(0.0)
    }

    /// SVG 2 #__svg__SVGTextContentElement__getSubStringLength: the advances
    /// of the typographic characters whose first addressable character lies in
    /// `charnum..charnum + nchars`. `None` when `charnum` exceeds the highest
    /// index (IndexSizeError).
    pub(crate) fn substring_length(&self, charnum: u32, nchars: u32) -> Option<f64> {
        if self.characters == 0 && charnum == 0 && nchars == 0 {
            return Some(0.0);
        }
        if charnum >= self.characters {
            return None;
        }
        let end = u64::from(charnum) + u64::from(nchars);
        Some(
            self.clusters
                .iter()
                .filter(|(first, _)| *first >= charnum && u64::from(*first) < end)
                .map(|(_, advance)| advance)
                .sum(),
        )
    }
}

/// SVG 2 #PathLengthProperty and #StrokeDashing. Convert author's
/// non-percentage distances to measured user units. A normalized length
/// never changes getTotalLength() or a percentage of the viewport.
impl Dom {
    fn svg_author_path_length(&self, id: NodeId) -> Option<f64> {
        if !matches!(
            self.tag_name(id)?,
            "circle" | "ellipse" | "line" | "rect" | "path" | "polygon" | "polyline"
        ) {
            return None;
        }
        if let Some(value) = self.svg_animated_value(id, "pathLength") {
            return value
                .parse::<f64>()
                .ok()
                .filter(|n| n.is_finite() && *n >= 0.);
        }
        if !self.cascaded_maps(id).elem.contains_key("path-length")
            && self.animations.value(id, "path-length").is_none()
            && self.transitions.value(id, "path-length").is_none()
        {
            return None;
        }
        let value = self.computed_value_resolved(id, "path-length")?;
        self.svg_length(id, &value, Axis::Other, (0., 0.))
            .filter(|n| *n >= 0.)
    }

    fn path_user_length(&self, id: NodeId) -> f64 {
        let outer = self.svg_initial_size(id);
        self.svg_path_shape(id, outer, false).total_length()
    }

    /// Finite rendering backends have no positive infinity. In the
    /// zero-length case any non-zero distance spans the entire path.
    fn calibrated_distance(n: f64, measured: f64, author: f64) -> f64 {
        if n == 0. || measured <= 0. {
            return 0.;
        }
        if author == 0. {
            return (measured + 1.).copysign(n);
        }
        (n * measured / author).clamp(-1e15, 1e15)
    }

    fn calibrated_dashes(
        &self,
        id: NodeId,
        measure: impl FnOnce() -> f64,
    ) -> Option<(Vec<f64>, f64)> {
        let author = self.svg_author_path_length(id)?;
        let raw = self.computed_value_resolved(id, "stroke-dasharray")?;
        if raw.eq_ignore_ascii_case("none") {
            return None;
        }
        let measured = measure();
        if !measured.is_finite() || measured <= 0. || measured == author {
            return None;
        }
        let viewport = || {
            let outer = self.svg_initial_size(id);
            let [w, h] = self.svg_length_context(id, outer);
            (w, h)
        };
        let length = |text: &str| {
            if text.contains('%') {
                self.svg_length(id, text, Axis::Other, viewport())
            } else {
                self.svg_length(id, text, Axis::Other, (0., 0.))
                    .map(|n| Self::calibrated_distance(n, measured, author))
            }
        };
        let mut pattern = Vec::new();
        for part in super::split_top_level_commas(&raw) {
            for value in super::split_top_level_ws(part) {
                let dash = length(value)?;
                if dash < 0. {
                    return None;
                }
                pattern.push(dash);
            }
        }
        if pattern.is_empty() || !pattern.iter().any(|&v| v > 0.) {
            return None;
        }
        if !pattern.len().is_multiple_of(2) {
            pattern.extend_from_within(..);
        }
        if !bounded_dashes(measured, &pattern) {
            return Some((Vec::new(), 0.));
        }
        let offset = self
            .computed_value_resolved(id, "stroke-dashoffset")
            .as_deref()
            .and_then(length)
            .unwrap_or(0.);
        Some((pattern, offset))
    }

    /// Apply calibration only at the boundary of the isolated image.
    /// Geometry builds its path without this step and applies these
    /// same dashes directly to its already measured stroke.
    pub(super) fn svg_calibrate_stroke(&self, id: NodeId, style: &mut String) {
        use std::fmt::Write;
        if let Some((pattern, offset)) = self.calibrated_dashes(id, || self.path_user_length(id)) {
            if pattern.is_empty() {
                style.push_str("stroke-dasharray:none;");
                return;
            }
            style.push_str("stroke-dasharray:");
            for n in pattern {
                let _ = write!(style, "{n} ");
            }
            let _ = write!(style, ";stroke-dashoffset:{offset};");
        }
    }

    pub(super) fn svg_calibrated_start_offset(&self, id: NodeId, raw: &str) -> Option<String> {
        if raw.contains('%') || self.tag_name(id) != Some("textPath") {
            return None;
        }
        let href = self.svg_href(id)?;
        let target = self.svg_resource_target(id, href, self.doc_url())?;
        let author = self.svg_author_path_length(target)?;
        let offset = self.svg_length(id, raw, Axis::X, (0., 0.))?;
        Some(Self::calibrated_distance(offset, self.path_user_length(target), author).to_string())
    }
}

impl Dom {
    pub(super) fn is_svg_element(&self, id: NodeId) -> bool {
        self.namespace_uri(id) == Some(SVG_NS)
    }

    /// SVG 2 #TermNeverRenderedElement, #RenderingTree and #Focus.
    /// The original definition tree has no direct interaction. A rendered
    /// instance is a separate use-element shadow tree.
    pub(crate) fn svg_non_rendering_element(&self, id: NodeId) -> bool {
        matches!(
            self.tag_name(id),
            Some(
                "defs"
                    | "desc"
                    | "title"
                    | "metadata"
                    | "clipPath"
                    | "mask"
                    | "marker"
                    | "pattern"
                    | "linearGradient"
                    | "radialGradient"
                    | "script"
                    | "style"
                    | "symbol"
                    | "filter"
                    | "view"
                    | "set"
                    | "animate"
                    | "animateMotion"
                    | "animateTransform"
                    | "mpath"
            )
        ) && self.is_svg_element(id)
    }

    fn svg_parent(&self, id: NodeId) -> Option<NodeId> {
        self.nodes[id]
            .parent
            .filter(|&parent| self.is_svg_element(parent))
    }

    /// The outermost `svg` element of `id`'s SVG document fragment (struct.html
    /// #TermOutermostSVGElement), or `None` outside any `svg` element.
    pub(crate) fn svg_outermost(&self, id: NodeId) -> Option<NodeId> {
        let mut outermost = None;
        let mut current = Some(id).filter(|&id| self.is_svg_element(id));
        while let Some(node) = current {
            if self.tag_name(node) == Some("svg") {
                outermost = Some(node);
            }
            current = self.svg_parent(node);
        }
        outermost
    }

    /// SVG 2 #Placement: embedded CSS layout has its own containing
    /// block, even when the element belongs to the same SVG fragment.
    pub(crate) fn svg_foreign_container(&self, id: NodeId) -> Option<NodeId> {
        if self.tag_name(id) != Some("svg") || !self.is_svg_element(id) {
            return None;
        }
        self.svg_parent(id)
            .filter(|&p| self.tag_name(p) == Some("foreignObject"))
    }

    /// The nearest ancestor `svg` element: the element establishing the SVG
    /// viewport whose user space resolves `id`'s percentage lengths.
    fn svg_nearest_viewport(&self, id: NodeId) -> Option<NodeId> {
        let mut current = self.svg_parent(id);
        while let Some(node) = current {
            if self.tag_name(node) == Some("svg") {
                return Some(node);
            }
            current = self.svg_parent(node);
        }
        None
    }

    /// The `text` element whose layout contains a text content child.
    fn svg_text_root(&self, id: NodeId) -> Option<NodeId> {
        let mut current = self.svg_parent(id);
        while let Some(node) = current {
            if self.tag_name(node) == Some("text") {
                return Some(node);
            }
            current = self.svg_parent(node);
        }
        None
    }

    fn svg_font_size(&self, id: NodeId) -> f64 {
        f64::from(self.font_px(id)).max(0.0)
    }

    /// SVG 2 types.html#__svg__SVGLength__value: an element's SVG viewport
    /// (the user space of its nearest `svg` ancestor, or the outermost
    /// viewport for an outermost `svg` element) as `[width, height]`.
    pub(crate) fn svg_length_context(&self, id: NodeId, outer: (f64, f64)) -> [f64; 2] {
        let (width, height) = match self.svg_nearest_viewport(id) {
            Some(svg) => self.svg_user_space_size(svg, outer),
            None => outer,
        };
        [width, height]
    }

    /// Resolve an SVG `<length>` or `<percentage>` to user units (SVG 2
    /// coords.html#Units). Percentages refer to the nearest viewport's user
    /// space: its width, its height, or its normalized diagonal.
    pub(super) fn svg_length(
        &self,
        id: NodeId,
        value: &str,
        axis: Axis,
        reference: (f64, f64),
    ) -> Option<f64> {
        use svgtypes::LengthUnit;
        // SVG 2 #Units permits CSS lengths in geometry attributes too.
        // The CSS viewport supplies vw/vh, while percentages use the
        // nearest SVG user space, even inside a mixed calc() expression.
        let basis = || match axis {
            Axis::X => reference.0,
            Axis::Y => reference.1,
            Axis::Other => reference.0.hypot(reference.1) / std::f64::consts::SQRT_2,
        };
        let Ok(length) = value.trim().parse::<svgtypes::Length>() else {
            use crate::layout2::value::{Len, Vp};
            let (w, h) = self.document_viewport(id);
            let units = crate::layout2::Units::of(self, id);
            let css = super::properties::computed_length_percentage(
                &super::ComputeView(self),
                id,
                None,
                value,
                f64::NEG_INFINITY,
            );
            let len = Len::parse(css.as_deref().unwrap_or(value), units, Vp { w, h })?;
            return len
                .resolve(Some(basis() as f32))
                .filter(|n| n.is_finite())
                .map(f64::from);
        };
        let number = length.number;
        let value = match length.unit {
            LengthUnit::None | LengthUnit::Px => number,
            LengthUnit::Em => number * self.svg_font_size(id),
            LengthUnit::Ex => number * self.svg_length_value(Some(id), "ex", 0.)?,
            LengthUnit::In => number * 96.0,
            LengthUnit::Cm => number * 96.0 / 2.54,
            LengthUnit::Mm => number * 96.0 / 25.4,
            LengthUnit::Pt => number * 4.0 / 3.0,
            LengthUnit::Pc => number * 16.0,
            LengthUnit::Percent => number / 100. * basis(),
        };
        value.is_finite().then_some(value)
    }

    fn svg_length_attr(
        &self,
        id: NodeId,
        name: &str,
        default: f64,
        axis: Axis,
        reference: (f64, f64),
    ) -> f64 {
        self.svg_used_length(id, name, axis, reference)
            .unwrap_or(default)
    }

    fn svg_used_length(
        &self,
        id: NodeId,
        name: &str,
        axis: Axis,
        reference: (f64, f64),
    ) -> Option<f64> {
        if geometry_properties(self.tag_name(id)?).contains(&name) {
            let value = self.computed_value_resolved(id, name)?;
            return self.svg_length(id, &value, axis, reference).map(|v| {
                if matches!(name, "r" | "rx" | "ry" | "width" | "height") {
                    v.max(0.)
                } else {
                    v
                }
            });
        }
        self.svg_animated_value(id, name)
            .or_else(|| self.attr(id, name))
            .and_then(|value| self.svg_length(id, value, axis, reference))
    }

    fn svg_view_box(&self, id: NodeId) -> Option<svgtypes::ViewBox> {
        let view_box: svgtypes::ViewBox = self
            .svg_animated_value(id, "viewBox")
            .or_else(|| self.attr(id, "viewBox"))?
            .parse()
            .ok()?;
        (view_box.w > 0.0 && view_box.h > 0.0).then_some(view_box)
    }

    /// The definite size of an outermost `svg` element's viewport from its
    /// cascaded `width`/`height` (which include the presentation attributes,
    /// SVG 2 §8.12), or `None` when one of them needs layout.
    pub(crate) fn svg_definite_viewport(&self, svg: NodeId) -> Option<(f64, f64)> {
        let [width, height] = self.svg_intrinsic_dimensions(svg);
        Some((width?, height?))
    }

    fn svg_intrinsic_dimensions(&self, svg: NodeId) -> [Option<f64>; 2] {
        let units = crate::layout2::Units::of(self, svg);
        let viewport = self.document_viewport(svg);
        let dimension = |property: &str| {
            let value = self.computed_value_resolved(svg, property)?;
            let resolved = crate::layout2::svg_resource_dimension(&value, units, viewport)?;
            resolved.parse::<f64>().ok().filter(|px| px.is_finite())
        };
        [dimension("width"), dimension("height")]
    }

    /// SVG 2 #SizingSVGInCSS, CSS Images 3 #default-sizing. An animation
    /// can be sampled before layout or on a hidden element. Resolve the
    /// two independent axes before consulting the default object size.
    /// A viewBox supplies its own percentage basis in svg_user_space_size.
    pub(super) fn svg_initial_size(&self, id: NodeId) -> (f64, f64) {
        let Some(svg) = self.svg_outermost(id) else {
            return (300., 150.);
        };
        let [w, h] = self.svg_intrinsic_dimensions(svg);
        if let (Some(w), Some(h)) = (w, h) {
            return (w, h);
        }
        if let Some(view) = self.svg_view_box(svg) {
            let ratio = view.w / view.h;
            if ratio > 0. && ratio.is_finite() {
                if let Some(w) = w {
                    return (w, w / ratio);
                }
                if let Some(h) = h {
                    return (h * ratio, h);
                }
                return (300f64.min(150. * ratio), 150f64.min(300. / ratio));
            }
        }
        (w.unwrap_or(300.), h.unwrap_or(150.))
    }

    /// The size of the SVG viewport `svg` establishes. `outer` is the
    /// outermost `svg` element's viewport, which CSS layout determines.
    fn svg_viewport_size(&self, svg: NodeId, outer: (f64, f64)) -> (f64, f64) {
        let Some(parent_viewport) = self.svg_nearest_viewport(svg) else {
            return outer;
        };
        let reference = self.svg_user_space_size(parent_viewport, outer);
        (
            self.svg_length_attr(svg, "width", reference.0, Axis::X, reference),
            self.svg_length_attr(svg, "height", reference.1, Axis::Y, reference),
        )
    }

    /// The size of the user space `svg` establishes for its children: its
    /// `viewBox` when it has one, otherwise its viewport.
    fn svg_user_space_size(&self, svg: NodeId, outer: (f64, f64)) -> (f64, f64) {
        match self.svg_view_box(svg) {
            Some(view_box) => (view_box.w, view_box.h),
            None => self.svg_viewport_size(svg, outer),
        }
    }

    /// SVG 2 coords.html#ComputingAViewportsTransform for an `svg` element.
    fn svg_view_box_transform(&self, svg: NodeId, viewport: (f64, f64)) -> Affine {
        let Some(view_box) = self.svg_view_box(svg) else {
            return Affine::IDENTITY;
        };
        let aspect: svgtypes::AspectRatio = self
            .svg_animated_value(svg, "preserveAspectRatio")
            .or_else(|| self.attr(svg, "preserveAspectRatio"))
            .and_then(|value| value.parse().ok())
            .unwrap_or_default();
        view_box_transform(view_box, aspect, viewport)
    }

    /// Positioning rectangle of embedded CSS content (SVG 2 #Placement).
    pub(crate) fn svg_foreign_origin(&self, id: NodeId, outer: (f64, f64)) -> (f64, f64) {
        let [w, h] = self.svg_length_context(id, outer);
        (
            self.svg_length_attr(id, "x", 0., Axis::X, (w, h)),
            self.svg_length_attr(id, "y", 0., Axis::Y, (w, h)),
        )
    }

    /// The transform from the coordinate space of one element to that of its
    /// parent. For an `svg` element this is the viewport transform: its
    /// `x`/`y` position when nested, then its `viewBox` mapping.
    fn svg_local_coordinate_transform(&self, id: NodeId, outer: (f64, f64)) -> Affine {
        match self.tag_name(id) {
            Some("svg") => {
                let viewport = self.svg_viewport_size(id, outer);
                let position = match self.svg_nearest_viewport(id) {
                    Some(parent) => {
                        let reference = self.svg_user_space_size(parent, outer);
                        Affine::translate((
                            self.svg_length_attr(id, "x", 0.0, Axis::X, reference),
                            self.svg_length_attr(id, "y", 0.0, Axis::Y, reference),
                        ))
                    }
                    None => Affine::IDENTITY,
                };
                self.svg_element_transform(id, outer)
                    * position
                    * self.svg_view_box_transform(id, viewport)
            }
            _ => self.svg_element_transform(id, outer),
        }
    }

    /// SVG 2 types.html#__svg__SVGGraphicsElement__getCTM (`screen` false):
    /// the matrix from `id`'s coordinate space to its nearest viewport's,
    /// including that viewport's `viewBox` transform; for the outermost `svg`
    /// element, its own `viewBox` transform. With `screen` true
    /// (#__svg__SVGGraphicsElement__getScreenCTM) the matrix continues to the
    /// outermost `svg` element's viewport; the caller adds the CSS box offset.
    /// `None` for a node not in the document.
    pub(crate) fn svg_ctm(&self, id: NodeId, screen: bool, outer: (f64, f64)) -> Option<[f64; 6]> {
        self.svg_ctm_with_boxes(id, screen, outer, |_| None)
    }

    /// SVG 2 #__svg__SVGGraphicsElement__getScreenCTM. A CSS layout
    /// box supplies its content origin and the transformation about the
    /// correct reference box. Never apply the same transform twice.
    pub(crate) fn svg_ctm_with_boxes(
        &self,
        id: NodeId,
        screen: bool,
        outer: (f64, f64),
        placed: impl Fn(NodeId) -> Option<(Affine, (f64, f64))>,
    ) -> Option<[f64; 6]> {
        if !self.is_svg_element(id) || !self.is_connected(id) {
            return None;
        }
        let mut ctm = Affine::IDENTITY;
        let mut current = Some(id);
        while let Some(node) = current {
            let local = if self.tag_name(node) == Some("svg")
                && let Some((placement, size)) = placed(node)
            {
                // The CSS transform, including an animated property, is
                // part of the layout box. A supplemental motion or an
                // unmapped SVG attribute still acts in user space.
                let extra = if self.computed_value_resolved(node, "transform").is_some() {
                    self.svg_supplemental_transform(node)
                        .and_then(parse_svg_transform)
                        .unwrap_or(Affine::IDENTITY)
                } else {
                    self.svg_element_transform(node, outer)
                };
                placement * extra * self.svg_view_box_transform(node, size)
            } else {
                self.svg_local_coordinate_transform(node, outer)
            };
            ctm = local * ctm;
            if !screen
                && node != id
                && matches!(
                    self.tag_name(node),
                    Some("svg" | "symbol" | "foreignObject")
                )
            {
                break;
            }
            current = self.svg_parent(node);
        }
        let coefficients = ctm.as_coeffs();
        coefficients
            .iter()
            .all(|value| value.is_finite())
            .then_some(coefficients)
    }

    /// The font environment the inline SVG containing `id` lays text out with.
    pub(super) fn svg_geometry_fonts(&self, id: NodeId) -> u64 {
        self.scope_font_set(id)
            .map_or_else(crate::font_system::page_svg_font_environment, |set| {
                set.svg_font_environment()
            })
    }

    fn svg_geometry_tree(
        &self,
        id: NodeId,
        purpose: Purpose,
        outer: (f64, f64),
    ) -> Option<std::rc::Rc<usvg::Tree>> {
        let (markup, _) = self.svg_geometry_document(id, purpose, outer)?;
        crate::img::document_svg_geometry_tree(
            &markup,
            self.svg_geometry_fonts(id),
            matches!(purpose, Purpose::Text | Purpose::TextCells),
        )
    }

    // SVG 2 embedded.html#Placement and geometry.html#Sizing. The
    // positioning rectangle, before preserveAspectRatio, is the bounding
    // box. Resolve 'auto' against the accepted response only. Geometry
    // queries must never load the href or borrow another request's bytes.
    fn svg_positioning_dimensions(
        &self,
        id: NodeId,
        reference: (f64, f64),
    ) -> (Option<f64>, Option<f64>) {
        let length = |name: &str, axis| self.svg_used_length(id, name, axis, reference);
        let mut w = length("width", Axis::X);
        let mut h = length("height", Axis::Y);
        if self.tag_name(id) == Some("image")
            && (w.is_none() || h.is_none())
            && let Some(data) = self
                .element_states
                .get(&id)
                .and_then(|state| state.current_svg_image.as_ref())
                .and_then(|image| image.known_natural_size())
                .flatten()
        {
            // CSS Images 3 #default-sizing. SVG resources may have only
            // an aspect ratio, or neither dimension nor a ratio.
            let ((width, height), ratio) = if let Some(intrinsic) = data.svg {
                let (width, height) = intrinsic.corrected(1.);
                (
                    (f64::from(width), f64::from(height)),
                    intrinsic.ratio.map(f64::from),
                )
            } else {
                let (width, height) = data.pixels;
                (
                    (f64::from(width), f64::from(height)),
                    (height != 0).then(|| f64::from(width) / f64::from(height)),
                )
            };
            let ratio = ratio.filter(|r| r.is_finite() && *r > 0.);
            match (w, h) {
                (Some(width), None) => h = Some(ratio.map_or(height, |ratio| width / ratio)),
                (None, Some(height)) => w = Some(ratio.map_or(width, |ratio| height * ratio)),
                (None, None) => {
                    w = Some(width);
                    h = Some(height);
                }
                _ => {}
            }
        }
        (w, h)
    }

    // CSSOM #resolved-values, SVG 2 #Sizing. An SVG graphics element
    // can have used dimensions without an HTML layout box. Resolve one
    // axis independently even if the other disables rendering.
    pub(crate) fn svg_resolved_size(
        &self,
        id: NodeId,
        width: bool,
        outer: (f64, f64),
    ) -> Option<f64> {
        if matches!(
            self.effective_display(id).as_deref(),
            Some("none" | "contents")
        ) {
            return None;
        }
        let reference = self
            .svg_nearest_viewport(id)
            .map_or(outer, |vp| self.svg_user_space_size(vp, outer));
        let size = if self.tag_name(id) == Some("image") {
            let (w, h) = self.svg_positioning_dimensions(id, reference);
            (if width { w } else { h }).unwrap_or(0.)
        } else if width {
            self.svg_length_attr(id, "width", 0., Axis::X, reference)
        } else {
            self.svg_length_attr(id, "height", 0., Axis::Y, reference)
        };
        Some(size)
    }

    fn svg_positioning_rectangle(&self, id: NodeId, outer: (f64, f64)) -> [f64; 4] {
        let reference = self
            .svg_nearest_viewport(id)
            .map_or(outer, |vp| self.svg_user_space_size(vp, outer));
        let (w, h) = self.svg_positioning_dimensions(id, reference);
        let length = |name, axis| self.svg_used_length(id, name, axis, reference);
        // SVG 2 types.html#__svg__SVGGraphicsElement__getBBox requires
        // the zero rectangle for absent or invalid geometry that prevents
        // rendering. Test this after intrinsic sizing and the cascade.
        // An explicit zero dimension is valid (coords.html#BoundingBoxes).
        let (Some(w), Some(h)) = (w, h) else {
            return [0.; 4];
        };
        [
            length("x", Axis::X).unwrap_or(0.),
            length("y", Axis::Y).unwrap_or(0.),
            w,
            h,
        ]
    }

    /// SVG 2 types.html#__svg__SVGGraphicsElement__getBBox: the bounding box
    /// algorithm (coords.html#BoundingBoxes) in `id`'s user space, as
    /// `[x, y, width, height]`.
    pub(crate) fn svg_bbox(
        &self,
        id: NodeId,
        options: BoundingBoxOptions,
        outer: (f64, f64),
    ) -> [f64; 4] {
        let tag = self.tag_name(id).unwrap_or("");
        // SVG 2 coords.html#BoundingBoxes: fill, stroke and markers do
        // not affect the bounding box of image or foreignObject.
        let embedded = matches!(tag, "image" | "foreignObject") && self.is_svg_element(id);
        if embedded && !options.clipped {
            return self.svg_positioning_rectangle(id, outer);
        }
        let options = if embedded {
            BoundingBoxOptions {
                clipped: true,
                ..BoundingBoxOptions::OBJECT
            }
        } else {
            options
        };
        let computed = self
            .svg_geometry_tree(id, Purpose::BoundingBox(options), outer)
            .and_then(|tree| match tree.node_by_id(TARGET_ID) {
                Some(usvg::Node::Group(group)) => {
                    // Ordinary bounding boxes never walk the ancestors.
                    // Only a non-scaling pen needs the enclosing viewport.
                    let host = std::cell::LazyCell::new(|| {
                        let [a, b, c, d, e, f] = self
                            .svg_ctm(id, true, outer)
                            .unwrap_or(Affine::IDENTITY.as_coeffs())
                            .map(|v| v as f32);
                        usvg::Transform::from_row(a, b, c, d, e, f)
                    });
                    group_box(
                        group,
                        tree.fontdb(),
                        usvg::Transform::identity(),
                        options,
                        &|| *host,
                    )
                }
                _ => None,
            });
        match computed {
            Some(rect) => [rect.x0, rect.y0, rect.width(), rect.height()],
            // Only the fill part has a position without area.
            None if options.fill => self.svg_degenerate_bbox(id, tag, outer),
            None => [0.0; 4],
        }
    }

    /// SVG 2 coords.html#BoundingBoxes. Valid zero-area geometry keeps
    /// its position and any positive dimension. An unresolved use also
    /// has a position. Account for missing/invalid geometry separately
    /// per types.html#__svg__SVGGraphicsElement__getBBox.
    fn svg_degenerate_bbox(&self, id: NodeId, tag: &str, outer: (f64, f64)) -> [f64; 4] {
        if matches!(tag, "rect" | "image" | "foreignObject") {
            return self.svg_positioning_rectangle(id, outer);
        }
        let reference = self
            .svg_nearest_viewport(id)
            .map_or(outer, |viewport| self.svg_user_space_size(viewport, outer));
        let length = |name: &str, axis| self.svg_length_attr(id, name, 0.0, axis, reference);
        let zero = [0.0; 4];
        match tag {
            "circle" | "ellipse" => {
                let (rx, ry) = if tag == "circle" {
                    let r = self.svg_used_length(id, "r", Axis::Other, reference);
                    (r, r)
                } else {
                    let x = self.svg_used_length(id, "rx", Axis::X, reference);
                    let y = self.svg_used_length(id, "ry", Axis::Y, reference);
                    (x.or(y), y.or(x))
                };
                let (Some(rx), Some(ry)) = (rx, ry) else {
                    return zero;
                };
                let (cx, cy) = (length("cx", Axis::X), length("cy", Axis::Y));
                [cx - rx, cy - ry, 2.0 * rx, 2.0 * ry]
            }
            "line" => {
                let (x1, y1) = (length("x1", Axis::X), length("y1", Axis::Y));
                let (x2, y2) = (length("x2", Axis::X), length("y2", Axis::Y));
                [x1.min(x2), y1.min(y2), (x2 - x1).abs(), (y2 - y1).abs()]
            }
            "path" => self
                .svg_path_override(id)
                .as_deref()
                .or_else(|| self.attr(id, "d"))
                .and_then(|d| match svgtypes::SimplifyingPathParser::from(d).next() {
                    Some(Ok(svgtypes::SimplePathSegment::MoveTo { x, y })) => {
                        Some([x, y, 0.0, 0.0])
                    }
                    _ => None,
                })
                .unwrap_or(zero),
            "use" => [length("x", Axis::X), length("y", Axis::Y), 0.0, 0.0],
            _ => zero,
        }
    }

    /// The equivalent path of a geometry element (SVG 2 paths.html and
    /// shapes.html#ShapeElements), as usvg converts it for painting.
    pub(crate) fn svg_geometry_path(&self, id: NodeId, outer: (f64, f64)) -> GeometryPath {
        self.svg_path_shape(id, outer, true)
    }

    fn svg_path_shape(&self, id: NodeId, outer: (f64, f64), include_stroke: bool) -> GeometryPath {
        let Some(tree) = self.svg_geometry_tree(id, Purpose::Path, outer) else {
            return GeometryPath::empty();
        };
        let Some(usvg::Node::Group(group)) = tree.node_by_id(TARGET_ID) else {
            return GeometryPath::empty();
        };
        let Some((path, transform)) = first_path(group, usvg::Transform::identity()) else {
            return GeometryPath::empty();
        };
        let mut shape = self.svg_path_data(id, path, to_affine(transform), include_stroke);
        if include_stroke && path.stroke().is_some_and(usvg::Stroke::non_scaling) {
            shape.pen_space = self
                .svg_ctm(id, true, outer)
                .map_or(Affine::IDENTITY, Affine::new);
        }
        shape
    }

    fn svg_path_data(
        &self,
        id: NodeId,
        path: &usvg::Path,
        affine: Affine,
        include_stroke: bool,
    ) -> GeometryPath {
        let mut bez = BezPath::new();
        for segment in path.data().segments() {
            use usvg::tiny_skia_path::PathSegment;
            let point = |p: usvg::tiny_skia_path::Point| {
                affine * Point::new(f64::from(p.x), f64::from(p.y))
            };
            match segment {
                PathSegment::MoveTo(p) => bez.move_to(point(p)),
                PathSegment::LineTo(p) => bez.line_to(point(p)),
                PathSegment::QuadTo(p1, p) => bez.quad_to(point(p1), point(p)),
                PathSegment::CubicTo(p1, p2, p) => bez.curve_to(point(p1), point(p2), point(p)),
                PathSegment::Close => bez.close_path(),
            }
        }
        let even_odd = path
            .fill()
            .is_some_and(|fill| fill.rule() == usvg::FillRule::EvenOdd);
        let stroke = path.stroke().filter(|_| include_stroke).map(|stroke| {
            let cap = match stroke.linecap() {
                usvg::LineCap::Butt => kurbo::Cap::Butt,
                usvg::LineCap::Round => kurbo::Cap::Round,
                usvg::LineCap::Square => kurbo::Cap::Square,
            };
            let join = match stroke.linejoin() {
                usvg::LineJoin::Miter | usvg::LineJoin::MiterClip => kurbo::Join::Miter,
                usvg::LineJoin::Round => kurbo::Join::Round,
                usvg::LineJoin::Bevel => kurbo::Join::Bevel,
            };
            let mut result = kurbo::Stroke::new(f64::from(stroke.width().get()))
                .with_caps(cap)
                .with_join(join)
                .with_miter_limit(f64::from(stroke.miterlimit().get()));
            if let Some(dashes) = stroke.dasharray() {
                let length = bez.segments().map(|s| s.arclen(ARC_LENGTH_ACCURACY)).sum();
                if let Some((pattern, offset)) = self.calibrated_dashes(id, || length) {
                    result = result.with_dashes(offset, pattern);
                } else {
                    result = result.with_dashes(
                        f64::from(stroke.dashoffset()),
                        dashes.iter().map(|dash| f64::from(*dash)),
                    );
                    if !bounded_dashes(length, &result.dash_pattern) {
                        result.dash_pattern.clear();
                    }
                }
            }
            result
        });
        GeometryPath {
            path: bez,
            even_odd,
            stroke,
            pen_space: Affine::IDENTITY,
        }
    }

    /// Whether `id` and its ancestors are rendered: in the document and not
    /// `display: none`, whether by the cascade or by the SVG presentation
    /// attribute, which only an author declaration overrides (SVG 2 §6.6).
    fn svg_is_rendered(&self, id: NodeId) -> bool {
        let hidden = |node: NodeId| {
            self.is_hidden(node)
                || self.svg_non_rendering_element(node)
                || (self.is_svg_element(node)
                    && self.cascaded(node, "display").is_none()
                    && self
                        .attr(node, "display")
                        .is_some_and(|value| value.trim().eq_ignore_ascii_case("none")))
        };
        self.is_connected(id)
            && std::iter::successors(Some(id), |&node| self.nodes[node].parent)
                .take_while(|&node| node != self.document())
                .filter(|&node| matches!(self.nodes[node].data, NodeData::Element { .. }))
                .all(|node| !hidden(node))
    }

    /// The typographic characters of a text content element (SVG 2
    /// text.html#InterfaceSVGTextContentElement). An element that is not
    /// rendered has no addressable characters.
    pub(crate) fn svg_text_metrics(&self, id: NodeId, outer: (f64, f64)) -> TextMetrics {
        if !self.svg_is_rendered(id) {
            return TextMetrics::empty();
        }
        let Some(tree) = self.svg_geometry_tree(id, Purpose::Text, outer) else {
            return TextMetrics::empty();
        };
        let Some(usvg::Node::Group(group)) = tree.node_by_id(TARGET_ID) else {
            return TextMetrics::empty();
        };
        let Some(text) = first_text(group) else {
            return TextMetrics::empty();
        };
        text_metrics(text)
    }

    /// SVG 2 text.html#__svg__SVGTextContentElement__getExtentOfChar: the
    /// tight bounds of the positioned typographic character's full glyph cell.
    /// Addressing is in normalized UTF-16 code units; every code unit of a
    /// ligature, combining sequence or surrogate pair addresses the same cell.
    pub(crate) fn svg_text_extent(
        &self,
        id: NodeId,
        charnum: u32,
        outer: (f64, f64),
    ) -> Option<[f64; 4]> {
        if !self.svg_is_rendered(id) {
            return None;
        }
        let tree = self.svg_geometry_tree(id, Purpose::TextCells, outer)?;
        let usvg::Node::Group(group) = tree.node_by_id(TARGET_ID)? else {
            return None;
        };
        let (text, transform) = first_positioned_text(group, usvg::Transform::identity())?;
        let (characters, clusters) = indexed_text_clusters(text);
        if charnum >= characters {
            return None;
        }
        // #TermFindTypographicCharacterForCharacter skips an addressable
        // character with no laid-out typographic character to the next one.
        let (_, _, cluster) = clusters.into_iter().find(|(_, last, _)| charnum < *last)?;
        let [x, y, width, height] = cluster.glyph_cell.map(f64::from);
        let rect = to_affine(transform.pre_concat(cluster.transform))
            .transform_rect_bbox(Rect::new(x, y, x + width, y + height));
        Some([rect.x0, rect.y0, rect.width(), rect.height()])
    }

    /// Serialize the geometry document for `target` (see the module comment).
    fn svg_geometry_document(
        &self,
        target: NodeId,
        purpose: Purpose,
        outer: (f64, f64),
    ) -> Option<(String, Vec<NodeId>)> {
        if !self.is_svg_element(target) {
            return None;
        }
        let tag = self.tag_name(target)?;
        let text_root = matches!(tag, "tspan" | "textPath" | "tref" | "a")
            .then(|| self.svg_text_root(target))
            .flatten();
        // An `svg` element's user space is the one inside its viewport: copy
        // its children, with the element itself as their inherited context.
        let children_only = tag == "svg";
        let copy_root = text_root.unwrap_or(target);
        let viewport = if children_only {
            Some(target)
        } else {
            self.svg_nearest_viewport(copy_root)
        };
        let (width, height) = viewport.map_or(outer, |svg| self.svg_user_space_size(svg, outer));
        let (width, height) = (positive_size(width), positive_size(height));

        let mut chain = Vec::new();
        let mut current = self.svg_parent(copy_root);
        while let Some(node) = current {
            chain.push(node);
            current = self.svg_parent(node);
        }
        chain.reverse();
        if children_only {
            chain.push(target);
        }
        let html_context = chain
            .first()
            .copied()
            .or(Some(copy_root))
            .and_then(|top| Some((top, self.nodes[top].parent?)))
            .filter(|&(_, parent)| matches!(self.nodes[parent].data, NodeData::Element { .. }));

        let mut forced = HashSet::new();
        let mut node = Some(target);
        while let Some(current) = node {
            forced.insert(current);
            if current == copy_root {
                break;
            }
            node = self.svg_parent(current);
        }
        let mut copy = GeometryCopy {
            targets: Vec::new(),
            target,
            outer,
            purpose,
            forced,
            hide_others: text_root.is_some(),
        };

        let mut body = String::new();
        for &ancestor in &chain {
            body.push_str("<g");
            self.write_svg_inherited_context(ancestor, purpose, &mut body);
            body.push('>');
        }
        body.push_str("<g id=\"");
        body.push_str(TARGET_ID);
        body.push_str("\" style=\"visibility:");
        body.push_str(if copy.hide_others {
            "hidden"
        } else {
            "visible"
        });
        body.push_str("\">");
        if children_only {
            for child in self.child_iter(target) {
                self.write_svg_geometry_copy(child, &mut copy, false, &mut body);
            }
        } else {
            self.write_svg_geometry_copy(copy_root, &mut copy, false, &mut body);
        }
        body.push_str("</g>");
        for _ in &chain {
            body.push_str("</g>");
        }

        let mut root_style = String::new();
        if let Some((top, parent)) = html_context {
            for &property in HTML_INHERITED_TEXT_PROPERTIES {
                // The SVG text engine reads the CSS Fonts 3 names: the
                // legacy `font-stretch` alias of `font-width`, and the CSS 2
                // `font-variant` values of `font-variant-caps`.
                let source = match property {
                    "font-stretch" => "font-width",
                    "font-variant" => "font-variant-caps",
                    property => property,
                };
                if let Some(value) = self.computed_value_resolved(parent, source)
                    && !value.trim().is_empty()
                    && !value.contains([';', '"', '<'])
                {
                    root_style.push_str(property);
                    root_style.push(':');
                    root_style.push_str(value.trim());
                    root_style.push(';');
                }
            }
            if self.tag_name(top) == Some("svg") {
                let color = self.svg_used_color(top);
                root_style.push_str(&self.svg_inherited_paint_style(top, &color));
            }
        }
        let defs = self.svg_geometry_resources(copy_root, &body);
        Some((
            format!(
                "<svg xmlns=\"{SVG_NS}\" xmlns:xlink=\"http://www.w3.org/1999/xlink\" \
             width=\"{width}\" height=\"{height}\" viewBox=\"0 0 {width} {height}\" \
             style=\"{}\"><defs>{defs}</defs>{body}</svg>",
                escape_attr(&root_style)
            ),
            copy.targets,
        ))
    }

    /// One wrapper group's attributes: the inherited geometry properties an
    /// SVG ancestor of the copied subtree specifies, as presentation
    /// attributes and as cascaded declarations.
    fn write_svg_inherited_context(&self, id: NodeId, purpose: Purpose, out: &mut String) {
        let NodeData::Element { attrs, .. } = &self.nodes[id].data else {
            return;
        };
        let keep = |name: &str| {
            INHERITED_GEOMETRY_PROPERTIES.contains(&name)
                && (purpose.markers() || !name.starts_with("marker"))
        };
        for attr in attrs {
            let local: &str = &attr.name.local;
            if attr.name.ns == ns!(xml) && local == "space" {
                write_attr(out, "xml:space", &attr.value);
            } else if local == "lang" {
                write_attr(out, "lang", &attr.value);
            } else if attr.name.ns == ns!() && keep(local) && local != "font-size" {
                write_attr(out, local, &self.resolve_vars(id, &attr.value));
            }
        }
        let mut style = self
            .svg_element_declarations(id)
            .into_iter()
            .filter(|(name, _)| keep(name) && name != "font-size")
            .fold(String::new(), |mut style, (name, value)| {
                push_declaration(&mut style, &name, &value);
                style
            });
        self.push_computed_font_size(id, &mut style);
        write_attr(out, "style", &style);
    }

    /// CSS Values 4 #font-relative-lengths: an `em` (or `ex`) in the
    /// geometry document resolves against the element's computed font size,
    /// whatever cascade, inheritance or calculation produced it, so each
    /// copied element states it in px (after any `font` shorthand).
    fn push_computed_font_size(&self, id: NodeId, style: &mut String) {
        let size = crate::dom::cssom::css_number(self.svg_font_size(id));
        push_declaration(style, "font-size", &format!("{size}px"));
    }

    /// The isolated renderer consumes shape coordinates from XML. Project
    /// the cascade into the private copy used by both painting and geometry.
    /// Leave the source DOM alone, including SVGAnimatedLength.baseVal.
    pub(super) fn svg_rendered_attributes<'a>(
        &self,
        id: NodeId,
        attrs: &'a [super::Attribute],
        outer: Option<(f64, f64)>,
    ) -> Cow<'a, [super::Attribute]> {
        use super::{Attribute, QualName};
        let mut rendered = self.svg_presentation_attrs(id, attrs);
        let tag = self.tag_name(id).unwrap_or_default();
        let names = geometry_properties(tag);
        if names.is_empty() || !self.is_svg_element(id) {
            return rendered;
        }
        let maps = self.cascaded_maps(id);
        let mut basis = None;
        for &name in names {
            let existing = rendered
                .iter()
                .position(|a| a.name.ns.is_empty() && &*a.name.local == name);
            let radius = matches!(name, "rx" | "ry");
            let animated = self.svg_animated_value(id, name).is_some()
                || self.animations.value(id, name).is_some()
                || self.transitions.value(id, name).is_some();
            if !animated {
                let Some(declared) = maps.elem.get(name) else {
                    // An invalid hint contributes nothing. In particular
                    // an ellipse with one invalid radius copies the other.
                    if let Some(i) = existing {
                        rendered.to_mut().remove(i);
                    }
                    continue;
                };
                if existing.is_some_and(|i| {
                    let v: &str = &rendered[i].value;
                    (v == declared || declared.strip_suffix("px") == Some(v))
                        && !v.contains('(')
                        && !(tag == "rect" && radius && v.contains('%'))
                }) {
                    continue;
                }
            }
            let css = self.computed_value_resolved(id, name);
            let mut value = css
                .as_deref()
                .unwrap_or_else(|| super::cssom_initial_value(name).unwrap_or("auto"));
            let resolved;
            if (tag == "rect" && radius && value.contains('%')) || value.contains('(') {
                // SVG 2 shapes.html#RectElement. Rounded rectangle
                // percentages refer to the used width and height, before
                // copying an auto axis and clamping each radius to half.
                let viewport = *basis.get_or_insert_with(|| {
                    let outer = outer.unwrap_or_else(|| self.svg_initial_size(id));
                    self.svg_nearest_viewport(id)
                        .map_or(outer, |vp| self.svg_user_space_size(vp, outer))
                });
                let axis = match name {
                    "x" | "cx" | "rx" | "width" => Axis::X,
                    "y" | "cy" | "ry" | "height" => Axis::Y,
                    _ => Axis::Other,
                };
                let reference = if tag == "rect" && radius {
                    (
                        self.svg_length_attr(id, "width", 0., Axis::X, viewport),
                        self.svg_length_attr(id, "height", 0., Axis::Y, viewport),
                    )
                } else {
                    viewport
                };
                if let Some(v) = self.svg_length(id, value, axis, reference) {
                    resolved = if radius || matches!(name, "r" | "width" | "height") {
                        v.max(0.)
                    } else {
                        v
                    }
                    .to_string();
                    value = &resolved;
                }
            }
            if value.eq_ignore_ascii_case("auto") {
                if let Some(i) = existing {
                    rendered.to_mut().remove(i);
                }
            } else if let Some(i) = existing {
                if &*rendered[i].value != value {
                    rendered.to_mut()[i].value = value.into();
                }
            } else {
                rendered.to_mut().push(Attribute {
                    name: QualName::new(None, ns!(), name.into()),
                    value: value.into(),
                });
            }
        }
        rendered
    }

    /// SVG 2 #TextElementXAttribute. Resolve each unsupported unit
    /// independently. Keep percentages as percentages for the renderer
    /// unless a math function needs the current SVG axis at this point.
    pub(super) fn svg_text_positions<'a>(
        &self,
        id: NodeId,
        name: &str,
        value: &'a str,
        outer: Option<(f64, f64)>,
    ) -> Cow<'a, str> {
        if let Ok(n) = value.trim().parse::<svgtypes::Length>()
            && n.unit != svgtypes::LengthUnit::Ex
        {
            return Cow::Borrowed(value);
        }
        let Some(parts) = Self::svg_length_components(value) else {
            return Cow::Borrowed("");
        };
        let mut basis = None;
        let mut result = String::new();
        for part in parts {
            let Some((factor, unit)) = Self::svg_parse_length(part) else {
                return Cow::Borrowed("");
            };
            if !result.is_empty() {
                result.push(' ');
            }
            let v = if let Some(factor) = factor {
                if unit == "%" {
                    result.push_str(&super::cssom::css_number(factor));
                    result.push('%');
                    continue;
                }
                if unit.is_empty() {
                    Some(factor)
                } else {
                    self.svg_length_value(Some(id), &unit.to_ascii_lowercase(), 0.)
                        .map(|v| v * factor)
                }
            } else {
                let size = if unit.contains('%') {
                    *basis.get_or_insert_with(|| {
                        let outer = outer.unwrap_or_else(|| self.svg_initial_size(id));
                        let [w, h] = self.svg_length_context(id, outer);
                        if matches!(name, "x" | "dx") { w } else { h }
                    })
                } else {
                    0.
                };
                self.svg_length_value(Some(id), &unit, size)
            };
            let Some(v) = v.filter(|v| v.is_finite()) else {
                return Cow::Borrowed("");
            };
            result.push_str(&super::cssom::css_number(v));
        }
        Cow::Owned(result)
    }

    /// Keep native SVG lengths except `ex`, for which usvg assumes
    /// half the font size even when the face has metrics. Convert any
    /// other CSS length that needs no viewport percentage (`rem`, `ch`,
    /// viewport units, math functions) resolved to px with the element's
    /// font and the CSS viewport (SVG 2 types.html#presentation-attribute-css-value).
    pub(super) fn usvg_length<'v>(&self, id: NodeId, value: &'v str) -> Cow<'v, str> {
        if let Ok(length) = value.trim().parse::<svgtypes::Length>()
            && length.unit != svgtypes::LengthUnit::Ex
        {
            return Cow::Borrowed(value);
        }
        let units = crate::layout2::Units::of(self, id);
        let css = super::properties::computed_length_percentage(
            &super::ComputeView(self),
            id,
            None,
            value,
            f64::NEG_INFINITY,
        );
        match crate::layout2::absolute_length_px(
            css.as_deref().unwrap_or(value).trim(),
            units,
            self.document_viewport(id),
        ) {
            Some(px) => Cow::Owned(crate::dom::cssom::css_number(f64::from(px))),
            None => Cow::Borrowed(value),
        }
    }

    /// The declarations an element contributes for its own rendering, as the
    /// image serializer bakes them: the authored `style` attribute, then the
    /// cascaded box/font properties and SVG presentation property winners.
    fn svg_element_declarations(&self, id: NodeId) -> Vec<(String, String)> {
        let mut style = String::new();
        if let Some(authored) = self.inline_style_attr(id) {
            style.push_str(authored);
            style.push(';');
        }
        style.push_str(&self.baked_element_style(id, false));
        style.push(';');
        style.push_str(&self.svg_resource_style(id));
        style_declarations(&style)
            .into_iter()
            .map(|(name, value)| {
                let value = self.resolve_vars(id, &value);
                (name, value)
            })
            .collect()
    }

    /// Serialize one node of the copied subtree for a geometry document.
    fn write_svg_geometry_copy(
        &self,
        id: NodeId,
        copy: &mut GeometryCopy,
        in_text: bool,
        out: &mut String,
    ) {
        let (name, attrs) = match &self.nodes[id].data {
            NodeData::Text(text) | NodeData::CData(text) => {
                out.push_str(&escape_text(&xml_chars(text)));
                return;
            }
            NodeData::Element { name, attrs, .. } => (name, attrs),
            _ => return,
        };
        if name.ns != ns!(svg) {
            return;
        }
        let tag: &str = &name.local;
        if !xml_name(tag)
            || matches!(
                tag,
                "script" | "style" | "title" | "desc" | "metadata" | "animate" | "set"
            )
        {
            return;
        }
        let is_target = id == copy.target;
        let hits = copy.purpose == Purpose::Hit;
        // SVG 2 #RenderingTree. Resource definitions are pulled into
        // the private defs in svg_geometry_resources, never hit directly.
        if hits && (self.svg_non_rendering_element(id) || self.inside_skipped_contents(id)) {
            return;
        }
        // The queried element and the ancestors copied with it answer as if
        // rendered; any other `display: none` element is not rendered and so
        // does not contribute (coords.html#BoundingBoxes).
        let forced = copy.forced.contains(&id);
        if !forced && self.is_hidden(id) {
            return;
        }
        let text_content = in_text || tag == "text";
        // SVG 2 coords.html#BoundingBoxes: an image or foreignObject is its
        // positioning rectangle, which a rect with the same geometric
        // properties reproduces without fetching or laying anything out.
        let stand_in = matches!(tag, "image" | "foreignObject");
        let element = if stand_in {
            "rect"
        } else if tag == "a" && !in_text {
            "g"
        } else {
            tag
        };
        let serial = if hits {
            let index = copy.targets.len();
            copy.targets.push(id);
            Some(index)
        } else {
            None
        };
        let keep_attr = |local: &str| -> bool {
            if hits
                && matches!(
                    local,
                    "id" | "pointer-events" | "cursor" | "fill-opacity" | "stroke-opacity"
                )
            {
                return false;
            }
            if stand_in {
                return match local {
                    "id" | "x" | "y" | "width" | "height" => true,
                    "transform" => !is_target,
                    "display" => !forced,
                    "clip-path" => copy.purpose.clipped(),
                    _ => false,
                };
            }
            if local.starts_with("on") {
                return false;
            }
            match local {
                "style" | "class" | "visibility" | "opacity" | "filter" | "mask" => false,
                "display" => !forced,
                "transform" => {
                    !is_target && !(copy.purpose == Purpose::TextCells && copy.forced.contains(&id))
                }
                "clip-path" => copy.purpose.clipped(),
                "marker" | "marker-start" | "marker-mid" | "marker-end" => copy.purpose.markers(),
                "x" | "y" | "dx" | "dy" | "rotate" => {
                    !(copy.purpose == Purpose::Text && matches!(tag, "text" | "tspan" | "tref"))
                }
                _ => true,
            }
        };
        out.push('<');
        out.push_str(element);
        if let Some(index) = serial {
            write_attr(out, "id", &format!("hit{index}"));
        }
        if stand_in {
            let [x, y, w, h] = self.svg_positioning_rectangle(id, copy.outer);
            for (name, value) in [("x", x), ("y", y), ("width", w), ("height", h)] {
                write_attr(out, name, &value.to_string());
            }
        }
        let presented = self.svg_rendered_attributes(id, attrs, Some(copy.outer));
        for attr in presented.iter() {
            let local: &str = &attr.name.local;
            if stand_in && matches!(local, "x" | "y" | "width" | "height") {
                continue;
            }

            if attr.name.ns == ns!(xml) && local == "space" {
                write_attr(out, "xml:space", &attr.value);
                continue;
            }
            if !xml_name(local) || !keep_attr(local) {
                continue;
            }
            if local == "font-size" {
                continue;
            }
            // `href` is the local name of both `href` and the legacy
            // `xlink:href` (SVG 2 linking.html#XLinkRefAttrs).
            let value =
                if matches!(tag, "text" | "tspan") && matches!(local, "x" | "y" | "dx" | "dy") {
                    self.svg_text_positions(id, local, &attr.value, Some(copy.outer))
                        .into_owned()
                } else if SVG_PRESENTATION_PROPERTIES.contains(&local) {
                    self.resolve_vars(id, &attr.value)
                } else if GEOMETRY_LENGTH_ATTRIBUTES.contains(&local) {
                    self.usvg_length(id, &attr.value).into_owned()
                } else {
                    attr.value.to_string()
                };
            write_attr(out, local, &value);
        }
        let mut style = String::new();
        if !stand_in || hits {
            for (property, value) in self.svg_element_declarations(id) {
                if stand_in
                    && !matches!(
                        property.as_str(),
                        "transform"
                            | "transform-origin"
                            | "transform-box"
                            | "translate"
                            | "scale"
                            | "rotate"
                            | "clip-path"
                    )
                {
                    continue;
                }
                let keep = match property.as_str() {
                    "pointer-events" | "cursor" | "fill-opacity" | "stroke-opacity" if hits => {
                        false
                    }
                    "font-size" => false,
                    "visibility" | "opacity" | "filter" | "mask" => false,
                    "display" => !forced,
                    "transform" | "transform-origin" | "transform-box" | "translate" | "rotate"
                    | "scale" => {
                        !is_target
                            && !(copy.purpose == Purpose::TextCells && copy.forced.contains(&id))
                    }
                    "clip-path" => copy.purpose.clipped(),
                    "marker" | "marker-start" | "marker-mid" | "marker-end" => {
                        copy.purpose.markers()
                    }
                    _ => true,
                };
                if keep {
                    push_declaration(&mut style, &property, &value);
                }
            }
        }
        if !is_target
            && (copy.purpose != Purpose::TextCells || !copy.forced.contains(&id))
            && (!stand_in || hits)
        {
            self.svg_project_transform(id, Some(copy.outer), &mut style);
        }
        if hits
            && !stand_in
            && matches!(
                tag,
                "rect" | "circle" | "ellipse" | "line" | "path" | "polygon" | "polyline"
            )
        {
            // Geometry exists for fill and stroke pointer values even if
            // the corresponding paint is none. In the unpainted case the
            // renderer would otherwise discard the rule or stroke style.
            let mode = hit::PointerEvents::of(self, id);
            if mode.force_fill() {
                push_declaration(&mut style, "fill", "#000");
            }
            if mode.force_stroke() {
                push_declaration(&mut style, "stroke", "#000");
            }
        }
        self.push_computed_font_size(id, &mut style);
        if is_target {
            if copy.hide_others {
                push_declaration(&mut style, "visibility", "visible");
            }
            if copy.purpose == Purpose::Path {
                push_declaration(&mut style, "fill", "#000");
                push_declaration(&mut style, "stroke", "#000");
            }
        }
        if !style.is_empty() {
            write_attr(out, "style", &style);
        }
        out.push('>');
        if !stand_in {
            for child in self.child_iter(id) {
                self.write_svg_geometry_copy(child, copy, text_content, out);
            }
        }
        out.push_str("</");
        out.push_str(element);
        out.push('>');
    }

    /// The elements a geometry document's copy references by fragment
    /// (`href` targets and `url(#…)` paint servers, markers and clip paths),
    /// transitively, serialized as the image pipeline paints them. They are
    /// placed in `<defs>`, where usvg resolves but does not render them.
    fn svg_geometry_resources(&self, scope_node: NodeId, body: &str) -> String {
        let scope = self.tree_scope(scope_node);
        let mut queue = std::collections::VecDeque::new();
        collect_fragment_references(body, &mut queue);
        let mut seen = HashSet::new();
        let mut defs = String::new();
        while let Some(fragment) = queue.pop_front() {
            if seen.len() >= MAX_RESOURCES {
                break;
            }
            if !seen.insert(fragment.clone()) {
                continue;
            }
            let Some(node) = self.descendants(scope).find(|&node| {
                self.is_svg_element(node) && self.attr(node, "id") == Some(fragment.as_str())
            }) else {
                continue;
            };
            // CSS Masking 1 #the-clip-path. Text in a clip takes font
            // metrics from the resource's original ancestors. A use
            // instance instead inherits through its instance tree.
            let mut refs = SvgImageRefs::new(None);
            let markup = if matches!(
                self.tag_name(node),
                Some(
                    "clipPath"
                        | "mask"
                        | "marker"
                        | "pattern"
                        | "linearGradient"
                        | "radialGradient"
                        | "filter"
                )
            ) {
                self.svg_resource_in_context(node, &mut refs)
            } else {
                self.serialize_svg_for_image_with(node, &mut refs)
            };
            if defs.len() + markup.len() > MAX_RESOURCE_BYTES {
                break;
            }
            collect_fragment_references(&markup, &mut queue);
            defs.push_str(&markup);
        }
        defs
    }
}

struct GeometryCopy {
    /// Positions in the private hit document, in traversal order. IDs in
    /// author markup never address an arbitrary node in the host arena.
    targets: Vec<NodeId>,
    target: NodeId,
    outer: (f64, f64),
    purpose: Purpose,
    /// The target and its ancestors up to the copy root: copied even when
    /// `display: none`, since the queries answer as if they were rendered.
    forced: HashSet<NodeId>,
    /// Hide every character but the target's (a text content child).
    hide_others: bool,
}

fn positive_size(value: f64) -> f64 {
    if value.is_finite() && value > 0.0 {
        value
    } else {
        // usvg requires a positive viewport; percentages of it stay ~0.
        1e-3
    }
}

fn write_attr(out: &mut String, name: &str, value: &str) {
    out.push(' ');
    out.push_str(name);
    out.push_str("=\"");
    out.push_str(&escape_attr(&xml_chars(value)));
    out.push('"');
}

/// Whether HTML parsing produced a name that is also an XML name without a
/// prefix (XML 1.0 §2.3 `Name`, restricted to the characters SVG uses). Others,
/// such as a framework's `:class` or `@click`, cannot affect SVG geometry.
fn xml_name(name: &str) -> bool {
    let mut chars = name.chars();
    chars
        .next()
        .is_some_and(|first| first.is_alphabetic() || first == '_')
        && chars.all(|c| c.is_alphanumeric() || matches!(c, '-' | '_' | '.'))
}

/// Text without the characters XML 1.0 §2.2 excludes from documents.
fn xml_chars(text: &str) -> Cow<'_, str> {
    let excluded = |c: char| {
        (c < ' ' && !matches!(c, '\t' | '\n' | '\r')) || c == '\u{fffe}' || c == '\u{ffff}'
    };
    if text.contains(excluded) {
        Cow::Owned(text.chars().filter(|&c| !excluded(c)).collect())
    } else {
        Cow::Borrowed(text)
    }
}

fn push_declaration(style: &mut String, name: &str, value: &str) {
    if value.trim().is_empty() {
        return;
    }
    style.push_str(name);
    style.push(':');
    style.push_str(value.trim());
    style.push(';');
}

/// Split a CSS declaration block into lower-cased property names and values,
/// respecting quotes and parentheses. Custom properties are skipped: the
/// values that use them were already substituted.
fn style_declarations(style: &str) -> Vec<(String, String)> {
    let mut declarations = Vec::new();
    let mut start = 0;
    let mut depth = 0usize;
    let mut quote = None;
    let bytes = style.as_bytes();
    let mut push = |text: &str| {
        if let Some((name, value)) = text.split_once(':') {
            let name = name.trim().to_ascii_lowercase();
            let value = value.trim();
            if !name.is_empty() && !name.starts_with("--") && !value.is_empty() {
                declarations.push((name, value.to_string()));
            }
        }
    };
    for (index, &byte) in bytes.iter().enumerate() {
        match (quote, byte) {
            (Some(q), _) if byte == q => quote = None,
            (Some(_), _) => {}
            (None, b'"' | b'\'') => quote = Some(byte),
            (None, b'(') => depth += 1,
            (None, b')') => depth = depth.saturating_sub(1),
            (None, b';') if depth == 0 => {
                push(&style[start..index]);
                start = index + 1;
            }
            _ => {}
        }
    }
    push(&style[start..]);
    declarations
}

/// Fragment identifiers referenced as `url(#id)` (with optional raw or
/// XML-escaped quotes) or as `href="#id"` in serialized SVG markup.
fn collect_fragment_references(markup: &str, out: &mut std::collections::VecDeque<String>) {
    let mut rest = markup;
    while let Some(index) = rest.find("url(") {
        rest = &rest[index + 4..];
        let mut value = rest.trim_start();
        for quote in ["&quot;", "&apos;", "&#39;", "\"", "'"] {
            if let Some(stripped) = value.strip_prefix(quote) {
                value = stripped;
                break;
            }
        }
        if let Some(fragment) = value.strip_prefix('#') {
            let end = fragment
                .find(|c: char| matches!(c, ')' | '"' | '\'' | '&') || c.is_whitespace())
                .unwrap_or(fragment.len());
            if end > 0 {
                out.push_back(fragment[..end].to_string());
            }
        }
    }
    let mut rest = markup;
    while let Some(index) = rest.find("href=\"#") {
        rest = &rest[index + 7..];
        let end = rest.find('"').unwrap_or(rest.len());
        if end > 0 {
            out.push_back(rest[..end].to_string());
        }
    }
}

fn parse_svg_transform(value: &str) -> Option<Affine> {
    let transform: svgtypes::Transform = value.parse().ok()?;
    let affine = Affine::new([
        transform.a,
        transform.b,
        transform.c,
        transform.d,
        transform.e,
        transform.f,
    ]);
    affine
        .as_coeffs()
        .iter()
        .all(|v| v.is_finite())
        .then_some(affine)
}

/// SVG 2 coords.html#ComputingAViewportsTransform.
fn view_box_transform(
    view_box: svgtypes::ViewBox,
    aspect: svgtypes::AspectRatio,
    viewport: (f64, f64),
) -> Affine {
    use svgtypes::Align;
    let (width, height) = viewport;
    let mut scale_x = width / view_box.w;
    let mut scale_y = height / view_box.h;
    if aspect.align != Align::None {
        let scale = if aspect.slice {
            scale_x.max(scale_y)
        } else {
            scale_x.min(scale_y)
        };
        scale_x = scale;
        scale_y = scale;
    }
    let mut translate_x = -view_box.x * scale_x;
    let mut translate_y = -view_box.y * scale_y;
    let free_x = width - view_box.w * scale_x;
    let free_y = height - view_box.h * scale_y;
    match aspect.align {
        Align::XMidYMin | Align::XMidYMid | Align::XMidYMax => translate_x += free_x / 2.0,
        Align::XMaxYMin | Align::XMaxYMid | Align::XMaxYMax => translate_x += free_x,
        _ => {}
    }
    match aspect.align {
        Align::XMinYMid | Align::XMidYMid | Align::XMaxYMid => translate_y += free_y / 2.0,
        Align::XMinYMax | Align::XMidYMax | Align::XMaxYMax => translate_y += free_y,
        _ => {}
    }
    Affine::new([scale_x, 0.0, 0.0, scale_y, translate_x, translate_y])
}

fn to_affine(transform: usvg::Transform) -> Affine {
    Affine::new([
        f64::from(transform.sx),
        f64::from(transform.ky),
        f64::from(transform.kx),
        f64::from(transform.sy),
        f64::from(transform.tx),
        f64::from(transform.ty),
    ])
}

fn to_rect(rect: usvg::Rect) -> Rect {
    Rect::new(
        f64::from(rect.left()),
        f64::from(rect.top()),
        f64::from(rect.right()),
        f64::from(rect.bottom()),
    )
}

fn union(a: Option<Rect>, b: Option<Rect>) -> Option<Rect> {
    match (a, b) {
        (Some(a), Some(b)) => Some(a.union(b)),
        (a, b) => a.or(b),
    }
}

/// The bounding rectangle of `rect` mapped through `transform`.
fn transformed_rect(rect: usvg::Rect, transform: usvg::Transform) -> Option<Rect> {
    if transform.is_identity() {
        return Some(to_rect(rect));
    }
    Some(to_affine(transform).transform_rect_bbox(to_rect(rect)))
}

/// The tight bounds of path data mapped through `transform`: transforming
/// the curves first keeps a rotated curve's box tight, as the definition of
/// a bounding box requires.
fn path_bounds(data: &usvg::tiny_skia_path::Path, transform: usvg::Transform) -> Option<Rect> {
    if transform.is_identity() {
        return data.compute_tight_bounds().map(to_rect);
    }
    data.clone()
        .transform(transform)?
        .compute_tight_bounds()
        .map(to_rect)
}

/// The bounding box algorithm (SVG 2 coords.html#BoundingBoxes) over the
/// converted subtree of `group`, in the coordinate space `transform` maps to.
fn group_box(
    group: &usvg::Group,
    fontdb: &usvg::fontdb::Database,
    transform: usvg::Transform,
    options: BoundingBoxOptions,
    host: &dyn Fn() -> usvg::Transform,
) -> Option<Rect> {
    let mut result = None;
    for child in group.children() {
        result = union(result, node_box(child, fontdb, transform, options, host));
    }
    if options.clipped
        && let Some(clip) = group.clip_path()
        && let Some(result_rect) = result
    {
        let clip_transform = transform.pre_concat(clip.transform());
        result = Some(
            match group_box(
                clip.root(),
                fontdb,
                clip_transform,
                BoundingBoxOptions::OBJECT,
                host,
            ) {
                Some(clip_rect) => {
                    let x0 = result_rect.x0.max(clip_rect.x0);
                    let y0 = result_rect.y0.max(clip_rect.y0);
                    Rect::new(
                        x0,
                        y0,
                        result_rect.x1.min(clip_rect.x1).max(x0),
                        result_rect.y1.min(clip_rect.y1).max(y0),
                    )
                }
                None => Rect::new(
                    result_rect.x0,
                    result_rect.y0,
                    result_rect.x0,
                    result_rect.y0,
                ),
            },
        );
    }
    result
}

/// SVG 2 #BoundingBoxes. Ignore the dash pattern. Rotating the
/// containing rectangle would overestimate a slanted path, so transform
/// the outline before taking its tight bounds.
fn stroke_bounds(
    path: &usvg::Path,
    stroke: &usvg::Stroke,
    transform: usvg::Transform,
    host: &dyn Fn() -> usvg::Transform,
) -> Option<Rect> {
    if !stroke.non_scaling() && !transform.has_skew() {
        return path
            .stroke_bounding_box()
            .and_then(|bounds| transformed_rect(bounds, transform));
    }
    let mut pen = stroke.to_tiny_skia();
    pen.dash = None;
    if stroke.non_scaling() {
        let to_host = host();
        let center = path
            .data()
            .clone()
            .transform(to_host.pre_concat(transform))?;
        path_bounds(&center.stroke(&pen, 1.)?, to_host.invert()?)
    } else {
        path_bounds(&path.data().stroke(&pen, 1.)?, transform)
    }
}

fn node_box(
    node: &usvg::Node,
    fontdb: &usvg::fontdb::Database,
    transform: usvg::Transform,
    options: BoundingBoxOptions,
    host: &dyn Fn() -> usvg::Transform,
) -> Option<Rect> {
    match node {
        usvg::Node::Group(group) => group_box(
            group,
            fontdb,
            transform.pre_concat(group.transform()),
            options,
            host,
        ),
        usvg::Node::Path(path) => {
            let mut result = None;
            if options.fill {
                result = path_bounds(path.data(), transform);
            }
            if options.stroke
                && let Some(pen) = path.stroke()
            {
                result = union(result, stroke_bounds(path, pen, transform, host));
            }
            result
        }
        usvg::Node::Text(text) => text_box(text, fontdb, transform, options),
        usvg::Node::Image(image) => transformed_rect(image.bounding_box(), transform),
    }
}

fn first_path(
    group: &usvg::Group,
    transform: usvg::Transform,
) -> Option<(&usvg::Path, usvg::Transform)> {
    group.children().iter().find_map(|child| match child {
        usvg::Node::Path(path) => Some((path.as_ref(), transform)),
        usvg::Node::Group(inner) => first_path(inner, transform.pre_concat(inner.transform())),
        _ => None,
    })
}

fn first_text(group: &usvg::Group) -> Option<&usvg::Text> {
    group.children().iter().find_map(|child| match child {
        usvg::Node::Text(text) => Some(text.as_ref()),
        usvg::Node::Group(inner) => first_text(inner),
        _ => None,
    })
}

fn first_positioned_text(
    group: &usvg::Group,
    transform: usvg::Transform,
) -> Option<(&usvg::Text, usvg::Transform)> {
    group.children().iter().find_map(|child| match child {
        usvg::Node::Text(text) => Some((text.as_ref(), transform)),
        usvg::Node::Group(inner) => {
            first_positioned_text(inner, transform.pre_concat(inner.transform()))
        }
        _ => None,
    })
}

/// One typographic character of a laid-out text element: the glyph cluster
/// usvg positioned, in logical order.
struct Cluster {
    /// Whether its span is visible: the geometry document hides every
    /// character outside the queried element.
    visible: bool,
    /// Its origin on the baseline, in user units, with any rotation.
    origin: usvg::Transform,
    /// Its advance in the inline direction, including letter and word
    /// spacing, in user units.
    advance: f64,
    ascent: f64,
    descent: f64,
    /// Half the span's stroke width, when it is stroked.
    stroke: f64,
}

#[derive(Clone, Copy)]
struct FaceMetrics {
    units_per_em: f64,
    ascent: f64,
    descent: f64,
}

/// The clusters of a laid-out text element. usvg's shaping gives each
/// cluster's text to its last glyph and an empty string to the others. A
/// cluster's advance is the distance to the next cluster's origin when that
/// continues the same line (it then includes kerning and spacing); at the
/// end of a line or text chunk it is the sum of its glyphs' advances.
fn text_clusters(text: &usvg::Text, fontdb: &usvg::fontdb::Database) -> Vec<Cluster> {
    use skrifa::MetadataProvider;
    let mut faces: std::collections::HashMap<usvg::fontdb::ID, Option<FaceMetrics>> =
        std::collections::HashMap::new();
    let mut clusters = Vec::new();
    // Ends of the clusters' glyph advances, kept apart from `Cluster` until
    // the line continuity of each cluster is known.
    let mut own_advances = Vec::new();
    for span in text.layouted() {
        let stroke = span
            .stroke
            .as_ref()
            .map_or(0.0, |stroke| f64::from(stroke.width().get()) / 2.0);
        let mut pending: Option<(usvg::Transform, f64, FaceMetrics, f64)> = None;
        for glyph in &span.positioned_glyphs {
            let font_size = f64::from(glyph.font_size());
            let measured = fontdb
                .with_face_data(glyph.font, |data, index| {
                    let font = skrifa::FontRef::from_index(data, index).ok()?;
                    let location = font.axes().location(
                        span.variations
                            .iter()
                            .map(|variation| (skrifa::Tag::new(&variation.tag), variation.value)),
                    );
                    let size = skrifa::instance::Size::unscaled();
                    let metrics = font.metrics(size, &location);
                    let advance = font
                        .glyph_metrics(size, &location)
                        .advance_width(skrifa::GlyphId::from(glyph.id))
                        .unwrap_or(0.0);
                    Some((
                        FaceMetrics {
                            units_per_em: f64::from(metrics.units_per_em),
                            ascent: f64::from(metrics.ascent),
                            descent: f64::from(metrics.descent),
                        },
                        f64::from(advance),
                    ))
                })
                .flatten();
            let face = *faces
                .entry(glyph.font)
                .or_insert_with(|| measured.map(|(face, _)| face));
            let Some(face) = face.filter(|face| face.units_per_em > 0.0) else {
                continue;
            };
            let scale = font_size / face.units_per_em;
            let advance = measured.map_or(0.0, |(_, advance)| advance) * scale;
            let entry = pending.get_or_insert_with(|| {
                // SVG 2 #BoundingBoxes: glyph cells use the full advance
                // and em box. Divide out the exact scale in the glyph's
                // f32 transform. Multiplying by a rounded reciprocal also
                // scales untransformed cells (e.g. 30px / 1000 units).
                let mut origin = glyph.transform();
                let factor = glyph.font_size() / face.units_per_em as f32;
                if factor > 0. {
                    origin.sx /= factor;
                    origin.sy /= factor;
                    origin.kx /= factor;
                    origin.ky /= factor;
                }
                (origin, 0., face, scale)
            });
            entry.1 += advance;
            if !glyph.text.is_empty() {
                let (origin, own, face, scale) = *entry;
                clusters.push(Cluster {
                    visible: span.visible,
                    origin,
                    advance: own,
                    ascent: face.ascent * scale,
                    descent: face.descent * scale,
                    stroke,
                });
                own_advances.push(own);
                pending = None;
            }
        }
    }
    for index in 0..clusters.len() {
        let continued = clusters.get(index + 1).and_then(|next| {
            let inverse = clusters[index].origin.invert()?;
            let mut point = usvg::tiny_skia_path::Point::from_xy(next.origin.tx, next.origin.ty);
            inverse.map_point(&mut point);
            let (along, across) = (f64::from(point.x), f64::from(point.y));
            (across.abs() < 1e-3 && along > -1e-3).then_some(along.max(0.0))
        });
        clusters[index].advance = continued.unwrap_or(own_advances[index]);
    }
    clusters
}

/// SVG 2 coords.html#BoundingBoxes for text: each glyph occupies its full
/// glyph cell (its advance by the font's ascent and descent). With `stroke`,
/// each cell grows by half its span's stroke width.
fn text_box(
    text: &usvg::Text,
    fontdb: &usvg::fontdb::Database,
    transform: usvg::Transform,
    options: BoundingBoxOptions,
) -> Option<Rect> {
    let mut result = None;
    for cluster in text_clusters(text, fontdb)
        .iter()
        .filter(|cluster| cluster.visible)
    {
        let inflate = if options.stroke { cluster.stroke } else { 0.0 };
        if !options.fill && inflate == 0.0 {
            continue;
        }
        let cell = Rect::new(
            -inflate,
            -cluster.ascent - inflate,
            cluster.advance + inflate,
            -cluster.descent + inflate,
        );
        let mapped = to_affine(transform.pre_concat(cluster.origin)).transform_rect_bbox(cell);
        result = union(result, Some(mapped));
    }
    result
}

/// The visible typographic characters of a laid-out text element (the copy
/// hides every other character) with their advances. The geometry document
/// drops positioning attributes, so the characters follow one another.
fn text_metrics(text: &usvg::Text) -> TextMetrics {
    let (characters, indexed) = indexed_text_clusters(text);
    let clusters = indexed
        .into_iter()
        .filter(|(_, _, cluster)| {
            // #getSubStringLength assigns a cluster's advance only to its
            // first character in document order. A tspan containing just a
            // later character still shares its extent, but not its advance.
            let chunk = &text.chunks()[cluster.chunk_index];
            let byte = cluster.source_range.start;
            let spans = chunk.spans();
            let span = spans.partition_point(|span| span.end() <= byte);
            spans
                .get(span)
                .is_some_and(|span| span.is_visible() && span.start() <= byte)
        })
        .map(|(first, _, cluster)| (first, f64::from(cluster.advance)))
        .collect();
    TextMetrics {
        characters,
        clusters,
    }
}

/// SVG 2 #TextLayoutAlgorithm marks discarded soft hyphens and bidi controls
/// non-addressable. usvg has already collapsed and trimmed whitespace and
/// removed display:none descendants from each source chunk.
fn svg_addressable_character(character: char) -> bool {
    !matches!(character, '\u{00ad}' | '\u{061c}' | '\u{200e}' | '\u{200f}'
        | '\u{202a}'..='\u{202e}' | '\u{2066}'..='\u{2069}')
}

/// Map the shaper's logical source ranges to the queried element's addressable
/// UTF-16 indices. Ranges are indexed before bidi reordering; a cluster crossing
/// a queried tspan boundary still supplies the cell of its included characters.
/// Prefixes are retained only at cluster boundaries: one source scan, then
/// logarithmic lookups, without an allocation per UTF-16 code unit.
fn indexed_text_clusters(
    text: &usvg::Text,
) -> (u32, Vec<(u32, u32, &usvg::layout::PositionedCluster)>) {
    let mut clusters: Vec<_> = text
        .layouted()
        .iter()
        .flat_map(|span| &span.positioned_clusters)
        .filter(|cluster| {
            text.chunks()
                .get(cluster.chunk_index)
                .and_then(|chunk| chunk.text().get(cluster.source_range.clone()))
                .is_some()
        })
        .collect();
    clusters.sort_by_key(|cluster| (cluster.chunk_index, cluster.source_range.start));
    let mut prefixes: Vec<_> = clusters
        .iter()
        .flat_map(|cluster| {
            [
                (cluster.chunk_index, cluster.source_range.start, 0u32),
                (cluster.chunk_index, cluster.source_range.end, 0u32),
            ]
        })
        .collect();
    prefixes.sort_unstable_by_key(|&(chunk, byte, _)| (chunk, byte));
    prefixes.dedup_by_key(|entry| (entry.0, entry.1));
    let mut next_prefix = 0;
    let mut characters = 0u32;
    for (chunk_index, chunk) in text.chunks().iter().enumerate() {
        let spans = chunk.spans();
        let mut span_index = 0;
        for (byte, character) in chunk.text().char_indices() {
            while next_prefix < prefixes.len()
                && (prefixes[next_prefix].0, prefixes[next_prefix].1) <= (chunk_index, byte)
            {
                prefixes[next_prefix].2 = characters;
                next_prefix += 1;
            }
            while span_index < spans.len() && spans[span_index].end() <= byte {
                span_index += 1;
            }
            if spans
                .get(span_index)
                .is_some_and(|span| span.is_visible() && span.start() <= byte && byte < span.end())
                && svg_addressable_character(character)
            {
                characters = characters.saturating_add(character.len_utf16() as u32);
            }
        }
        while next_prefix < prefixes.len() && prefixes[next_prefix].0 <= chunk_index {
            prefixes[next_prefix].2 = characters;
            next_prefix += 1;
        }
    }
    let prefix = |chunk, byte| {
        prefixes
            .binary_search_by_key(&(chunk, byte), |&(chunk, byte, _)| (chunk, byte))
            .ok()
            .map(|index| prefixes[index].2)
    };
    let indexed = clusters
        .into_iter()
        .filter_map(|cluster| {
            let first = prefix(cluster.chunk_index, cluster.source_range.start)?;
            let last = prefix(cluster.chunk_index, cluster.source_range.end)?;
            (last > first).then_some((first, last, cluster))
        })
        .collect();
    (characters, indexed)
}

/// The group a clip or mask document applies its resource to.
const RESOURCE_TARGET_ID: &str = "trust-svg-resource-target";
/// The filter converting a `linearRGB` luminance mask's content to alpha.
const LINEAR_LUMINANCE_ID: &str = "trust-svg-linear-luminance";

/// CSS Masking 1 #ClipPathElement: a `clipPath` element with its inherited
/// context and the resources it references, ready to be resolved for any
/// referencing box. It holds markup, not DOM references, so painting can
/// resolve it without the document (the terminal adapter keeps it in its
/// stylesheet-free paint model).
#[derive(Clone, Debug, PartialEq)]
pub(crate) struct SvgClipSource {
    defs: String,
    id: String,
    fonts: u64,
}

/// Whether `id` can be written in an unquoted `url(#…)`.
fn plain_fragment(id: &str) -> bool {
    !id.is_empty()
        && id
            .chars()
            .all(|c| c.is_alphanumeric() || matches!(c, '-' | '_' | '.' | ':'))
}

impl SvgClipSource {
    /// The clipping region for a referencing box whose border box is
    /// `bbox` (its object bounding box, and the origin of its user space),
    /// in the box's coordinate system: the union of the `clipPath`
    /// children's silhouettes, each by its own `clip-rule`, intersected
    /// with any `clip-path` on the `clipPath` (#ClipPathElement). `None`
    /// when the reference is invalid, which applies no clipping.
    pub(crate) fn geometry(
        &self,
        bbox: crate::render::CssRect,
        zoom: f32,
    ) -> Option<crate::render::ClipGeometry> {
        // CSS Masking 1 #ClipPathElement and CSS Viewport 1 #zoom-property.
        // Resolve resources in local user units, then map the entire result
        // to CSS paint coordinates. Object-bounding-box units scale exactly
        // once while transforms and fixed distances receive the same zoom.
        if !zoom.is_finite() || zoom <= 0. {
            return None;
        }
        let (width, height) = (
            f64::from(bbox.width / zoom).max(0.0),
            f64::from(bbox.height / zoom).max(0.0),
        );
        let (view_width, view_height) = (width.max(1e-3), height.max(1e-3));
        let markup = format!(
            "<svg xmlns=\"{SVG_NS}\" xmlns:xlink=\"http://www.w3.org/1999/xlink\" \
             width=\"{view_width}\" height=\"{view_height}\" \
             viewBox=\"0 0 {view_width} {view_height}\"><defs>{}</defs>\
             <g id=\"{RESOURCE_TARGET_ID}\" clip-path=\"url(#{})\">\
             <rect width=\"{view_width}\" height=\"{view_height}\"/></g></svg>",
            self.defs, self.id
        );
        let tree = crate::img::document_svg_geometry_tree(&markup, self.fonts, false)?;
        // usvg does not render an element whose clipPath has no children
        // (or is otherwise in error): "An empty clipping path will
        // completely clip away the element that had the 'clip-path' property
        // applied" (#ClipPathElement).
        let Some(usvg::Node::Group(group)) = tree.node_by_id(RESOURCE_TARGET_ID) else {
            return Some(crate::render::ClipGeometry::Union(Vec::new()));
        };
        let Some(clip) = group.clip_path() else {
            return Some(crate::render::ClipGeometry::Union(Vec::new()));
        };
        Some(clip_geometry(
            clip,
            usvg::Transform::from_translate(bbox.x, bbox.y).pre_scale(zoom, zoom),
        ))
    }
}

/// resvg's clip-path rendering order: the clip's own transform (including
/// `clipPathUnits="objectBoundingBox"`) maps its children, each child group
/// its own transform and clip, and a `clip-path` on the `clipPath` itself
/// intersects in the referencing element's space.
fn clip_geometry(clip: &usvg::ClipPath, transform: usvg::Transform) -> crate::render::ClipGeometry {
    use crate::render::ClipGeometry;
    let content = clip_group_geometry(clip.root(), transform.pre_concat(clip.transform()));
    match clip.clip_path() {
        Some(nested) => ClipGeometry::Intersection(vec![content, clip_geometry(nested, transform)]),
        None => content,
    }
}

fn clip_group_geometry(
    group: &usvg::Group,
    transform: usvg::Transform,
) -> crate::render::ClipGeometry {
    use crate::render::{ClipGeometry, PathElement};
    let mut parts = Vec::new();
    for child in group.children() {
        match child {
            usvg::Node::Path(path) => {
                let point = |p: usvg::tiny_skia_path::Point| {
                    let mut p = p;
                    transform.map_point(&mut p);
                    crate::core::CssPoint::new(p.x, p.y)
                };
                let mut elements = Vec::new();
                for segment in path.data().segments() {
                    use usvg::tiny_skia_path::PathSegment;
                    elements.push(match segment {
                        PathSegment::MoveTo(p) => PathElement::MoveTo(point(p)),
                        PathSegment::LineTo(p) => PathElement::LineTo(point(p)),
                        PathSegment::QuadTo(c, p) => PathElement::QuadTo(point(c), point(p)),
                        PathSegment::CubicTo(a, b, p) => {
                            PathElement::CurveTo(point(a), point(b), point(p))
                        }
                        PathSegment::Close => PathElement::Close,
                    });
                }
                // usvg carries a clip child's `clip-rule` as its fill rule.
                let evenodd = path
                    .fill()
                    .is_some_and(|fill| fill.rule() == usvg::FillRule::EvenOdd);
                parts.push(ClipGeometry::Path { elements, evenodd });
            }
            usvg::Node::Text(text) => {
                if let ClipGeometry::Union(text_parts) =
                    clip_group_geometry(text.flattened(), transform)
                {
                    parts.extend(text_parts);
                }
            }
            usvg::Node::Group(child) => {
                let transform = transform.pre_concat(child.transform());
                let geometry = clip_group_geometry(child, transform);
                parts.push(match child.clip_path() {
                    // A clipped child is clipped before it is OR'ed in.
                    Some(clip) => {
                        ClipGeometry::Intersection(vec![geometry, clip_geometry(clip, transform)])
                    }
                    None => geometry,
                });
            }
            usvg::Node::Image(_) => {}
        }
    }
    ClipGeometry::Union(parts)
}

/// Which `mask-mode` the referencing element uses for a `<mask-source>`
/// (CSS Masking 1 #the-mask-mode): `None` is `match-source`.
pub(crate) type MaskModeOverride = Option<bool>;

impl Dom {
    /// The markup of `resource` (an SVG resource element) for a standalone
    /// document: wrapped in groups carrying the inherited properties of its
    /// SVG ancestors, followed by the resources it references.
    pub(super) fn svg_effect_resource_markup(
        &self,
        resource: NodeId,
        images: &mut SvgImageRefs,
    ) -> (String, String) {
        let body = self.svg_resource_in_context(resource, images);
        let defs = self.svg_geometry_resources(resource, &body);
        (body, defs)
    }

    fn svg_resource_in_context(&self, resource: NodeId, images: &mut SvgImageRefs) -> String {
        let mut chain = Vec::new();
        let mut current = self.svg_parent(resource);
        while let Some(node) = current {
            chain.push(node);
            current = self.svg_parent(node);
        }
        chain.reverse();
        let mut body = String::new();
        for &ancestor in &chain {
            body.push_str("<g");
            self.write_svg_inherited_context(ancestor, Purpose::Path, &mut body);
            body.push('>');
        }
        body.push_str(&self.serialize_svg_for_image_with(resource, images));
        for _ in &chain {
            body.push_str("</g>");
        }
        body
    }

    /// CSS Masking 1 #the-clip-path `<clip-source>`: `clip` (a `clipPath`
    /// element) as a document fragment resolvable for any referencing box.
    pub(crate) fn svg_clip_source(&self, clip: NodeId) -> Option<SvgClipSource> {
        if !self.is_svg_element(clip) || self.tag_name(clip) != Some("clipPath") {
            return None;
        }
        let id = self.attr(clip, "id")?.to_string();
        if !plain_fragment(&id) {
            return None;
        }
        let (body, defs) = self.svg_effect_resource_markup(clip, &mut SvgImageRefs::new(None));
        Some(SvgClipSource {
            defs: format!("{defs}{body}"),
            id,
            fonts: self.svg_geometry_fonts(clip),
        })
    }

    /// CSS Masking 1 #the-mask-image `<mask-source>` and #MaskElement: an
    /// image, as a document SVG `data:` URL, whose alpha channel is `mask`'s
    /// mask values for a referencing box with border box `bbox` (its object
    /// bounding box and user space origin) whose painted content lies within
    /// `ink`. Returns the image and the rectangle (in the box's coordinate
    /// system) it covers; outside it the mask is transparent black.
    ///
    /// The mask is applied by the SVG renderer to an opaque white shape whose
    /// object bounding box is `bbox` and whose stroke covers the region, so
    /// the mask's units, region, `mask-type` and content all follow SVG.
    /// When none of the mask's x, y, width and height attributes is given,
    /// its content is not clipped (#MaskElement); the region is then the
    /// painted content's extent. `mode` overrides `mask-type`
    /// (#the-mask-mode).
    pub(crate) fn svg_mask_image(
        &self,
        mask: NodeId,
        bbox: crate::render::CssRect,
        ink: crate::render::CssRect,
        mode: MaskModeOverride,
        page: Option<&url::Url>,
    ) -> Option<(String, crate::render::CssRect)> {
        if !self.is_svg_element(mask) || self.tag_name(mask) != Some("mask") {
            return None;
        }
        let id = self.attr(mask, "id")?.to_string();
        if !plain_fragment(&id) {
            return None;
        }
        let mut images = SvgImageRefs::new(page);
        let (body, defs) = self.svg_effect_resource_markup(mask, &mut images);
        // Ink and region in the box's user space (origin at its border box).
        let local_ink =
            crate::render::CssRect::new(ink.x - bbox.x, ink.y - bbox.y, ink.width, ink.height);
        let unclipped = ["x", "y", "width", "height"]
            .iter()
            .all(|name| self.attr(mask, name).is_none());
        let mut edits: Vec<(&str, Option<String>)> = Vec::new();
        if unclipped {
            edits.extend([
                ("maskUnits", Some("userSpaceOnUse".to_string())),
                ("x", Some(local_ink.x.to_string())),
                ("y", Some(local_ink.y.to_string())),
                ("width", Some(local_ink.width.max(0.0).to_string())),
                ("height", Some(local_ink.height.max(0.0).to_string())),
            ]);
        }
        // #MaskValues step 1: a luminance mask whose `mask` element computes
        // `color-interpolation: linearRGB` takes the luminance of linear-light
        // color values. The SVG renderer computes luminance from sRGB values,
        // so convert inside the mask instead: its content, wrapped in a
        // linearRGB luminance-to-alpha filter whose alpha is multiplied by the
        // content's own, is then used as an alpha mask. The matrix is written
        // out: resvg's `luminanceToAlpha` keeps SVG 1.1's rounded 0.2125,
        // 0.7154, 0.0721 rather than Filter Effects 1 #feColorMatrixElement's.
        let luminance = mode.unwrap_or_else(|| {
            !self
                .svg_property(mask, "mask-type", false)
                .is_some_and(|value| value.trim().eq_ignore_ascii_case("alpha"))
        });
        let linear = luminance
            && self
                .svg_property(mask, "color-interpolation", true)
                .is_some_and(|value| value.trim().eq_ignore_ascii_case("linearRGB"));
        let mask_type = if linear {
            Some("alpha")
        } else {
            mode.map(|luminance| if luminance { "luminance" } else { "alpha" })
        };
        if let Some(mask_type) = mask_type {
            edits.push(("mask-type", Some(mask_type.to_string())));
        }
        let mut body = rewrite_first_start_tag(&body, "mask", &edits, mask_type)?;
        let mut defs = defs;
        if linear {
            let open = body.find("<mask")?;
            let content = open + body[open..].find('>')? + 1;
            let close = body.rfind("</mask>")?;
            if close < content {
                return None;
            }
            body.insert_str(close, "</g>");
            body.insert_str(
                content,
                &format!("<g filter=\"url(#{LINEAR_LUMINANCE_ID})\">"),
            );
            defs.push_str(&format!(
                "<filter id=\"{LINEAR_LUMINANCE_ID}\" filterUnits=\"userSpaceOnUse\" \
                 x=\"-1e6\" y=\"-1e6\" width=\"2e6\" height=\"2e6\" \
                 color-interpolation-filters=\"linearRGB\">\
                 <feColorMatrix values=\"0 0 0 0 0 0 0 0 0 0 0 0 0 0 0 \
                 0.2126 0.7152 0.0722 0 0\"/>\
                 <feComposite in2=\"SourceAlpha\" operator=\"arithmetic\" k1=\"1\"/></filter>"
            ));
        }
        let (width, height) = (
            f64::from(bbox.width).max(1e-3),
            f64::from(bbox.height).max(1e-3),
        );
        let document = |view: (f64, f64, f64, f64), stroke: f64| {
            format!(
                "<svg xmlns=\"{SVG_NS}\" xmlns:xlink=\"http://www.w3.org/1999/xlink\" \
                 width=\"{}\" height=\"{}\" viewBox=\"{} {} {} {}\"><defs>{defs}{body}</defs>\
                 <g id=\"{RESOURCE_TARGET_ID}\" mask=\"url(#{id})\"><rect width=\"{width}\" \
                 height=\"{height}\" fill=\"#fff\" stroke=\"#fff\" stroke-width=\"{stroke}\" \
                 stroke-linejoin=\"miter\"/></g></svg>",
                view.2, view.3, view.0, view.1, view.2, view.3
            )
        };
        // Resolve the mask region as the SVG renderer does.
        let probe = document((0.0, 0.0, width, height), 0.0);
        let tree =
            crate::img::document_svg_geometry_tree(&probe, self.svg_geometry_fonts(mask), false)?;
        let Some(usvg::Node::Group(group)) = tree.node_by_id(RESOURCE_TARGET_ID) else {
            return None;
        };
        let region = group.mask()?.rect();
        let region =
            crate::render::CssRect::new(region.x(), region.y(), region.width(), region.height());
        // Only painted content needs masking: bound the image by the ink.
        let covered = crate::render::intersect_css_rect(region, local_ink)?;
        let reach = [
            -covered.x,
            -covered.y,
            covered.x + covered.width - bbox.width,
            covered.y + covered.height - bbox.height,
        ]
        .into_iter()
        .fold(0.0f32, f32::max);
        let stroke = f64::from(reach) * 2.0 + 4.0;
        let svg = document(
            (
                f64::from(covered.x),
                f64::from(covered.y),
                f64::from(covered.width),
                f64::from(covered.height),
            ),
            stroke,
        );
        let url =
            crate::img::document_svg_data_url(&svg, self.svg_geometry_fonts(mask), &images.urls);
        Some((
            url,
            crate::render::CssRect::new(
                covered.x + bbox.x,
                covered.y + bbox.y,
                covered.width,
                covered.height,
            ),
        ))
    }
}

/// Rewrite the first `<tag …>` start tag of serializer output: each edit
/// replaces (or with `None` removes) an attribute, and `style_override`
/// appends a winning `mask-type` declaration to a `style` attribute, which
/// would otherwise outrank the presentation attribute. Attribute values in
/// serializer output are double-quoted and escaped.
fn rewrite_first_start_tag(
    markup: &str,
    tag: &str,
    edits: &[(&str, Option<String>)],
    style_override: Option<&str>,
) -> Option<String> {
    let start = markup.find(&format!("<{tag}"))?;
    let after_name = start + 1 + tag.len();
    let end = after_name + markup[after_name..].find('>')?;
    let self_closing = markup[..end].ends_with('/');
    let attributes_end = if self_closing { end - 1 } else { end };
    let mut attributes: Vec<(String, String)> = Vec::new();
    let mut rest = &markup[after_name..attributes_end];
    loop {
        rest = rest.trim_start();
        let Some(eq) = rest.find('=') else {
            break;
        };
        let name = rest[..eq].trim().to_string();
        let value_start = rest[eq + 1..].find('"')? + eq + 2;
        let value_end = value_start + rest[value_start..].find('"')?;
        attributes.push((name, rest[value_start..value_end].to_string()));
        rest = &rest[value_end + 1..];
    }
    for (name, value) in edits {
        attributes.retain(|(existing, _)| existing != name);
        if let Some(value) = value {
            attributes.push((name.to_string(), escape_attr(value).into_owned()));
        }
    }
    if let Some(mask_type) = style_override
        && let Some((_, style)) = attributes.iter_mut().find(|(name, _)| name == "style")
    {
        style.push_str(";mask-type:");
        style.push_str(mask_type);
    }
    let mut out = String::with_capacity(markup.len() + 64);
    out.push_str(&markup[..after_name]);
    for (name, value) in &attributes {
        out.push(' ');
        out.push_str(name);
        out.push_str("=\"");
        out.push_str(value);
        out.push('"');
    }
    out.push_str(&markup[attributes_end..]);
    Some(out)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn svg_non_scaling_pen_controls_local_point_queries_and_bounds_across_nested_viewports() {
        let dom = Dom::parse_document(
            r##"<svg width="200" height="100" viewBox="0 0 100 50">
          <svg width="90" height="45"><g id="container"><g id="group" transform="scale(2 1)">
          <path id="shape" d="M5 10H40" stroke="red" stroke-width="8" stroke-dasharray="8 8"
            vector-effect="non-scaling-stroke"/>
          <path id="plain" d="M5 10H40" stroke="red" stroke-width="8" stroke-dasharray="8 8"/>
          </g></g></svg></svg>"##,
        );
        let id = |name| dom.get_by_id(name).unwrap();
        let outer = (200., 100.);
        let path = dom.svg_geometry_path(id("shape"), outer);
        assert_eq!(path.total_length(), 35.);
        assert!(path.contains_in_stroke(6., 12.));
        assert!(!path.contains_in_stroke(6., 12.25));
        assert!(!path.contains_in_stroke(8., 10.));
        assert!(path.contains_in_stroke(10., 10.));
        assert!(
            dom.svg_geometry_path(id("plain"), outer)
                .contains_in_stroke(8., 13.)
        );
        let options = BoundingBoxOptions {
            fill: false,
            stroke: true,
            ..BoundingBoxOptions::OBJECT
        };
        assert_eq!(dom.svg_bbox(id("shape"), options, outer), [5., 8., 35., 4.]);
        assert_eq!(dom.svg_bbox(id("plain"), options, outer), [5., 6., 35., 8.]);
        assert_eq!(dom.svg_bbox(id("group"), options, outer), [5., 6., 35., 8.]);
        assert_eq!(
            dom.svg_bbox(id("container"), options, outer),
            [10., 6., 70., 8.]
        );
    }

    #[test]
    fn svg_text_clip_retains_the_resources_own_inherited_font() {
        let dom = Dom::parse_document(
            r##"<svg width="0" height="0">
            <defs style="font-family:ClipFamily;font-size:27px">
            <clipPath id="letters"><text y="28">Ab</text></clipPath></defs></svg>
            <svg id="canvas" width="100" height="100" font-size="9">
            <rect width="100" height="100" clip-path="url(#letters)"/>
            </svg>"##,
        );
        let (markup, _) = dom
            .svg_geometry_document(dom.get_by_id("canvas").unwrap(), Purpose::Hit, (100., 100.))
            .unwrap();
        assert!(
            markup.contains("ClipFamily") && markup.contains("27px"),
            "{markup}"
        );
    }

    #[test]
    fn svg_text_transform_preserves_dom_character_counts_and_grouped_glyph_cells() {
        let dom = Dom::parse_document(
            r#"<svg width="200" height="100" font-family="DejaVu Sans" font-size="24">
            <text id="upper" x="10 40 100" y="35" style="text-transform:uppercase">aßb</text>
            <text id="literal" y="35">ASSB</text>
            <text id="rotated" x="40" y="35" rotate="90" style="text-transform:uppercase">ß</text>
            <g transform="translate(40 35) rotate(90)"><text id="reference">SS</text></g>
            </svg>"#,
        );
        let id = |name| dom.get_by_id(name).unwrap();
        let upper = dom.svg_text_metrics(id("upper"), (200., 100.));
        let literal = dom.svg_text_metrics(id("literal"), (200., 100.));
        assert_eq!(upper.number_of_chars(), 3);
        assert_eq!(literal.number_of_chars(), 4);
        assert!((upper.computed_length() - literal.computed_length()).abs() < 0.01);
        let cell = dom.svg_text_extent(id("upper"), 1, (200., 100.)).unwrap();
        assert!((cell[0] - 40.).abs() < 0.01);
        let b = dom.svg_text_extent(id("upper"), 2, (200., 100.)).unwrap();
        assert!((b[0] - 100.).abs() < 0.01);
        let rotated = dom.svg_text_extent(id("rotated"), 0, (200., 100.)).unwrap();
        assert!(
            rotated[3] > rotated[2],
            "the expanded character rotates as one group: {rotated:?}"
        );
    }

    #[test]
    fn view_box_transform_follows_preserve_aspect_ratio() {
        let view_box: svgtypes::ViewBox = "0 0 100 50".parse().unwrap();
        let meet: svgtypes::AspectRatio = "xMidYMid meet".parse().unwrap();
        let slice: svgtypes::AspectRatio = "xMinYMax slice".parse().unwrap();
        let none: svgtypes::AspectRatio = "none".parse().unwrap();
        // SVG 2 coords.html#ComputingAViewportsTransform.
        assert_eq!(
            view_box_transform(view_box, meet, (200.0, 200.0)).as_coeffs(),
            [2.0, 0.0, 0.0, 2.0, 0.0, 50.0]
        );
        assert_eq!(
            view_box_transform(view_box, slice, (200.0, 200.0)).as_coeffs(),
            [4.0, 0.0, 0.0, 4.0, 0.0, 0.0]
        );
        assert_eq!(
            view_box_transform(view_box, none, (200.0, 200.0)).as_coeffs(),
            [2.0, 0.0, 0.0, 4.0, 0.0, 0.0]
        );
        let shifted: svgtypes::ViewBox = "10 20 100 50".parse().unwrap();
        assert_eq!(
            view_box_transform(shifted, none, (100.0, 50.0)).as_coeffs(),
            [1.0, 0.0, 0.0, 1.0, -10.0, -20.0]
        );
    }

    #[test]
    fn declarations_and_fragment_references_respect_css_syntax() {
        assert_eq!(
            style_declarations("Fill: url('#a;b') ; --x:1;stroke-width:2;;font-family:\"x;y\""),
            vec![
                ("fill".to_owned(), "url('#a;b')".to_owned()),
                ("stroke-width".to_owned(), "2".to_owned()),
                ("font-family".to_owned(), "\"x;y\"".to_owned()),
            ]
        );
        let mut references = std::collections::VecDeque::new();
        collect_fragment_references(
            r##"<use href="#icon"/><path style="marker-end:url(&quot;#arrow&quot;)" fill="url( #grad)"/><a href="https://x/#no"/>"##,
            &mut references,
        );
        assert_eq!(
            references.into_iter().collect::<Vec<_>>(),
            ["arrow", "grad", "icon"]
        );
        assert_eq!(
            parse_svg_transform("translate(10 20) scale(2)").map(|a| a.as_coeffs()),
            Some([2.0, 0.0, 0.0, 2.0, 10.0, 20.0])
        );
        assert!(parse_svg_transform("scale(").is_none());
    }

    #[test]
    fn substring_lengths_sum_whole_typographic_characters() {
        // SVG 2 #__svg__SVGTextContentElement__getSubStringLength: a ligature
        // cluster's advance belongs to its first addressable character.
        let metrics = TextMetrics {
            characters: 4,
            clusters: vec![(0, 5.0), (1, 7.0), (3, 2.0)],
        };
        assert_eq!(metrics.number_of_chars(), 4);
        assert_eq!(metrics.computed_length(), 14.0);
        assert_eq!(metrics.substring_length(1, 1), Some(7.0));
        assert_eq!(metrics.substring_length(2, 1), Some(0.0));
        assert_eq!(metrics.substring_length(0, u32::MAX), Some(14.0));
        assert_eq!(metrics.substring_length(4, 0), None);
        assert_eq!(TextMetrics::empty().substring_length(0, 0), Some(0.0));
    }

    #[test]
    fn svg_lengths_resolve_viewport_units_and_percentages_in_different_spaces() {
        let mut dom = Dom::parse_document(
            r#"<svg width="160" height="120" viewBox="0 0 160 120">
         <svg id="child" x="10vw" y="25vh" width="50" height="50"><rect width="2" height="2"/></svg>
         </svg>"#,
        );
        let id = dom.get_by_id("child").unwrap();
        for (w, h, x, y) in [(800., 600., 80., 150.), (500., 400., 50., 100.)] {
            dom.set_viewport_px(w, h);
            assert_eq!(
                dom.svg_ctm(id, true, (160., 120.)),
                Some([1., 0., 0., 1., x, y])
            );
            assert_eq!(
                dom.svg_length(id, "calc(10vw + 50%)", Axis::X, (160., 120.)),
                Some(x + 80.)
            );
            assert_eq!(dom.svg_length(id, "50%", Axis::Y, (160., 120.)), Some(60.));
            let root = dom.svg_outermost(id).unwrap();
            let markup = dom.svg_render_markup(root, None).unwrap();
            assert!(
                markup.contains(&format!("x=\"{x}\"")) && markup.contains(&format!("y=\"{y}\"")),
                "{markup}"
            );
        }
    }

    #[test]
    fn svg_image_auto_geometry_uses_only_accepted_intrinsic_dimensions() {
        let mut dom = Dom::parse_document(
            r#"<svg width="190" height="160"><g id="parent">
            <image id="pic" x="10%" y="8" href="unused.svg"/></g></svg>"#,
        );
        let image = dom.get_by_id("pic").unwrap();
        let group = dom.get_by_id("parent").unwrap();
        let response=std::sync::Arc::new(crate::page_images::FetchedImage::new(
            200,std::sync::Arc::from(br#"<svg xmlns="http://www.w3.org/2000/svg" width="120" height="80"><rect width="120" height="80"/></svg>"#.as_slice()),
            vec![],None));
        response
            .natural_size(|bytes| {
                crate::img::probe_source_size("https://example.test/test.svg", bytes)
            })
            .unwrap();
        dom.set_current_svg_image(image, Some(response));
        let bounds = |dom: &Dom, node| dom.svg_bbox(node, BoundingBoxOptions::OBJECT, (190., 160.));
        assert_eq!(bounds(&dom, image), [19., 8., 120., 80.]);
        assert_eq!(bounds(&dom, group), [19., 8., 120., 80.]);
        dom.set_attr(image, "width", "60");
        assert_eq!(bounds(&dom, image), [19., 8., 60., 40.]);
        dom.set_attr(image, "style", "width:auto;height:30px");
        assert_eq!(bounds(&dom, image), [19., 8., 45., 30.]);
        dom.set_attr(image, "style", "height:0");
        assert_eq!(bounds(&dom, image), [19., 8., 60., 0.]);
        assert_eq!(
            dom.svg_bbox(
                image,
                BoundingBoxOptions {
                    fill: false,
                    ..BoundingBoxOptions::OBJECT
                },
                (190., 160.)
            ),
            [19., 8., 60., 0.]
        );
    }

    #[test]
    fn svg_geometry_css_projects_the_same_shape_for_dom_and_paint() {
        let mut dom = Dom::parse_document(
            r##"<!doctype html>
            <style>
              #a { --pos: 50%; x:calc(var(--pos) - 10px); y:5%; width:60px; rx:25%; ry:auto }
              #b { cx: 2em; cy: 30px; font-size:10px; r:10%; r:-2px }
              #e { rx:auto; ry:20% }
              #f { x: 4px; y: 3px; width: 10px; height: 6px }
            </style>
            <svg id="root" width="400" height="200" viewBox="0 0 200 100">
              <rect id="a" x="1" y="1" width="50" height="40" ry="2" fill="#e55303"/>
              <circle id="b" cx="3" cy="8" r="2"/>
              <ellipse id="e" cx="60" cy="60" rx="30" ry="15"/>
              <foreignObject id="f" x="1" y="2" width="3" height="4"/>
            </svg>"##,
        );
        let id = |name| dom.get_by_id(name).unwrap();
        let (a, b, e, f, root) = (id("a"), id("b"), id("e"), id("f"), id("root"));
        let outer = (400., 200.);
        let bounds = |dom: &Dom, node| dom.svg_bbox(node, BoundingBoxOptions::OBJECT, outer);
        assert_eq!(bounds(&dom, a), [90., 5., 60., 40.]);
        assert_eq!(bounds(&dom, e), [40., 40., 40., 40.]);
        assert_eq!(bounds(&dom, f), [4., 3., 10., 6.]);
        let [x, y, w, h] = bounds(&dom, b);
        let r = 10. * 2.5_f64.sqrt();
        for (actual, expected) in [x, y, w, h]
            .into_iter()
            .zip([20. - r, 30. - r, 2. * r, 2. * r])
        {
            assert!((actual - expected).abs() < 1e-4, "{actual} vs {expected}");
        }
        // rx is 25% of the 60-unit rectangle. An auto ry uses the
        // same absolute value. The perimeter loses four straight
        // portions and gains four circular quadrants.
        let length = dom.svg_geometry_path(a, outer).total_length();
        let expected = 200. - 8. * 15. + 2. * std::f64::consts::PI * 15.;
        assert!((length - expected).abs() < 0.1, "{length}");
        let (img, _) = dom.svg_image_data(root, None).expect("shape resource");
        let bytes = crate::img::decode_data_url(&img).unwrap();
        let (surface, _) = crate::img::decode(&bytes).expect("geometry paints");
        let rgba = surface.to_rgba8();
        let sample = |x: u32, y: u32| {
            rgba.get_pixel(x * rgba.width() / 200, y * rgba.height() / 100)
                .0
        };
        assert_eq!(sample(110, 25), [229, 83, 3, 255]);
        assert_eq!(sample(5, 5)[3], 0);
        let img = String::from_utf8(bytes).unwrap();
        assert!(img.contains("rx=\"15\""), "{img}");
        assert_eq!(dom.attr(a, "ry"), Some("2"));
        assert_eq!(dom.attr(a, "x"), Some("1"));
        dom.set_attr(a, "style", "x:8px; width:40px; rx:auto; ry:auto");
        assert_eq!(bounds(&dom, a), [8., 5., 40., 40.]);
        assert_eq!(dom.svg_geometry_path(a, outer).total_length(), 160.);
        dom.remove_attr(a, "style");
        assert_eq!(bounds(&dom, a), [90., 5., 60., 40.]);
    }

    #[test]
    fn svg_geometry_missing_invalid_zero_and_recovered_sizes() {
        let dom = Dom::parse_document(
            r##"<!doctype html><svg width="200" height="100">
          <rect id="zero" x="5" y="6" width="0" height="10"/>
          <rect id="calc" x="5" y="6" style="width:calc(5% - 20px)" height="10"/>
          <rect id="no" x="5" y="6" height="10"/>
          <rect id="bad" x="5" y="6" width="-2" height="10"/>
          <rect id="fixed" x="5" y="6" width="-2" height="10" style="width:8px"/>
          <circle id="negative" cx="5" cy="6" r="-2"/>
          <circle id="point" cx="5" cy="6" r="0"/>
          <ellipse id="nothing" cx="5" cy="6"/>
          <ellipse id="copy" cx="5" cy="6" rx="-2" ry="4"/>
          <foreignObject id="foreign" x="5" y="6" width="-2" height="10"/>
          <image id="absent" x="5" y="6" width="10"/>
        </svg>"##,
        );
        let bounds = |name| {
            dom.svg_bbox(
                dom.get_by_id(name).unwrap(),
                BoundingBoxOptions::OBJECT,
                (200., 100.),
            )
        };
        for name in ["no", "bad", "negative", "nothing", "foreign", "absent"] {
            assert_eq!(bounds(name), [0.; 4], "{name}");
        }
        for name in ["zero", "calc"] {
            assert_eq!(bounds(name), [5., 6., 0., 10.], "{name}");
        }
        assert_eq!(bounds("fixed"), [5., 6., 8., 10.]);
        assert_eq!(bounds("point"), [5., 6., 0., 0.]);
        assert_eq!(bounds("copy"), [1., 2., 8., 8.]);
    }

    #[test]
    fn svg_geometry_hints_have_their_own_grammar_and_element_set() {
        let dom = Dom::parse_document(
            r##"<!doctype html>
          <svg>
            <rect id="q" x="-2" y="4/**/" rx="-.5" ry="auto"/>
            <circle id="c" cx="7" cy="-2" r="15" style="cx:10;cy:20%;r:-1em"/>
            <ellipse id="e" cx="6" cy="20" rx="12!important" ry="30%"/>
            <radialGradient id="g" cx="20%" cy="30%" r="40%"/>
            <text id="t" x="17" y="12 14">AB</text>
            <g id="group" x="10" y="22"/>
          </svg><span id="s" x="45"></span>"##,
        );
        let computed = |id, prop| {
            dom.cssom_resolved_value(dom.get_by_id(id).unwrap(), prop)
                .unwrap()
        };
        for (id, name, want) in [
            ("q", "x", "-2px"),
            ("q", "y", "4px"),
            ("q", "rx", "auto"),
            ("q", "ry", "auto"),
            ("c", "cx", "7px"),
            ("c", "cy", "20%"),
            ("c", "r", "15px"),
            ("e", "cx", "6px"),
            ("e", "rx", "auto"),
            ("e", "ry", "30%"),
            ("g", "cx", "0px"),
            ("g", "cy", "0px"),
            ("g", "r", "0px"),
            ("t", "x", "0px"),
            ("t", "y", "0px"),
            ("group", "x", "0px"),
            ("s", "x", "0px"),
        ] {
            assert_eq!(computed(id, name), want, "#{id} {name}");
        }
    }

    #[test]
    fn geometry_queries_need_no_layout_for_definite_svg() {
        let dom = Dom::parse_document(
            r##"<!doctype html><svg id="s" width="40" height="20" viewBox="0 0 20 10"><g id="g" transform="scale(2)"><rect id="r" x="1" y="2" width="3" height="4"/></g><path id="p" d="M0 0 H3 V4"/></svg>"##,
        );
        let id = |name| dom.get_by_id(name).unwrap();
        assert_eq!(dom.svg_outermost(id("r")), Some(id("s")));
        assert_eq!(dom.svg_definite_viewport(id("s")), Some((40.0, 20.0)));
        let outer = (40.0, 20.0);
        assert_eq!(
            dom.svg_bbox(id("r"), BoundingBoxOptions::OBJECT, outer),
            [1.0, 2.0, 3.0, 4.0]
        );
        assert_eq!(
            dom.svg_bbox(id("g"), BoundingBoxOptions::OBJECT, outer),
            [1.0, 2.0, 3.0, 4.0]
        );
        assert_eq!(
            dom.svg_bbox(id("s"), BoundingBoxOptions::OBJECT, outer),
            [0.0, 0.0, 8.0, 12.0]
        );
        assert_eq!(
            dom.svg_ctm(id("r"), false, outer),
            Some([4.0, 0.0, 0.0, 4.0, 0.0, 0.0])
        );
        let path = dom.svg_geometry_path(id("p"), outer);
        assert!((path.total_length() - 7.0).abs() < 1e-9);
        assert_eq!(path.point_at_length(5.0), (3.0, 2.0));
        assert!(path.contains_in_fill(2.0, 1.0) && !path.contains_in_fill(1.0, 3.0));
    }
}
