//! Reuse independent formatting contexts, not their parent's layout decision.
//!
//! Flexbox 1 #layout-algorithm / #flex-item-display and Grid 2
//! #grid-item-display: an item's contents can be reused at identical inputs,
//! but the parent must still determine constraints, placement and baselines.
//! DOM invalidation removes changed branches and their ancestors; unknown
//! dependencies clear this optional cache. No DOM mutation or CSSOM flush is
//! skipped. Deferred positioned children own immutable box-tree nodes and are
//! resolved only after the final containing blocks and static positions exist
//! (CSS Positioned Layout 3 #def-cb). Never reuse resolved fixed-list indices.

use super::flow::{Frag, FragKind, GridTrackMap, LineFrag};
use super::style::{BoxStyle, InlineStyle};
use super::tree::{BoxNode, SharedBox};
use super::value::{Len, Node, Vp};
use super::{ControlMap, Dom, Form, ImageSizes, NodeId};
use rustc_hash::{FxHashMap, FxHashSet};
use std::mem::size_of;
use std::sync::{Arc, Weak};
use url::Url;

// One foreground page owns this cache. Large galleries exceed the former
// 2,048-entry/32 MiB working set during flex measurement alone, repeatedly
// evicting unchanged card layouts before a search-field edit can reuse them.
const MAX_BYTES: usize = 128 * 1024 * 1024;
const MAX_ENTRIES: usize = 8192;
const MAX_VARIANTS: usize = 8;
// Count the store itself and all intervening nested cache operations.
// Small probes can outnumber the independent results that cover them by
// an order of magnitude during a single traversal of a large collection.
const SUBTREE_WORK: u64 = 8;
const LARGE_SUBTREE_WORK: u64 = 32;
// Compare age using a common scale across ordinary measurements,
// independent items and larger subtrees. Favor reuse without pinning
// old variants after the document moves on to other content.
const AGE_WEIGHTS: [u64; 3] = [64, 8, 1];
// Whole-page wrapper fragments duplicate the cards retained below them.
// Limit admission separately from the total budget so a few large wrappers
// cannot evict the independent contexts needed by the next edit or resize.
const MAX_ENTRY_BYTES: usize = 2 * 1024 * 1024;
// A large unconsumed fragment can be copied at every ancestor of
// an animating leaf, then discarded on the very next geometry read.
const LARGE_FRAGMENT_BYTES: usize = 64 * 1024;
const MAX_ADMISSION_HINTS: usize = 128;

mod inputs;
pub(super) use inputs::{Inputs, ReadScope};

/// Every retained computation observes the actual lookup, even when the
/// resource has not arrived yet. Anonymous/pseudo boxes need no invented DOM
/// identity: the enclosing layout transaction owns their reads.
pub(super) fn image_size<'a>(
    dom: &Dom,
    images: &'a ImageSizes,
    url: &str,
) -> Option<&'a (u32, u32)> {
    let size = images.get(url);
    dom.layout_cache
        .borrow_mut()
        .inputs
        .observe_image(url, size.copied());
    size
}

#[derive(Clone)]
pub(super) struct Intrinsic {
    pub(super) value: f32,
    pub(super) inputs: Inputs,
}

#[derive(Clone, Copy, PartialEq)]
pub(super) enum Constraint {
    /// Min- or max-content, and a height basis that overrides the box's
    /// own when its containing block resolves its percentage height.
    Intrinsic(bool, Option<Option<f32>>),
    /// CSS 2 §§8.3.1, 9.4.1: normal flow also depends on its incoming
    /// collapsed margins and cursor, not just containing-block dimensions.
    /// Only contexts with no incoming or escaping floats use this key.
    Block {
        x: f32,
        width: f32,
        height: Option<f32>,
        y: f32,
        positive_margin: f32,
        negative_margin: f32,
    },
    Item {
        width: f32,
        basis: f32,
        height: Option<f32>,
        ratio: bool,
        table_size: super::table::TableItemSize,
    },
}

pub(super) struct Request<'a> {
    node: &'a BoxNode,
    parent: &'a InlineStyle,
    constraint: Constraint,
    // The cache's logical clock at lookup. This is an eviction hint only.
    started: u64,
}

impl<'a> Request<'a> {
    pub(super) fn new(
        dom: &Dom,
        node: &'a BoxNode,
        parent: &'a InlineStyle,
        constraint: Constraint,
    ) -> Self {
        Self {
            node,
            parent,
            constraint,
            started: dom.layout_cache.borrow().clock,
        }
    }

    fn priority_on_insert(&self, clock: u64) -> usize {
        // Block keys include their absolute cursor. Moving a preceding
        // sibling can leave a large, single-use copy of the same subtree.
        // Only promote those results on actual reuse.
        if matches!(self.constraint, Constraint::Block { .. }) {
            return 0;
        }
        let work = clock.wrapping_sub(self.started);
        if work >= LARGE_SUBTREE_WORK {
            2
        } else if work >= SUBTREE_WORK {
            1
        } else {
            0
        }
    }
}

struct Key {
    style: BoxStyle,
    parent: InlineStyle,
    marker: Option<String>,
    marker_image: Option<String>,
    marker_inside: bool,
    constraint: Constraint,
}

impl Key {
    fn new(request: &Request<'_>) -> Self {
        Self {
            style: request.node.style.clone(),
            parent: request.parent.clone(),
            marker: request.node.marker.clone(),
            marker_image: request.node.marker_image.clone(),
            marker_inside: request.node.marker_inside,
            constraint: request.constraint,
        }
    }

    fn matches(&self, request: &Request<'_>) -> bool {
        self.constraint == request.constraint
            && self.style == request.node.style
            && self.parent == *request.parent
            && self.marker == request.node.marker
            && self.marker_image == request.node.marker_image
            && self.marker_inside == request.node.marker_inside
    }

    fn bytes(&self) -> usize {
        box_style_bytes(&self.style)
            + self.parent.font_family.capacity()
            + self.parent.language.as_ref().map_or(0, String::capacity)
            + self
                .parent
                .link
                .as_ref()
                .map_or(0, |link| link.retained_memory().0)
            + self.marker.as_ref().map_or(0, String::capacity)
            + self.marker_image.as_ref().map_or(0, String::capacity)
    }
}

pub(crate) fn box_style_bytes(s: &super::style::BoxStyle) -> usize {
    s.margin
        .iter()
        .chain(&s.padding)
        .chain(&s.inset)
        .chain([
            &s.width,
            &s.min_width,
            &s.max_width,
            &s.height,
            &s.min_height,
            &s.max_height,
        ])
        .map(len_bytes)
        .sum::<usize>()
        + s.filters.len() * size_of::<crate::render::CssFilter>()
        + s.transform.as_ref().map_or(0, |t| t.retained_bytes())
}

pub(super) fn len_bytes(len: &Len) -> usize {
    fn node_bytes(node: &Node) -> usize {
        match node {
            Node::Lin { .. } => 0,
            Node::Min(ns) | Node::Max(ns) => {
                ns.capacity() * size_of::<Node>() + ns.iter().map(node_bytes).sum::<usize>()
            }
            Node::Clamp(a, b, c) => {
                3 * size_of::<Node>() + node_bytes(a) + node_bytes(b) + node_bytes(c)
            }
            Node::Sum(a, b, _) => 2 * size_of::<Node>() + node_bytes(a) + node_bytes(b),
            Node::Scale(a, _) => size_of::<Node>() + node_bytes(a),
            Node::Mul(a, b) | Node::Div(a, b) => {
                2 * size_of::<Node>() + node_bytes(a) + node_bytes(b)
            }
            Node::Math(_, args) => {
                args.capacity() * size_of::<Node>() + args.iter().map(node_bytes).sum::<usize>()
            }
        }
    }
    match len {
        Len::Val(node) => node_bytes(node),
        _ => 0,
    }
}

#[derive(Clone)]
pub(super) struct Item {
    pub fragment: Frag,
    pub anchors: Vec<(NodeId, f32)>,
    pub tracks: GridTrackMap,
    pub block: Option<BlockOutput>,
}

#[derive(Clone)]
pub(super) struct BlockOutput {
    pub y: f32,
    pub positive_margin: f32,
    pub negative_margin: f32,
    pub flushes: Vec<f32>,
}

enum Value {
    Intrinsic(f32),
    Item(Box<Item>),
}

struct Entry {
    key: Key,
    value: Value,
    bytes: usize,
    used: u64,
    inputs: Inputs,
}

struct Environment {
    // Scroll offsets and hover/paint-patch markers only affect presentation.
    // Their paint epoch must not expire geometry on each streamed auto-scroll;
    // fragments are composed with the latest offsets at paint time.
    base: Url,
    vp: Vp,
    forms: Vec<Form>,
    controls: ControlMap,
    images: ImageSizes,
    defer_hidden_contents: bool,
    font_epoch: u64,
    image_metadata_epoch: u64,
    svg_sprite_revision: u64,
    /// Inline SVG serializations list their document images' availability.
    document_svg_revision: u64,
}

impl Environment {
    fn bytes(&self) -> usize {
        self.base.as_str().len()
            + self.forms.capacity() * size_of::<Form>()
            + self.controls.capacity() * size_of::<(NodeId, (usize, usize))>()
            + self.images.capacity() * size_of::<(String, (u32, u32))>()
            + self.images.keys().map(String::capacity).sum::<usize>()
            + self
                .forms
                .iter()
                .map(|form| {
                    form.action.as_str().len()
                        + form.fields.capacity() * size_of::<crate::doc::Field>()
                        + form
                            .fields
                            .iter()
                            .map(|field| {
                                field.name.capacity()
                                    + field.value.capacity()
                                    + field.default_value.capacity()
                                    + field.entry.as_deref().map_or(0, |entry| {
                                        size_of::<crate::doc::FieldEntry>()
                                            + entry
                                                .dirname
                                                .as_ref()
                                                .map_or(0, |dir| dir.name.capacity())
                                    })
                                    + field.label.capacity()
                                    + field.number.as_ref().map_or(0, |number| {
                                        [
                                            &number.min,
                                            &number.max,
                                            &number.step,
                                            &number.value_base,
                                            &number.editing,
                                        ]
                                        .into_iter()
                                        .flatten()
                                        .map(String::capacity)
                                        .sum::<usize>()
                                    })
                                    + match &field.kind {
                                        crate::doc::FieldKind::Select(options) => {
                                            options.capacity() * size_of::<(String, String)>()
                                                + options
                                                    .iter()
                                                    .map(|(a, b)| a.capacity() + b.capacity())
                                                    .sum::<usize>()
                                        }
                                        _ => 0,
                                    }
                            })
                            .sum::<usize>()
                })
                .sum::<usize>()
    }
}

/// Limits cover requested owned payload, not allocator metadata or process-wide
/// shared fonts. Both bytes AND entry count are bounded; a changing constraint
/// cannot retain an unbounded history, even when a hidden page never paints.
#[derive(Default)]
pub(crate) struct LayoutCache {
    #[cfg(test)]
    pub(crate) cold: bool,
    environment: Option<Environment>,
    environment_bytes: usize,
    entries: FxHashMap<NodeId, Vec<Entry>>,
    /// Large fragment stores that have yet to serve a hit. Invalidation
    /// arms a one-store deferral, never a lookup shortcut. This table
    /// owns no fragments or inputs and can be dropped at any time.
    unconsumed: FxHashMap<NodeId, bool>,
    entry_storage_bytes: usize,
    bytes: usize,
    count: usize,
    clock: u64,
    transaction_start: u64,
    // Every node belongs to exactly one list, across all of its variants.
    recency: [super::cache_order::Recency; AGE_WEIGHTS.len()],
    inputs: inputs::Tracker,
    shared_bytes: SharedBytes,
    // One live measurement per control, tied to the fragments and paint
    // that already own its value. A new scroll window can reuse that extent.
    pub(super) textarea_extents: FxHashMap<NodeId, Weak<super::inline::ControlTextRest>>,
    pub(super) item_hits: usize,
    pub(super) intrinsic_hits: usize,
}

impl LayoutCache {
    pub(crate) fn clear(&mut self) {
        self.shared_bytes = SharedBytes::default();
        self.entries.clear();
        self.unconsumed.clear();
        for list in &mut self.recency {
            list.clear();
        }
        self.inputs.clear_retained();
        self.textarea_extents.clear();
        self.entry_storage_bytes = 0;
        self.bytes = 0;
        self.count = 0;
    }

    pub(crate) fn invalidate(&mut self, node: NodeId) {
        for list in &mut self.recency {
            list.remove(node);
        }
        if let Some(defer) = self.unconsumed.get_mut(&node) {
            *defer = true;
        }
        if let Some(entries) = self.entries.remove(&node) {
            self.entry_storage_bytes -= entries.capacity() * size_of::<Entry>();
            self.bytes -= entries.iter().map(|entry| entry.bytes).sum::<usize>();
            self.count -= entries.len();
            for entry in &entries {
                self.inputs.release(&entry.inputs);
            }
        }
    }

    /// Whether any constraint variant of `node`'s retained layout survives.
    #[cfg(test)]
    pub(crate) fn retains(&self, node: NodeId) -> bool {
        self.entries.contains_key(&node)
    }

    pub(crate) fn retained_bytes(&self) -> usize {
        self.bytes
            + self.entries.capacity() * size_of::<(NodeId, Vec<Entry>)>()
            + self.entry_storage_bytes
            + self.unconsumed.capacity() * size_of::<(NodeId, bool)>()
            + self.environment_bytes
            + self
                .recency
                .iter()
                .map(|list| list.retained_bytes())
                .sum::<usize>()
            + self.inputs.retained_bytes()
            + self.shared_bytes.retained_bytes()
            + self.textarea_extents.capacity()
                * size_of::<(NodeId, Weak<super::inline::ControlTextRest>)>()
    }

    pub(super) fn prepare(
        &mut self,
        dom: &Dom,
        base: &Url,
        vp: Vp,
        forms: &[Form],
        controls: &ControlMap,
        images: &ImageSizes,
    ) -> bool {
        self.transaction_start = self.clock;
        self.item_hits = 0;
        self.intrinsic_hits = 0;
        self.shared_bytes.prune();
        self.textarea_extents
            .retain(|_, extent| extent.strong_count() > 0);
        #[cfg(test)]
        if self.cold {
            self.clear();
            dom.box_tree_cache.borrow_mut().clear();
            return false;
        }
        let font_epoch = crate::font_system::page_font_epoch();
        let image_metadata_epoch = crate::img::svg_intrinsic_epoch();
        // Capture before constructing output, never after it: an immutable
        // resource inserted concurrently with this layout must force a miss on
        // the next transaction, not bless older output with the newer revision.
        let svg_sprite_revision = dom.svg_resource_revision();
        let document_svg_revision = crate::img::document_svg_revision();
        let same_global = self.environment.as_ref().is_some_and(|e| {
            e.base == *base
                && e.vp == vp
                // A CSSOM measurement can require descendants omitted by
                // the presentation pass, including inside a cached ancestor.
                && e.defer_hidden_contents == dom.defer_hidden_contents()
                && e.font_epoch == font_epoch
                && e.image_metadata_epoch == image_metadata_epoch
                && e.svg_sprite_revision == svg_sprite_revision
                && e.document_svg_revision == document_svg_revision
        });
        let same_images = self
            .environment
            .as_ref()
            .is_some_and(|e| e.images == *images);
        if !same_images {
            self.inputs.changed();
        }
        let same_forms = self
            .environment
            .as_ref()
            .is_some_and(|e| e.forms == forms && e.controls == *controls);
        if !same_global {
            self.clear();
            dom.box_tree_cache.borrow_mut().clear();
        } else if !same_forms {
            // HTML #dom-input-value / CSSOM View #dom-element-getboundingclientrect:
            // an edit changes the control's contents, not every independent
            // formatting context. Reflow its ancestors at current constraints;
            // retain unrelated items even when the frontend supplies form
            // values separately from the DOM. Include authored buttons, whose
            // child fragments carry form activation links but are not controls.
            fn bindings<'a>(
                forms: &'a [Form],
                controls: &ControlMap,
            ) -> FxHashMap<NodeId, ((usize, usize), Option<&'a crate::doc::Field>)> {
                let mut result = FxHashMap::default();
                for (form, data) in forms.iter().enumerate() {
                    for (field, data) in data.fields.iter().enumerate() {
                        if let Some(node) = data.live_node {
                            result.insert(node, ((form, field), Some(data)));
                        }
                    }
                }
                for (&node, &(form, field)) in controls {
                    result.insert(
                        node,
                        (
                            (form, field),
                            forms.get(form).and_then(|f| f.fields.get(field)),
                        ),
                    );
                }
                result
            }
            let previous = self.environment.as_ref().unwrap();
            let old = bindings(&previous.forms, &previous.controls);
            let new = bindings(forms, controls);
            let changed: FxHashSet<_> = old
                .keys()
                .chain(new.keys())
                .filter(|node| old.get(node) != new.get(node))
                .copied()
                .collect();
            let mut invalid = FxHashSet::default();
            let mut ancestors = Vec::new();
            for node in changed.into_iter().filter(|&node| dom.is_valid(node)) {
                invalid.extend(dom.descendants(node));
                ancestors.push(node);
            }
            let mut visited = FxHashSet::default();
            while let Some(node) = ancestors.pop() {
                if visited.insert(node) {
                    invalid.insert(node);
                    ancestors.extend(dom.parent_composed(node));
                    ancestors.extend(dom.parent_flat(node));
                }
            }
            let mut tree = dom.box_tree_cache.borrow_mut();
            for node in invalid {
                self.invalidate(node);
                tree.invalidate(node);
            }
        }
        if !same_global || !same_forms {
            self.environment = Some(Environment {
                base: base.clone(),
                vp,
                forms: forms.to_vec(),
                controls: controls.clone(),
                images: images.clone(),
                defer_hidden_contents: dom.defer_hidden_contents(),
                font_epoch,
                image_metadata_epoch,
                svg_sprite_revision,
                document_svg_revision,
            });
        } else if !same_images {
            // Natural dimensions affect only the computations which observed
            // that resource. They do not change the styled formatting tree.
            self.environment.as_mut().unwrap().images = images.clone();
        }
        if !same_global || !same_forms || !same_images {
            self.environment_bytes = self.environment.as_ref().map_or(0, Environment::bytes);
            if self.environment_bytes > MAX_BYTES {
                self.clear();
                self.environment = None;
                self.environment_bytes = 0;
                return false;
            }
            while self.retained_bytes() > MAX_BYTES {
                let Some(node) = self.victim() else {
                    self.environment = None;
                    self.environment_bytes = 0;
                    return false;
                };
                self.invalidate(node);
            }
        }
        true
    }

    pub(super) fn replay_inputs(&mut self, inputs: &Inputs) {
        self.inputs.replay(inputs);
    }

    fn remove_variant(&mut self, node: NodeId, index: usize) {
        let entries = self.entries.get_mut(&node).unwrap();
        let removed = entries.swap_remove(index);
        self.bytes -= removed.bytes;
        self.count -= 1;
        self.inputs.release(&removed.inputs);
        if entries.is_empty() {
            self.invalidate(node);
        }
    }

    fn find(&mut self, request: &Request<'_>) -> Option<(&Value, &Inputs)> {
        let entries = self.entries.get(&request.node.node)?;
        let index = entries
            .iter()
            .position(|entry| entry.key.matches(request))?;
        if !self
            .inputs
            .valid(&entries[index].inputs, &self.environment.as_ref()?.images)
        {
            self.remove_variant(request.node.node, index);
            return None;
        }
        // Flex and grid sizing revisit many children within a single
        // transaction. Only a hit across transactions demonstrates reuse
        // independent of those sizing passes.
        let promote = entries[index].used <= self.transaction_start;
        self.clock = self.clock.wrapping_add(1);
        self.touch(request.node.node, usize::from(promote));
        // Moving between lists may allocate recency metadata even on a hit.
        self.trim();
        let entry = &mut self.entries.get_mut(&request.node.node)?[index];
        entry.used = self.clock;
        self.inputs.replay(&entry.inputs);
        Some((&entry.value, &entry.inputs))
    }

    pub(super) fn intrinsic(&mut self, request: &Request<'_>) -> Option<Intrinsic> {
        let (Value::Intrinsic(value), inputs) = self.find(request)? else {
            return None;
        };
        let value = Intrinsic {
            value: *value,
            inputs: inputs.clone(),
        };
        self.intrinsic_hits += 1;
        Some(value)
    }

    pub(super) fn item(&mut self, request: &Request<'_>) -> Option<Item> {
        let _profile = super::diagnostics::enter(super::diagnostics::Op::CacheRead);
        let (Value::Item(item), _) = self.find(request)? else {
            return None;
        };
        let item = (**item).clone();
        self.unconsumed.remove(&request.node.node);
        self.item_hits += 1;
        Some(item)
    }

    fn touch(&mut self, node: NodeId, priority: usize) {
        // A cheap variant must not demote a costly sibling in the bucket.
        for list in &mut self.recency[priority..] {
            if list.contains(node) {
                list.touch(node);
                return;
            }
        }
        for list in &mut self.recency[..priority] {
            list.remove(node);
        }
        self.recency[priority].touch(node);
    }

    /// Only the oldest node of each list competes for eviction. A node's
    /// age is that of its most recently used surviving constraint variant.
    fn victim(&self) -> Option<NodeId> {
        self.recency
            .iter()
            .zip(AGE_WEIGHTS)
            .filter_map(|(list, weight)| list.oldest().map(|node| (node, weight)))
            .max_by_key(|&(node, weight)| {
                let age = self.entries[&node]
                    .iter()
                    .map(|entry| self.clock.wrapping_sub(entry.used))
                    .min()
                    .unwrap();
                (u128::from(age) + 1) * u128::from(weight)
            })
            .map(|(node, _)| node)
    }

    fn trim(&mut self) {
        while self.retained_bytes() > MAX_BYTES {
            let Some(node) = self.victim() else { break };
            self.invalidate(node);
        }
    }

    fn insert(&mut self, request: &Request<'_>, value: Value, payload: usize, inputs: Inputs) {
        let key = Key::new(request);
        let bytes = key.bytes() + payload;
        // Avoid making a deep formatting-context tower quadratic in retained
        // memory. Large results simply use the ordinary layout path.
        if bytes > MAX_ENTRY_BYTES {
            return;
        }
        let previous_inputs = self.inputs.retained_bytes();
        self.inputs.retain(&inputs);
        if bytes + size_of::<Entry>() + self.inputs.retained_bytes() - previous_inputs > MAX_BYTES {
            // Reject an oversized dependency result without evicting useful
            // unrelated entries just to discover that it cannot fit.
            self.inputs.release(&inputs);
            return;
        }
        if payload >= LARGE_FRAGMENT_BYTES {
            if self.unconsumed.len() >= MAX_ADMISSION_HINTS {
                self.unconsumed.clear();
            }
            self.unconsumed.insert(request.node.node, false);
        }
        if self
            .entries
            .get(&request.node.node)
            .is_some_and(|entries| entries.len() >= MAX_VARIANTS)
        {
            // Preserve the other constraint variants. Flex/grid alternate
            // measurement and final constraints; deleting the whole bucket
            // on its ninth variant caused avoidable repeated layout.
            let entries = self.entries.get_mut(&request.node.node).unwrap();
            let oldest = entries
                .iter()
                .enumerate()
                .min_by_key(|(_, e)| e.used)
                .unwrap()
                .0;
            self.remove_variant(request.node.node, oldest);
        }
        while self.count >= MAX_ENTRIES
            || self.retained_bytes() + bytes + size_of::<Entry>() > MAX_BYTES
        {
            let Some(node) = self.victim() else {
                self.inputs.release(&inputs);
                return;
            };
            self.invalidate(node);
        }
        self.clock = self.clock.wrapping_add(1);
        let entries = self.entries.entry(request.node.node).or_default();
        let old_capacity = entries.capacity();
        entries.push(Entry {
            key,
            value,
            bytes,
            used: self.clock,
            inputs,
        });
        self.entry_storage_bytes += (entries.capacity() - old_capacity) * size_of::<Entry>();
        self.bytes += bytes;
        self.count += 1;
        self.touch(request.node.node, request.priority_on_insert(self.clock));
        // Vec/hash-table growth can reserve more than the inserted payload.
        self.trim();
    }

    pub(super) fn store_intrinsic(&mut self, request: &Request<'_>, value: &Intrinsic) {
        self.insert(
            request,
            Value::Intrinsic(value.value),
            0,
            value.inputs.clone(),
        );
    }

    pub(super) fn store_item(
        &mut self,
        request: &Request<'_>,
        fragment: &Frag,
        anchors: &[(NodeId, f32)],
        tracks: &GridTrackMap,
        inputs: Inputs,
    ) {
        self.store_fragment(request, fragment, anchors, tracks, None, inputs);
    }

    pub(super) fn store_block(
        &mut self,
        request: &Request<'_>,
        fragment: &Frag,
        anchors: &[(NodeId, f32)],
        tracks: &GridTrackMap,
        block: BlockOutput,
        inputs: Inputs,
    ) {
        self.store_fragment(request, fragment, anchors, tracks, Some(block), inputs);
    }

    fn store_fragment(
        &mut self,
        request: &Request<'_>,
        fragment: &Frag,
        anchors: &[(NodeId, f32)],
        tracks: &GridTrackMap,
        block: Option<BlockOutput>,
        inputs: Inputs,
    ) {
        let _profile = super::diagnostics::enter(super::diagnostics::Op::CacheWrite);
        // The enclosing ReadScope has already observed this layout's
        // resource inputs. Only defer copying the result into the cache.
        // A second request without another invalidation can cache it
        // immediately, including a flex/grid pass at a different constraint.
        if self
            .unconsumed
            .get_mut(&request.node.node)
            .is_some_and(std::mem::take)
        {
            return;
        }
        fn portable(fragment: &Frag) -> bool {
            !matches!(fragment.kind, FragKind::Fixed(_)) && fragment.children.iter().all(portable)
        }
        if !portable(fragment) {
            super::diagnostics::uncacheable();
            return;
        }
        // Reject oversized results before allocating a copy. The source's
        // Vec capacities conservatively cover the retained clone's storage.
        let Some(fragment_payload) =
            fragment_bytes(fragment, &mut self.shared_bytes, MAX_ENTRY_BYTES)
        else {
            return;
        };
        let fragment = fragment.clone();
        let mut retained_tracks = GridTrackMap::new();
        fn collect(frag: &Frag, tracks: &GridTrackMap, out: &mut GridTrackMap) {
            if let Some(track) = tracks.get(&frag.node) {
                out.insert(frag.node, track.clone());
            }
            for child in &frag.children {
                collect(child, tracks, out);
            }
        }
        if !tracks.is_empty() {
            collect(&fragment, tracks, &mut retained_tracks);
        }
        let item = Item {
            fragment,
            anchors: anchors.to_vec(),
            tracks: retained_tracks,
            block,
        };
        let bytes = size_of::<Item>()
            + item
                .block
                .as_ref()
                .map_or(0, |block| block.flushes.capacity() * size_of::<f32>())
            + fragment_payload
            + item.anchors.capacity() * size_of::<(NodeId, f32)>()
            + item.tracks.capacity() * size_of::<(NodeId, (Vec<f32>, Vec<f32>))>()
            + item
                .tracks
                .values()
                .map(|(cols, rows)| (cols.capacity() + rows.capacity()) * size_of::<f32>())
                .sum::<usize>();
        self.insert(request, Value::Item(Box::new(item)), bytes, inputs);
    }
}

/// Retained-byte totals of the Arc-shared payloads in stored fragments. Every
/// ancestor store measures its complete subtree again, every layout, and an
/// out-of-flow placeholder's box can hold a whole child Document; lines and
/// boxes reused from earlier layouts are the same allocations.
///
/// An entry is keyed by its payload's address and holds a `Weak`. While the
/// payload is alive, that address names it and no other allocation (the weak
/// count keeps the allocation from being freed). A payload is never changed in
/// place once measured: `Arc::make_mut` copies one that is shared, and moves
/// one with only weak references to a new allocation, leaving this entry dead.
/// So a live entry's total is exactly what measuring again would produce.
#[derive(Default)]
struct SharedBytes {
    lines: FxHashMap<usize, (Weak<LineFrag>, usize)>,
    boxes: FxHashMap<usize, (Weak<BoxNode>, usize)>,
}

impl SharedBytes {
    fn line(&mut self, line: &Arc<LineFrag>) -> usize {
        let key = Arc::as_ptr(line) as usize;
        if let Some((payload, bytes)) = self.lines.get(&key)
            && payload.strong_count() > 0
        {
            return *bytes;
        }
        let bytes = size_of::<LineFrag>()
            + 2 * size_of::<usize>()
            + (line.pieces.capacity() + line.atom_boxes.capacity())
                * size_of::<super::inline::Piece>()
            + line
                .pieces
                .iter()
                .chain(&line.atom_boxes)
                .chain(
                    line.laid
                        .iter()
                        .flat_map(|laid| laid.pieces.iter().chain(&laid.atom_boxes)),
                )
                .map(super::inline::Piece::retained_bytes)
                .sum::<usize>()
            + line.laid.as_ref().map_or(0, |laid| {
                size_of::<super::flow::LaidLine>()
                    + (laid.pieces.capacity() + laid.atom_boxes.capacity())
                        * size_of::<super::inline::Piece>()
            });
        self.lines.insert(key, (Arc::downgrade(line), bytes));
        bytes
    }

    /// `tree_cache::box_bytes`, reusing the totals of shared descendant boxes
    /// that an earlier layout already measured.
    fn boxed(&mut self, b: &SharedBox) -> usize {
        let key = Arc::as_ptr(b) as usize;
        if let Some((payload, bytes)) = self.boxes.get(&key)
            && payload.strong_count() > 0
        {
            return *bytes;
        }
        let bytes = super::tree_cache::box_bytes_with(b, &mut |child| self.boxed(child));
        self.boxes.insert(key, (Arc::downgrade(b), bytes));
        bytes
    }

    /// Forget payloads that no longer exist, releasing their allocations.
    fn prune(&mut self) {
        self.lines
            .retain(|_, (payload, _)| payload.strong_count() > 0);
        self.boxes
            .retain(|_, (payload, _)| payload.strong_count() > 0);
        if self.lines.capacity() > self.lines.len().saturating_mul(4).max(64) {
            self.lines.shrink_to(self.lines.len().saturating_mul(2));
        }
        if self.boxes.capacity() > self.boxes.len().saturating_mul(4).max(64) {
            self.boxes.shrink_to(self.boxes.len().saturating_mul(2));
        }
    }

    fn retained_bytes(&self) -> usize {
        self.lines.capacity() * size_of::<(usize, (Weak<LineFrag>, usize))>()
            + self.boxes.capacity() * size_of::<(usize, (Weak<BoxNode>, usize))>()
    }
}

fn fragment_bytes(fragment: &Frag, shared: &mut SharedBytes, limit: usize) -> Option<usize> {
    fn visit(
        fragment: &Frag,
        shared: &mut SharedBytes,
        contexts: &mut FxHashSet<usize>,
        remaining: &mut usize,
    ) -> Option<()> {
        let own = match &fragment.kind {
            FragKind::Line(line) => {
                let contexts = line
                    .pieces
                    .iter()
                    .chain(&line.atom_boxes)
                    .chain(
                        line.laid
                            .iter()
                            .flat_map(|laid| laid.pieces.iter().chain(&laid.atom_boxes)),
                    )
                    .map(|piece| piece.shaping_bytes(contexts))
                    .sum::<usize>();
                shared.line(line).saturating_add(contexts)
            }
            FragKind::TableCell(layers) => std::mem::size_of_val(layers.as_ref()),
            FragKind::Oof(b, placeholder) => {
                // Count every shared dependency conservatively, even when also
                // reachable from another cache entry or the box-tree cache.
                let inl = &placeholder.ctx;
                shared
                    .boxed(b)
                    .saturating_add(size_of::<super::flow::OofStatic>())
                    .saturating_add(inl.font_family.capacity())
                    .saturating_add(inl.language.as_ref().map_or(0, String::capacity))
                    .saturating_add(inl.link.as_ref().map_or(0, |link| link.retained_memory().0))
            }
            _ => 0,
        };
        let bytes = own
            .saturating_add(
                fragment
                    .paint
                    .collapsed_borders
                    .as_ref()
                    .map_or(0, |collapsed| collapsed.retained_bytes()),
            )
            .saturating_add(fragment.children.capacity() * size_of::<Frag>());
        // The remaining charges are nonnegative, including with per-subtree
        // shaping deduplication. An over-budget prefix is enough to reject.
        *remaining = remaining.checked_sub(bytes)?;
        for child in &fragment.children {
            visit(child, shared, contexts, remaining)?;
        }
        Some(())
    }

    let mut remaining = limit;
    visit(fragment, shared, &mut FxHashSet::default(), &mut remaining)?;
    Some(limit - remaining)
}

#[cfg(test)]
pub(super) mod tests {
    use super::*;
    use crate::layout2::{
        TerminalViewport, Viewport, adapt_terminal, measure_retained_layout, paint_retained_layout,
    };

    const HTML: &str = r#"<style>
        body { margin:0; font-size:16px; --pad:3px }
        main { display:grid; grid-template-columns:auto minmax(0,1fr); width:580px; gap:7px }
        #clock { display:flex; align-items:baseline; max-width:180px }
        #island { display:grid; grid-template-columns:1fr 2fr; gap:5px; padding:var(--pad) }
        .card { border:2px solid red; padding:5%; overflow:auto; height:75px }
        #float { float:left; width:25px; height:37px }
        #atomic { display:inline-flex; border:1px solid black; gap:3px }
        #abs-parent { position:relative; padding:4px }
        #abs { position:absolute; right:0; bottom:0; width:13px; height:17px }
        #fixed { position:fixed; right:5px; bottom:7px; width:11px; height:19px }
        #ratio { width:70%; aspect-ratio:2; background:green }
        img { width:30px; height:auto }
    </style><main>
        <header id=clock><span id=tick>12:00</span></header>
        <section id=island><article class=card><span id=float></span>alpha beta gamma delta epsilon</article>
        <article class=card><a href=/next id=atomic><b>linked</b><span>item</span></a><img src=/image.png></article></section>
        <section id=abs-parent><span>absolute anchor</span><i id=abs></i></section>
        <div id=ratio></div>
    </main><div id=fixed></div><footer id=below>below</footer>"#;

    pub(in crate::layout2) fn assert_cold(
        dom: &mut Dom,
        base: &Url,
        viewport: Viewport,
        forms: &[Form],
        controls: &ControlMap,
        images: &ImageSizes,
    ) -> (usize, usize) {
        // A parallel page-load test must not change page fonts or document
        // SVG inputs between the warm paint and its cold reconstruction.
        let _inputs = crate::layout2::stable_global_layout_inputs();
        assert_cold_unguarded(dom, base, viewport, forms, controls, images)
    }

    /// `assert_cold` for a caller already holding the stable-inputs guard
    /// (a std RwLock read must not be taken twice on one thread).
    fn assert_cold_unguarded(
        dom: &mut Dom,
        base: &Url,
        viewport: Viewport,
        forms: &[Form],
        controls: &ControlMap,
        images: &ImageSizes,
    ) -> (usize, usize) {
        let warm = measure_retained_layout(dom, base, viewport, forms, controls, images);
        let hits = (warm.work.item_hits, warm.work.intrinsic_hits);
        let painted = paint_retained_layout(
            dom,
            base,
            controls,
            images,
            warm.fragments.unwrap(),
            warm.boxes.clone(),
            warm.tracks.clone(),
            true,
        );
        dom.force_cold_style_layout_for_test();
        let cold = measure_retained_layout(dom, base, viewport, forms, controls, images);
        assert_eq!((cold.work.item_hits, cold.work.intrinsic_hits), (0, 0));
        assert_eq!(warm.boxes, cold.boxes, "reused border-box geometry");
        assert_eq!(warm.tracks, cold.tracks, "reused grid CSSOM track sizes");
        assert_eq!(
            warm.scrolling_areas, cold.scrolling_areas,
            "reused overflow bounds"
        );
        let cold = paint_retained_layout(
            dom,
            base,
            controls,
            images,
            cold.fragments.unwrap(),
            cold.boxes,
            cold.tracks,
            true,
        );
        assert!(
            painted.presentation_eq(&cold),
            "reused display list / hit-test payload"
        );
        let terminal = TerminalViewport::new(80, 30, 8., 16.);
        assert_eq!(
            adapt_terminal(&painted, terminal, &Default::default()).rows,
            adapt_terminal(&cold, terminal, &Default::default()).rows
        );
        dom.layout_cache.borrow_mut().cold = false;
        hits
    }

    #[test]
    fn deferred_positioned_children_do_not_multiply_nested_grid_work() {
        use crate::layout2::diagnostics::{Op, measure};
        let base = Url::parse("https://example.com/").unwrap();
        let vp = Viewport::new(640., 480.);
        for depth in [4, 8, 12, 24, 48] {
            let mut dom =
                Dom::parse_document(&crate::layout2::engine_bench::nested(depth, "grid", true));
            for edit in [false, true] {
                if edit {
                    let text = dom.children(dom.get_by_id("edit").unwrap())[0];
                    dom.set_text(text, "changed content wraps differently");
                }
                let (layout, profile) = measure(|| {
                    measure_retained_layout(
                        &dom,
                        &base,
                        vp,
                        &[],
                        &ControlMap::new(),
                        &ImageSizes::new(),
                    )
                });
                assert!(layout.fragments.is_some());
                let requests = profile.samples[Op::Item as usize].calls;
                assert!(
                    requests <= 8 * depth + 4,
                    "depth={depth}, edit={edit}, requests={requests}"
                );
                assert_eq!(profile.uncacheable, 0);
            }
        }
    }

    #[test]
    fn deferred_positioning_reuses_inputs_and_resolves_current_containing_blocks() {
        let mut dom = Dom::parse_document(
            r#"<style>
            main { display:grid; grid-template-columns:1fr; width:400px; position:relative; padding:7px }
            section { display:flex; flex-direction:column; padding:5px }
            article { display:grid; grid-template-columns:1fr; overflow:hidden }
            #abs { position:absolute; right:3%; bottom:2px; width:20%; height:40%; padding:2px }
            #nested { position:absolute; left:10%; top:50%; width:7px; height:11px }
            #fixed { position:fixed; right:3px; bottom:5px; width:13px; height:17px }
        </style><main id=cb><section><article><div id=text>alpha beta gamma delta</div>
        <aside id=abs>positioned<span id=nested></span><b id=fixed></b></aside>
        </article></section></main>"#,
        );
        let base = Url::parse("https://example.com/").unwrap();
        let vp = Viewport::new(640., 480.);
        let controls = ControlMap::new();
        let images = ImageSizes::new();
        for (id, style) in [
            ("cb", "margin:13px; height:90px"),
            (
                "cb",
                "width:250px; height:140px; transform:translate(11px,7px)",
            ),
            (
                "abs",
                "position:absolute; left:10%; top:20%; font-size:25px",
            ),
            ("cb", "height:200px; overflow:hidden; border:9px solid"),
            ("fixed", "position:absolute; left:3px; top:5px"),
        ] {
            measure_retained_layout(&dom, &base, vp, &[], &controls, &images);
            dom.set_attr(dom.get_by_id(id).unwrap(), "style", style);
            assert_cold(&mut dom, &base, vp, &[], &controls, &images);
        }
        let text = dom.children(dom.get_by_id("text").unwrap())[0];
        dom.set_text(
            text,
            "a much longer line changes the static position and containing block height",
        );
        assert_cold(&mut dom, &base, vp, &[], &controls, &images);
    }

    #[test]
    fn block_reuse_preserves_collapsing_margins_floats_and_cursor_outputs() {
        let base = Url::parse("https://example.com/").unwrap();
        let vp = Viewport::new(480., 320.);
        let controls = ControlMap::new();
        let images = ImageSizes::new();
        let mut dom = Dom::parse_document(
            r#"<style>
            body { margin:0 } main { margin-top:13px; width:300px }
            .empty { margin:17px 0 -11px } p { margin:7px 0 -3px }
            .island { display:flow-root; padding:3px }
            .float { float:left; width:70px; height:80px }
            .clear { clear:both; margin-top:-9px }
        </style><main><div id=edit>before</div><div class=empty></div>
        <section id=flow><div class=empty></div><p>collapsed through parent</p>
        <div class=island><i class=float></i><p>independent floats wrap this text</p></div>
        <p>last child</p></section><div id=external></div>
        <p>text beside external float</p><div class=clear>cleared</div>
        <div class=empty></div><p>after</p></main>"#,
        );
        measure_retained_layout(&dom, &base, vp, &[], &controls, &images);
        let text = dom.children(dom.get_by_id("edit").unwrap())[0];
        for change in 0..6 {
            match change {
                0 => dom.set_text(text, "same height"),
                1 => dom.set_attr(
                    dom.get_by_id("edit").unwrap(),
                    "style",
                    "height:83px;margin-bottom:-19px",
                ),
                2 => dom.set_attr(dom.get_by_id("external").unwrap(), "class", "float"),
                3 => dom.set_attr(
                    dom.get_by_id("flow").unwrap(),
                    "style",
                    "border-top:2px solid;min-height:170px",
                ),
                4 => dom.set_attr(
                    dom.get_by_id("external").unwrap(),
                    "style",
                    "float:right;height:200px",
                ),
                _ => dom.set_attr(dom.get_by_id("external").unwrap(), "style", "float:none"),
            }
            assert_cold(&mut dom, &base, vp, &[], &controls, &images);
            measure_retained_layout(&dom, &base, vp, &[], &controls, &images);
        }
    }

    #[test]
    fn local_block_edit_only_recalculates_its_formatting_path() {
        use crate::layout2::diagnostics::{Op, measure};
        let base = Url::parse("https://example.com/").unwrap();
        let vp = Viewport::new(640., 480.);
        let mut dom = Dom::parse_document(&format!(
            "<main><p id=edit>alpha</p>{}</main>",
            "<p>unchanged sibling</p>".repeat(220)
        ));
        let layout = |dom: &Dom| {
            measure_retained_layout(dom, &base, vp, &[], &ControlMap::new(), &ImageSizes::new())
        };
        let text = dom.children(dom.get_by_id("edit").unwrap())[0];
        let mut stable = false;
        for iteration in 0..16 {
            // Other parallel tests install fonts/SVG metadata. Those are valid
            // global invalidations; assert work bounds on a stable-resource run.
            let resources = (
                crate::font_system::page_font_epoch(),
                crate::img::svg_intrinsic_epoch(),
            );
            layout(&dom);
            dom.set_text(text, if iteration % 2 == 0 { "beta" } else { "alpha" });
            let (_, profile) = measure(|| layout(&dom));
            if resources
                != (
                    crate::font_system::page_font_epoch(),
                    crate::img::svg_intrinsic_epoch(),
                )
            {
                continue;
            }
            assert!(
                profile.samples[Op::BlockCompute as usize].calls <= 4,
                "{profile:?}"
            );
            assert_eq!(profile.samples[Op::Inline as usize].calls, 1);
            stable = true;
            break;
        }
        assert!(stable, "resource revisions never settled");
        assert_cold(
            &mut dom,
            &base,
            vp,
            &[],
            &ControlMap::new(),
            &ImageSizes::new(),
        );
    }

    #[test]
    fn text_updates_reuse_independent_items_but_reflow_parent_constraints() {
        let mut dom = Dom::parse_document(HTML);
        let base = Url::parse("https://example.com/").unwrap();
        let vp = Viewport::new(640., 480.);
        let controls = ControlMap::new();
        let images = ImageSizes::from([("https://example.com/image.png".to_owned(), (120, 80))]);
        let island = dom.get_by_id("island").unwrap();
        for text in [
            "12:01",
            "a much longer clock wrapping across several lines",
            "x",
            "",
            "12:02",
        ] {
            measure_retained_layout(&dom, &base, vp, &[], &controls, &images);
            assert!(dom.layout_cache.borrow().entries.contains_key(&island));
            dom.set_text(dom.get_by_id("tick").unwrap(), text);
            assert!(
                dom.layout_cache.borrow().entries.contains_key(&island),
                "independent item must survive mutation"
            );
            let hits = assert_cold(&mut dom, &base, vp, &[], &controls, &images);
            assert!(hits.0 + hits.1 > 0, "test must exercise reuse");
        }
    }

    #[test]
    fn typing_retains_independent_counter_and_quote_layout() {
        let mut dom = Dom::parse_document(
            r#"<style>
                body { counter-reset:item; quotes:'[' ']' '(' ')' }
                main { display:flex; width:550px }
                #editor { width:120px }
                aside { display:grid; grid-template-columns:1fr 1fr; width:250px }
                p { counter-increment:item }
                p::before { content:counter(item) open-quote }
                p::after { content:close-quote }
                body:has(#editor:empty) p { counter-increment:item 3 }
            </style><main><div id=editor contenteditable dir=auto>a</div>
            <aside id=island><p>one</p><p>two <q>nested</q></p></aside></main>"#,
        );
        let base = Url::parse("https://example.com/").unwrap();
        let vp = Viewport::new(640., 480.);
        let controls = ControlMap::new();
        let images = ImageSizes::new();
        let editor = dom.get_by_id("editor").unwrap();
        let text_node = dom.children(editor)[0];
        let island = dom.get_by_id("island").unwrap();
        for text in ["ab", "a much longer draft that wraps", "", "a"] {
            measure_retained_layout(&dom, &base, vp, &[], &controls, &images);
            assert!(dom.layout_cache.borrow().entries.contains_key(&island));
            let empty_changed = dom.text_content(editor).is_empty() != text.is_empty();
            dom.set_text(text_node, text);
            if !empty_changed {
                assert!(
                    dom.layout_cache.borrow().entries.contains_key(&island),
                    "typing must retain unrelated generated content"
                );
            }
            assert_cold(&mut dom, &base, vp, &[], &controls, &images);
        }
    }

    #[test]
    fn streaming_text_after_shadow_probe_and_scroll_keeps_unchanged_items() {
        let mut dom = Dom::parse_document(&format!(
            "{HTML}<style>:dir(ltr) {{ color:black }} :placeholder-shown {{ color:gray }}</style>"
        ));
        let probe = dom.create_element("div");
        dom.attach_shadow(probe);
        let base = Url::parse("https://example.com/").unwrap();
        let vp = Viewport::new(640., 480.);
        let controls = ControlMap::new();
        let images = ImageSizes::new();
        let island = dom.get_by_id("island").unwrap();
        let tick = dom.get_by_id("tick").unwrap();
        for i in 0..4 {
            measure_retained_layout(&dom, &base, vp, &[], &controls, &images);
            dom.set_scroll_pos(island, f64::from(i) * 20., 0., true);
            dom.set_text(tick, &format!("streamed token {i}"));
            assert!(
                dom.layout_cache.borrow().entries.contains_key(&island),
                "detached shadow probe cannot invalidate unrelated layout"
            );
            let hits = assert_cold(&mut dom, &base, vp, &[], &controls, &images);
            assert!(
                hits.0 + hits.1 > 0,
                "unchanged items must survive scrolling followed by text updates"
            );
        }
    }

    #[test]
    fn detached_measurement_attributes_preserve_live_formatting_contexts() {
        let mut dom = Dom::parse_document(HTML);
        let base = Url::parse("https://example.com/").unwrap();
        let vp = Viewport::new(640., 480.);
        let images = ImageSizes::new();
        let controls = ControlMap::new();
        for tag in ["span", "input", "script"] {
            measure_retained_layout(&dom, &base, vp, &[], &controls, &images);
            let node = dom.create_element(tag);
            dom.set_attr(node, "id", "probe");
            dom.set_attr(node, "name", "probe");
            dom.set_attr(node, "type", "text");
            let hits = assert_cold(&mut dom, &base, vp, &[], &controls, &images);
            assert!(
                hits.0 + hits.1 > 0,
                "detached {tag} expired unrelated layout"
            );
            dom.append(dom.get_by_id("clock").unwrap(), node);
            assert_cold(&mut dom, &base, vp, &[], &controls, &images);
        }
    }

    #[test]
    fn activation_changes_reuse_independent_items_and_refresh_descendant_links() {
        let mut dom = Dom::parse_document(&format!(
            "{HTML}<div id=host><span id=slotted>projected text</span></div>"
        ));
        let host = dom.get_by_id("host").unwrap();
        let shadow = dom.attach_shadow(host);
        let anchor = dom.create_element("a");
        dom.set_attr(anchor, "href", "/shadow-link");
        let slot = dom.create_element("slot");
        dom.append(anchor, slot);
        dom.append(shadow, anchor);
        let clock = dom.get_by_id("clock").unwrap();
        let tick = dom.get_by_id("tick").unwrap();
        let island = dom.get_by_id("island").unwrap();
        let base = Url::parse("https://example.com/").unwrap();
        let vp = Viewport::new(640., 480.);
        let controls = ControlMap::new();
        let images = ImageSizes::new();
        dom.set_render_clickables(Default::default(), true);
        for clickables in [
            vec![clock],
            vec![clock, tick],
            vec![tick],
            vec![],
            vec![anchor],
            vec![slot],
            vec![],
        ] {
            measure_retained_layout(&dom, &base, vp, &[], &controls, &images);
            let epoch = dom.epoch();
            let presentation = dom.layout_presentation_epoch();
            dom.set_render_clickables(clickables.into_iter().collect(), true);
            assert_eq!(dom.epoch(), epoch, "listeners are not DOM mutations");
            assert_ne!(dom.layout_presentation_epoch(), presentation);
            assert!(dom.layout_cache.borrow().entries.contains_key(&island));
            let hits = assert_cold(&mut dom, &base, vp, &[], &controls, &images);
            assert!(
                hits.0 + hits.1 > 0,
                "listener changes expired independent items"
            );
        }
        for live in [false, true] {
            dom.set_render_clickables([clock].into_iter().collect(), live);
            assert_cold(&mut dom, &base, vp, &[], &controls, &images);
        }
    }

    #[test]
    fn svg_resources_and_header_mutations_retain_independent_html_layout() {
        let mut dom = Dom::parse_document(&format!(
            r##"{HTML}<style>#clock > :last-child {{ margin-right:2px }}</style>
            <svg id="definitions" style="display:none"><symbol id="shape" viewBox="0 0 20 20">
            <path id="path" d="M0 0H20V20Z"/><text id="text">old</text></symbol></svg>
            <div style="display:flex"><svg width="24" height="24"><use href="#shape"/></svg></div>"##
        ));
        let base = Url::parse("https://example.com/").unwrap();
        let vp = Viewport::new(640., 480.);
        let images = ImageSizes::new();
        let controls = ControlMap::new();
        let header = dom.get_by_id("clock").unwrap();
        for child in dom.parse_fragment_into(
            "header",
            r#"<svg width="16" height="16"><circle r="7" cx="8" cy="8"/></svg>"#,
        ) {
            dom.append(header, child);
        }
        let probe = dom.create_element("span");
        dom.set_text(probe, "measurement");
        dom.set_attr(probe, "style", "position:absolute;visibility:hidden");
        let path = dom.get_by_id("path").unwrap();
        let definition = dom.get_by_id("definitions").unwrap();
        let shape = dom.get_by_id("shape").unwrap();
        let parent = dom.node(definition).parent.unwrap();
        for step in 0..8 {
            // The warm-up must see the same global inputs as the check.
            let _inputs = crate::layout2::stable_global_layout_inputs();
            measure_retained_layout(&dom, &base, vp, &[], &controls, &images);
            match step {
                0 => dom.append(header, probe),
                1 => dom.detach(probe),
                2 => dom.set_attr(path, "d", "M0 0H10V10Z"),
                3 => dom.set_text(dom.get_by_id("text").unwrap(), "replacement"),
                4 => dom.detach(path),
                5 => dom.detach(definition),
                6 => dom.append(parent, definition),
                _ => dom.append(shape, path),
            }
            let hits = assert_cold_unguarded(&mut dom, &base, vp, &[], &controls, &images);
            assert!(
                hits.0 + hits.1 > 0,
                "independent HTML layout expired at step {step}"
            );
        }
    }

    #[test]
    fn renaming_nonradio_inputs_reuses_unrelated_boxes_and_updates_name_selectors() {
        let _inputs = crate::layout2::stable_global_layout_inputs();
        let mut dom = Dom::parse_document(&format!(
            "{HTML}<style>form:has([name=upload]) + aside {{ width:37px }}
             input[name=upload] + label {{ padding:5px }}</style>
             <form><input id=control type=file><label for=control>file</label></form>
             <aside id=status>status</aside>"
        ));
        let base = Url::parse("https://example.com/").unwrap();
        let vp = Viewport::new(640., 480.);
        let images = ImageSizes::new();
        let island = dom.get_by_id("island").unwrap();
        let status = dom.get_by_id("status").unwrap();
        let input = dom.get_by_id("control").unwrap();
        for present in [true, false] {
            let (forms, controls) = crate::http::extract_forms_arena(&dom, &base, None);
            measure_retained_layout(&dom, &base, vp, &forms, &controls, &images);
            if present {
                dom.set_attr(input, "name", "upload");
            } else {
                dom.remove_attr(input, "name");
            }
            let (forms, controls) = crate::http::extract_forms_arena(&dom, &base, None);
            assert_eq!(
                dom.computed_value_resolved(status, "width").as_deref() == Some("37px"),
                present
            );
            assert!(dom.layout_cache.borrow().retains(island));
            let hits = assert_cold_unguarded(&mut dom, &base, vp, &forms, &controls, &images);
            assert!(hits.0 + hits.1 > 0);
        }
    }

    #[test]
    fn form_edits_and_associations_reuse_independent_formatting_contexts() {
        let mut dom = Dom::parse_document(&format!(
            "{HTML}<form id=entry style='display:flex'><input name=x value=hello><input type=hidden name=h value=secret><button name=send><b>Send</b></button></form>"
        ));
        let base = Url::parse("https://example.com/").unwrap();
        let vp = Viewport::new(640., 480.);
        let images = ImageSizes::new();
        let (mut forms, mut controls) = crate::http::extract_forms_arena(&dom, &base, None);
        let island = dom.get_by_id("island").unwrap();
        let input = *controls.iter().find(|(_, p)| **p == (0, 0)).unwrap().0;
        let entry = dom.get_by_id("entry").unwrap();
        let probe = dom.create_element("span");
        dom.set_attr(probe, "style", "visibility:hidden");
        dom.set_text(probe, "a transient text measurement");
        for append in [true, false] {
            measure_retained_layout(&dom, &base, vp, &forms, &controls, &images);
            if append {
                dom.append(entry, probe);
            } else {
                dom.detach(probe);
            }
            // Reusing controls' styles must still reflow the form around its
            // changed content, and preserve both frontend paint products.
            assert_cold(&mut dom, &base, vp, &forms, &controls, &images);
        }
        for step in 0..5 {
            measure_retained_layout(&dom, &base, vp, &forms, &controls, &images);
            assert!(dom.layout_cache.borrow().entries.contains_key(&island));
            match step {
                0 => forms[0].fields[0].value = "edited without mutating an attribute".into(),
                1 => forms[0].fields[1].kind = crate::doc::FieldKind::Text,
                2 => {
                    // Reindex both mapped controls and authored button links.
                    forms.insert(0, forms[0].clone());
                    forms[0].fields.clear();
                    for pair in controls.values_mut() {
                        pair.0 = 1;
                    }
                }
                3 => {
                    controls.remove(&input);
                    forms[1].fields[0].live_node = None;
                }
                _ => forms[1].fields.clear(),
            }
            let hits = assert_cold(&mut dom, &base, vp, &forms, &controls, &images);
            assert!(
                hits.0 + hits.1 > 0,
                "unrelated items were expired at step {step}"
            );
        }
    }

    #[test]
    fn cache_inputs_cover_viewport_resources_forms_and_inherited_styles() {
        let mut dom = Dom::parse_document(HTML);
        let base = Url::parse("https://example.com/").unwrap();
        let controls = ControlMap::new();
        let mut images = ImageSizes::new();
        for (width, height) in [(640., 480.), (400., 300.), (900., 600.), (640., 480.)] {
            let vp = Viewport::new(width, height);
            dom.set_viewport_px(width, height);
            measure_retained_layout(&dom, &base, vp, &[], &controls, &images);
            images.insert(
                "https://example.com/image.png".to_owned(),
                (30, height as u32),
            );
            assert_cold(&mut dom, &base, vp, &[], &controls, &images);
            measure_retained_layout(&dom, &base, vp, &[], &controls, &images);
            dom.set_attr(
                dom.get_by_id("island").unwrap(),
                "style",
                "font-size:23px;--pad:9px;opacity:.6",
            );
            assert_cold(&mut dom, &base, vp, &[], &controls, &images);
        }
        let html = "<style>form {display:flex}</style><form><input name=x value=hello></form>";
        let mut dom = Dom::parse_document(html);
        let (mut forms, controls) = crate::http::extract_forms_arena(&dom, &base, None);
        let vp = Viewport::new(640., 480.);
        measure_retained_layout(&dom, &base, vp, &forms, &controls, &images);
        forms[0].fields[0].value = "changed without a DOM attribute write".to_owned();
        assert_cold(&mut dom, &base, vp, &forms, &controls, &images);
    }

    #[test]
    fn registered_container_units_settle_without_at_container_rules() {
        let mut dom = Dom::parse_document(
            r#"<style>
            @property --size { syntax:"<length>"; inherits:true; initial-value:0px }
            #container { container-type:inline-size; width:200px }
            #child { --size:10cqw; width:var(--size); height:11px }
        </style><div id=container><div id=child></div></div>"#,
        );
        let base = Url::parse("https://example.com/").unwrap();
        let vp = Viewport::new(640., 480.);
        let child = dom.get_by_id("child").unwrap();
        let container = dom.get_by_id("container").unwrap();
        for width in [200, 350, 120] {
            dom.set_attr(container, "style", &format!("width:{width}px"));
            let layout = measure_retained_layout(
                &dom,
                &base,
                vp,
                &[],
                &ControlMap::new(),
                &ImageSizes::new(),
            );
            assert_eq!(layout.boxes[&child].width, f64::from(width) / 10.);
            assert!(layout.work.passes <= 3);
            assert_cold(
                &mut dom,
                &base,
                vp,
                &[],
                &ControlMap::new(),
                &ImageSizes::new(),
            );
        }
    }

    #[test]
    fn container_units_compute_to_lengths_in_ordinary_properties() {
        // CSS Conditional 5 #container-lengths: cq units are lengths in any
        // property, not only through registered custom properties. A carousel
        // image capped at `max-width:100cqw` rendered at its natural size.
        let mut dom = Dom::parse_document(
            r#"<style>
            #container { container-type:inline-size; width:200px }
            #child { width:1000px; max-width:calc(100cqw - 10px); height:11px }
            #flat { width:5cqi; height:11px }
        </style><div id=container><div id=child></div><div id=flat></div></div>"#,
        );
        let base = Url::parse("https://example.com/").unwrap();
        let vp = Viewport::new(640., 480.);
        let child = dom.get_by_id("child").unwrap();
        let flat = dom.get_by_id("flat").unwrap();
        let container = dom.get_by_id("container").unwrap();
        for width in [200, 350, 120] {
            dom.set_attr(container, "style", &format!("width:{width}px"));
            let layout = measure_retained_layout(
                &dom,
                &base,
                vp,
                &[],
                &ControlMap::new(),
                &ImageSizes::new(),
            );
            assert_eq!(layout.boxes[&child].width, f64::from(width) - 10.);
            assert_eq!(layout.boxes[&flat].width, f64::from(width) / 20.);
            assert_eq!(
                dom.computed_value_resolved(child, "max-width"),
                Some(format!("calc({}px - 10px)", width))
            );
        }
    }

    #[test]
    fn font_sizes_compute_with_container_units_and_inherit_absolute_lengths() {
        let mut dom = Dom::parse_document(
            r#"<!doctype html><style>
            #outer { container-type:size; width:500px; height:200px }
            #inner { container-type:inline-size }
            #label {
                --size:calc(4cqw + 2cqh);
                font:italic 700 clamp(10px, var(--size), 40px) / 1.25 sans-serif;
            }
            #inherited { width:2em }
            #half { font-size:50%; width:4em }
            #fallback { font-size:5cqw }
        </style><div id=outer><div id=inner><div id=label>
            <div id=inherited>Label</div><div id=half>Caption</div>
        </div></div></div><div id=fallback>Outside</div>"#,
        );
        dom.set_viewport_px(640., 480.);
        let base = Url::parse("https://example.com/").unwrap();
        let vp = Viewport::new(640., 480.);
        let id = |name| dom.get_by_id(name).unwrap();
        let (inner, label, inherited, half, fallback) = (
            id("inner"),
            id("label"),
            id("inherited"),
            id("half"),
            id("fallback"),
        );
        for (width, font) in [(200, 12.), (350, 18.), (100, 10.)] {
            dom.set_attr(inner, "style", &format!("width:{width}px"));
            let layout = measure_retained_layout(
                &dom,
                &base,
                vp,
                &[],
                &ControlMap::new(),
                &ImageSizes::new(),
            );
            assert_eq!(
                dom.cssom_resolved_value(label, "font-size"),
                Some(format!("{font}px"))
            );
            assert_eq!(dom.font_px(inherited), font);
            assert_eq!(dom.font_px(half), font / 2.);
            assert_eq!(dom.font_px(fallback), 32.);
            assert_eq!(layout.boxes[&inherited].width, f64::from(font) * 2.);
            assert_eq!(layout.boxes[&half].width, f64::from(font) * 2.);
        }
    }

    #[test]
    fn gallery_edit_reuses_independent_cards_with_bounded_storage() {
        use super::super::diagnostics::{Op, measure};
        let base = Url::parse("https://gallery.test/").unwrap();
        let vp = Viewport::new(1280., 720.);
        let html = format!(
            "<style>body{{margin:0}}main,.panel{{display:flex;flex-wrap:wrap}}\
             .card{{display:flex;flex-direction:column;width:240px}}\
             .thumb{{position:relative}}img{{width:240px;height:auto}}\
             .badge{{position:absolute;right:0;bottom:0}}</style><input id=search><main>{}</main>",
            format!("<section class=panel>{}</section>",
                "<article class=card><div class=thumb><img src=/picture.png><span class=badge>badge</span></div><div><b>Title</b><span> caption</span></div></article>".repeat(24)
            ).repeat(12)
        );
        let images = ImageSizes::from([("https://gallery.test/picture.png".into(), (480, 320))]);
        for _ in 0..16 {
            let mut dom = Dom::parse_document(&html);
            let revision = (
                crate::font_system::page_font_epoch(),
                crate::img::svg_intrinsic_epoch(),
                crate::dom::svg_sprite_revision(),
                crate::img::document_svg_revision(),
            );
            let (forms, controls) = crate::http::extract_forms_arena(&dom, &base, None);
            measure_retained_layout(&dom, &base, vp, &forms, &controls, &images);
            dom.set_attr(dom.get_by_id("search").unwrap(), "value", "gallery");
            let (forms, controls) = crate::http::extract_forms_arena(&dom, &base, None);
            let (_, work) =
                measure(|| measure_retained_layout(&dom, &base, vp, &forms, &controls, &images));
            assert!(dom.layout_cache.borrow().retained_bytes() <= MAX_BYTES);
            let stable = revision
                == (
                    crate::font_system::page_font_epoch(),
                    crate::img::svg_intrinsic_epoch(),
                    crate::dom::svg_sprite_revision(),
                    crate::img::document_svg_revision(),
                );
            assert_cold(&mut dom, &base, vp, &forms, &controls, &images);
            if stable {
                assert!(
                    work.samples[Op::ItemCompute as usize].calls < 100,
                    "editing one input recomputed gallery cards: {work:?}"
                );
                return;
            }
        }
        panic!("no resource-stable gallery transaction");
    }

    // CSS Flexbox 1 #algo-cross-item and #algo-stretch can lay out the
    // same item under distinct constraints. The enclosing rows move on
    // each pass, so a cached absolute block position cannot hide item work.
    #[test]
    fn moving_rows_reuse_items_when_their_descendants_exceed_the_cache() {
        use super::super::diagnostics::{Op, measure};
        let _guard = crate::layout2::stable_global_layout_inputs();
        let base = Url::parse("https://layout.invalid/").unwrap();
        let vp = Viewport::new(1366., 768.);
        let controls = ControlMap::new();
        let images = ImageSizes::new();
        let card = "<article><div><b>badge</b></div><h3>Title</h3>\
            <footer><span>one</span><span>two</span></footer></article>";
        let row = format!("<section>{}</section>", card.repeat(20));
        let mut dom = Dom::parse_document(&format!(
            "<style>body{{margin:0}}section{{display:flex;overflow:hidden}}\
            article{{display:flex;flex-direction:column;flex:0 0 220px}}\
            article div{{height:180px;position:relative}}b{{position:absolute;right:0;bottom:0}}\
            footer{{display:flex;justify-content:space-between;padding:5px}}\
            </style><div id=marker></div><main id=gallery>{}</main>",
            row.repeat(80)
        ));
        let marker = dom.get_by_id("marker").unwrap();
        let gallery = dom.get_by_id("gallery").unwrap();
        let read = |dom: &Dom| {
            measure(|| measure_retained_layout(dom, &base, vp, &[], &controls, &images))
        };
        let operations = |work: &super::super::diagnostics::Profile| {
            work.samples[Op::ItemCompute as usize].calls
                + work.samples[Op::IntrinsicCompute as usize].calls
        };
        let (_, first) = read(&dom);
        assert!(operations(&first) > MAX_ENTRIES);
        for height in 1..=3 {
            dom.set_attr(marker, "style", &format!("height:{height}px"));
            let (warm, work) = read(&dom);
            assert_eq!(warm.boxes[&gallery].top, f64::from(height));
            assert!(operations(&work) < operations(&first) / 2, "{work:?}");
            let cache = dom.layout_cache.borrow();
            assert!(cache.count <= MAX_ENTRIES);
            assert!(cache.retained_bytes() <= MAX_BYTES);
        }
        // A changed card must still discard cached ancestors, including
        // any that earned priority by serving the preceding reads.
        let title = dom
            .descendants(gallery)
            .find(|&n| dom.tag_name(n) == Some("h3"))
            .unwrap();
        dom.set_attr(title, "style", "height:123px");
        assert_cold_unguarded(&mut dom, &base, vp, &[], &controls, &images);
    }

    #[test]
    fn generated_transform_reuses_flow_and_updates_overflow() {
        // CSS Transforms 1 #transform-rendering. The transform extends
        // overflow without moving the next box in normal flow.
        let _guard = crate::layout2::stable_global_layout_inputs();
        let base = Url::parse("https://layout.invalid/").unwrap();
        let vp = Viewport::new(640., 480.);
        let controls = ControlMap::new();
        let images = ImageSizes::new();
        let read = |dom: &Dom| measure_retained_layout(dom, &base, vp, &[], &controls, &images);
        for (pseudo, position) in [("before", "absolute"), ("after", "static")] {
            let mut dom = Dom::parse_document(&format!(
                "<style>body{{margin:0}}#host{{width:100px;height:20px;position:relative;overflow:auto}}\
                 #host::{pseudo}{{content:'';display:block;position:{position};left:0;top:0;\
                 width:100px;height:20px;background:blue;animation:slide 1s linear}}\
                 @keyframes slide{{from{{transform:translateX(0%)}}to{{transform:translateX(100%)}}}}\
                 </style><div id=host></div><div id=next>text</div>"
            ));
            dom.set_viewport_px(vp.width, vp.height);
            let host = dom.get_by_id("host").unwrap();
            let next = dom.get_by_id("next").unwrap();
            dom.update_css_animations(0.);
            dom.update_css_animations(0.25);
            let first = read(&dom);
            assert_eq!(first.scrolling_areas[&host].width, 125.);
            let _ = dom.take_css_animation_updates();
            let epoch = dom.layout_presentation_epoch();
            dom.update_css_animations(0.75);
            assert_ne!(epoch, dom.layout_presentation_epoch());
            assert!(dom.take_css_animation_updates().1);
            let moved = read(&dom);
            assert_eq!(moved.work.tree_builds, 0);
            assert!(moved.work.item_hits > 0);
            assert_eq!(moved.scrolling_areas[&host].width, 175.);
            assert_eq!(moved.boxes[&next].top, 20.);
            let paint = |frame: &super::super::RetainedMeasurement| {
                paint_retained_layout(
                    &dom,
                    &base,
                    &controls,
                    &images,
                    frame.fragments.clone().unwrap(),
                    frame.boxes.clone(),
                    frame.tracks.clone(),
                    true,
                )
            };
            // The two snapshots own distinct transforms even though the
            // current DOM sample is already at 75%.
            for (frame, shift) in [(&first, 25.), (&moved, 75.)] {
                assert!(paint(frame).paint.primitives.iter().any(|command| matches!(
                    command, crate::render::DisplayCommand::PushTransform(matrix)
                    if (matrix.0[4] - shift).abs() < 0.01
                )));
            }
            assert_cold_unguarded(&mut dom, &base, vp, &[], &controls, &images);
            dom.update_css_animations(1.);
            let ended = read(&dom);
            assert_eq!(ended.scrolling_areas[&host].width, 100.);
            assert_cold_unguarded(&mut dom, &base, vp, &[], &controls, &images);
        }
    }

    #[test]
    fn generated_transform_with_a_size_change_rebuilds_the_box() {
        let mut dom = Dom::parse_document(
            "<style>body{margin:0}#host::after{content:'';display:block;animation:grow 1s linear}\
             @keyframes grow{from{height:10px;transform:translateX(0px)}\
             to{height:50px;transform:translateX(40px)}}</style><div id=host></div>",
        );
        let base = Url::parse("https://layout.invalid/").unwrap();
        let vp = Viewport::new(640., 480.);
        dom.set_viewport_px(vp.width, vp.height);
        let host = dom.get_by_id("host").unwrap();
        dom.update_css_animations(0.);
        for (time, height) in [(0.25, 20.), (0.75, 40.)] {
            dom.update_css_animations(time);
            let frame = measure_retained_layout(
                &dom,
                &base,
                vp,
                &[],
                &ControlMap::new(),
                &ImageSizes::new(),
            );
            assert_eq!(frame.boxes[&host].height, height);
        }
    }

    #[test]
    fn image_arrival_reuses_the_formatting_tree_and_independent_fragments() {
        let base = Url::parse("https://image-inputs.test/").unwrap();
        let vp = Viewport::new(640., 480.);
        let controls = ControlMap::new();
        let mut html = String::from(
            "<style>body{margin:0} main{display:grid;grid-template-columns:repeat(8,80px);grid-auto-rows:70px} section{width:80px;height:70px} img{display:block;width:40px;height:auto}</style><main>",
        );
        for index in 0..96 {
            html.push_str(&format!(
                "<section><img id=i{index} src='/{index}.png'></section>"
            ));
        }
        html.push_str("</main>");
        for _ in 0..16 {
            let mut dom = Dom::parse_document(&html);
            let mut images: ImageSizes = (0..96)
                .map(|index| (format!("https://image-inputs.test/{index}.png"), (40, 20)))
                .collect();
            let revisions = (
                crate::font_system::page_font_epoch(),
                crate::img::svg_intrinsic_epoch(),
                crate::dom::svg_sprite_revision(),
                crate::img::document_svg_revision(),
            );
            measure_retained_layout(&dom, &base, vp, &[], &controls, &images);
            // The image map can change without any DOM mutation. Keep the
            // exact same formatting allocations and revisit only actual reads.
            images.insert("https://image-inputs.test/95.png".into(), (40, 60));
            let epoch = dom.epoch();
            dom.image_changed(dom.get_by_id("i95").unwrap());
            assert_eq!(dom.epoch(), epoch, "image completion is not a DOM mutation");
            let changed = measure_retained_layout(&dom, &base, vp, &[], &controls, &images);
            assert_eq!(changed.boxes[&dom.get_by_id("i95").unwrap()].height, 60.);
            assert_eq!(changed.boxes[&dom.get_by_id("i0").unwrap()].height, 20.);
            images.insert("https://image-inputs.test/unused.png".into(), (500, 600));
            let unrelated = measure_retained_layout(&dom, &base, vp, &[], &controls, &images);
            assert_eq!(unrelated.boxes, changed.boxes);
            let stable = revisions
                == (
                    crate::font_system::page_font_epoch(),
                    crate::img::svg_intrinsic_epoch(),
                    crate::dom::svg_sprite_revision(),
                    crate::img::document_svg_revision(),
                );
            assert_cold(&mut dom, &base, vp, &[], &controls, &images);
            if stable {
                assert_eq!(changed.work.tree_builds, 0, "{:?}", changed.work);
                assert!(changed.work.item_hits >= 95, "{:?}", changed.work);
                assert_eq!(unrelated.work.tree_builds, 0, "{:?}", unrelated.work);
                assert!(unrelated.work.item_hits > 0, "{:?}", unrelated.work);
                return;
            }
        }
        panic!("no resource-stable transaction for selective image work bounds");
    }

    #[test]
    fn resource_reads_cover_missing_generated_responsive_and_poster_images() {
        let base = Url::parse("https://image-inputs.test/").unwrap();
        let vp = Viewport::new(640., 480.);
        let controls = ControlMap::new();
        let mut dom = Dom::parse_document(
            r#"<style>
                body{margin:0} main{display:grid;grid-template-columns:auto 1fr}
                #generated::before{content:url('/generated.png')}
                #nested{display:flex} #nested>div{display:inline-grid}
                img{width:40px;height:auto}
            </style><main>
                <section id=generated>after generated image</section>
                <section id=nested><div><img src='/inline.png'></div><img style='display:block' src='/block.png'></section>
                <picture><source srcset='/selected.png 2x'><img src='/fallback.png'></picture>
                <video poster='/poster.png' src='/video.webm'></video>
                <div style='position:relative;height:40px'><img style='position:absolute;right:0' src='/positioned.png'></div>
            </main>"#,
        );
        let mut images = ImageSizes::new();
        for path in [
            "generated",
            "inline",
            "block",
            "selected",
            "fallback",
            "poster",
            "positioned",
        ] {
            let url = format!("https://image-inputs.test/{path}.png");
            for size in [Some((80, 40)), Some((40, 80)), None, Some((100, 30))] {
                measure_retained_layout(&dom, &base, vp, &[], &controls, &images);
                if let Some(size) = size {
                    images.insert(url.clone(), size);
                } else {
                    images.remove(&url);
                }
                assert_cold(&mut dom, &base, vp, &[], &controls, &images);
            }
        }
    }

    #[test]
    fn container_query_and_empty_selector_changes_match_cold_layout() {
        let html = r#"<style>
            main { display:flex; width:550px }
            #clock { flex:0 1 auto }
            #container { container-type:inline-size; flex:1; min-width:0 }
            #grid { display:grid; grid-template-columns:1fr 2fr; height:30px }
            @container (width > 300px) { #grid { font-size:30px; height:4em } }
            body:has(#clock:empty) #grid { padding:7px; color:red }
        </style><main><div id=clock>tick</div><section id=container><div id=grid><span>A</span><span>B</span></div></section></main>"#;
        let mut dom = Dom::parse_document(html);
        let base = Url::parse("https://example.com/").unwrap();
        let vp = Viewport::new(640., 480.);
        for text in [
            "",
            "a_long_unbreakable_clock_occupying_most_of_the_main",
            "x",
        ] {
            measure_retained_layout(&dom, &base, vp, &[], &ControlMap::new(), &ImageSizes::new());
            dom.set_text(dom.get_by_id("clock").unwrap(), text);
            assert_cold(
                &mut dom,
                &base,
                vp,
                &[],
                &ControlMap::new(),
                &ImageSizes::new(),
            );
        }
    }

    #[test]
    fn svg_metadata_font_and_activation_revisions_expire_layout() {
        let source = "https://metadata.example/layout-reuse.svg";
        let mut dom = Dom::parse_document(&format!(
            "<main style='display:flex'><section id=box><img src='{source}' style='width:40px;height:auto'></section></main>"
        ));
        let base = Url::parse("https://example.com/").unwrap();
        let vp = Viewport::new(640., 480.);
        let controls = ControlMap::new();
        let images = ImageSizes::from([(source.to_owned(), (300, 150))]);
        crate::img::record_svg_intrinsic_metadata(
            source,
            br#"<svg viewBox="0 0 300 150" xmlns="http://www.w3.org/2000/svg"/>"#,
        );
        measure_retained_layout(&dom, &base, vp, &[], &controls, &images);
        crate::img::record_svg_intrinsic_metadata(
            source,
            br#"<svg viewBox="0 0 300 100" xmlns="http://www.w3.org/2000/svg"/>"#,
        );
        assert_cold(&mut dom, &base, vp, &[], &controls, &images);
        measure_retained_layout(&dom, &base, vp, &[], &controls, &images);
        {
            let mut cache = dom.layout_cache.borrow_mut();
            assert!(!cache.entries.is_empty());
            cache.environment.as_mut().unwrap().font_epoch =
                crate::font_system::page_font_epoch().wrapping_sub(1);
            cache.prepare(
                &dom,
                &base,
                Vp { w: 640., h: 480. },
                &[],
                &controls,
                &images,
            );
            assert!(
                cache.entries.is_empty(),
                "font installation invalidates every retained shape"
            );
        }
        measure_retained_layout(&dom, &base, vp, &[], &controls, &images);
        dom.set_render_clickables([dom.get_by_id("box").unwrap()].into_iter().collect(), true);
        assert_cold(&mut dom, &base, vp, &[], &controls, &images);
        crate::img::record_svg_intrinsic_metadata(source, b"not svg");
    }

    #[test]
    fn shared_payload_totals_do_not_change_entry_accounting() {
        // Ancestor stores re-measure shared lines and out-of-flow boxes from
        // the pass memo. Every total must equal a fresh measurement, so cache
        // admission and eviction are unchanged by the memo.
        let dom = Dom::parse_document(
            r#"<style>
            main { display:flex; gap:4px; width:500px; position:relative }
            section { padding:3px } .abs { position:absolute; right:2px; top:3px; width:40px }
            </style><main><section><p>alpha beta gamma delta epsilon zeta eta theta</p>
            <div class=abs><p>positioned text inside a box</p></div></section>
            <section><span>more inline text</span><div class=abs>second</div></section></main>"#,
        );
        let base = Url::parse("https://example.com/").unwrap();
        let _inputs = crate::layout2::stable_global_layout_inputs();
        measure_retained_layout(
            &dom,
            &base,
            Viewport::new(640., 480.),
            &[],
            &ControlMap::new(),
            &ImageSizes::new(),
        );
        fn kinds(fragment: &Frag, lines: &mut usize, boxes: &mut usize) {
            match &fragment.kind {
                FragKind::Line(_) => *lines += 1,
                FragKind::Oof(b, _) => {
                    *boxes += 1;
                    // Memoized descendant totals sum to the full recursion.
                    assert_eq!(
                        SharedBytes::default().boxed(b),
                        super::super::tree_cache::box_bytes(b)
                    );
                }
                _ => {}
            }
            for child in &fragment.children {
                kinds(child, lines, boxes);
            }
        }
        let mut cache = dom.layout_cache.borrow_mut();
        let mut shared = SharedBytes::default();
        let (mut lines, mut boxes, mut items) = (0, 0, 0);
        for entry in cache.entries.values().flatten() {
            let Value::Item(item) = &entry.value else {
                continue;
            };
            items += 1;
            kinds(&item.fragment, &mut lines, &mut boxes);
            for _ in 0..2 {
                assert_eq!(
                    fragment_bytes(&item.fragment, &mut shared, usize::MAX),
                    fragment_bytes(&item.fragment, &mut SharedBytes::default(), usize::MAX)
                );
            }
        }
        assert!(
            items > 1 && lines > 0 && boxes > 0,
            "{items} {lines} {boxes}"
        );
        assert!(!shared.lines.is_empty() && !shared.boxes.is_empty());
        // Totals measured by the cache's own stores agree as well, and they
        // pin no payload: a dropped line leaves only a dead entry to prune.
        let mut cached = std::mem::take(&mut cache.shared_bytes);
        for entry in cache.entries.values().flatten() {
            if let Value::Item(item) = &entry.value {
                assert_eq!(
                    fragment_bytes(&item.fragment, &mut cached, usize::MAX),
                    fragment_bytes(&item.fragment, &mut SharedBytes::default(), usize::MAX)
                );
            }
        }
        fn first_line(fragment: &Frag) -> Option<&Arc<LineFrag>> {
            match &fragment.kind {
                FragKind::Line(line) => Some(line),
                _ => fragment.children.iter().find_map(first_line),
            }
        }
        let line = cache
            .entries
            .values()
            .flatten()
            .find_map(|entry| match &entry.value {
                Value::Item(item) => first_line(&item.fragment),
                _ => None,
            })
            .map(|line| Arc::new(LineFrag::clone(line)))
            .unwrap();
        cached.line(&line);
        drop(line);
        let live = cached.lines.len() - 1;
        cached.prune();
        assert_eq!(cached.lines.len(), live);
    }

    fn fixture_line() -> Arc<LineFrag> {
        let dom = Dom::parse_document("<p>Alpha <em>beta</em> gamma delta epsilon ζήτα café</p>");
        let base = Url::parse("https://example.test/").unwrap();
        let layout = measure_retained_layout(
            &dom,
            &base,
            Viewport::new(640., 480.),
            &[],
            &ControlMap::new(),
            &ImageSizes::new(),
        );
        fn text_line(fragment: &Frag) -> Option<&LineFrag> {
            match &fragment.kind {
                FragKind::Line(line) if !line.pieces.is_empty() => Some(line),
                _ => fragment.children.iter().find_map(text_line),
            }
        }
        let mut line = text_line(&layout.fragments.unwrap().root).unwrap().clone();
        let piece = &mut line.pieces[0];
        let context = Arc::new(crate::text::context::ContextShape::new(
            piece.item.text.clone(),
            &crate::text::TextStyle::default(),
        ));
        let length = context.text.len();
        piece.shaping = Some(crate::text::context::ContextSlice::new(context, 0..length));
        Arc::new(line)
    }

    fn as_line(line: &Arc<LineFrag>) -> Frag {
        let mut frag = Frag::empty();
        frag.kind = FragKind::Line(Arc::clone(line));
        frag
    }

    #[test]
    fn fragment_budget_keeps_exact_admissible_bytes_and_context_sharing() {
        let _inputs = crate::layout2::stable_global_layout_inputs();
        let first = fixture_line();
        let second = Arc::new(LineFrag::clone(&first));
        let mut root = Frag::empty();
        root.children = vec![as_line(&first), as_line(&second)];

        let mut shared = SharedBytes::default();
        let mut shaping = FxHashSet::default();
        let contexts: usize = first
            .pieces
            .iter()
            .chain(&first.atom_boxes)
            .map(|piece| piece.shaping_bytes(&mut shaping))
            .sum();
        assert!(contexts > 0 && first.laid.is_none() && second.laid.is_none());
        let expected = shared.line(&first)
            + shared.line(&second)
            + contexts
            + root.children.capacity() * size_of::<Frag>();
        assert!(expected < MAX_ENTRY_BYTES);
        assert_eq!(fragment_bytes(&root, &mut shared, expected), Some(expected));
        assert_eq!(
            fragment_bytes(&root, &mut SharedBytes::default(), MAX_ENTRY_BYTES),
            Some(expected)
        );
        assert_eq!(fragment_bytes(&root, &mut shared, expected - 1), None);
    }

    #[test]
    fn fragment_budget_preserves_visited_weak_memos_and_omits_the_tail() {
        let _inputs = crate::layout2::stable_global_layout_inputs();
        let first = fixture_line();
        let second = Arc::new(LineFrag::clone(&first));
        let mut wide = Frag::empty();
        wide.children = Vec::with_capacity(MAX_ENTRY_BYTES / size_of::<Frag>() + 1);
        wide.children.push(as_line(&second));
        let mut fragment = Frag::empty();
        fragment.children = vec![as_line(&first), wide];

        let mut shared = SharedBytes::default();
        assert_eq!(
            fragment_bytes(&fragment, &mut shared, MAX_ENTRY_BYTES),
            None
        );
        assert_eq!(shared.lines.len(), 1);
        assert!(shared.lines.contains_key(&(Arc::as_ptr(&first) as usize)));
        assert!(!shared.lines.contains_key(&(Arc::as_ptr(&second) as usize)));

        let tail = &fragment.children[1].children[0];
        assert_eq!(
            fragment_bytes(tail, &mut shared, MAX_ENTRY_BYTES),
            fragment_bytes(tail, &mut SharedBytes::default(), MAX_ENTRY_BYTES),
        );
        assert_eq!(shared.lines.len(), 2);
        assert!(shared.retained_bytes() <= MAX_BYTES);
        drop(fragment);
        drop(first);
        drop(second);
        shared.prune();
        assert!(shared.lines.is_empty());
    }

    #[test]
    fn fragment_budget_rejected_layout_matches_cold_geometry() {
        let _inputs = crate::layout2::stable_global_layout_inputs();
        let paragraphs =
            "<p>Alpha beta <b>gamma delta</b> epsilon ζήτα café. <em>One two three four.</em></p>"
                .repeat(1536);
        let mut dom = Dom::parse_document(&format!(
            "<main style='display:flex;width:640px'><section>{paragraphs}</section></main>"
        ));
        let base = Url::parse("https://example.test/").unwrap();
        let viewport = Viewport::new(640., 480.);
        let controls = ControlMap::new();
        let images = ImageSizes::new();
        let measure =
            |dom: &Dom| measure_retained_layout(dom, &base, viewport, &[], &controls, &images);
        let warm = measure(&dom);
        assert_eq!(
            fragment_bytes(
                &warm.fragments.as_ref().unwrap().root,
                &mut SharedBytes::default(),
                MAX_ENTRY_BYTES,
            ),
            None
        );
        let again = measure(&dom);
        assert_eq!(warm.boxes, again.boxes);
        assert!(dom.layout_cache.borrow().retained_bytes() <= MAX_BYTES);
        dom.force_cold_style_layout_for_test();
        let cold = measure(&dom);
        assert_eq!(warm.boxes, cold.boxes);
        assert_eq!(warm.tracks, cold.tracks);
        assert_eq!(warm.scrolling_areas, cold.scrolling_areas);
    }

    #[test]
    fn unused_large_layout_defers_a_copy_until_requested_again() {
        let dom = Dom::parse_document(HTML);
        let base = Url::parse("https://example.com/").unwrap();
        let vp = Vp { w: 640., h: 480. };
        let root = super::super::tree::build(&dom, &base, &ControlMap::new(), &[], vp).unwrap();
        let parent = InlineStyle::root();
        let mut cache = LayoutCache::default();
        cache.prepare(&dom, &base, vp, &[], &ControlMap::new(), &ImageSizes::new());
        let request = Request {
            started: cache.clock,
            node: &root,
            parent: &parent,
            constraint: Constraint::Item {
                width: 640.,
                basis: 640.,
                height: None,
                ratio: true,
                table_size: super::super::table::TableItemSize::Band,
            },
        };
        let mut fragment = Frag::empty();
        fragment.children = vec![Frag::empty(); LARGE_FRAGMENT_BYTES / size_of::<Frag>() + 1];
        let store = |cache: &mut LayoutCache, frag: &Frag| {
            cache.store_item(&request, frag, &[], &GridTrackMap::new(), None);
        };
        store(&mut cache, &fragment);
        assert!(cache.retains(root.node));
        for x in [1., 2., 3.] {
            cache.invalidate(root.node);
            fragment.x = x;
            store(&mut cache, &fragment);
            assert!(!cache.retains(root.node));
            assert!(cache.item(&request).is_none());
        }
        store(&mut cache, &fragment);
        assert_eq!(cache.item(&request).unwrap().fragment.x, 3.);
        cache.invalidate(root.node);
        fragment.x = 4.;
        store(&mut cache, &fragment);
        assert_eq!(cache.item(&request).unwrap().fragment.x, 4.);
        cache.clear();
        assert!(cache.unconsumed.is_empty());
    }

    #[test]
    fn costly_subtrees_survive_smaller_items_but_age_out() {
        let dom = Dom::parse_document(HTML);
        let base = Url::parse("https://example.com/").unwrap();
        let vp = Vp { w: 640., h: 480. };
        let mut root = super::super::tree::build(&dom, &base, &ControlMap::new(), &[], vp).unwrap();
        let parent = InlineStyle::root();
        let mut cache = LayoutCache::default();
        cache.prepare(&dom, &base, vp, &[], &ControlMap::new(), &ImageSizes::new());
        // Simulate nested measurements between the lookup and store.
        for (node, work) in [(1, LARGE_SUBTREE_WORK), (2, SUBTREE_WORK), (3, 1)] {
            root.node = node;
            let request = Request {
                started: cache.clock,
                node: &root,
                parent: &parent,
                constraint: Constraint::Intrinsic(true, None),
            };
            cache.clock += work - 1;
            cache.store_intrinsic(
                &request,
                &Intrinsic {
                    value: 10.,
                    inputs: None,
                },
            );
        }
        assert_eq!(cache.victim(), Some(3));
        cache.invalidate(3);
        assert_eq!(cache.victim(), Some(2));
        // A long run of hits on the smaller result lets the old one go.
        root.node = 2;
        let request = Request {
            started: cache.clock,
            node: &root,
            parent: &parent,
            constraint: Constraint::Intrinsic(true, None),
        };
        for _ in 0..32 {
            assert!(cache.intrinsic(&request).is_some());
        }
        assert_eq!(cache.victim(), Some(1));
        cache.invalidate(1);
        assert_eq!(cache.victim(), Some(2));
        cache.clear();
        assert_eq!(cache.victim(), None);
    }

    #[test]
    fn layout_cache_is_bounded_across_constraint_churn() {
        fn check_inventory(cache: &LayoutCache) {
            assert_eq!(
                cache.entry_storage_bytes,
                cache
                    .entries
                    .values()
                    .map(|entries| entries.capacity() * size_of::<Entry>())
                    .sum::<usize>()
            );
            assert_eq!(
                cache.environment_bytes,
                cache.environment.as_ref().map_or(0, Environment::bytes)
            );
            assert_eq!(
                cache.count,
                cache.entries.values().map(Vec::len).sum::<usize>()
            );
            assert_eq!(
                cache.bytes,
                cache
                    .entries
                    .values()
                    .flatten()
                    .map(|entry| entry.bytes)
                    .sum::<usize>()
            );
        }
        let dom = Dom::parse_document(HTML);
        let base = Url::parse("https://example.com/").unwrap();
        let vp = Vp { w: 640., h: 480. };
        let mut root = super::super::tree::build(&dom, &base, &ControlMap::new(), &[], vp).unwrap();
        let parent = InlineStyle::root();
        let mut cache = LayoutCache::default();
        cache.prepare(&dom, &base, vp, &[], &ControlMap::new(), &ImageSizes::new());
        for width in 0..5000 {
            let request = Request {
                started: cache.clock,
                node: &root,
                parent: &parent,
                constraint: Constraint::Item {
                    width: width as f32,
                    basis: 640.,
                    height: None,
                    ratio: true,
                    table_size: super::super::table::TableItemSize::Band,
                },
            };
            cache.store_intrinsic(
                &request,
                &Intrinsic {
                    value: width as f32,
                    inputs: None,
                },
            );
            assert!(cache.count <= MAX_VARIANTS);
            assert!(cache.retained_bytes() <= MAX_BYTES);
            check_inventory(&cache);
        }
        cache.invalidate(root.node);
        assert_eq!(cache.count, 0);
        assert_eq!(cache.bytes, 0);
        check_inventory(&cache);
        let mut large_parent = parent;
        large_parent.font_family = "x".repeat(20_000);
        for node in 0..MAX_ENTRIES {
            root.node = node;
            let request = Request {
                started: cache.clock,
                node: &root,
                parent: &large_parent,
                constraint: Constraint::Intrinsic(true, None),
            };
            cache.store_intrinsic(
                &request,
                &Intrinsic {
                    value: 10.,
                    inputs: None,
                },
            );
            assert!(cache.count <= MAX_ENTRIES);
            assert!(cache.retained_bytes() <= MAX_BYTES);
            if node % 100 == 0 {
                check_inventory(&cache);
            }
        }
        assert!(
            cache.count < MAX_ENTRIES,
            "byte budget must evict before the entry limit"
        );
        cache.clear();
        assert_eq!(cache.count, 0);
        assert_eq!(cache.bytes, 0);
        check_inventory(&cache);
    }
}
