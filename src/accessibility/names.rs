//! AccName 1.2 #computation-steps and HTML-AAM #accname-computation
//! (w3c/aria 90cf7d99e51d). Relations use DOM tree scopes; name-from-content
//! follows rendered children, including assigned nodes. Plain text is walked
//! iteratively, separately from the bounded set of active label references.

use super::{ControlMap, Dom, Field, FieldKind, Form, NodeId, Role};
use crate::dom::{NodeData, PseudoEl, display_text};
use std::collections::{HashMap, HashSet};

pub(super) struct Names<'a> {
    dom: &'a Dom,
    forms: &'a [Form],
    controls: &'a ControlMap,
    ids: HashMap<NodeId, HashMap<&'a str, NodeId>>,
    labels: HashMap<NodeId, Vec<NodeId>>,
}

#[derive(Clone, Copy, PartialEq)]
enum Source {
    Aria,
    Label,
    Value,
    Contents,
    Caption,
    Title,
    Other,
}
type Name = (String, Source);

pub(super) fn flat(value: &str) -> String {
    let mut out = String::with_capacity(value.len());
    for word in value.split_ascii_whitespace() {
        if !out.is_empty() {
            out.push(' ');
        }
        out.push_str(word);
    }
    display_text(&out).into_owned()
}

impl<'a> Names<'a> {
    pub(super) fn new(dom: &'a Dom, forms: &'a [Form], controls: &'a ControlMap) -> Self {
        let mut names = Self {
            dom,
            forms,
            controls,
            ids: HashMap::new(),
            labels: HashMap::new(),
        };
        let mut labels = Vec::new();
        // Shadow trees and nested Documents each have their own ID space.
        // Include elements without boxes: an explicitly referenced label
        // may be display:none, or in an unassigned light subtree.
        for &node in dom.composed_document_order().iter() {
            if let Some(id) = dom.attr(node, "id").filter(|id| !id.is_empty()) {
                names
                    .ids
                    .entry(dom.tree_scope(node))
                    .or_default()
                    .entry(id)
                    .or_insert(node);
            }
            if dom.tag_name(node) == Some("label") && dom.is_html_element(node) {
                labels.push(node);
            }
        }
        for label in labels {
            if let Some(control) =
                dom.labeled_control_with(label, |scope, id| names.ids.get(&scope)?.get(id).copied())
            {
                names.labels.entry(control).or_default().push(label);
            }
        }
        names
    }

    pub(super) fn reference(&self, node: NodeId, id: &str) -> Option<NodeId> {
        self.ids.get(&self.dom.tree_scope(node))?.get(id).copied()
    }

    pub(super) fn field(&self, id: NodeId) -> Option<&'a Field> {
        let &(form, field) = self.controls.get(&id)?;
        self.forms.get(form)?.fields.get(field)
    }

    pub(super) fn alternatives(&self, node: NodeId, role: Role) -> (String, Option<Box<str>>) {
        let mut walk = Walk {
            names: self,
            subject: node,
            active: Vec::new(),
        };
        let (name, source) = if role.prohibits_name() {
            (String::new(), Source::Other)
        } else {
            walk.name(node, role)
        };
        let description = walk.description(node, source);
        (
            name,
            description
                .filter(|s| !s.is_empty())
                .map(String::into_boxed_str),
        )
    }

    pub(super) fn aria_excluded(&self, node: NodeId) -> bool {
        let mut current = Some(node);
        while let Some(id) = current {
            if super::aria_bool(self.dom, id, "aria-hidden") == Some(true) {
                return true;
            }
            current = self.dom.parent_flat(id);
        }
        false
    }

    fn hidden_reference(&self, node: NodeId) -> bool {
        let dom = self.dom;
        if dom.is_inert(node) || dom.visibility_hidden(node) || dom.inside_hidden_contents(node) {
            return true;
        }
        let mut next = Some(node);
        while let Some(id) = next {
            if dom.tag_name(id).is_some()
                && (dom.is_hidden(id) || super::aria_bool(dom, id, "aria-hidden") == Some(true))
            {
                return true;
            }
            next = dom.parent_flat(id);
        }
        false
    }

    fn selected(&self, node: NodeId) -> String {
        let dom = self.dom;
        dom.select_options(node)
            .into_iter()
            .filter(|&id| dom.option_selectedness(id))
            .map(|id| dom.option_label_value(id).0)
            .collect::<Vec<_>>()
            .join(" ")
    }
}

struct Walk<'a, 'b> {
    names: &'b Names<'a>,
    subject: NodeId,
    active: Vec<NodeId>,
}

impl Walk<'_, '_> {
    fn attr(&self, node: NodeId, key: &str) -> Option<String> {
        self.names
            .dom
            .attr(node, key)
            .map(flat)
            .filter(|s| !s.is_empty())
    }

    fn references(&mut self, node: NodeId, key: &str) -> Option<String> {
        let ids = self.names.dom.attr(node, key)?;
        let mut seen = HashSet::new();
        let mut result = String::new();
        for id in ids.split_ascii_whitespace() {
            let Some(target) = self.names.reference(node, id) else {
                continue;
            };
            if !seen.insert(target) {
                continue;
            }
            let text = self.label(target, true);
            if !text.is_empty() {
                if !result.is_empty() {
                    result.push(' ');
                }
                result.push_str(&text);
            }
        }
        (!seen.is_empty()).then_some(result)
    }

    // An embedded control contributes its current value, but a control
    // wrapped by its own label does not name itself with user input.
    fn embedded(&self, node: NodeId) -> Option<String> {
        if node == self.subject {
            return None;
        }
        let dom = self.names.dom;
        match dom.tag_name(node)? {
            "select" => return Some(self.names.selected(node)),
            "textarea" => {
                return Some(
                    self.names
                        .field(node)
                        .map_or_else(|| dom.child_text_content(node), |f| f.value.clone()),
                );
            }
            "input" => match dom.input_type(node).as_str() {
                "password" => return Some(String::new()),
                "range" | "number" => {
                    return Some(
                        self.range_value(node)
                            .unwrap_or_else(|| dom.input_value(node)),
                    );
                }
                "text" | "search" | "url" | "tel" | "email" => return Some(dom.input_value(node)),
                _ => {}
            },
            _ => {}
        }
        match super::explicit_role(dom, node) {
            Some(Role::TextInput | Role::Textarea | Role::SearchInput) => {
                Some(dom.text_content(node))
            }
            Some(Role::SpinButton | Role::Slider | Role::Meter | Role::ProgressBar) => {
                self.range_value(node)
            }
            Some(Role::ListBox | Role::Select) => Some(
                dom.flat_descendants(node)
                    .into_iter()
                    .filter(|&n| super::aria_bool(dom, n, "aria-selected") == Some(true))
                    .map(|n| dom.text_content(n))
                    .collect::<Vec<_>>()
                    .join(" "),
            ),
            _ => None,
        }
    }

    fn range_value(&self, node: NodeId) -> Option<String> {
        self.attr(node, "aria-valuetext")
            .or_else(|| self.attr(node, "aria-valuenow"))
    }

    fn name(&mut self, node: NodeId, role: Role) -> Name {
        let dom = self.names.dom;
        if let Some(name) = self
            .references(node, "aria-labelledby")
            .filter(|s| !s.is_empty())
        {
            return (name, Source::Aria);
        }
        if let Some(label) = self.attr(node, "aria-label") {
            return (label, Source::Aria);
        }
        if let Some(labels) = self.names.labels.get(&node) {
            let name = labels
                .iter()
                .map(|&id| self.label(id, false))
                .filter(|s| !s.is_empty())
                .collect::<Vec<_>>()
                .join(" ");
            if !name.is_empty() {
                return (name, Source::Label);
            }
        }
        let tag = dom.tag_name(node).unwrap_or("");
        let mut uses_placeholder = tag == "textarea";
        let mut image_button = false;
        match tag {
            // HTML-AAM #att-label and HTML #concept-optgroup-label.
            // Explicit ARIA naming has already been resolved above.
            "optgroup" if dom.is_html_element(node) => {
                let name = flat(&dom.optgroup_label(node));
                if !name.is_empty() {
                    return (name, Source::Caption);
                }
            }
            "option" if dom.is_html_element(node) => {
                if let Some(label) = self.attr(node, "label") {
                    return (label, Source::Other);
                }
            }
            "fieldset" | "table" | "svg" => {
                let child_tag = match tag {
                    "fieldset" => "legend",
                    "table" => "caption",
                    _ => "title",
                };
                if let Some(label) = self.child_label(node, child_tag) {
                    return (label, Source::Caption);
                }
            }
            "input" => {
                let ty = dom.input_type(node);
                match ty.as_str() {
                    "button" | "submit" | "reset" => {
                        if let Some(value) = self.attr(node, "value") {
                            return (value, Source::Value);
                        }
                        if dom.attr(node, "value").is_none() && ty != "button" {
                            return (
                                (if ty == "reset" { "Reset" } else { "Submit" }).into(),
                                Source::Value,
                            );
                        }
                    }
                    "image" => {
                        if let Some(alt) = self.attr(node, "alt") {
                            return (alt, Source::Other);
                        }
                        image_button = true;
                    }
                    "text" | "password" | "search" | "tel" | "url" | "email" | "number" => {
                        uses_placeholder = true
                    }
                    _ => {}
                }
            }
            "img" | "area" => {
                if let Some(alt) = dom.attr(node, "alt")
                    && (tag == "img" || !alt.trim_ascii().is_empty())
                {
                    return (flat(alt), Source::Other);
                }
            }
            _ => {}
        }
        if role.allows_name_from_content() && !matches!(tag, "input" | "textarea" | "select") {
            let text = self.contents(node, false, false);
            if !text.is_empty() {
                return (text, Source::Contents);
            }
        }
        if let Some(title) = self.attr(node, "title") {
            return (title, Source::Title);
        }
        if image_button {
            return ("Submit".into(), Source::Other);
        }
        if uses_placeholder
            && let Some(text) = self
                .attr(node, "placeholder")
                .or_else(|| self.attr(node, "aria-placeholder"))
        {
            return (text, Source::Other);
        }
        if tag == "img"
            && let Some(figure) = dom.node(node).parent
            && dom.tag_name(figure) == Some("figure")
            && dom.child_iter(figure).all(|id| {
                id == node
                    || dom.tag_name(id) == Some("figcaption")
                    || match &dom.node(id).data {
                        NodeData::Text(text) => text.trim_ascii().is_empty(),
                        NodeData::Comment(_) => true,
                        _ => false,
                    }
            })
            && let Some(text) = self.child_label(figure, "figcaption")
        {
            return (text, Source::Caption);
        }
        if let Some(field) = self.names.field(node)
            && matches!(field.kind, FieldKind::File(_))
        {
            return ("Choose file".into(), Source::Other);
        }
        (String::new(), Source::Other)
    }

    fn description(&mut self, node: NodeId, source: Source) -> Option<String> {
        if let Some(text) = self.references(node, "aria-describedby") {
            return Some(text);
        }
        let dom = self.names.dom;
        if let Some(text) = dom.attr(node, "aria-description") {
            return Some(flat(text));
        }
        let other = match dom.tag_name(node)? {
            "table" if source != Source::Caption => self.child_label(node, "caption"),
            "summary" if source != Source::Contents => Some(self.contents(node, false, false)),
            "input"
                if source != Source::Value
                    && matches!(dom.input_type(node).as_str(), "submit" | "reset" | "button") =>
            {
                self.attr(node, "value")
            }
            _ => None,
        };
        other.filter(|s| !s.is_empty()).or_else(|| {
            (source != Source::Title)
                .then(|| self.attr(node, "title"))
                .flatten()
        })
    }

    fn child_label(&mut self, node: NodeId, tag: &str) -> Option<String> {
        let dom = self.names.dom;
        let child = dom
            .child_iter(node)
            .find(|&n| dom.tag_name(n) == Some(tag))?;
        Some(self.label(child, false)).filter(|s| !s.is_empty())
    }

    fn label(&mut self, node: NodeId, referenced: bool) -> String {
        // AccName #comp_labelledby_traversal: a self-reference may use
        // aria-label or content, but never starts another IDREF traversal.
        if self.active.contains(&node) {
            return String::new();
        }
        self.active.push(node);
        let text = self.alternative(node, referenced).unwrap_or_else(|| {
            let text = self.contents(node, referenced, self.names.hidden_reference(node));
            if text.is_empty() {
                self.attr(node, "title").unwrap_or_default()
            } else {
                text
            }
        });
        self.active.pop();
        flat(&text)
    }

    fn alternative(&mut self, node: NodeId, referenced: bool) -> Option<String> {
        let dom = self.names.dom;
        if !referenced
            && let Some(aria) = self
                .references(node, "aria-labelledby")
                .filter(|s| !s.is_empty())
        {
            return Some(aria);
        }
        if let Some(value) = self.embedded(node) {
            return Some(value);
        }
        let tag = dom.tag_name(node)?;
        if tag != "slot"
            && let Some(label) = self.attr(node, "aria-label")
        {
            return Some(label);
        }
        match tag {
            "img" | "area" => Some(
                dom.attr(node, "alt")
                    .or_else(|| dom.attr(node, "title"))
                    .unwrap_or("")
                    .to_owned(),
            ),
            "input" if dom.input_type(node) == "image" => self.attr(node, "alt"),
            "input" if matches!(dom.input_type(node).as_str(), "button" | "submit" | "reset") => {
                self.attr(node, "value")
            }
            "br" => Some(" ".into()),
            _ => None,
        }
    }

    fn contents(&mut self, node: NodeId, referenced: bool, include_hidden: bool) -> String {
        let dom = self.names.dom;
        if !include_hidden && dom.hides_contents(node) {
            return String::new();
        }
        if let Some(text) = dom.plain_child_text(node) {
            return flat(text);
        }
        let mut text = String::new();
        let mut stack = vec![(node, false, false)];
        while let Some((id, exit, block)) = stack.pop() {
            if exit {
                if let Some(after) = dom.pseudo_content(id, PseudoEl::After) {
                    text.push_str(&after);
                }
                if block {
                    text.push(' ');
                }
                continue;
            }
            if id != node {
                if id == self.subject || self.active.contains(&id) {
                    continue;
                }
                match &dom.node(id).data {
                    NodeData::Text(value) | NodeData::CData(value) => {
                        text.push_str(value);
                        continue;
                    }
                    NodeData::Element { .. } => {}
                    _ => continue,
                }
                if !include_hidden
                    && (dom.is_hidden(id)
                        || dom.visibility_hidden(id)
                        || dom.is_inert(id)
                        || dom.inside_hidden_contents(id)
                        || super::aria_bool(dom, id, "aria-hidden") == Some(true))
                {
                    continue;
                }
                if let Some(name) = self.alternative(id, referenced) {
                    if !name.is_empty() {
                        text.push(' ');
                        text.push_str(&name);
                        text.push(' ');
                    }
                    continue;
                }
            }
            if id != node && !include_hidden && dom.hides_contents(id) {
                continue;
            }
            let block = id != node
                && matches!(
                    dom.computed_value(id, "display").as_deref(),
                    Some(
                        "block"
                            | "flex"
                            | "grid"
                            | "table"
                            | "list-item"
                            | "table-row"
                            | "table-cell"
                    )
                );
            if block {
                text.push(' ');
            }
            for which in [PseudoEl::Marker, PseudoEl::Before] {
                if let Some(before) = dom.pseudo_content(id, which) {
                    text.push_str(&before);
                }
            }
            stack.push((id, true, block));
            super::rendered_children_rev(dom, id, |n| stack.push((n, false, false)));
        }
        flat(&text)
    }
}
