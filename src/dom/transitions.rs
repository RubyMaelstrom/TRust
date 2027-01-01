//! CSS Transitions 1 #starting, #reversing, #application, #complete and
//! #transition-events; CSS Easing 1. CSSWG snapshot 81c27f686901 (2026-09-06).
//!
//! The canonical style owns the transition, so CSSOM, layout, observers and
//! both frontends see the same intermediate value. Box lengths/percentages,
//! opacity and transforms have dedicated endpoints for every element; the
//! other interpolable properties (`EXTENDED`: colors, shadows, filters,
//! lengths, numbers, `visibility`, …) use the animation value model and are
//! tracked for the elements whose style transitions them.
use super::animations::values::{self, Kind};
use super::*;
use crate::layout2::value::{Len, Node as Length, Vp};

mod bindings;
use super::animations::bindings::Controller;
use super::animations::script::TransitionEffect;
pub(super) mod transform;
use transform::Transform;

/// The animation-model color source for `currentcolor` endpoints.
type Current<'a> = &'a dyn Fn() -> Option<values::Color>;

#[derive(Clone, Debug, PartialEq)]
enum Animated {
    Linear(Linear),
    Transform(Transform),
    /// An `EXTENDED` property's computed value (Web Animations 1
    /// #animation-types through the animation value model).
    Value(Kind, values::Value),
}
impl Animated {
    /// CSS Transitions 1 #transitionable: neither not animatable nor
    /// discrete for this pair of values.
    fn compatible(&self, other: &Self, current: Current<'_>) -> bool {
        match (self, other) {
            (Self::Linear(_), Self::Linear(_)) => true,
            (Self::Transform(a), Self::Transform(b)) => a.compatible(b),
            (Self::Value(kind, a), Self::Value(_, b)) => {
                values::mix_value(*kind, a, b, 0.5, current).is_some()
            }
            _ => false,
        }
    }
    fn mix(&self, end: &Self, t: f32, current: Current<'_>) -> Self {
        match (self, end) {
            (Self::Linear(a), Self::Linear(b)) => Self::Linear(a.mix(*b, t)),
            (Self::Transform(a), Self::Transform(b)) => Self::Transform(a.mix(b, t)),
            (Self::Value(kind, a), Self::Value(_, b)) => Self::Value(
                *kind,
                values::mix_value(*kind, a, b, t, current)
                    .unwrap_or_else(|| values::discrete_endpoint(*kind, a, b, t).clone()),
            ),
            _ => unreachable!("transition endpoints have matching animation types"),
        }
    }
    fn css(&self, property: usize) -> String {
        match self {
            Self::Linear(v) => v.css(property),
            Self::Transform(v) => v.css(),
            Self::Value(kind, v) => v.css(*kind),
        }
    }
    fn retained_bytes(&self) -> usize {
        match self {
            Self::Transform(v) => v.retained_bytes(),
            Self::Value(_, values::Value::Path(path)) => {
                path.retained_bytes() + std::mem::size_of::<values::Value>()
            }
            Self::Value(..) => std::mem::size_of::<values::Value>(),
            _ => 0,
        }
    }
}

pub(super) const PROPERTIES: [&str; 20] = [
    "width",
    "height",
    "min-width",
    "min-height",
    "max-width",
    "max-height",
    "top",
    "right",
    "bottom",
    "left",
    "margin-top",
    "margin-right",
    "margin-bottom",
    "margin-left",
    "padding-top",
    "padding-right",
    "padding-bottom",
    "padding-left",
    "opacity",
    "transform",
];
/// Additional transition endpoints, including discrete pairs when an
/// author opts in (CSS Transitions 2 #transition-behavior-property).
pub(super) const EXTENDED: [&str; 61] = [
    "color",
    "background-color",
    "border-top-color",
    "border-right-color",
    "border-bottom-color",
    "border-left-color",
    "outline-color",
    "text-decoration-color",
    "caret-color",
    "-webkit-text-fill-color",
    "-webkit-text-stroke-color",
    "stop-color",
    "fill",
    "stroke",
    "box-shadow",
    "text-shadow",
    "filter",
    // Filter Effects 2 #BackdropFilterProperty: "Animation type: see prose
    // in [[filter-effects-1#animation-of-filters]]", as for `filter`.
    "backdrop-filter",
    "border-top-width",
    "border-right-width",
    "border-bottom-width",
    "border-left-width",
    "outline-width",
    "outline-offset",
    "font-size",
    "flex-basis",
    "column-gap",
    "row-gap",
    "text-indent",
    "vertical-align",
    "text-underline-offset",
    "-webkit-text-stroke-width",
    "stroke-width",
    "stroke-dashoffset",
    "letter-spacing",
    "word-spacing",
    "background-position-x",
    "background-position-y",
    "flex-grow",
    "flex-shrink",
    "z-index",
    "order",
    "fill-opacity",
    "stroke-opacity",
    "font-weight",
    "visibility",
    "d",
    "path-length",
    "x",
    "y",
    "cx",
    "cy",
    "r",
    "rx",
    "ry",
    "overlay",
    "translate",
    "scale",
    "rotate",
    "display",
    "content-visibility",
];
// Each extension uses one bit of the snapshot mask. The all-properties
// sentinel below needs one further bit before subtracting one.
const _: () = assert!(EXTENDED.len() < u64::BITS as usize);
/// Every transitioned property: `PROPERTIES`, then `EXTENDED`.
const COUNT: usize = PROPERTIES.len() + EXTENDED.len();

fn property_name(index: usize) -> &'static str {
    if index < PROPERTIES.len() {
        PROPERTIES[index]
    } else {
        EXTENDED[index - PROPERTIES.len()]
    }
}

pub(super) fn property_index(name: &str) -> Option<usize> {
    PROPERTIES.iter().position(|p| *p == name).or_else(|| {
        EXTENDED
            .iter()
            .position(|p| *p == name)
            .map(|i| i + PROPERTIES.len())
    })
}

/// One element's `EXTENDED` endpoints.
type ExtendedValues = Box<[Option<Animated>]>;

/// One element's computed `EXTENDED` values (`None` where unwatched), as
/// of the last style change event; equal snapshots share one allocation.
type Snapshot = std::rc::Rc<WatchedValues>;

/// Keep the strings packed in property order. One named transition then
/// needs one slot per distinct snapshot rather than a slot for every
/// property we know how to animate.
#[derive(Eq, PartialEq, Hash)]
struct WatchedValues {
    mask: u64,
    slots: Box<[Option<Box<str>>]>,
}

impl WatchedValues {
    fn get(&self, index: usize) -> Option<&str> {
        let bit = 1_u64 << index;
        if self.mask & bit == 0 {
            return None;
        }
        let slot = (self.mask & (bit - 1)).count_ones() as usize;
        self.slots[slot].as_deref()
    }
}

pub(super) const LONGHANDS: [&str; 5] = [
    "transition-property",
    "transition-duration",
    "transition-timing-function",
    "transition-delay",
    "transition-behavior",
];
type Values = [Option<Animated>; PROPERTIES.len()];
/// A transition's target (an element or one of its pseudo-elements) and
/// transitioned property.
type Key = (StyleTarget, usize);
/// (element, propertyName, type, elapsedTime, pseudoElement).
pub(crate) type TransitionEvent = (NodeId, &'static str, &'static str, f64, &'static str);

struct PendingEvent {
    event: TransitionEvent,
    time: f64,
    generation: u64,
    tree_order: usize,
}

#[derive(Clone, Copy, Debug, PartialEq)]
struct Linear {
    px: f32,
    pct: f32,
}
impl Linear {
    fn mix(self, end: Self, t: f32) -> Self {
        Self {
            px: self.px + (end.px - self.px) * t,
            pct: self.pct + (end.pct - self.pct) * t,
        }
    }
    fn css(self, property: usize) -> String {
        if property == 18 {
            return self.px.clamp(0., 1.).to_string();
        }
        if self.pct == 0. {
            format!("{}px", self.px)
        } else if self.px == 0. {
            format!("{}%", self.pct * 100.)
        } else {
            format!("calc({}% + {}px)", self.pct * 100., self.px)
        }
    }
}

/// CSS Easing 2 #linear-easing-function. Keep percentages in authored
/// units so serialization and canonicalization have one source of truth.
#[derive(Clone, Copy, Debug, PartialEq)]
pub(super) struct ControlPoint {
    input: f64,
    output: f64,
    explicit: bool,
}

fn linear_points(text: &str) -> Option<Vec<ControlPoint>> {
    let args = text.strip_prefix("linear(")?.strip_suffix(')')?;
    let mut points = Vec::new();
    for stop in split_top_level_commas(args) {
        let mut output = None;
        let mut inputs = [None; 2];
        let mut inputs_first = false;
        let mut count = 0;
        for token in split_top_level_ws(stop) {
            let (value, percentage) = properties::numeric::easing_coordinate(token)?;
            if percentage {
                // The one or two percentages are a single grammar
                // component. They cannot straddle the number.
                if output.is_some() && count != 0 && inputs_first {
                    return None;
                }
                *inputs.get_mut(count)? = Some(value);
                count += 1;
                inputs_first |= output.is_none();
            } else if output.replace(value).is_some() {
                return None;
            }
        }
        let output = output?;
        for input in &inputs[..count.max(1)] {
            points.push(ControlPoint {
                input: input.unwrap_or_default(),
                output,
                explicit: input.is_some(),
            });
        }
    }
    let last = points.len().checked_sub(1)?;
    if !points[last].explicit && last != 0 {
        points[last].input = 100.;
    }
    let mut prior = 0;
    for i in 1..points.len() {
        if !points[i].explicit && i != last {
            continue;
        }
        let start = points[prior].input;
        let end = points[i].input.max(start);
        points[i].input = end;
        let step = (end - start) / (i - prior) as f64;
        for (j, point) in points[prior + 1..i].iter_mut().enumerate() {
            point.input = start + step * (j + 1) as f64;
        }
        prior = i;
    }
    Some(points)
}

fn sample_linear(points: &[ControlPoint], t: f64, before: bool) -> f64 {
    // CSS Easing 2 #linear-easing-function-output. A repeated
    // input selects its last output, except at the first point
    // with the before flag. Extend the first/last segment outside.
    let x = t * 100.;
    if points.len() == 1 || before && x == points[0].input {
        return points[0].output;
    }
    let i = points.partition_point(|p| p.input <= x);
    if i > 0 && x == points[i - 1].input {
        return points[i - 1].output;
    }
    let j = i.clamp(1, points.len() - 1);
    let (a, b) = (points[j - 1], points[j]);
    if a.input == b.input {
        return if i == 0 { a.output } else { b.output };
    }
    a.output + (b.output - a.output) * ((x - a.input) / (b.input - a.input))
}

pub(super) fn normalized_easing(value: &str) -> Option<String> {
    let value = value.trim().to_ascii_lowercase();
    if value.starts_with("linear(") {
        let points = linear_points(&value)?;
        let points = points
            .iter()
            .map(|p| {
                let mut out = cssom::css_number(p.output);
                if p.explicit {
                    out.push(' ');
                    out.push_str(&cssom::css_number(p.input));
                    out.push('%');
                }
                out
            })
            .collect::<Vec<_>>();
        return Some(format!("linear({})", points.join(", ")));
    }
    match Easing::parse(&value)? {
        Easing::Bezier(x1, y1, x2, y2) if value.starts_with("cubic-bezier(") => {
            let [x1, y1, x2, y2] = [x1, y1, x2, y2].map(cssom::css_number);
            Some(format!("cubic-bezier({x1}, {y1}, {x2}, {y2})"))
        }
        Easing::Steps(n, start, delta) => {
            let suffix = match delta {
                1 => ", jump-both",
                -1 => ", jump-none",
                _ if start && value.contains("jump-start") => ", jump-start",
                _ if start => ", start",
                _ => "",
            };
            Some(format!("steps({n}{suffix})"))
        }
        _ => Some(value),
    }
}

pub(super) fn specified_list(name: &str, value: &str) -> Option<String> {
    if wide_keyword(value).is_some() {
        return Some(value.to_ascii_lowercase());
    }
    Some(
        split_top_level_commas(value)
            .into_iter()
            .map(|part| {
                if name == "transition-property" {
                    Some(property_ident(part.trim()))
                } else {
                    normalized_easing(part)
                }
            })
            .collect::<Option<Vec<_>>>()?
            .join(", "),
    )
}

fn property_ident(raw: &str) -> String {
    // CSS Transitions 1 #transition-property-property. Preserve an
    // unknown custom-ident and custom property case.
    if raw.bytes().any(|c| c.is_ascii_uppercase()) && !raw.starts_with("--") {
        let lower = raw.to_ascii_lowercase();
        if matches!(lower.as_str(), "none" | "all" | "default")
            || !cssom::property_names(&lower).is_empty()
        {
            return lower;
        }
    }
    raw.to_owned()
}

#[derive(Clone, Debug, PartialEq)]
pub(super) enum Easing {
    Linear,
    Piecewise(std::sync::Arc<[ControlPoint]>),
    Bezier(f64, f64, f64, f64),
    Steps(u32, bool, i32),
}
impl Easing {
    pub(super) fn retained_bytes(&self) -> usize {
        match self {
            Self::Piecewise(points) => std::mem::size_of_val(points.as_ref()),
            _ => 0,
        }
    }
    pub(super) fn parse(value: &str) -> Option<Self> {
        let value = value.trim().to_ascii_lowercase();
        Some(match value.as_str() {
            "linear" => Self::Linear,
            _ if value.starts_with("linear(") => Self::Piecewise(linear_points(&value)?.into()),
            "ease" => Self::Bezier(0.25, 0.1, 0.25, 1.),
            "ease-in" => Self::Bezier(0.42, 0., 1., 1.),
            "ease-out" => Self::Bezier(0., 0., 0.58, 1.),
            "ease-in-out" => Self::Bezier(0.42, 0., 0.58, 1.),
            "step-start" => Self::Steps(1, true, 0),
            "step-end" => Self::Steps(1, false, 0),
            _ => {
                if let Some(s) = value
                    .strip_prefix("cubic-bezier(")
                    .and_then(|s| s.strip_suffix(')'))
                {
                    let parts = split_top_level_commas(s);
                    let [a, b, c, d] = parts.as_slice() else {
                        return None;
                    };
                    let number = |raw: &str, input: bool| {
                        let text = raw.trim();
                        let (n, pct) = properties::numeric::easing_coordinate(text)?;
                        if pct || !n.is_finite() || n.abs() > f64::from(f32::MAX) {
                            return None;
                        }
                        if input && !(0.0..=1.0).contains(&n) {
                            return crate::layout2::value::is_math_function(text)
                                .then_some(n.clamp(0., 1.));
                        }
                        Some(n)
                    };
                    Self::Bezier(
                        number(a, true)?,
                        number(b, false)?,
                        number(c, true)?,
                        number(d, false)?,
                    )
                } else {
                    let s = value.strip_prefix("steps(")?.strip_suffix(')')?;
                    let parts = split_top_level_commas(s);
                    if parts.len() > 2 {
                        return None;
                    }
                    let (start, delta) = match parts.get(1).map_or("end", |p| p.trim()) {
                        "start" | "jump-start" => (true, 0),
                        "end" | "jump-end" => (false, 0),
                        "jump-both" => (true, 1),
                        "jump-none" => (false, -1),
                        _ => return None,
                    };
                    let n = properties::numeric::step_count(
                        parts.first()?.trim(),
                        if delta == -1 { 2 } else { 1 },
                    )?;
                    Self::Steps(n, start, delta)
                }
            }
        })
    }
    pub(super) fn sample(&self, x: f32) -> f32 {
        self.sample_at(f64::from(x), false)
            .clamp(f64::from(f32::MIN), f64::from(f32::MAX)) as f32
    }

    /// Web Animations #calculating-the-transformed-progress uses double
    /// precision and the CSS Easing 1 before flag at step boundaries.
    pub(super) fn sample_at(&self, x: f64, before: bool) -> f64 {
        match *self {
            Self::Piecewise(ref points) => sample_linear(points, x, before),
            Self::Linear => x,
            Self::Steps(n, start, delta) => {
                let scaled = x * f64::from(n);
                let mut step = scaled.floor() + if start { 1. } else { 0. };
                if before && scaled.fract() == 0. {
                    step -= 1.;
                }
                let jumps = f64::from(n) + f64::from(delta);
                if x >= 0. {
                    step = step.max(0.);
                }
                if x <= 1. {
                    step = step.min(jumps);
                }
                step / jumps
            }
            Self::Bezier(x1, y1, x2, y2) => cubic_bezier(x, [x1, y1, x2, y2]),
        }
    }
}

/// CSS Easing 2 #cubic-bezier-easing-functions. Input is x, not the
/// curve parameter. For chained easing functions x can lie outside the
/// unit interval, in which case extend the appropriate endpoint tangent.
pub(super) fn cubic_bezier(x: f64, [x1, y1, x2, y2]: [f64; 4]) -> f64 {
    if x == 0. || x == 1. {
        return x;
    }
    if x < 0. {
        return if x1 > 0. {
            x * y1 / x1
        } else if x2 > 0. {
            x * y2 / x2
        } else {
            0.
        };
    }
    if x > 1. {
        return if x2 < 1. {
            1. + (x - 1.) * (1. - y2) / (1. - x2)
        } else if x1 < 1. {
            1. + (x - 1.) * (1. - y1) / (1. - x1)
        } else {
            1.
        };
    }
    if x1 == y1 && x2 == y2 {
        return x;
    }
    let curve = |t: f64, a: f64, b: f64| {
        let u = 1. - t;
        3. * u * u * t * a + 3. * u * t * t * b + t * t * t
    };
    // Newton usually converges in a handful of steps. Keep a bracket for
    // zero derivatives and use bisection if the tangent steps outside it.
    // Stop on an exact root, in particular at symmetric keyframe midpoints.
    let (mut lo, mut hi, mut t) = (0., 1., x);
    for step in 0..42 {
        let error = curve(t, x1, x2) - x;
        if error.abs() <= 1e-13 * x.min(1. - x) {
            break;
        }
        if error < 0. {
            lo = t;
        } else {
            hi = t;
        }
        if step < 10 {
            let u = 1. - t;
            let slope = 3. * (u * u * x1 + 2. * u * t * (x2 - x1) + t * t * (1. - x2));
            if slope > 0. {
                let next = t - error / slope;
                if next > lo && next < hi {
                    t = next;
                    continue;
                }
            }
        }
        t = (lo + hi) * 0.5;
    }
    // Overshoot is allowed. Only the animated property's own range
    // constrains the interpolated value.
    curve(t, y1, y2)
}

/// A <time> in seconds: a literal, or a math function resolving to <time>
/// (CSS Values 4 #calc-type-checking), as the shorthand classifies it.
fn time(value: &str) -> Option<f64> {
    if let Some(seconds) = properties::numeric::math_seconds(value) {
        return Some(seconds);
    }
    let value = value.trim().to_ascii_lowercase();
    let (n, scale) = if let Some(n) = value.strip_suffix("ms") {
        (n, 0.001)
    } else {
        (value.strip_suffix('s')?, 1.)
    };
    n.parse::<f64>()
        .ok()
        .filter(|n| n.is_finite())
        .map(|n| n * scale)
}

pub(super) fn expand(value: &str) -> Vec<(String, String)> {
    if wide_keyword(value).is_some() {
        return LONGHANDS
            .iter()
            .map(|name| ((*name).into(), value.into()))
            .collect();
    }
    let segments = split_top_level_commas(value);
    let mut lists: [Vec<String>; LONGHANDS.len()] = std::array::from_fn(|_| vec![]);
    for segment in &segments {
        let (mut property, mut duration, mut timing, mut delay) = (None, None, None, None);
        let mut behavior = None;
        for token in split_top_level_ws(segment) {
            if let Some(t) = time(token) {
                if duration.is_none() {
                    // A negative literal is invalid; a calculation clamps
                    // (CSS Values 4 #calc-range).
                    if t < 0. && !crate::layout2::value::is_math_function(token) {
                        return vec![];
                    }
                    duration = Some(token);
                } else if delay.is_none() {
                    delay = Some(token);
                } else {
                    return vec![];
                }
            } else if timing.is_none()
                && let Some(value) = normalized_easing(token)
            {
                timing = Some(value);
            } else if behavior.is_none()
                && (token.eq_ignore_ascii_case("allow-discrete")
                    || token.eq_ignore_ascii_case("normal"))
            {
                behavior = Some(token);
            } else if property.is_none()
                && properties::ident(token).is_some()
                && wide_keyword(token).is_none()
                && token != "default"
            {
                property = Some(token);
            } else {
                return vec![];
            }
        }
        if segment.trim().is_empty() || (segments.len() > 1 && property == Some("none")) {
            return vec![];
        }
        for (list, value) in lists.iter_mut().zip([
            &property_ident(property.unwrap_or("all")),
            &normalize_css_value(duration.unwrap_or("0s")),
            timing.as_deref().unwrap_or("ease"),
            &normalize_css_value(delay.unwrap_or("0s")),
            &behavior.unwrap_or("normal").to_ascii_lowercase(),
        ]) {
            list.push(value.into());
        }
    }
    LONGHANDS
        .iter()
        .zip(lists)
        .map(|(name, values)| ((*name).into(), values.join(", ")))
        .collect()
}

pub(super) fn valid_longhand(name: &str, value: &str) -> bool {
    if wide_keyword(value).is_some() || has_substitution_function(value) {
        return true;
    }
    let Ok(value) = properties::numeric::specified_literals(name, value) else {
        return false;
    };
    let parts = split_top_level_commas(&value)
        .into_iter()
        .map(str::trim)
        .collect::<Vec<_>>();
    !parts.is_empty()
        && parts.iter().all(|v| match name {
            "transition-duration" => time(v).is_some_and(|t| t >= 0.),
            "transition-delay" => time(v).is_some(),
            "transition-timing-function" => Easing::parse(v).is_some(),
            "transition-behavior" => matches!(*v, "normal" | "allow-discrete"),
            "transition-property" => {
                properties::ident(v).is_some()
                    && wide_keyword(v).is_none()
                    && *v != "default"
                    && (*v != "none" || parts.len() == 1)
            }
            _ => true,
        })
}

#[derive(Clone)]
struct Parameters {
    allow_discrete: bool,
    duration: f64,
    delay: f64,
    easing: Easing,
}
fn parameters(dom: &Dom, target: StyleTarget) -> [Option<Parameters>; COUNT] {
    let values = LONGHANDS.map(|p| {
        target_value(dom, target, p).unwrap_or_else(|| {
            match p {
                "transition-property" => "all",
                "transition-timing-function" => "ease",
                "transition-behavior" => "normal",
                _ => "0s",
            }
            .into()
        })
    });
    let lists = values.each_ref().map(|v| split_top_level_commas(v));
    let mut out = std::array::from_fn(|_| None);
    for (i, property) in lists[0].iter().enumerate() {
        let property = property.trim();
        let value = |n: usize| {
            lists[n]
                .get(i % lists[n].len().max(1))
                .copied()
                .unwrap_or("")
        };
        let Some(duration) = time(value(1)).filter(|t| *t >= 0.) else {
            continue;
        };
        let Some(delay) = time(value(3)) else {
            continue;
        };
        let Some(easing) = Easing::parse(value(2)) else {
            continue;
        };
        let names = cssom::property_names(property);
        for (j, p) in PROPERTIES.iter().chain(EXTENDED.iter()).enumerate() {
            if property == "all" || names.iter().any(|name| name == p) {
                out[j] = Some(Parameters {
                    allow_discrete: value(4).trim() == "allow-discrete",
                    duration,
                    delay,
                    easing: easing.clone(),
                });
            }
        }
    }
    out
}

struct Running {
    controller: Option<Controller>,
    from: Animated,
    to: Animated,
    reversing_from: Animated,
    factor: f64,
    start: f64,
    duration: f64,
    delay: f64,
    easing: Easing,
    started: bool,
    generation: u64,
    tree_order: usize,
}

/// DOM-free operands for a transition underneath a retained animation stack.
/// CSS Animations 2 #animation-composition / Web Animations #effect-composition.
#[derive(Clone, Debug, PartialEq)]
pub(super) struct CompositorTransition {
    from: Animated,
    to: Animated,
    start: f64,
    duration: f64,
    easing: Easing,
}

impl CompositorTransition {
    pub(super) fn sample(&self, now: f64) -> values::Value {
        let progress = if now < self.start {
            0.
        } else if self.duration == 0. {
            1.
        } else {
            ((now - self.start) / self.duration).clamp(0., 1.) as f32
        };
        match self
            .from
            .mix(&self.to, self.easing.sample(progress), &|| None)
        {
            Animated::Transform(transform) => values::Value::Transform(transform),
            Animated::Linear(value) => values::Value::Number(value.px.clamp(0., 1.)),
            Animated::Value(_, value) => value,
        }
    }

    pub(super) fn wake(&self, now: f64) -> Option<f64> {
        if now < self.start {
            Some(self.start - now)
        } else if now < self.start + self.duration {
            Some(0.)
        } else {
            None
        }
    }

    pub(super) fn retained_bytes(&self) -> usize {
        std::mem::size_of::<Self>()
            + self.from.retained_bytes()
            + self.to.retained_bytes()
            + self.easing.retained_bytes()
    }
}
impl Running {
    fn progress(&self, now: f64) -> f32 {
        if let Some(control) = &self.controller {
            return control.progress.unwrap_or(1.) as f32;
        }
        if now < self.start {
            0.
        } else if self.duration == 0. {
            1.
        } else {
            self.easing
                .sample(((now - self.start) / self.duration).clamp(0., 1.) as f32)
        }
    }

    fn sampled(&self) -> bool {
        self.controller
            .as_ref()
            .is_none_or(|c| !c.substitute && c.progress.is_some())
    }

    /// CSS Display 4 #display-animation and CSS Position 4 #overlay.
    /// The open interval uses the visible value. Test the already parsed
    /// endpoints directly, without allocating CSS strings during a walk.
    fn exiting(&self, now: f64) -> bool {
        matches!(&self.to, Animated::Value(Kind::Display | Kind::Overlay, values::Value::Other(v)) if v == "none")
            && self.sampled()
            && self.progress(now) < 1.
    }
    fn value(&self, now: f64, current: Current<'_>) -> Animated {
        self.from.mix(&self.to, self.progress(now), current)
    }
    fn elapsed(&self, now: f64) -> f64 {
        (now - self.start).clamp(0., self.duration)
    }
    fn event(&self, key: Key, kind: &'static str, elapsed: f64, time: f64) -> PendingEvent {
        PendingEvent {
            event: (
                key.0.0,
                property_name(key.1),
                kind,
                elapsed,
                pseudo_selector(key.0),
            ),
            time,
            generation: self.generation,
            tree_order: self.tree_order,
        }
    }
}

#[derive(Default)]
pub(super) struct State {
    sample_changed: bool,
    /// Owners removed since the last style change. Shared with CSS
    /// Animations so a subtree removal needs at most one walk.
    disconnected: FxHashSet<NodeId>,
    /// CSS Display 4 #display-animation: the transition keeps a box for
    /// painting an exit even though the underlying display is already none.
    pub(super) exiting_display: FxHashSet<NodeId>,
    retired: Vec<(NodeId, u64, f64)>,
    epoch: Option<u64>,
    style_stamp: (u64, u64),
    invalid: RefCell<FxHashSet<NodeId>>,
    all_invalid: Cell<bool>,
    now: f64,
    before: FxHashMap<StyleTarget, Values>,
    /// `EXTENDED` endpoints of the elements whose style transitions any of
    /// them (see `extended_interest`).
    before_extended: FxHashMap<StyleTarget, ExtendedValues>,
    /// CSS Transitions 1 #starting: the before-change style is every
    /// property's computed value as of the previous style change event, so
    /// a transition declared only in the after-change style (`a:hover {
    /// color: red; transition: color 1s }`) starts from the value before
    /// it. `before_extended` holds the elements already transitioning
    /// `EXTENDED` properties; these snapshots hold, for every other
    /// participating element, the `EXTENDED` properties that the
    /// document's transitions name (`watch`, a bit per property).
    snapshots: FxHashMap<StyleTarget, Snapshot>,
    interned: FxHashSet<Snapshot>,
    watch: u64,
    has_starting_style: bool,
    /// The style revision `watch` was collected for.
    watch_epoch: Option<u64>,
    running: FxHashMap<Key, Running>,
    replacements: FxHashMap<Key, TransitionEffect>,
    completed: FxHashMap<Key, Animated>,
    values: FxHashMap<Key, String>,
    background_color_only: bool,
    affects_typed: bool,
    events: Vec<PendingEvent>,
    generation: u64,
    /// Endpoints computed by a parallel style pass for the next update.
    prepared: RefCell<Option<Prepared>>,
    #[cfg(test)]
    last_recomputed: usize,
    #[cfg(test)]
    pub(super) last_prepared: usize,
}

/// Per element, its endpoints (`None`: it does not participate), as a
/// parallel style pass computed them for one revision of the document
/// (style value, page font and DOM epochs).
pub(super) struct Prepared {
    pub(super) stamp: (u64, u64, u64),
    pub(super) endpoints: FxHashMap<NodeId, Option<Endpoints>>,
}

/// One element's endpoints, computed ahead of the update that reads them.
pub(super) struct Endpoints(Values);

/// `id`'s endpoints as the next update computes them (see `endpoints`).
pub(super) fn endpoints_ahead<D: crate::layout2::UnitSource + ?Sized>(
    dom: &D,
    id: NodeId,
    vp: Vp,
) -> Endpoints {
    Endpoints(endpoints(dom, id, vp))
}

impl State {
    /// Offer the next update endpoints computed elsewhere for `stamp`.
    pub(super) fn prepare(&self, prepared: Prepared) {
        *self.prepared.borrow_mut() = Some(prepared);
    }

    pub(super) fn remove_node(&mut self, node: NodeId) {
        self.disconnected.remove(&node);
        self.exiting_display.remove(&node);
        self.invalid.get_mut().remove(&node);
        for target in std::iter::once(None)
            .chain(PseudoEl::ALL.map(Some))
            .map(|pseudo| (node, pseudo))
        {
            let tracked = self.before.remove(&target).is_some();
            self.before_extended.remove(&target);
            self.snapshots.remove(&target);
            if !tracked && target.1.is_some() {
                // A pseudo-element without endpoints has no transitions.
                continue;
            }
            for property in 0..COUNT {
                // Running and pending transition targets are native roots.
                // Completed/value caches do not root nodes and can be removed
                // directly without scanning old transitions.
                debug_assert!(!self.running.contains_key(&(target, property)));
                self.completed.remove(&(target, property));
                self.values.remove(&(target, property));
            }
        }
        macro_rules! shrink {
            ($($field:ident),+ $(,)?) => {$(
                if self.$field.capacity() > self.$field.len().saturating_mul(4).max(64) {
                    self.$field.shrink_to(self.$field.len().saturating_mul(2));
                }
            )+};
        }
        shrink!(before, before_extended, snapshots, completed, values);
        let invalid = self.invalid.get_mut();
        if invalid.capacity() > invalid.len().saturating_mul(4).max(64) {
            invalid.shrink_to(invalid.len().saturating_mul(2));
        }
    }

    pub(super) fn visit_gc_roots(&self, visit: &mut dyn FnMut(NodeId)) {
        for &((node, _), _) in self.running.keys() {
            visit(node);
        }
        for event in &self.events {
            visit(event.event.0);
        }
    }

    pub(super) fn retain_nodes(&mut self, live: &dyn Fn(NodeId) -> bool) {
        self.retired.retain(|(doc, _, _)| live(*doc));
        self.disconnected.retain(|&id| live(id));
        self.exiting_display.retain(|&id| live(id));
        self.invalid.get_mut().retain(|&id| live(id));
        self.before.retain(|&(id, _), _| live(id));
        self.before_extended.retain(|&(id, _), _| live(id));
        self.snapshots.retain(|&(id, _), _| live(id));
        self.release_snapshots();
        self.running.retain(|((id, _), _), _| live(*id));
        self.replacements.retain(|((id, _), _), _| live(*id));
        self.completed.retain(|((id, _), _), _| live(*id));
        self.values.retain(|((id, _), _), _| live(*id));
        self.update_sampled_value_scope();
        self.events.retain(|event| live(event.event.0));
        macro_rules! shrink {
            ($($field:ident),+ $(,)?) => {$(
                if self.$field.capacity() > self.$field.len().saturating_mul(4).max(64) {
                    self.$field.shrink_to(self.$field.len().saturating_mul(2));
                }
            )+};
        }
        shrink!(
            disconnected,
            exiting_display,
            before,
            before_extended,
            snapshots,
            running,
            replacements,
            completed,
            values,
            events
        );
        let invalid = self.invalid.get_mut();
        if invalid.capacity() > invalid.len().saturating_mul(4).max(64) {
            invalid.shrink_to(invalid.len().saturating_mul(2));
        }
    }

    pub(super) fn invalidate(&self, id: NodeId) {
        self.invalid.borrow_mut().insert(id);
    }
    pub(super) fn invalidate_all(&self) {
        self.all_invalid.set(true);
        self.invalid.borrow_mut().clear();
    }
    /// CSS Position 4 #remove-an-element-from-the-top-layer-immediately.
    /// Do not retain a transition or a sampled value across removal.
    pub(super) fn discard_overlay(&mut self, id: NodeId) {
        let key = ((id, None), property_index("overlay").unwrap());
        self.cancel(key, self.now);
        self.completed.remove(&key);
        if self.values.remove(&key).is_some() {
            self.update_sampled_value_scope();
        }
    }
    pub(super) fn watched_overlay(&self, id: NodeId) -> bool {
        let target = (id, None);
        self.before_extended.contains_key(&target)
            || self.snapshots.get(&target).is_some_and(|s| {
                s.get(property_index("overlay").unwrap() - PROPERTIES.len())
                    .is_some()
            })
    }

    /// Inspect an exit while computing the after-change style with the
    /// transition origin temporarily detached.
    fn exiting(&self, id: NodeId, name: &str, now: f64) -> bool {
        self.running
            .get(&((id, None), property_index(name).unwrap()))
            .is_some_and(|r| r.exiting(now))
    }

    /// CSS Transitions 2 #transition-behavior-property. A new, matching
    /// discrete display transition keeps the element and descendants
    /// rendered for the style change that would otherwise drop their
    /// before-change style. Hidden subtrees cannot start one from scratch.
    fn keeps_display(&self, dom: &Dom, id: NodeId, now: f64) -> bool {
        let target = (id, None);
        if !self.before.contains_key(&target) {
            return false;
        }
        let property = property_index("display").unwrap();
        let active = self.exiting(id, "display", now);
        let j = property - PROPERTIES.len();
        let from_visible = self.before_extended.get(&target)
            .and_then(|values| values[j].as_ref())
            .map(|v| matches!(v, Animated::Value(Kind::Display, values::Value::Other(v)) if v != "none"))
            .unwrap_or_else(|| self.snapshots.get(&target)
                .is_some_and(|s| s.get(j).is_some_and(|v| v != "none")));
        (from_visible || active)
            && declares_transition(dom, target)
            && parameters(dom, target)[property]
                .as_ref()
                .is_some_and(|p| p.allow_discrete && (p.duration + p.delay > 0. || active))
    }

    /// Only at the boundary where the last displayed box disappears do
    /// we have to revisit the subtree. Walk overlapping exits once, even
    /// when parent and child finish on the same frame.
    fn expire_boxes(&mut self, dom: &Dom, now: f64) {
        if !self.exiting_display.is_empty() {
            let mut roots = self
                .exiting_display
                .iter()
                .copied()
                .filter(|&id| !self.exiting(id, "display", now))
                .collect::<Vec<_>>();
            let mut visited = FxHashSet::default();
            while let Some(id) = roots.pop() {
                if dom.is_valid(id) && visited.insert(id) {
                    dom.animations.invalidate(id);
                    dom.push_composed_children(id, &mut roots);
                }
            }
            self.invalid.get_mut().extend(visited);
        }
        for &id in &dom.top_layer {
            if dom
                .element_states
                .get(&id)
                .is_some_and(|e| e.pending_overlay_removal)
                && !self.exiting(id, "overlay", now)
            {
                self.invalid.get_mut().insert(id);
            }
        }
    }

    /// No transition is running or holds a transition-origin value.
    pub(super) fn idle(&self) -> bool {
        self.running.is_empty() && self.values.is_empty()
    }

    pub(super) fn blocks_typed_memo(&self) -> bool {
        if self.values.is_empty() {
            // A target can be removed between samples. Until the next
            // update only running transitions still require a bypass.
            !self.running.is_empty()
        } else {
            self.affects_typed
        }
    }

    fn update_sampled_value_scope(&mut self) {
        self.affects_typed = self.values.keys().any(|&(_, property)| {
            !super::computed_cache::sample_preserves_typed(property_name(property))
        });
        self.background_color_only = self
            .values
            .keys()
            .all(|&(_, property)| property_name(property) == "background-color");
    }

    fn sampled_property_index(&self, name: &str) -> Option<usize> {
        // CSS Backgrounds 3 #background-color defines a computed color
        // independent of other properties' base styles. Bypass the memo for
        // this property (including explicit inheritance) while those are
        // the only samples. Other transitions can affect e.g. relative units.
        if self.values.is_empty() || (self.background_color_only && name != "background-color") {
            return None;
        }
        property_index(name)
    }

    pub(super) fn affects_computation(&self, name: &str) -> bool {
        // #top-styling also changes the computed position of the box.
        // Do not store that temporary adjustment in the base style row.
        self.sampled_property_index(if name == "position" { "overlay" } else { name })
            .is_some()
    }
    pub(super) fn value(&self, id: NodeId, name: &str) -> Option<String> {
        let property = self.sampled_property_index(name)?;
        self.values.get(&((id, None), property)).cloned()
    }

    pub(super) fn compositor_transition(
        &self,
        id: NodeId,
        name: &str,
    ) -> Option<CompositorTransition> {
        if !matches!(name, "transform" | "opacity") {
            return None;
        }
        let property = property_index(name)?;
        let transition = self.running.get(&((id, None), property))?;
        if transition.controller.is_some() {
            return None;
        }
        if [&transition.from, &transition.to]
            .into_iter()
            .any(|value| matches!(value, Animated::Transform(transform) if !transform.affine()))
        {
            return None;
        }
        Some(CompositorTransition {
            from: transition.from.clone(),
            to: transition.to.clone(),
            start: transition.start,
            duration: transition.duration,
            easing: transition.easing.clone(),
        })
    }
    /// The transition-origin value of `name` on `id`'s `which`
    /// pseudo-element.
    pub(super) fn pseudo_value(&self, id: NodeId, which: PseudoEl, name: &str) -> Option<String> {
        let property = self.sampled_property_index(name)?;
        self.values.get(&((id, Some(which)), property)).cloned()
    }
    pub(super) fn retained_bytes(&self) -> usize {
        (self.invalid.borrow().capacity()
            + self.disconnected.capacity()
            + self.exiting_display.capacity())
            * std::mem::size_of::<NodeId>()
            + self.before.capacity() * std::mem::size_of::<(StyleTarget, Values)>()
            + self
                .before_extended
                .values()
                .map(|v| v.len() * std::mem::size_of::<Option<Animated>>())
                .sum::<usize>()
            + self.snapshots.capacity() * std::mem::size_of::<(StyleTarget, Snapshot)>()
            + self
                .interned
                .iter()
                .map(|snapshot| {
                    std::mem::size_of::<WatchedValues>()
                        + snapshot.slots.len() * std::mem::size_of::<Option<Box<str>>>()
                        + snapshot
                            .slots
                            .iter()
                            .flatten()
                            .map(|v| v.len())
                            .sum::<usize>()
                })
                .sum::<usize>()
            + self.retired.capacity() * std::mem::size_of::<(NodeId, u64, f64)>()
            + self.running.capacity() * std::mem::size_of::<(Key, Running)>()
            + self.replacements.capacity() * std::mem::size_of::<(Key, TransitionEffect)>()
            + self
                .replacements
                .values()
                .map(TransitionEffect::bytes)
                .sum::<usize>()
            + self
                .running
                .values()
                .map(|r| r.easing.retained_bytes())
                .sum::<usize>()
            + self.completed.capacity() * std::mem::size_of::<(Key, Animated)>()
            + self.values.capacity() * std::mem::size_of::<(Key, String)>()
            + self.values.values().map(String::capacity).sum::<usize>()
            + self.events.capacity() * std::mem::size_of::<PendingEvent>()
            + self
                .before
                .values()
                .flat_map(|v| v.iter().flatten())
                .map(Animated::retained_bytes)
                .sum::<usize>()
            + self
                .completed
                .values()
                .map(Animated::retained_bytes)
                .sum::<usize>()
            + self
                .running
                .values()
                .map(|v| {
                    v.from.retained_bytes()
                        + v.to.retained_bytes()
                        + v.reversing_from.retained_bytes()
                })
                .sum::<usize>()
    }
    /// Share an equal snapshot (most elements repeat a few computed styles).
    fn intern(&mut self, values: WatchedValues) -> Snapshot {
        if let Some(existing) = self.interned.get(&values) {
            return existing.clone();
        }
        let snapshot = std::rc::Rc::new(values);
        self.interned.insert(snapshot.clone());
        snapshot
    }

    /// Drop interned snapshots no element holds any more.
    fn release_snapshots(&mut self) {
        if self.interned.len() > 64 && self.interned.len() > self.snapshots.len() / 4 {
            self.interned
                .retain(|snapshot| std::rc::Rc::strong_count(snapshot) > 1);
        }
    }

    fn remove_transition(&mut self, key: Key, now: f64) -> Option<Running> {
        let old = self.running.remove(&key)?;
        if !self.replacements.is_empty() {
            self.replacements.remove(&key);
        }
        if let Some(control) = &old.controller {
            self.retired.push((control.document, control.id, now));
            control.progress?;
        } else {
            self.events
                .push(old.event(key, "transitioncancel", old.elapsed(now), now));
        }
        Some(old)
    }
    fn cancel(&mut self, key: Key, now: f64) {
        self.remove_transition(key, now);
    }

    /// CSS Transitions 1 #starting: "If an element is no longer in the
    /// document, implementations must cancel any running transitions on it",
    /// for elements that left this arena for another of the group
    /// (`Dom::transplant_subtree`), at the time of the last update. Their
    /// `transitioncancel` events stay queued here, with the transitions'
    /// timeline; `remove_node` forgets the rest.
    pub(super) fn cancel_departed(&mut self, departed: &FxHashSet<NodeId>) {
        let now = self.now;
        let keys: Vec<Key> = self
            .running
            .keys()
            .copied()
            .filter(|((node, _), _)| departed.contains(node))
            .collect();
        for key in keys {
            self.cancel(key, now);
        }
    }
    fn advance(&mut self, now: f64) {
        let mut finished = vec![];
        for (&key, track) in &mut self.running {
            if track.controller.is_some() {
                continue;
            }
            if !track.started && now >= track.start {
                track.started = true;
                self.events.push(track.event(
                    key,
                    "transitionstart",
                    (-track.delay).clamp(0., track.duration),
                    track.start.max(track.start - track.delay),
                ));
            }
            if now >= track.start + track.duration {
                self.events.push(track.event(
                    key,
                    "transitionend",
                    track.duration,
                    track.start + track.duration,
                ));
                self.completed.insert(key, track.to.clone());
                finished.push(key);
            }
        }
        for key in finished {
            self.running.remove(&key);
        }
    }
}

/// CSS Animations 2 #animation-composite-order and CSS Transitions 2: an
/// element's own transitions come first, then its pseudo-elements' in
/// `::marker`, `::before`, `::after` order (other pseudo-elements after).
fn pseudo_rank(selector: &str) -> u8 {
    match selector {
        "" => 0,
        "::marker" => 1,
        "::before" => 2,
        "::after" => 3,
        _ => 4,
    }
}

/// CSS Transitions 1 #starting: the transitioned properties' computed
/// values as animatable endpoints.
fn endpoints<D: crate::layout2::UnitSource + ?Sized>(dom: &D, id: NodeId, vp: Vp) -> Values {
    endpoints_with(
        &|name| dom.computed_value_resolved(id, name),
        crate::layout2::Units::of(dom, id),
        vp,
    )
}

/// `endpoints` of a target whose computed values `value` reads, with its
/// font-relative `units`.
fn endpoints_with(
    value: &dyn Fn(&str) -> Option<String>,
    units: crate::layout2::Units,
    vp: Vp,
) -> Values {
    std::array::from_fn(|i| {
        // Transition endpoints are computed values, not CSSOM's
        // used-value serialization. Resolve relative lengths only
        // when needed; px, percentages and initial values do not
        // require selecting/shaping a font for every element.
        let value = value(PROPERTIES[i]);
        let value = value
            .as_deref()
            .or_else(|| cssom_initial_value(PROPERTIES[i]))?
            .trim();
        parse_endpoint(i, value, units, vp)
    })
}

fn parse_endpoint(i: usize, value: &str, units: crate::layout2::Units, vp: Vp) -> Option<Animated> {
    if i == 19 {
        return Transform::parse(value, units, vp).map(Animated::Transform);
    }
    if i == 18 {
        return parse_alpha(value).map(|px| {
            Animated::Linear(Linear {
                px: px.clamp(0., 1.),
                pct: 0.,
            })
        });
    }
    if matches!(
        value,
        "auto" | "none" | "min-content" | "max-content" | "fit-content"
    ) {
        return None;
    }
    if let Some(px) = value
        .strip_suffix("px")
        .unwrap_or(value)
        .parse::<f32>()
        .ok()
        .filter(|v| v.is_finite())
    {
        return Some(Animated::Linear(Linear { px, pct: 0. }));
    }
    if let Some(pct) = value
        .strip_suffix('%')
        .and_then(|s| s.parse::<f32>().ok())
        .filter(|v| v.is_finite())
    {
        return Some(Animated::Linear(Linear {
            px: 0.,
            pct: pct / 100.,
        }));
    }
    match Len::parse(value, units, vp)? {
        Len::Val(Length::Lin { k, b }) => Some(Animated::Linear(Linear {
            px: b,
            pct: k.unwrap_or(0.),
        })),
        _ => None,
    }
}

fn replacement_endpoint(
    dom: &Dom,
    target: StyleTarget,
    i: usize,
    value: &str,
    vp: Vp,
) -> Option<Animated> {
    if i < PROPERTIES.len() {
        let units = match target.1 {
            None => crate::layout2::Units::of(dom, target.0),
            Some(which) => crate::layout2::pseudo_units(dom, target.0, which),
        };
        parse_endpoint(i, value.trim(), units, vp)
    } else {
        let kind = Kind::of(property_name(i));
        Some(Animated::Value(
            kind,
            values::Value::parse(dom, target.0, kind, value, vp),
        ))
    }
}

/// The `EXTENDED` endpoints, as animation-model computed values.
fn extended_endpoints(dom: &Dom, target: StyleTarget, vp: Vp) -> ExtendedValues {
    let id = target.0;
    EXTENDED
        .iter()
        .map(|&name| {
            let value = target_value(dom, target, name);
            let value = value.as_deref().or_else(|| cssom_initial_value(name))?;
            let kind = Kind::of(name);
            Some(Animated::Value(
                kind,
                values::Value::parse(dom, id, kind, value, vp),
            ))
        })
        .collect()
}

/// The `EXTENDED` properties a `transition-property` list can name, as a
/// bit per property; `all`, an unknown or a `var()`-dependent list names
/// every one.
fn named_extended(list: &str) -> u64 {
    let all = (1u64 << EXTENDED.len()) - 1;
    if has_substitution_function(list) || wide_keyword(list).is_some() {
        return all;
    }
    let mut mask = 0;
    for item in split_top_level_commas(list) {
        let item = item.trim();
        if item.eq_ignore_ascii_case("all") {
            return all;
        }
        for name in cssom::property_names(&item.to_ascii_lowercase()).iter() {
            if let Some(index) = EXTENDED.iter().position(|p| p == name) {
                mask |= 1 << index;
            }
        }
    }
    mask
}

/// The `EXTENDED` properties the document's style sheets transition.
fn sheet_watch(dom: &Dom) -> (u64, bool) {
    let index = dom.style_index();
    let mut mask = 0;
    let mut starting = false;
    for rules in index.scopes.values() {
        for rule in rules {
            if rule.starting {
                starting = true;
                continue;
            }
            for (name, (_, value)) in &rule.decls {
                if name == "transition-property" {
                    mask |= named_extended(value);
                }
            }
        }
    }
    (mask, starting)
}

/// `target`'s computed values of the watched `EXTENDED` properties.
fn snapshot_values(
    dom: &Dom,
    target: StyleTarget,
    mask: u64,
    saved: Option<&WatchedValues>,
) -> WatchedValues {
    let mut bits = mask;
    let mut slots = Vec::with_capacity(bits.count_ones() as usize);
    while bits != 0 {
        let index = bits.trailing_zeros() as usize;
        bits &= bits - 1;
        let name = EXTENDED[index];
        let value = if let Some(previous) = saved.filter(|s| s.mask & (1 << index) != 0) {
            previous.get(index).map(Box::from)
        } else {
            target_value(dom, target, name)
                .map(String::into_boxed_str)
                .or_else(|| cssom_initial_value(name).map(Box::from))
        };
        slots.push(value);
    }
    WatchedValues {
        mask,
        slots: slots.into_boxed_slice(),
    }
}

/// Whether `id`'s style transitions any `EXTENDED` property: a matching
/// `transition-property` with a positive combined duration (CSS Transitions
/// 1 #starting). Only such elements keep `EXTENDED` before-change values.
fn extended_interest(params: &[Option<Parameters>; COUNT]) -> bool {
    params[PROPERTIES.len()..]
        .iter()
        .flatten()
        .any(|p| p.duration.max(0.) + p.delay > 0.)
}

/// Whether `target` declares any transition timing at all; the common
/// untransitioned element skips reading the transition lists.
fn declares_transition(dom: &Dom, target: StyleTarget) -> bool {
    ["transition-duration", "transition-delay"]
        .iter()
        .any(|name| {
            target_value(dom, target, name).is_some_and(|value| {
                split_top_level_commas(&value)
                    .iter()
                    .any(|v| v.trim() != "0s")
            })
        })
}

/// Resolve participation only along paths whose styles/tree membership changed.
/// CSS Transitions 1 #starting: detached or non-rendered elements have no
/// before/after pair. Memoizing common ancestors keeps a large dirty subtree
/// linear without traversing unrelated branches or relying on dirty-set order.
/// Ancestors are resolved first: nothing below a non-rendered ancestor needs
/// its own `display`, which layout never computes either (a full pass visits
/// every element, so hidden menus would otherwise each pay a cascade).
pub(super) fn participates<B: StyleBackend + ?Sized>(
    dom: ComputeView<'_, B>,
    node: NodeId,
    memo: &mut FxHashMap<NodeId, bool>,
) -> bool {
    participates_with(dom, node, memo, |_| false)
}

pub(super) fn participates_with<B: StyleBackend + ?Sized>(
    dom: ComputeView<'_, B>,
    node: NodeId,
    memo: &mut FxHashMap<NodeId, bool>,
    keep: impl Fn(NodeId) -> bool,
) -> bool {
    let mut path = Vec::new();
    let mut cursor = Some(node);
    let mut result = loop {
        let Some(id) = cursor else { break false };
        if id == dom.document() {
            break true;
        }
        if let Some(&result) = memo.get(&id) {
            break result;
        }
        path.push(id);
        if !dom.is_valid(id) {
            break false;
        }
        cursor = dom.parent_composed(id);
    };
    for &id in path.iter().rev() {
        result = result
            && dom.is_valid(id)
            && (dom.tag_name(id).is_none()
                || dom.computed_display(id).as_deref() != Some("none")
                || keep(id));
        memo.insert(id, result);
    }
    result
}

/// One transition update's shared inputs.
struct Pass<'a> {
    prepared: Option<&'a Prepared>,
    participation: FxHashMap<NodeId, bool>,
    tree_order: Option<FxHashMap<NodeId, usize>>,
    vp: Vp,
    now: f64,
    /// Targets with running transitions before this update.
    active: FxHashSet<StyleTarget>,
    defer_hidden: bool,
    replacements: FxHashMap<Key, String>,
}

/// `target`'s computed value of `name`: the element's, or its
/// pseudo-element's (which inherits from the element).
fn target_value(dom: &Dom, (id, pseudo): StyleTarget, name: &str) -> Option<String> {
    match pseudo {
        None if name == "display" => dom.effective_display(id),
        None => dom.computed_value_resolved(id, name),
        Some(which) => dom.pseudo_layout_value(id, which, name),
    }
}

impl Dom {
    /// CSS Transitions 1 #starting and CSSOM #update-style-attribute-for.
    /// An inline declaration can introduce transitions that no style
    /// sheet names. Save the missing endpoints before replacing the old
    /// declaration block. Keep earlier samples across multiple writes in
    /// the same style change, without expanding the whole document’s mask.
    pub(super) fn note_inline_transition(
        &mut self,
        id: NodeId,
        text: &str,
        declarations: Option<&cssom::Declarations>,
    ) {
        let target = (id, None);
        if self.transitions.before.is_empty()
            || !self.transitions.before.contains_key(&target)
            || self.transitions.before_extended.contains_key(&target)
        {
            return;
        }
        let prior = self
            .transitions
            .snapshots
            .get(&target)
            .map_or(0, |s| s.mask);
        let all = (1u64 << EXTENDED.len()) - 1;
        if prior == all {
            return;
        }
        let parsed;
        let declarations = if let Some(declarations) = declarations {
            declarations
        } else {
            if !(text
                .as_bytes()
                .windows(10)
                .any(|s| s.eq_ignore_ascii_case(b"transition"))
                || text.contains('\\'))
            {
                return;
            }
            parsed = cssom::parse_in(text, self.in_quirks_mode(id));
            &parsed
        };
        let mut properties = None;
        let mut timing = false;
        for (name, value, _) in declarations {
            match name.as_str() {
                "transition-property" => properties = Some(value.as_str()),
                "transition-duration" | "transition-delay" => timing = true,
                _ => {}
            }
        }
        let mask = match properties {
            Some(list) => named_extended(list),
            None if timing => all,
            None => return,
        };
        if mask & !prior != 0 {
            // As at the normal style checkpoint, an effect canceled
            // just before this write cannot supply an old endpoint.
            self.refresh_pending_animation_sample(self.transitions.now);
            let previous = self
                .transitions
                .snapshots
                .get(&target)
                .map(std::rc::Rc::as_ref);
            let fields = snapshot_values(self, target, prior | mask, previous);
            let stored = self.transitions.intern(fields);
            self.transitions.snapshots.insert(target, stored);
        }
    }

    /// Whether `id`'s `which` pseudo-element keeps transition endpoints:
    /// it is generated, and (for the markers and placeholders that every
    /// list item and placeholder text control generates) some rule styles
    /// that kind of pseudo-element at all.
    fn transition_pseudo_tracked(&self, id: NodeId, which: PseudoEl) -> bool {
        match which {
            PseudoEl::Marker if !self.style_index().has_marker => false,
            PseudoEl::Placeholder if !self.style_index().has_placeholder => false,
            PseudoEl::Before | PseudoEl::After
                if self
                    .cascaded_maps(id)
                    .pseudo(which)
                    .is_none_or(|map| map.is_empty())
                    && self.internal_marker(id, which.baked_style_attr()).is_none() =>
            {
                false
            }
            _ => self.pseudo_generated(id, which),
        }
    }

    /// CSS Transitions 2 #defining-before-change-style. Use the usual
    /// winner selection, inheritance, variable substitution and value
    /// computation for a provisional cascade confined to this target.
    /// The ordinary maps are restored before any other target is visited.
    fn starting_endpoints(
        &self,
        (id, pseudo): StyleTarget,
        extended: bool,
        vp: Vp,
    ) -> Option<(Values, Option<ExtendedValues>)> {
        let view = ComputeView(self);
        let normal = self.cascaded_maps(id);
        let starting = view.build_cascaded_maps(id, CascadePurpose::Starting(pseudo));
        view.discard_provisional_cascade_values(id);
        self.cascaded_cache.borrow_mut().put(
            id,
            self.style_value_epoch,
            std::rc::Rc::new(starting),
        );
        // Do not publish provisional computed values to a row shared by
        // siblings. The parent's row still supplies after-change values.
        self.computed_cache.borrow_mut().1.ensure_row(id);
        let display = match pseudo {
            None => self.computed_display(id),
            Some(which) => self.pseudo_layout_value(id, which, "display"),
        };
        let result = (display.as_deref() != Some("none")).then(|| {
            let values = match pseudo {
                None => endpoints(self, id, vp),
                Some(which) => endpoints_with(
                    &|name| self.pseudo_layout_value(id, which, name),
                    crate::layout2::pseudo_units(self, id, which),
                    vp,
                ),
            };
            (
                values,
                extended.then(|| extended_endpoints(self, (id, pseudo), vp)),
            )
        });
        view.discard_provisional_cascade_values(id);
        self.cascaded_cache
            .borrow_mut()
            .put(id, self.style_value_epoch, normal);
        result
    }

    /// CSS Transitions 1 #starting for one target: compare its
    /// before-change and after-change styles, and start, reverse, cancel or
    /// complete its transitions. Returns whether the target participates.
    fn transition_target(
        &self,
        state: &mut State,
        pass: &mut Pass<'_>,
        target: StyleTarget,
    ) -> bool {
        let (id, pseudo) = target;
        let (vp, now) = (pass.vp, pass.now);
        let known = match pseudo {
            None => pass
                .prepared
                .and_then(|prepared| prepared.endpoints.get(&id)),
            Some(_) => None,
        };
        let participating = match known {
            Some(Some(_)) => true,
            Some(None) if !state.before.contains_key(&target) => false,
            _ => {
                participates_with(ComputeView(self), id, &mut pass.participation, |node| {
                    state.keeps_display(self, node, now)
                }) && pseudo.is_none_or(|which| {
                    self.pseudo_generated(id, which)
                        || which == PseudoEl::Backdrop
                            && self.top_layer.contains(&id)
                            && state.exiting(id, "overlay", now)
                })
            }
        };
        if !participating {
            state.before.remove(&target);
            state.before_extended.remove(&target);
            state.snapshots.remove(&target);
            for property in 0..COUNT {
                state.cancel((target, property), now);
                state.completed.remove(&(target, property));
            }
            return false;
        }
        // CSS Containment 2 #cv-notes (10): skipped descendants cannot
        // start transitions, including on the change that reveals them.
        // Discard ordinary endpoints so the revealed style becomes the
        // next baseline. Leave existing effects and @starting-style to
        // their normal bookkeeping. The skipping box itself still animates.
        if pass.defer_hidden && !pass.active.contains(&target) && self.inside_hidden_contents(id) {
            if state.before.remove(&target).is_some() && !state.completed.is_empty() {
                for property in 0..COUNT {
                    state.completed.remove(&(target, property));
                }
            }
            state.before_extended.remove(&target);
            state.snapshots.remove(&target);
            return false;
        }
        #[cfg(test)]
        {
            state.last_recomputed += 1;
        }
        let values = match (known, pseudo) {
            (Some(Some(values)), _) => {
                #[cfg(test)]
                {
                    state.last_prepared += 1;
                }
                values.0.clone()
            }
            (_, None) => endpoints(self, id, vp),
            (_, Some(which)) => endpoints_with(
                &|name| self.pseudo_layout_value(id, which, name),
                crate::layout2::pseudo_units(self, id, which),
                vp,
            ),
        };
        // `EXTENDED` endpoints for targets transitioning them.
        let declares = declares_transition(self, target);
        let params = declares.then(|| parameters(self, target));
        let extended = params
            .as_ref()
            .is_some_and(extended_interest)
            .then(|| extended_endpoints(self, target, vp));
        if state.has_starting_style
            && declares
            && !state.before.contains_key(&target)
            && let Some((base, extra)) = self.starting_endpoints(target, extended.is_some(), vp)
        {
            state.before.insert(target, base);
            if let Some(extra) = extra {
                state.before_extended.insert(target, extra);
            }
        }
        // #starting: the before-change values of a target that did not
        // transition `EXTENDED` properties come from its snapshot of the
        // previous style change event.
        let before_extended = state.before_extended.get(&target).cloned().or_else(|| {
            let snapshot = state.snapshots.get(&target)?;
            extended.as_ref()?;
            Some(
                EXTENDED
                    .iter()
                    .enumerate()
                    .map(|(j, &name)| {
                        let kind = Kind::of(name);
                        snapshot.get(j).map(|value| {
                            Animated::Value(kind, values::Value::parse(self, id, kind, value, vp))
                        })
                    })
                    .collect(),
            )
        });
        // Without `EXTENDED` interest no transition reads the old snapshot:
        // the after-change values become the next event's before-change
        // values right away.
        if extended.is_none() {
            if state.watch != 0 {
                let snapshot = state.intern(snapshot_values(self, target, state.watch, None));
                state.snapshots.insert(target, snapshot);
            } else {
                state.snapshots.remove(&target);
            }
        }
        // The target's `currentcolor`: its computed `color`.
        let color = || {
            target_value(self, target, "color")
                .and_then(|value| values::Color::parse(self, id, &value))
        };
        if let Some(before) = state.before.get(&target).cloned() {
            if before == values
                && before_extended == extended
                && !pass.active.contains(&target)
                && !(0..COUNT).any(|i| state.completed.contains_key(&(target, i)))
            {
                return true;
            }
            let params = params.unwrap_or_else(|| parameters(self, target));
            for i in 0..COUNT {
                let key = (target, i);
                let (end, before_value) = if i < PROPERTIES.len() {
                    (values[i].clone(), before[i].clone())
                } else {
                    let j = i - PROPERTIES.len();
                    (
                        extended.as_ref().and_then(|values| values[j].clone()),
                        before_extended
                            .as_ref()
                            .and_then(|values| values[j].clone()),
                    )
                };
                let Some(end) = end else {
                    state.cancel(key, now);
                    state.completed.remove(&key);
                    continue;
                };
                let Some(p) = &params[i] else {
                    state.cancel(key, now);
                    state.completed.remove(&key);
                    continue;
                };
                if state.completed.get(&key).is_some_and(|v| *v != end) {
                    state.completed.remove(&key);
                }
                if state.running.get(&key).is_some_and(|r| r.to == end) {
                    continue;
                }
                let old = state.remove_transition(key, now);
                // The current value can come from an entirely different
                // effect. If script removed this property from the effect,
                // its base remains the previous after-change value. Only
                // the shortening factor uses the original timing below.
                let start = if let Some(value) = pass.replacements.get(&key) {
                    replacement_endpoint(self, target, i, value, vp)
                } else if let Some(r) = old.as_ref() {
                    if r.controller.as_ref().is_some_and(|c| c.substitute) {
                        Some(r.to.clone())
                    } else {
                        Some(r.value(now, &color))
                    }
                } else {
                    before_value
                };
                let Some(start) = start else {
                    continue;
                };
                if !(start.compatible(&end, &color)
                    || (p.allow_discrete && matches!(start, Animated::Value(..))))
                    || start == end
                    || (matches!(start, Animated::Value(Kind::Overlay, _))
                        && !self.top_layer.contains(&id))
                    || p.duration + p.delay <= 0.
                    || state.completed.get(&key) == Some(&end)
                {
                    continue;
                }
                let (factor, reversing_from) = if let Some(old) = &old
                    && old.reversing_from == end
                {
                    (
                        (f64::from(old.progress(now)) * old.factor + 1. - old.factor)
                            .abs()
                            .clamp(0., 1.),
                        old.to.clone(),
                    )
                } else {
                    (1., start.clone())
                };
                let delay = if p.delay < 0. {
                    p.delay * factor
                } else {
                    p.delay
                };
                let duration = p.duration * factor;
                state.completed.remove(&key);
                // Event ordering is observable, but only actual new
                // transitions need a tree-order snapshot. Ordinary local style
                // transactions never build this map.
                let tree_order = *pass
                    .tree_order
                    .get_or_insert_with(|| {
                        self.composed_descendants(self.document())
                            .into_iter()
                            .enumerate()
                            .map(|(order, node)| (node, order))
                            .collect()
                    })
                    .get(&id)
                    .expect("participating transition target is connected");
                state.running.insert(
                    key,
                    Running {
                        controller: None,
                        from: start,
                        to: end,
                        reversing_from,
                        factor,
                        start: now + delay,
                        duration,
                        delay,
                        easing: p.easing.clone(),
                        started: false,
                        generation: state.generation,
                        tree_order,
                    },
                );
                state.events.push(state.running[&key].event(
                    key,
                    "transitionrun",
                    (-delay).clamp(0., duration),
                    now,
                ));
            }
        }
        state.before.insert(target, values);
        match extended {
            Some(extended) => {
                state.before_extended.insert(target, extended);
                state.snapshots.remove(&target);
            }
            None => {
                state.before_extended.remove(&target);
            }
        }
        true
    }
}

impl Dom {
    /// Compare prepared endpoints with the serial computation; returns the
    /// elements checked and the mismatches.
    pub(super) fn prepared_mismatches(&self, prepared: &Prepared) -> (usize, usize) {
        let vp = Vp {
            w: self.viewport_px.0,
            h: self.viewport_px.1,
        };
        let mut participation = FxHashMap::default();
        let mut mismatches = 0;
        for (&id, known) in &prepared.endpoints {
            let known = known.as_ref().map(|known| &known.0);
            let expected = participates(ComputeView(self), id, &mut participation)
                .then(|| endpoints(self, id, vp));
            if known != expected.as_ref() {
                mismatches += 1;
                if mismatches <= 8 {
                    eprintln!(
                        "STYLEVERIFY transition mismatch node={id} tag={:?} parallel={known:?} serial={expected:?}",
                        self.tag_name(id)
                    );
                }
            }
        }
        (prepared.endpoints.len(), mismatches)
    }

    #[cfg(test)]
    pub(super) fn pending_endpoint_mismatches(&self) -> Option<(usize, usize)> {
        let prepared = self.transitions.prepared.borrow();
        prepared
            .as_ref()
            .map(|prepared| self.prepared_mismatches(prepared))
    }

    pub(crate) fn css_transitions_active(&self) -> bool {
        !self.transitions.running.is_empty()
    }
    /// CSS Conditional 5 #animated-containers and CSS Transitions 2
    /// #defining-before-change-style. Only the first comparison has
    /// access to the starting style. Settle query inputs before it,
    /// including when the size and display change in the same script.
    pub(crate) fn starting_style_needs_layout(&self) -> bool {
        let state = &self.transitions;
        let current_sheet = state.watch_epoch == Some(self.style_epoch);
        if current_sheet
            && (!state.has_starting_style
                || state.epoch == Some(self.epoch)
                    && state.style_stamp
                        == (
                            self.style_value_epoch,
                            crate::font_system::page_font_epoch(),
                        ))
        {
            return false;
        }
        let index = self.style_index();
        (index.has_container_queries || index.has_container_units)
            && (current_sheet || index.scopes.values().flatten().any(|rule| rule.starting))
    }

    pub(crate) fn css_transition_work_pending(&self) -> bool {
        // An exposed transition wakes through its document timeline.
        // Held or finished effects alone must never request another turn.
        !self.transitions.events.is_empty()
            || self
                .transitions
                .running
                .values()
                .any(|r| r.controller.is_none())
    }
    #[cfg(test)]
    pub(crate) fn take_css_transition_events(&mut self) -> Vec<TransitionEvent> {
        self.take_css_transition_events_for_script()
            .into_iter()
            .map(|r| r.0)
            .collect()
    }

    /// Web Animations #animation-frame-loop. Event times are offsets
    /// from this sample. The Window converts them to its own timeline
    /// before merging with script playback and other CSS event records.
    pub(crate) fn take_css_transition_events_for_script(
        &mut self,
    ) -> Vec<(TransitionEvent, f64, u64, usize)> {
        let mut events = std::mem::take(&mut self.transitions.events);
        if events.is_empty() {
            return vec![];
        }
        // Web Animations #animation-frame-loop and CSS Transitions 2
        // #animation-composite-order: scheduled time, then owning element,
        // generation, and expanded property name. Stable sorting preserves
        // run/start/end order when their scheduled times coincide.
        let order: FxHashMap<_, _> = self
            .composed_descendants(self.document())
            .into_iter()
            .enumerate()
            .map(|(position, id)| (id, position))
            .collect();
        events.sort_by(|a, b| {
            a.time
                .total_cmp(&b.time)
                .then_with(|| {
                    order
                        .get(&a.event.0)
                        .unwrap_or(&a.tree_order)
                        .cmp(order.get(&b.event.0).unwrap_or(&b.tree_order))
                })
                .then(pseudo_rank(a.event.4).cmp(&pseudo_rank(b.event.4)))
                .then(a.generation.cmp(&b.generation))
                .then(a.event.1.cmp(b.event.1))
        });
        let now = self.transitions.now;
        events
            .into_iter()
            .map(|e| (e.event, (e.time - now) * 1000., e.generation, e.tree_order))
            .collect()
    }
    /// DOM #concept-node-remove, CSS Transitions 2 #starting and CSS
    /// Animations 2 #owning-element-section. Ordinary reparenting
    /// disconnects owners even when the next style read sees them
    /// connected again. A state-preserving moveBefore never comes here.
    pub(super) fn note_css_removal(&mut self, root: NodeId) {
        if (self.transitions.running.is_empty()
            && self.transitions.completed.is_empty()
            && !self.animations.has_declarations())
            || self.tag_name(root).is_none()
        {
            return;
        }
        let mut removed = std::mem::take(&mut self.transitions.disconnected);
        if self.node(root).first_child.is_none() && self.shadow_root(root).is_none() {
            removed.insert(root);
        } else {
            let owner = self.owner_document(root);
            self.visit_shadow_including_subtree(root, |node| {
                if self.tag_name(node).is_some() && self.owner_document(node) == owner {
                    removed.insert(node);
                }
                true
            });
        }
        self.transitions.disconnected = removed;
    }

    /// Batch removal steps at the next sample, before matching any new
    /// declarations. Scan active effects once for the whole set of
    /// changes. Script-created animations keep their targets and clocks.
    pub(super) fn flush_css_removals(&mut self) {
        if self.transitions.disconnected.is_empty() {
            return;
        }
        let removed = std::mem::take(&mut self.transitions.disconnected);
        self.animations.cancel_departed(&removed);
        let state = &mut self.transitions;
        // A returned owner starts without the old effect's endpoints.
        let mut targets = FxHashSet::default();
        for &(target, _) in state.running.keys().chain(state.completed.keys()) {
            if removed.contains(&target.0) {
                targets.insert(target);
            }
        }
        for target in targets {
            state.before.remove(&target);
            state.before_extended.remove(&target);
            state.snapshots.remove(&target);
        }
        state
            .completed
            .retain(|&(target, _), _| !removed.contains(&target.0));
        state.cancel_departed(&removed);
    }

    pub(crate) fn update_css_transitions(&mut self, seconds: f64) {
        self.flush_css_removals();
        self.flush_style_invalidations();
        let now = seconds.max(self.transitions.now);
        let stamp = (
            self.style_value_epoch,
            crate::font_system::page_font_epoch(),
        );
        // CSSOM reads at the same sample reuse the published transition
        // map. Script seeks dirty it explicitly without advancing the clock.
        // Restyles, prepared endpoints and overlay removals still take the
        // usual path. Never skip the first update after a document mutation.
        let state = &mut self.transitions;
        if !std::mem::take(&mut state.sample_changed)
            && now == state.now
            && state.epoch == Some(self.epoch)
            && stamp == state.style_stamp
            && state.watch_epoch == Some(self.style_epoch)
            && !state.all_invalid.get()
            && state.invalid.get_mut().is_empty()
            && state.prepared.get_mut().is_none()
            && self.top_layer.is_empty()
        {
            #[cfg(test)]
            {
                state.last_recomputed = 0;
                state.last_prepared = 0;
            }
            return;
        }
        let diagnostic = casc_diag_on().then(std::time::Instant::now);
        // Pull the transition origin out while computing the after-change
        // style. Interpolated values are never written into author declarations.
        let mut state = std::mem::take(&mut self.transitions);
        state.advance(now);
        state.expire_boxes(self, now);
        let explicitly_invalid = state.all_invalid.replace(false);
        let full = state.epoch.is_none() || state.style_stamp != stamp || explicitly_invalid;
        let invalid = std::mem::take(state.invalid.get_mut());
        #[cfg(test)]
        {
            state.last_recomputed = 0;
            state.last_prepared = 0;
        }
        // Endpoints from a parallel style pass over this very revision.
        let prepared = state
            .prepared
            .get_mut()
            .take()
            .filter(|prepared| prepared.stamp == (stamp.0, stamp.1, self.epoch));
        if let Some(prepared) = &prepared
            && super::parallel_match::verify_enabled()
        {
            let (checked, mismatches) = self.prepared_mismatches(prepared);
            eprintln!("STYLEVERIFY transitions checked={checked} mismatches={mismatches}");
        }
        if state.watch_epoch != Some(self.style_epoch) {
            (state.watch, state.has_starting_style) = sheet_watch(self);
            state.watch_epoch = Some(self.style_epoch);
        }
        if full || !invalid.is_empty() || state.epoch != Some(self.epoch) {
            self.refresh_pending_animation_sample(now);
            state.generation = state.generation.wrapping_add(1);
            let active = state
                .running
                .keys()
                .map(|(target, _)| *target)
                .collect::<FxHashSet<_>>();
            // CSS Transitions 1 #starting defines observable before/after
            // styles, not a compulsory document walk. The cascade already
            // invalidates every changed selector subject and inherited
            // descendant. Retain other endpoints in place: copying all 20
            // properties after every local mutation made detection O(document).
            let candidates = if full {
                let mut candidates = self
                    .composed_descendants(self.document())
                    .into_iter()
                    .collect::<FxHashSet<_>>();
                // Include formerly rendered nodes to retire detached values
                // and cancel their transitions even after broad invalidation.
                candidates.extend(state.before.keys().map(|&(id, _)| id));
                candidates
            } else {
                invalid
            };
            let vp = Vp {
                w: self.viewport_px.0,
                h: self.viewport_px.1,
            };
            let mut pass = Pass {
                // The transition origin is detached during this comparison.
                // Don't cache ancestor visibility without a sampled value
                // that may still be keeping the ancestor's contents visible.
                defer_hidden: !state.has_starting_style
                    && !state.values.keys().any(|&(_, property)| {
                        matches!(property_name(property), "content-visibility" | "display")
                    }),
                replacements: state.replacement_values(self, now),
                prepared: prepared.as_ref(),
                participation: FxHashMap::default(),
                tree_order: None,
                vp,
                now,
                active,
            };
            // Compute the before-change sample with the old resolved
            // keyframes. Relative units and logical properties must be
            // resolved again for the new after-change style.
            for (&(target, _), replacement) in &mut state.replacements {
                if candidates.contains(&target.0) {
                    replacement.refresh(self, target);
                }
            }
            for id in candidates {
                let Some(tag) = self.tag_name(id) else {
                    continue;
                };
                let participates = self.transition_target(&mut state, &mut pass, (id, None));
                // CSS Transitions 1 #starting applies to generated
                // pseudo-elements too. Under a non-rendered element,
                // retire previously tracked pseudos (and cancel running
                // transitions) without computing styles of new ones.
                for which in PseudoEl::candidates(tag) {
                    let target = (id, Some(which));
                    if state.before.contains_key(&target)
                        || participates && self.transition_pseudo_tracked(id, which)
                    {
                        self.transition_target(&mut state, &mut pass, target);
                    }
                }
            }
            state.epoch = Some(self.epoch);
            state.style_stamp = stamp;
            state.release_snapshots();
        }
        state.advance(now);
        state.exiting_display.clear();
        let mut values: FxHashMap<Key, String> = state
            .running
            .iter()
            .filter(|(_, r)| r.sampled())
            .map(|(&key, r)| {
                if key.0.1.is_none() && property_name(key.1) == "display" && r.exiting(now) {
                    state.exiting_display.insert(key.0.0);
                }
                let color = || {
                    target_value(self, key.0, "color")
                        .and_then(|value| values::Color::parse(self, key.0.0, &value))
                };
                (key, r.value(now, &color).css(key.1))
            })
            .collect();
        if !state.replacements.is_empty() {
            values.extend(state.replacement_values(self, now));
        }
        if state.values != values {
            // A presentation revision, not a DOM mutation: live collections
            // and MutationObservers must not see style interpolation as edits.
            let changed = state
                .values
                .keys()
                .chain(values.keys())
                .filter(|key| state.values.get(key) != values.get(key))
                .copied()
                .collect::<FxHashSet<_>>();
            let mut paint = Vec::new();
            let mut layout = FxHashSet::default();
            for key @ ((node, pseudo), property) in changed {
                let name = property_name(property);
                if pseudo.is_none() && self.defer_css_compositor_change(node, name) {
                    continue;
                }
                // CSS Transitions 1 #application samples the current cascade
                // value. CSS Backgrounds 3 #background-color only changes
                // paint here. Keep the terminal's retained background-fill
                // flag valid by requiring visible colors on both samples.
                let paints_background = |sample: &String| {
                    matches!(values::Color::parse(self, node, sample),
                        Some(values::Color::Value { color, .. }) if color.components[3] > 0.0)
                };
                if pseudo.is_none()
                    && name == "background-color"
                    && state.values.get(&key).is_some_and(paints_background)
                    && values.get(&key).is_some_and(paints_background)
                    && let Some(property) = prop_index(name)
                {
                    paint.push((node, property));
                } else {
                    layout.insert(node);
                }
            }
            self.record_sampled_paint_changes(&paint);
            if !layout.is_empty() {
                self.layout_presentation_epoch = self.layout_presentation_epoch.wrapping_add(1);
                self.invalidate_transition_layout(&layout.into_iter().collect::<Vec<_>>());
                self.hidden_cache.get_mut().slots.clear();
                self.unattributed_geometry_change();
                self.dirty_attributed = false;
                self.mark_presentation_dirty();
            }
        }
        // CSS Position 4 #process-top-layer-removals. Removing an
        // element and dismissing one have distinct lifetimes.
        self.top_layer.retain(|node| {
            let Some(element) = self.element_states.get_mut(node) else {
                return true;
            };
            if !element.pending_overlay_removal {
                return true;
            }
            if values
                .get(&((*node, None), property_index("overlay").unwrap()))
                .is_some_and(|v| v == "auto")
            {
                return true;
            }
            element.pending_overlay_removal = false;
            false
        });
        state.values = values;
        state.update_sampled_value_scope();
        state.now = now;
        self.transitions = state;
        if let Some(start) = diagnostic
            && start.elapsed().as_millis() > 2
        {
            eprintln!(
                "DIAGTRANS total={}ms nodes={} active={}",
                start.elapsed().as_millis(),
                self.transitions.before.len(),
                self.transitions.running.len()
            );
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    fn setup(css: &str) -> (Dom, NodeId) {
        let mut dom = Dom::parse_document(&format!(
            "<!doctype html><style>body{{margin:0;display:flow-root}}#box{{height:0px;width:0px;{css}}}.open#box{{height:100px;width:200px;margin-top:20px;padding-left:40px}}</style><div id=box></div>"
        ));
        dom.set_viewport_px(640., 480.);
        let id = dom.get_by_id("box").unwrap();
        dom.update_css_transitions(0.);
        assert!(!dom.css_transitions_active());
        (dom, id)
    }
    fn px(dom: &Dom, id: NodeId, property: &str) -> f32 {
        dom.computed_value_resolved(id, property)
            .unwrap_or_else(|| "0px".into())
            .trim_end_matches("px")
            .parse()
            .unwrap()
    }
    fn close(a: f32, b: f32) {
        assert!((a - b).abs() < 0.001, "{a} != {b}");
    }

    #[test]
    fn skipped_contents_need_no_transition_endpoints_until_revealed() {
        let mut dom = Dom::parse_document(
            r#"<style>p { opacity: .5; transition: opacity 1s linear }
                    .on p { opacity: 1 }</style>
                <p id=other>Independent</p>
                <div id=group hidden=until-found><p id=child>Detail</p></div>"#,
        );
        let group = dom.get_by_id("group").unwrap();
        let child = dom.get_by_id("child").unwrap();
        dom.update_css_transitions(0.);
        assert!(dom.transitions.before.contains_key(&(group, None)));
        assert!(!dom.transitions.before.contains_key(&(child, None)));
        // An unrelated completed transition must not make a hidden
        // branch pay for endpoints on the next style change.
        let other = dom.get_by_id("other").unwrap();
        dom.set_attr(other, "style", "opacity:1");
        dom.update_css_transitions(0.1);
        dom.update_css_transitions(1.2);
        assert!(!dom.transitions.completed.is_empty());
        dom.take_css_transition_events();
        dom.set_attr(group, "class", "on");
        dom.update_css_transitions(1.5);
        assert!(!dom.transitions.before.contains_key(&(child, None)));
        assert!(!dom.css_transitions_active());
        dom.remove_attr(group, "hidden");
        dom.update_css_transitions(2.);
        assert!(dom.transitions.before.contains_key(&(child, None)));
        assert!(dom.take_css_transition_events().is_empty());
        dom.set_attr(group, "class", "");
        dom.update_css_transitions(3.);
        assert!(dom.css_transitions_active());
    }

    #[test]
    fn non_rendered_descendants_skip_pseudo_styles_but_cancel_existing_transitions() {
        let mut dom = Dom::parse_document(
            r#"<!doctype html><style>
            .closed { display:none }
            #subject::before, #cold::before {
                content:""; opacity:.2; transition:opacity 2s linear
            }
            #subject.on::before { opacity:.8 }
            </style>
            <section id=group><div id=subject></div></section>
            <section class=closed><div id=cold></div></section>"#,
        );
        let group = dom.get_by_id("group").unwrap();
        let subject = dom.get_by_id("subject").unwrap();
        let cold = dom.get_by_id("cold").unwrap();
        dom.update_css_transitions(0.);
        assert!(
            dom.cascaded_cache
                .borrow()
                .get(cold, dom.style_value_epoch)
                .is_none(),
            "a hidden ancestor already excludes this descendant's pseudo-elements"
        );
        dom.set_attr(subject, "class", "on");
        dom.update_css_transitions(1.);
        let started = dom.take_css_transition_events();
        assert!(started.iter().any(|event| {
            event.0 == subject && event.2 == "transitionstart" && event.4 == "::before"
        }));

        dom.set_attr(group, "class", "closed");
        dom.update_css_transitions(1.25);
        let canceled = dom.take_css_transition_events();
        assert_eq!(
            canceled,
            [(subject, "opacity", "transitioncancel", 0.25, "::before")]
        );
        assert!(!dom.css_transitions_active());
        dom.set_attr(group, "class", "");
        dom.update_css_transitions(1.5);
        assert!(dom.take_css_transition_events().is_empty());
    }

    /// CSS Transitions 1 #starting with the animation types of Web
    /// Animations 1 #animation-types: colors, shadows, lengths, numbers and
    /// `visibility` transition, and fire their events.
    #[test]
    fn extended_properties_transition_by_animation_type() {
        let mut dom = Dom::parse_document(
            "<!doctype html><style>#box{color:rgb(0,0,0);background-color:transparent;\
             box-shadow:0 0 0 rgb(0,0,0);border-top:0 solid;font-weight:400;\
             transition:color 1s linear,background-color 1s linear,box-shadow 1s linear,\
             border-top-width 1s linear,font-weight 1s linear,visibility 1s linear}\
             #box.on{color:rgb(200,100,0);background-color:rgb(0,0,200);\
             box-shadow:4px 8px 2px rgb(0,0,0);border-top-width:10px;font-weight:700;\
             visibility:hidden}</style><div id=box></div><p id=plain>p</p>",
        );
        dom.set_viewport_px(640., 480.);
        let id = dom.get_by_id("box").unwrap();
        let plain = dom.get_by_id("plain").unwrap();
        dom.update_css_transitions(0.);
        // Only elements transitioning `EXTENDED` properties keep them.
        assert!(dom.transitions.before_extended.contains_key(&(id, None)));
        assert!(!dom.transitions.before_extended.contains_key(&(plain, None)));
        dom.set_attr(id, "class", "on");
        dom.update_css_transitions(1.);
        let events = dom.take_css_transition_events();
        assert!(
            events
                .iter()
                .any(|(_, property, kind, _, _)| *property == "background-color"
                    && *kind == "transitionrun")
        );
        dom.update_css_transitions(1.5);
        let value = |dom: &Dom, property: &str| dom.computed_value_resolved(id, property);
        assert_eq!(value(&dom, "color").as_deref(), Some("rgb(100, 50, 0)"));
        assert_eq!(
            value(&dom, "background-color").as_deref(),
            Some("rgba(0, 0, 200, 0.5)")
        );
        assert_eq!(
            value(&dom, "box-shadow").as_deref(),
            Some("rgb(0, 0, 0) 2px 4px 1px 0px")
        );
        assert_eq!(value(&dom, "border-top-width").as_deref(), Some("5px"));
        assert_eq!(value(&dom, "font-weight").as_deref(), Some("550"));
        // Web Animations 1 #animating-visibility: visible until the end.
        assert_eq!(value(&dom, "visibility").as_deref(), Some("visible"));
        dom.update_css_transitions(2.);
        assert_eq!(value(&dom, "visibility").as_deref(), Some("hidden"));
        assert_eq!(value(&dom, "color").as_deref(), Some("rgb(200,100,0)"));
        assert!(!dom.css_transitions_active());
        let events = dom.take_css_transition_events();
        for property in ["color", "box-shadow", "visibility", "font-weight"] {
            assert!(
                events
                    .iter()
                    .any(|(_, p, kind, _, _)| *p == property && *kind == "transitionend"),
                "{property}: {events:?}"
            );
        }
    }

    #[test]
    fn background_edit_recomputes_only_the_owner_when_inheritance_stops_at_each_child() {
        let icons = r#"<svg width="12" height="12"><path d="M2,2H9V9H2Z"/></svg>"#.repeat(96);
        let mut dom = Dom::parse_document(&format!(
            r#"<!doctype html>
            <style>main{{width:300px}}#sibling{{transition:color .5s}}</style>
            <main id=box>{icons}</main><section id=sibling>End</section>"#
        ));
        let id = dom.get_by_id("box").unwrap();
        dom.update_css_transitions(0.);
        let original = dom.transitions.last_recomputed;
        assert!(original >= 192);
        let icon = dom.child_iter(id).next().unwrap();
        let before = dom.cascaded_maps(icon);
        for (index, color) in ["red", "blue", "red", "transparent"]
            .into_iter()
            .enumerate()
        {
            dom.set_cssom_inline(id, vec![("background-color".into(), color.into(), false)]);
            dom.update_css_transitions((index + 1) as f64);
            assert_eq!(
                dom.transitions.last_recomputed, 1,
                "edit {index} of {original}"
            );
            assert!(std::rc::Rc::ptr_eq(&dom.cascaded_maps(icon), &before));
            assert!(dom.take_css_transition_events().is_empty());
        }
        // Changing an inheritable property still visits the entire subtree.
        dom.set_cssom_inline(id, vec![("color".into(), "purple".into(), false)]);
        dom.update_css_transitions(6.);
        assert!(dom.transitions.last_recomputed >= 192);
        assert_eq!(
            dom.cssom_resolved_value(icon, "color").as_deref(),
            Some("rgb(128, 0, 128)")
        );
    }

    #[test]
    fn background_edit_keeps_explicit_inheritance_pseudos_and_transition_endpoints() {
        let mut dom = Dom::parse_document(
            r#"<!doctype html><style>
            main {background-color:rgb(0,0,0)}
            main::before {content:"";background-color:inherit}
            #c {background-color:inherit;transition:background-color 1s linear}
            #leaf {background:inherit}
        </style><main id=box><section id=c><span id=leaf>Inside</span></section></main>"#,
        );
        let root = dom.get_by_id("box").unwrap();
        let child = dom.get_by_id("c").unwrap();
        let leaf = dom.get_by_id("leaf").unwrap();
        dom.update_css_transitions(0.);
        let color = |dom: &Dom, id| dom.cssom_resolved_value(id, "background-color");
        let black = color(&dom, child);
        assert_eq!(black, color(&dom, root));
        dom.set_cssom_inline(
            root,
            vec![("background-color".into(), "rgb(200, 0, 0)".into(), false)],
        );
        dom.update_css_transitions(1.);
        assert!(dom.transitions.last_recomputed >= 3);
        assert_eq!(
            dom.cssom_pseudo_resolved_value(root, PseudoEl::Before, "background-color"),
            color(&dom, root)
        );
        assert_eq!(color(&dom, child), black);
        assert!(dom.css_transitions_active());
        dom.update_css_transitions(1.5);
        assert_eq!(color(&dom, child).as_deref(), Some("rgb(100, 0, 0)"));
        assert_eq!(color(&dom, leaf), color(&dom, child));
        dom.update_css_transitions(2.);
        assert_eq!(color(&dom, leaf), color(&dom, root));
        assert!(!dom.css_transitions_active());
    }

    #[test]
    fn background_edit_matches_full_invalidation_after_dependent_mutations() {
        let html = r#"<!doctype html><style>
            main {background-color:black}
            #middle {transition:background-color .25s linear}
            #leaf {background-color:inherit}
        </style><main id=parent><section id=middle><span id=leaf>Text</span></section></main>"#;
        let mut optimized = Dom::parse_document(html);
        let mut reference = Dom::parse_document(html);
        let root = optimized.get_by_id("parent").unwrap();
        let mid = optimized.get_by_id("middle").unwrap();
        let leaf = optimized.get_by_id("leaf").unwrap();
        let mut now = 0.;
        for dom in [&mut optimized, &mut reference] {
            dom.update_css_transitions(now);
        }
        for (style, bg) in [
            ("", "red"),
            ("background:inherit", "blue"),
            ("background-color:inherit", "green"),
            ("all:inherit", "teal"),
            ("background:rgb(3,4,5)", "white"),
            ("", "brown"),
            ("background-color:inherit;display:none", "white"),
            ("background-color:inherit", "green"),
        ] {
            for dom in [&mut optimized, &mut reference] {
                dom.set_attr(mid, "style", style);
            }
            let text = optimized
                .set_cssom_inline(root, vec![("background-color".into(), bg.into(), false)]);
            reference.set_attr(root, "style", &text);
            reference.invalidate_all_style_values();
            for dt in [0.25, 0.125, 0.125] {
                now += dt;
                optimized.update_css_transitions(now);
                reference.update_css_transitions(now);
                for node in [root, mid, leaf] {
                    assert_eq!(
                        optimized.computed_value_resolved(node, "background-color"),
                        reference.computed_value_resolved(node, "background-color"),
                        "time {now}, node {node}, {style}, {bg}"
                    );
                }
                assert_eq!(
                    optimized.take_css_transition_events(),
                    reference.take_css_transition_events()
                );
            }
        }
    }

    #[test]
    fn background_transition_repaints_between_visible_samples() {
        let mut dom = Dom::parse_document(
            r#"<!doctype html><style>
                #box { background-color: transparent; transition: background-color 1s linear }
                #box.on { background-color: rgb(0, 0, 200) }
                #child { background-color: inherit }
            </style><div id=box><span id=child>text</span></div>"#,
        );
        dom.set_viewport_px(640., 480.);
        let id = dom.get_by_id("box").unwrap();
        let child = dom.get_by_id("child").unwrap();
        let background = |dom: &Dom, node| dom.computed_value_resolved(node, "background-color");
        dom.update_css_transitions(0.);
        dom.set_attr(id, "class", "on");
        dom.update_css_transitions(1.);

        // Crossing the transparent endpoint can change the terminal's fill
        // flag. Subsequent visible samples keep the geometry and fill flag.
        let transparent = dom.layout_presentation_epoch();
        dom.update_css_transitions(1.25);
        let visible = dom.layout_presentation_epoch();
        assert_ne!(transparent, visible);
        assert_eq!(
            background(&dom, child).as_deref(),
            Some("rgba(0, 0, 200, 0.25)")
        );
        let _ = dom.take_css_animation_updates();
        let paint = dom.layout_paint_epoch();

        dom.update_css_transitions(1.5);
        assert_eq!(dom.layout_presentation_epoch(), visible);
        assert_ne!(dom.layout_paint_epoch(), paint);
        assert_eq!(dom.take_css_animation_updates(), (true, false));
        assert!(dom.transitions.affects_computation("background-color"));
        assert!(!dom.transitions.affects_computation("width"));
        for node in [id, child] {
            assert_eq!(
                background(&dom, node).as_deref(),
                Some("rgba(0, 0, 200, 0.5)")
            );
        }
    }

    /// CSS Transitions 1 #starting: the before-change style holds every
    /// property's value as of the previous style change event, so a
    /// transition that only the after-change style declares starts from it;
    /// one that only the before-change style declares does not run.
    #[test]
    fn starting_style_cascades_once_uses_parent_destination_and_resets_after_hiding() {
        let mut dom = Dom::parse_document(
            r#"<!doctype html><style>
            .motion {transition:color 2s linear}
            @starting-style { #before {color:red} }
            #before {color:green}
            #root {color:green}
            #child {color:lime}
            #other {color:lime}
            @starting-style {
                #root {color:black}
                #child {color:inherit}
                #silent {display:none; color:blue}
                #other {color:lime}
            }
        </style>
        <div id=before class=motion></div>
        <div id=root hidden class=motion><span><i class=motion id=child></i></span></div>
        <div id=other class=motion></div><div id=silent class=motion></div>"#,
        );
        let [root, child, other] = ["root", "child", "other"].map(|id| dom.get_by_id(id).unwrap());
        dom.update_css_transitions(0.);
        assert!(!dom.css_transitions_active());
        dom.remove_attr(root, "hidden");
        dom.update_css_transitions(1.);
        dom.update_css_transitions(2.);
        let color = |dom: &Dom, node| dom.cssom_resolved_value(node, "color").unwrap();
        assert_eq!(color(&dom, root), "rgb(0, 64, 0)");
        assert_eq!(color(&dom, child), "rgb(0, 192, 0)");
        assert_eq!(color(&dom, other), "rgb(0, 255, 0)");
        dom.update_css_transitions(3.);
        assert_eq!(color(&dom, root), "rgb(0, 128, 0)");
        dom.set_attr(root, "title", "new style flush");
        dom.update_css_transitions(4.);
        assert!(!dom.css_transitions_active());
        dom.set_attr(root, "hidden", "");
        dom.update_css_transitions(5.);
        dom.remove_attr(root, "hidden");
        dom.update_css_transitions(6.);
        dom.update_css_transitions(7.);
        assert_eq!(color(&dom, child), "rgb(0, 192, 0)");
    }

    #[test]
    fn starting_style_respects_layer_rollback_pseudo_ownership_and_substitution() {
        let mut dom = Dom::parse_document(
            r#"<!doctype html><style>
            @layer defaults, final;
            @layer defaults { @starting-style { p { color:blue } } }
            @layer final {
                p {color: green;transition:color 2s linear}
                @starting-style { p { color:revert-layer } }
            }
            p::before {content:"icon"; --distance:30px; margin-left:var(--distance);
                transition:margin-left 2s linear;
                @starting-style {--distance:10px}
            }
            p::after {content:"tag"; transition:margin-left 2s linear;
                @starting-style { margin-left:10px }
                margin-left:30px;
            }
            #late { transition: opacity 2s linear; @starting-style {opacity:0} opacity:1 }
            @starting-style invalid {#late{opacity:.5}}
        </style><p id=t></p><div id=late></div>"#,
        );
        let t = dom.get_by_id("t").unwrap();
        dom.update_css_transitions(0.);
        dom.update_css_transitions(1.);
        assert_eq!(
            dom.cssom_resolved_value(t, "color").as_deref(),
            Some("rgb(0, 64, 128)")
        );
        for (pseudo, expected) in [(PseudoEl::Before, "20px"), (PseudoEl::After, "30px")] {
            assert_eq!(
                dom.cssom_pseudo_resolved_value(t, pseudo, "margin-left")
                    .as_deref(),
                Some(expected)
            );
        }
        assert_eq!(dom.transitions.running.len(), 2);
        dom.update_css_transitions(2.);
        assert_eq!(
            dom.cssom_pseudo_resolved_value(t, PseudoEl::Before, "margin-left")
                .as_deref(),
            Some("30px")
        );
        assert_eq!(
            dom.cssom_resolved_value(t, "color").as_deref(),
            Some("rgb(0, 128, 0)")
        );
    }

    #[test]
    fn inline_transition_captures_unwatched_endpoints_without_expanding_other_targets() {
        let (mut dom, id) = setup("scale:2; translate:10px; background-color:blue");
        assert_eq!(dom.transitions.watch, 0);
        let target = (id, None);
        assert!(dom.transitions.snapshots.is_empty());
        // An ordinary edit should not start recording transition snapshots.
        dom.set_attr(id, "style", "color:red");
        dom.update_css_transitions(1.);
        assert!(dom.transitions.snapshots.is_empty());
        dom.set_attr(id, "style", "scale:6; transition:scale 2s linear");
        assert_eq!(dom.transitions.snapshots[&target].slots.len(), 1);
        dom.set_attr(
            id,
            "style",
            "scale:10; translate:50px; transition:scale 2s linear, translate 2s linear",
        );
        assert_eq!(dom.transitions.snapshots[&target].slots.len(), 2);
        dom.update_css_transitions(2.);
        dom.update_css_transitions(3.);
        for (property, expected) in [("scale", "6"), ("translate", "30px")] {
            assert_eq!(
                dom.transitions.value(id, property).as_deref(),
                Some(expected)
            );
        }
        assert_eq!(dom.transitions.watch, 0);
        assert!(dom.transitions.snapshots.is_empty());
        dom.update_css_transitions(4.);
        dom.set_attr(
            id,
            "style",
            "display:none;transition:display 3s allow-discrete",
        );
        dom.update_css_transitions(5.);
        assert!(dom.is_inert(id));
        assert_eq!(dom.effective_display(id).as_deref(), Some("block"));
        dom.update_css_transitions(8.);
        assert_eq!(dom.effective_display(id).as_deref(), Some("none"));
        assert!(dom.transitions.snapshots.is_empty());
    }

    #[test]
    fn transition_snapshots_share_only_named_slots_and_keep_stylesheet_values() {
        let mut dom = Dom::parse_document(&format!(
            "<!doctype html><style>.entered{{transition:color 2s linear;color:red}}div{{color:blue}}</style>{}",
            "<div></div>".repeat(128)
        ));
        dom.update_css_transitions(0.);
        let divs = dom
            .composed_descendants(dom.document())
            .into_iter()
            .filter(|&id| dom.tag_name(id) == Some("div"))
            .collect::<Vec<_>>();
        let snapshots = &dom.transitions.snapshots;
        let first = &snapshots[&(divs[0], None)];
        assert_eq!(first.slots.len(), 1);
        assert!(
            divs.iter()
                .all(|&id| std::rc::Rc::ptr_eq(first, &snapshots[&(id, None)]))
        );
        // The class change precedes a new inline transition declaration.
        // Its saved color must come from the previous style change.
        dom.set_attr(divs[0], "class", "entered");
        dom.set_attr(
            divs[0],
            "style",
            "scale:2; transition:color 2s linear, scale 2s linear",
        );
        assert_eq!(dom.transitions.snapshots[&(divs[0], None)].slots.len(), 2);
        dom.update_css_transitions(1.);
        dom.update_css_transitions(2.);
        assert_eq!(
            dom.transitions.value(divs[0], "color").as_deref(),
            Some("rgb(128, 0, 128)")
        );
        assert_eq!(dom.transitions.watch.count_ones(), 1);
        assert!(
            dom.transitions
                .snapshots
                .values()
                .all(|v| v.slots.len() == 1)
        );
    }

    #[test]
    fn transitions_declared_only_in_the_after_change_style_start() {
        let mut dom = Dom::parse_document(
            "<!doctype html><style>#box,#all{color:rgb(0,0,0);border-top:0 solid}\
             #box.on{color:rgb(200,100,0);transition:color 1s linear}\
             #all.on{color:rgb(0,0,200);border-top-width:8px;transition:all 1s linear}\
             #w{transition:background-color 1s linear}</style>\
             <div id=box></div><div id=all></div><p id=other></p><i id=w></i>",
        );
        dom.set_viewport_px(640., 480.);
        let id = dom.get_by_id("box").unwrap();
        let all = dom.get_by_id("all").unwrap();
        dom.update_css_transitions(0.);
        assert!(!dom.transitions.before_extended.contains_key(&(id, None)));
        dom.set_attr(id, "class", "on");
        dom.set_attr(all, "class", "on");
        dom.update_css_transitions(1.);
        dom.update_css_transitions(1.5);
        let value = |dom: &Dom, id, property: &str| dom.computed_value_resolved(id, property);
        assert_eq!(value(&dom, id, "color").as_deref(), Some("rgb(100, 50, 0)"));
        assert_eq!(value(&dom, all, "color").as_deref(), Some("rgb(0, 0, 100)"));
        assert_eq!(value(&dom, all, "border-top-width").as_deref(), Some("4px"));
        let events = dom.take_css_transition_events();
        assert!(
            events.iter().any(|(node, p, kind, _, _)| *node == id
                && *p == "color"
                && *kind == "transitionrun")
        );
        // The after-change style declares no transition: no transition.
        dom.update_css_transitions(3.);
        dom.set_attr(id, "class", "");
        dom.update_css_transitions(3.5);
        assert_eq!(value(&dom, id, "color").as_deref(), Some("rgb(0,0,0)"));
        assert!(!dom.css_transitions_active());
        // A script-set inline transition of a property the sheets watch.
        let other = dom.get_by_id("other").unwrap();
        dom.set_attr(
            other,
            "style",
            "background-color:rgb(0,200,0);transition:background-color 1s linear",
        );
        dom.update_css_transitions(4.);
        dom.update_css_transitions(4.5);
        assert_eq!(
            value(&dom, other, "background-color").as_deref(),
            Some("rgba(0, 200, 0, 0.5)")
        );
    }

    /// CSS Transitions 1 #starting applies to pseudo-elements: a `::after`
    /// transition interpolates its own style (with an `EXTENDED` property
    /// whose transition only the after-change style declares), reaches
    /// layout, and fires its events with `pseudoElement`.
    #[test]
    fn pseudo_element_transitions_interpolate_their_own_style() {
        let mut dom = Dom::parse_document(
            "<!doctype html><style>#a{color:rgb(0,0,0)}\
             #a::after{content:'';display:block;width:0px;color:rgb(0,0,0);\
             transition:width 1s linear}\
             #a.on::after{width:100px;color:rgb(0,0,200);\
             transition:width 1s linear,color 1s linear}\
             #a::marker{color:red}</style><div id=a></div>",
        );
        dom.set_viewport_px(640., 480.);
        let a = dom.get_by_id("a").unwrap();
        dom.update_css_transitions(0.);
        assert!(
            dom.transitions
                .before
                .contains_key(&(a, Some(PseudoEl::After)))
        );
        // Not generated: no endpoints.
        assert!(
            !dom.transitions
                .before
                .contains_key(&(a, Some(PseudoEl::Before)))
        );
        assert!(
            !dom.transitions
                .before
                .contains_key(&(a, Some(PseudoEl::Marker)))
        );
        dom.set_attr(a, "class", "on");
        dom.update_css_transitions(1.);
        dom.update_css_transitions(1.5);
        let after = |dom: &Dom, p: &str| dom.pseudo_layout_value(a, PseudoEl::After, p);
        assert_eq!(after(&dom, "width").as_deref(), Some("50px"));
        assert_eq!(after(&dom, "color").as_deref(), Some("rgb(0, 0, 100)"));
        assert_eq!(dom.computed_value_resolved(a, "width"), None);
        let style =
            crate::layout2::BoxStyle::of_pseudo(&dom, a, PseudoEl::After, Vp { w: 640., h: 480. });
        assert_eq!(style.width.resolve(Some(640.)), Some(50.));
        let events = dom.take_css_transition_events();
        assert!(
            events.contains(&(a, "width", "transitionrun", 0., "::after")),
            "{events:?}"
        );
        assert!(events.iter().all(|event| event.4 == "::after"));
        dom.update_css_transitions(3.);
        assert_eq!(after(&dom, "width").as_deref(), Some("100px"));
        assert!(!dom.css_transitions_active());
    }

    #[test]
    fn backdrop_filter_transitions_like_filter() {
        // Filter Effects 2 #BackdropFilterProperty defers to Filter Effects 1
        // #interpolation-of-filters: `none` becomes the other list at its
        // initial values; a list with a <url> changes discretely.
        let mut dom = Dom::parse_document(
            "<!doctype html><style>#box{backdrop-filter:none;             transition:backdrop-filter 1s linear}             #box.on{backdrop-filter:blur(8px) saturate(3)}             #box.url{backdrop-filter:url(#f) blur(2px)}</style><div id=box></div>",
        );
        dom.set_viewport_px(640., 480.);
        let id = dom.get_by_id("box").unwrap();
        dom.update_css_transitions(0.);
        dom.set_attr(id, "class", "on");
        dom.update_css_transitions(1.);
        dom.update_css_transitions(1.5);
        assert_eq!(
            dom.computed_value_resolved(id, "backdrop-filter")
                .as_deref(),
            Some("blur(4px) saturate(2)")
        );
        dom.update_css_transitions(2.);
        dom.set_attr(id, "class", "url");
        dom.update_css_transitions(2.);
        dom.update_css_transitions(2.2);
        assert_eq!(
            dom.computed_value_resolved(id, "backdrop-filter")
                .as_deref(),
            Some("url(#f) blur(2px)")
        );
    }

    /// CSS Transitions 1 #transitionable: a pair whose animation type is
    /// discrete (mismatched `inset`, `hidden`/`collapse`) changes at once.
    #[test]
    fn discrete_value_pairs_do_not_transition() {
        let mut dom = Dom::parse_document(
            "<!doctype html><style>#box{box-shadow:0 0 4px red;visibility:hidden;\
             transition:all 1s linear}\
             #box.on{box-shadow:inset 0 0 4px red;visibility:collapse}</style><div id=box></div>",
        );
        dom.set_viewport_px(640., 480.);
        let id = dom.get_by_id("box").unwrap();
        dom.update_css_transitions(0.);
        dom.set_attr(id, "class", "on");
        dom.update_css_transitions(1.);
        dom.update_css_transitions(1.25);
        assert_eq!(
            dom.computed_value_resolved(id, "box-shadow").as_deref(),
            Some("inset 0 0 4px red")
        );
        assert_eq!(
            dom.computed_value_resolved(id, "visibility").as_deref(),
            Some("collapse")
        );
    }

    /// CSS Transforms 1 #interpolation-of-transforms: mismatched lists whose
    /// remainder holds a percentage translation still transition; the matrix
    /// interpolation waits for the reference box (`layout2::transform`).
    #[test]
    fn mismatched_lists_with_percentages_defer_matrix_interpolation() {
        let mut dom = Dom::parse_document(
            "<!doctype html><style>#box{width:100px;height:100px;\
             transform:translateX(10px) scale(2) translateX(50%);\
             transition:transform 1s linear}\
             #box.on{transform:translateX(20px) rotate(90deg)}</style><div id=box></div>",
        );
        dom.set_viewport_px(640., 480.);
        let id = dom.get_by_id("box").unwrap();
        dom.update_css_transitions(0.);
        dom.set_attr(id, "class", "on");
        dom.update_css_transitions(1.);
        assert!(dom.css_transitions_active(), "not discrete");
        dom.update_css_transitions(1.25);
        // The common translateX pair interpolates numerically; the rest of
        // each list (padded with an identity translation) is deferred.
        assert_eq!(
            dom.computed_value_resolved(id, "transform").as_deref(),
            Some(
                "translate(12.5px, 0px) -trust-interpolate-matrix(0.25, \
                 scale(2, 2) translate(50%, 0px), rotate(90deg) translate(0px, 0px))"
            )
        );
        // Transitioning back from the deferred value nests it.
        dom.set_attr(id, "class", "");
        dom.update_css_transitions(1.5);
        dom.update_css_transitions(1.6);
        let value = dom.computed_value_resolved(id, "transform").unwrap();
        assert_eq!(
            value.matches("-trust-interpolate-matrix(").count(),
            2,
            "{value}"
        );
        dom.update_css_transitions(10.);
        assert!(!dom.css_transitions_active());
        let value = dom.computed_value_resolved(id, "transform").unwrap();
        assert!(!value.contains("-trust-"), "{value}");
    }

    /// CSS Transforms 1 #interpolation-of-transforms with Transforms 2
    /// primitives: 3D rotations interpolate their angles, matrices and
    /// mismatched remainders decompose.
    #[test]
    fn transform_transitions_cover_3d_functions_and_mismatched_lists() {
        let sample = |from: &str, to: &str, t: f64| {
            let mut dom = Dom::parse_document(&format!(
                "<!doctype html><style>#box{{transform:{from};transition:transform 1s linear}}\
                 #box.on{{transform:{to}}}</style><div id=box></div>"
            ));
            dom.set_viewport_px(640., 480.);
            let id = dom.get_by_id("box").unwrap();
            dom.update_css_transitions(0.);
            dom.set_attr(id, "class", "on");
            dom.update_css_transitions(1.);
            dom.update_css_transitions(1. + t);
            dom.computed_value_resolved(id, "transform").unwrap()
        };
        assert_eq!(
            sample("rotateY(0deg)", "rotateY(180deg)", 1. / 3.),
            "rotate3d(0, 1, 0, 60deg)"
        );
        // translateX and translateZ share translate3d.
        assert_eq!(
            sample("translateX(10px)", "translateZ(20px)", 0.5),
            "translate3d(5px, 0px, 10px)"
        );
        assert_eq!(
            sample("matrix(1, 0, 0, 1, 0, 0)", "matrix(2, 0, 0, 2, 10, 0)", 0.5),
            "matrix(1.5, 0, 0, 1.5, 5, 0)"
        );
        // The rotations interpolate by function; the remainders as matrices.
        assert_eq!(
            sample(
                "rotate(0deg) scale(1) translate(20px)",
                "rotate(270deg) translate(10px) scale(2)",
                0.5
            ),
            "rotate(135deg) matrix(1.5, 0, 0, 1.5, 15, 0)"
        );
        // A remainder with a percentage needs layout's reference box: its
        // matrix interpolation is deferred to layout.
        assert_eq!(
            sample("scale(1) translate(10%)", "translate(10px) scale(2)", 0.5),
            "-trust-interpolate-matrix(0.5, scale(1, 1) translate(10%, 0px), \
             translate(10px, 0px) scale(2, 2))"
        );
    }

    /// `currentcolor` interpolates as the element's used color.
    #[test]
    fn currentcolor_endpoints_use_the_element_color() {
        let mut dom = Dom::parse_document(
            "<!doctype html><style>#box{color:rgb(0,0,200);border-top-color:currentcolor;\
             transition:border-top-color 1s linear}\
             #box.on{border-top-color:rgb(200,0,0)}</style><div id=box></div>",
        );
        dom.set_viewport_px(640., 480.);
        let id = dom.get_by_id("box").unwrap();
        dom.update_css_transitions(0.);
        dom.set_attr(id, "class", "on");
        dom.update_css_transitions(1.);
        dom.update_css_transitions(1.5);
        assert_eq!(
            dom.computed_value_resolved(id, "border-top-color")
                .as_deref(),
            Some("rgb(100, 0, 100)")
        );
    }

    #[test]
    fn local_transition_detection_does_not_visit_independent_endpoints() {
        // Exact restyle counts: a parallel test changing process-wide layout
        // inputs (the page font epoch) would expire unrelated styles.
        let _inputs = crate::layout2::stable_global_layout_inputs();
        for siblings in [16, 1024] {
            let mut checked = false;
            for _ in 0..16 {
                // Parallel font tests can legitimately invalidate every
                // endpoint. Always check semantic results, and require a
                // complete stable-font transaction for the locality bounds.
                let fonts = crate::font_system::page_font_epoch();
                let mut dom = Dom::parse_document(&format!(
                    "<style>div{{width:10px;transition:width 1s linear}}.wide{{width:30px}}</style><main>{}</main>",
                    (0..siblings)
                        .map(|i| format!("<div id=n{i}>text</div>"))
                        .collect::<String>()
                ));
                let changed = dom.get_by_id("n0").unwrap();
                let stable = dom.get_by_id("n1").unwrap();
                dom.update_css_transitions(0.);
                assert!(dom.transitions.last_recomputed >= siblings);
                let before = dom.transitions.before.get(&(stable, None)).unwrap() as *const Values;
                dom.set_attr(changed, "class", "wide");
                dom.update_css_transitions(1.);
                let changed_work = dom.transitions.last_recomputed;
                let retained =
                    std::ptr::eq(before, dom.transitions.before.get(&(stable, None)).unwrap());
                dom.update_css_transitions(1.5);
                let sampled_work = dom.transitions.last_recomputed;
                close(px(&dom, changed, "width"), 20.);
                close(px(&dom, stable, "width"), 10.);
                dom.set_attr(stable, "data-unrelated", "value");
                dom.update_css_transitions(1.5);
                let unrelated_work = dom.transitions.last_recomputed;
                close(px(&dom, changed, "width"), 20.);
                dom.update_css_transitions(2.);
                assert!(!dom.css_transitions_active());
                if fonts != crate::font_system::page_font_epoch() {
                    continue;
                }
                assert_eq!((changed_work, sampled_work, unrelated_work), (1, 0, 1));
                assert!(retained, "independent endpoint allocation was replaced");
                checked = true;
                break;
            }
            assert!(
                checked,
                "font revisions never settled for the locality check"
            );
        }
    }

    #[test]
    fn selective_transition_endpoints_match_full_style_change_transactions() {
        let html = r#"<style>
            main { width:10px } div { width:inherit; transition:width 1s linear }
            main.wide { width:30px } .hidden { display:none }
        </style><main id=parent><div id=a></div><div id=b></div></main><aside id=other></aside>"#;
        let mut selective = Dom::parse_document(html);
        let mut full = Dom::parse_document(html);
        let a_id = selective.get_by_id("a").unwrap();
        assert_eq!(full.get_by_id("a"), Some(a_id));
        for dom in [&mut selective, &mut full] {
            dom.update_css_transitions(0.);
        }
        for step in 0..10 {
            for dom in [&mut selective, &mut full] {
                let parent = dom.get_by_id("parent").unwrap();
                let a = a_id;
                let b = dom.get_by_id("b").unwrap();
                match step {
                    0 => dom.set_attr(parent, "class", "wide"),
                    1 => dom.set_attr(b, "style", "transition:none"),
                    2 => dom.set_attr(parent, "class", "hidden"),
                    3 => dom.set_attr(parent, "class", "wide"),
                    4 => dom.set_attr(a, "style", "width:50px"),
                    5 => dom.detach(a),
                    6 => dom.append(parent, a),
                    7 => dom.set_attr(a, "style", "width:70px;transition:width .5s linear"),
                    8 => dom.set_attr(a, "style", "width:90px;transition:none"),
                    _ => dom.set_attr(parent, "class", ""),
                }
            }
            full.transitions.invalidate_all();
            for t in [step as f64 + 1., step as f64 + 1.25] {
                selective.update_css_transitions(t);
                full.update_css_transitions(t);
                for id in ["parent", "a", "b", "other"] {
                    let a = if id == "a" {
                        a_id
                    } else {
                        selective.get_by_id(id).unwrap()
                    };
                    let b = if id == "a" {
                        a_id
                    } else {
                        full.get_by_id(id).unwrap()
                    };
                    assert_eq!(
                        selective.transitions.before.get(&(a, None)),
                        full.transitions.before.get(&(b, None)),
                        "step {step}, {id}"
                    );
                    assert_eq!(
                        selective.computed_value_resolved(a, "width"),
                        full.computed_value_resolved(b, "width"),
                        "step {step}, {id}"
                    );
                }
                assert_eq!(
                    selective.take_css_transition_events(),
                    full.take_css_transition_events(),
                    "step {step}"
                );
            }
        }
    }

    #[test]
    fn container_query_changes_are_transition_style_events_without_dom_mutations() {
        let _inputs = crate::layout2::stable_global_layout_inputs();
        // CSS Conditional 5 #animated-containers: query and container-unit
        // changes participate in style change events even without DOM edits.
        let mut dom = Dom::parse_document(
            r#"<style>
                main { container-type:inline-size }
                #child { width:10px;transition:width 1s linear }
                @container (width > 150px) { #child { width:20px } }
            </style><main id=parent><div id=child></div></main>"#,
        );
        let parent = dom.get_by_id("parent").unwrap();
        let child = dom.get_by_id("child").unwrap();
        dom.update_container_sizes([(parent, [100., 50.])].into_iter().collect());
        dom.update_css_transitions(0.);
        let epoch = dom.epoch();
        assert!(dom.update_container_sizes([(parent, [200., 50.])].into_iter().collect()));
        assert_eq!(dom.epoch(), epoch);
        dom.update_css_transitions(1.);
        assert_eq!(dom.transitions.last_recomputed, 1);
        dom.update_css_transitions(1.5);
        close(px(&dom, child, "width"), 15.);
        assert!(dom.update_container_sizes([(parent, [100., 50.])].into_iter().collect()));
        dom.update_css_transitions(1.5);
        dom.update_css_transitions(1.75);
        close(px(&dom, child, "width"), 12.5);
    }
    #[test]
    fn hover_transform_transitions_pad_none_and_reverse_without_style_mutation() {
        let mut dom = Dom::parse_document(
            r#"<!doctype html><style>
            #menu{width:200px;height:100px;visibility:hidden;transform:scaleY(.75);transform-origin:center top;transition:transform .2s linear}
            #host:hover #menu{visibility:visible;transform:none}
            </style><div id=host><div id=menu>Menu</div></div>"#,
        );
        dom.set_viewport_px(800., 600.);
        let host = dom.get_by_id("host").unwrap();
        let menu = dom.get_by_id("menu").unwrap();
        dom.update_css_transitions(0.);
        dom.set_hover_chain(Some(host));
        dom.update_css_transitions(1.);
        dom.update_css_transitions(1.1);
        assert_eq!(
            dom.computed_value_resolved(menu, "transform").as_deref(),
            Some("scale(1, 0.875)")
        );
        let layout = crate::layout2::lay_out_graphical(
            &dom,
            &url::Url::parse("https://example.test/").unwrap(),
            crate::layout2::Viewport::new(800., 600.),
            &[],
            &Default::default(),
            &Default::default(),
        );
        assert!(layout.paint.primitives.iter().any(|p| matches!(p,crate::render::DisplayCommand::PushTransform(m) if (m.0[3]-0.875).abs()<0.001)));
        dom.set_hover_chain(None);
        dom.update_css_transitions(1.1);
        dom.update_css_transitions(1.15);
        assert_eq!(
            dom.computed_value_resolved(menu, "transform").as_deref(),
            Some("scale(1, 0.8125)")
        );
        dom.update_css_transitions(1.21);
        assert!(!dom.css_transitions_active());
        assert!(dom.attr(menu, "style").is_none());
    }

    #[test]
    fn transform_transition_preserves_percentage_translation_and_rotation_turns() {
        let (mut dom, id) = setup(
            "transform:translateY(calc(100% - 58px)) rotate(0deg);transition:transform 1s linear",
        );
        dom.set_attr(
            id,
            "style",
            "transform:translate(20px,0px) rotate(720deg) scaleX(2)",
        );
        dom.update_css_transitions(1.);
        dom.update_css_transitions(1.5);
        assert_eq!(
            dom.computed_value_resolved(id, "transform").as_deref(),
            Some("translate(10px, calc(50% + -29px)) rotate(360deg) scale(1.5, 1)")
        );
        dom.update_css_transitions(2.);
        assert!(!dom.css_transitions_active());
    }
    #[test]
    fn svg_geometry_transitions_sample_positions_sizes_and_auto() {
        use crate::dom::svg_geometry::BoundingBoxOptions;
        let mut dom = Dom::parse_document(
            r#"<!doctype html>
            <style>
              ellipse { transition: cx 2s linear, cy 2s linear, rx 2s linear, ry 2s linear }
              .moved  { cx:50%;cy:-20px;rx:20px;ry:30px }
            </style>
            <svg width="200" height="100"><ellipse id="a" cx="0" cy="10" rx="10"/></svg>"#,
        );
        dom.set_viewport_px(640., 480.);
        let id = dom.get_by_id("a").unwrap();
        dom.update_css_transitions(0.);
        dom.set_attr(id, "class", "moved");
        dom.update_css_transitions(1.);
        dom.update_css_transitions(2.);
        // ry changed from auto and cannot interpolate normally.
        assert_eq!(
            dom.svg_bbox(id, BoundingBoxOptions::OBJECT, (200., 100.)),
            [35., -35., 30., 60.]
        );
        dom.update_css_transitions(3.);
        assert_eq!(
            dom.svg_bbox(id, BoundingBoxOptions::OBJECT, (200., 100.)),
            [80., -50., 40., 60.]
        );
        assert!(!dom.css_transitions_active());
    }

    #[test]
    fn transition_box_lengths_change_layout_and_finish_without_dom_mutation() {
        let (mut dom, id) =
            setup("transition:height 1s linear, margin 1s linear, padding 1s linear");
        dom.set_attr(id, "class", "open");
        dom.update_css_transitions(1.);
        let epoch = dom.epoch();
        close(px(&dom, id, "height"), 0.);
        dom.update_css_transitions(1.5);
        close(px(&dom, id, "height"), 50.);
        close(px(&dom, id, "margin-top"), 10.);
        close(px(&dom, id, "padding-left"), 20.);
        let layout = crate::layout2::lay_out_graphical(
            &dom,
            &url::Url::parse("https://example.test/").unwrap(),
            crate::layout2::Viewport::new(640., 480.),
            &[],
            &std::collections::HashMap::new(),
            &std::collections::HashMap::new(),
        );
        close(layout.boxes[&id].height as f32, 50.);
        close(layout.boxes[&id].top as f32, 10.);
        assert_eq!(dom.epoch(), epoch);
        dom.update_css_transitions(2.);
        close(px(&dom, id, "height"), 100.);
        assert!(!dom.css_transitions_active());
        dom.set_attr(id, "data-unrelated", "x");
        dom.update_css_transitions(3.);
        assert!(!dom.css_transitions_active());
        let events = dom
            .take_css_transition_events()
            .into_iter()
            .filter(|e| e.1 == "height")
            .map(|e| (e.2, e.3))
            .collect::<Vec<_>>();
        assert_eq!(
            events,
            vec![
                ("transitionrun", 0.),
                ("transitionstart", 0.),
                ("transitionend", 1.)
            ]
        );
    }
    #[test]
    fn transition_reversal_shortens_duration_and_retargets_from_current_value() {
        let (mut dom, id) = setup("transition:height 1s linear");
        dom.set_attr(id, "class", "open");
        dom.update_css_transitions(1.);
        dom.update_css_transitions(1.4);
        close(px(&dom, id, "height"), 40.);
        dom.set_attr(id, "class", "");
        dom.update_css_transitions(1.4);
        close(px(&dom, id, "height"), 40.);
        dom.update_css_transitions(1.6);
        close(px(&dom, id, "height"), 20.);
        dom.update_css_transitions(1.81);
        assert!(!dom.css_transitions_active());
        close(px(&dom, id, "height"), 0.);
        dom.set_attr(id, "style", "height:80px");
        dom.update_css_transitions(2.);
        dom.update_css_transitions(2.5);
        close(px(&dom, id, "height"), 40.);
        dom.set_attr(id, "style", "height:200px");
        dom.update_css_transitions(2.5);
        dom.update_css_transitions(3.);
        close(px(&dom, id, "height"), 120.);
    }
    #[test]
    fn transition_matching_delays_cancellation_and_new_display() {
        let (mut dom, id) = setup(
            "transition-property:all,unknown,height;transition-duration:2s,7s,1s;transition-delay:-0.25s;transition-timing-function:linear",
        );
        dom.set_attr(id, "class", "open");
        dom.update_css_transitions(1.);
        close(px(&dom, id, "height"), 25.);
        close(px(&dom, id, "width"), 25.);
        dom.set_attr(id, "style", "transition-duration:10s");
        dom.update_css_transitions(1.25);
        close(px(&dom, id, "height"), 50.);
        dom.set_attr(id, "style", "transition-property:none");
        dom.update_css_transitions(1.3);
        assert!(!dom.css_transitions_active());
        close(px(&dom, id, "height"), 100.);
        assert!(
            dom.take_css_transition_events()
                .iter()
                .any(|e| e.2 == "transitioncancel")
        );
        dom.set_attr(id, "style", "display:none");
        dom.update_css_transitions(2.);
        dom.set_attr(id, "style", "height:50px;transition:height 1s");
        dom.update_css_transitions(3.);
        assert!(!dom.css_transitions_active());
        close(px(&dom, id, "height"), 50.);
        dom.set_attr(id, "style", "height:100px;transition:height 0s linear 1s");
        dom.update_css_transitions(4.);
        close(px(&dom, id, "height"), 50.);
        assert!(dom.css_transitions_active());
        dom.update_css_transitions(5.);
        close(px(&dom, id, "height"), 100.);
        assert!(!dom.css_transitions_active());
    }
    #[test]
    fn transition_inheritance_clipping_and_dependency_invalidation() {
        let mut dom = Dom::parse_document(
            "<!doctype html><style>#parent{height:20px;overflow:hidden;transition:height 1s linear}#child{height:inherit}</style><div id=parent><div id=child></div></div>",
        );
        let parent = dom.get_by_id("parent").unwrap();
        let child = dom.get_by_id("child").unwrap();
        dom.update_css_transitions(0.);
        dom.set_attr(parent, "style", "height:0px");
        dom.update_css_transitions(1.);
        assert!(!dom.is_hidden(parent));
        dom.update_css_transitions(1.5);
        close(px(&dom, parent, "height"), 10.);
        close(px(&dom, child, "height"), 10.);
        assert!(!dom.is_hidden(parent));
        dom.set_attr(child, "data-unrelated", "x");
        dom.update_css_transitions(1.75);
        close(px(&dom, parent, "height"), 5.);
        close(px(&dom, child, "height"), 5.);
        dom.update_css_transitions(2.);
        assert!(
            !dom.is_hidden(parent),
            "a fully clipped box is still generated"
        );
        close(px(&dom, child, "height"), 0.);
        dom.set_attr(parent, "style", "height:40px");
        dom.update_css_transitions(3.);
        dom.update_css_transitions(3.5);
        assert!(!dom.is_hidden(parent));
        close(px(&dom, child, "height"), 20.);
        dom.detach(parent);
        dom.update_css_transitions(3.6);
        assert!(!dom.css_transitions_active());
        assert!(
            dom.take_css_transition_events()
                .iter()
                .any(|e| e.2 == "transitioncancel")
        );
    }

    #[test]
    fn transition_events_sort_by_time_tree_order_and_property() {
        let mut dom = Dom::parse_document(
            "<!doctype html><style>div{width:0px;height:0px;transition:width .1s linear,height .2s linear}.open{width:100px;height:100px}</style><main><div id=a></div><div id=b></div></main>",
        );
        let a = dom.get_by_id("a").unwrap();
        let b = dom.get_by_id("b").unwrap();
        let parent = dom.nodes[a].parent.unwrap();
        // Tree order must not be confused with allocation order.
        dom.insert_before(parent, b, Some(a));
        dom.update_css_transitions(0.);
        dom.set_attr(a, "class", "open");
        dom.set_attr(b, "class", "open");
        dom.update_css_transitions(1.);
        let events = dom
            .take_css_transition_events()
            .into_iter()
            .map(|e| (e.0, e.1, e.2))
            .collect::<Vec<_>>();
        assert_eq!(
            events,
            vec![
                (b, "height", "transitionrun"),
                (b, "height", "transitionstart"),
                (b, "width", "transitionrun"),
                (b, "width", "transitionstart"),
                (a, "height", "transitionrun"),
                (a, "height", "transitionstart"),
                (a, "width", "transitionrun"),
                (a, "width", "transitionstart"),
            ]
        );
        // One delayed rendering opportunity crosses both end times. The
        // shorter width transitions finish first across both elements.
        dom.update_css_transitions(2.);
        let events = dom
            .take_css_transition_events()
            .into_iter()
            .map(|e| (e.0, e.1, e.2))
            .collect::<Vec<_>>();
        assert_eq!(
            events,
            vec![
                (b, "width", "transitionend"),
                (a, "width", "transitionend"),
                (b, "height", "transitionend"),
                (a, "height", "transitionend"),
            ]
        );
    }

    #[test]
    fn display_transition_keeps_a_popover_and_its_backdrop_painted_but_inert() {
        let mut dom = Dom::parse_document(
            r#"<!doctype html><style>
            [popover] {opacity:0; transition:display 1s allow-discrete, overlay 1s allow-discrete, opacity 1s linear}
            [popover]::backdrop {opacity:0; transition:opacity 1s linear}
            [popover]:popover-open, [popover]:popover-open::backdrop {opacity:1}
            button {color:black; transition:color 3s}
            :popover-open button {color:red}
        </style><div popover id=p><button id=b>Close</button></div>"#,
        );
        let p = dom.get_by_id("p").unwrap();
        let b = dom.get_by_id("b").unwrap();
        dom.set_popover_open(p, true);
        dom.update_css_transitions(0.);
        assert!(!dom.is_inert(b));
        dom.set_popover_open(p, false);
        dom.update_css_transitions(1.);
        dom.update_css_transitions(1.5);
        assert!(dom.in_top_layer(p));
        assert!(dom.pseudo_generated(p, PseudoEl::Backdrop));
        assert_eq!(dom.effective_display(p).as_deref(), Some("block"));
        assert!(dom.is_inert(p) && dom.is_inert(b));
        let html = dom.serialize_live(DOCUMENT, &std::collections::HashSet::new());
        let copy = Dom::parse_document(&html);
        assert!(copy.is_inert(copy.get_by_id("b").unwrap()), "{html}");
        assert_eq!(dom.computed_value(p, "opacity").as_deref(), Some("0.5"));
        assert_eq!(
            dom.pseudo_layout_value(p, PseudoEl::Backdrop, "opacity")
                .as_deref(),
            Some("0.5")
        );
        dom.update_css_transitions(2.);
        assert_eq!(dom.effective_display(p).as_deref(), Some("none"));
        assert!(!dom.in_top_layer(p));
        assert!(!dom.css_transitions_active());
        let events = dom.take_css_transition_events();
        assert_eq!(
            events.iter().filter(|e| e.2 == "transitionend").count(),
            4,
            "{events:?}"
        );
        let cancel: Vec<_> = events
            .iter()
            .filter(|e| e.2 == "transitioncancel")
            .map(|e| (e.0, e.1))
            .collect();
        assert_eq!(cancel, [(b, "color")]);
        dom.set_popover_open(p, true);
        dom.update_css_transitions(3.);
        assert!(!dom.is_inert(b) && !dom.css_transitions_active());
    }

    #[test]
    fn display_transition_requires_discrete_opt_in_and_reverses_without_hiding() {
        let (mut dom, id) = setup("display:grid;transition:display 1s linear,opacity 2s linear");
        dom.set_attr(id, "style", "display:none;opacity:0");
        dom.update_css_transitions(1.);
        assert!(!dom.css_transitions_active());
        dom.set_attr(id, "style", "transition-behavior:allow-discrete");
        dom.update_css_transitions(2.);
        dom.set_attr(
            id,
            "style",
            "transition-behavior:allow-discrete;display:none;opacity:0",
        );
        dom.update_css_transitions(3.);
        dom.update_css_transitions(3.6);
        assert_eq!(dom.effective_display(id).as_deref(), Some("grid"));
        assert!(dom.is_inert(id));
        dom.set_attr(id, "style", "transition-behavior:allow-discrete");
        dom.update_css_transitions(3.7);
        assert_eq!(dom.effective_display(id).as_deref(), Some("grid"));
        assert!(!dom.is_inert(id));
        dom.update_css_transitions(6.);
        assert!(!dom.css_transitions_active());
        dom.set_attr(
            id,
            "style",
            "transition:content-visibility 1s allow-discrete",
        );
        dom.update_css_transitions(7.);
        dom.set_attr(
            id,
            "style",
            "transition:content-visibility 1s allow-discrete; content-visibility:hidden",
        );
        dom.update_css_transitions(8.);
        dom.update_css_transitions(8.8);
        assert_eq!(
            dom.computed_value(id, "content-visibility").as_deref(),
            Some("visible")
        );
        dom.update_css_transitions(9.);
        assert_eq!(
            dom.computed_value(id, "content-visibility").as_deref(),
            Some("hidden")
        );
    }

    #[test]
    fn overlay_respects_entry_delay_and_keeps_an_exiting_backdrop_at_its_ordinal() {
        let mut dom = Dom::parse_document(
            r#"<!doctype html><style>
              [popover]{display:block;position:relative}
              .motion [popover]{transition:overlay 1s step-end allow-discrete}
            </style><main><div popover id=a></div><div popover id=b></div></main>"#,
        );
        let a = dom.get_by_id("a").unwrap();
        let b = dom.get_by_id("b").unwrap();
        let parent = dom.node(a).parent.unwrap();
        dom.set_popover_open(a, true);
        dom.update_css_transitions(0.);
        dom.set_attr(parent, "class", "motion");
        dom.update_css_transitions(1.);
        dom.set_popover_open(a, false);
        dom.set_popover_open(b, true);
        dom.update_css_transitions(2.);
        dom.update_css_transitions(2.75);
        assert_eq!(dom.document_top_layer(dom.document()), vec![b]);
        assert_eq!(dom.computed_value(a, "overlay").as_deref(), Some("auto"));
        assert_eq!(dom.computed_value(b, "overlay").as_deref(), Some("none"));
        assert_eq!(
            dom.computed_value(a, "position").as_deref(),
            Some("absolute")
        );
        assert_eq!(
            dom.computed_value(b, "position").as_deref(),
            Some("relative")
        );
        assert!(dom.pseudo_generated(a, PseudoEl::Backdrop));
        assert!(!dom.pseudo_generated(b, PseudoEl::Backdrop));
        dom.update_css_transitions(3.);
        assert!(!dom.in_top_layer(a));
        assert_eq!(dom.top_layer_order(b), Some(0));
        assert_eq!(
            dom.computed_value(a, "position").as_deref(),
            Some("relative")
        );
        assert_eq!(
            dom.computed_value(b, "position").as_deref(),
            Some("absolute")
        );
        assert!(dom.pseudo_generated(b, PseudoEl::Backdrop));
        assert!(!dom.css_transitions_active());
    }

    #[test]
    fn overlay_eventless_hiding_and_reopening_do_not_leave_stale_entries() {
        let mut dom = Dom::parse_document(
            r#"<!doctype html><style>[popover]{display:block;transition:overlay 1s linear allow-discrete}</style>
            <div popover id=a></div><div popover id=b></div>"#,
        );
        let [a, b] = ["a", "b"].map(|name| dom.get_by_id(name).unwrap());
        dom.set_popover_open(a, true);
        dom.set_popover_open(b, true);
        dom.update_css_transitions(0.);
        dom.set_popover_open(a, false);
        dom.update_css_transitions(1.);
        dom.update_css_transitions(1.25);
        assert_eq!(dom.top_layer_order(a), Some(0));
        dom.set_popover_open(a, true);
        dom.update_css_transitions(1.5);
        assert_eq!(dom.document_top_layer(dom.document()), vec![b, a]);
        assert_eq!(dom.top_layer_order(a), Some(1));
        dom.set_popover_visibility(a, false, false);
        assert!(!dom.in_top_layer(a));
        dom.update_css_transitions(1.75);
        assert!(!dom.in_top_layer(a));
        assert_eq!(dom.computed_value(a, "overlay").as_deref(), Some("none"));
    }

    #[test]
    fn overlay_keeps_auto_between_endpoints_and_removal_is_immediate() {
        let mut dom = Dom::parse_document(
            r#"<!doctype html>
            <div popover id=box style="display:block;transition:overlay 1s linear allow-discrete"></div>"#,
        );
        let id = dom.get_by_id("box").unwrap();
        dom.update_css_transitions(0.);
        dom.set_popover_open(id, true);
        dom.update_css_transitions(1.);
        assert!(!dom.in_top_layer(id));
        dom.update_css_transitions(1.1);
        assert!(dom.in_top_layer(id));
        dom.update_css_transitions(2.);
        dom.set_popover_open(id, false);
        dom.update_css_transitions(3.);
        dom.update_css_transitions(3.9);
        assert!(dom.in_top_layer(id));
        dom.detach(id);
        assert!(!dom.in_top_layer(id));
    }

    #[test]
    fn web_animation_easing_resolves_typed_numbers_and_before_flags() {
        let step = Easing::parse("steps(calc(2 * 2), jump-both)").unwrap();
        assert_eq!(step.sample_at(0.5, true), 2. / 5.);
        assert_eq!(step.sample_at(0.5, false), 3. / 5.);
        assert_eq!(step.sample_at(0.51, true), 3. / 5.);
        assert_eq!(step.sample_at(0., true), 0.);
        assert_eq!(step.sample_at(1., false), 1.);
        assert_eq!(
            normalized_easing("steps(calc(0), jump-none)").as_deref(),
            Some("steps(2, jump-none)")
        );
        assert_eq!(
            normalized_easing("cubic-bezier(.2, calc(max(1, 2)), 1, -0)").as_deref(),
            Some("cubic-bezier(0.2, 2, 1, 0)")
        );
        assert_eq!(
            Easing::parse("cubic-bezier(calc(2), 0, calc(-1), 1)"),
            Some(Easing::Bezier(1., 0., 0., 1.))
        );
        for bad in [
            "steps(0)",
            "steps(1,jump-none)",
            "steps(2.,start)",
            "steps(1px)",
            "cubic-bezier(0.,1,0,1)",
            "cubic-bezier(1,2%,1,1)",
            "cubic-bezier(-0.1,0,1,1)",
        ] {
            assert_eq!(Easing::parse(bad), None, "{bad}");
        }
        let repeated = Easing::parse("linear(1 0%, 2 0%, 4 100%)").unwrap();
        assert_eq!(repeated.sample_at(0., true), 1.);
        assert_eq!(repeated.sample_at(0., false), 2.);
        assert_eq!(repeated.sample_at(0.123456789, false), 2.246913578);
    }

    #[test]
    fn linear_easing_canonicalizes_input_ranges_and_resolves_repeated_points() {
        let timing = Easing::parse("linear(0, 25% 0.5, 0.75 25% 50%, 1)").unwrap();
        assert_eq!(timing.sample(0.125), 0.25);
        assert_eq!(timing.sample(0.25), 0.75);
        assert_eq!(timing.sample(0.75), 0.875);
        assert_eq!(timing.sample(1.5), 1.25);
        assert_eq!(Easing::parse("linear(-1, 1, 0)").unwrap().sample(0.5), 1.);
        assert_eq!(Easing::parse("linear(2)").unwrap().sample(0.75), 2.);
        assert_eq!(
            normalized_easing("linear(0 40%, 0.8 20% 60%, 1)").as_deref(),
            Some("linear(0 40%, 0.8 40%, 0.8 60%, 1)")
        );
        assert!(Easing::parse("linear(0%,1)").is_none());
        assert!(Easing::parse("linear(0% 0 20%,1)").is_none());
        assert!(Easing::parse("linear(0,1px)").is_none());
    }

    #[test]
    fn cubic_bezier_recovers_exact_offsets_and_uses_endpoint_tangents() {
        for p in [-1., 0., 0.125, 0.875, 1., 2.] {
            let y = (8. * p - 1.) / 6.;
            let easing = Easing::parse(&format!("cubic-bezier(0,{y},1,{y})")).unwrap();
            assert_eq!(easing.sample(0.5), p as f32);
        }
        assert!(Easing::parse("cubic-bezier(0,0,1.000000001,0)").is_none());
        assert_eq!(cubic_bezier(-0.5, [0., 1., 0.5, 2.]), -2.);
        assert_eq!(cubic_bezier(-0.5, [0., 1., 0., 2.]), 0.);
        assert_eq!(cubic_bezier(1.5, [0.5, 0., 1., 2.]), 2.);
        assert_eq!(cubic_bezier(1.5, [1., 0., 1., 2.]), 1.);
        assert_eq!(cubic_bezier(0.5, [1., 0., 0., 1.]), 0.5);
        for x in [0.000001, 0.01, 0.37, 0.81, 0.99999] {
            let v = cubic_bezier(x, [0., 1. / 3., 0., 2. / 3.]);
            assert!((v - x.cbrt()).abs() < 1e-10, "x={x} v={v}");
        }
    }

    #[test]
    fn transition_percentages_shorthands_and_easing() {
        let (mut dom, id) = setup("width:10%;transition:width 1s linear");
        dom.set_attr(id, "style", "width:calc(30% + 20px)");
        dom.update_css_transitions(1.);
        dom.update_css_transitions(1.5);
        let value = dom.computed_value_resolved(id, "width").unwrap();
        let length = Len::parse(
            &value,
            crate::layout2::Units::of(&dom, id),
            Vp { w: 640., h: 480. },
        )
        .unwrap();
        close(length.resolve(Some(100.)).unwrap(), 30.);
        close(length.resolve(Some(200.)).unwrap(), 50.);
        let parsed = expand("height 0.3s ease-in-out, margin-top 1s linear -100ms");
        assert_eq!(parsed[0].1, "height, margin-top");
        assert_eq!(parsed[3].1, "0s, -100ms");
        for invalid in ["height -1s", "none 1s, height 2s", "height 1s 2s 3s", ""] {
            assert!(expand(invalid).is_empty(), "{invalid}");
        }
        close(Easing::parse("ease-in-out").unwrap().sample(0.5), 0.5);
        close(Easing::parse("steps(4,end)").unwrap().sample(0.49), 0.25);
        close(
            Easing::parse("steps(4,jump-none)").unwrap().sample(0.5),
            2. / 3.,
        );
        assert!(
            Easing::parse("cubic-bezier(0.5,2,0.5,2)")
                .unwrap()
                .sample(0.5)
                > 1.
        );
    }
}
