//! Renderer-independent accessibility semantics derived from DOM and layout.
//!
//! HTML-AAM is the role/name authority; the desktop bridge maps this compact
//! tree to AccessKit. Bounds stay in document CSS pixels here and are composed
//! with chrome/scroll transforms by the frontend, never reverse-engineered
//! from Vello drawing operations.

use std::collections::{HashMap, HashSet};

use crate::doc::{FieldKind, Form};
use crate::dom::{Dom, NodeId};
use crate::layout2::{ControlMap, PxRect};
use crate::render::CssRect;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Role {
    Document,
    Generic,
    Heading,
    Paragraph,
    Link,
    Button,
    TextInput,
    SpinButton,
    Slider,
    PasswordInput,
    Textarea,
    Checkbox,
    Radio,
    Select,
    Image,
    List,
    ListItem,
    Table,
    Row,
    Cell,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Action {
    Focus,
    Activate,
    SetValue,
    Increment,
    Decrement,
    SetSelection,
    ScrollIntoView,
}

#[derive(Clone, Debug, PartialEq)]
pub struct SemanticNode {
    pub id: u64,
    pub dom_node: Option<NodeId>,
    pub role: Role,
    pub name: String,
    pub value: Option<String>,
    pub numeric_value: Option<f64>,
    pub numeric_min: Option<f64>,
    pub numeric_max: Option<f64>,
    pub bounds: CssRect,
    pub children: Vec<u64>,
    pub actions: Vec<Action>,
    pub focused: bool,
    pub checked: Option<bool>,
}

#[derive(Clone, Debug, Default, PartialEq)]
pub struct SemanticTree {
    pub root: u64,
    pub focus: u64,
    pub nodes: Vec<SemanticNode>,
}

impl SemanticTree {
    pub const ROOT: u64 = 1;
    pub const DOM_BASE: u64 = 1_000;

    /// Compare actor-derived semantic content while excluding focus bookkeeping.
    /// Native frontends own their current focus target and apply it when they
    /// build the platform accessibility update; an otherwise inert DOM click
    /// must not masquerade as a new page presentation solely because the
    /// actor's internal `activeElement` moved.
    pub(crate) fn content_eq(&self, other: &Self) -> bool {
        self.root == other.root
            && self.nodes.len() == other.nodes.len()
            && self.nodes.iter().zip(&other.nodes).all(|(left, right)| {
                left.id == right.id
                    && left.dom_node == right.dom_node
                    && left.role == right.role
                    && left.name == right.name
                    && left.value == right.value
                    && left.numeric_value == right.numeric_value
                    && left.numeric_min == right.numeric_min
                    && left.numeric_max == right.numeric_max
                    && left.bounds == right.bounds
                    && left.children == right.children
                    && left.actions == right.actions
                    && left.checked == right.checked
            })
    }

    pub fn for_document(
        dom: &Dom,
        boxes: &HashMap<NodeId, PxRect>,
        forms: &[Form],
        controls: &ControlMap,
        focused: Option<NodeId>,
    ) -> Self {
        let mut range_names = range_control_names(dom, boxes, controls, forms);
        let mut nodes = Vec::new();
        let root_children = dom
            .flat_children(dom.document())
            .into_iter()
            .filter_map(|node| semantic_id(dom, boxes, node))
            .collect();
        nodes.push(SemanticNode {
            id: Self::ROOT,
            dom_node: Some(dom.document()),
            role: Role::Document,
            name: document_title(dom),
            value: None,
            numeric_value: None,
            numeric_min: None,
            numeric_max: None,
            bounds: document_bounds(boxes),
            children: root_children,
            actions: Vec::new(),
            focused: focused == Some(dom.document()),
            checked: None,
        });
        for &node in dom.flat_document_order().iter() {
            let Some(bounds) = boxes.get(&node).copied() else {
                continue;
            };
            if dom.inside_hidden_contents(node)
                || dom.is_hidden(node)
                || dom.visibility_hidden(node)
            {
                continue;
            }
            let role = node_role(dom, node, controls, forms);
            let interactive = matches!(
                role,
                Role::Link
                    | Role::Button
                    | Role::TextInput
                    | Role::SpinButton
                    | Role::Slider
                    | Role::PasswordInput
                    | Role::Textarea
                    | Role::Checkbox
                    | Role::Radio
                    | Role::Select
            );
            let field = controls
                .get(&node)
                .and_then(|(form, field)| forms.get(*form)?.fields.get(*field));
            let mut actions = Vec::new();
            if interactive {
                if role != Role::Slider || field.is_some_and(|field| !field.disabled) {
                    actions.push(Action::Focus);
                }
                if role != Role::Slider {
                    actions.push(Action::Activate);
                }
                actions.push(Action::ScrollIntoView);
            }
            if matches!(
                role,
                Role::TextInput
                    | Role::SpinButton
                    | Role::PasswordInput
                    | Role::Textarea
                    | Role::Select
            ) {
                actions.push(Action::SetValue);
            }
            if matches!(role, Role::TextInput | Role::PasswordInput | Role::Textarea) {
                actions.push(Action::SetSelection);
            }
            // HTML-AAM #el-input-number and #el-input-range: expose the
            // native numeric range and increment/decrement operations.
            let numeric_control = matches!(role, Role::SpinButton | Role::Slider);
            if numeric_control && dom.input_mutable(node) {
                actions.push(Action::Increment);
                actions.push(Action::Decrement);
                if role == Role::Slider {
                    actions.push(Action::SetValue);
                }
            }
            let numeric = numeric_control.then(|| dom.numeric_input(node)).flatten();
            let children = dom
                .flat_children(node)
                .into_iter()
                .filter_map(|child| semantic_id(dom, boxes, child))
                .collect();
            // WAI-ARIA 1.2 §5.2.8.6 makes the generic role name-prohibited.
            // In particular, do not flatten an html/body/div container's whole
            // DOM subtree into a name: that leaks display:none and script text
            // into accessibility metadata. Meaningful descendants remain
            // represented by their own semantic nodes.
            let name = if role == Role::Generic {
                String::new()
            } else {
                range_names.remove(&node).unwrap_or_else(|| {
                    accessible_name(dom, node, field.map(|field| field.label.as_str()))
                })
            };
            nodes.push(SemanticNode {
                id: Self::DOM_BASE + node as u64,
                dom_node: Some(node),
                role,
                name,
                value: field.and_then(|field| match field.kind {
                    FieldKind::Password => Some(String::new()),
                    FieldKind::Hidden => None,
                    FieldKind::Number => Some(field.editing_value().to_string()),
                    FieldKind::Range(_) => dom
                        .attr(node, "aria-valuetext")
                        .map(|text| crate::dom::display_text(text).into_owned()),
                    // The selection summary, not the filename-mode value.
                    FieldKind::File(_) => Some(field.label.clone()),
                    _ => Some(field.value.clone()),
                }),
                numeric_value: numeric.and_then(|c| field.and_then(|f| c.kind.parse(&f.value))),
                numeric_min: numeric.and_then(|c| c.min),
                numeric_max: numeric.and_then(|c| c.max),
                bounds: CssRect::new(
                    bounds.left as f32,
                    bounds.top as f32,
                    bounds.width as f32,
                    bounds.height as f32,
                ),
                children,
                actions,
                focused: focused == Some(node),
                checked: field.and_then(|field| {
                    matches!(field.kind, FieldKind::Checkbox | FieldKind::Radio)
                        .then_some(field.checked)
                }),
            });
        }
        let focus = focused
            .map(|node| Self::DOM_BASE + node as u64)
            .filter(|id| nodes.iter().any(|node| node.id == *id))
            .unwrap_or(Self::ROOT);
        Self {
            root: Self::ROOT,
            focus,
            nodes,
        }
    }
}

/// AccName 1.2 #comp_labelledby / #comp_label / #comp_host_language_label.
/// Index IDs once per DOM tree containing a slider. Use the DOM's labeled
/// control algorithm for both `for` and implicitly wrapping labels.
fn range_control_names(
    dom: &Dom,
    boxes: &HashMap<NodeId, PxRect>,
    controls: &ControlMap,
    forms: &[Form],
) -> HashMap<NodeId, String> {
    let mut scopes: HashMap<NodeId, HashSet<NodeId>> = HashMap::new();
    for (&node, &(form, field)) in controls {
        if boxes.contains_key(&node)
            && forms
                .get(form)
                .and_then(|form| form.fields.get(field))
                .is_some_and(|field| matches!(field.kind, FieldKind::Range(_)))
        {
            scopes.entry(dom.tree_scope(node)).or_default().insert(node);
        }
    }
    let mut names: HashMap<NodeId, String> = HashMap::new();
    for (scope, ranges) in scopes {
        let mut ids = HashMap::new();
        let mut labels = Vec::new();
        for node in dom.descendants(scope) {
            if let Some(id) = dom.attr(node, "id") {
                ids.entry(id).or_insert(node);
            }
            if dom.tag_name(node) == Some("label") {
                labels.push(node);
            }
        }
        for label in labels {
            if let Some(control) =
                dom.labeled_control_with(label, |_, target| ids.get(target).copied())
                && ranges.contains(&control)
            {
                let text = label_text(dom, label);
                if !text.is_empty() {
                    let name = names.entry(control).or_default();
                    if !name.is_empty() {
                        name.push(' ');
                    }
                    name.push_str(&text);
                }
            }
        }
        for node in ranges {
            let mut seen = HashSet::new();
            let references = dom
                .attr(node, "aria-labelledby")
                .unwrap_or("")
                .split_ascii_whitespace()
                .filter_map(|id| ids.get(id).copied())
                .filter(|&target| seen.insert(target))
                .map(|target| label_text(dom, target))
                .filter(|text| !text.is_empty())
                .collect::<Vec<_>>()
                .join(" ");
            let name = if !references.is_empty() {
                references
            } else if let Some(label) = dom
                .attr(node, "aria-label")
                .filter(|label| !label.trim().is_empty())
            {
                label.to_string()
            } else if let Some(name) = names.remove(&node) {
                name
            } else {
                dom.attr(node, "title").unwrap_or("").to_string()
            };
            names.insert(node, crate::dom::display_text(&name).into_owned());
        }
    }
    names
}

fn label_text(dom: &Dom, node: NodeId) -> String {
    dom.attr(node, "aria-label")
        .filter(|label| !label.trim().is_empty())
        .map(str::to_owned)
        .unwrap_or_else(|| dom.text_content(node))
        .split_whitespace()
        .collect::<Vec<_>>()
        .join(" ")
}

fn semantic_id(dom: &Dom, boxes: &HashMap<NodeId, PxRect>, node: NodeId) -> Option<u64> {
    (boxes.contains_key(&node)
        && !dom.inside_hidden_contents(node)
        && !dom.is_hidden(node)
        && !dom.visibility_hidden(node))
    .then_some(SemanticTree::DOM_BASE + node as u64)
}

fn node_role(dom: &Dom, node: NodeId, controls: &ControlMap, forms: &[Form]) -> Role {
    if let Some(role) = dom.attr(node, "role") {
        match role.split_ascii_whitespace().next().unwrap_or("") {
            "link" => return Role::Link,
            "button" => return Role::Button,
            "textbox" => return Role::TextInput,
            "checkbox" => return Role::Checkbox,
            "radio" => return Role::Radio,
            "combobox" | "listbox" => return Role::Select,
            "heading" => return Role::Heading,
            "img" => return Role::Image,
            "list" => return Role::List,
            "listitem" => return Role::ListItem,
            "table" | "grid" => return Role::Table,
            "row" => return Role::Row,
            "cell" | "gridcell" => return Role::Cell,
            _ => {}
        }
    }
    if let Some((form, field)) = controls.get(&node)
        && let Some(field) = forms.get(*form).and_then(|form| form.fields.get(*field))
    {
        return match field.kind {
            FieldKind::Text => Role::TextInput,
            FieldKind::Number => Role::SpinButton,
            FieldKind::Range(_) => Role::Slider,
            FieldKind::Password => Role::PasswordInput,
            FieldKind::Textarea => Role::Textarea,
            FieldKind::Checkbox => Role::Checkbox,
            FieldKind::Radio => Role::Radio,
            FieldKind::Select(_) => Role::Select,
            // HTML-AAM: a File Upload control is exposed as a button.
            FieldKind::Submit | FieldKind::Button | FieldKind::Reset | FieldKind::File(_) => {
                Role::Button
            }
            FieldKind::Hidden => Role::Generic,
        };
    }
    match dom.tag_name(node) {
        Some("a") if dom.attr(node, "href").is_some() => Role::Link,
        Some("button") => Role::Button,
        Some("h1" | "h2" | "h3" | "h4" | "h5" | "h6") => Role::Heading,
        Some("p") => Role::Paragraph,
        Some("img") => Role::Image,
        Some("ul" | "ol") => Role::List,
        Some("li") => Role::ListItem,
        Some("table") => Role::Table,
        Some("tr") => Role::Row,
        Some("td" | "th") => Role::Cell,
        _ => Role::Generic,
    }
}

/// Accessibility output is text: DOM strings are engine text (see `crate::dom::display_text`).
fn accessible_name(dom: &Dom, node: NodeId, field_label: Option<&str>) -> String {
    let field_label = field_label.filter(|label| !label.is_empty());
    let button_contents = dom.tag_name(node) == Some("button") && dom.may_have_content_visibility();
    let name = dom
        .attr(node, "aria-label")
        .or_else(|| dom.attr(node, "alt"))
        .or_else(|| dom.attr(node, "title"))
        .or(field_label.filter(|_| !button_contents))
        .map(str::to_string)
        .unwrap_or_else(|| {
            let mut omitted = false;
            let text = if dom.may_have_content_visibility() {
                let mut visible = String::new();
                // AccName 1.2 #comp_hidden_not_referenced: ordinary
                // name-from-content skips hidden descendants. Explicit
                // label references retain their separately computed names.
                for child in dom.descendants(node) {
                    if let crate::dom::NodeData::Text(text) | crate::dom::NodeData::CData(text) =
                        &dom.node(child).data
                    {
                        if dom.inside_hidden_contents(child) {
                            omitted = true;
                        } else {
                            visible.push_str(text);
                        }
                    }
                }
                visible
            } else {
                dom.text_content(node)
            };
            if !omitted && let Some(label) = field_label {
                return label.to_owned();
            }
            text.split_whitespace().collect::<Vec<_>>().join(" ")
        });
    crate::dom::display_text(&name).into_owned()
}

/// The document's title as `document.title` reads it (HTML #document.title).
pub fn document_title(dom: &Dom) -> String {
    crate::dom::display_text(&dom.document_title_of(dom.document())).into_owned()
}

fn document_bounds(boxes: &HashMap<NodeId, PxRect>) -> CssRect {
    let right = boxes
        .values()
        .map(|rect| rect.left + rect.width)
        .fold(0.0, f64::max);
    let bottom = boxes
        .values()
        .map(|rect| rect.top + rect.height)
        .fold(0.0, f64::max);
    CssRect::new(0.0, 0.0, right as f32, bottom as f32)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn semantics_come_from_dom_and_layout_not_paint() {
        let dom = Dom::parse_document(
            r#"<title>Example</title><a href='/next'>Next</a><input aria-label='Name'>"#,
        );
        let base = url::Url::parse("https://example.com/").unwrap();
        let (forms, controls) = crate::http::extract_forms_arena(&dom, &base, None);
        let layout = crate::layout2::lay_out_graphical(
            &dom,
            &base,
            crate::layout2::Viewport::new(500.0, 300.0),
            &forms,
            &controls,
            &Default::default(),
        );
        let tree = SemanticTree::for_document(&dom, &layout.boxes, &forms, &controls, None);
        assert!(tree.nodes.iter().any(|node| node.role == Role::Link));
        assert!(
            tree.nodes
                .iter()
                .any(|node| { node.role == Role::TextInput && node.name == "Name" })
        );
        assert_eq!(tree.nodes[0].name, "Example");
    }

    #[test]
    fn native_range_has_numeric_slider_semantics() {
        // HTML-AAM 90cf7d9 #el-input-range and Core-AAM #role-map-slider.
        let mut dom = Dom::parse_document(
            r#"<form><label for=width>Width</label>
            <label>in pixels <input id=width name=width title='Fallback' aria-valuetext='256 pixels'
                type=range min=64 max=512 step=64 value=96></label>
            <label>Ignored <input type=range disabled aria-label='Disabled'></label>
            <span id=caption hidden>Preferred name</span>
            <label>Ignored <input type=range aria-label='Alternate' aria-labelledby=caption></label></form>"#,
        );
        let node = dom.get_by_id("width").unwrap();
        assert!(dom.set_input_value(node, "256", false));
        let base = url::Url::parse("https://example.com/").unwrap();
        let (forms, controls) = crate::http::extract_forms_arena(&dom, &base, None);
        let layout = crate::layout2::lay_out_graphical(
            &dom,
            &base,
            crate::layout2::Viewport::new(500.0, 300.0),
            &forms,
            &controls,
            &Default::default(),
        );
        let tree = SemanticTree::for_document(&dom, &layout.boxes, &forms, &controls, Some(node));
        let slider = tree
            .nodes
            .iter()
            .find(|entry| entry.dom_node == Some(node))
            .unwrap();
        assert_eq!(slider.role, Role::Slider);
        assert_eq!(slider.name, "Width in pixels");
        assert_eq!(slider.value.as_deref(), Some("256 pixels"));
        assert_eq!(
            (slider.numeric_min, slider.numeric_value, slider.numeric_max),
            (Some(64.0), Some(256.0), Some(512.0))
        );
        assert!(
            slider.actions.contains(&Action::Increment)
                && slider.actions.contains(&Action::SetValue)
        );
        let disabled = tree
            .nodes
            .iter()
            .find(|entry| entry.name == "Disabled")
            .unwrap();
        assert_eq!(disabled.role, Role::Slider);
        assert!(
            !disabled.actions.contains(&Action::Increment)
                && !disabled.actions.contains(&Action::SetValue)
        );
        assert!(
            tree.nodes
                .iter()
                .any(|entry| entry.role == Role::Slider && entry.name == "Preferred name")
        );
        assert_eq!(forms[0].fields[0].default_value, "128");
    }
}
