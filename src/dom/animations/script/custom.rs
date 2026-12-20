//! Web Animations 1 #custom-properties and CSS Properties & Values API
//! #animation-behavior-of-custom-properties. A registered component list
//! is paired by index and falls back to discrete as a whole on mismatch.
//! Unregistered token streams are always discrete, even for two lengths.
use super::*;

#[derive(Clone)]
pub(super) struct Operand {
    kind: Kind,
    unit: &'static str,
    list: Option<char>,
    single_function: bool,
    parts: Vec<Value>,
}

impl Operand {
    fn discrete(text: String) -> Self {
        Self {
            kind: Kind::Discrete,
            unit: "",
            list: None,
            single_function: false,
            parts: vec![Value::Other(text)],
        }
    }

    fn parse(dom: &Dom, target: StyleTarget, name: &str, text: String) -> Self {
        use properties::Kind as Css;
        let Some((syntax, mut list, mut fields)) =
            properties::animation_components(dom, target, name, &text)
        else {
            return Self::discrete(text);
        };
        let number = Kind::Number {
            unit: false,
            integer: false,
        };
        let single_function = syntax == Css::TransformFunction && list != Some('+');
        let (kind, unit) = match syntax {
            Css::Length | Css::LengthPercentage => (Kind::Length { negative: true }, ""),
            Css::Integer => (
                Kind::Number {
                    unit: false,
                    integer: true,
                },
                "",
            ),
            Css::Number => (number, ""),
            Css::Percentage => (number, "%"),
            Css::Resolution => (number, "dppx"),
            Css::Angle => (number, "deg"),
            Css::Time => (number, "s"),
            Css::Color => (Kind::Color, ""),
            Css::TransformList | Css::TransformFunction => {
                if list == Some('+') {
                    fields = vec![fields.join(" ")];
                    list = None;
                }
                (Kind::Transform, "")
            }
            _ => return Self::discrete(fields.join(if list == Some('#') { ", " } else { " " })),
        };
        let vp = Vp {
            w: dom.viewport_px.0,
            h: dom.viewport_px.1,
        };
        let mut parts = Vec::with_capacity(fields.len());
        for field in fields {
            let value = if matches!(kind, Kind::Number { .. }) {
                let Some(n) = field
                    .strip_suffix(unit)
                    .and_then(|s| s.parse::<f32>().ok())
                    .filter(|n| n.is_finite())
                else {
                    return Self::discrete(text);
                };
                Value::Number(n)
            } else {
                Value::parse(dom, target.0, kind, &field, vp)
            };
            parts.push(value);
        }
        Self {
            kind,
            unit,
            list,
            single_function,
            parts,
        }
    }

    fn css(&self) -> String {
        self.parts
            .iter()
            .map(|value| {
                if matches!(self.kind, Kind::Number { integer: true, .. }) {
                    return value.final_css(self.kind);
                }
                if let Value::Transform(transform) = value {
                    return transform.computed_css();
                }
                let mut text = value.css(self.kind);
                text.push_str(self.unit);
                text
            })
            .collect::<Vec<_>>()
            .join(if self.list == Some('#') { ", " } else { " " })
    }

    fn compatible(&self, other: &Self) -> bool {
        self.kind != Kind::Discrete
            && self.kind == other.kind
            && self.unit == other.unit
            && self.list == other.list
            && self.single_function == other.single_function
            && self.parts.len() == other.parts.len()
    }

    fn combine(&self, other: &Self, op: Composition) -> Self {
        if op == Composition::Replace || !self.compatible(other) {
            return other.clone();
        }
        let parts = self
            .parts
            .iter()
            .zip(&other.parts)
            .map(|(a, b)| match (a, b) {
                (Value::Transform(a), Value::Transform(b))
                    if self.single_function && op == Composition::Add =>
                {
                    Value::Transform(a.add_function(b))
                }
                _ => values::compose(a, b, op),
            })
            .collect();
        Self { parts, ..*self }
    }

    fn mix(&self, other: &Self, t: f32, current: &dyn Fn() -> Option<Color>) -> Self {
        if !self.compatible(other) {
            return if t < 0.5 { self } else { other }.clone();
        }
        let parts = self
            .parts
            .iter()
            .zip(&other.parts)
            .map(|(a, b)| values::sample(self.kind, a, b, t, current))
            .collect();
        Self { parts, ..*self }
    }
}

pub(super) struct Property {
    name: String,
    underlying: Operand,
    frames: Vec<Frame<Operand>>,
}

impl Property {
    fn base(dom: &Dom, target: StyleTarget, name: &str) -> Operand {
        let raw = match ComputeView(dom).registered_custom_value(target.0, target.1, name) {
            VarResult::Resolved(v) => v.text,
            _ => String::new(),
        };
        Operand::parse(dom, target, name, raw)
    }

    fn sample(
        &self,
        base: &Operand,
        progress: f64,
        n: u64,
        current: &dyn Fn() -> Option<Color>,
    ) -> Operand {
        let (a, b, t) = interval(&self.frames, progress, &Easing::Linear);
        let endpoint = |frame: &Frame<Operand>| {
            let value = frame
                .value
                .as_ref()
                .map_or_else(|| base.clone(), |v| base.combine(v, frame.composition));
            let last = self.frames[self.frames.len() - 1]
                .value
                .as_ref()
                .unwrap_or(base);
            repeat_accumulation(last, value, n, |a, b| a.combine(b, Composition::Accumulate))
        };
        endpoint(a).mix(&endpoint(b), t, current)
    }

    pub(super) fn bytes(&self) -> usize {
        let retained = |op: &Operand| {
            op.parts.capacity() * std::mem::size_of::<Value>()
                + op.parts
                    .iter()
                    .map(|v| match v {
                        Value::Other(s) => s.capacity(),
                        Value::Transform(t) => t.retained_bytes(),
                        _ => 0,
                    })
                    .sum::<usize>()
        };
        std::mem::size_of::<Self>()
            + self.name.capacity()
            + retained(&self.underlying)
            + self.frames.capacity() * std::mem::size_of::<Frame<Operand>>()
            + self
                .frames
                .iter()
                .map(|f| {
                    f.value.as_ref().map_or(0, retained)
                        + f.easing.as_ref().map_or(0, Easing::retained_bytes)
                })
                .sum::<usize>()
    }
}

impl Effect {
    pub(super) fn resolve_custom(
        &mut self,
        dom: &Dom,
        target: StyleTarget,
        important: &FxHashSet<String>,
    ) {
        let mut props = Vec::<Property>::new();
        for frame in &self.frames {
            for (name, raw, _) in &frame.properties {
                if !name.starts_with("--") || important.contains(name) {
                    continue;
                }
                let i = props
                    .iter()
                    .position(|p| p.name == *name)
                    .unwrap_or_else(|| {
                        props.push(Property {
                            name: name.clone(),
                            underlying: Property::base(dom, target, name),
                            frames: vec![],
                        });
                        props.len() - 1
                    });
                let value = properties::substitute(&ComputeView(dom), target.0, target.1, raw)
                    .map(|text| Operand::parse(dom, target, name, text));
                props[i].frames.push(Frame {
                    offset: frame.offset,
                    value,
                    easing: Some(frame.easing.clone()),
                    composition: frame.composition,
                });
            }
        }
        for prop in &mut props {
            complete(&mut prop.frames);
        }
        self.custom = props;
    }
}

type Values = FxHashMap<String, Operand>;
fn sample<'a>(dom: &Dom, target: StyleTarget, effects: impl Iterator<Item = &'a Effect>) -> Values {
    let mut values = Values::default();
    let (node, pseudo) = target;
    let current = || {
        let text = match pseudo {
            Some(which) => dom.pseudo_layout_value(node, which, "color"),
            None => dom.computed_value_resolved(node, "color"),
        }?;
        Color::parse(dom, node, &text)
    };
    for effect in effects {
        let Some(progress) = effect.progress else {
            continue;
        };
        let n = effect.iterations();
        for prop in &effect.custom {
            let underlying = values.get(&prop.name).unwrap_or(&prop.underlying);
            let value = prop.sample(underlying, progress, n, &current);
            values.insert(prop.name.clone(), value);
        }
    }
    values
}

pub(super) fn commit(
    dom: &Dom,
    target: StyleTarget,
    lower: &[Effect],
    effect: &Effect,
    pairs: &mut Vec<(String, String)>,
) {
    if effect.custom.is_empty() {
        return;
    }
    let values = sample(dom, target, lower.iter().chain([effect]));
    for prop in &effect.custom {
        let text = values.get(&prop.name).unwrap_or(&prop.underlying).css();
        pairs.push((prop.name.clone(), text));
    }
}

// Publish the resolved token streams before resolving ordinary tracks,
// so keyframe var() references observe this same sample. CSS Variables
// #using-variables requires substitution at computed-value time, before
// inheritance. A changed value can invalidate dependent descendants.
pub(super) fn publish(dom: &mut Dom, scripts: &FxHashMap<StyleTarget, Vec<Effect>>) -> bool {
    let mut next = FxHashMap::default();
    for (&target, effects) in scripts {
        if effects.iter().all(|e| e.custom.is_empty()) {
            continue;
        }
        let values = sample(dom, target, effects.iter());
        if !values.is_empty() {
            next.insert(
                target,
                values
                    .into_iter()
                    .map(|(name, value)| (name, value.css()))
                    .collect(),
            );
        }
    }
    let old = &dom.animations.variables;
    if old == &next {
        return false;
    }
    let mut dirty = old
        .keys()
        .chain(next.keys())
        .filter(|t| old.get(t) != next.get(t))
        .map(|t| t.0)
        .collect::<Vec<_>>();
    dirty.sort_unstable();
    dirty.dedup();
    dom.animations.variables = next;
    dom.properties.invalidate_values();
    dom.invalidate_animation_layout(&dirty);
    true
}
