//! HTML #the-select-element, #the-option-element and #the-selectedcontent-element
//! (WHATWG snapshot c4aab9ee). Selectedness belongs to the option. Tree surgery
//! updates it even when there are no JS wrappers. Insertion, removal and moving
//! steps cannot run script or replace children, so the page drains the affected
//! selects at the corresponding DOM boundary.
//!
//! For recursive option clones, follow the clarified algorithms in
//! https://html.spec.whatwg.org/multipage/form-elements.html#the-selectedcontent-element
//! and DOM #concept-node-clone (checked 2026-12-15, WHATWG HTML issue
//! 13038). A copy is not an option of the select. A multiple select clones
//! all of its options once and updates their selectedness in place.

use super::{Dom, HTML_NAMESPACE, NodeId};
use rustc_hash::FxHashMap;

#[derive(Clone, Copy, PartialEq, Eq)]
pub(super) enum Change {
    Insert,
    Remove,
    Move(NodeId),
}

#[derive(Clone, Copy, Default)]
struct Content {
    select: Option<NodeId>,
    disabled: bool,
}

/// CSS Position 4 #top-styling and CSS Overflow 3 #scrolling. Only a
/// showing, author-styled dropdown needs this state. Its scroll offset is
/// independent of the select element's CSSOM scroll position.
#[derive(Clone, Default)]
pub(super) struct Popover {
    pub(super) select: NodeId,
    pub(super) order: usize,
    pub(super) offset: crate::core::CssPoint,
    pub(super) shift: crate::core::CssPoint,
}

#[derive(Clone, Default)]
pub(super) struct State {
    // #option-cached-nearest-ancestor-select. An absent entry means null.
    owners: FxHashMap<NodeId, NodeId>,
    // Result of the last selectedness setting algorithm on a single select.
    // A parser appending options can normally update this in constant time.
    // Missing when a direct edit has invalidated the result.
    single: FxHashMap<NodeId, Option<NodeId>>,
    contents: FxHashMap<NodeId, Content>,
    counts: FxHashMap<NodeId, usize>,
    sources: FxHashMap<NodeId, NodeId>,
    changes: Vec<(NodeId, bool)>,
    // HTML #the-select-element-2: a menu's *popover*, never its
    // originating select, appears in the top layer. There is at most
    // one per document. Remember its position among real elements
    // without exposing synthetic nodes to DOM or script.
    pub(super) popovers: Vec<Popover>,
}

impl State {
    pub(super) fn is_empty(&self) -> bool {
        self.owners.is_empty() && self.contents.is_empty()
    }

    pub(super) fn forget_selection(&mut self, option: NodeId) {
        if let Some(select) = self.owners.get(&option) {
            self.single.remove(select);
        }
    }

    fn unregister(&mut self, id: NodeId) -> Content {
        let old = self.contents.remove(&id).unwrap_or_default();
        if let Some(select) = old.select
            && let Some(count) = self.counts.get_mut(&select)
        {
            *count -= 1;
            if *count == 0 {
                self.counts.remove(&select);
            }
        }
        old
    }

    fn register(&mut self, id: NodeId, content: Content) {
        if let Some(select) = content.select {
            *self.counts.entry(select).or_default() += 1;
        }
        self.contents.insert(id, content);
    }

    pub(super) fn source(&self, id: NodeId) -> Option<NodeId> {
        self.sources.get(&id).copied()
    }

    pub(super) fn remove(&mut self, id: NodeId) {
        self.popovers.retain(|popup| popup.select != id);
        self.sources.remove(&id);
        self.forget_selection(id);
        self.owners.remove(&id);
        self.single.remove(&id);
        self.unregister(id);
        self.counts.remove(&id);
        self.changes.retain(|(select, _)| *select != id);
    }

    pub(super) fn retain(&mut self, valid: &impl Fn(NodeId) -> bool) {
        self.popovers.retain(|popup| valid(popup.select));
        self.owners
            .retain(|id, select| valid(*id) && valid(*select));
        self.single
            .retain(|id, selected| valid(*id) && selected.is_none_or(valid));
        self.contents
            .retain(|id, c| valid(*id) && c.select.is_none_or(valid));
        self.sources
            .retain(|id, source| valid(*id) && valid(*source));
        self.counts.clear();
        for select in self.contents.values().filter_map(|c| c.select) {
            *self.counts.entry(select).or_default() += 1;
        }
        self.changes.retain(|(select, _)| valid(*select));
    }

    pub(super) fn move_node(&mut self, id: NodeId, into: &mut Self) {
        self.popovers.retain(|popup| popup.select != id);
        if let Some(source) = self.sources.remove(&id) {
            into.sources.insert(id, source);
        }
        if let Some(select) = self.owners.remove(&id) {
            into.owners.insert(id, select);
        }
        if let Some(selected) = self.single.remove(&id) {
            into.single.insert(id, selected);
        }
        if self.contents.contains_key(&id) {
            into.register(id, self.unregister(id));
        }
        self.changes.retain(|(select, _)| *select != id);
    }

    pub(super) fn retained_bytes(&self) -> usize {
        (self.owners.capacity() + self.sources.capacity()) * size_of::<(NodeId, NodeId)>()
            + self.single.capacity() * size_of::<(NodeId, Option<NodeId>)>()
            + self.contents.capacity() * size_of::<(NodeId, Content)>()
            + self.counts.capacity() * size_of::<(NodeId, usize)>()
            + self.changes.capacity() * size_of::<(NodeId, bool)>()
            + self.popovers.capacity() * size_of::<Popover>()
    }
}

impl Dom {
    // #selectedness-setting-algorithm. Also used on reset and after the
    // size, multiple, selected or disabled attributes change.
    pub(crate) fn reset_selectedness(&mut self, select: NodeId) -> bool {
        if self.get_attribute_ns(select, None, "multiple").is_some() {
            self.selects.single.remove(&select);
            return false;
        }
        let mut changed = false;
        let mut first_enabled = None;
        let mut selected = None;
        for option in self.select_options(select) {
            if self.option_selectedness(option)
                && let Some(other) = selected.replace(option)
            {
                self.set_option_selectedness(other, Some(false), None);
                changed = true;
            }
            if first_enabled.is_none() && !self.option_is_disabled(option) {
                first_enabled = Some(option);
            }
        }
        if selected.is_none()
            && self.select_size(select) == 1
            && let Some(first) = first_enabled
        {
            self.set_option_selectedness(first, Some(true), None);
            selected = Some(first);
            changed = true;
        }
        self.selects.single.insert(select, selected);
        changed
    }

    /// HTML #dom-select-value. Reuse the result of the selectedness
    /// setting algorithm whenever it is known. A direct state edit can
    /// invalidate that result. Multiple selects always use tree order.
    pub(crate) fn first_selected_option(&self, select: NodeId) -> Option<NodeId> {
        if let Some(selected) = self.selects.single.get(&select) {
            return *selected;
        }
        self.live_options(select)
            .iter()
            .copied()
            .find(|&option| self.option_selectedness(option))
    }

    /// HTML #set-the-selected-index and #dom-select-value. The chosen
    /// option is dirty even if it was already selected. Other options
    /// retain their dirty flags. No script runs within these steps.
    pub(crate) fn set_select_choice(&mut self, select: NodeId, picked: Option<NodeId>) {
        let single = self.get_attribute_ns(select, None, "multiple").is_none();
        if single && let Some(old) = self.selects.single.get(&select).copied() {
            if let Some(old) = old
                && Some(old) != picked
            {
                self.set_option_selectedness(old, Some(false), None);
            }
        } else {
            for &option in &*self.live_options(select) {
                if Some(option) != picked && self.option_selectedness(option) {
                    self.set_option_selectedness(option, Some(false), None);
                }
            }
        }
        if let Some(option) = picked {
            self.set_option_selectedness(option, Some(true), Some(true));
        }
        if single {
            if let Some(option) = picked {
                self.selects.single.insert(select, Some(option));
            } else {
                // #set-the-selected-index and #dom-select-value can leave
                // an enabled option unselected. This is not a cached result
                // of #selectedness-setting-algorithm. On the next insertion
                // or removal, reconsider all options in tree order.
                self.selects.single.remove(&select);
            }
        }
    }

    /// HTML #dom-option-selected and #concept-select-pick. Preserve
    /// the previous exclusive choice across the option state write.
    pub(crate) fn set_live_option(&mut self, option: NodeId, selected: bool) -> bool {
        let before = self.option_selectedness(option);
        if selected
            && let Some(select) = self.option_nearest_select(option)
            && self.get_attribute_ns(select, None, "multiple").is_none()
        {
            self.set_select_choice(select, Some(option));
        } else {
            self.set_option_selectedness(option, Some(selected), Some(true));
        }
        selected != before
    }

    pub(crate) fn reset_after_option_edit(&mut self, select: NodeId) -> bool {
        // In a single select with a known choice neither a second
        // selected option nor the empty-selection fallback is possible.
        !matches!(self.selects.single.get(&select), Some(Some(_)))
            && self.reset_selectedness(select)
    }

    /// A newly selected option wins even when it precedes the old
    /// selection in tree order (#the-select-element, snapshot line 57906).
    pub(crate) fn select_exclusively(&mut self, select: NodeId, option: NodeId) {
        if self.get_attribute_ns(select, None, "multiple").is_some() {
            return;
        }
        if let Some(known) = self.selects.single.get(&select).copied() {
            if let Some(other) = known
                && other != option
            {
                self.set_option_selectedness(other, Some(false), None);
            }
        } else {
            for other in self.select_options(select) {
                if other != option && self.option_selectedness(other) {
                    self.set_option_selectedness(other, Some(false), None);
                }
            }
        }
        self.selects.single.insert(select, Some(option));
    }

    fn option_entered_select(&mut self, select: NodeId, option: NodeId) -> bool {
        if self.option_selectedness(option) {
            self.select_exclusively(select, option);
            return true;
        }
        if self.get_attribute_ns(select, None, "multiple").is_some() {
            return false;
        }
        match self.selects.single.get(&select) {
            Some(Some(_)) => false,
            Some(None) if self.select_size(select) == 1 && !self.option_is_disabled(option) => {
                self.set_option_selectedness(option, Some(true), None);
                self.selects.single.insert(select, Some(option));
                true
            }
            Some(None) => false,
            None => self.reset_selectedness(select),
        }
    }

    fn note_selection(&mut self, select: NodeId, synchronous: bool) {
        if self.selects.counts.contains_key(&select)
            && self.selects.changes.last() != Some(&(select, synchronous))
        {
            self.selects.changes.push((select, synchronous));
        }
    }

    pub(crate) fn take_select_changes(&mut self) -> Vec<(NodeId, bool)> {
        std::mem::take(&mut self.selects.changes)
    }

    pub(crate) fn has_select_changes(&self) -> bool {
        !self.selects.changes.is_empty()
    }

    pub(crate) fn has_selected_content(&self, select: NodeId) -> bool {
        self.selects.counts.contains_key(&select)
    }

    pub(crate) fn selected_content_owner(&self, node: NodeId) -> Option<NodeId> {
        if let Some(content) = self.selects.contents.get(&node) {
            content.select
        } else {
            self.selects.owners.get(&node).copied()
        }
    }

    pub(crate) fn selected_content_targets(&self, select: NodeId) -> Vec<NodeId> {
        if !self.has_selected_content(select) {
            return Vec::new();
        }
        self.descendants(select)
            .filter(|id| {
                self.selects
                    .contents
                    .get(id)
                    .is_some_and(|c| !c.disabled && c.select == Some(select))
            })
            .collect()
    }

    fn selected_content_ancestry(&self, node: NodeId) -> Content {
        let mut content = Content::default();
        let mut parent = self.node(node).parent;
        while let Some(ancestor) = parent {
            if self.is_html_element(ancestor) {
                match self.tag_name(ancestor) {
                    Some("select") if content.select.is_none() => content.select = Some(ancestor),
                    Some("select" | "option" | "selectedcontent") => {
                        content.disabled = true;
                        break;
                    }
                    _ => {}
                }
            }
            parent = self.node(ancestor).parent;
        }
        content
    }

    pub(super) fn select_tree_changed(&mut self, root: NodeId, change: Change) {
        if change == Change::Remove && self.selects.is_empty() {
            return;
        }
        if self.nodes[root].first_child.is_none() && self.shadow_root(root).is_none() {
            self.select_element_changed(root, change);
            return;
        }
        self.visit_select_controls(root, change);
    }

    fn visit_select_controls(&mut self, root: NodeId, change: Change) {
        let mut controls = Vec::new();
        self.visit_shadow_including_subtree(root, |node| {
            if matches!(self.tag_name(node), Some("option" | "selectedcontent")) {
                // A whole wrapper enters as one subtree. An earlier
                // selected sibling can clear this one's state before its
                // own insertion step. Snapshot which choices arrived set.
                let selected =
                    self.tag_name(node) == Some("option") && self.option_selectedness(node);
                controls.push((node, selected));
            }
            true
        });
        for (node, selected) in controls {
            if selected && !self.option_selectedness(node) {
                self.set_option_selectedness(node, Some(true), None);
            }
            self.select_element_changed(node, change);
        }
    }

    fn select_element_changed(&mut self, node: NodeId, change: Change) {
        match self.tag_name(node) {
            Some("selectedcontent") if self.is_html_element(node) => {
                let previous = self.selects.unregister(node);
                let current = self.selected_content_ancestry(node);
                self.selects.register(node, current);
                if let Some(select) = current.select
                    && !current.disabled
                    && match change {
                        Change::Insert => self.is_dom_connected(node),
                        Change::Move(_) => previous.disabled || previous.select != current.select,
                        Change::Remove => false,
                    }
                {
                    self.note_selection(select, false);
                }
            }
            Some("option") if self.is_html_element(node) => {
                let old = self.selects.owners.get(&node).copied();
                let new = self.option_nearest_select(node);
                if old == new {
                    if let Change::Move(old_parent) = change
                        && let Some(select) = new
                        && self.get_attribute_ns(select, None, "multiple").is_some()
                        && self.is_host_including_inclusive_ancestor(select, old_parent)
                    {
                        self.note_selection(select, false);
                    }
                    return;
                }
                self.selects.owners.remove(&node);
                let notify = change != Change::Insert || self.is_dom_connected(node);
                if let Some(old_select) = old {
                    let changed = match self.selects.single.get(&old_select) {
                        Some(cached) if *cached != Some(node) => false,
                        _ => self.reset_selectedness(old_select),
                    };
                    if notify
                        && (changed
                            || self.option_selectedness(node)
                            || self
                                .get_attribute_ns(old_select, None, "multiple")
                                .is_some())
                    {
                        self.note_selection(old_select, false);
                    }
                }
                if let Some(new_select) = new {
                    self.selects.owners.insert(node, new_select);
                    if (self.option_entered_select(new_select, node)
                        || self
                            .get_attribute_ns(new_select, None, "multiple")
                            .is_some())
                        && notify
                    {
                        self.note_selection(new_select, false);
                    }
                }
            }
            _ => {}
        }
    }

    // For an untouched option the selectedness can still be represented by
    // its selected attribute. Capture that value before changing the attribute.
    pub(super) fn select_before_attribute(&self, id: NodeId, name: &str) -> Option<(bool, bool)> {
        if !matches!(name, "selected" | "disabled" | "multiple" | "size") {
            return None;
        }
        if !self.is_html_element(id)
            || !matches!(
                (self.tag_name(id), name),
                (Some("select"), "size" | "multiple")
                    | (Some("option"), "selected" | "disabled")
                    | (Some("optgroup"), "disabled")
            )
        {
            return None;
        }
        Some((
            self.get_attribute_ns(id, None, name).is_some(),
            name == "selected" && self.option_selectedness(id),
        ))
    }

    pub(super) fn select_after_attribute(
        &mut self,
        id: NodeId,
        name: &str,
        (present, was_selected): (bool, bool),
    ) {
        let now = self.get_attribute_ns(id, None, name).is_some();
        if matches!(name, "size" | "multiple")
            && self.style_view().picker_open(id)
            && (self.attr(id, "multiple").is_some() || self.select_size(id) != 1)
        {
            self.set_picker_open(id, false);
        }
        if name != "size" && present == now {
            return;
        }
        let select = if self.tag_name(id) == Some("select") {
            Some(id)
        } else {
            self.option_nearest_select(id)
        };
        let mut changed = false;
        if name == "selected" && !self.option_dirtiness(id) && now != was_selected {
            self.set_option_selectedness(id, Some(now), None);
            if now && let Some(select) = select {
                self.select_exclusively(select, id);
            }
            changed = true;
        }
        let Some(select) = select else { return };
        if name == "multiple" {
            // On leaving multiple mode keep the *first* selected option.
            if !now {
                let mut selected = false;
                for option in self.select_options(select) {
                    if self.option_selectedness(option) {
                        if selected {
                            self.set_option_selectedness(option, Some(false), None);
                        }
                        selected = true;
                    }
                }
            }
            changed = true;
        }
        if self.reset_selectedness(select) || changed {
            self.note_selection(select, true);
        }
    }

    fn excluded_from_selected_content(&self, node: NodeId) -> bool {
        matches!(
            (self.namespace_uri(node), self.tag_name(node)),
            (
                Some(HTML_NAMESPACE),
                Some("script" | "iframe" | "frame" | "embed" | "object")
            ) | (Some("http://www.w3.org/2000/svg"), Some("script"))
        )
    }

    fn clone_option_children(&mut self, option: NodeId, target: NodeId) {
        let children = self.children(option);
        for child in children {
            if self.excluded_from_selected_content(child) {
                continue;
            }
            let child = self.clone_node(
                child,
                true,
                None,
                super::custom_registry::CeRegistry::Null,
                Some(Self::excluded_from_selected_content),
            );
            self.append_fresh(target, child);
        }
    }

    pub(crate) fn clone_selected_children(&mut self, select: NodeId) -> NodeId {
        let fragment = self.create_fragment();
        self.nodes[fragment].owner_document = self.nodes[select].owner_document;
        let options = self.select_options(select);
        if self.get_attribute_ns(select, None, "multiple").is_some() {
            for option in options {
                let copy = self.clone_subtree(option, false);
                self.selects.sources.insert(copy, option);
                let selected = self.option_selectedness(option);
                self.set_option_selectedness(copy, Some(selected), None);
                self.clone_option_children(option, copy);
                self.append_fresh(fragment, copy);
            }
        } else if let Some(selected) = options.into_iter().find(|&id| self.option_selectedness(id))
        {
            self.clone_option_children(selected, fragment);
        }
        self.settle_parsed_slot_assignments(true);
        fragment
    }

    pub(crate) fn refresh_cloned_options(&mut self, select: NodeId) {
        for target in self.selected_content_targets(select) {
            let mut node = self.node(target).first_child;
            while let Some(copy) = node {
                if let Some(source) = self.selects.source(copy).filter(|&id| self.is_valid(id)) {
                    let selected = self.option_selectedness(source);
                    if selected != self.option_selectedness(copy) {
                        self.set_option_selectedness(copy, Some(selected), None);
                    }
                }
                node = self.node(copy).next_sibling;
            }
        }
    }

    /// Inert/static document parsers have no page actor. Settle the final
    /// selections after the tree builder closes the last option.
    pub(super) fn settle_parsed_selections(&mut self) {
        if !self.has_select_changes() {
            return;
        }
        let mut seen = rustc_hash::FxHashSet::default();
        for (select, _) in self.take_select_changes() {
            if !seen.insert(select) {
                continue;
            }
            let targets = self.selected_content_targets(select);
            if targets.is_empty() {
                continue;
            }
            for target in targets {
                let mut nodes = Vec::new();
                let fragment = self.clone_selected_children(select);
                while let Some(child) = self.node(fragment).first_child {
                    self.detach(child);
                    nodes.push(child);
                }
                self.replace_all_children(target, nodes);
            }
        }
        self.selects.changes.clear();
    }
}

/// HTML #strip-and-collapse-ascii-whitespace.
fn strip_and_collapse_ascii_whitespace(text: &str) -> String {
    text.split(['\t', '\n', '\x0c', '\r', ' '])
        .filter(|word| !word.is_empty())
        .collect::<Vec<_>>()
        .join(" ")
}

/// HTML #get-html-aware-text-content. The label includes image alt text,
/// while the value and label both skip script subtrees.
fn select_option_text(dom: &Dom, option: NodeId) -> (String, String) {
    use crate::dom::NodeData;

    const HTML: &str = "http://www.w3.org/1999/xhtml";
    const SVG: &str = "http://www.w3.org/2000/svg";
    let mut value = String::new();
    let mut label: Option<String> = None;
    let mut descendants = dom.descendants(option);
    while let Some(node) = descendants.next_skipping_children(|node| {
        matches!(
            (dom.tag_name(node), dom.namespace_uri(node)),
            (Some("img"), Some(HTML)) | (Some("script"), Some(HTML | SVG))
        )
    }) {
        match &dom.node(node).data {
            NodeData::Text(text) | NodeData::CData(text) => {
                value.push_str(text);
                if let Some(label) = &mut label {
                    label.push_str(text);
                }
            }
            NodeData::Element { name, .. } if &*name.local == "img" && &*name.ns == HTML => {
                if let Some(alt) = dom.get_attribute_ns(node, None, "alt") {
                    label.get_or_insert_with(|| value.clone()).push_str(alt);
                }
            }
            _ => {}
        }
    }
    let value = strip_and_collapse_ascii_whitespace(&value);
    let label = label.map_or_else(
        || value.clone(),
        |label| strip_and_collapse_ascii_whitespace(&label),
    );
    (label, value)
}

impl Dom {
    pub(crate) fn option_label_value(&self, option: NodeId) -> (String, String) {
        let label = self
            .get_attribute_ns(option, None, "label")
            .filter(|l| !l.is_empty());
        let value = self.get_attribute_ns(option, None, "value");
        if let (Some(label), Some(value)) = (label, value) {
            return (label.into(), value.into());
        }
        let (text_label, text_value) = select_option_text(self, option);
        (
            label.map_or(text_label, str::to_owned),
            value.map_or(text_value, str::to_owned),
        )
    }

    pub(crate) fn option_text(&self, option: NodeId, field: &str) -> String {
        if field != "text"
            && let Some(value) = self.get_attribute_ns(option, None, field)
        {
            return value.to_owned();
        }
        select_option_text(self, option).1
    }

    /// HTML #concept-optgroup-label, shared by the popup and HTML-AAM.
    pub(crate) fn optgroup_label(&self, group: NodeId) -> String {
        if let Some(legend) = self
            .child_iter(group)
            .find(|&id| self.tag_name(id).is_some())
            .filter(|&id| self.tag_name(id) == Some("legend") && self.is_html_element(id))
        {
            return select_option_text(self, legend).0;
        }
        self.get_attribute_ns(group, None, "label")
            .unwrap_or("")
            .to_owned()
    }

    pub(crate) fn select_expanded(&self, select: NodeId) -> bool {
        self.style_view().matches_open(select, "select")
    }

    pub(crate) fn option_group_label(&self, option: NodeId, select: NodeId) -> Option<String> {
        let mut parent = self.node(option).parent;
        while let Some(node) = parent {
            if node == select {
                break;
            }
            if self.tag_name(node) == Some("optgroup") && self.is_html_element(node) {
                return Some(self.optgroup_label(node));
            }
            parent = self.node(node).parent;
        }
        None
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn selected_content_in_static_html_is_a_filtered_copy_of_children() {
        let dom = Dom::parse_document(
            "<select id=s><button><selectedcontent id=c>placeholder</selectedcontent></button>\
             <option>before</option><option selected label='not copied'><b>choice</b><!--comment-->\
             <script></script><svg><script/></svg><iframe></iframe><embed><object>x</object></option></select>",
        );
        let s = dom.get_by_id("s").unwrap();
        let c = dom.get_by_id("c").unwrap();
        let options = dom.select_options(s);
        assert_eq!(options.len(), 2);
        assert!(!dom.option_selectedness(options[0]));
        assert!(dom.option_selectedness(options[1]));
        assert_eq!(dom.inner_html(c), "<b>choice</b><!--comment--><svg></svg>");
        assert_ne!(dom.node(c).first_child, dom.node(options[1]).first_child);
        assert!(!dom.has_select_changes());
    }

    #[test]
    fn selected_content_keeps_first_selection_after_leaving_multiple_mode() {
        let mut dom = Dom::parse_document(
            "<select id=s multiple><button><selectedcontent>old</selectedcontent></button><option selected>A<option selected>B</select>",
        );
        let s = dom.get_by_id("s").unwrap();
        let options = dom.select_options(s);
        assert!(options.iter().all(|&o| dom.option_selectedness(o)));
        dom.remove_attr(s, "multiple");
        assert!(dom.option_selectedness(options[0]));
        assert!(!dom.option_selectedness(options[1]));
        assert_eq!(dom.take_select_changes(), [(s, true)]);
        let option = dom.create_element("option");
        dom.set_attr(option, "selected", "");
        dom.insert_before(s, option, Some(options[0]));
        assert!(dom.option_selectedness(option));
        assert!(options.iter().all(|&o| !dom.option_selectedness(o)));
        assert_eq!(dom.take_select_changes(), [(s, false)]);
        dom.detach(option);
        assert!(dom.option_selectedness(options[0]));
        assert!(dom.option_selectedness(option));
        assert_eq!(dom.take_select_changes(), [(s, false)]);
    }
}
