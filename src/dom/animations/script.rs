//! Shared CSS parsing for Web Animations Level 1. Author keyframes go
//! through the same grammars as CSS declarations and transition easing.
use super::*;

mod custom;

/// #property-name-conversion and #processing-a-keyframes-argument.
/// Filter unsupported properties *before* a caller reads their values.
pub(crate) fn property(attribute: &str) -> Option<String> {
    if attribute.starts_with("--") {
        return cssom::valid_property_name(attribute).then(|| attribute.to_owned());
    }
    let name = match attribute {
        "cssFloat" => "float".to_owned(),
        "cssOffset" => "offset".to_owned(),
        "float" | "offset" | "" => return None,
        _ if attribute.contains('-') => return None,
        _ => {
            let mut name = String::with_capacity(attribute.len());
            for c in attribute.chars() {
                if c.is_ascii_uppercase() {
                    name.push('-');
                }
                name.push(c.to_ascii_lowercase());
            }
            name
        }
    };
    if !keyframe_property(&name)
        || matches!(
            name.as_str(),
            "unicode-bidi"
                | "direction"
                | "will-change"
                | "touch-action"
                | "contain"
                | "writing-mode"
                | "text-combine-upright"
                | "text-orientation"
        )
    {
        return None;
    }
    (!cssom::property_names(&name).is_empty()).then_some(name)
}

pub(crate) fn component(name: &str, text: &str) -> Option<String> {
    cssom::keyframe_component(name, text)
}

pub(crate) fn easing(text: &str) -> Option<String> {
    let source = strip_css_comments(text);
    let source = close_at_end_of_input(source.trim());
    if source.contains('\\') {
        // CSS Syntax 3 #consume-an-ident-like-token. Decode escaped
        // function/keyword names without accepting multiple components.
        let mut parser = cssparser::Parser::new(&source);
        return match parser.next().ok()?.clone() {
            cssparser::Token::Ident(name) if parser.is_exhausted() => {
                transitions::normalized_easing(&name)
            }
            cssparser::Token::Function(name) => {
                let tail = &source[parser.position().byte_index()..];
                let text = format!("{name}({tail}");
                transitions::normalized_easing(&text)
            }
            _ => None,
        };
    }
    transitions::normalized_easing(&source)
}

pub(crate) fn ease_at(text: &str, progress: f64, before: bool) -> Option<f64> {
    Some(Easing::parse(text)?.sample_at(progress, before))
}

type SerializedFrame = (f64, String, String, Vec<(String, String)>);

/// Only normalized definitions cross the boundary as JSON. The hot path
/// passes two numbers per changed effect. CSSOM reads and the paint flush
/// share the most recent sample and rebuild tracks only on invalidation.
#[derive(serde::Deserialize)]
struct Definition {
    frames: Vec<SerializedFrame>,
    accumulate: bool,
    iteration: Option<f64>,
}

struct SpecifiedFrame {
    offset: f64,
    easing: Easing,
    composition: Composition,
    /// Longhand, specified value, number of members of the source
    /// shorthand. Preserve IDL name order for final tie-breaking.
    properties: Vec<(String, String, usize)>,
}

pub(super) struct Effect {
    pub(super) order: u64,
    frames: Vec<SpecifiedFrame>,
    pub(super) tracks: Vec<Track>,
    custom: Vec<custom::Property>,
    has_custom: bool,
    pub(super) progress: Option<f64>,
    accumulate: bool,
    iteration: f64,
}

/// Replacing a CSSTransition's keyframes leaves the effect in the
/// transition class (CSS Transitions 2 #reversing and #animation-composite-order).
/// Keeping this sample out of the ordinary animation origin is important:
/// it contributes to the before-change style but not the after-change style.
pub(in crate::dom) struct TransitionEffect(Effect);

impl TransitionEffect {
    pub(in crate::dom) fn new(dom: &Dom, target: StyleTarget, text: &str) -> Option<Self> {
        let mut effect = Effect::new(0, text, None)?;
        if effect.has_custom {
            return None;
        }
        effect.resolve(dom, target, &FxHashSet::default());
        effect
            .tracks
            .iter()
            .all(|track| transitions::property_index(PROPS[track.property as usize].name).is_some())
            .then_some(Self(effect))
    }

    pub(in crate::dom) fn refresh(&mut self, dom: &Dom, target: StyleTarget) {
        self.0.resolve(dom, target, &FxHashSet::default());
    }

    pub(in crate::dom) fn bytes(&self) -> usize {
        self.0.bytes()
    }

    pub(in crate::dom) fn sample(
        &mut self,
        dom: &Dom,
        target: StyleTarget,
        progress: f64,
        base: impl Fn(&str) -> Option<String>,
    ) -> Vec<(&'static str, String)> {
        let e = &mut self.0;
        e.progress = Some(progress);
        let vp = Vp {
            w: dom.viewport_px.0,
            h: dom.viewport_px.1,
        };
        let mut properties = Vec::with_capacity(e.tracks.len());
        for track in &mut e.tracks {
            let name = PROPS[usize::from(track.property)].name;
            if track
                .frames
                .iter()
                .any(|f| f.value.is_none() || f.composition != Composition::Replace)
            {
                let value = base(name).unwrap_or_else(|| dom.underlying_value(target, name));
                track.underlying = Value::parse(dom, target.0, track.kind, &value, vp);
            }
            properties.push(track.property);
        }
        dom.sample_animation_target(target, &[], &[], Some(e), dom.animations.now, properties)
            .into_iter()
            .map(|(index, value)| (PROPS[usize::from(index)].name, value))
            .collect()
    }
}

impl Effect {
    fn new(order: u64, text: &str, progress: Option<f64>) -> Option<Self> {
        let input: Definition = serde_json::from_str(text).ok()?;
        let mut frames = Vec::with_capacity(input.frames.len());
        let mut has_custom = false;
        for (offset, easing, composite, pairs) in input.frames {
            let mut properties = vec![];
            for (name, value) in pairs {
                has_custom |= name.starts_with("--");
                let expanded = cssom::expanded(&name, &value);
                let width = expanded.len();
                properties.extend(expanded.into_iter().map(|(k, v, _)| (k, v, width)));
            }
            frames.push(SpecifiedFrame {
                offset,
                easing: Easing::parse(&easing)?,
                composition: Composition::parse(&composite)?,
                properties,
            });
        }
        Some(Self {
            order,
            frames,
            custom: Vec::new(),
            has_custom,
            progress,
            accumulate: input.accumulate,
            iteration: input.iteration.unwrap_or_default(),
            tracks: Vec::new(),
        })
    }

    pub(super) fn iterations(&self) -> u64 {
        if self.accumulate {
            self.iteration as u64
        } else {
            0
        }
    }

    pub(super) fn bytes(&self) -> usize {
        std::mem::size_of::<Self>()
            + self
                .custom
                .iter()
                .map(custom::Property::bytes)
                .sum::<usize>()
            + self.frames.capacity() * std::mem::size_of::<SpecifiedFrame>()
            + self
                .frames
                .iter()
                .map(|f| {
                    f.easing.retained_bytes()
                        + f.properties.capacity() * std::mem::size_of::<(String, String, usize)>()
                        + f.properties
                            .iter()
                            .map(|(k, v, _)| k.capacity() + v.capacity())
                            .sum::<usize>()
                })
                .sum::<usize>()
    }

    // Web Animations 1 #calculating-computed-keyframes. Conflicts are
    // resolved *per keyframe*, after mapping into the target's writing mode.
    fn resolve(&mut self, dom: &Dom, target: StyleTarget, important: &FxHashSet<String>) {
        let (id, pseudo) = target;
        let vp = Vp {
            w: dom.viewport_px.0,
            h: dom.viewport_px.1,
        };
        let mut tracks = Vec::<Track>::new();
        let mut indexes = FxHashMap::default();
        let mut chosen = FxHashMap::<u16, (&str, (usize, bool))>::default();
        for frame in &self.frames {
            for (name, value, width) in &frame.properties {
                let logical = dom.logical_property(id, pseudo, name);
                let physical = logical.as_deref().unwrap_or(name);
                if important.contains(physical) {
                    continue;
                }
                let Some(property) = prop_index(physical) else {
                    continue;
                };
                let rank = (*width, logical.is_some());
                let key = property as u16;
                if chosen.get(&key).is_none_or(|&(_, before)| rank < before) {
                    chosen.insert(key, (value, rank));
                }
            }
            for (property, (raw, _)) in chosen.drain() {
                let name = PROPS[usize::from(property)].name;
                let index = *indexes.entry(property).or_insert_with(|| {
                    tracks.push(Track {
                        property,
                        kind: Kind::of(name),
                        frames: Vec::new(),
                        underlying: Value::Other(String::new()),
                    });
                    tracks.len() - 1
                });
                let track = &mut tracks[index];
                track.frames.push(Frame {
                    offset: frame.offset,
                    value: dom
                        .keyframe_value(target, name, raw)
                        .map(|value| Value::parse(dom, id, track.kind, &value, vp)),
                    easing: Some(frame.easing.clone()),
                    composition: frame.composition,
                });
            }
        }
        for track in &mut tracks {
            complete(&mut track.frames);
            if track
                .frames
                .iter()
                .any(|f| f.value.is_none() || f.composition != Composition::Replace)
            {
                let name = PROPS[usize::from(track.property)].name;
                track.underlying =
                    Value::parse(dom, id, track.kind, &dom.underlying_value(target, name), vp);
            }
        }
        self.tracks = tracks;
    }
}

fn complete<T>(frames: &mut Vec<Frame<T>>) {
    let implicit = |offset| Frame {
        offset,
        value: None,
        easing: None,
        composition: Composition::Replace,
    };
    if frames[0].offset > 0. {
        frames.insert(0, implicit(0.));
    }
    if frames.last().is_some_and(|f| f.offset < 1.) {
        frames.push(implicit(1.));
    }
}

/// Web Animations 2 #effect-accumulation. Combine the last frame into
/// each endpoint before interpolation. Even a seek across billions of
/// iterations takes logarithmic work and never constructs a repeated list.
pub(super) fn accumulate(track: &Track, base: &Value, endpoint: Value, n: u64) -> Value {
    if n == 0 {
        return endpoint;
    }
    let last = &track.frames[track.frames.len() - 1];
    repeat_accumulation(last.value.as_ref().unwrap_or(base), endpoint, n, |a, b| {
        values::compose(a, b, Composition::Accumulate)
    })
}
fn repeat_accumulation<T: Clone>(
    last: &T,
    mut endpoint: T,
    mut n: u64,
    combine: impl Fn(&T, &T) -> T,
) -> T {
    if n == 0 {
        return endpoint;
    }
    let mut addend = last.clone();
    loop {
        if n & 1 != 0 {
            endpoint = combine(&addend, &endpoint);
        }
        n >>= 1;
        if n == 0 {
            return endpoint;
        }
        addend = combine(&addend, &addend);
    }
}

pub(in crate::dom) fn target(id: NodeId, pseudo: &str) -> Option<StyleTarget> {
    if pseudo.is_empty() {
        return Some((id, None));
    }
    let which = PseudoEl::ALL.into_iter().find(|p| p.selector() == pseudo)?;
    Some((id, Some(which)))
}

impl Dom {
    pub(crate) fn has_script_animation(&self, node: NodeId) -> bool {
        !self.animations.scripts.is_empty() && self.animations.scripts.contains_key(&(node, None))
    }

    pub(crate) fn set_script_effect(
        &mut self,
        node: NodeId,
        pseudo: &str,
        order: u64,
        text: &str,
        progress: Option<f64>,
    ) {
        let Some(target) = target(node, pseudo) else {
            return;
        };
        let Some(effect) = Effect::new(order, text, progress) else {
            return;
        };
        let bucket = self.animations.scripts.entry(target).or_default();
        match bucket.binary_search_by_key(&order, |e| e.order) {
            Ok(i) => bucket[i] = effect,
            Err(i) => bucket.insert(i, effect),
        }
        self.animations.invalidate(node);
        self.animations.generation = self.animations.generation.wrapping_add(1);
    }

    pub(crate) fn sample_script_effect(
        &mut self,
        node: NodeId,
        pseudo: &str,
        order: u64,
        progress: Option<f64>,
        iteration: f64,
    ) -> bool {
        let Some(target) = target(node, pseudo) else {
            return false;
        };
        let Some(bucket) = self.animations.scripts.get_mut(&target) else {
            return false;
        };
        let Ok(i) = bucket.binary_search_by_key(&order, |e| e.order) else {
            return false;
        };
        if let Some(progress) = progress {
            let e = &mut bucket[i];
            if e.progress != Some(progress) || e.accumulate && e.iteration != iteration {
                self.animations.script_dirty = true;
                e.progress = Some(progress);
                e.iteration = iteration;
            }
        } else {
            bucket.remove(i);
            if bucket.is_empty() {
                self.animations.scripts.remove(&target);
            }
            self.animations.script_dirty = true;
            self.animations.invalidate(node);
            self.animations.generation = self.animations.generation.wrapping_add(1);
        }
        true
    }

    pub(super) fn resolve_script_effects(&mut self, full: bool, invalid: &FxHashSet<NodeId>) {
        if self.animations.scripts.is_empty() && self.animations.variables.is_empty() {
            return;
        }
        let mut scripts = std::mem::take(&mut self.animations.scripts);
        for (&target, bucket) in &mut scripts {
            if !full && !invalid.contains(&target.0) || !bucket.iter().any(|e| e.has_custom) {
                continue;
            }
            let important = self.important_properties(target);
            let previous = self.animations.excluded_variables.replace(Some(target));
            for effect in bucket.iter_mut().filter(|e| e.has_custom) {
                effect.resolve_custom(self, target, &important);
            }
            self.animations.excluded_variables.set(previous);
        }
        let variables_changed = custom::publish(self, &scripts);
        for (&target, bucket) in &mut scripts {
            if !full && !variables_changed && !invalid.contains(&target.0) {
                continue;
            }
            self.privatize_animation_style(target);
            let important = self.important_properties(target);
            let previous = self.animations.excluded.replace(Some(target));
            for effect in bucket {
                effect.resolve(self, target, &important);
            }
            self.animations.excluded.set(previous);
        }
        self.animations.scripts = scripts;
    }

    /// #commit-computed-styles. Resolve against the base style plus
    /// preceding effects only. The endpoint-inclusive sample is private
    /// to this read and never causes a transient change in presentation.
    pub(crate) fn commit_script_styles(
        &self,
        node: NodeId,
        order: u64,
        text: &str,
        progress: Option<f64>,
    ) -> Option<Vec<(String, String)>> {
        if !transitions::participates(ComputeView(self), node, &mut FxHashMap::default()) {
            return None;
        }
        let mut effect = Effect::new(order, text, progress)?;
        let target = (node, None);
        let previous = self.animations.excluded.replace(Some(target));
        effect.resolve(self, target, &FxHashSet::default());
        let lower = self
            .animations
            .scripts
            .get(&target)
            .map_or(&[][..], |bucket| {
                &bucket[..bucket.partition_point(|e| e.order < order)]
            });
        let css = self
            .animations
            .elements
            .get(&target)
            .map_or(&[][..], |el| &el.animations);
        let properties = effect.tracks.iter().map(|t| t.property).collect();
        let mut result = self.sample_animation_target(
            target,
            css,
            lower,
            Some(&effect),
            self.animations.now,
            properties,
        );
        let mut pairs = Vec::with_capacity(effect.tracks.len());
        if effect.has_custom {
            let old = self.animations.excluded_variables.replace(Some(target));
            effect.resolve_custom(self, target, &FxHashSet::default());
            self.animations.excluded_variables.set(old);
            custom::commit(self, target, lower, &effect, &mut pairs);
        }
        for track in effect.tracks {
            let name = PROPS[usize::from(track.property)].name;
            let value = result
                .iter()
                .position(|p| p.0 == track.property)
                .map(|i| result.swap_remove(i).1)
                .unwrap_or_else(|| self.underlying_value(target, name));
            if !value.is_empty() {
                pairs.push((name.to_owned(), value));
            }
        }
        self.animations.excluded.set(previous);
        Some(pairs)
    }

    pub(crate) fn script_target_properties(
        &self,
        node: NodeId,
        pseudo: &str,
        name: &str,
    ) -> Vec<String> {
        let which = target(node, pseudo).and_then(|t| t.1);
        cssom::property_names(name)
            .iter()
            .map(|n| {
                self.logical_property(node, which, n)
                    .unwrap_or_else(|| n.clone())
            })
            .collect()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn web_animation_css_conversion_checks_the_property_before_its_value() {
        for (idl, name) in [
            ("opacity", "opacity"),
            ("marginLeft", "margin-left"),
            ("cssFloat", "float"),
            ("--Token", "--Token"),
        ] {
            assert_eq!(property(idl).as_deref(), Some(name));
        }
        for invalid in [
            "float",
            "offset",
            "margin-left",
            "animationDuration",
            "transition",
            "--",
            "notARealProperty",
            "willChange",
        ] {
            assert_eq!(property(invalid), None, "{invalid}");
        }
        assert_eq!(component("margin-left", "2em").as_deref(), Some("2em"));
        assert_eq!(component("opacity", "red"), None);
        assert_eq!(component("width", "5px !important"), None);
    }
    #[test]
    fn web_animation_parses_single_css_easing_components() {
        assert_eq!(easing(r"/**/e\61 se /**/").as_deref(), Some("ease"));
        assert_eq!(easing(r"s\74 eps(2, end)").as_deref(), Some("steps(2)"));
        assert_eq!(easing("step-start").as_deref(), Some("steps(1, start)"));
        assert_eq!(easing("linear, ease"), None);
        assert_eq!(easing("inherit"), None);
        assert_eq!(ease_at("steps(2)", 0.5, true), Some(0.));
        assert_eq!(ease_at("steps(2)", 0.5, false), Some(0.5));
    }
}
