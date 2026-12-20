//! SVG Animations Level 2 #RelationshipToSMILAnimation, #TimingAttributes,
//! #InterfaceSVGAnimationElement, #InterfaceSVGSVGElement. An outermost
//! SVG owns its timeline. Clocks run on the owning document's rendering
//! sample, independently of CSS animation play state. No timers poll a
//! paused or completed timeline. Timing is independent of target validity.
//!
//! SMIL Animation §3.5 keeps presentation values distinct from attributes.
//! A sampled effect must never become an attribute mutation, a selector
//! input or the underlying value of the next sample.

use super::{Dom, NodeId};
use graph::{Contribution, Frame, Graph};
use rustc_hash::{FxHashMap, FxHashSet};
use serde::Serialize;

mod graph;
mod timing;

#[derive(Default)]
struct Timeline {
    /// Document time on entering playback. None until SVG load.
    origin: Option<f64>,
    position: f64,
    paused: bool,
}
impl Timeline {
    fn time(&self, now: f64) -> Option<f64> {
        let origin = self.origin?;
        Some(
            self.position
                + if self.paused {
                    0.
                } else {
                    (now - origin).max(0.)
                },
        )
    }

    fn deadline(&self, now: f64, time: f64) -> f64 {
        if !self.paused
            && let Some(at) = self.time(now)
        {
            now + (time - at).max(0.)
        } else {
            f64::INFINITY
        }
    }

    fn set(&mut self, now: f64, seconds: f64) {
        self.position = seconds.max(0.);
        if self.origin.is_some() {
            self.origin = Some(now);
        }
    }

    fn pause(&mut self, now: f64, paused: bool) {
        if self.paused != paused {
            if let Some(at) = self.time(now) {
                self.set(now, at);
            }
            self.paused = paused;
        }
    }
}

#[derive(Serialize)]
struct TimeEvent {
    node: NodeId,
    kind: &'static str,
    detail: u32,
    #[serde(skip)]
    at: f64,
}

#[derive(Default)]
struct Scene {
    loaded: bool,
    languages: String,
    clocks: FxHashMap<NodeId, Timeline>,
    graph: Graph,
    events: Vec<TimeEvent>,
    loads: Vec<NodeId>,
    known: FxHashSet<NodeId>,
    /// Mutation generation for element order, ID bindings, timing
    /// attributes and presentation inputs. Sampling never changes it.
    epoch: Option<u64>,
    listeners_changed: bool,
    next: Option<f64>,
    sampled_at: Option<f64>,
    effects: Vec<Contribution>,
    values: FxHashMap<NodeId, FxHashMap<String, String>>,
}

fn animation(dom: &Dom, node: NodeId) -> bool {
    matches!(
        dom.tag_name(node),
        Some("animate" | "animateTransform" | "animateMotion" | "set")
    ) && dom.is_svg_element(node)
}

#[derive(Default)]
pub(super) struct State {
    /// Allocation-time index. Most documents contain no timed elements,
    /// even when they use SVG icons.
    roots: FxHashSet<NodeId>,
    animations: FxHashSet<NodeId>,
    documents: FxHashMap<NodeId, Scene>,
}

impl State {
    pub(super) fn register(&mut self, node: NodeId, name: &str) {
        match name {
            "svg" => {
                self.roots.insert(node);
            }
            "animate" | "animateTransform" | "animateMotion" | "set" => {
                self.animations.insert(node);
            }
            _ => {}
        }
    }

    pub(super) fn remove_node(&mut self, node: NodeId) {
        self.roots.remove(&node);
        self.animations.remove(&node);
        self.documents.remove(&node);
    }

    pub(super) fn retain_nodes(&mut self, valid: &impl Fn(NodeId) -> bool) {
        self.roots.retain(|&n| valid(n));
        self.animations.retain(|&n| valid(n));
        self.documents.retain(|&n, _| valid(n));
    }

    pub(super) fn visit_gc_roots(&self, dom: &Dom, visit: &mut impl FnMut(NodeId)) {
        for (&document, scene) in &self.documents {
            if !dom.is_connected(document) {
                continue;
            }
            for e in &scene.events {
                visit(e.node);
            }
            for &node in &scene.loads {
                visit(node);
            }
        }
    }
}

impl Scene {
    fn scan(&mut self, dom: &Dom, document: NodeId, now: f64) {
        let mut ordered = Vec::new();
        let mut connected = FxHashSet::default();
        let candidates = &dom.svg_animation;
        let indexed =
            |&node: &NodeId| dom.owner_document(node) == Some(document) && dom.is_connected(node);
        let has_animations = candidates.animations.iter().any(indexed);
        // Avoid enumerating the entire HTML tree for static icons. For
        // animations, collect document order and fragment names together.
        if has_animations {
            dom.visit_shadow_including_subtree(document, |id| {
                if dom.owner_document(id) == Some(document)
                    && (candidates.animations.contains(&id)
                        || dom.get_attribute_ns(id, None, "id").is_some())
                {
                    ordered.push(id);
                }
                true
            });
        }
        for &node in candidates.roots.iter().filter(|id| indexed(id)) {
            let started = self.loaded
                || dom.get_attribute_ns(node, None, "timelinebegin") == Some("loadbegin");
            if self.loaded {
                connected.insert(node);
                if !self.known.contains(&node) {
                    self.loads.push(node);
                }
            }
            if started && dom.svg_outermost(node) == Some(node) {
                self.clocks
                    .entry(node)
                    .or_default()
                    .origin
                    .get_or_insert(now);
            }
        }
        if self.loads.len() > 1 {
            // Child SVG load events precede the containing SVG's event.
            let pending: FxHashSet<_> = self.loads.drain(..).collect();
            dom.visit_shadow_including_subtree(document, |node| {
                if pending.contains(&node) {
                    self.loads.push(node);
                }
                true
            });
            self.loads.reverse();
        }
        self.known = connected;
        self.clocks
            .retain(|&node, _| dom.is_valid(node) && dom.owner_document(node) == Some(document));
        let was_listening = self.graph.listens();
        self.graph.rescan(dom, document, &ordered, &self.languages);
        self.listeners_changed |= was_listening || self.graph.listens();
        self.epoch = Some(dom.epoch());
    }

    fn update(
        &mut self,
        dom: &mut Dom,
        document: NodeId,
        now: f64,
        seek: Option<NodeId>,
        force: bool,
    ) {
        let dirty = self.epoch != Some(dom.epoch());
        if dirty {
            self.scan(dom, document, now);
        }
        if !dirty && !force && (self.sampled_at == Some(now) || self.next.is_none_or(|at| at > now))
        {
            return;
        }
        self.sampled_at = Some(now);
        self.effects.clear();
        let mut frame = Frame {
            clocks: &self.clocks,
            now,
            seeking: seek,
            events: &mut self.events,
            effects: &mut self.effects,
            next: f64::INFINITY,
        };
        self.graph.sample(&mut frame);
        let next = frame.next;
        // SMIL §3.5. Stable sorting puts later document-order effects on
        // top for simultaneous starts. Frozen effects keep their priority.
        self.effects
            .sort_by(|a, b| a.sample.begin.total_cmp(&b.sample.begin));
        let mut values = FxHashMap::default();
        for effect in &self.effects {
            if dom.tag_name(effect.node) != Some("set") {
                continue;
            }
            let Some(name) = dom.get_attribute_ns(effect.node, None, "attributeName") else {
                continue;
            };
            let Some(to) = dom.get_attribute_ns(effect.node, None, "to") else {
                continue;
            };
            if (name == "href"
                || name == "xlink:href"
                    && dom.get_attribute_ns(effect.target, None, "href").is_none())
                && matches!(
                    dom.tag_name(effect.target),
                    Some(
                        "a" | "use"
                            | "image"
                            | "textPath"
                            | "linearGradient"
                            | "radialGradient"
                            | "pattern"
                            | "feImage"
                    )
                )
            {
                values
                    .entry(effect.target)
                    .or_insert_with(FxHashMap::default)
                    .insert(String::from("href"), to.to_owned());
            }
        }
        self.values = values;
        self.next = next.is_finite().then_some(next);
    }

    fn dispatch_batch(&mut self) -> Option<String> {
        if self.loads.is_empty() && self.events.is_empty() && !self.listeners_changed {
            return None;
        }
        let types = self.listeners_changed.then(|| self.graph.watches());
        self.listeners_changed = false;
        let batch = serde_json::to_string(&(&self.loads, &self.events, types)).ok();
        self.loads.clear();
        self.events.clear();
        batch
    }
}

impl Dom {
    pub(crate) fn svg_animation_next_change(&self) -> Option<f64> {
        self.svg_animation
            .documents
            .iter()
            .filter(|(document, _)| self.is_connected(**document))
            .filter_map(|(_, scene)| {
                if !scene.events.is_empty() || !scene.loads.is_empty() || scene.listeners_changed {
                    Some(0.)
                } else {
                    scene.next
                }
            })
            .min_by(f64::total_cmp)
    }

    pub(crate) fn svg_animation_time(&self, id: NodeId, now: f64) -> f64 {
        self.svg_timeline(id)
            .and_then(|t| t.time(now))
            .unwrap_or(0.)
    }

    fn svg_timeline(&self, id: NodeId) -> Option<&Timeline> {
        let scene = self
            .svg_animation
            .documents
            .get(&self.owner_document(id)?)?;
        scene.clocks.get(&self.svg_outermost(id)?)
    }

    pub(crate) fn svg_animation_paused(&self, id: NodeId) -> bool {
        self.svg_timeline(id).is_some_and(|t| t.paused)
    }

    pub(crate) fn svg_simple_duration(&self, node: NodeId) -> f64 {
        timing::simple_duration(self, node)
    }

    pub(crate) fn svg_animation_target(&self, node: NodeId) -> Option<NodeId> {
        graph::target(self, node)
    }

    pub(crate) fn svg_start_time(&self, id: NodeId, now: f64) -> Option<f64> {
        let scene = self
            .svg_animation
            .documents
            .get(&self.owner_document(id)?)?;
        scene.graph.start(id, self.svg_animation_time(id, now))
    }

    pub(crate) fn svg_animated_value(&self, node: NodeId, name: &str) -> Option<&str> {
        if self.svg_animation.animations.is_empty() {
            return None;
        }
        self.svg_animation
            .documents
            .get(&self.owner_document(node)?)?
            .values
            .get(&node)?
            .get(name)
            .map(String::as_str)
    }

    pub(crate) fn svg_advance(
        &mut self,
        document: NodeId,
        now: f64,
        action: Action<'_>,
    ) -> Option<String> {
        // Do not allocate a graph or serialize an empty event batch on
        // ordinary pages. A later insertion still sees the load record.
        if matches!(action, Action::Read | Action::Tick)
            && self.svg_animation.roots.is_empty()
            && !self
                .svg_animation
                .documents
                .get(&document)
                .is_some_and(|s| !s.known.is_empty() || !s.events.is_empty())
        {
            return None;
        }
        if matches!(action, Action::Tick | Action::Read)
            && let Some(scene) = self.svg_animation.documents.get(&document)
            && scene.epoch == Some(self.epoch())
            && scene.next.is_none_or(|at| at > now)
            && scene.loads.is_empty()
            && scene.events.is_empty()
            && !scene.listeners_changed
        {
            return None;
        }
        let mut scene = self
            .svg_animation
            .documents
            .remove(&document)
            .unwrap_or_default();
        let mut batch = None;
        if let Action::Load(languages) = action {
            scene.loaded = true;
            scene.languages = languages.to_owned();
            scene.epoch = None;
        }
        scene.update(self, document, now, None, false);
        match action {
            Action::Load(_) | Action::Tick => batch = scene.dispatch_batch(),
            Action::Read => {}
            Action::Control(node, op, value) => {
                if let Some(root) = self.svg_outermost(node) {
                    let clock = scene.clocks.entry(root).or_default();
                    match op {
                        "pause" | "unpause" if node == root => clock.pause(now, op == "pause"),
                        "seek" if node == root => clock.set(now, value),
                        "begin" | "end" if animation(self, node) => scene.graph.add_time(
                            node,
                            op == "end",
                            clock.time(now).unwrap_or(0.) + value,
                        ),
                        _ => {}
                    }
                    let seek = (op == "seek").then_some(root);
                    scene.update(self, document, now, seek, true);
                }
            }
            Action::Event(node, event, detail, key) => {
                if scene
                    .graph
                    .raise(&scene.clocks, node, event, detail, key, now)
                {
                    scene.update(self, document, now, None, true);
                }
            }
        }
        self.svg_animation.documents.insert(document, scene);
        batch
    }
}

pub(crate) enum Action<'a> {
    Load(&'a str),
    Tick,
    Read,
    Control(NodeId, &'a str, f64),
    Event(NodeId, &'a str, u32, Option<char>),
}

#[cfg(test)]
mod tests;

impl State {
    pub(super) fn retained_bytes(&self) -> usize {
        use std::mem::size_of;
        (self.roots.capacity() + self.animations.capacity()) * size_of::<NodeId>()
            + self.documents.capacity() * size_of::<(NodeId, Scene)>()
            + self
                .documents
                .values()
                .map(|scene| {
                    scene.languages.capacity()
                        + scene.clocks.capacity() * size_of::<(NodeId, Timeline)>()
                        + scene.graph.retained_bytes()
                        + scene.events.capacity() * size_of::<TimeEvent>()
                        + (scene.loads.capacity() + scene.known.capacity()) * size_of::<NodeId>()
                        + scene.effects.capacity() * size_of::<Contribution>()
                        + scene.values.capacity() * size_of::<(NodeId, FxHashMap<String, String>)>()
                        + scene
                            .values
                            .values()
                            .map(|properties| {
                                properties.capacity() * size_of::<(String, String)>()
                                    + properties
                                        .iter()
                                        .map(|(k, v)| k.capacity() + v.capacity())
                                        .sum::<usize>()
                            })
                            .sum::<usize>()
                })
                .sum::<usize>()
    }
}
