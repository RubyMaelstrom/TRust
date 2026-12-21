//! CSS Scroll Anchoring Level 1, #anchor-node-selection and #scroll-adjustment.
//!
//! Selection is per scrolling box. Store identities and CSS-pixel coordinates,
//! never DOM handles or the previous layout. The index is built only for a
//! scrolled page, and shared by its scrollports for the life of one layout.
//! Its preorder subtree ends let a search skip a clipped branch in one step.

use super::flow::{Frag, FragKind};
use super::overflow::Overflow;
use super::{Dom, LayoutFragments, NO_NODE, NodeId, Pos};
use crate::render::CssRect;
use rustc_hash::{FxHashMap, FxHasher};
use std::hash::{Hash, Hasher};

#[derive(Default)]
pub(crate) struct Anchoring {
    tree: Option<Box<Index>>,
    boxes: FxHashMap<NodeId, Scrolled>,
    find: Option<NodeId>,
}

pub(crate) struct ScrollAdjustment {
    pub node: NodeId,
    pub position: [f64; 2],
}

struct Scrolled {
    position: [f64; 2],
    anchor: Option<Anchor>,
}

struct Anchor {
    node: NodeId,
    axis: usize,
    start: AnchorOffset,
    path: u64,
    priority: Option<NodeId>,
}

/// CSS Scroll Anchoring 1 #scroll-adjustment measures movement in
/// scrolling content, relative to the scrollport. The fragments are
/// stored in page coordinates. Translating a frame can round its two
/// edges differently even when nothing inside the frame moved.
#[derive(Clone, Copy)]
struct AnchorOffset {
    edge: f32,
    port: f32,
}

impl AnchorOffset {
    fn movement_from(self, old: Self) -> f64 {
        let delta = (f64::from(self.edge) - f64::from(self.port))
            - (f64::from(old.edge) - f64::from(old.port));
        // Allow one rounding of each absolute coordinate only when
        // the port itself moved. Preserve real subpixel scrolls and
        // adjustments, including tiny ones at a stationary scrollport.
        if self.port != old.port {
            let magnitude =
                self.edge.abs().max(old.edge.abs()) + self.port.abs().max(old.port.abs());
            if delta.abs() <= f64::from(magnitude) * f64::from(f32::EPSILON) {
                return 0.;
            }
        }
        delta
    }
}

#[derive(Default)]
struct Index {
    items: Vec<Item>,
    by_node: FxHashMap<NodeId, usize>,
    out_of_flow: Vec<NodeId>,
    batches: Vec<Batch>,
    styles: std::cell::RefCell<AnchorStyles>,
}

// Only the current fragment tree owns this data. Repeated scrolls in
// one rendering update share the ancestor suppression triggers; focus,
// editable state and the scroll offsets themselves are still sampled live.
#[derive(Default)]
struct AnchorStyles {
    generation: [u64; 3],
    hashes: FxHashMap<NodeId, u64>,
    scopes: FxHashMap<NodeId, Option<Scope>>,
}

const BATCH: usize = 32;
struct Batch {
    bounds: CssRect,
    end: usize,
}

#[derive(Clone, Copy)]
struct Item {
    node: NodeId,
    end: usize,
    bounds: CssRect,
    padding: CssRect,
    position: Pos,
    scrollport: bool,
}

fn union(a: CssRect, b: CssRect) -> CssRect {
    let x = a.x.min(b.x);
    let y = a.y.min(b.y);
    CssRect::new(
        x,
        y,
        (a.x + a.width).max(b.x + b.width) - x,
        (a.y + a.height).max(b.y + b.height) - y,
    )
}

fn intersects(a: CssRect, b: CssRect) -> bool {
    a.x < b.x + b.width && a.x + a.width > b.x && a.y < b.y + b.height && a.y + a.height > b.y
}

fn inside(a: CssRect, b: CssRect) -> bool {
    a.x >= b.x && a.x + a.width <= b.x + b.width && a.y >= b.y && a.y + a.height <= b.y + b.height
}

impl Index {
    fn build(dom: &Dom, fragments: &LayoutFragments) -> Box<Self> {
        let mut index = Box::<Self>::default();
        index.collect(dom, &fragments.root);
        for fixed in &fragments.fixed {
            index.collect(dom, fixed);
        }
        for top in &fragments.top_layer {
            index.collect(dom, &top.fragment);
        }
        // A long flat list has no subtree covering the skipped siblings.
        // An empty batch must jump to the furthest subtree end, even when
        // it straddles the boundary of the batch (clipped descendants).
        if index.items.len() >= BATCH * 4 {
            index.batches = index
                .items
                .as_chunks::<BATCH>()
                .0
                .iter()
                .map(|items| {
                    let mut bounds = items[0].bounds;
                    let mut end = items[0].end;
                    for item in &items[1..] {
                        bounds = union(bounds, item.bounds);
                        end = end.max(item.end);
                    }
                    Batch { bounds, end }
                })
                .collect();
        }
        index
    }

    fn add(
        &mut self,
        node: NodeId,
        bounds: CssRect,
        padding: CssRect,
        position: Pos,
        scrollport: bool,
    ) -> usize {
        let at = self.items.len();
        self.items.push(Item {
            node,
            end: at + 1,
            bounds,
            padding,
            position,
            scrollport,
        });
        if let Some(&first) = self.by_node.get(&node) {
            // A fragmented element is one anchor.
            self.items[first].bounds = union(self.items[first].bounds, bounds);
        } else {
            self.by_node.insert(node, at);
            if position.out_of_flow() {
                self.out_of_flow.push(node);
            }
        }
        at
    }

    // The anchor's rectangle includes overflow outside its border. Its
    // descendants' overflow stops at a clipping or containing boundary;
    // out-of-flow descendants contribute at their containing block.
    fn collect(&mut self, dom: &Dom, f: &Frag) -> Option<CssRect> {
        if f.flow.hidden || matches!(f.kind, FragKind::Fixed(_) | FragKind::Oof(..)) {
            return None;
        }
        let rect = CssRect::new(f.x, f.y, f.w, f.h);
        let principal = f.node != NO_NODE
            && dom.tag_name(f.node).is_some()
            && f.paint.pseudo.is_none()
            && matches!(f.kind, FragKind::Block | FragKind::TableCell(_));
        let axes = f.paint.overflow;
        let scrollport = f.paint.child_viewport || axes.iter().any(|a| a.scrollable());
        let index = principal.then(|| {
            let [t, r, b, l] = f.border;
            let padding = if f.paint.child_viewport {
                f.content_box()
            } else {
                CssRect::new(f.x + l, f.y + t, f.w - l - r, f.h - t - b)
            };
            self.add(f.node, rect, padding, f.paint.position, scrollport)
        });
        let mut bounds = rect;
        if let FragKind::Line(line) = &f.kind {
            for piece in line.laid_pieces() {
                // Text runs are anonymous boxes. A run that wraps to
                // another line can move while its containing block stays
                // put. Use the laid line and the source node, never the
                // non-atomic inline element around it.
                for span in &piece.sources {
                    let node = span.node;
                    if node == NO_NODE || !dom.is_valid(node) || dom.tag_name(node).is_some() {
                        continue;
                    }
                    let area = if line.sideways {
                        CssRect::new(f.x, f.y + piece.y, f.w, piece.box_height)
                    } else {
                        CssRect::new(f.x + piece.x, f.y, piece.box_width, f.h)
                    };
                    if let Some(&at) = self.by_node.get(&node) {
                        self.items[at].bounds = union(self.items[at].bounds, area);
                    } else {
                        self.add(node, area, area, Pos::Static, false);
                    }
                }
                let id = piece.item.node;
                if piece.replaced_box.is_some() && id != NO_NODE && dom.tag_name(id).is_some() {
                    let area = CssRect::new(
                        f.x + piece.x,
                        f.y + piece.y,
                        piece.box_width,
                        piece.box_height,
                    );
                    self.add(id, area, area, Pos::Static, false);
                    bounds = union(bounds, area);
                }
            }
        }
        for child in &f.children {
            if let Some(area) = self.collect(dom, child)
                && child.paint.position != Pos::Fixed
            {
                bounds = union(bounds, area);
            }
        }
        if let Some(at) = index {
            let clipped = f.paint.child_viewport || (bounds != rect && dom.paint_contained(f.node));
            if clipped || axes[0] != Overflow::Visible {
                bounds.x = rect.x;
                bounds.width = rect.width;
            }
            if clipped || axes[1] != Overflow::Visible {
                bounds.y = rect.y;
                bounds.height = rect.height;
            }
            if f.paint.transform.is_some() {
                bounds = super::transform::bounds(super::transform::matrix(f), bounds);
            }
            self.items[at].end = self.items.len();
            self.items[at].bounds = union(self.items[at].bounds, bounds);
        }
        Some(bounds)
    }

    fn item(&self, node: NodeId) -> Option<&Item> {
        self.items.get(*self.by_node.get(&node)?)
    }

    fn scope(&self, dom: &Dom, fragments: &LayoutFragments, node: NodeId) -> Option<Scope> {
        let generation = dom.presentation_style_key();
        let mut styles = self.styles.borrow_mut();
        if styles.generation != generation {
            styles.generation = generation;
            styles.scopes.clear();
            styles.hashes.clear();
        }
        *styles
            .scopes
            .entry(node)
            .or_insert_with(|| self.build_scope(dom, fragments, node))
    }

    fn build_scope(&self, dom: &Dom, fragments: &LayoutFragments, node: NodeId) -> Option<Scope> {
        let (port, start, end, style, document) = if node == dom.document() {
            let vp = fragments.viewport;
            (
                CssRect::new(0., 0., vp.width, vp.height),
                0,
                self.items.len(),
                dom.document_element()?,
                node,
            )
        } else {
            let at = *self.by_node.get(&node)?;
            let item = self.items[at];
            if !item.scrollport {
                return None;
            }
            let frame = dom.frame_document(node);
            let style = if let Some(doc) = frame {
                dom.children(doc)
                    .into_iter()
                    .find(|&id| dom.tag_name(id).is_some())?
            } else {
                node
            };
            (
                item.padding,
                at + 1,
                item.end,
                style,
                frame.unwrap_or(dom.node(node).owner_document),
            )
        };
        if port.width <= 0. || port.height <= 0. || opted_out(dom, style) {
            return None;
        }
        let writing = dom
            .computed_value(style, "writing-mode")
            .unwrap_or_default();
        let vertical = writing.starts_with("vertical-") || writing.starts_with("sideways-");
        let mut view = port;
        let inset = |name, length| {
            let Some(value) = dom.computed_value_resolved(style, name) else {
                return 0.;
            };
            if let Some(percent) = value.strip_suffix('%') {
                return percent.parse::<f32>().unwrap_or_default() * length / 100.;
            }
            value
                .strip_suffix("px")
                .and_then(|v| v.parse::<f32>().ok())
                .unwrap_or_default()
        };
        let left = inset("scroll-padding-left", port.width);
        let top = inset("scroll-padding-top", port.height);
        view.x += left;
        view.y += top;
        view.width -= left + inset("scroll-padding-right", port.width);
        view.height -= top + inset("scroll-padding-bottom", port.height);
        Some(Scope {
            node,
            document,
            start,
            end,
            view,
            port,
            axis: usize::from(!vertical),
            reverse: vertical && writing.ends_with("-rl"),
        })
    }

    fn position_changed(&self, next: &Self, scope: &Scope, dom: &Dom) -> bool {
        // A positioned box may have been hoisted out of the scroller's
        // fragment subtree. Suppression follows the DOM ancestry.
        let changed = |id: &NodeId| {
            if !dom.is_valid(*id) || !dom.is_connected(*id) {
                return false;
            }
            let absolute = |idx: &Self| {
                idx.item(*id)
                    .is_some_and(|item| item.position.out_of_flow())
            };
            if absolute(self) == absolute(next) {
                return false;
            }
            let mut parent = dom.parent_flat(*id);
            while let Some(id) = parent {
                if id == scope.node {
                    return true;
                }
                if id == scope.document {
                    return dom.is_child_viewport(scope.node);
                }
                parent = dom.parent_flat(id);
            }
            false
        };
        self.out_of_flow
            .iter()
            .chain(&next.out_of_flow)
            .any(changed)
    }
}

#[derive(Clone, Copy)]
struct Scope {
    node: NodeId,
    document: NodeId,
    start: usize,
    end: usize,
    view: CssRect,
    port: CssRect,
    axis: usize,
    reverse: bool,
}

fn opted_out(dom: &Dom, node: NodeId) -> bool {
    dom.computed_value(node, "overflow-anchor").as_deref() == Some("none")
}

fn editable(dom: &Dom, id: NodeId) -> bool {
    match dom.tag_name(id) {
        Some(tag @ ("textarea" | "input")) => {
            !dom.actually_disabled(id, tag)
                && dom.attr(id, "readonly").is_none()
                && (tag == "textarea"
                    || matches!(
                        dom.input_type(id).as_str(),
                        "text" | "email" | "search" | "url" | "tel" | "password" | "number"
                    ))
        }
        _ => dom.is_contenteditable_host(id),
    }
}

impl Scope {
    fn offset(&self, item: &Item) -> AnchorOffset {
        let start = |rect: CssRect| {
            if self.axis == 1 {
                rect.y
            } else if self.reverse {
                rect.x + rect.width
            } else {
                rect.x
            }
        };
        AnchorOffset {
            edge: start(item.padding),
            port: start(self.port),
        }
    }

    fn priority(
        &self,
        dom: &Dom,
        index: &Index,
        area: CssRect,
        find: Option<NodeId>,
    ) -> Option<usize> {
        let focus = dom
            .focused_area(self.document)
            .filter(|&id| editable(dom, id));
        for item in [focus, find].into_iter().flatten() {
            if !dom.is_valid(item) {
                continue;
            }
            let mut parent = Some(item);
            while let Some(id) = parent {
                if id == self.node || id == self.document {
                    break;
                }
                if let Some(&i) = index.by_node.get(&id) {
                    if i >= self.start && i < self.end && intersects(area, index.items[i].bounds) {
                        return Some(i);
                    }
                    break;
                }
                parent = dom.parent_flat(id);
            }
        }
        None
    }

    fn excluded(&self, dom: &Dom, fragments: &LayoutFragments, item: &Item) -> bool {
        matches!(item.position, Pos::Sticky | Pos::Fixed)
            || (item.position == Pos::Absolute
                && self.node != dom.document()
                && !dom.is_child_viewport(self.node)
                && !fragments
                    .scroll_tree(dom)
                    .is_contained_by(item.node, self.node))
            || (dom.tag_name(item.node).is_some() && opted_out(dom, item.node))
    }

    // Select the first fully visible box, descending into partially visible
    // ones before falling back to the parent. Do not cross a nested viewport.
    fn examine<'a>(
        &self,
        dom: &Dom,
        fragments: &LayoutFragments,
        index: &'a Index,
        area: CssRect,
        mut at: usize,
        mut end: usize,
    ) -> Option<&'a Item> {
        let mut fallback = None;
        while at < end {
            if at.is_multiple_of(BATCH)
                && end - at >= BATCH
                && let Some(batch) = index.batches.get(at / BATCH)
                && !intersects(batch.bounds, area)
            {
                at = batch.end;
                continue;
            }
            let item = &index.items[at];
            if !intersects(item.bounds, area) || self.excluded(dom, fragments, item) {
                at = item.end;
                continue;
            }
            let box_visible = item.bounds.height > 0. && item.bounds.width > 0.;
            if box_visible
                && (inside(item.bounds, area)
                    || item.scrollport
                        && (dom.is_child_viewport(item.node)
                            || dom.scroll_metric(item.node, 0).is_some_and(|y| y != 0.)
                            || dom.scroll_metric(item.node, 1).is_some_and(|x| x != 0.)))
            {
                return Some(item);
            }
            if box_visible {
                fallback = Some(item);
                end = item.end;
            }
            at += 1;
        }
        fallback
    }

    fn select(
        &self,
        dom: &Dom,
        fragments: &LayoutFragments,
        index: &Index,
        position: [f64; 2],
        find: Option<NodeId>,
    ) -> Option<Anchor> {
        if position[self.axis] == 0. {
            return None;
        }
        let area = self.view.translate(position[0] as f32, position[1] as f32);
        let priority = self.priority(dom, index, area, find);
        if let Some(at) = priority
            && let Some(candidate) =
                self.examine(dom, fragments, index, area, at, index.items[at].end)
            && let Some(path) = self.path(dom, index, candidate.node)
        {
            return Some(Anchor {
                node: candidate.node,
                axis: self.axis,
                start: self.offset(candidate),
                path,
                priority: Some(index.items[at].node),
            });
        }
        let candidate = self.examine(dom, fragments, index, area, self.start, self.end)?;
        Some(Anchor {
            node: candidate.node,
            axis: self.axis,
            start: self.offset(candidate),
            path: self.path(dom, index, candidate.node)?,
            priority: None,
        })
    }

    // #suppression-triggers uses computed values, not used lengths. For
    // example, the used height of an auto-sized ancestor can vary freely.
    fn path(&self, dom: &Dom, index: &Index, node: NodeId) -> Option<u64> {
        let mut hash = FxHasher::default();
        let mut id = node;
        loop {
            id.hash(&mut hash);
            if dom.tag_name(id).is_some() {
                if opted_out(dom, id)
                    || index.item(id).is_some_and(|item| {
                        id != self.node && matches!(item.position, Pos::Fixed | Pos::Sticky)
                    })
                {
                    return None;
                }
                let mut styles = index.styles.borrow_mut();
                styles
                    .hashes
                    .entry(id)
                    .or_insert_with(|| {
                        let mut values = FxHasher::default();
                        for name in [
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
                            "width",
                            "height",
                            "min-width",
                            "min-height",
                            "max-width",
                            "max-height",
                            "position",
                            "transform",
                        ] {
                            dom.computed_value(id, name).hash(&mut values);
                        }
                        values.finish()
                    })
                    .hash(&mut hash);
            }
            if id == self.node || id == self.document {
                break;
            }
            id = dom.parent_flat(id)?;
        }
        Some(hash.finish())
    }
}

impl Anchoring {
    pub(crate) fn retained_bytes(&self) -> usize {
        self.boxes.capacity() * std::mem::size_of::<(NodeId, Scrolled)>()
            + self.tree.as_ref().map_or(0, |tree| {
                std::mem::size_of::<Index>()
                    + tree.items.capacity() * std::mem::size_of::<Item>()
                    + tree.by_node.capacity() * std::mem::size_of::<(NodeId, usize)>()
                    + tree.out_of_flow.capacity() * std::mem::size_of::<NodeId>()
                    + tree.batches.capacity() * std::mem::size_of::<Batch>()
                    + tree.styles.borrow().hashes.capacity() * std::mem::size_of::<(NodeId, u64)>()
                    + tree.styles.borrow().scopes.capacity()
                        * std::mem::size_of::<(NodeId, Option<Scope>)>()
            })
    }

    pub(crate) fn set_find(&mut self, id: NodeId) {
        self.find = Some(id);
    }

    pub(crate) fn scroll(
        &mut self,
        dom: &Dom,
        fragments: &LayoutFragments,
        node: NodeId,
        position: [f64; 2],
    ) {
        if position == [0., 0.] {
            self.boxes.remove(&node);
            if self.boxes.is_empty() {
                self.tree = None;
            }
            return;
        }
        let index = self
            .tree
            .get_or_insert_with(|| Index::build(dom, fragments));
        let anchor = index
            .scope(dom, fragments, node)
            .and_then(|scope| scope.select(dom, fragments, index, position, self.find));
        self.boxes.insert(node, Scrolled { position, anchor });
    }

    pub(crate) fn focus(&mut self, dom: &Dom, fragments: &LayoutFragments) {
        let Some(index) = self.tree.as_ref() else {
            return;
        };
        for (&node, state) in &mut self.boxes {
            if !dom.is_valid(node) {
                continue;
            }
            let document = dom
                .frame_document(node)
                .unwrap_or(dom.node(node).owner_document);
            if state
                .anchor
                .as_ref()
                .is_none_or(|old| old.priority.is_none())
                && dom.focused_area(document).is_none()
                && self.find.is_none()
            {
                continue;
            }
            if let Some(scope) = index.scope(dom, fragments, node) {
                let area = scope
                    .view
                    .translate(state.position[0] as f32, state.position[1] as f32);
                let priority = scope
                    .priority(dom, index, area, self.find)
                    .map(|i| index.items[i].node);
                if priority != state.anchor.as_ref().and_then(|a| a.priority) {
                    state.anchor = scope.select(dom, fragments, index, state.position, self.find);
                }
            }
        }
    }

    // Called once for a new layout at a suppression-window boundary.
    // Position changes are applied together, after all scrollers have been
    // measured. A nested scroller's internal shift must not move its parent.
    pub(crate) fn reconcile(
        &mut self,
        dom: &Dom,
        fragments: Option<&LayoutFragments>,
    ) -> Vec<ScrollAdjustment> {
        if self.boxes.is_empty() {
            self.tree = None;
            return Vec::new();
        }
        let Some(fragments) = fragments else {
            self.boxes.clear();
            self.tree = None;
            return Vec::new();
        };
        let next = Index::build(dom, fragments);
        let mut changes = Vec::new();
        self.boxes.retain(|&node, state| {
            if !dom.is_valid(node) || !dom.is_connected(node) {
                return false;
            }
            let viewport = node == dom.document();
            let mut position = state.position;
            let scope = next.scope(dom, fragments, node);
            if !viewport {
                let actual = [
                    dom.scroll_metric(node, 1).unwrap_or(0.),
                    dom.scroll_metric(node, 0).unwrap_or(0.),
                ];
                if actual != position {
                    state.anchor = None;
                    position = actual;
                }
            }
            let initial = position;
            if let Some(scope) = &scope
                && let Some(mut anchor) = state.anchor.take()
                && scope.axis == anchor.axis
                && position[scope.axis] != 0.
                && let Some(item) = next.item(anchor.node)
                && !scope.excluded(dom, fragments, item)
                && scope.path(dom, &next, item.node) == Some(anchor.path)
                && self
                    .tree
                    .as_ref()
                    .is_some_and(|old| !old.position_changed(&next, scope, dom))
            {
                let start = scope.offset(item);
                position[scope.axis] += start.movement_from(anchor.start);
                anchor.start = start;
                state.anchor = Some(anchor);
            }
            if viewport {
                let (w, h) = fragments.scroll_areas(dom).document;
                position[0] =
                    position[0].clamp(0., f64::from((w - fragments.viewport.width).max(0.)));
                position[1] =
                    position[1].clamp(0., f64::from((h - fragments.viewport.height).max(0.)));
            } else if dom.is_child_viewport(node) {
                if let (Some(area), Some(frame)) = (
                    fragments.scroll_areas(dom).nodes.get(&node),
                    next.item(node),
                ) {
                    position[0] = position[0]
                        .clamp(0., (area.width - f64::from(frame.padding.width)).max(0.));
                    position[1] = position[1]
                        .clamp(0., (area.height - f64::from(frame.padding.height)).max(0.));
                }
            } else if let Some((top, left)) =
                fragments.clamp_element_scroll(dom, node, position[1], position[0])
            {
                position = [left, top];
            } else {
                return false;
            }
            if position != initial {
                changes.push(ScrollAdjustment { node, position });
            }
            if position == [0., 0.] {
                return false;
            }
            state.position = position;
            if state.anchor.is_none() {
                state.anchor =
                    scope.and_then(|s| s.select(dom, fragments, &next, position, self.find));
            }
            true
        });
        self.tree = (!self.boxes.is_empty()).then_some(next);
        changes
    }
}
