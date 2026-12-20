//! SMIL Animation §§3.3, 3.6.4 and 3.6.8. Rebuild a document's
//! dependency graph on mutation. Between mutations sample the resolved
//! intervals directly. A seek can skip any number of repeats in one step.

use super::{
    Dom, NodeId, TimeEvent, Timeline,
    timing::{self, Instances, Interval, Sample, Timing, Trigger},
};
use rustc_hash::FxHashMap;
use std::collections::VecDeque;

/// Limits on work expanded from a single timing update, including
/// mutually dependent syncbases and sub-clock-resolution repetitions.
const MAX_PROPAGATION: usize = 131_072;
const MAX_EVENTS: usize = 4096;

#[derive(Clone, Copy)]
struct Link {
    source: usize,
    from_end: bool,
    to_end: bool,
    offset: f64,
}

struct Watch {
    index: usize,
    event: String,
    repeat: Option<u32>,
    key: Option<char>,
    end: bool,
    offset: f64,
}

#[derive(Default)]
struct History {
    dynamic: Instances,
    at: Option<f64>,
    active: Option<f64>,
}

struct Animation {
    paint_order: usize,
    node: NodeId,
    root: NodeId,
    target: Option<NodeId>,
    timing: Timing,
    links: Vec<Link>,
    dependents: Vec<usize>,
    intervals: Vec<Interval>,
    history: History,
}

#[derive(Default)]
pub(super) struct Graph {
    items: Vec<Animation>,
    by_node: FxHashMap<NodeId, usize>,
    watches: FxHashMap<NodeId, Vec<Watch>>,
    rebuild_at: f64,
    has_syncbases: bool,
    has_runtime_ends: bool,
    static_after: Option<f64>,
    rebuild: bool,
}

fn conditions(dom: &Dom, node: NodeId, languages: &str) -> bool {
    // SVG 2 #ConditionalProcessing, SVG Animations #ConditionalProcessing.
    // TRust exposes no proprietary extension URLs.
    if dom
        .get_attribute_ns(node, None, "requiredExtensions")
        .is_some()
    {
        return false;
    }
    dom.get_attribute_ns(node, None, "systemLanguage")
        .is_none_or(|tags| {
            tags.split(',')
                .map(str::trim_ascii)
                .filter(|tag| !tag.is_empty())
                .any(|tag| {
                    languages.split(',').any(|lang| {
                        !lang.is_empty()
                            && tag
                                .get(..lang.len())
                                .is_some_and(|s| s.eq_ignore_ascii_case(lang))
                            && matches!(tag.as_bytes().get(lang.len()), None | Some(b'-'))
                    })
                })
        })
}

fn enabled(dom: &Dom, mut node: NodeId, root: NodeId, languages: &str) -> bool {
    loop {
        if !conditions(dom, node, languages) {
            return false;
        }
        if node == root {
            return true;
        }
        let Some(parent) = dom.node(node).parent else {
            return false;
        };
        if dom.tag_name(parent) == Some("switch")
            && dom
                .child_iter(parent)
                .take_while(|&n| n != node)
                .any(|n| dom.is_svg_element(n) && conditions(dom, n, languages))
        {
            return false;
        }
        node = parent;
    }
}

/// A fragment in an animation href is scoped to the referencing
/// element's tree. Never walk into another document or load a URL.
fn href_fragment(dom: &Dom, node: NodeId, href: &str) -> Option<String> {
    let href = href.trim_ascii();
    if let Some(fragment) = href.strip_prefix('#') {
        return Some(super::super::svg_resources::percent_encoding_decode(
            fragment,
        ));
    }
    let document = dom.resource_document_url(node, dom.doc_url()?);
    let resolved = dom.resource_base_url(node, document).join(href).ok()?;
    if resolved[..url::Position::AfterQuery] != document[..url::Position::AfterQuery] {
        return None;
    }
    Some(super::super::svg_resources::percent_encoding_decode(
        resolved.fragment()?,
    ))
}

pub(super) fn target(dom: &Dom, node: NodeId) -> Option<NodeId> {
    if let Some(href) = dom.svg_href(node) {
        let fragment = href_fragment(dom, node, href)?;
        if fragment.is_empty() {
            return None;
        }
        return dom
            .descendants(dom.tree_scope(node))
            .find(|&n| dom.get_attribute_ns(n, None, "id") == Some(&fragment))
            .filter(|&n| dom.is_svg_element(n));
    }
    dom.node(node).parent.filter(|&n| dom.is_svg_element(n))
}

#[derive(Clone, Copy, Debug)]
pub(super) struct Contribution {
    pub paint_order: usize,
    pub duration: f64,
    pub paused: bool,
    pub node: NodeId,
    pub target: NodeId,
    pub sample: Sample,
}

pub(super) struct Frame<'a> {
    pub clocks: &'a FxHashMap<NodeId, Timeline>,
    pub now: f64,
    pub seeking: Option<NodeId>,
    pub events: &'a mut Vec<TimeEvent>,
    pub effects: &'a mut Vec<Contribution>,
    pub next: f64,
}

impl Graph {
    /// Index names in a single tree-order pass. In particular a set of
    /// animations referencing a sprite does not rescan the DOM per href.
    pub(super) fn rescan(
        &mut self,
        dom: &Dom,
        document: NodeId,
        ordered: &[NodeId],
        languages: &str,
    ) {
        let mut items = Vec::new();
        let mut by_node = FxHashMap::default();
        let mut ids = FxHashMap::default();
        for &node in ordered {
            if let Some(id) = dom
                .get_attribute_ns(node, None, "id")
                .filter(|s| !s.is_empty())
            {
                ids.entry((dom.tree_scope(node), id)).or_insert(node);
            }
        }
        let mut watches: FxHashMap<NodeId, Vec<Watch>> = FxHashMap::default();
        for &node in ordered {
            if !super::animation(dom, node) {
                continue;
            }
            let Some(root) = dom.svg_outermost(node) else {
                continue;
            };
            if !enabled(dom, node, root, languages) {
                continue;
            }
            let target = if let Some(href) = dom.svg_href(node) {
                href_fragment(dom, node, href)
                    .and_then(|id| ids.get(&(dom.tree_scope(node), id.as_str())).copied())
            } else {
                dom.node(node).parent
            }
            .filter(|&target| dom.is_svg_element(target));
            let history = self
                .by_node
                .get(&node)
                .map(|&i| &mut self.items[i])
                .filter(|old| old.root == root)
                .map(|old| std::mem::take(&mut old.history))
                .unwrap_or_default();
            by_node.insert(node, items.len());
            items.push(Animation {
                paint_order: 0,
                node,
                root,
                target,
                timing: Timing::new(dom, node),
                links: Vec::new(),
                dependents: Vec::new(),
                intervals: Vec::new(),
                history,
            });
        }
        let mut connections = Vec::new();
        for (index, item) in items.iter_mut().enumerate() {
            let scope = dom.tree_scope(item.node);
            for condition in &item.timing.conditions {
                let source = match &condition.source {
                    Some(name) => ids.get(&(scope, name.as_str())).copied(),
                    None => item.target,
                };
                let mut watch = Watch {
                    index,
                    event: String::new(),
                    repeat: None,
                    key: None,
                    end: condition.end,
                    offset: condition.offset,
                };
                match &condition.trigger {
                    Trigger::Sync(from_end) => {
                        if let Some(source) = source.and_then(|node| by_node.get(&node).copied()) {
                            item.links.push(Link {
                                source,
                                from_end: *from_end,
                                to_end: condition.end,
                                offset: condition.offset,
                            });
                            connections.push((source, index));
                        }
                    }
                    Trigger::Event(name, n) => {
                        if let Some(source) = source {
                            watch.event = name.clone();
                            watch.repeat = *n;
                            watches.entry(source).or_default().push(watch);
                        }
                    }
                    Trigger::AccessKey(key) => {
                        watch.event = String::from("keydown");
                        watch.key = Some(*key);
                        watches.entry(document).or_default().push(watch);
                    }
                }
            }
        }
        self.has_syncbases = !connections.is_empty();
        for (from, to) in connections {
            items[from].dependents.push(to);
        }
        self.items = items;
        self.by_node = by_node;
        self.watches = watches;
        self.rebuild = true;
    }

    pub(super) fn targets(
        &mut self,
    ) -> impl Iterator<Item = (NodeId, NodeId, f64, &mut usize)> + '_ {
        self.items.iter_mut().filter_map(|item| {
            Some((
                item.node,
                item.target?,
                item.timing.simple,
                &mut item.paint_order,
            ))
        })
    }

    pub(super) fn listens(&self) -> bool {
        !self.watches.is_empty()
    }

    pub(super) fn watches(&self) -> Vec<&str> {
        let mut events: Vec<_> = self
            .watches
            .values()
            .flatten()
            .map(|w| w.event.as_str())
            .collect();
        events.sort_unstable();
        events.dedup();
        events
    }

    pub(super) fn start(&self, node: NodeId, now: f64) -> Option<f64> {
        let item = &self.items[*self.by_node.get(&node)?];
        timing::position(&item.intervals, now)
            .current
            .map(|interval| interval.begin)
    }

    pub(super) fn add_time(&mut self, node: NodeId, end: bool, now: f64, offset: f64) {
        if let Some(&index) = self.by_node.get(&node) {
            let history = &mut self.items[index].history;
            // SMIL Animation §§3.6 and 6.2. An end in the past or at
            // this instant cannot terminate a later, not-yet-requested
            // activation. The two calls can share one rendering timestamp.
            if end && offset <= 0. && history.active.is_none() {
                return;
            }
            self.rebuild |= history.dynamic.add(end, now + offset);
        }
    }

    pub(super) fn raise(
        &mut self,
        clocks: &FxHashMap<NodeId, Timeline>,
        node: NodeId,
        event: &str,
        detail: u32,
        key: Option<char>,
        now: f64,
    ) -> bool {
        let Some(watches) = self.watches.get(&node) else {
            return false;
        };
        let matches = |w: &Watch| {
            w.event == event
                && w.repeat.is_none_or(|n| n > 0 && n == detail)
                && w.key.is_none_or(|k| Some(k) == key)
        };
        // Watches are in document order, grouped by dependent animation.
        let mut changed = false;
        for group in watches.chunk_by(|a, b| a.index == b.index) {
            let item = &mut self.items[group[0].index];
            // An event can be dispatched as soon as a parsed element
            // has joined the tree. Retain its instance until document
            // begin, just as for a pre-load beginElement() call.
            let clock_time = clocks.get(&item.root).and_then(|clock| clock.time(now));
            let time = clock_time.unwrap_or(0.);
            let active = clock_time.is_some()
                && timing::position(&item.intervals, time)
                    .latest
                    .is_some_and(|i| time < i.end);
            let begin = group.iter().any(|w| !w.end && matches(w));
            let end = group.iter().any(|w| w.end && matches(w));
            if let Some(end) = item.timing.accepts(active, begin, end) {
                for w in group.iter().filter(|w| w.end == end && matches(w)) {
                    changed |= item.history.dynamic.add(end, time + w.offset);
                }
            }
        }
        self.rebuild |= changed;
        changed
    }

    /// With no graph dependencies or resettable runtime ends, seeking
    /// between two positions after the last interval cannot change a
    /// sample or dispatch events (SMIL Timing #HyperlinkingAndTiming).
    /// The next DOM edit, instance time or event rebuilds this bound.
    pub(super) fn settled_seek(&self, from: Option<f64>, to: f64) -> bool {
        !self.rebuild
            && self
                .static_after
                .is_some_and(|end| from.is_some_and(|at| at >= end) && to >= end)
    }

    /// Propagate interval changes in dependency order. Closed cycles
    /// without an external instance stay unresolved. For an open cycle
    /// only propagate the first future interval, then revisit it when
    /// reached. Bound changes even in a graph with negative feedback.
    fn resolve(&mut self, frame: &Frame<'_>) {
        self.rebuild = false;
        self.rebuild_at = f64::INFINITY;
        let mut queue = VecDeque::new();
        let mut queued = vec![
            false;
            if self.has_syncbases {
                self.items.len()
            } else {
                0
            }
        ];
        let mut last = 0f64;
        self.has_runtime_ends = false;
        for (index, item) in self.items.iter_mut().enumerate() {
            let dynamic = &item.history.dynamic;
            self.has_runtime_ends |= !dynamic.end.is_empty();
            item.intervals = if dynamic.begin.is_empty() && dynamic.end.is_empty() {
                item.timing.intervals(&item.timing.instances)
            } else {
                let mut times = item.timing.instances.clone();
                times.extend(dynamic);
                item.timing.intervals(&times)
            };
            if let Some(interval) = item.intervals.last() {
                last = last.max(interval.end);
            }
            if !item.links.is_empty() {
                queue.push_back(index);
                queued[index] = true;
            }
        }
        self.static_after =
            (!self.has_syncbases && !self.has_runtime_ends && last.is_finite()).then_some(last);
        let now = frame.now;
        let mut budget = MAX_PROPAGATION;
        while let Some(index) = queue.pop_front() {
            queued[index] = false;
            let item = &self.items[index];
            let Some(time) = frame
                .clocks
                .get(&item.root)
                .and_then(|clock| clock.time(now))
            else {
                continue;
            };
            let mut times = item.timing.instances.clone();
            times.extend(&item.history.dynamic);
            budget =
                budget.saturating_sub(times.begin.len() + times.end.len() + item.links.len() + 1);
            for link in &item.links {
                let source = &self.items[link.source];
                let Some(clock) = frame.clocks.get(&source.root) else {
                    continue;
                };
                let Some(source_time) = clock.time(now) else {
                    continue;
                };
                for interval in &source.intervals {
                    if budget == 0 {
                        break;
                    }
                    budget -= 1;
                    let at = if link.from_end {
                        interval.end
                    } else {
                        interval.begin
                    };
                    let relative = if source.root == item.root {
                        at
                    } else {
                        time + (at - source_time)
                    };
                    times.add(link.to_end, relative + link.offset);
                    if interval.begin > source_time {
                        self.rebuild_at = self.rebuild_at.min(clock.deadline(now, interval.begin));
                        break;
                    }
                }
            }
            if budget == 0 {
                break;
            }
            let resolved = item.timing.intervals(&times);
            if item.intervals != resolved {
                for &dependent in &item.dependents {
                    if !queued[dependent] {
                        queued[dependent] = true;
                        queue.push_back(dependent);
                    }
                }
                self.items[index].intervals = resolved;
            }
        }
    }

    pub(super) fn sample(&mut self, frame: &mut Frame<'_>) {
        // SMIL Timing #HyperlinkingAndTiming: on a backwards seek
        // retain resolved begins, but reset runtime ends past the new
        // position. Static and syncbase ends are always recomputed.
        if self.has_runtime_ends
            && let Some(root) = frame.seeking
            && let Some(to) = frame.clocks.get(&root).and_then(|c| c.time(frame.now))
        {
            for item in &mut self.items {
                if item.root == root && item.history.at.is_some_and(|before| before > to) {
                    let ends = &mut item.history.dynamic.end;
                    let keep = ends.partition_point(|&at| at <= to);
                    self.rebuild |= keep < ends.len();
                    ends.truncate(keep);
                }
            }
        }
        // Local timing lists do not depend on a seek position. Only
        // syncbases can reveal different future intervals on a seek.
        if self.rebuild
            || self.rebuild_at <= frame.now
            || (frame.seeking.is_some() && self.has_syncbases)
        {
            self.resolve(frame);
        }
        frame.next = frame.next.min(self.rebuild_at);
        let start = frame.events.len();
        for item in &mut self.items {
            let Some(clock) = frame.clocks.get(&item.root) else {
                continue;
            };
            let Some(now) = clock.time(frame.now) else {
                continue;
            };
            let pos = timing::position(&item.intervals, now);
            let active = pos.latest.filter(|i| i.end > now).map(|i| i.begin);
            if frame.events.len() < MAX_EVENTS {
                item.time_events(frame, now, active);
            }
            item.history.at = Some(now);
            item.history.active = active;
            if let Some(interval) = pos.current {
                let next = item.timing.next_boundary(interval, now);
                frame.next = frame.next.min(clock.deadline(frame.now, next));
            }
            if let Some(target) = item.target
                && let Some(sample) = pos.latest.and_then(|i| item.timing.sample(i, now))
            {
                frame.effects.push(Contribution {
                    paint_order: item.paint_order,
                    duration: item.timing.simple,
                    paused: clock.paused,
                    target,
                    node: item.node,
                    sample,
                });
            }
        }
        // End, then begin in the same animation on a restart. Tied
        // events on different elements retain document order.
        frame.events[start..].sort_by(|a, b| a.at.total_cmp(&b.at));
    }
}

impl Animation {
    fn time_events(&self, frame: &mut Frame<'_>, now: f64, active: Option<f64>) {
        let mut event = |at: f64, kind, detail| {
            if frame.events.len() < MAX_EVENTS {
                frame.events.push(TimeEvent {
                    node: self.node,
                    kind,
                    detail,
                    at: frame.now + (at - now),
                });
            }
        };
        let transition = |prior: Option<f64>,
                          current: Option<f64>,
                          at,
                          emit: &mut dyn FnMut(f64, &'static str, u32)| {
            if prior != current {
                if prior.is_some() {
                    emit(at, "endEvent", 0);
                }
                if current.is_some() {
                    emit(at, "beginEvent", 0);
                }
            }
        };
        let Some(before) = self
            .history
            .at
            .filter(|&t| t <= now && frame.seeking != Some(self.root))
        else {
            // Seeking compares the old and new active intervals directly.
            // Do not synthesize repeat events for skipped iterations.
            transition(self.history.active, active, now, &mut event);
            // An initial seek recorded before document begin can
            // activate the timeline inside a repeated interval. Notify
            // the current iteration once, never play back its history.
            if self.history.at.is_none()
                && frame
                    .clocks
                    .get(&self.root)
                    .is_some_and(|clock| clock.pending_seek)
                && let Some(begin) = active
                && begin <= 0.
                && now > begin
                && self.timing.simple.is_finite()
            {
                let iteration = timing::repetitions(now - begin, self.timing.simple).floor();
                if iteration >= 1. {
                    event(now, "repeatEvent", iteration as u32);
                }
            }
            return;
        };
        let prior = timing::position(&self.intervals, before)
            .latest
            .filter(|i| i.end > before)
            .map(|i| i.begin);
        transition(self.history.active, prior, before, &mut event);
        if before == now {
            return;
        }
        let first = self.intervals.partition_point(|i| i.end <= before);
        let mut remaining = MAX_EVENTS;
        for &interval in &self.intervals[first..] {
            if interval.begin > now || remaining == 0 {
                break;
            }
            if interval.begin > before {
                event(interval.begin, "beginEvent", 0);
            }
            let simple = self.timing.simple;
            let limit = self.timing.repeated_until(interval);
            if simple.is_finite() && interval.begin + simple < limit {
                let mut n =
                    timing::repetitions((before - interval.begin).max(0.), simple).floor() + 1.;
                while remaining > 0 {
                    let at = interval.begin + simple * n;
                    if at > now || at >= limit || at <= before {
                        break;
                    }
                    event(at, "repeatEvent", n as u32);
                    remaining -= 1;
                    if n + 1. == n {
                        break;
                    }
                    n += 1.;
                }
            }
            if interval.end <= now {
                event(interval.end, "endEvent", 0);
            }
        }
    }
}

impl Graph {
    pub(super) fn retained_bytes(&self) -> usize {
        use std::mem::size_of;
        let times = |v: &Instances| (v.begin.capacity() + v.end.capacity()) * size_of::<f64>();
        self.items.capacity() * size_of::<Animation>()
            + self.by_node.capacity() * size_of::<(NodeId, usize)>()
            + self.watches.capacity() * size_of::<(NodeId, Vec<Watch>)>()
            + self
                .watches
                .values()
                .map(|v| {
                    v.capacity() * size_of::<Watch>()
                        + v.iter().map(|w| w.event.capacity()).sum::<usize>()
                })
                .sum::<usize>()
            + self
                .items
                .iter()
                .map(|item| {
                    times(&item.timing.instances)
                        + times(&item.history.dynamic)
                        + item.links.capacity() * size_of::<Link>()
                        + item.dependents.capacity() * size_of::<usize>()
                        + item.intervals.capacity() * size_of::<Interval>()
                        + item.timing.conditions.capacity() * size_of::<timing::Condition>()
                        + item
                            .timing
                            .conditions
                            .iter()
                            .map(|c| {
                                c.source.as_ref().map_or(0, String::capacity)
                                    + if let Trigger::Event(name, _) = &c.trigger {
                                        name.capacity()
                                    } else {
                                        0
                                    }
                            })
                            .sum::<usize>()
                })
                .sum::<usize>()
    }
}
