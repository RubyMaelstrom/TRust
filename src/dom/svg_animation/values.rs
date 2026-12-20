//! SVG Animations #ValueAttributes, #AdditionAttributes, #complexDistances.
//! Parse a value program when the timing graph is rebuilt. Sampling never
//! parses a key-time list, searches for elements or expands repeats.

use super::super::svg_path::{self, Data as PathData};
use super::super::{
    WideKeyword,
    animations::values::{Color, serialize_color},
    cssom_initial_value,
    svg_geometry::Axis,
    transitions::cubic_bezier,
    wide_keyword,
};
use super::transforms::{self, Transform};
use super::{Dom, NodeId, timing::Sample};
use color::{ColorSpaceTag as Space, DynamicColor, HueDirection};
use rustc_hash::FxHashMap;

mod unit;
use unit::Units;

#[derive(PartialEq)]
pub(super) struct Presentation {
    pub(super) text: String,
    units: Units,
}
impl Presentation {
    pub(super) fn reflected(&self) -> String {
        unit::reflect(&self.text, &self.units)
    }
}
pub(super) type Values = FxHashMap<NodeId, FxHashMap<String, Presentation>>;
const MAX_COMPONENTS: usize = 16_384;

#[derive(Clone, Copy, Debug, PartialEq)]
enum Kind {
    Transform(Transform),
    Path,
    Number,
    Integer,
    IntegerPair,
    Pair,
    List,
    Length,
    LengthList,
    Opacity,
    ViewBox,
    Angle,
    Color,
    Discrete,
}

impl Kind {
    fn attribute(tag: &str, name: &str) -> Option<Self> {
        use Kind::*;
        Some(match name {
            "d" if tag == "path" => Path,
            "opacity" | "fill-opacity" | "stroke-opacity" | "stop-opacity" | "flood-opacity" => {
                Opacity
            }
            "color" | "fill" | "stroke" | "stop-color" | "flood-color" | "lighting-color" => Color,
            "dx" | "dy" | "x" | "y" if matches!(tag, "text" | "tspan" | "textPath") => LengthList,
            "x" | "y" | "width" | "height" | "x1" | "x2" | "y1" | "y2" | "r" | "rx" | "ry"
            | "cx" | "cy" | "fx" | "fy" | "fr" | "markerWidth" | "markerHeight" | "refX"
            | "refY" | "textLength" | "startOffset" | "stroke-width" | "stroke-dashoffset"
            | "font-size" | "letter-spacing" | "word-spacing" => Length,
            "dx" | "dy" | "offset" | "pathLength" | "k1" | "k2" | "k3" | "k4" | "divisor"
            | "bias" | "scale" | "azimuth" | "elevation" | "surfaceScale" | "diffuseConstant"
            | "specularConstant" | "specularExponent" | "limitingConeAngle" | "pointsAtX"
            | "pointsAtY" | "pointsAtZ" | "z" | "seed" | "amplitude" | "exponent" | "intercept"
            | "slope" | "stroke-miterlimit" => Number,
            "targetX" | "targetY" | "numOctaves" => Integer,
            "order" => IntegerPair,
            "stdDeviation" | "kernelUnitLength" | "radius" | "baseFrequency" => Pair,
            "viewBox" => ViewBox,
            "points" | "rotate" | "tableValues" | "kernelMatrix" => List,
            "values" if tag == "feColorMatrix" => List,
            "stroke-dasharray" => LengthList,
            "orient" => Angle,
            "href"
                if matches!(
                    tag,
                    "a" | "use"
                        | "image"
                        | "textPath"
                        | "linearGradient"
                        | "radialGradient"
                        | "pattern"
                        | "feImage"
                ) =>
            {
                Discrete
            }
            "target" if tag == "a" => Discrete,
            "class"
            | "visibility"
            | "display"
            | "preserveAspectRatio"
            | "fill-rule"
            | "clip-rule"
            | "stroke-linecap"
            | "stroke-linejoin"
            | "vector-effect"
            | "pointer-events"
            | "text-anchor"
            | "color-interpolation"
            | "shape-rendering"
            | "gradientUnits"
            | "markerUnits"
            | "maskUnits"
            | "maskContentUnits"
            | "clipPathUnits"
            | "patternUnits"
            | "patternContentUnits"
            | "filterUnits"
            | "primitiveUnits"
            | "spreadMethod"
            | "lengthAdjust"
            | "method"
            | "spacing"
            | "side"
            | "result"
            | "preserveAlpha"
            | "in"
            | "in2"
            | "edgeMode"
            | "xChannelSelector"
            | "yChannelSelector"
            | "stitchTiles"
            | "mode"
            | "operator" => Discrete,
            "type" if tag.starts_with("fe") => Discrete,
            _ => return None,
        })
    }

    fn parse(self, dom: &Dom, target: NodeId, name: &str, raw: &str) -> Option<Value> {
        let s = raw.trim_ascii();
        let number = |text: &str| {
            text.parse::<svgtypes::Number>()
                .ok()
                .map(|v| v.0)
                .filter(|v| v.is_finite())
        };
        let length = |text: &str| {
            if let Some(n) = number(text) {
                return Some(n);
            }
            let axis = match name {
                "x" | "dx" | "width" | "x1" | "x2" | "cx" | "rx" | "fx" | "markerWidth"
                | "refX" => Axis::X,
                "y" | "dy" | "height" | "y1" | "y2" | "cy" | "ry" | "fy" | "markerHeight"
                | "refY" => Axis::Y,
                _ => Axis::Other,
            };
            let reference = if text.contains('%') {
                let outer = dom.svg_initial_size(target);
                let [w, h, _] = dom.svg_length_context(target, outer);
                (w, h)
            } else {
                (0., 0.)
            };
            dom.svg_length(target, text, axis, reference)
        };
        let finite = |v: &[f64]| v.iter().all(|n| n.is_finite());
        Some(match self {
            Self::Transform(t) => Value::List(t.vector(s)?),
            Self::Path if s.eq_ignore_ascii_case("inherit") => {
                let parent = dom.style_parent(target)?;
                let value = dom.computed_value_resolved(parent, "d")?;
                Value::Path(PathData::from_css(&value, true)?)
            }
            Self::Path => Value::Path(PathData::from_attribute(s)?),
            Self::Number | Self::Integer | Self::Opacity => {
                let n = if let Some(percent) = s
                    .strip_suffix('%')
                    .filter(|_| self == Self::Opacity || name == "offset")
                {
                    number(percent)? / 100.
                } else {
                    number(s)?
                };
                if self == Self::Integer && n.fract() != 0. {
                    return None;
                }
                Value::Scalar(n)
            }
            Self::Length => Value::Scalar(length(s)?),
            Self::Angle if matches!(s, "auto" | "auto-start-reverse") => Value::Text(s.to_owned()),
            Self::Angle => Value::Scalar(s.parse::<svgtypes::Angle>().ok()?.to_degrees()),
            Self::LengthList if s == "none" && name == "stroke-dasharray" => Value::Text(s.into()),
            Self::LengthList => {
                let list: Vec<_> = s
                    .split(|c: char| c.is_ascii_whitespace() || c == ',')
                    .filter(|v| !v.is_empty())
                    .take(MAX_COMPONENTS + 1)
                    .map(length)
                    .collect::<Option<_>>()?;
                if list.is_empty() || list.len() > MAX_COMPONENTS {
                    return None;
                }
                Value::List(list)
            }
            Self::IntegerPair | Self::Pair | Self::ViewBox | Self::List => {
                let mut values = numbers(s)?;
                match self {
                    Self::IntegerPair | Self::Pair => {
                        if values.len() == 1 {
                            values.push(values[0]);
                        }
                        if values.len() != 2
                            || self == Self::IntegerPair && values.iter().any(|n| n.fract() != 0.)
                        {
                            return None;
                        }
                    }
                    Self::ViewBox if values.len() != 4 || values[2] < 0. || values[3] < 0. => {
                        return None;
                    }
                    Self::List if name == "points" && !values.len().is_multiple_of(2) => {
                        return None;
                    }
                    _ => {}
                }
                if !finite(&values) {
                    return None;
                }
                Value::List(values)
            }
            Self::Color
                if matches!(s, "none" | "context-fill" | "context-stroke")
                    && matches!(name, "fill" | "stroke") =>
            {
                Value::Text(s.to_owned())
            }
            Self::Color => {
                if let Some(keyword) = wide_keyword(s) {
                    if matches!(keyword, WideKeyword::Inherit)
                        || (matches!(keyword, WideKeyword::Unset | WideKeyword::Revert)
                            && matches!(name, "fill" | "stroke" | "color"))
                    {
                        return Some(Value::Inherited);
                    }
                    return self.parse(dom, target, name, cssom_initial_value(name)?);
                }
                let color = Color::parse(dom, target, s)
                    .or_else(|| Color::parse(dom, target, &dom.resolve_vars(target, s)))?;
                match color {
                    Color::Current => Value::Current,
                    Color::Value { color, .. } => Value::Color(color),
                }
            }
            Self::Discrete => {
                if name == "display"
                    && !matches!(
                        s,
                        "none"
                            | "contents"
                            | "inline"
                            | "block"
                            | "inline-block"
                            | "list-item"
                            | "table"
                            | "inline-table"
                            | "table-row"
                            | "table-cell"
                            | "table-row-group"
                            | "table-header-group"
                            | "table-column"
                            | "table-column-group"
                            | "table-footer-group"
                            | "table-caption"
                            | "flex"
                            | "inline-flex"
                            | "grid"
                            | "inline-grid"
                            | "flow-root"
                    )
                {
                    return None;
                }
                if name == "preserveAlpha" && !matches!(s, "true" | "false") {
                    return None;
                }
                if name == "visibility" && !matches!(s, "visible" | "hidden" | "collapse") {
                    return None;
                }
                Value::Text(s.to_owned())
            }
        })
    }
}

pub(super) fn numbers(text: &str) -> Option<Vec<f64>> {
    if text.ends_with(',') {
        return None;
    }
    let v = svgtypes::NumberListParser::from(text)
        .take(MAX_COMPONENTS + 1)
        .collect::<Result<Vec<_>, _>>()
        .ok()?;
    (!v.is_empty() && v.len() <= MAX_COMPONENTS && v.iter().all(|n| n.is_finite())).then_some(v)
}

#[derive(Clone, Debug)]
enum Value {
    Path(PathData),
    Scalar(f64),
    Color(DynamicColor),
    Current,
    Inherited,
    Text(String),
    List(Vec<f64>),
}

impl Value {
    fn retained_bytes(&self) -> usize {
        match self {
            Self::Path(path) => path.retained_bytes(),
            Self::Text(s) => s.capacity(),
            Self::List(v) => v.capacity() * std::mem::size_of::<f64>(),
            _ => 0,
        }
    }

    fn distance(&self, other: &Self) -> Option<f64> {
        match (self, other) {
            (Self::Scalar(a), Self::Scalar(b)) => Some((a - b).abs()),
            (Self::Color(a), Self::Color(b)) => {
                let a = a.convert(Space::Srgb).components;
                let b = b.convert(Space::Srgb).components;
                Some(
                    (0..3)
                        .map(|i| f64::from(a[i] - b[i]).powi(2))
                        .sum::<f64>()
                        .sqrt(),
                )
            }
            _ => None,
        }
    }

    fn add(&self, other: &Self, scale: f64, space: Space) -> Option<Self> {
        Some(match (self, other) {
            (Self::Path(a), Self::Path(b)) => Self::Path(a.combine(b, 1., scale)?),
            (Self::Scalar(a), Self::Scalar(b)) => Self::Scalar(a + b * scale),
            (Self::List(a), Self::List(b)) if a.len() == b.len() => {
                Self::List(a.iter().zip(b).map(|(v, w)| v + w * scale).collect())
            }
            (Self::Color(a), Self::Color(b)) => {
                let mut a = a.convert(space);
                let b = b.convert(space);
                for i in 0..4 {
                    a.components[i] += b.components[i] * scale as f32;
                }
                Self::Color(a)
            }
            _ => return None,
        })
    }

    fn interpolate(&self, other: &Self, t: f64, space: Space) -> Self {
        let lerp = |a: f64, b: f64| a * (1. - t) + b * t;
        match (self, other) {
            (Self::Path(a), Self::Path(b)) => a.combine(b, 1. - t, t).map_or_else(
                || if t < 0.5 { self.clone() } else { other.clone() },
                Self::Path,
            ),
            (Self::Scalar(a), Self::Scalar(b)) => Self::Scalar(lerp(*a, *b)),
            (Self::List(a), Self::List(b)) if a.len() == b.len() => {
                Self::List(a.iter().zip(b).map(|(&a, &b)| lerp(a, b)).collect())
            }
            (Self::Color(a), Self::Color(b)) => Self::Color(
                a.interpolate(*b, space, HueDirection::Shorter)
                    .eval(t as f32),
            ),
            _ => {
                if t < 0.5 {
                    self.clone()
                } else {
                    other.clone()
                }
            }
        }
    }

    fn serialize(&self, kind: Kind) -> Option<String> {
        let atom = |n: f64| {
            let n = match kind {
                Kind::Integer | Kind::IntegerPair => (n + 0.5).floor(),
                Kind::Opacity => n.clamp(0., 1.),
                _ => n,
            };
            // Dividing two normalized segment lengths can move an
            // exact integral result one floating-point step away.
            let n = if (n - n.round()).abs() <= f64::EPSILON * 4. * n.abs() {
                n.round()
            } else {
                n
            };
            n.is_finite().then(|| {
                if n == 0. {
                    String::from("0")
                } else {
                    n.to_string()
                }
            })
        };
        match self {
            Self::Path(path) => Some(path.attribute()),
            Self::Scalar(v) => atom(*v),
            Self::Color(c) => Some(serialize_color(c.convert(Space::Srgb), true)),
            Self::Current => Some(String::from("currentcolor")),
            Self::Inherited => Some(String::from("inherit")),
            Self::Text(s) => Some(s.clone()),
            Self::List(v) => {
                if kind == Kind::ViewBox && (v[2] < 0. || v[3] < 0.) {
                    return None;
                }
                let mut out = String::new();
                for &x in v {
                    if !out.is_empty() {
                        out.push(' ');
                    }
                    out.push_str(&atom(x)?);
                }
                Some(out)
            }
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq)]
enum Mode {
    Linear,
    Paced,
    Discrete,
    Spline,
}

/// Keys are normalized to one simple duration. Equal key times are
/// significant. At a discontinuity, the last matching key wins.
struct Keys {
    times: Vec<f64>,
    splines: Vec<[f64; 4]>,
    discrete: bool,
}

fn split(text: &str) -> Option<Vec<&str>> {
    let mut parts: Vec<_> = text
        .split(';')
        .take(MAX_COMPONENTS + 1)
        .map(str::trim_ascii)
        .collect();
    if parts.len() > MAX_COMPONENTS {
        return None;
    }
    if parts.last() == Some(&"") {
        parts.pop();
    }
    (!parts.is_empty()).then_some(parts)
}

impl Keys {
    fn new(
        dom: &Dom,
        node: NodeId,
        mode: Mode,
        count: usize,
        indefinite: bool,
        distances: Option<&[f64]>,
    ) -> Option<Self> {
        if count == 0 {
            return None;
        }
        let get = |name| dom.get_attribute_ns(node, None, name);
        let discrete = mode == Mode::Discrete;
        let mut times = Vec::new();
        if mode == Mode::Paced {
            if let Some(ds) = distances {
                let distance: f64 = ds.iter().sum();
                if distance > 0. && distance.is_finite() {
                    let mut sum = 0.;
                    times.push(0.);
                    for &d in ds {
                        sum += d;
                        times.push(sum / distance);
                    }
                }
            }
        } else if !indefinite && let Some(list) = get("keyTimes") {
            times = split(list)?
                .into_iter()
                .map(|part| {
                    let n = part.parse::<svgtypes::Number>().ok()?.0;
                    (0.0..=1.0).contains(&n).then_some(n)
                })
                .collect::<Option<_>>()?;
            if times.len() != count
                || times[0] != 0.
                || (!discrete && count > 1 && times.last() != Some(&1.))
                || times.windows(2).any(|a| a[0] > a[1])
            {
                return None;
            }
        }
        let mut splines = Vec::new();
        if mode == Mode::Spline && !indefinite && count > 1 {
            for tuple in split(get("keySplines")?)? {
                let points = numbers(tuple)?;
                let [a, b, c, d] = points.as_slice() else {
                    return None;
                };
                if points.iter().any(|v| !(0.0..=1.0).contains(v)) {
                    return None;
                }
                splines.push([*a, *b, *c, *d]);
            }
            if splines.len() != count - 1 {
                return None;
            }
        }
        if times.is_empty() {
            let divisor = if discrete {
                count
            } else {
                count.saturating_sub(1).max(1)
            };
            times.extend((0..count).map(|i| i as f64 / divisor as f64));
        }
        Some(Self {
            times,
            splines,
            discrete,
        })
    }

    fn segment(&self, progress: f64) -> (usize, f64) {
        let index = self
            .times
            .partition_point(|&at| at <= progress)
            .saturating_sub(1);
        if self.discrete || index + 1 == self.times.len() {
            return (index, 0.);
        }
        let start = self.times[index];
        let t = ((progress - start) / (self.times[index + 1] - start)).clamp(0., 1.);
        (
            index,
            self.splines.get(index).map_or(t, |s| cubic_bezier(t, *s)),
        )
    }
}

type Stack<'a> = FxHashMap<(NodeId, &'a str), (Kind, Value, Units)>;

/// Read the current sample without consulting a previous frame. The
/// document's animation scene is detached while composing it. An
/// explicit CSS winner stops inheritance from an animated ancestor.
fn paint_at(
    dom: &Dom,
    stack: &Stack<'_>,
    target: NodeId,
    mut node: Option<NodeId>,
    name: &str,
) -> Option<Value> {
    let inherits = matches!(name, "fill" | "stroke" | "color");
    while let Some(id) = node {
        if let Some((_, value, _)) = stack.get(&(id, name)) {
            return Some(value.clone());
        }
        let source = dom.cascaded(id, name);
        let keyword = source.as_deref().and_then(wide_keyword);
        if !(matches!(keyword, Some(WideKeyword::Inherit))
            || inherits
                && (source.is_none()
                    || matches!(keyword, Some(WideKeyword::Unset | WideKeyword::Revert))))
            || dom.transitions.value(id, name).is_some()
            || dom.animations.value(id, name).is_some()
        {
            let text = dom.computed_value_resolved(id, name)?;
            let v = Kind::Color.parse(dom, id, name, &text)?;
            if !matches!(v, Value::Inherited) && !(name == "color" && matches!(v, Value::Current)) {
                return Some(v);
            }
        }
        node = dom.style_parent(id);
    }
    Kind::Color.parse(dom, target, name, cssom_initial_value(name)?)
}

pub(super) struct AttributeEffect {
    units: Vec<Units>,
    name: String,
    kind: Kind,
    values: Vec<Value>,
    keys: Keys,
    to_only: bool,
    sum: bool,
    accumulate: bool,
    space: Space,
    color_delta: bool,
    base: Option<Value>,
}

impl AttributeEffect {
    pub(super) fn parse(dom: &Dom, node: NodeId, target: NodeId, simple: f64) -> Option<Self> {
        let attr = |name| dom.get_attribute_ns(node, None, name);
        let tag = dom.tag_name(node)?;
        if !matches!(tag, "set" | "animate" | "animateTransform") {
            return None;
        }
        let raw = attr("attributeName")?;
        // SVG 2 linking #XLinkRefAttrs. The primary href wins. An
        // unbound or invalid QName is not an alias for this property.
        let name = if raw == "xlink:href" && dom.get_attribute_ns(target, None, "href").is_none() {
            "href"
        } else {
            raw
        };
        let kind = if tag == "animateTransform" {
            Kind::Transform(Transform::parse(attr("type"), dom.tag_name(target)?, name)?)
        } else {
            Kind::attribute(dom.tag_name(target)?, name)?
        };
        let parse = |text: &str| kind.parse(dom, target, name, text);
        let set = tag == "set";
        let mut to_only = false;
        let mut sum = !set && attr("additive").is_some_and(|s| s.trim_ascii() == "sum");
        let space = if kind == Kind::Color
            && dom
                .computed_value_resolved(target, "color-interpolation")
                .is_some_and(|s| s.eq_ignore_ascii_case("linearRGB"))
        {
            Space::LinearSrgb
        } else {
            Space::Srgb
        };
        let mut color_delta = false;
        let values = if set {
            vec![parse(attr("to")?)?]
        } else if let Some(list) = attr("values") {
            split(list)?
                .into_iter()
                .map(parse)
                .collect::<Option<Vec<_>>>()?
        } else if let Some(to) = attr("to") {
            let right = parse(to)?;
            if let Some(from) = attr("from") {
                vec![parse(from)?, right]
            } else {
                // A to-animation samples the result below it on the
                // stack as the first endpoint, overriding additive.
                to_only = true;
                sum = false;
                vec![right]
            }
        } else {
            // A viewBox delta may shrink either axis. Validate the
            // resulting rectangle, not the sign of the offset itself.
            let by = if kind == Kind::ViewBox {
                let data = numbers(attr("by")?)?;
                if data.len() != 4 {
                    return None;
                }
                Value::List(data)
            } else {
                parse(attr("by")?)?
            };
            if kind == Kind::Color {
                // SMIL Animation §3.2.1: "by" is a delta. Add the
                // scaled components rather than premultiplying and
                // interpolating the absolute endpoint of a color ramp.
                color_delta = true;
                let left = if let Some(from) = attr("from") {
                    parse(from)?
                } else {
                    sum = true;
                    parse("transparent")?
                };
                vec![left, by]
            } else if let Some(from) = attr("from") {
                let left = parse(from)?;
                let right = left.add(&by, 1., space)?;
                vec![left, right]
            } else {
                // A by animation always adds to the underlying value.
                sum = true;
                vec![by.add(&by, -1., space)?, by]
            }
        };
        let mut mode = if set || kind == Kind::Discrete {
            Mode::Discrete
        } else {
            match attr("calcMode").map(str::trim_ascii) {
                None | Some("linear") => Mode::Linear,
                Some("discrete") => Mode::Discrete,
                Some("paced") => Mode::Paced,
                Some("spline") => Mode::Spline,
                _ => return None,
            }
        };
        let accumulate =
            !set && !to_only && attr("accumulate").is_some_and(|s| s.trim_ascii() == "sum");
        let base = if let Kind::Transform(t) = kind {
            if to_only {
                Some(Value::List(
                    transforms::base(dom, target, name)
                        .map_or_else(|| t.identity(), |v| t.underlying(&v)),
                ))
            } else {
                None
            }
        } else if (to_only || sum) && kind == Kind::Path {
            let css = dom.computed_value_resolved(target, name)?;
            Some(Value::Path(PathData::from_css(&css, true)?))
        } else if (to_only || sum)
            && kind == Kind::Color
            && dom.cascaded(target, name).is_none()
            && matches!(name, "fill" | "stroke" | "color")
        {
            Some(Value::Inherited)
        } else if to_only || sum {
            let css = dom.cascaded(target, name);
            let source = css
                .as_deref()
                .or_else(|| dom.get_attribute_ns(target, None, name));
            let fallback = match name {
                "opacity" | "fill-opacity" | "stroke-opacity" | "stop-opacity"
                | "flood-opacity" | "stroke-width" | "divisor" | "kernelUnitLength" => "1",
                "order" => "3",
                "visibility" => "visible",
                "display" => "inline",
                "preserveAlpha" => "false",
                "fill" | "color" | "stop-color" | "flood-color" => "black",
                "stroke" => "none",
                _ if kind == Kind::Discrete => "",
                _ => "0",
            };
            let used = || {
                dom.computed_value_resolved(target, name)
                    .and_then(|s| parse(&s))
            };
            source
                .and_then(parse)
                .or_else(used)
                .or_else(|| parse(fallback))
        } else {
            None
        };
        if values
            .iter()
            .chain(&base)
            .any(|v| matches!(v, Value::Text(_)))
        {
            mode = Mode::Discrete;
            sum = false;
        }
        let distances = if mode == Mode::Paced && !to_only {
            values
                .windows(2)
                .map(|pair| match (kind, &pair[0], &pair[1]) {
                    (Kind::Transform(t), Value::List(a), Value::List(b)) => Some(t.distance(a, b)),
                    _ => pair[0].distance(&pair[1]),
                })
                .collect::<Option<Vec<f64>>>()
        } else {
            None
        };
        let count = values.len() + usize::from(to_only);
        let keys = Keys::new(
            dom,
            node,
            mode,
            count,
            !simple.is_finite(),
            distances.as_deref(),
        )?;
        Some(Self {
            name: name.to_owned(),
            kind,
            values,
            keys,
            to_only,
            sum,
            accumulate,
            space,
            units: unit::compile(dom, node, target, name, kind),
            color_delta,
            base,
        })
    }

    fn evaluate(
        &self,
        dom: &Dom,
        target: NodeId,
        sample: Sample,
        stack: &Stack<'_>,
    ) -> Option<(Value, Units)> {
        let name = self.name.as_str();
        let lower = stack.get(&(target, name)).map(|(_, v, _)| v);
        let current = |v: &Value| {
            let resolved = if matches!(v, Value::Inherited) {
                paint_at(dom, stack, target, dom.style_parent(target), name)?
            } else {
                v.clone()
            };
            if matches!(resolved, Value::Current) {
                let from = if name == "color" {
                    dom.style_parent(target)
                } else {
                    Some(target)
                };
                paint_at(dom, stack, target, from, "color")
            } else {
                Some(resolved)
            }
        };
        let underlying = || lower.or(self.base.as_ref()).and_then(current);
        let endpoint = |index: usize| {
            if self.to_only && index == 0 {
                return underlying();
            }
            current(&self.values[index - usize::from(self.to_only)])
        };
        let (i, t) = self.keys.segment(sample.progress);
        let mut value = if self.color_delta {
            endpoint(0)?.add(&endpoint(1)?, if i == 0 { t } else { 1. }, self.space)?
        } else {
            let start = endpoint(i)?;
            if t > 0. {
                start.interpolate(&endpoint(i + 1)?, t, self.space)
            } else {
                start
            }
        };
        if self.accumulate && sample.iteration > 0. {
            let end = if self.color_delta {
                endpoint(0)?.add(&endpoint(1)?, 1., self.space)?
            } else {
                current(self.values.last()?)?
            };
            if let Some(added) = value.add(&end, sample.iteration, self.space) {
                value = added;
            }
        }
        if let Kind::Transform(t) = self.kind {
            let mut operation = t.format(&value.serialize(self.kind)?);
            if self.sum {
                let previous = match lower {
                    Some(Value::Text(list)) => Some(std::borrow::Cow::Borrowed(list.as_str())),
                    _ => transforms::base(dom, target, &self.name).map(std::borrow::Cow::Owned),
                };
                if let Some(previous) = previous {
                    operation = format!("{previous} {operation}");
                }
            }
            return Some((Value::Text(operation), None));
        }
        if self.sum {
            let added = underlying().and_then(|base| base.add(&value, 1., self.space));
            if self.kind == Kind::Path {
                value = added?;
            } else if let Some(added) = added {
                value = added;
            }
        }
        let unit = self.units.get(i + usize::from(t > 0.5)).cloned().flatten();
        Some((value, unit))
    }

    pub(super) fn retained_bytes(&self) -> usize {
        use std::mem::size_of;
        self.name.capacity()
            + self.values.capacity() * size_of::<Value>()
            + self.values.iter().map(Value::retained_bytes).sum::<usize>()
            + self.keys.times.capacity() * size_of::<f64>()
            + self.units.capacity() * size_of::<Units>()
            + self
                .units
                .iter()
                .flatten()
                .map(|units| 2 * size_of::<usize>() + std::mem::size_of_val(units.as_ref()))
                .sum::<usize>()
            + self.keys.splines.capacity() * size_of::<[f64; 4]>()
            + self.base.as_ref().map_or(0, Value::retained_bytes)
    }
}

mod motion;

/// Internal key, outside the attribute namespace. Motion is supplemental
/// to the transform and never part of SVGAnimatedTransformList.
pub(super) const MOTION: &str = "\0motion";
pub(super) enum Program {
    Attribute(Box<AttributeEffect>),
    Motion(Box<motion::Motion>),
}
impl Program {
    pub(super) fn retained_bytes(&self) -> usize {
        match self {
            Self::Attribute(p) => std::mem::size_of_val(&**p) + p.retained_bytes(),
            Self::Motion(p) => std::mem::size_of_val(&**p) + p.retained_bytes(),
        }
    }
}

pub(super) type Programs = FxHashMap<NodeId, Program>;

pub(super) fn compile(dom: &Dom, graph: &mut super::Graph) -> Programs {
    let mut declarations = FxHashMap::default();
    let mut programs = Programs::default();
    for (node, target, simple, paint_order) in graph.targets() {
        if dom.tag_name(node) == Some("animateMotion") {
            if let Some(motion) = motion::Motion::new(dom, node, target, simple) {
                programs.insert(node, Program::Motion(Box::new(motion)));
            }
            continue;
        }
        let Some(program) = AttributeEffect::parse(dom, node, target, simple) else {
            continue;
        };
        if declarations
            .entry(target)
            .or_insert_with(|| dom.important_properties((target, None)))
            .contains(&program.name)
        {
            continue;
        }
        if program.kind == Kind::Color {
            let depth = std::iter::successors(Some(target), |&n| dom.style_parent(n))
                .take(dom.nodes.len())
                .count();
            *paint_order = 2 * depth + usize::from(program.name != "color");
        }
        programs.insert(node, Program::Attribute(Box::new(program)));
    }
    programs
}

pub(super) fn compose(
    dom: &Dom,
    programs: &Programs,
    effects: &[super::Contribution],
    now: f64,
    next: &mut f64,
) -> Values {
    if effects.is_empty() || programs.is_empty() {
        return Values::default();
    }
    use vello_cpu::kurbo::Affine;
    let mut stack = FxHashMap::default();
    let mut motions = FxHashMap::default();
    for effect in effects {
        let Some(program) = programs.get(&effect.node) else {
            continue;
        };
        let keys = match program {
            Program::Motion(p) => {
                let Some(matrix) = p.matrix(effect.sample) else {
                    continue;
                };
                let entry = motions.entry(effect.target).or_insert(Affine::IDENTITY);
                *entry = if p.sum { *entry * matrix } else { matrix };
                &p.keys
            }
            Program::Attribute(p) => {
                let key = (effect.target, p.name.as_str());
                let Some((value, units)) = p.evaluate(dom, effect.target, effect.sample, &stack)
                else {
                    continue;
                };
                stack.insert(key, (p.kind, value, units));
                &p.keys
            }
        };
        if effect.sample.running && !effect.paused && keys.times.len() > 1 {
            if keys.discrete {
                let i = keys.times.partition_point(|&t| t <= effect.sample.progress);
                if let Some(&key) = keys.times.get(i) {
                    let at = now + (key - effect.sample.progress) * effect.duration;
                    if at > now {
                        *next = next.min(at);
                    }
                }
            } else {
                *next = next.min(now);
            }
        }
    }
    let mut values = Values::default();
    for (target, matrix) in motions {
        let [a, b, c, d, e, f] = matrix.as_coeffs();
        if matrix.as_coeffs().iter().all(|n| n.is_finite()) {
            values.entry(target).or_default().insert(
                MOTION.into(),
                Presentation {
                    text: format!("matrix({a} {b} {c} {d} {e} {f})"),
                    units: None,
                },
            );
        }
    }
    for ((target, name), (kind, value, units)) in stack {
        if let Some(text) = value.serialize(kind) {
            values
                .entry(target)
                .or_default()
                .insert(name.to_owned(), Presentation { text, units });
        }
    }
    values
}

pub(super) fn property_value(target: &str, name: &str, raw: &str) -> Option<String> {
    // SVG 2 #PresentationAttributes. Animated lists on text and the
    // parameters of a gradient do not supply similarly named CSS values.
    if matches!(name, "x" | "y" | "cx" | "cy" | "r" | "rx" | "ry")
        && !super::super::svg_geometry::geometry_properties(target).contains(&name)
    {
        return None;
    }

    if name == "transform" {
        return transforms::matrix(raw);
    }
    match Kind::attribute(target, name)? {
        Kind::Path => Some(svg_path::css_path(raw)),
        Kind::Length => Some(format!("{raw}px")),
        Kind::LengthList if !matches!(name, "stroke-dasharray") && raw.parse::<f64>().is_ok() => {
            Some(format!("{raw}px"))
        }
        _ => Some(raw.into()),
    }
}
