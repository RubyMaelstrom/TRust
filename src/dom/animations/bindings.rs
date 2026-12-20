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
    pub(super) refresh: bool,
    pub(in crate::dom) document: NodeId,
    pub(in crate::dom) substitute: bool,
}
impl Controller {
    pub(in crate::dom) fn new(progress: Option<f64>, document: NodeId) -> Self {
        // Distinguish subsequent animations of the same name/property,
        // including ones created in different documents of the same agent.
        static NEXT: AtomicU64 = AtomicU64::new(1);
        Self {
            id: NEXT.fetch_add(1, Ordering::Relaxed),
            refresh: false,
            document,
            substitute: false,
            progress,
        }
    }
}

pub(in crate::dom) struct Query {
    pub(in crate::dom) document: NodeId,
    all: bool,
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
                    && (self.all
                        || node == self.root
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
}

// CSS Animations 2 #keyframe-processing. Retain the declared frames
// separately: computed endpoints depend on today's effect target, which
// need not be the owning element or even in the same document.
#[derive(serde::Deserialize, serde::Serialize)]
struct CssFrame(f32, String, String, Vec<(String, String)>);

fn specified_frames(rule: &KeyframesRule, default: &str) -> String {
    let mut frames = Vec::new();
    let mut slots = FxHashMap::<(u32, &str, &str), usize>::default();
    let mut names = rule.properties.keys().collect::<Vec<_>>();
    names.sort();
    for name in names {
        for frame in &rule.properties[name] {
            let easing = rule
                .easings
                .iter()
                .find(|(at, _)| *at == frame.offset)
                .map(|(_, e)| e.as_str())
                .unwrap_or(default);
            let composite = frame.composition.map_or("auto", Composition::name);
            let index = *slots
                .entry((frame.offset.to_bits(), easing, composite))
                .or_insert_with(|| {
                    let easing =
                        transitions::normalized_easing(easing).unwrap_or_else(|| easing.to_owned());
                    frames.push(CssFrame(frame.offset, easing, composite.into(), vec![]));
                    frames.len() - 1
                });
            frames[index].3.push((name.to_owned(), frame.value.clone()));
        }
    }
    frames.sort_by(|a, b| a.0.total_cmp(&b.0));
    serde_json::to_string(&frames).expect("CSS frame array")
}

impl Dom {
    /// Web Animations #dom-keyframeeffect-getkeyframes. Do the potentially
    /// expensive target-dependent computation only when inspecting an
    /// effect. In particular, reading playState doesn't need these values.
    pub(crate) fn computed_animation_frames(
        &self,
        id: NodeId,
        pseudo: &str,
        source: &str,
        default: &str,
    ) -> Option<String> {
        let target = script::target(id, pseudo)?;
        let mut frames: Vec<CssFrame> = serde_json::from_str(source).ok()?;
        if !self.is_connected(id) {
            return None;
        }
        let previous = self.animations.excluded.replace(Some(target));
        let mut endpoints = std::collections::BTreeMap::<String, (bool, bool)>::new();
        for CssFrame(at, easing, _, properties) in &mut frames {
            if needs_substitution(easing) {
                let text = ComputeView(self).resolve_property_functions(
                    id,
                    target.1,
                    "animation-timing-function",
                    easing.clone(),
                );
                *easing =
                    transitions::normalized_easing(&text).unwrap_or_else(|| default.to_owned());
            }
            for (name, text) in properties {
                if let Some(physical) = self.logical_property(id, target.1, name) {
                    *name = physical;
                }
                let defined = endpoints.entry(name.clone()).or_default();
                defined.0 |= *at == 0.;
                defined.1 |= *at == 1.;
                *text = self.animation_frame_css(
                    target,
                    name,
                    self.keyframe_value(target, name, text)
                        .unwrap_or_else(|| self.underlying_value(target, name)),
                );
            }
        }
        for (at, initial) in [(0., true), (1., false)] {
            let mut pairs = vec![];
            for (name, (from, to)) in &endpoints {
                if if initial { *from } else { *to } {
                    continue;
                }
                let text =
                    self.animation_frame_css(target, name, self.underlying_value(target, name));
                if !text.is_empty() {
                    pairs.push((name.clone(), text));
                }
            }
            if pairs.is_empty() {
                continue;
            }
            if let Some(existing) = frames
                .iter_mut()
                .find(|f| f.0 == at && f.1 == default && (f.2 == "replace" || f.2 == "auto"))
            {
                existing.3.extend(pairs);
            } else {
                let index = if initial { 0 } else { frames.len() };
                frames.insert(
                    index,
                    CssFrame(at, default.to_owned(), "replace".into(), pairs),
                );
            }
        }
        self.animations.excluded.set(previous);
        serde_json::to_string(&frames).ok()
    }

    fn animation_frame_css(&self, target: StyleTarget, name: &str, mut text: String) -> String {
        if text.eq_ignore_ascii_case("currentcolor") {
            text = self.underlying_value(target, "color");
        }
        let kind = Kind::of(name);
        let vp = Vp {
            w: self.viewport_px.0,
            h: self.viewport_px.1,
        };
        let value = Value::parse(self, target.0, kind, &text, vp);
        match value {
            Value::Transform(t) => t.computed_css(),
            _ => value.final_css(kind),
        }
    }
}

impl Dom {
    /// mode: -1 updates only previous exposures, 0 selects an element,
    /// 1 selects a tree without crossing shadow roots, 2 supplies event targets.
    pub(crate) fn declared_animations(&mut self, root: NodeId, mode: i32) -> Vec<Json> {
        let query = Query {
            document: self.owner_document(root).unwrap_or(root),
            root,
            all: mode == 2,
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
        let styles = self.style_index();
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
                if let Some(c) = &mut a.controller
                    && !std::mem::take(&mut c.refresh)
                {
                    out.push(json!(c.id));
                    continue;
                }
                let local = a.current(now);
                let initial = starts.contains(&(target, position))
                    || a.phase == Phase::Before && local == 0. && a.start == now;
                let progress = a.sample_progress(now);
                claimed |= a.controller.is_none();
                let uid = a
                    .controller
                    .get_or_insert_with(|| Controller::new(progress, query.document))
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
                let easing = timing.easing.css();
                let source = styles
                    .keyframes
                    .get(&a.name)
                    .map(|rule| specified_frames(rule, &easing));
                out.push(json!({
                    "uid":uid,"class":1,"name":a.name,"node":id,"pseudo":pseudo_selector(target),
                    "tree":el.tree_order,"position":position,"local":local*1000.,"pending":initial,
                    "running":timing.running,"phase":if initial {"idle"} else {phase},
                    "timing":{"delay":timing.delay*1000.,"duration":timing.duration*1000.,
                              "fill":fill,"direction":direction,"iterations":timing.iterations},
                    "composite":a.composition.name(),"source":source,"defaultEasing":easing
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
        substitute: bool,
    ) -> bool {
        let Some(target) = script::target(node, pseudo) else {
            return false;
        };
        if let Some(name) = transition {
            return self.drive_css_transition(target, uid, name, progress, substitute);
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
