//! CSS Transitions 2 #the-CSSTransition-interface and #event-dispatch.
//! Unobserved effects stay native. Once exposed, the Window timing model
//! supplies eased progress and playback events. Retain the actual endpoints,
//! reversal history and transition origin here until disassociation.
use super::*;
use crate::dom::animations::bindings::Query;
use serde_json::{Value as Json, json};

impl Easing {
    pub(in crate::dom) fn css(&self) -> String {
        match self {
            Self::Linear => "linear".into(),
            Self::Piecewise(points) => {
                let points = points
                    .iter()
                    .map(|p| {
                        let mut text = cssom::css_number(p.output);
                        if p.explicit {
                            text.push(' ');
                            text.push_str(&cssom::css_number(p.input));
                            text.push('%');
                        }
                        text
                    })
                    .collect::<Vec<_>>();
                format!("linear({})", points.join(", "))
            }
            Self::Bezier(x1, y1, x2, y2) => {
                for keyword in ["ease", "ease-in", "ease-out", "ease-in-out"] {
                    if Self::parse(keyword).as_ref() == Some(self) {
                        return keyword.into();
                    }
                }
                format!("cubic-bezier({x1}, {y1}, {x2}, {y2})")
            }
            Self::Steps(n, start, delta) => {
                let suffix = match delta {
                    1 => ", jump-both",
                    -1 => ", jump-none",
                    _ if *start => ", start",
                    _ => "",
                };
                format!("steps({n}{suffix})")
            }
        }
    }
}

impl Dom {
    pub(in crate::dom) fn collect_css_transitions(&mut self, query: &Query, out: &mut Vec<Json>) {
        // A style flush can precede JS observation by a frame. Deliver
        // the original sample offset for disassociated transitions so
        // cancellation sorts before a replacement at that boundary.
        let current = self.transitions.now;
        self.transitions.retired.retain(|&(doc, uid, when)| {
            if doc != query.document {
                return true;
            }
            out.push(json!({"retired":uid,"offset":(when-current)*1000.}));
            false
        });
        if self.transitions.running.is_empty() {
            return;
        }
        let now = self.transitions.now;
        let mut take = Vec::new();
        for (&key @ (target, _), r) in &self.transitions.running {
            if query.selects(self, target, r.controller.is_some()) {
                take.push(key);
            }
        }
        if take.is_empty() {
            return;
        }
        let state = &mut self.transitions;
        let mut pending = FxHashSet::default();
        let mut claimed = FxHashSet::default();
        for &(target, index) in &take {
            if let Some(r) = state.running.get(&(target, index))
                && r.controller.is_none()
            {
                claimed.insert((
                    target.0,
                    pseudo_selector(target),
                    property_name(index),
                    r.generation,
                ));
            }
        }
        state.events.retain(|event| {
            let (id, name, kind, _, pseudo) = event.event;
            let key = (id, pseudo, name, event.generation);
            if kind == "transitioncancel" || !claimed.contains(&key) {
                return true;
            }
            if kind == "transitionrun" {
                pending.insert(key);
            }
            false
        });
        for key @ (target, index) in take {
            let r = state
                .running
                .get_mut(&key)
                .expect("selected running transition");
            // A transition keeps its initial endpoints and generation
            // for its lifetime. Return just its identity after first use.
            if let Some(control) = &r.controller {
                out.push(json!(control.id));
                continue;
            }
            let pseudo = pseudo_selector(target);
            let name = property_name(index);
            let initial = pending.contains(&(target.0, pseudo, name, r.generation));
            let local = now - r.start + r.delay;
            let progress = f64::from(r.progress(now));
            let control = r
                .controller
                .get_or_insert_with(|| Controller::new(Some(progress), query.document));
            let endpoint = |value: &Animated| match value {
                Animated::Transform(value) => value.computed_css(),
                _ => value.css(index),
            };
            out.push(json!({
                "uid":control.id,"node":target.0,"pseudo":pseudo,"class":0,
                "name":name,"position":r.generation,"tree":r.tree_order,
                "local":local*1000.,"pending":initial,"running":true,
                "phase":if initial {"idle"} else if r.started {"active"} else {"before"},
                "timing":{"delay":r.delay*1000.,"duration":r.duration*1000.,"fill":"backwards","easing":r.easing.css()},
                "frames":[[0,"linear","auto",[[name,endpoint(&r.from)]]],
                          [1,"linear","auto",[[name,endpoint(&r.to)]]]]
            }));
        }
    }

    pub(in crate::dom) fn drive_css_transition(
        &mut self,
        target: StyleTarget,
        uid: u64,
        name: &str,
        progress: Option<f64>,
        substitute: bool,
    ) -> bool {
        let Some(index) = property_index(name) else {
            return false;
        };
        let Some(r) = self.transitions.running.get_mut(&(target, index)) else {
            return false;
        };
        let Some(control) = &mut r.controller else {
            return false;
        };
        if control.id != uid {
            return false;
        }
        if control.progress != progress || control.substitute != substitute {
            control.substitute = substitute;
            control.progress = progress;
            self.transitions.sample_changed = true;
        }
        true
    }
}

impl State {
    /// The replacement effects are ordered only against others on the
    /// same target. A generation's property names are in Unicode order.
    pub(super) fn replacement_values(&mut self, dom: &Dom, now: f64) -> FxHashMap<Key, String> {
        let mut out: FxHashMap<Key, String> = FxHashMap::default();
        if self.replacements.is_empty() {
            return out;
        }
        let mut order: Vec<_> = self.replacements.keys().copied().collect();
        order.sort_unstable_by_key(|key| {
            (
                self.running.get(key).map(|r| r.generation),
                property_name(key.1),
            )
        });
        for key in order {
            let target = key.0;
            let Some(active) = self.running.get(&key) else {
                continue;
            };
            let Some(t) = active.controller.as_ref().and_then(|c| c.progress) else {
                continue;
            };
            let priority = (active.generation, property_name(key.1));
            // Web Animations §Calculating the result of an effect stack.
            // A native transition replaces its property's entire lower
            // stack. Locate it only for properties touched by script.
            let native = |index| {
                self.running.get(&(target, index)).filter(|r| {
                    r.controller
                        .as_ref()
                        .is_none_or(|c| !c.substitute && c.progress.is_some())
                })
            };
            let Some(effect) = self.replacements.get_mut(&key) else {
                continue;
            };
            let sampled = effect.sample(dom, target, t, |name| {
                let index = property_index(name)?;
                if let Some(prior) = out.get(&(target, index)) {
                    return Some(prior.clone());
                }
                if let Some(r) = native(index)
                    && (r.generation, property_name(index)) < priority
                {
                    let color = || {
                        target_value(dom, target, "color")
                            .and_then(|v| values::Color::parse(dom, target.0, &v))
                    };
                    return Some(r.value(now, &color).css(index));
                }
                if index < PROPERTIES.len() {
                    self.before.get(&target)?[index]
                        .as_ref()
                        .map(|v| v.css(index))
                } else {
                    self.before_extended.get(&target)?[index - PROPERTIES.len()]
                        .as_ref()
                        .map(|v| v.css(index))
                }
            });
            for (name, value) in sampled {
                if let Some(index) = property_index(name)
                    && native(index).is_none_or(|r| (r.generation, name) < priority)
                {
                    out.insert((target, index), value);
                }
            }
        }
        out
    }
}

impl Dom {
    pub(crate) fn set_transition_effect(
        &mut self,
        node: NodeId,
        pseudo: &str,
        uid: u64,
        name: &str,
        source: &str,
    ) -> bool {
        let (Some(target), Some(index)) = (
            super::super::animations::script::target(node, pseudo),
            property_index(name),
        ) else {
            return false;
        };
        let key = (target, index);
        if !self
            .transitions
            .running
            .get(&key)
            .and_then(|r| r.controller.as_ref())
            .is_some_and(|c| c.id == uid && c.substitute)
        {
            return false;
        }
        let effect = if source.is_empty() {
            None
        } else {
            TransitionEffect::new(self, target, source)
        };
        self.transitions.sample_changed = true;
        if let Some(effect) = effect {
            self.transitions.replacements.insert(key, effect);
            true
        } else {
            self.transitions.replacements.remove(&key);
            false
        }
    }
}
