//! CSS Animations 2 #the-CSSAnimation-interface, #animation-composite-order
//! and CSS Transitions 2 #the-CSSTransition-interface. Only animations
//! queried by script need Window wrappers. Native ownership stays with the
//! existing style-change algorithms, which match repeated names backwards,
//! decide whether a transition reverses, and detect disassociation.
use super::*;
use serde_json::{Value as Json, json};
use std::sync::atomic::{AtomicU64, Ordering};

#[derive(Clone, Debug, PartialEq)]
pub(in crate::dom) struct Controller {
    pub(in crate::dom) id: u64,
    pub(in crate::dom) progress: Option<f64>,
}
impl Controller {
    pub(in crate::dom) fn new(progress: Option<f64>) -> Self {
        // Distinguish subsequent animations of the same name/property,
        // including ones created in different documents of the same agent.
        static NEXT: AtomicU64 = AtomicU64::new(1);
        Self {
            id: NEXT.fetch_add(1, Ordering::Relaxed),
            progress,
        }
    }
}

pub(in crate::dom) struct Query {
    document: NodeId,
    root: NodeId,
    subtree: bool,
    refresh: bool,
}
impl Query {
    pub(in crate::dom) fn selects(
        &self,
        dom: &Dom,
        (node, _): StyleTarget,
        observed: bool,
    ) -> bool {
        dom.owner_document(node) == Some(self.document)
            && (observed
                || !self.refresh
                    && (node == self.root
                        || self.subtree
                            && std::iter::successors(Some(node), |&id| dom.node(id).parent)
                                .any(|ancestor| ancestor == self.root)))
    }
}

impl Composition {
    fn name(self) -> &'static str {
        match self {
            Self::Replace => "replace",
            Self::Add => "add",
            Self::Accumulate => "accumulate",
        }
    }
}

impl Animation {
    pub(super) fn sample_progress(&self, now: f64) -> Option<f64> {
        match &self.controller {
            Some(control) => control.progress,
            None => self.timing.progress(self.current(now)).map(|v| v.0),
        }
    }

    // CSS Animations 2 #keyframe-processing. Group by offset, timing
    // function and composition. Synthesize missing endpoint values from
    // the underlying computed style, never a previous animation sample.
    fn public_keyframes(&self) -> Vec<Json> {
        let default_easing = self.timing.easing.css();
        let mut result = Vec::new();
        let mut slots = FxHashMap::<(u64, String, &'static str), usize>::default();
        for track in &self.tracks {
            let name = PROPS[usize::from(track.property)].name;
            for frame in &track.frames {
                let easing = frame
                    .easing
                    .as_ref()
                    .map(Easing::css)
                    .unwrap_or_else(|| default_easing.clone());
                let composite = if frame.composition == self.composition || frame.value.is_none() {
                    "auto"
                } else {
                    frame.composition.name()
                };
                let index = *slots
                    .entry((frame.offset.to_bits(), easing.clone(), composite))
                    .or_insert_with(|| {
                        let offset = frame.offset as f32;
                        result.push(json!([offset, easing, composite, []]));
                        result.len() - 1
                    });
                let value = frame.value.as_ref().unwrap_or(&track.underlying);
                let text = match value {
                    Value::Transform(t) => t.computed_css(),
                    _ => value.css(track.kind),
                };
                result[index][3]
                    .as_array_mut()
                    .expect("keyframe pairs")
                    .push(json!([name, text]));
            }
        }
        result.sort_by(|a, b| {
            a[0].as_f64()
                .unwrap_or_default()
                .total_cmp(&b[0].as_f64().unwrap_or_default())
        });
        result
    }
}

impl Dom {
    /// mode: -1 updates only previous exposures, 0 selects an element,
    /// 1 selects a tree, without crossing shadow roots.
    pub(crate) fn declared_animations(&mut self, root: NodeId, mode: i32) -> Vec<Json> {
        let query = Query {
            document: self.owner_document(root).unwrap_or(root),
            root,
            subtree: mode > 0,
            refresh: mode < 0,
        };
        let mut out = vec![];
        self.collect_css_transitions(&query, &mut out);
        if self.animations.elements.is_empty() {
            return out;
        }
        let now = self.animations.now;
        let selected = self
            .animations
            .elements
            .iter()
            .filter_map(|(&target, el)| {
                query
                    .selects(
                        self,
                        target,
                        el.animations.iter().any(|a| a.controller.is_some()),
                    )
                    .then_some(target)
            })
            .collect::<FxHashSet<_>>();
        if selected.is_empty() {
            return out;
        }
        let mut starts = FxHashSet::default();
        self.animations.events.retain(|e| {
            let (id, name, kind, _, pseudo) = &e.event;
            let Some(target) = script::target(*id, pseudo) else {
                return true;
            };
            if *kind == "animationcancel" || !selected.contains(&target) {
                return true;
            }
            let Some(a) = self
                .animations
                .elements
                .get(&target)
                .and_then(|el| el.animations.get(e.index))
            else {
                return true;
            };
            if &a.name != name || query.refresh && a.controller.is_none() {
                return true;
            }
            if *kind == "animationstart" {
                starts.insert((target, e.index));
            }
            false
        });
        for target in selected {
            let (id, _) = target;
            let el = self
                .animations
                .elements
                .get_mut(&target)
                .expect("selected animation");
            let mut claimed = false;
            for (position, a) in el.animations.iter_mut().enumerate() {
                if query.refresh && a.controller.is_none() {
                    continue;
                }
                let local = a.current(now);
                let initial = starts.contains(&(target, position))
                    || a.phase == Phase::Before && local == 0. && a.start == now;
                let progress = a.sample_progress(now);
                claimed |= a.controller.is_none();
                let uid = a
                    .controller
                    .get_or_insert_with(|| Controller::new(progress))
                    .id;
                let timing = &a.timing;
                let phase = match a.phase {
                    Phase::Idle => "idle",
                    Phase::Before => "before",
                    Phase::Active => "active",
                    Phase::After => "after",
                };
                let direction = match timing.direction {
                    Direction::Normal => "normal",
                    Direction::Reverse => "reverse",
                    Direction::Alternate => "alternate",
                    Direction::AlternateReverse => "alternate-reverse",
                };
                let fill = match timing.fill {
                    Fill::None => "none",
                    Fill::Backwards => "backwards",
                    Fill::Forwards => "forwards",
                    Fill::Both => "both",
                };
                out.push(json!({
                    "uid":uid,"class":1,"name":a.name,"node":id,"pseudo":pseudo_selector(target),
                    "tree":el.tree_order,"position":position,"local":local*1000.,"pending":initial,
                    "running":timing.running,"phase":if initial {"idle"} else {phase},
                    "timing":{"delay":timing.delay*1000.,"duration":timing.duration*1000.,
                              "fill":fill,"direction":direction,"iterations":timing.iterations},
                    "composite":a.composition.name(),"frames":a.public_keyframes()
                }));
            }
            if claimed {
                self.animations.invalidate(id);
                self.animations.generation = self.animations.generation.wrapping_add(1);
            }
        }
        out
    }

    pub(crate) fn drive_declared_animation(
        &mut self,
        node: NodeId,
        pseudo: &str,
        uid: u64,
        transition: Option<&str>,
        progress: Option<f64>,
    ) -> bool {
        let Some(target) = script::target(node, pseudo) else {
            return false;
        };
        if let Some(name) = transition {
            return self.drive_css_transition(target, uid, name, progress);
        }
        let Some(el) = self.animations.elements.get_mut(&target) else {
            return false;
        };
        let Some(control) = el
            .animations
            .iter_mut()
            .filter_map(|a| a.controller.as_mut())
            .find(|c| c.id == uid)
        else {
            return false;
        };
        if control.progress != progress {
            control.progress = progress;
            self.animations.script_dirty = true;
        }
        true
    }

    pub(crate) fn observed_css_animation(&self, id: NodeId) -> bool {
        self.animations
            .elements
            .get(&(id, None))
            .is_some_and(|el| el.animations.iter().any(|a| a.controller.is_some()))
    }
}
