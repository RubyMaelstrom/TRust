//! CSS Animations sampling and effect composition. CSS Animations 1 #animations, #keyframes,
//! #animation-definition and #events; CSS Animations 2 #event-dispatch; Web
//! Animations 1 #animation-effect-phases-and-states, #calculating-the-active-time,
//! #calculating-the-simple-iteration-progress and
//! #the-effect-value-of-a-keyframe-animation-effect; CSS Cascade 5
//! #cascade-origin. CSSWG snapshot 81c27f686901 (2026-09-06).
//!
//! Ordinary replace animations of `top`, `transform` and `opacity` keep the
//! retained-display-list path (`layout2::graphics::paint_animation_scope`),
//! sampled by the frontend renderer. Complete transform/opacity stacks,
//! including flat affine 3D transforms and underlying transitions, use the
//! same retained path for additive effects. Their clocks, operands,
//! composition and easing are copied together; the actor defers their
//! geometry work until a CSSOM read. Other tracks in a mixed stack still
//! sample here and invalidate layout/paint when needed, so each effect
//! composes once before interpolation. Every other property,
//! and every property of a pseudo-element's animations (which that path
//! does not sample), is sampled here, on the page actor's document
//! timeline, into an animation-origin value that `computed_value` (or, for
//! a pseudo-element, `pseudo_layout_value`) returns ahead of normal author
//! declarations but behind `!important` ones and uncomposed transitions. Animations
//! are keyed by their target, an element or one of its pseudo-elements.
//! Like Gecko's animation-only restyle, a frame never re-runs selector
//! matching: it re-samples the retained keyframes and evicts only the
//! changed properties of the animated elements and their inheriting
//! descendants. Paint-only changes repaint the
//! retained fragments; anything else takes the ordinary relayout path.
use super::*;
use crate::layout2::value::Vp;

pub(super) mod bindings;
pub(crate) mod script;
pub(super) mod values;
use transitions::Easing;
use values::{Color, Kind, Value};

/// The legacy replace-only inset path retains layout-relative deltas.
/// Transform/opacity always retain their complete style-origin stack.
const COMPOSITOR: [&str; 1] = ["top"];

/// Web Animations #effect-composition / CSS Animations 2
/// #animation-composition: operands are underlying value, then effect.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(super) enum Composition {
    #[default]
    Replace,
    Add,
    Accumulate,
}

impl Composition {
    pub(super) fn parse(value: &str) -> Option<Self> {
        match value.trim().to_ascii_lowercase().as_str() {
            "replace" => Some(Self::Replace),
            "add" => Some(Self::Add),
            "accumulate" => Some(Self::Accumulate),
            _ => None,
        }
    }
}

/// Whether an `@keyframes` declaration of `property` is retained. CSS
/// Animations 1 #keyframes ignores the animation properties (except
/// `animation-timing-function`, which the parser keeps separately).
pub(super) fn keyframe_property(property: &str) -> bool {
    !(property.starts_with("animation")
        || property.starts_with("transition")
        || property.starts_with("--"))
}

/// Properties whose animation the style origin applies on an element, or
/// (`pseudo`) a pseudo-element, whose compositor properties it samples too.
/// Web Animations #animating-properties: `direction`,
/// `unicode-bidi` and the animation/transition properties are not
/// animatable.
fn sampled_property(property: &str, sample_compositor: bool) -> bool {
    keyframe_property(property)
        && (sample_compositor || !COMPOSITOR.contains(&property))
        && !matches!(
            property,
            "direction"
                | "unicode-bidi"
                | "will-change"
                | "touch-action"
                // A compatibility alias of the -x/-y longhands, which paint
                // prefers once they are set.
                | "background-position"
        )
}

/// Properties whose changes only repaint: the painter reads them from the
/// canonical DOM, while retained fragments, box-tree construction and the
/// terminal box snapshot do not depend on them (`layout2::repaint_graphical`).
fn paint_only(property: &str) -> bool {
    matches!(
        property,
        "color"
            | "background-color"
            | "border-top-color"
            | "border-right-color"
            | "border-bottom-color"
            | "border-left-color"
            | "outline-color"
            | "text-decoration-color"
            | "caret-color"
            | "-webkit-text-fill-color"
            | "-webkit-text-stroke-color"
            | "text-shadow"
            | "box-shadow"
            | "background-position-x"
            | "background-position-y"
    )
}

/// Paint-only properties that SVG serialization also consumes (inline SVG
/// is rasterized from computed styles while the box tree is built).
fn svg_dependent(property: &str) -> bool {
    matches!(property, "color" | "caret-color")
}

/// Properties confined to the contents of a clipped SVG image. The
/// outermost svg itself can resize or move the CSS box. Mixed tracks
/// such as display or font changes still need ordinary invalidation.
fn svg_image_property(name: &str) -> bool {
    matches!(
        name,
        "opacity"
            | "fill-opacity"
            | "stroke-opacity"
            | "stroke-dashoffset"
            | "stroke-dasharray"
            | "stroke-width"
            | "transform"
            | "color"
            | "cx"
            | "cy"
            | "r"
            | "rx"
            | "ry"
            | "d"
            | "x"
            | "y"
    )
}

/// (element, animationName, type, elapsedTime, pseudoElement).
pub(crate) type AnimationEvent = (NodeId, String, &'static str, f64, &'static str);

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Direction {
    Normal,
    Reverse,
    Alternate,
    AlternateReverse,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Fill {
    None,
    Forwards,
    Backwards,
    Both,
}

impl Fill {
    fn backwards(self) -> bool {
        matches!(self, Self::Backwards | Self::Both)
    }
    fn forwards(self) -> bool {
        matches!(self, Self::Forwards | Self::Both)
    }
}

/// Web Animations #animation-effect-phases-and-states.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Phase {
    Idle,
    Before,
    Active,
    After,
}

/// One coordinated `animation-*` list item (CSS Animations 1
/// #animation-definition, CSS Values 4 #linked-properties).
#[derive(Clone, Debug, PartialEq)]
struct Timing {
    duration: f64,
    delay: f64,
    /// `f64::INFINITY` for `infinite`.
    iterations: f64,
    direction: Direction,
    fill: Fill,
    easing: Easing,
    running: bool,
}

impl Timing {
    /// CSS Animations 1 #active-duration.
    fn active_duration(&self) -> f64 {
        if self.duration == 0.0 || self.iterations == 0.0 {
            0.0
        } else {
            self.duration * self.iterations
        }
    }

    /// The effect's end time (Web Animations #animation-effect-phases-and-states),
    /// with no end delay.
    fn end(&self) -> f64 {
        (self.delay + self.active_duration()).max(0.0)
    }

    /// Web Animations #animation-effect-phases-and-states, playing forwards.
    fn phase(&self, local: f64) -> Phase {
        let before_active = self.delay.min(self.end()).max(0.0);
        let active_after = (self.delay + self.active_duration())
            .min(self.end())
            .max(0.0);
        if local < before_active {
            Phase::Before
        } else if local >= active_after {
            Phase::After
        } else {
            Phase::Active
        }
    }

    /// Web Animations #calculating-the-active-time.
    fn active_time(&self, local: f64, phase: Phase) -> Option<f64> {
        match phase {
            Phase::Before => self.fill.backwards().then(|| (local - self.delay).max(0.0)),
            Phase::Active => Some(local - self.delay),
            Phase::After => self
                .fill
                .forwards()
                .then(|| (local - self.delay).min(self.active_duration()).max(0.0)),
            Phase::Idle => None,
        }
    }

    /// The directed iteration progress and current iteration at `local`
    /// (Web Animations #calculating-the-simple-iteration-progress,
    /// #calculating-the-current-iteration and
    /// #calculating-the-directed-progress), or `None` when the animation has
    /// no effect. CSS animations ease each keyframe interval instead of the
    /// iteration, so the effect's own easing is linear.
    fn progress(&self, local: f64) -> Option<(f64, f64)> {
        let phase = self.phase(local);
        let active = self.active_time(local, phase)?;
        let overall = if self.duration == 0.0 {
            if phase == Phase::Before {
                0.0
            } else {
                self.iterations
            }
        } else {
            active / self.duration
        };
        let mut simple = if overall.is_infinite() {
            0.0
        } else {
            overall.fract()
        };
        if simple == 0.0
            && matches!(phase, Phase::Active | Phase::After)
            && active == self.active_duration()
            && self.iterations != 0.0
        {
            simple = 1.0;
        }
        let iteration = if phase == Phase::After && self.iterations.is_infinite() {
            f64::INFINITY
        } else if simple == 1.0 {
            overall.floor() - 1.0
        } else {
            overall.floor()
        };
        let mut index = iteration;
        if self.direction == Direction::AlternateReverse {
            index += 1.0;
        }
        let forwards = match self.direction {
            Direction::Normal => true,
            Direction::Reverse => false,
            Direction::Alternate | Direction::AlternateReverse => {
                index.is_infinite() || index % 2.0 == 0.0
            }
        };
        Some((if forwards { simple } else { 1.0 - simple }, iteration))
    }

    /// CSS Animations 2 #event-dispatch: interval start and end.
    fn interval_start(&self) -> f64 {
        (-self.delay).min(self.active_duration()).max(0.0)
    }
    fn interval_end(&self) -> f64 {
        (self.end() - self.delay)
            .min(self.active_duration())
            .max(0.0)
    }
}

/// A `<single-animation>` from the `animation` shorthand. CSS Animations 1
/// #animation: the first `<time>` is the duration and the second the delay;
/// a keyword valid for another longhand not yet seen is taken by that
/// longhand rather than by `animation-name`.
#[derive(Default)]
struct Segment {
    name: Option<String>,
    duration: Option<f64>,
    delay: Option<f64>,
    easing: Option<String>,
    iterations: Option<String>,
    direction: Option<String>,
    fill: Option<String>,
    state: Option<String>,
}

impl Segment {
    fn parse(text: &str) -> Self {
        let mut out = Self::default();
        for token in split_top_level_ws(text.trim()) {
            let lower = token.to_ascii_lowercase();
            if let Some(time) = time(&lower) {
                if out.duration.is_none() {
                    out.duration = Some(time);
                } else if out.delay.is_none() {
                    out.delay = Some(time);
                }
                continue;
            }
            match lower.as_str() {
                _ if out.easing.is_none() && Easing::parse(&lower).is_some() => {
                    out.easing = Some(lower)
                }
                "infinite" if out.iterations.is_none() => out.iterations = Some(lower),
                _ if out.iterations.is_none()
                    && lower
                        .parse::<f64>()
                        .is_ok_and(|n| n.is_finite() && n >= 0.0) =>
                {
                    out.iterations = Some(lower)
                }
                "normal" | "reverse" | "alternate" | "alternate-reverse"
                    if out.direction.is_none() =>
                {
                    out.direction = Some(lower)
                }
                "none" | "forwards" | "backwards" | "both" if out.fill.is_none() => {
                    out.fill = Some(lower)
                }
                "running" | "paused" if out.state.is_none() => out.state = Some(lower),
                _ if out.name.is_none() => out.name = Some(token.to_string()),
                _ => {}
            }
        }
        out
    }
}

/// A <time> in seconds: a literal, or a math function resolving to <time>
/// (CSS Values 4 #calc-type-checking).
fn time(value: &str) -> Option<f64> {
    if let Some(seconds) = properties::numeric::math_seconds(value) {
        return Some(seconds);
    }
    let value = value.trim().to_ascii_lowercase();
    let (number, scale) = if let Some(number) = value.strip_suffix("ms") {
        (number, 0.001)
    } else {
        (value.strip_suffix('s')?, 1.0)
    };
    number
        .parse::<f64>()
        .ok()
        .filter(|number| number.is_finite())
        .map(|number| number * scale)
}

/// The keyframe name: a `<custom-ident>` or `<string>` (CSS Animations 1
/// #typedef-keyframes-name), compared case-sensitively.
fn keyframes_name(value: &str) -> Option<String> {
    let value = value.trim();
    let name = value
        .strip_prefix('"')
        .and_then(|value| value.strip_suffix('"'))
        .or_else(|| {
            value
                .strip_prefix('\'')
                .and_then(|value| value.strip_suffix('\''))
        })
        .unwrap_or(value);
    (!name.is_empty() && !value.eq_ignore_ascii_case("none")).then(|| name.to_string())
}

struct Spec {
    name: String,
    timing: Timing,
    composition: Composition,
}

#[derive(Clone, Debug, PartialEq)]
struct Frame<T = Value> {
    offset: f64,
    /// `None` is an implicit 0%/100% keyframe holding the underlying value.
    value: Option<T>,
    easing: Option<Easing>,
    composition: Composition,
}

#[derive(Clone, Debug, PartialEq)]
struct Track {
    /// `PROPS` index.
    property: u16,
    kind: Kind,
    frames: Vec<Frame>,
    underlying: Value,
}

/// Web Animations #the-effect-value-of-a-keyframe-animation-effect.
/// Binary search the sorted offsets. Repeated endpoints use the outer
/// values only for extrapolation, otherwise take the last equal offset.
fn interval<'a, T>(
    frames: &'a [Frame<T>],
    progress: f64,
    default: &Easing,
) -> (&'a Frame<T>, &'a Frame<T>, f32) {
    debug_assert!(frames.len() >= 2);
    if progress < 0. && frames[1].offset == 0. {
        return (&frames[0], &frames[0], 0.);
    }
    if progress >= 1. && frames[frames.len() - 2].offset == 1. {
        let last = &frames[frames.len() - 1];
        return (last, last, 0.);
    }
    let first = frames
        .partition_point(|frame| frame.offset <= progress && frame.offset < 1.)
        .saturating_sub(1);
    let (a, b) = (&frames[first], &frames[first + 1]);
    let distance = (progress - a.offset) / (b.offset - a.offset);
    let eased = a
        .easing
        .as_ref()
        .unwrap_or(default)
        .sample_at(distance, false) as f32;
    (a, b, eased)
}

#[derive(Clone, Debug, PartialEq)]
struct Animation {
    controller: Option<bindings::Controller>,
    composition: Composition,
    name: String,
    timing: Timing,
    /// Timeline time the current time is measured from while running.
    start: f64,
    /// CSS Animations 1 #animation-play-state: the held current time.
    hold: Option<f64>,
    phase: Phase,
    iteration: f64,
    tracks: Vec<Track>,
}

impl Animation {
    fn current(&self, now: f64) -> f64 {
        self.hold.unwrap_or(now - self.start)
    }

    fn track(&self, property: u16) -> Option<&Track> {
        self.tracks.iter().find(|track| track.property == property)
    }
}

struct Element {
    animations: Vec<Animation>,
    /// The element's tree position when its animations were (re)built, for
    /// event order (Web Animations #animation-frame-loop).
    tree_order: usize,
    /// An inline SVG in the subtree consumes inherited colors at layout.
    svg: bool,
    /// The DOM revision `svg` describes; insertions below the element do not
    /// restyle it.
    svg_epoch: u64,
    /// The replaced element containing these graphics. Only the outermost
    /// svg has a retained CSS box, so its own effects need a stronger check.
    svg_viewport: Option<NodeId>,
    offscreen: bool,
    deferred: bool,
}

/// Web Animations #effect-composition / #the-effect-value-of-a-keyframe-animation-effect.
/// Immutable, DOM-free operands and clocks for a complete effect stack.
/// Both the actor and renderer compose endpoints before interpolating them.
#[derive(Clone, Debug)]
pub(crate) struct CompositorStack {
    animations: Vec<Animation>,
    underlying: Vec<(u16, Kind, Value)>,
    transitions: Vec<(u16, transitions::CompositorTransition)>,
}

impl PartialEq for CompositorStack {
    fn eq(&self, other: &Self) -> bool {
        self.underlying == other.underlying
            && self.transitions == other.transitions
            && self.animations.len() == other.animations.len()
            && self.animations.iter().zip(&other.animations).all(|(a, b)| {
                a.name == b.name
                    && a.timing == b.timing
                    && a.start == b.start
                    && a.hold == b.hold
                    && a.tracks == b.tracks
            })
    }
}

impl CompositorStack {
    pub(crate) fn sample(&self, name: &str, seconds: f64) -> Option<String> {
        let property = prop_index(name)? as u16;
        let (_, kind, mut value) = self
            .underlying
            .iter()
            .find(|(p, _, _)| *p == property)?
            .clone();
        if let Some((_, transition)) = self.transitions.iter().find(|(p, _)| *p == property) {
            // Only transform/opacity operands are retained; these values do
            // not depend on inherited color or any live DOM state.
            value = transition.sample(seconds);
        }
        for animation in &self.animations {
            let Some(track) = animation.track(property) else {
                continue;
            };
            let Some((progress, _)) = animation.timing.progress(animation.current(seconds)) else {
                continue;
            };
            let (a, b, t) = interval(&track.frames, progress, &animation.timing.easing);
            let endpoint = |frame: &Frame| {
                frame.value.as_ref().map_or_else(
                    || value.clone(),
                    |effect| values::compose(&value, effect, frame.composition),
                )
            };
            value = values::sample(kind, &endpoint(a), &endpoint(b), t, &|| None);
        }
        Some(value.final_css(kind))
    }

    pub(crate) fn retained_bytes(&self) -> usize {
        let value = |value: &Value| match value {
            Value::Path(path) => path.retained_bytes(),
            Value::Transform(transform) => transform.retained_bytes(),
            Value::Other(text) => text.capacity(),
            _ => 0,
        };
        self.transitions
            .iter()
            .map(|(_, transition)| transition.retained_bytes())
            .sum::<usize>()
            + self.underlying.capacity() * std::mem::size_of::<(u16, Kind, Value)>()
            + self
                .underlying
                .iter()
                .map(|(_, _, v)| value(v))
                .sum::<usize>()
            + self
                .animations
                .iter()
                .map(|a| {
                    std::mem::size_of::<Animation>()
                        + a.name.capacity()
                        + a.timing.easing.retained_bytes()
                        + a.tracks
                            .iter()
                            .map(|t| {
                                std::mem::size_of::<Track>()
                                    + value(&t.underlying)
                                    + t.frames
                                        .iter()
                                        .map(|f| {
                                            std::mem::size_of::<Frame>()
                                                + f.easing
                                                    .as_ref()
                                                    .map_or(0, Easing::retained_bytes)
                                                + f.value.as_ref().map_or(0, value)
                                        })
                                        .sum::<usize>()
                            })
                            .sum::<usize>()
                })
                .sum::<usize>()
    }

    pub(crate) fn transition_wake(&self, seconds: f64) -> Option<f64> {
        self.transitions
            .iter()
            .filter_map(|(_, transition)| transition.wake(seconds))
            .min_by(f64::total_cmp)
    }
}

impl Dom {
    #[cfg(test)]
    pub(crate) fn update_css_animations_for_paint(&mut self, seconds: f64) {
        self.animations.defer_compositor_layout = true;
        self.update_css_animations(seconds);
        self.animations.defer_compositor_layout = false;
    }

    pub(crate) fn update_css_timeline_for_paint(&mut self, seconds: f64) {
        self.animations.defer_compositor_layout = true;
        self.update_css_transitions(seconds);
        self.update_css_animations(seconds);
        self.animations.defer_compositor_layout = false;
    }

    /// Keep CSSOM values current while a retained group samples these paint
    /// properties itself. Mixed layout tracks still invalidate their boxes.
    pub(super) fn defer_css_compositor_change(&mut self, id: NodeId, name: &str) -> bool {
        if self.animations.defer_compositor_layout
            && self.animations.composited.borrow().contains(&id)
            && matches!(name, "transform" | "opacity")
        {
            if let Some(property) = prop_index(name) {
                self.forget_animated_value(id, property)
            }
            self.animations.compositor_geometry_dirty.insert(id);
            true
        } else {
            false
        }
    }

    pub(crate) fn css_composition_can_composite(&self, id: NodeId) -> bool {
        if self.has_script_animation(id) || self.observed_css_animation(id) {
            return false;
        }
        let Some(element) = self.animations.elements.get(&(id, None)) else {
            return false;
        };
        if (element.svg && (self.tag_name(id) == Some("svg") || self.ancestor_is_svg(id)))
            || element.animations.iter().all(|a| a.tracks.is_empty())
        {
            return false;
        }
        if ["transform", "opacity"].iter().any(|name| {
            self.transitions.value(id, name).is_some()
                && self.transitions.compositor_transition(id, name).is_none()
        }) {
            return false;
        }
        // Even an opacity-only effect owns the group's ordinary transform.
        // Its inactive/fill phases must retain that geometry faithfully.
        if !matches!(Value::parse(self, id, Kind::Transform,
            &self.underlying_value((id, None), "transform"),
            Vp { w: self.viewport_px.0, h: self.viewport_px.1 }),
            Value::Transform(transform) if transform.affine())
        {
            return false;
        }
        let mut retained = false;
        for track in element.animations.iter().flat_map(|a| &a.tracks) {
            if !matches!(
                PROPS[usize::from(track.property)].name,
                "transform" | "opacity"
            ) {
                continue;
            }
            retained = true;
            // A flat affine 3D transform is projected only after complete
            // composition, including the transform-origin depth. Perspective
            // requires projective geometry rather than a planar group.
            if track.kind == Kind::Transform
                && track
                    .frames
                    .iter()
                    .filter_map(|f| f.value.as_ref())
                    .chain(std::iter::once(&track.underlying))
                    .any(|v| !matches!(v, Value::Transform(transform) if transform.affine()))
            {
                return false;
            }
        }
        retained
    }

    /// CSS Animations 1 #animations: applied, unfinished effects (including
    /// their delay) and forwards-filled finished effects imply will-change.
    pub(super) fn animation_will_change(
        &self,
        id: NodeId,
        name: &str,
        occurrence: usize,
    ) -> Option<bool> {
        self.animations
            .elements
            .get(&(id, None))?
            .animations
            .iter()
            .filter(|animation| animation.name == name)
            .nth(occurrence)
            .map(|animation| {
                animation.phase != Phase::After
                    || matches!(animation.timing.fill, Fill::Forwards | Fill::Both)
            })
    }

    pub(crate) fn css_composition_stack(
        &self,
        id: NodeId,
    ) -> Option<std::sync::Arc<CompositorStack>> {
        if !self.css_composition_can_composite(id) {
            return None;
        }
        let element = self.animations.elements.get(&(id, None))?;
        // A retained group owns both properties, including a static value or
        // an underlying transition when only the other property is animated.
        let properties =
            ["transform", "opacity"].map(|name| (prop_index(name).unwrap() as u16, Kind::of(name)));
        let transitions = properties
            .iter()
            .filter_map(|(property, _)| {
                self.transitions
                    .compositor_transition(id, PROPS[usize::from(*property)].name)
                    .map(|transition| (*property, transition))
            })
            .collect();
        let underlying = properties
            .into_iter()
            .map(|(property, kind)| {
                let value = self.underlying_value((id, None), PROPS[usize::from(property)].name);
                (
                    property,
                    kind,
                    Value::parse(
                        self,
                        id,
                        kind,
                        &value,
                        Vp {
                            w: self.viewport_px.0,
                            h: self.viewport_px.1,
                        },
                    ),
                )
            })
            .collect();
        self.animations.composited.borrow_mut().insert(id);
        let mut animations = element.animations.clone();
        for animation in &mut animations {
            animation.tracks.retain(|track| {
                matches!(
                    PROPS[usize::from(track.property)].name,
                    "transform" | "opacity"
                )
            });
        }
        animations.retain(|animation| !animation.tracks.is_empty());
        Some(std::sync::Arc::new(CompositorStack {
            animations,
            underlying,
            transitions,
        }))
    }
}

struct PendingEvent {
    event: AnimationEvent,
    time: f64,
    tree_order: usize,
    index: usize,
}

#[derive(Default)]
pub(super) struct State {
    /// Targets whose transform/opacity stack a retained graphical scope
    /// samples. Other properties remain on the actor. CSSOM geometry is
    /// refreshed lazily if script asks.
    composited: RefCell<FxHashSet<NodeId>>,
    compositor_geometry_dirty: FxHashSet<NodeId>,
    defer_compositor_layout: bool,
    elements: FxHashMap<StyleTarget, Element>,
    /// Web Animations script effects, in global animation list order.
    scripts: FxHashMap<StyleTarget, Vec<script::Effect>>,
    script_dirty: bool,
    variables: FxHashMap<StyleTarget, FxHashMap<String, String>>,
    excluded_variables: Cell<Option<StyleTarget>>,
    /// Animation-origin values by target, then `PROPS` index.
    values: FxHashMap<StyleTarget, Vec<(u16, String)>>,
    /// Summarize the published sample once for all geometry and paint reads.
    /// Removing a target can only make this flag more conservative.
    affects_typed: bool,
    /// CSS Display 4 #display-animation. Only a visible effect over a
    /// hidden underlying display needs special inertness and cleanup.
    pub(super) exiting_display: FxHashSet<NodeId>,
    /// Animated elements compute their own (unshared) style rows.
    private: FxHashSet<NodeId>,
    invalid: RefCell<FxHashSet<NodeId>>,
    all_invalid: Cell<bool>,
    /// Whether the last scan saw `@keyframes` rules; without them local
    /// style changes cannot start an animation.
    keyframes: Cell<bool>,
    stamp: Option<(u64, u64, u64)>,
    /// The document timeline's current time (seconds) at the last sample.
    now: f64,
    /// Web Animations 1 #document-timelines: where the timeline's zero lies
    /// on the process-wide `performance::now_ms` clock (the time origin), so
    /// that frontends compositing paint-sampled animations read the same
    /// timeline as this actor.
    origin_ms: Option<f64>,
    events: Vec<PendingEvent>,
    /// The target whose underlying (non-animated) values are being read.
    excluded: Cell<Option<StyleTarget>>,
    /// Changes of the animation set, for frame scheduling caches.
    generation: u64,
    /// Animation-origin changes that only need the retained paint redone.
    paint_pending: bool,
    /// Animation-origin changes that need style/layout again (a presentation
    /// revision, not a DOM mutation, so the DOM's dirty bit stays clear).
    layout_pending: bool,
    #[cfg(test)]
    pub(super) last_layout_changes: usize,
    #[cfg(test)]
    pub(super) last_paint_changes: usize,
}

impl State {
    pub(super) fn invalidate(&self, id: NodeId) {
        self.composited.borrow_mut().remove(&id);
        if self.keyframes.get() || !self.elements.is_empty() || !self.scripts.is_empty() {
            self.invalid.borrow_mut().insert(id);
        }
    }

    pub(super) fn invalidate_all(&self) {
        self.composited.borrow_mut().clear();
        self.all_invalid.set(true);
        self.invalid.borrow_mut().clear();
    }

    pub(super) fn has_declarations(&self) -> bool {
        !self.elements.is_empty()
    }

    /// No animation supplies an animation-origin value.
    pub(super) fn supplies_no_values(&self) -> bool {
        self.values.is_empty() && self.variables.is_empty()
    }

    pub(super) fn blocks_typed_memo(&self) -> bool {
        !self.variables.is_empty() || (self.affects_typed && !self.values.is_empty())
    }

    pub(super) fn supplies_content_visibility(&self) -> bool {
        if self.values.is_empty() {
            return false;
        }
        let index = prop_index("content-visibility").expect("tracked property") as u16;
        self.values
            .values()
            .any(|values| values.iter().any(|(id, _)| *id == index))
    }

    /// The animation-origin value of `name` on `id`, if any.
    pub(super) fn value(&self, id: NodeId, name: &str) -> Option<String> {
        self.target_value((id, None), name)
    }

    /// The animation-origin value of `name` on `id`'s `which`
    /// pseudo-element, if any.
    pub(super) fn pseudo_value(&self, id: NodeId, which: PseudoEl, name: &str) -> Option<String> {
        self.target_value((id, Some(which)), name)
    }

    /// The animation at the top of an additive effect stack publishes its
    /// result once. Its underlying transition must not replace that result
    /// again at the transition origin (Web Animations #applying-the-composited-result).
    pub(super) fn composed_value(&self, target: StyleTarget, name: &str) -> Option<String> {
        let property = prop_index(name)? as u16;
        if self.scripts.get(&target).is_some_and(|bucket| {
            bucket
                .iter()
                .any(|effect| effect.tracks.iter().any(|track| track.property == property))
        }) {
            return self.target_value(target, name);
        }
        self.elements
            .get(&target)?
            .animations
            .iter()
            .any(|animation| {
                animation.track(property).is_some_and(|track| {
                    track
                        .frames
                        .iter()
                        .any(|frame| frame.composition != Composition::Replace)
                })
            })
            .then(|| self.target_value(target, name))
            .flatten()
    }

    fn target_value(&self, target: StyleTarget, name: &str) -> Option<String> {
        if !self.variables.is_empty()
            && name.starts_with("--")
            && self.excluded_variables.get() != Some(target)
        {
            return self.variables.get(&target)?.get(name).cloned();
        }
        if self.values.is_empty() {
            return None;
        }
        let values = self.values.get(&target)?;
        if self.excluded.get() == Some(target) {
            return None;
        }
        let index = prop_index(name)? as u16;
        values
            .iter()
            .find(|(property, _)| *property == index)
            .map(|(_, value)| value.clone())
    }

    pub(super) fn custom_names(&self, target: StyleTarget) -> impl Iterator<Item = &String> {
        self.variables
            .get(&target)
            .into_iter()
            .flat_map(|vars| vars.keys())
    }

    /// Elements with animation-origin values (on themselves or a
    /// pseudo-element) or private rows.
    pub(super) fn origin_elements(&self) -> FxHashSet<NodeId> {
        self.values
            .keys()
            .map(|&(id, _)| id)
            .chain(self.variables.keys().map(|t| t.0))
            .chain(self.private.iter().copied())
            .collect()
    }

    /// Whether `id` must compute an unshared style row: its animated values
    /// change independently of elements with an equal cascade.
    pub(super) fn private_row(&self, id: NodeId) -> bool {
        !self.private.is_empty() && self.private.contains(&id)
    }

    pub(super) fn remove_node(&mut self, node: NodeId) {
        self.composited.get_mut().remove(&node);
        self.compositor_geometry_dirty.remove(&node);
        self.invalid.get_mut().remove(&node);
        for target in std::iter::once(None)
            .chain(PseudoEl::ALL.map(Some))
            .map(|pseudo| (node, pseudo))
        {
            self.elements.remove(&target);
            self.scripts.remove(&target);
            self.variables.remove(&target);
            self.values.remove(&target);
        }
        self.private.remove(&node);
        self.exiting_display.remove(&node);
    }

    /// CSS Animations 1 #animations: an element that left this arena for
    /// another of the group (`Dom::transplant_subtree`) is no longer in the
    /// document, which ends its animations as `display: none` would. Those
    /// neither idle nor finished are canceled (CSS Animations 2
    /// #event-dispatch) at the time of the last sample, and their
    /// `animationcancel` events stay queued here, with the document
    /// timeline that ran them; `remove_node` forgets the rest.
    pub(super) fn cancel_departed(&mut self, departed: &FxHashSet<NodeId>) {
        let targets: Vec<StyleTarget> = self
            .elements
            .keys()
            .copied()
            .filter(|(node, _)| departed.contains(node))
            .collect();
        if targets.is_empty() {
            return;
        }
        self.generation += 1;
        for target in targets {
            if let Some(element) = self.elements.remove(&target) {
                for (index, animation) in element.animations.iter().enumerate() {
                    cancel(
                        &mut self.events,
                        target,
                        animation,
                        self.now,
                        element.tree_order,
                        index,
                    );
                }
            }
        }
    }

    pub(super) fn visit_gc_roots(&self, visit: &mut dyn FnMut(NodeId)) {
        // Pending events target their elements until dispatched.
        for event in &self.events {
            visit(event.event.0);
        }
    }

    pub(super) fn retain_nodes(&mut self, live: &dyn Fn(NodeId) -> bool) {
        self.composited.get_mut().retain(|&id| live(id));
        self.compositor_geometry_dirty.retain(|&id| live(id));
        self.invalid.get_mut().retain(|&id| live(id));
        self.elements.retain(|&(id, _), _| live(id));
        self.scripts.retain(|&(id, _), _| live(id));
        self.variables.retain(|&(id, _), _| live(id));
        self.values.retain(|&(id, _), _| live(id));
        self.private.retain(|&id| live(id));
        self.exiting_display.retain(|&id| live(id));
        self.events.retain(|event| live(event.event.0));
    }

    pub(super) fn retained_bytes(&self) -> usize {
        let value_bytes = |value: &Value| match value {
            Value::Shadows(shadows) => shadows.capacity() * std::mem::size_of::<values::Shadow>(),
            Value::Filters(filters) => filters.capacity() * std::mem::size_of::<values::Filter>(),
            Value::Positions(positions) => positions.capacity() * 8,
            Value::Transform(transform) => transform.retained_bytes(),
            Value::Other(text) => text.capacity(),
            _ => 0,
        };
        let track_bytes = |tracks: &[Track]| {
            tracks
                .iter()
                .map(|track| {
                    std::mem::size_of::<Track>()
                        + value_bytes(&track.underlying)
                        + track
                            .frames
                            .iter()
                            .map(|frame| {
                                std::mem::size_of::<Frame>()
                                    + frame.easing.as_ref().map_or(0, Easing::retained_bytes)
                                    + frame.value.as_ref().map_or(0, value_bytes)
                            })
                            .sum::<usize>()
                })
                .sum::<usize>()
        };
        self.variables
            .values()
            .map(|vars| {
                vars.capacity() * std::mem::size_of::<(String, String)>()
                    + vars
                        .iter()
                        .map(|(name, value)| name.capacity() + value.capacity())
                        .sum::<usize>()
            })
            .sum::<usize>()
            + self.scripts.capacity() * std::mem::size_of::<(StyleTarget, Vec<script::Effect>)>()
            + self
                .scripts
                .values()
                .flatten()
                .map(|effect| effect.bytes() + track_bytes(&effect.tracks))
                .sum::<usize>()
            + self.elements.capacity() * std::mem::size_of::<(StyleTarget, Element)>()
            + (self.composited.borrow().capacity()
                + self.compositor_geometry_dirty.capacity()
                + self.exiting_display.capacity())
                * std::mem::size_of::<NodeId>()
            + self
                .elements
                .values()
                .flat_map(|element| &element.animations)
                .map(|animation| {
                    std::mem::size_of::<Animation>()
                        + animation.name.capacity()
                        + animation.timing.easing.retained_bytes()
                        + track_bytes(&animation.tracks)
                })
                .sum::<usize>()
            + self.values.capacity() * std::mem::size_of::<(StyleTarget, Vec<(u16, String)>)>()
            + self
                .values
                .values()
                .flatten()
                .map(|(_, value)| std::mem::size_of::<(u16, String)>() + value.capacity())
                .sum::<usize>()
            + self.private.capacity() * std::mem::size_of::<NodeId>()
            + self.invalid.borrow().capacity() * std::mem::size_of::<NodeId>()
            + self.events.capacity() * std::mem::size_of::<PendingEvent>()
    }
}

fn outside_animation_view(
    (x, y, w, h): (f64, f64, f64, f64),
    (bx, by, bw, bh): (f64, f64, f64, f64),
) -> bool {
    const MARGIN: f64 = 128.0;
    bx + bw < x - MARGIN || bx > x + w + MARGIN || by + bh < y - MARGIN || by > y + h + MARGIN
}

/// What a frame requires of the presentation for one animated element.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct FrameTarget {
    pub node: NodeId,
    /// Every sampled property only repaints (Gecko's
    /// `KeyframeEffect::CanIgnoreIfNotVisible`): the animation may be
    /// throttled while it cannot be seen.
    pub paint_only: bool,
}

impl Dom {
    /// The `animation-*` declaration of `target` with `var()` substituted:
    /// the element's cascade, or its pseudo-element's (the animation
    /// properties are not inherited).
    fn animation_declaration(&self, target: StyleTarget, property: &str) -> Option<String> {
        match target {
            (id, None) => self
                .cascaded(id, property)
                .map(|value| self.resolve_vars_owned(id, value)),
            (id, Some(which)) => self
                .pseudo_style(id, which, property)
                .map(|value| self.resolve_pseudo_vars(id, which, &value)),
        }
    }

    /// Whether `id`'s `which` pseudo-element declares animations.
    fn pseudo_declares_animation(&self, id: NodeId, which: PseudoEl) -> bool {
        self.cascaded_maps(id)
            .pseudo(which)
            .is_some_and(|map| map.contains_key("animation-name") || map.contains_key("animation"))
    }

    /// CSS Animations 1 #animation-name: the coordinated animation list,
    /// with shorter longhand lists repeated (CSS Values 4 #linked-properties).
    fn animation_specs(&self, target: StyleTarget) -> Vec<Spec> {
        let read = |property: &str| self.animation_declaration(target, property);
        let shorthand = read("animation");
        let names = read("animation-name");
        if shorthand.is_none() && names.is_none() {
            return Vec::new();
        }
        let segments = shorthand
            .as_deref()
            .map(|value| {
                split_top_level_commas(value)
                    .into_iter()
                    .map(Segment::parse)
                    .collect::<Vec<_>>()
            })
            .unwrap_or_default();
        let list = |property: &str| {
            read(property)
                .map(|value| {
                    split_top_level_commas(&value)
                        .into_iter()
                        .map(|item| item.trim().to_ascii_lowercase())
                        .collect::<Vec<_>>()
                })
                .unwrap_or_default()
        };
        let names: Vec<Option<String>> = match names {
            Some(names) => split_top_level_commas(&names)
                .into_iter()
                .map(keyframes_name)
                .collect(),
            None => segments
                .iter()
                .map(|segment| segment.name.as_deref().and_then(keyframes_name))
                .collect(),
        };
        let durations = list("animation-duration");
        let delays = list("animation-delay");
        let easings = list("animation-timing-function");
        let iterations = list("animation-iteration-count");
        let directions = list("animation-direction");
        let fills = list("animation-fill-mode");
        let states = list("animation-play-state");
        let compositions = list("animation-composition");
        let item = |values: &[String], index: usize| {
            (!values.is_empty()).then(|| values[index % values.len()].clone())
        };
        names
            .into_iter()
            .enumerate()
            .filter_map(|(index, name)| {
                let name = name?;
                let segment = segments.get(index % segments.len().max(1));
                let duration = item(&durations, index)
                    .and_then(|value| time(&value))
                    .or_else(|| segment.and_then(|segment| segment.duration))
                    .unwrap_or(0.0)
                    .max(0.0);
                let delay = item(&delays, index)
                    .and_then(|value| time(&value))
                    .or_else(|| segment.and_then(|segment| segment.delay))
                    .unwrap_or(0.0);
                let easing = item(&easings, index)
                    .or_else(|| segment.and_then(|segment| segment.easing.clone()))
                    .and_then(|value| Easing::parse(&value))
                    .unwrap_or(Easing::Bezier(0.25, 0.1, 0.25, 1.0));
                let iterations = item(&iterations, index)
                    .or_else(|| segment.and_then(|segment| segment.iterations.clone()))
                    .and_then(|value| {
                        if value == "infinite" {
                            Some(f64::INFINITY)
                        } else {
                            value
                                .parse::<f64>()
                                .ok()
                                .filter(|n| n.is_finite() && *n >= 0.0)
                        }
                    })
                    .unwrap_or(1.0);
                let direction = match item(&directions, index)
                    .or_else(|| segment.and_then(|segment| segment.direction.clone()))
                    .as_deref()
                {
                    Some("reverse") => Direction::Reverse,
                    Some("alternate") => Direction::Alternate,
                    Some("alternate-reverse") => Direction::AlternateReverse,
                    _ => Direction::Normal,
                };
                let fill = match item(&fills, index)
                    .or_else(|| segment.and_then(|segment| segment.fill.clone()))
                    .as_deref()
                {
                    Some("forwards") => Fill::Forwards,
                    Some("backwards") => Fill::Backwards,
                    Some("both") => Fill::Both,
                    _ => Fill::None,
                };
                let running = item(&states, index)
                    .or_else(|| segment.and_then(|segment| segment.state.clone()))
                    .is_none_or(|state| state != "paused");
                Some(Spec {
                    name,
                    composition: item(&compositions, index)
                        .as_deref()
                        .and_then(Composition::parse)
                        .unwrap_or_default(),
                    timing: Timing {
                        duration,
                        delay,
                        iterations,
                        direction,
                        fill,
                        easing,
                        running,
                    },
                })
            })
            .collect()
    }

    /// CSS Cascade 5 #cascade-origin: important author (and inline)
    /// declarations outrank the animation origin.
    pub(super) fn important_properties(&self, target: StyleTarget) -> FxHashSet<String> {
        let (id, pseudo) = target;
        let mut out = FxHashSet::default();
        if pseudo.is_none()
            && let Some(style) = self.inline_style_attr(id)
        {
            let parsed;
            let declarations = match self.cssom_inline.get(&id) {
                Some(declarations) => declarations,
                None => {
                    parsed = parse_declaration_block(style, self.in_quirks_mode(id));
                    &parsed
                }
            };
            for (name, value, important) in declarations {
                if *important {
                    out.extend(
                        expand_box_shorthand(name, value)
                            .into_iter()
                            .map(|(name, _)| name),
                    );
                }
            }
        }
        let index = self.style_index();
        if let Some(rules) = index.scopes.get(&self.tree_scope(id)) {
            for &rule in self.matched_rules(id).iter() {
                let rule = &rules[rule as usize];
                if rule.starting || rule_pseudo(rule) != pseudo {
                    continue;
                }
                for (name, (important, _)) in &rule.decls {
                    if *important {
                        out.insert(name.clone());
                    }
                }
            }
        }
        out
    }

    /// The computed value of a keyframe declaration on `id` (CSS Animations
    /// 1 #keyframes: keyframe values compute in the element's context),
    /// with `var()` substituted and CSS-wide keywords resolved. `None` means
    /// the underlying value.
    fn keyframe_value(&self, target: StyleTarget, property: &str, raw: &str) -> Option<String> {
        let (id, pseudo) = target;
        let raw = match pseudo {
            _ if pending_shorthand(raw).is_none() => Some(raw.to_owned()),
            None => self.resolve_pending_shorthand(id, property, raw),
            Some(which) => self.resolve_pseudo_pending_shorthand(id, which, property, raw),
        };
        let value = raw.map_or_else(
            || "unset".into(),
            |raw| ComputeView(self).resolve_property_functions(id, pseudo, property, raw),
        );
        let value = properties::resolve_contextual_font_units(
            &ComputeView(self),
            id,
            pseudo,
            property,
            &value,
        )
        .unwrap_or(value);
        let inherited = prop_index(property).is_some_and(|index| PROPS[index].inherited);
        // A tree-abiding pseudo-element inherits from its originating
        // element (CSS Pseudo 4 #treelike).
        let parent = || {
            match pseudo {
                None => self.style_parent(id),
                Some(_) => Some(id),
            }
            .and_then(|parent| self.computed_value_resolved(parent, property))
            .or_else(|| initial_value(property).map(str::to_owned))
        };
        match wide_keyword(&value) {
            Some(WideKeyword::Inherit) => parent(),
            Some(WideKeyword::Initial) => initial_value(property).map(str::to_owned),
            Some(WideKeyword::Unset) if inherited => parent(),
            Some(WideKeyword::Unset) => initial_value(property).map(str::to_owned),
            Some(WideKeyword::Revert) => None,
            // CSS Color 4 #currentcolor-color: `color: currentcolor` is
            // `color: inherit`.
            None if property == "color" && value.trim().eq_ignore_ascii_case("currentcolor") => {
                parent()
            }
            // CSS Fonts 4 #font-size-prop: relative sizes compute against the
            // parent's font size, never the element's own (animated) one.
            None if property == "font-size" => Some(self.font_size_keyframe(target, &value)),
            None => Some(
                ComputeView(self)
                    .physical_background_position(id, pseudo, property, &value)
                    .unwrap_or(value),
            ),
        }
    }

    fn font_size_keyframe(&self, (id, pseudo): StyleTarget, value: &str) -> String {
        let parent = match pseudo {
            None => self.style_parent(id),
            Some(_) => Some(id),
        }
        .filter(|&parent| parent != self.document())
        .map_or(FONT_SIZE_INITIAL, |parent| self.font_px(parent));
        let root = self
            .style_scope_root_element(id)
            .filter(|&root| root != id)
            .map_or(FONT_SIZE_INITIAL, |root| self.font_px(root));
        font_size_px_at(value, parent, root, self.viewport_px)
            .map_or_else(|| value.to_owned(), |px| format!("{px}px"))
    }

    /// The target's computed value without its own animations.
    fn underlying_value(&self, target: StyleTarget, property: &str) -> String {
        let previous = self.animations.excluded.replace(Some(target));
        let value = match target {
            (id, None) if property == "font-size" => Some(format!("{}px", self.font_px(id))),
            (id, None) => self.computed_value_resolved(id, property),
            (id, Some(which)) if property == "font-size" => {
                let parent = self.font_px(id);
                Some(format!(
                    "{}px",
                    self.pseudo_layout_value(id, which, property)
                        .and_then(|value| {
                            font_size_px_at(&value, parent, self.root_font_px(), self.viewport_px)
                        })
                        .unwrap_or(parent)
                ))
            }
            (id, Some(which)) => self.pseudo_layout_value(id, which, property),
        };
        self.animations.excluded.set(previous);
        value
            .or_else(|| initial_value(property).map(str::to_owned))
            .unwrap_or_default()
    }

    fn animation_tracks(
        &self,
        target: StyleTarget,
        name: &str,
        important: &FxHashSet<String>,
        composition: Composition,
        sample_compositor: bool,
    ) -> Vec<Track> {
        let (id, pseudo) = target;
        let index = self.style_index();
        let Some(rule) = index.keyframes.get(name) else {
            return Vec::new();
        };
        let vp = Vp {
            w: self.viewport_px.0,
            h: self.viewport_px.1,
        };
        let easing = |offset: f32| {
            rule.easings
                .iter()
                .find(|(at, _)| *at == offset)
                .and_then(|(_, easing)| Easing::parse(easing))
        };
        let mut tracks: Vec<Track> = Vec::new();
        let mut names = rule.properties.keys().collect::<Vec<_>>();
        names.sort();
        for name in names {
            let physical = self
                .logical_property(id, pseudo, name)
                .unwrap_or_else(|| name.clone());
            if !sampled_property(&physical, pseudo.is_some() || sample_compositor)
                || important.contains(&physical)
            {
                continue;
            }
            let Some(property) = prop_index(&physical) else {
                continue;
            };
            let kind = Kind::of(&physical);
            let mut frames = rule.properties[name]
                .iter()
                .map(|frame| Frame {
                    offset: f64::from(frame.offset),
                    value: self
                        .keyframe_value(target, &physical, &frame.value)
                        .map(|value| Value::parse(self, id, kind, &value, vp)),
                    // A timing function on the 100% keyframe is ignored
                    // (#timing-functions); no interval starts there.
                    easing: easing(frame.offset),
                    composition: frame.composition.unwrap_or(composition),
                })
                .collect::<Vec<_>>();
            // CSS Animations 1 #keyframes: missing 0% and 100% keyframes
            // use the computed (underlying) value.
            if frames.first().is_none_or(|frame| frame.offset > 0.0) {
                frames.insert(
                    0,
                    Frame {
                        offset: 0.0,
                        value: None,
                        easing: easing(0.0),
                        composition: Composition::Replace,
                    },
                );
            }
            if frames.last().is_none_or(|frame| frame.offset < 1.0) {
                frames.push(Frame {
                    offset: 1.0,
                    value: None,
                    easing: None,
                    composition: Composition::Replace,
                });
            }
            // Retained paint groups own the complete transform/opacity stack,
            // including the ordinary style restored outside an effect's fill.
            // Keep that value typed even when every explicit frame replaces it.
            let underlying = if matches!(physical.as_str(), "transform" | "opacity")
                || frames
                    .iter()
                    .any(|frame| frame.value.is_none() || frame.composition != Composition::Replace)
            {
                Value::parse(
                    self,
                    id,
                    kind,
                    &self.underlying_value(target, &physical),
                    vp,
                )
            } else {
                Value::Other(String::new())
            };
            if let Some(track) = tracks
                .iter_mut()
                .find(|track| track.property == property as u16)
            {
                // Two logical names mapping to one physical property: the
                // later name (in sorted order) replaces the earlier.
                track.frames = frames;
                track.underlying = underlying;
            } else {
                tracks.push(Track {
                    property: property as u16,
                    kind,
                    frames,
                    underlying,
                });
            }
        }
        tracks
    }

    fn subtree_has_svg(&self, id: NodeId) -> bool {
        let mut stack = vec![id];
        while let Some(node) = stack.pop() {
            if self.tag_name(node) == Some("svg") {
                return true;
            }
            self.push_composed_children(node, &mut stack);
        }
        false
    }

    fn spec_needs_composition(&self, spec: &Spec) -> bool {
        spec.composition != Composition::Replace
            || self
                .style_index()
                .keyframes
                .get(&spec.name)
                .is_some_and(|rule| {
                    rule.properties
                        .values()
                        .flatten()
                        .any(|frame| frame.composition.is_some_and(|c| c != Composition::Replace))
                })
    }

    /// Whether a style-origin animation applies a value or may still change
    /// one. Such a document keeps a live page actor: only the actor samples
    /// the animation origin, so a static presentation re-laid out by a
    /// frontend (images, viewport) would lose it.
    pub(crate) fn css_animations_keep_alive(&self) -> bool {
        !self.animations.supplies_no_values()
            || self.animations.elements.values().any(|element| {
                element.animations.iter().any(|animation| {
                    !animation.tracks.is_empty()
                        && animation.controller.is_none()
                        && animation.hold.is_none()
                        && animation.phase != Phase::After
                })
            })
    }

    /// Whether the document declares a style-origin animation at all,
    /// before its first rendering update (and therefore before any sample).
    pub(crate) fn css_animations_declared(&self) -> bool {
        let index = self.style_index();
        let sampled = |name: &str, pseudo: bool| {
            index.keyframes.get(name).is_some_and(|rule| {
                rule.properties
                    .keys()
                    .any(|property| sampled_property(property, pseudo))
            })
        };
        if !index.keyframes.keys().any(|name| sampled(name, true)) {
            return false;
        }
        self.composed_descendants(self.document())
            .into_iter()
            .any(|id| {
                self.tag_name(id).is_some()
                    && self.animation_targets(id).into_iter().any(|target| {
                        self.animation_specs(target).iter().any(|spec| {
                            sampled(
                                &spec.name,
                                target.1.is_some() || self.spec_needs_composition(spec),
                            )
                        })
                    })
            })
    }

    /// `id` and those of its pseudo-elements that are generated and declare
    /// animations (CSS Animations 1 #animations applies to both).
    fn animation_targets(&self, id: NodeId) -> Vec<StyleTarget> {
        let mut targets = vec![(id, None)];
        if let Some(tag) = self.tag_name(id) {
            // One lookup per element, including pages with thousands
            // of unanimated siblings and a single keyframe animation.
            let maps = self.cascaded_maps(id);
            targets.extend(
                PseudoEl::candidates(tag)
                    .filter(|&which| {
                        maps.pseudo(which).is_some_and(|map| {
                            map.contains_key("animation-name") || map.contains_key("animation")
                        }) && self.pseudo_generated(id, which)
                    })
                    .map(|which| (id, Some(which))),
            );
        }
        targets
    }

    /// The elements whose style-origin animations change with time, for
    /// frame scheduling: running animations in their active phase.
    pub(crate) fn css_animation_frame_targets(&self) -> Vec<FrameTarget> {
        self.animations
            .elements
            .iter()
            .filter_map(|(&(node, pseudo), element)| {
                let composited =
                    pseudo.is_none() && self.animations.composited.borrow().contains(&node);
                let mut active = element
                    .animations
                    .iter()
                    .filter(|animation| {
                        animation.controller.is_none()
                            && animation.hold.is_none()
                            && animation.phase == Phase::Active
                            && animation.tracks.iter().any(|track| {
                                !composited
                                    || !matches!(
                                        PROPS[usize::from(track.property)].name,
                                        "transform" | "opacity"
                                    )
                            })
                    })
                    .peekable();
                active.peek()?;
                // A pseudo-element's box style is rebuilt by layout.
                let paint_only = pseudo.is_none()
                    && active.all(|animation| {
                        animation
                            .tracks
                            .iter()
                            .filter(|track| {
                                !composited
                                    || !matches!(
                                        PROPS[usize::from(track.property)].name,
                                        "transform" | "opacity"
                                    )
                            })
                            .all(|track| {
                                paint_only(PROPS[usize::from(track.property)].name)
                                    && !(element.svg
                                        && svg_dependent(PROPS[usize::from(track.property)].name))
                            })
                    });
                Some(FrameTarget { node, paint_only })
            })
            .collect()
    }

    /// A retained paint group can advance independently of the page actor.
    pub(crate) fn has_playing_composited_animation(&self) -> bool {
        self.animations.composited.borrow().iter().any(|&node| {
            self.animations
                .elements
                .get(&(node, None))
                .is_some_and(|element| {
                    element.animations.iter().any(|animation| {
                        animation.controller.is_none()
                            && animation.hold.is_none()
                            && animation.phase == Phase::Active
                            && animation.tracks.iter().any(|track| {
                                matches!(
                                    PROPS[usize::from(track.property)].name,
                                    "transform" | "opacity"
                                )
                            })
                    })
                })
        })
    }

    /// HTML #the-canvas-element, #update-the-rendering. A 2D context's
    /// drawing and readback continue normally. Coalesce pixel-only damage
    /// while the replaced box is outside the viewport. WebGL and transferred
    /// frames have their own presentation semantics.
    pub(crate) fn update_canvas_visibility(
        &mut self,
        view: (f64, f64, f64, f64),
        rect: &dyn Fn(NodeId) -> Option<(f64, f64, f64, f64)>,
    ) -> bool {
        let mut resume = Vec::new();
        for (&node, canvas) in self.canvases.borrow_mut().iter_mut() {
            if canvas.webgl || canvas.sizing != crate::canvas::Sizing::Attributes {
                continue;
            }
            let outside = rect(node).is_some_and(|bounds| outside_animation_view(view, bounds))
                && self.animation_box_invisible(node, view, rect, true);
            if canvas.set_outside_view(outside) {
                resume.push(node);
            }
        }
        for &node in &resume {
            self.replaced_pixels_changed(node);
        }
        !resume.is_empty()
    }

    pub(crate) fn has_svg_animations(&self) -> bool {
        self.animations
            .elements
            .values()
            .any(|el| el.svg_viewport.is_some())
    }

    pub(crate) fn svg_animation_offscreen(&self, node: NodeId) -> bool {
        self.animations
            .elements
            .get(&(node, None))
            .is_some_and(|el| el.offscreen && el.svg_epoch == self.epoch)
            && !self.has_script_animation(node)
    }

    /// CSS Color 4 #transparency: a zero-opacity box composites its whole
    /// group as transparent, even if descendants transform or overflow.
    /// A top-layer box escapes its ancestors (CSS Position 4 #top-styling).
    fn transparent_ancestor(&self, mut node: NodeId) -> bool {
        while !self.in_top_layer(node) {
            let Some(parent) = self.parent_flat(node) else {
                break;
            };
            node = parent;
            if self.tag_name(node).is_some()
                && self
                    .computed_value_resolved(node, "opacity")
                    .and_then(|value| parse_alpha(value.trim()))
                    .is_some_and(|opacity| opacity <= 0.)
                && self.generates_principal_box(node)
                && !self.animations.elements.contains_key(&(node, None))
                && !self.has_script_animation(node)
                && self.transitions.value(node, "opacity").is_none()
            {
                return true;
            }
        }
        false
    }

    /// SVG 2 #TermOutermostSVGElement, #OverflowAndClipProperties and
    /// #UseShadowTree. A distant clipped image can defer its internal
    /// graphics. A transform on the viewport itself could bring it back
    /// into view, so require a transparent ancestor in that case.
    /// Script-observed CSS animations have their own clock, but can defer
    /// presentation on exactly the same terms.
    pub(crate) fn update_svg_animation_visibility(
        &mut self,
        view: (f64, f64, f64, f64),
        rect: &dyn Fn(NodeId) -> Option<(f64, f64, f64, f64)>,
    ) -> bool {
        let mut roots = FxHashMap::default();
        let mut changes = Vec::new();
        for (&(node, _), element) in &self.animations.elements {
            let Some(root) = element.svg_viewport else {
                continue;
            };
            // Reject visible roots before allocating, reading styles or
            // walking ancestors. The margin lets scrolling start paint early.
            let distant = rect(root).is_some_and(|bounds| outside_animation_view(view, bounds))
                && *roots.entry((root, node == root)).or_insert_with(|| {
                    self.transparent_ancestor(root)
                        || (node != root
                            && ["overflow-x", "overflow-y"].iter().all(|axis| {
                                self.cascaded(root, axis).is_none_or(|value| {
                                    matches!(value.trim(), "hidden" | "scroll" | "clip" | "auto")
                                })
                            })
                            && self.animation_box_invisible(root, view, rect, true))
                });
            let offscreen = distant && self.svg_animation_is_local(node, root);
            if offscreen != element.offscreen || (!offscreen && element.deferred) {
                changes.push((node, offscreen));
            }
        }
        // A CSSAnimation can be waiting for a distant iteration boundary
        // without having sampled another value while it was offscreen.
        // Give it a rendering opportunity as soon as it comes back.
        let returned = changes.iter().any(|&(_, offscreen)| !offscreen);
        let mut resume = Vec::new();
        for (node, offscreen) in changes {
            let element = self.animations.elements.get_mut(&(node, None)).unwrap();
            element.offscreen = offscreen;
            if !offscreen && std::mem::take(&mut element.deferred) {
                resume.push(node);
            }
        }
        // A paused or filled effect can have the same value at the next
        // sample. Release its pending image even without another change.
        self.invalidate_animation_layout(&resume);
        returned
    }

    /// Gecko `KeyframeEffect::CanThrottleIfNotVisible` for a paint-only
    /// animated element: nothing it paints can currently be seen, because
    /// it is in a `visibility: hidden` subtree without visible descendants,
    /// under a non-animated `opacity: 0` group, or scrolled out of `view`
    /// (the viewport in document CSS px, with a margin for ink overflow such
    /// as glows). `rect` gives retained border boxes in the same space.
    /// Anything that can move content relative to the page scroll (fixed or
    /// sticky positioning, transforms, scrolled inner containers) or lacks a
    /// box counts as visible.
    pub(crate) fn css_animation_invisible(
        &self,
        node: NodeId,
        view: (f64, f64, f64, f64),
        rect: &dyn Fn(NodeId) -> Option<(f64, f64, f64, f64)>,
    ) -> bool {
        self.animation_box_invisible(node, view, rect, false)
    }

    fn animation_box_invisible(
        &self,
        node: NodeId,
        view: (f64, f64, f64, f64),
        rect: &dyn Fn(NodeId) -> Option<(f64, f64, f64, f64)>,
        replaced: bool,
    ) -> bool {
        const LIMIT: usize = 512;
        let hidden = |id: NodeId| {
            self.computed_value_resolved(id, "visibility")
                .is_some_and(|value| matches!(value.trim(), "hidden" | "collapse"))
        };
        let subtree = |id: NodeId| {
            let mut out = Vec::new();
            let mut stack = vec![id];
            while let Some(node) = stack.pop() {
                if out.len() > LIMIT {
                    return None;
                }
                if self.tag_name(node).is_some() {
                    out.push(node);
                    self.push_composed_children(node, &mut stack);
                    if self.tag_name(node) == Some("slot") {
                        stack.extend(self.flat_slot_nodes(node));
                    }
                }
            }
            Some(out)
        };
        // Gecko nsIFrame::IsVisibleOrMayHaveVisibleDescendants.
        if hidden(node) && subtree(node).is_some_and(|nodes| nodes.into_iter().all(hidden)) {
            return true;
        }
        let mut moving = false;
        let mut current = Some(node);
        while let Some(id) = current {
            if self.tag_name(id).is_some() {
                // CanOptimizeAwayDueToOpacity: the root of an opacity:0 group
                // that cannot become visible by its own animation.
                let transparent = self
                    .computed_value_resolved(id, "opacity")
                    .and_then(|value| parse_alpha(value.trim()))
                    .is_some_and(|opacity| opacity <= 0.0);
                let compositor = || {
                    self.css_animation_definitions(id).iter().any(|definition| {
                        definition.keyframes.iter().any(|frame| {
                            frame.opacity.is_some()
                                || frame.transform.is_some()
                                || frame.top.is_some()
                        })
                    })
                };
                if transparent && !compositor() && self.transitions.value(id, "opacity").is_none() {
                    return true;
                }
                let position = self.computed_value_resolved(id, "position");
                moving |= matches!(position.as_deref().map(str::trim), Some("fixed" | "sticky"))
                    || self
                        .computed_value_resolved(id, "transform")
                        .is_some_and(|value| value.trim() != "none")
                    || (replaced
                        && ["translate", "scale", "rotate", "filter"]
                            .iter()
                            .any(|name| {
                                self.computed_value_resolved(id, name)
                                    .is_some_and(|value| value.trim() != "none")
                            }))
                    || compositor()
                    || (id != node
                        && (self.scroll_metric(id, 0).unwrap_or(0.0) != 0.0
                            || self.scroll_metric(id, 1).unwrap_or(0.0) != 0.0));
            }
            current = self.parent_flat(id);
        }
        if moving {
            return false;
        }
        // The caller already checked the replaced box. Its clipped contents
        // need no descendant walk or separate CSS boxes.
        if replaced {
            return true;
        }
        // nsIFrame::IsScrolledOutOfView, with border boxes standing in for
        // ink overflow rectangles.
        let Some(nodes) = subtree(node) else {
            return false;
        };
        let mut boxes = nodes.into_iter().filter_map(rect).peekable();
        if boxes.peek().is_none() {
            return false;
        }
        boxes.all(|bounds| outside_animation_view(view, bounds))
    }

    /// Web Animations 1 #document-timelines: the time origin of this
    /// document's default timeline on the `performance::now_ms` clock.
    pub(crate) fn set_document_timeline_origin(&mut self, origin_ms: f64) {
        if origin_ms.is_finite() {
            self.animations.origin_ms = Some(origin_ms);
        }
    }

    /// The default document timeline's origin, once a page actor drives it.
    pub(crate) fn document_timeline_origin(&self) -> Option<f64> {
        self.animations.origin_ms
    }

    /// The start time and held current time (document timeline seconds) of
    /// `id`'s `occurrence`-th animation named `name`, as last sampled. Web
    /// Animations 1 #playing-an-animation-section: a new or resumed
    /// animation's start time is the ready time minus its hold time, which
    /// this actor resolves at the sample after its style was computed; a
    /// paused animation holds its current time instead.
    pub(crate) fn css_animation_clock(
        &self,
        id: NodeId,
        name: &str,
        occurrence: usize,
    ) -> Option<(f64, Option<f64>)> {
        self.animations
            .elements
            .get(&(id, None))?
            .animations
            .iter()
            .filter(|animation| animation.name == name)
            .nth(occurrence)
            .map(|animation| (animation.start, animation.hold))
    }

    /// The next timeline time (seconds) at which a running animation changes
    /// phase: its effect starts or ends, so values and events change even
    /// without per-frame sampling.
    pub(crate) fn css_animation_next_change(&self) -> Option<f64> {
        let now = self.animations.now;
        self.animations
            .elements
            .values()
            .flat_map(|element| &element.animations)
            .filter(|animation| animation.controller.is_none() && animation.hold.is_none())
            .filter_map(|animation| {
                let local = animation.current(now);
                let timing = &animation.timing;
                let before_active = timing.delay.min(timing.end()).max(0.0);
                let active_after = (timing.delay + timing.active_duration())
                    .min(timing.end())
                    .max(0.0);
                [before_active, active_after]
                    .into_iter()
                    .find(|boundary| *boundary > local && boundary.is_finite())
                    .map(|boundary| animation.start + boundary)
            })
            .min_by(f64::total_cmp)
    }

    /// Changes to the set of animations or their phases since the caller's
    /// last look, for scheduling caches.
    pub(crate) fn css_animation_generation(&self) -> u64 {
        self.animations.generation
    }

    /// Take the presentation work produced by sampling since the last call:
    /// whether values changed that only need the retained fragments
    /// repainted (`layout2::repaint_graphical`), and whether values changed
    /// that need style and layout again.
    pub(crate) fn take_css_animation_updates(&mut self) -> (bool, bool) {
        (
            std::mem::take(&mut self.animations.paint_pending),
            std::mem::take(&mut self.animations.layout_pending),
        )
    }

    pub(crate) fn css_animation_events_pending(&self) -> bool {
        !self.animations.events.is_empty()
    }

    /// CSS Animations 2 #event-dispatch, ordered by scheduled time, then
    /// tree order and position in `animation-name` (Web Animations
    /// #animation-frame-loop, CSS Animations 2 #animation-composite-order).
    #[cfg(test)]
    pub(crate) fn take_css_animation_events(&mut self) -> Vec<AnimationEvent> {
        self.take_css_animation_events_for_script()
            .into_iter()
            .map(|r| r.0)
            .collect()
    }

    /// Web Animations #animation-frame-loop. Event times are offsets
    /// from this sample. The Window converts them to its own timeline
    /// before merging with script playback and other CSS event records.
    pub(crate) fn take_css_animation_events_for_script(
        &mut self,
    ) -> Vec<(AnimationEvent, f64, u64, usize)> {
        let mut events = std::mem::take(&mut self.animations.events);
        events.sort_by(|a, b| {
            a.time
                .total_cmp(&b.time)
                .then(a.tree_order.cmp(&b.tree_order))
                .then(a.index.cmp(&b.index))
        });
        let now = self.animations.now;
        events
            .into_iter()
            .map(|e| {
                (
                    e.event,
                    (e.time - now) * 1000.,
                    e.index as u64,
                    e.tree_order,
                )
            })
            .collect()
    }

    /// CSS Transitions 1 #starting. When a seek or cancellation and
    /// a restyle share a sample, an endpoint must see the previous
    /// declarative stack at its current time, without a retired script
    /// value. New CSS animation declarations are matched afterwards.
    pub(super) fn refresh_pending_animation_sample(&mut self, now: f64) {
        if !self.animations.script_dirty || self.animations.values.is_empty() {
            return;
        }
        let values = self.sample_animations(&self.animations.elements, now);
        if values != self.animations.values {
            self.apply_animation_values(values);
        }
    }

    // CSS Transforms 1 #transform-rendering. Between two non-none
    // transforms the generated box keeps its stacking context and containing
    // block. Only its final transform and the resulting overflow can change.
    fn generated_transform(which: PseudoEl, values: &[(u16, String)]) -> bool {
        matches!(which, PseudoEl::Before | PseudoEl::After)
            && matches!(values, [(property, value)]
                if PROPS[usize::from(*property)].name == "transform"
                    && !value.is_empty() && value != "none")
    }

    pub(crate) fn has_generated_transform_sample(&self, id: NodeId, which: PseudoEl) -> bool {
        self.animations
            .values
            .get(&(id, Some(which)))
            .is_some_and(|values| Self::generated_transform(which, values))
    }

    /// Sample every CSS animation on the document timeline.
    pub(crate) fn update_css_animations(&mut self, seconds: f64) {
        self.flush_css_removals();
        if !self.animations.defer_compositor_layout {
            let dirty: Vec<_> = self.animations.compositor_geometry_dirty.drain().collect();
            if !dirty.is_empty() {
                self.layout_presentation_epoch = self.layout_presentation_epoch.wrapping_add(1);
                self.invalidate_transition_layout(&dirty);
                self.unattributed_geometry_change();
                self.dirty_attributed = false;
                self.animations.layout_pending = true;
            }
        }
        self.flush_style_invalidations();
        let now = seconds.max(self.animations.now);
        let stamp = (
            self.style_epoch,
            self.style_value_epoch,
            crate::font_system::page_font_epoch(),
        );
        let full =
            self.animations.stamp != Some(stamp) || self.animations.all_invalid.replace(false);
        if full {
            self.animations.composited.get_mut().clear();
        }
        let invalid = std::mem::take(self.animations.invalid.get_mut());
        let script_dirty = std::mem::take(&mut self.animations.script_dirty);
        if !full
            && !script_dirty
            && invalid.is_empty()
            && (self.animations.elements.is_empty() || now == self.animations.now)
        {
            self.animations.now = now;
            return;
        }
        let diagnostic = casc_diag_on().then(std::time::Instant::now);
        let mut elements = std::mem::take(&mut self.animations.elements);
        let mut events = std::mem::take(&mut self.animations.events);
        if full || !invalid.is_empty() || script_dirty {
            self.resolve_script_effects(full, &invalid);
        }
        if full || !invalid.is_empty() {
            let keyframes = !self.style_index().keyframes.is_empty();
            self.animations.keyframes.set(keyframes);
            let candidates: Vec<NodeId> = if full {
                let mut candidates = if keyframes {
                    self.composed_descendants(self.document())
                } else {
                    Vec::new()
                };
                candidates.extend(elements.keys().map(|&(id, _)| id));
                // Also retire the private row of a script's last detached
                // effect, even when a simultaneous stylesheet edit makes
                // this a full rescan with no CSS keyframes left.
                candidates.extend(self.animations.private.iter().copied());
                candidates.sort_unstable();
                candidates.dedup();
                candidates
            } else {
                invalid.into_iter().collect()
            };
            self.rescan_animations(&mut elements, &mut events, candidates, keyframes, now);
            self.animations.stamp = Some(stamp);
        }
        for (&(id, pseudo), element) in elements.iter_mut() {
            if pseudo.is_none() && element.svg_epoch != self.epoch {
                element.svg = self.subtree_has_svg(id);
                element.svg_viewport = self.svg_outermost(id).filter(|&root| {
                    element
                        .animations
                        .iter()
                        .flat_map(|a| &a.tracks)
                        .all(|track| {
                            let name = PROPS[usize::from(track.property)].name;
                            if root == id {
                                matches!(name, "transform" | "opacity")
                            } else {
                                svg_image_property(name)
                            }
                        })
                });
                element.offscreen = false;
                element.svg_epoch = self.epoch;
            }
        }
        self.advance_animations(&mut elements, &mut events, now);
        let mut values = self.sample_animations(&elements, now);
        self.update_animation_display(&mut elements, &mut events, &mut values, now);
        self.animations.elements = elements;
        self.animations.events = events;
        self.animations.now = now;
        self.apply_animation_values(values);
        if let Some(started) = diagnostic
            && started.elapsed().as_millis() > 2
        {
            eprintln!(
                "DIAGANIM total={}ms elements={} values={}",
                started.elapsed().as_millis(),
                self.animations.elements.len(),
                self.animations.values.len()
            );
        }
    }

    /// CSS Animations 1 #animations: (re)build the animations of the
    /// elements whose style may have changed, and of their pseudo-elements.
    /// Existing animations are matched by name from the end of the new list
    /// and keep their start time.
    fn rescan_animations(
        &mut self,
        elements: &mut FxHashMap<StyleTarget, Element>,
        events: &mut Vec<PendingEvent>,
        candidates: Vec<NodeId>,
        keyframes: bool,
        now: f64,
    ) {
        let mut participation = FxHashMap::default();
        let mut tree_order: Option<FxHashMap<NodeId, usize>> = None;
        for id in candidates {
            let element = keyframes && self.is_valid(id) && self.tag_name(id).is_some();
            let mut targets = if element {
                self.animation_targets(id)
            } else {
                vec![(id, None)]
            };
            // A pseudo-element whose animations stop (or which is no longer
            // generated) cancels them.
            for pseudo in PseudoEl::ALL {
                if elements.contains_key(&(id, Some(pseudo)))
                    && !targets.contains(&(id, Some(pseudo)))
                {
                    targets.push((id, Some(pseudo)));
                }
            }
            for target in targets {
                let generated = target.1.is_none_or(|which| {
                    self.pseudo_declares_animation(id, which) && self.pseudo_generated(id, which)
                });
                let mut specs = Vec::new();
                if element && generated {
                    let index = self.style_index();
                    specs = self
                        .animation_specs(target)
                        .into_iter()
                        .filter(|spec| index.keyframes.contains_key(&spec.name))
                        .collect::<Vec<_>>();
                    // CSS Animations 2 #owning-element-section. An
                    // effect hiding an otherwise rendered box must not
                    // cancel itself. Conversely a display keyframe can
                    // keep an exit visible over display:none. Check its
                    // actual sample once all tracks have been built.
                    if !specs.is_empty()
                        && !transitions::participates_with(
                            ComputeView(&*self),
                            id,
                            &mut participation,
                            |node| {
                                if self.animations.value(node, "display").is_some()
                                    && !self.underlying_display_none(node)
                                {
                                    return true;
                                }
                                let supplies_display = |spec: &Spec| {
                                    index
                                        .keyframes
                                        .get(&spec.name)
                                        .is_some_and(|r| r.properties.contains_key("display"))
                                        && spec.timing.progress(0.).is_some()
                                };
                                let candidate = if node == id && target.1.is_none() {
                                    specs.iter().any(supplies_display)
                                } else {
                                    self.animation_specs((node, None))
                                        .iter()
                                        .any(supplies_display)
                                };
                                candidate
                                    && !self.important_properties((node, None)).contains("display")
                            },
                        )
                    {
                        specs.clear();
                    }
                }
                self.rescan_target(elements, events, target, specs, &mut tree_order, now);
            }
        }
    }

    fn underlying_display_none(&self, id: NodeId) -> bool {
        ComputeView(self).display_with_effects(id, false).as_deref() == Some("none")
    }

    /// CSS Display 4 #display-animation. The common visible case needs
    /// no ancestor invalidations. At an exit boundary retire the subtree
    /// after all its animations have advanced to the same sample, so
    /// completed effects keep their end events.
    fn update_animation_display(
        &mut self,
        elements: &mut FxHashMap<StyleTarget, Element>,
        events: &mut Vec<PendingEvent>,
        values: &mut FxHashMap<StyleTarget, Vec<(u16, String)>>,
        now: f64,
    ) {
        let display = prop_index("display").expect("tracked property") as u16;
        let mut previous = std::mem::take(&mut self.animations.exiting_display);
        let mut roots = Vec::new();
        for (&(id, pseudo), props) in values.iter() {
            if pseudo.is_some() {
                continue;
            }
            let Some((_, value)) = props.iter().find(|(p, _)| *p == display) else {
                continue;
            };
            previous.remove(&id);
            if self.underlying_display_none(id) {
                if value != "none" {
                    self.animations.exiting_display.insert(id);
                } else if elements.contains_key(&(id, None)) {
                    roots.push(id);
                }
            }
        }
        roots.extend(
            previous
                .into_iter()
                .filter(|&id| self.is_valid(id) && self.underlying_display_none(id)),
        );
        roots.retain(|&id| {
            self.transitions
                .value(id, "display")
                .is_none_or(|v| v == "none")
        });
        if roots.is_empty() {
            return;
        }
        let mut hidden = FxHashSet::default();
        while let Some(id) = roots.pop() {
            if hidden.insert(id) {
                self.push_composed_children(id, &mut roots);
                self.transitions.invalidate(id);
            }
        }
        let retired = elements
            .keys()
            .copied()
            .filter(|(id, _)| hidden.contains(id))
            .collect::<Vec<_>>();
        if !retired.is_empty() {
            for target in retired {
                self.rescan_target(elements, events, target, Vec::new(), &mut None, now);
            }
            // Script-created effects survive a CSS animation leaving
            // its owner. Recompose without the canceled declarations.
            *values = self.sample_animations(elements, now);
        }
    }

    fn privatize_animation_style(&mut self, (id, pseudo): StyleTarget) {
        // Animated values must not be shared with equal cascades: retire
        // the element's (possibly shared) rows before its first sample. A
        // pseudo-element's style is computed for its own box, never shared.
        if pseudo.is_none() && self.animations.private.insert(id) {
            let mut cache = self.computed_cache.borrow_mut();
            let mut stack = vec![id];
            while let Some(node) = stack.pop() {
                cache.1.remove_node(node);
                self.push_composed_children(node, &mut stack);
            }
        }
    }

    /// Rebuild one target's animations from its current `specs`.
    fn rescan_target(
        &mut self,
        elements: &mut FxHashMap<StyleTarget, Element>,
        events: &mut Vec<PendingEvent>,
        target: StyleTarget,
        specs: Vec<Spec>,
        tree_order: &mut Option<FxHashMap<NodeId, usize>>,
        now: f64,
    ) {
        let (id, pseudo) = target;
        let previous = elements.remove(&target);
        let order = previous.as_ref().map_or(0, |element| element.tree_order);
        let mut old = previous.map(|element| element.animations);
        if specs.is_empty() {
            if let Some(old) = old {
                self.animations.generation += 1;
                for (index, animation) in old.iter().enumerate() {
                    cancel(events, target, animation, now, order, index);
                }
            }
            if pseudo.is_none()
                && !self.has_script_animation(id)
                && self.animations.private.remove(&id)
            {
                self.computed_cache.borrow_mut().1.remove_node(id);
            }
            return;
        }
        let order = *tree_order
            .get_or_insert_with(|| {
                self.composed_descendants(self.document())
                    .into_iter()
                    .enumerate()
                    .map(|(order, node)| (node, order))
                    .collect()
            })
            .get(&id)
            .unwrap_or(&usize::MAX);
        self.privatize_animation_style(target);
        let important = self.important_properties(target);
        // Any additive effect requires the entire property stack, including
        // otherwise composited properties, to be sampled together. Retain
        // the existing compositor path for ordinary replace animations.
        let sample_compositor = self.has_script_animation(id)
            || specs.iter().any(|spec| {
                self.spec_needs_composition(spec)
                    || self
                        .style_index()
                        .keyframes
                        .get(&spec.name)
                        .is_some_and(|rule| {
                            rule.properties.contains_key("transform")
                                || rule.properties.contains_key("opacity")
                        })
            });
        let mut built: Vec<Option<Animation>> = (0..specs.len()).map(|_| None).collect();
        for (index, spec) in specs.iter().enumerate().rev() {
            let existing = old.as_mut().and_then(|old| {
                old.iter()
                    .rposition(|animation| animation.name == spec.name)
                    .map(|position| old.remove(position))
            });
            let tracks = self.animation_tracks(
                target,
                &spec.name,
                &important,
                spec.composition,
                sample_compositor || existing.as_ref().is_some_and(|a| a.controller.is_some()),
            );
            built[index] = Some(match existing {
                Some(mut animation) => {
                    if let Some(controller) = &mut animation.controller {
                        controller.refresh = true;
                    }
                    // Changed animation properties apply as if they had
                    // been specified from the start; the play state
                    // pauses or resumes the current time.
                    match (animation.hold, spec.timing.running) {
                        (None, false) => animation.hold = Some(now - animation.start),
                        (Some(hold), true) => {
                            animation.start = now - hold;
                            animation.hold = None;
                        }
                        _ => {}
                    }
                    animation.timing = spec.timing.clone();
                    animation.composition = spec.composition;
                    animation.tracks = tracks;
                    animation
                }
                None => {
                    self.animations.generation += 1;
                    Animation {
                        controller: None,
                        composition: spec.composition,
                        name: spec.name.clone(),
                        timing: spec.timing.clone(),
                        start: now,
                        hold: (!spec.timing.running).then_some(0.0),
                        phase: Phase::Idle,
                        iteration: 0.0,
                        tracks,
                    }
                }
            });
        }
        for (index, animation) in old.unwrap_or_default().iter().enumerate() {
            self.animations.generation += 1;
            cancel(events, target, animation, now, order, index);
        }
        elements.insert(
            target,
            Element {
                animations: built.into_iter().flatten().collect(),
                tree_order: order,
                svg: false,
                svg_epoch: u64::MAX,
                svg_viewport: None,
                offscreen: false,
                deferred: false,
            },
        );
    }

    /// CSS Animations 2 #event-dispatch: compare each animation's phase and
    /// current iteration with the previous frame's.
    fn advance_animations(
        &mut self,
        elements: &mut FxHashMap<StyleTarget, Element>,
        events: &mut Vec<PendingEvent>,
        now: f64,
    ) {
        let mut stacking_changed = Vec::new();
        for (&target, element) in elements.iter_mut() {
            let (id, _) = target;
            for (index, animation) in element.animations.iter_mut().enumerate() {
                if animation.controller.is_some() {
                    continue;
                }
                let local = animation.current(now);
                let timing = &animation.timing;
                let phase = timing.phase(local);
                let iteration = timing
                    .progress(local)
                    .map_or(0.0, |(_, iteration)| iteration);
                let previous = animation.phase;
                let at = |offset: f64| {
                    if animation.hold.is_some() {
                        now
                    } else {
                        animation.start + offset
                    }
                };
                let mut push = |kind: &'static str, elapsed: f64, time: f64| {
                    events.push(PendingEvent {
                        event: (
                            id,
                            animation.name.clone(),
                            kind,
                            elapsed,
                            pseudo_selector(target),
                        ),
                        time,
                        tree_order: element.tree_order,
                        index,
                    });
                };
                let start = at(timing.delay.max(0.0));
                let end = at(timing.end());
                match (previous, phase) {
                    (Phase::Idle | Phase::Before, Phase::Active) => {
                        push("animationstart", timing.interval_start(), start)
                    }
                    (Phase::Idle | Phase::Before, Phase::After) => {
                        push("animationstart", timing.interval_start(), start);
                        push("animationend", timing.interval_end(), end);
                    }
                    (Phase::Active, Phase::Before) => {
                        push("animationend", timing.interval_start(), start)
                    }
                    (Phase::Active, Phase::Active) if iteration != animation.iteration => {
                        // CSS Animations 2 #animation-iteration-elapsed-time.
                        let boundary = if animation.iteration > iteration {
                            iteration + 1.0
                        } else {
                            iteration
                        };
                        let elapsed = boundary * timing.duration;
                        push("animationiteration", elapsed, at(timing.delay + elapsed));
                    }
                    (Phase::Active, Phase::After) => {
                        push("animationend", timing.interval_end(), end)
                    }
                    (Phase::After, Phase::Active) => {
                        push("animationstart", timing.interval_end(), end)
                    }
                    (Phase::After, Phase::Before) => {
                        push("animationstart", timing.interval_end(), end);
                        push("animationend", timing.interval_start(), start);
                    }
                    _ => {}
                }
                if previous != phase {
                    self.animations.generation += 1;
                    if !matches!(timing.fill, Fill::Forwards | Fill::Both)
                        && (previous == Phase::After) != (phase == Phase::After)
                        && animation.tracks.iter().any(|track| {
                            matches!(
                                PROPS[usize::from(track.property)].name,
                                "transform" | "opacity"
                            )
                        })
                    {
                        // An implicit will-change property disappears at
                        // this boundary. Rebuild paint ordering/containing
                        // blocks once, even if the endpoint equals the
                        // ordinary computed value. Per-frame samples still
                        // use the retained group without layout.
                        stacking_changed.push(id);
                    }
                }
                animation.phase = phase;
                animation.iteration = iteration;
            }
        }
        if !stacking_changed.is_empty() {
            stacking_changed.sort_unstable();
            stacking_changed.dedup();
            for &node in &stacking_changed {
                self.computed_cache.borrow_mut().1.clear_node(node);
            }
            self.layout_presentation_epoch = self.layout_presentation_epoch.wrapping_add(1);
            self.invalidate_transition_layout(&stacking_changed);
            self.unattributed_geometry_change();
            self.dirty_attributed = false;
            self.animations.layout_pending = true;
        }
    }

    /// The animation origin of every animated element at `now`. CSS
    /// Animations 1 #animations: the animation last in `animation-name`
    /// that has an effect on a property wins.
    fn sample_animations(
        &self,
        elements: &FxHashMap<StyleTarget, Element>,
        now: f64,
    ) -> FxHashMap<StyleTarget, Vec<(u16, String)>> {
        let mut out = FxHashMap::default();
        let scripts = &self.animations.scripts;
        for target in elements
            .keys()
            .chain(scripts.keys().filter(|key| !elements.contains_key(*key)))
        {
            let css = elements.get(target).map_or(&[][..], |e| &e.animations);
            let effects = scripts.get(target).map_or(&[][..], |bucket| &bucket[..]);
            let properties = css
                .iter()
                .flat_map(|a| &a.tracks)
                .chain(effects.iter().flat_map(|e| &e.tracks))
                .map(|track| track.property)
                .collect::<Vec<_>>();
            if properties.is_empty() {
                continue;
            }
            let values = self.sample_animation_target(*target, css, effects, None, now, properties);
            if !values.is_empty() {
                out.insert(*target, values);
            }
        }
        out
    }

    // Web Animations #calculating-the-result-of-an-effect-stack. The
    // same typed stack supplies painting, style reads and commitStyles.
    fn sample_animation_target(
        &self,
        target: StyleTarget,
        css: &[Animation],
        effects: &[script::Effect],
        committing: Option<&script::Effect>,
        now: f64,
        mut properties: Vec<u16>,
    ) -> Vec<(u16, String)> {
        let color = prop_index("color").expect("color is tracked") as u16;
        let (id, pseudo) = target;
        properties.sort_unstable();
        properties.dedup();
        // `currentcolor` in other properties uses this frame's color.
        if let Some(position) = properties.iter().position(|&property| property == color) {
            properties.remove(position);
            properties.insert(0, color);
        }
        let mut values: Vec<(u16, String)> = Vec::with_capacity(properties.len());
        for property in properties {
            let mut sampled: Option<(Kind, Value)> = None;
            let declared = css.iter().filter_map(|animation| {
                let track = animation.track(property)?;
                let progress = animation.sample_progress(now)?;
                Some((track, progress, &animation.timing.easing, 0))
            });
            let scripted = effects.iter().chain(committing).filter_map(|effect| {
                let progress = effect.progress?;
                let track = effect
                    .tracks
                    .iter()
                    .find(|track| track.property == property)?;
                Some((track, progress, &Easing::Linear, effect.iterations()))
            });
            for (track, progress, easing, iterations) in declared.chain(scripted) {
                let (a, b, t) = interval(&track.frames, progress, easing);
                let underlying = sampled
                    .as_ref()
                    .map(|(_, value)| value.clone())
                    .unwrap_or_else(|| {
                        // A transition is a lower effect in an additive
                        // stack, and must be sampled at this same time.
                        let name = PROPS[usize::from(property)].name;
                        let transition = match pseudo {
                            None => self.transitions.value(id, name),
                            Some(which) => self.transitions.pseudo_value(id, which, name),
                        };
                        transition
                            .map(|value| {
                                Value::parse(
                                    self,
                                    id,
                                    track.kind,
                                    &value,
                                    Vp {
                                        w: self.viewport_px.0,
                                        h: self.viewport_px.1,
                                    },
                                )
                            })
                            .unwrap_or_else(|| track.underlying.clone())
                    });
                let endpoint = |frame: &Frame| {
                    let value = frame.value.as_ref().map_or_else(
                        || underlying.clone(),
                        |value| values::compose(&underlying, value, frame.composition),
                    );
                    script::accumulate(track, &underlying, value, iterations)
                };
                let start = endpoint(a);
                let end = endpoint(b);
                let current = || {
                    let text = values
                        .iter()
                        .find(|(property, _)| *property == color)
                        .map(|(_, value)| value.clone())
                        .or_else(|| match pseudo {
                            None => self.computed_value_resolved(id, "color"),
                            Some(which) => self.pseudo_layout_value(id, which, "color"),
                        })?;
                    Color::parse(self, id, &text)
                };
                sampled = Some((
                    track.kind,
                    values::sample(track.kind, &start, &end, t, &current),
                ));
            }
            // A discrete step to an unknown underlying value leaves the
            // property to its ordinary computation.
            if let Some(value) = sampled
                .map(|(kind, value)| match value {
                    Value::Transform(transform) if committing.is_some() => transform.computed_css(),
                    _ => value.final_css(kind),
                })
                .filter(|value| !value.is_empty())
            {
                values.push((property, value));
            }
        }
        values
    }

    /// Publish a new animation origin and invalidate exactly what it can
    /// affect (Gecko's animation-only restyle; Stylo
    /// `replace_rules_internal`): no selector matching, no cascade.
    fn apply_animation_values(&mut self, values: FxHashMap<StyleTarget, Vec<(u16, String)>>) {
        let old = std::mem::take(&mut self.animations.values);
        let mut paint: Vec<(NodeId, usize)> = Vec::new();
        let mut layout: Vec<NodeId> = Vec::new();
        // Originating elements of changed pseudo-element values: layout
        // rebuilds the pseudo-element's box style from them.
        let mut pseudo_layout: Vec<NodeId> = Vec::new();
        let mut pseudo_transforms = Vec::new();
        let background = prop_index("background-color").expect("background-color is tracked");
        let mut targets = old.keys().chain(values.keys()).copied().collect::<Vec<_>>();
        targets.sort_unstable_by_key(|&(id, pseudo)| (id, pseudo.map(PseudoEl::content_slot)));
        targets.dedup();
        for target in targets {
            let (before, after) = (old.get(&target), values.get(&target));
            if before == after {
                continue;
            }
            let (id, pseudo) = target;
            if let Some(which) = pseudo {
                if before.is_some_and(|v| Self::generated_transform(which, v))
                    && after.is_some_and(|v| Self::generated_transform(which, v))
                {
                    pseudo_transforms.push(id);
                } else {
                    pseudo_layout.push(id);
                }
                continue;
            }
            let scripted = self.has_script_animation(id);
            let (svg, defer) = match self.animations.elements.get_mut(&target) {
                Some(element) => {
                    let outer = element.svg_viewport == Some(id);
                    let defer = !scripted
                        && element.offscreen
                        && element.svg_epoch == self.epoch
                        && (!outer || self.animations.defer_compositor_layout);
                    if defer && outer {
                        // CSSOM View #dom-element-getclientrects. Opacity does
                        // not suppress geometry or hit testing. Flush this
                        // transform on demand just like a retained paint group.
                        self.animations.compositor_geometry_dirty.insert(id);
                    }
                    element.deferred |= defer;
                    (element.svg, defer)
                }
                None => (false, false),
            };
            let svg = svg || scripted && self.subtree_has_svg(id);
            fn lookup(values: Option<&Vec<(u16, String)>>, property: u16) -> Option<&str> {
                values?
                    .iter()
                    .find(|(candidate, _)| *candidate == property)
                    .map(|(_, value)| value.as_str())
            }
            let mut properties = before
                .into_iter()
                .chain(after)
                .flatten()
                .map(|(property, _)| *property)
                .collect::<Vec<_>>();
            properties.sort_unstable();
            properties.dedup();
            let mut relayout = false;
            for property in properties {
                let (a, b) = (lookup(before, property), lookup(after, property));
                if a == b {
                    continue;
                }
                let name = PROPS[usize::from(property)].name;
                // Other rAF callbacks and Web Animations can still sample
                // an offscreen effect. Publish computed values immediately,
                // deferring only the rebuild of the isolated SVG image.
                if defer {
                    self.forget_animated_value(id, usize::from(property));
                    continue;
                }
                if self.defer_css_compositor_change(id, name) {
                    continue;
                }
                let mut paint_tier = paint_only(name) && !(svg && svg_dependent(name));
                if paint_tier && usize::from(property) == background {
                    // The terminal compositor decides at layout whether a
                    // background fills at all (`BoxStyle::bg`).
                    let transparent = |value: Option<&str>| {
                        value.is_none_or(|value| {
                            Value::parse(self, id, Kind::Color, value, Vp { w: 0.0, h: 0.0 })
                                .transparent()
                        })
                    };
                    paint_tier = transparent(a) == transparent(b);
                }
                if paint_tier {
                    paint.push((id, usize::from(property)));
                } else {
                    relayout = true;
                }
            }
            if relayout {
                layout.push(id);
            }
        }
        self.animations.affects_typed = values.values().flatten().any(|(property, _)| {
            !super::computed_cache::sample_preserves_typed(PROPS[usize::from(*property)].name)
        });
        self.animations.values = values;
        #[cfg(test)]
        {
            self.animations.last_paint_changes = paint.len();
            self.animations.last_layout_changes =
                layout.len() + pseudo_layout.len() + pseudo_transforms.len();
        }
        if !pseudo_layout.is_empty() || !pseudo_transforms.is_empty() {
            self.layout_presentation_epoch = self.layout_presentation_epoch.wrapping_add(1);
            if !pseudo_layout.is_empty() {
                pseudo_layout.dedup();
                self.invalidate_transition_layout(&pseudo_layout);
            }
            // The positioned pass refreshes the transform on every output
            // fragment, including hits. Retain the pre-positioning caches.
            if !pseudo_transforms.is_empty() {
                pseudo_transforms.dedup();
                self.invalidate_animation_consumers(&pseudo_transforms);
            }
            self.unattributed_geometry_change();
            self.dirty_attributed = false;
            self.animations.layout_pending = true;
        }
        self.record_sampled_paint_changes(&paint);
        self.invalidate_animation_layout(&layout);
    }

    /// Shared invalidation for animation-origin presentation values.
    pub(super) fn invalidate_animation_layout(&mut self, layout: &[NodeId]) {
        if !layout.is_empty() {
            {
                let mut computed = self.computed_cache.borrow_mut();
                let mut stack = layout.to_vec();
                while let Some(node) = stack.pop() {
                    computed.1.clear_node(node);
                    self.custom_prop_cache.get_mut().1.remove(&node);
                    self.font_cache.borrow_mut().invalidate(node);
                    self.font_units_cache.borrow_mut().invalidate(node);
                    self.zoom_cache.borrow_mut().invalidate(node);
                    self.decoration_cache.borrow_mut().invalidate(node);
                    self.push_composed_children(node, &mut stack);
                    if self.tag_name(node) == Some("slot") {
                        stack.extend(self.flat_slot_nodes(node));
                    }
                }
            }
            // As for transitions: a presentation revision, never a DOM
            // mutation that live collections or observers could see.
            self.layout_presentation_epoch = self.layout_presentation_epoch.wrapping_add(1);
            self.invalidate_transition_layout(layout);
            self.hidden_cache.get_mut().slots.clear();
            self.unattributed_geometry_change();
            self.dirty_attributed = false;
            self.animations.layout_pending = true;
        }
    }

    pub(super) fn record_sampled_paint_changes(&mut self, paint: &[(NodeId, usize)]) {
        if paint.is_empty() {
            return;
        }
        for &(id, property) in paint {
            self.forget_animated_value(id, property);
            self.paint_journal.note(id);
        }
        self.layout_paint_epoch = self.layout_paint_epoch.wrapping_add(1);
        self.animations.paint_pending = true;
    }

    /// Evict `property` from the computed values that inherit it from `id`.
    /// A descendant that declares its own value (other than an inheriting
    /// keyword) stops the walk below it.
    fn forget_animated_value(&self, id: NodeId, property: usize) {
        let name = PROPS[property].name;
        let inherited = PROPS[property].inherited;
        // `cascaded` may compute a style row, which borrows the same cache:
        // hold it only for each eviction.
        self.computed_cache.borrow_mut().1.forget(id, property);
        let mut stack = Vec::new();
        self.push_composed_children(id, &mut stack);
        if self.tag_name(id) == Some("slot") {
            stack.extend(self.flat_slot_nodes(id));
        }
        while let Some(node) = stack.pop() {
            if self.tag_name(node).is_none() {
                continue;
            }
            let inherits = match self.cascaded(node, name) {
                None => inherited,
                Some(value) => match wide_keyword(&value) {
                    Some(WideKeyword::Inherit) => true,
                    Some(WideKeyword::Unset | WideKeyword::Revert) => inherited,
                    Some(WideKeyword::Initial) => false,
                    None => {
                        (name == "color" && value.trim().eq_ignore_ascii_case("currentcolor"))
                            || needs_substitution(&value)
                    }
                },
            };
            if !inherits {
                continue;
            }
            self.computed_cache.borrow_mut().1.forget(node, property);
            self.push_composed_children(node, &mut stack);
            if self.tag_name(node) == Some("slot") {
                stack.extend(self.flat_slot_nodes(node));
            }
        }
    }
}

/// CSS Animations 2 #event-dispatch: removing an animation that is neither
/// idle nor finished cancels it; `elapsedTime` is its active time with a
/// fill mode of both.
fn cancel(
    events: &mut Vec<PendingEvent>,
    target: StyleTarget,
    animation: &Animation,
    now: f64,
    tree_order: usize,
    index: usize,
) {
    if animation.controller.is_some() || matches!(animation.phase, Phase::Idle | Phase::After) {
        return;
    }
    let local = animation.current(now);
    let timing = Timing {
        fill: Fill::Both,
        ..animation.timing.clone()
    };
    let elapsed = timing
        .active_time(local, timing.phase(local))
        .unwrap_or(0.0);
    events.push(PendingEvent {
        event: (
            target.0,
            animation.name.clone(),
            "animationcancel",
            elapsed,
            pseudo_selector(target),
        ),
        time: now,
        tree_order,
        index,
    });
}

/// The initial value used for `initial`, `unset` and missing keyframes.
fn initial_value(property: &str) -> Option<&'static str> {
    cssom_initial_value(property).or(match property {
        "text-shadow" | "box-shadow" | "filter" | "backdrop-filter" | "background-image" => {
            Some("none")
        }
        "letter-spacing" | "word-spacing" => Some("normal"),
        "width" | "height" | "min-width" | "min-height" | "flex-basis" => Some("auto"),
        "padding-top" | "padding-right" | "padding-bottom" | "padding-left" => Some("0px"),
        "background-position-x" | "background-position-y" => Some("0%"),
        "font-weight" => Some("400"),
        "fill" => Some("black"),
        "stroke" => Some("none"),
        "stop-color" => Some("black"),
        "fill-opacity" | "stroke-opacity" | "stop-opacity" => Some("1"),
        _ => None,
    })
}

#[cfg(test)]
mod tests;
