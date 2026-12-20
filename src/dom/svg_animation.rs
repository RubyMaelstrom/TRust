//! SVG Animations Level 2 #RelationshipToSMILAnimation, #TimingAttributes,
//! #InterfaceSVGAnimationElement, #InterfaceSVGSVGElement. An outermost
//! SVG owns its timeline. Clocks run on the owning document's rendering
//! sample, independently of CSS animation play state. No timers poll a
//! paused or completed timeline. Timing is independent of target validity.
//!
//! SMIL Animation §3.5 keeps presentation values distinct from attributes.
//! A sample is never an attribute mutation or the underlying value of
//! the next sample. SVG 2 #ClassAttribute explicitly makes the class
//! list available to styling. Publish it to the matcher separately.

use super::{Dom, NodeId};
use graph::{Contribution, Frame, Graph};
use rustc_hash::{FxHashMap, FxHashSet};
use serde::Serialize;

mod graph;
mod timing;
mod transforms;
mod values;

#[derive(Default)]
struct Timeline {
    /// Document time on entering playback. None until SVG load.
    origin: Option<f64>,
    position: f64,
    paused: bool,
    /// A time set before the document starts is applied once at load.
    pending_seek: bool,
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
        } else {
            self.pending_seek = self.position > 0.;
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
    programs: values::Programs,
    effects: Vec<Contribution>,
    values: values::Values,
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
    // Keyed by target, with the owner document to avoid clearing an
    // adopted element's new presentation from its old timeline.
    pub(super) classes: FxHashMap<NodeId, (NodeId, String)>,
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
        self.classes.remove(&node);
        self.documents.remove(&node);
    }

    pub(super) fn retain_nodes(&mut self, valid: &impl Fn(NodeId) -> bool) {
        self.roots.retain(|&n| valid(n));
        self.animations.retain(|&n| valid(n));
        self.classes.retain(|&n, (doc, _)| valid(n) && valid(*doc));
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
        self.programs = values::compile(dom, &mut self.graph);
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
        let mut next = frame.next;
        for clock in self.clocks.values_mut() {
            if clock.origin.is_some() {
                clock.pending_seek = false;
            }
        }
        // SMIL §3.5. Stable sorting puts later document-order effects on
        // top for simultaneous starts. Frozen effects keep their priority.
        // SVG Animations #Inheritance, CSS Color 4 #currentcolor-color.
        // Finish a parent's paint before its descendants and color
        // before dependent paints. This never reorders one stack.
        self.effects.sort_by(|a, b| {
            a.paint_order
                .cmp(&b.paint_order)
                .then_with(|| a.sample.begin.total_cmp(&b.sample.begin))
        });
        let values = values::compose(dom, &self.programs, &self.effects, now, &mut next);
        let changed: Vec<_> = self
            .values
            .iter()
            .filter_map(|(node, old)| {
                (values.get(node) != Some(old) && dom.is_valid(*node)).then_some(*node)
            })
            .chain(
                values
                    .keys()
                    .filter(|id| !self.values.contains_key(*id))
                    .copied(),
            )
            .collect();
        for &node in &changed {
            let old = self
                .values
                .get(&node)
                .and_then(|v| v.get("class"))
                .map(|p| &p.text);
            let new = values
                .get(&node)
                .and_then(|v| v.get("class"))
                .map(|p| &p.text);
            if old != new {
                dom.set_animated_class(document, node, new);
            }
        }
        self.values = values;
        dom.invalidate_animation_layout(&changed);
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
    /// SVG 2 #ClassAttribute, Selectors 4 #class-html. Expire exactly
    /// the selector and style dependencies a class change could affect.
    /// The base attribute, DOM revision and mutation records stay intact.
    fn set_animated_class(&mut self, document: NodeId, id: NodeId, new: Option<&String>) {
        let classes = &mut self.svg_animation.classes;
        if new.is_none()
            && classes
                .get(&id)
                .is_some_and(|(owner, _)| *owner != document)
        {
            return;
        }
        let previous = match new {
            Some(value) => classes.insert(id, (document, value.clone())),
            None => classes.remove(&id),
        };
        let old = previous
            .map(|(_, v)| v)
            .unwrap_or_else(|| self.attr(id, "class").unwrap_or_default().to_owned());
        self.class_cache.get_mut().invalidate(id);
        let impact = self.invalidate_attribute_selectors(id, "class", Some(&old));
        self.invalidate_attribute_style_values(id, "class", impact);
        self.paint_journal.note(id);
    }

    /// CSS and geometry reads sample at the document timeline's current
    /// time. A synchronous read does not advance any other document.
    pub(crate) fn sync_svg_presentations(&mut self, now: f64) {
        if self.svg_animation.animations.is_empty() {
            return;
        }
        let dirty: Vec<_> = self
            .svg_animation
            .documents
            .iter()
            .filter_map(|(&document, scene)| {
                (self.is_connected(document)
                    && (scene.epoch != Some(self.epoch())
                        || (scene.sampled_at != Some(now)
                            && scene.next.is_some_and(|at| at <= now))))
                .then_some(document)
            })
            .collect();
        for doc in dirty {
            self.svg_advance(doc, now, Action::Read);
        }
    }

    pub(super) fn extend_svg_animation_targets(&self, nodes: &mut FxHashSet<NodeId>) {
        for scene in self.svg_animation.documents.values() {
            nodes.extend(scene.values.keys().copied());
        }
    }

    fn svg_presentation(&self, id: NodeId) -> Option<&FxHashMap<String, values::Presentation>> {
        if self.svg_animation.animations.is_empty() {
            return None;
        }
        self.svg_animation
            .documents
            .get(&self.owner_document(id)?)?
            .values
            .get(&id)
    }

    pub(super) fn has_svg_presentation(&self, id: NodeId) -> bool {
        self.svg_presentation(id).is_some()
    }

    pub(super) fn svg_animation_style(&self, id: NodeId, name: &str) -> Option<String> {
        if name == "path-length"
            && let Some(n) = self.svg_animated_value(id, "pathLength")
        {
            return Some(format!("{n}px"));
        }
        let raw = self.svg_animated_value(id, name)?;
        values::property_value(self.tag_name(id)?, name, raw)
    }

    pub(super) fn svg_supplemental_transform(&self, id: NodeId) -> Option<&str> {
        self.svg_animated_value(id, values::MOTION)
    }

    pub(super) fn svg_motion_transform(&self, id: NodeId) -> Option<String> {
        let motion = self.svg_supplemental_transform(id)?;
        let original = self
            .svg_animated_value(id, "transform")
            .map(str::to_owned)
            .or_else(|| transforms::base(self, id, "transform"));
        Some(if let Some(original) = original {
            format!("{original} {motion}")
        } else {
            motion.to_owned()
        })
    }

    /// Serialize only sampled SVG attributes into the isolated paint
    /// document. Keep authored attributes intact for selectors, mutation
    /// observers, serialization, cloneNode and SVGAnimated*.baseVal.
    pub(super) fn svg_presentation_attrs<'a>(
        &self,
        id: NodeId,
        attrs: &'a [super::Attribute],
    ) -> std::borrow::Cow<'a, [super::Attribute]> {
        use super::{Attribute, QualName, ns};
        let properties = self.svg_presentation(id);
        let path = if self.tag_name(id) == Some("path") {
            self.svg_path_override(id)
        } else {
            None
        };
        if properties.is_none() && path.is_none() {
            return std::borrow::Cow::Borrowed(attrs);
        }
        let transform = self.svg_motion_transform(id);
        let mut presented = attrs.to_vec();
        for (name, value) in properties
            .into_iter()
            .flatten()
            .filter(|(name, _)| {
                *name != "d"
                    && *name != values::MOTION
                    && !(transform.is_some() && *name == "transform")
            })
            .map(|(name, value)| (name.as_str(), value.text.as_str()))
            .chain(path.as_deref().map(|path| ("d", path)))
            .chain(transform.as_deref().map(|value| ("transform", value)))
        {
            // References are rewritten by the SVG dependency resolver.
            if name == "href" {
                continue;
            }
            if let Some(attr) = presented
                .iter_mut()
                .find(|a| a.name.ns.is_empty() && &*a.name.local == name)
            {
                attr.value = value.into();
            } else {
                presented.push(Attribute {
                    name: QualName::new(None, ns!(), name.into()),
                    value: value.into(),
                });
            }
        }
        std::borrow::Cow::Owned(presented)
    }

    pub(crate) fn svg_animation_next_change(&self) -> Option<f64> {
        self.svg_animation
            .documents
            .iter()
            .filter(|(document, _)| self.is_connected(**document))
            .filter_map(|(_, scene)| {
                // A new timing element can be inserted by a microtask
                // after the last frame sampled, with no other reason
                // (timer, rAF, layout) to request another opportunity.
                let changed = scene.epoch != Some(self.epoch())
                    && scene.loaded
                    && (!self.svg_animation.animations.is_empty()
                        || !scene.values.is_empty()
                        || self.svg_animation.roots.len() != scene.known.len());
                if changed
                    || !scene.events.is_empty()
                    || !scene.loads.is_empty()
                    || scene.listeners_changed
                {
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
        self.svg_presentation(node)?
            .get(name)
            .map(|v| v.text.as_str())
    }

    pub(crate) fn svg_reflected_value(&self, node: NodeId, name: &str) -> Option<String> {
        self.svg_presentation(node)?
            .get(name)
            .map(values::Presentation::reflected)
    }

    pub(crate) fn svg_event_subscriptions(&mut self, document: NodeId, now: f64) -> Option<String> {
        if self.svg_animation.animations.is_empty() {
            return None;
        }
        self.svg_advance(document, now, Action::Read);
        let scene = self.svg_animation.documents.get_mut(&document)?;
        scene.listeners_changed = false;
        scene
            .graph
            .listens()
            .then(|| serde_json::to_string(&scene.graph.watches()).unwrap())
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
                    let settled = op == "seek"
                        && node == root
                        && scene.graph.settled_seek(clock.time(now), value);
                    match op {
                        "pause" | "unpause" if node == root => clock.pause(now, op == "pause"),
                        "seek" if node == root => clock.set(now, value),
                        "begin" | "end" if animation(self, node) => scene.graph.add_time(
                            node,
                            op == "end",
                            clock.time(now).unwrap_or(0.),
                            value,
                        ),
                        _ => {}
                    }
                    if !settled {
                        let seek = (op == "seek").then_some(root);
                        scene.update(self, document, now, seek, true);
                    }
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
            + self.classes.capacity() * size_of::<(NodeId, (NodeId, String))>()
            + self
                .classes
                .values()
                .map(|(_, value)| value.capacity())
                .sum::<usize>()
            + self.documents.capacity() * size_of::<(NodeId, Scene)>()
            + self
                .documents
                .values()
                .map(|scene| {
                    scene.languages.capacity()
                        + scene.clocks.capacity() * size_of::<(NodeId, Timeline)>()
                        + scene.graph.retained_bytes()
                        + scene.programs.capacity() * size_of::<(NodeId, values::Program)>()
                        + scene
                            .programs
                            .values()
                            .map(values::Program::retained_bytes)
                            .sum::<usize>()
                        + scene.events.capacity() * size_of::<TimeEvent>()
                        + (scene.loads.capacity() + scene.known.capacity()) * size_of::<NodeId>()
                        + scene.effects.capacity() * size_of::<Contribution>()
                        + scene.values.capacity()
                            * size_of::<(NodeId, FxHashMap<String, values::Presentation>)>()
                        + scene
                            .values
                            .values()
                            .map(|properties| {
                                properties.capacity() * size_of::<(String, values::Presentation)>()
                                    + properties
                                        .iter()
                                        .map(|(k, v)| k.capacity() + v.text.capacity())
                                        .sum::<usize>()
                            })
                            .sum::<usize>()
                })
                .sum::<usize>()
    }
}
