//! Renderer-independent accessibility semantics derived from DOM and layout.
//!
//! HTML-AAM is the role/name authority; the desktop bridge maps this compact
//! tree to AccessKit. Bounds stay in document CSS pixels here and are composed
//! with chrome/scroll transforms by the frontend, never reverse-engineered
//! from Vello drawing operations.

use std::collections::HashMap;

use crate::doc::{Field, FieldKind, Form};
use crate::dom::{Dom, NodeData, NodeId};

mod names;
mod roles;
mod tables;
use crate::layout2::{ControlMap, PxRect};
use crate::render::CssRect;
use names::Names;
use roles::explicit_role;
pub use tables::TableLocation;

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum Role {
    Document,
    #[default]
    Generic,
    Presentation,
    Text,
    Heading,
    Paragraph,
    Link,
    Button,
    TextInput,
    SpinButton,
    Slider,
    PasswordInput,
    Textarea,
    SearchInput,
    Checkbox,
    Switch,
    Radio,
    Select,
    ListBox,
    Option,
    Image,
    List,
    ListItem,
    Table,
    Grid,
    GridCell,
    Row,
    RowGroup,
    Cell,
    RowHeader,
    ColumnHeader,
    Navigation,
    Main,
    Complementary,
    Region,
    Search,
    Banner,
    ContentInfo,
    SectionHeader,
    SectionFooter,
    Form,
    Article,
    Dialog,
    AlertDialog,
    ProgressBar,
    Meter,
    Group,
    Details,
    Summary,
    Status,
    Alert,
    Log,
    Figure,
    Caption,
    Frame,
    Menu,
    MenuBar,
    MenuItem,
    MenuItemCheckbox,
    MenuItemRadio,
    RadioGroup,
    ScrollBar,
    Separator,
    Tab,
    TabList,
    TabPanel,
    Toolbar,
    Tooltip,
    Tree,
    TreeItem,
    TreeGrid,
    Math,
    Definition,
    Term,
    Note,
    Code,
    Strong,
    Emphasis,
    Blockquote,
    Time,
    Insertion,
    Deletion,
    DescriptionList,
    Video,
    Audio,
    Canvas,
    EmbeddedObject,
    Application,
    Feed,
    Timer,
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

#[derive(Clone, Debug, Default, PartialEq)]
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
    pub mixed: bool,
    pub disabled: bool,
    pub read_only: bool,
    pub required: bool,
    pub modal: bool,
    pub selected: Option<bool>,
    pub expanded: Option<bool>,
    pub level: Option<u32>,
    pub description: Option<Box<str>>,
    pub table: Option<Box<TableLocation>>,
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
    /// A second shape of the same area needs its own platform identity.
    /// Its backing DOM node is still the area (HTML #table-fa).
    pub const EXTRA_AREA_BASE: u64 = 1 << 62;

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
                    && left.mixed == right.mixed
                    && left.disabled == right.disabled
                    && left.read_only == right.read_only
                    && left.required == right.required
                    && left.modal == right.modal
                    && left.selected == right.selected
                    && left.expanded == right.expanded
                    && left.level == right.level
                    && left.description == right.description
                    && left.table == right.table
            })
    }

    /// The terminal's external-player alternative. Use only transcript
    /// nodes established by the media model, never arbitrary document
    /// text or the live copy of the currently playing line.
    pub(crate) fn media_transcript(&self) -> Option<Box<str>> {
        let mut text = String::new();
        for node in &self.nodes {
            if node.role == Role::Text
                && node.dom_node.is_none()
                && node.id >= Self::EXTRA_AREA_BASE
                && !node.name.is_empty()
            {
                if !text.is_empty() {
                    text.push_str("\n\n");
                }
                text.extend(
                    node.name
                        .chars()
                        .filter(|c| !c.is_control() || matches!(c, '\n' | '\t')),
                );
            }
        }
        (!text.is_empty()).then(|| text.into_boxed_str())
    }

    fn id(node: NodeId) -> u64 {
        Self::DOM_BASE + node as u64
    }

    pub fn for_document(
        dom: &Dom,
        boxes: &HashMap<NodeId, PxRect>,
        forms: &[Form],
        controls: &ControlMap,
        focused: Option<NodeId>,
    ) -> Self {
        // Walk rendered children with the last *exposed* ancestor, so a
        // display:contents, presentation or inert wrapper cannot leave an
        // orphan. A modal descendant can escape an inert ancestor (HTML
        // #modal-dialogs-and-inert-subtrees), and the focused node escapes
        // ARIA tree exclusion. Never prune those subtrees wholesale.
        let names = Names::new(dom, forms, controls);
        let mut tables = tables::Tables::default();
        let mut nodes = Vec::with_capacity(boxes.len() + 1);
        nodes.push(SemanticNode {
            id: Self::ROOT,
            dom_node: Some(dom.document()),
            role: Role::Document,
            name: document_title(dom),
            bounds: document_bounds(boxes),
            focused: focused == Some(dom.document()),
            ..Default::default()
        });
        let mut focus = Self::ROOT;
        let mut todo = Vec::new();
        let mut boxless = Vec::new();
        let mut have_headers = false;
        let mut exposed_areas = std::collections::HashSet::new();
        let root = Context::default();
        push_children(dom, dom.document(), root, &mut todo);
        while let Some((id, parent)) = todo.pop() {
            let Some(tag) = dom.tag_name(id) else {
                if parent.text
                    && !parent.aria_hidden
                    && !parent.presentational
                    && let NodeData::Text(text) | NodeData::CData(text) = &dom.node(id).data
                    && !text.trim_ascii().is_empty()
                    && !dom.is_inert(id)
                    && !dom.inside_hidden_contents(id)
                {
                    let bounds = boxes
                        .get(&id)
                        .map(css_rect)
                        .unwrap_or(nodes[parent.index].bounds);
                    let node = SemanticNode {
                        id: Self::id(id),
                        dom_node: Some(id),
                        role: Role::Text,
                        name: names::flat(text),
                        bounds,
                        ..Default::default()
                    };
                    nodes[parent.index].children.push(node.id);
                    nodes.push(node);
                } else if matches!(dom.node(id).data, NodeData::Document | NodeData::Fragment) {
                    push_children(
                        dom,
                        id,
                        Context {
                            index: parent.index,
                            aria_hidden: parent.aria_hidden,
                            ..Default::default()
                        },
                        &mut todo,
                    );
                }
                continue;
            };
            // An area is projected once per associated image below.
            // Its position under map is not another operable link.
            if (tag == "area" && dom.is_html_element(id))
                || dom.is_hidden(id)
                || dom.inside_hidden_contents(id)
            {
                continue;
            }
            let hidden = parent.aria_hidden || aria_bool(dom, id, "aria-hidden") == Some(true);
            if hidden && focused.is_none() {
                continue;
            }
            let mut next = Context {
                aria_hidden: hidden,
                disabled: aria_bool(dom, id, "aria-disabled").unwrap_or(parent.disabled),
                section: parent.section || matches!(tag, "article" | "aside" | "nav" | "section"),
                main: parent.main || tag == "main",
                text: false,
                ..parent
            };
            let is_focused = focused == Some(id);
            let bounds = boxes.get(&id);
            let contents = bounds.is_none() && !dom.generates_principal_box(id);
            if (hidden && !is_focused)
                || dom.is_inert(id)
                || dom.visibility_hidden(id)
                || (bounds.is_none()
                    && !contents
                    && !matches!(tag, "thead" | "tbody" | "tfoot" | "tr"))
            {
                push_children(dom, id, next, &mut todo);
                continue;
            }
            let field = names.field(id);
            if tag == "table" && dom.is_html_element(id) {
                tables.add(dom, id, &names);
            }
            let mapped =
                if tag == "img" && dom.attr(id, "usemap").is_some() && !dom.hides_contents(id) {
                    dom.image_map_areas(id)
                } else {
                    None
                };
            let native = if mapped.as_ref().is_some_and(|areas| !areas.is_empty()) {
                // AccessKit has no ImageMap role. A named group retains the
                // links even on platforms that make images into leaves.
                Role::Group
            } else {
                Role::native(dom, id, field, tables.role(id), parent.section, parent.main)
            };
            let explicit = explicit_role(dom, id);
            let actually_disabled =
                field.is_some_and(|f| f.disabled) || dom.actually_disabled(id, tag);
            let focusable = !actually_disabled
                && (is_focused
                    || dom.has_tabindex(id)
                    || (native == Role::Option && dom.element_can_focus(id))
                    || matches!(
                        native,
                        Role::Button
                            | Role::Link
                            | Role::TextInput
                            | Role::SearchInput
                            | Role::SpinButton
                            | Role::Slider
                            | Role::Checkbox
                            | Role::Switch
                            | Role::Radio
                            | Role::PasswordInput
                            | Role::Textarea
                            | Role::ListBox
                            | Role::Select
                            | Role::Summary
                            | Role::Frame
                            | Role::Dialog
                    )
                    || (dom.attr(id, "contenteditable").is_some()
                        && dom.is_contenteditable_host(id)));
            let mut role = explicit.unwrap_or(native);
            // ARIA #conflict_resolution_presentation_none. Inherit a
            // presentational list/table role only through required children.
            let inherited = parent.flatten_structure
                && matches!(
                    native,
                    Role::RowGroup
                        | Role::Row
                        | Role::Cell
                        | Role::RowHeader
                        | Role::ColumnHeader
                        | Role::ListItem
                );
            if role == Role::Presentation
                || parent.presentational
                || (inherited && explicit.is_none())
            {
                if focusable || roles::global_aria(dom, id) {
                    if role == Role::Presentation {
                        role = if native == Role::Presentation {
                            Role::Image
                        } else {
                            native
                        };
                    }
                } else {
                    next.flatten_structure = matches!(
                        native,
                        Role::Table | Role::List | Role::RowGroup | Role::Row
                    );
                    next.text = parent.text;
                    push_children(dom, id, next, &mut todo);
                    continue;
                }
            }
            let (name, description) = names.alternatives(id, role);
            if explicit.is_none()
                && name.is_empty()
                && (role == Role::Region || (role == Role::Complementary && parent.section))
            {
                role = Role::Generic;
            }
            let disabled = actually_disabled || next.disabled;
            let read_only = aria_bool(dom, id, "aria-readonly") == Some(true)
                || (matches!(tag, "input" | "textarea") && dom.attr(id, "readonly").is_some());
            // HTML-AAM #el-select-combobox, WAI-ARIA #combobox.
            let expanded = if role == Role::Select && tag == "select" && dom.is_html_element(id) {
                Some(dom.select_expanded(id))
            } else if role == Role::Summary {
                dom.node(id)
                    .parent
                    .map(|parent| dom.attr(parent, "open").is_some())
            } else if role == Role::Details {
                Some(dom.attr(id, "open").is_some())
            } else {
                aria_bool(dom, id, "aria-expanded")
            };
            let selected = if tag == "option" && dom.is_html_element(id) {
                Some(dom.option_selectedness(id))
            } else {
                aria_bool(dom, id, "aria-selected")
            };
            let (checked, mixed) = role.checked(dom, id, field);
            let level = if role == Role::Heading {
                dom.attr(id, "aria-level")
                    .and_then(|s| s.trim_ascii().parse::<u32>().ok())
                    .filter(|&n| n > 0)
                    .or_else(|| dom.heading_level(id))
                    .or(Some(2))
            } else {
                None
            };
            let mut node = SemanticNode {
                id: Self::id(id),
                dom_node: Some(id),
                role,
                name,
                description,
                bounds: bounds.map(css_rect).unwrap_or_default(),
                focused: is_focused,
                checked,
                mixed,
                level,
                disabled,
                read_only,
                expanded,
                selected,
                modal: dom.is_modal(id) || aria_bool(dom, id, "aria-modal") == Some(true),
                required: aria_bool(dom, id, "aria-required") == Some(true)
                    || (matches!(tag, "input" | "textarea" | "select")
                        && dom.attr(id, "required").is_some()),
                table: tables.take(id),
                ..Default::default()
            };
            if node.table.is_some() {
                have_headers = true;
            }
            node.control(dom, id, field, focusable);
            nodes[parent.index].children.push(node.id);
            if is_focused {
                focus = node.id;
            }
            if bounds.is_none() {
                boxless.push(nodes.len());
            }
            next.index = nodes.len();
            next.flatten_structure = false;
            next.presentational = role.presentational_children();
            next.text = !role.allows_name_from_content()
                && !matches!(
                    tag,
                    "select" | "textarea" | "script" | "style" | "title" | "template"
                )
                && (!parent.presentational || focusable)
                && (role != Role::Generic
                    || parent.text
                    || !nodes[parent.index].role.allows_name_from_content());
            let image = node.bounds;
            nodes.push(node);
            // HTML #timed-text-tracks. A short live region follows the
            // active lines. A separate, non-live transcript is readable
            // without chasing the media clock. Neither is a DOM target.
            if matches!(tag, "video" | "audio")
                && let Some(captions) = dom.media_captions(id)
            {
                for (role, text) in [
                    (Role::Status, captions.data.spoken.as_str()),
                    (Role::Text, captions.transcript.as_ref()),
                ] {
                    if text.is_empty() && (role == Role::Text || captions.transcript.is_empty()) {
                        continue;
                    }
                    let synthetic = Self::EXTRA_AREA_BASE + nodes.len() as u64;
                    nodes[next.index].children.push(synthetic);
                    nodes.push(SemanticNode {
                        id: synthetic,
                        role,
                        name: text.to_owned(),
                        bounds: image,
                        ..Default::default()
                    });
                }
            }
            if let Some(areas) = mapped {
                for area in areas.iter() {
                    let target = area.node;
                    if dom.attr(target, "href").is_none()
                        || dom.is_inert(target)
                        || dom.visibility_hidden(target)
                        || names.aria_excluded(target)
                    {
                        continue;
                    }
                    let Some(bounds) = area.bounds(image) else {
                        continue;
                    };
                    let first = exposed_areas.insert(target);
                    let is_focused = first && focused == Some(target);
                    let (mut name, description) = names.alternatives(target, Role::Link);
                    if name.is_empty() {
                        name = names::flat(dom.attr(target, "href").unwrap_or_default());
                    }
                    let mut link = SemanticNode {
                        id: if first {
                            Self::id(target)
                        } else {
                            Self::EXTRA_AREA_BASE + nodes.len() as u64
                        },
                        role: Role::Link,
                        dom_node: Some(target),
                        name,
                        bounds,
                        description,
                        focused: is_focused,
                        disabled: aria_bool(dom, target, "aria-disabled").unwrap_or(next.disabled),
                        ..Default::default()
                    };
                    link.control(dom, target, None, true);
                    if is_focused {
                        focus = link.id;
                    }
                    nodes[next.index].children.push(link.id);
                    nodes.push(link);
                }
            }
            push_children(dom, id, next, &mut todo);
        }
        if !boxless.is_empty() || have_headers {
            let positions: HashMap<_, _> =
                nodes.iter().enumerate().map(|(i, n)| (n.id, i)).collect();
            for i in boxless.into_iter().rev() {
                let bounds = nodes[i]
                    .children
                    .iter()
                    .filter_map(|child| Some(nodes[*positions.get(child)?].bounds))
                    .reduce(union);
                if let Some(rect) = bounds {
                    nodes[i].bounds = rect;
                }
            }
            if have_headers {
                for node in &mut nodes {
                    if let Some(TableLocation::Cell { headers, .. }) = node.table.as_deref_mut() {
                        headers.retain(|id| positions.contains_key(id));
                    }
                }
            }
        }
        Self {
            root: Self::ROOT,
            focus,
            nodes,
        }
    }
}

#[derive(Clone, Copy, Default)]
struct Context {
    index: usize,
    aria_hidden: bool,
    presentational: bool,
    flatten_structure: bool,
    disabled: bool,
    text: bool,
    section: bool,
    main: bool,
}

// CSS Shadow 1 #flattening. Keep the actual slots in the walk so their
// exclusion, assigned descendants and fallback text are evaluated in order.
// Ordinary siblings have back-links and need no temporary allocation.
fn rendered_children_rev(dom: &Dom, id: NodeId, mut visit: impl FnMut(NodeId)) {
    // Only the active representation is exposed. An object's fallback
    // remains a real DOM subtree while an image or a document replaces it.
    if matches!(
        dom.tag_name(id),
        Some("iframe" | "frame" | "embed" | "object")
    ) && dom.is_html_element(id)
    {
        if let Some(document) = dom.frame_document(id) {
            visit(document);
            return;
        }
        if dom.tag_name(id) != Some("object") || dom.embedded_image(id).is_some() {
            return;
        }
    }
    if dom.tag_name(id) == Some("slot") && dom.is_html_element(id) {
        let assigned = dom.slot_assigned_nodes(id);
        if !assigned.is_empty() {
            for child in assigned.into_iter().rev() {
                visit(child);
            }
            return;
        }
    }
    let mut next = dom.node(dom.shadow_root(id).unwrap_or(id)).last_child;
    while let Some(child) = next {
        next = dom.node(child).prev_sibling;
        visit(child);
    }
}

fn push_children(dom: &Dom, id: NodeId, context: Context, stack: &mut Vec<(NodeId, Context)>) {
    let closed = dom.tag_name(id) == Some("details") && dom.attr(id, "open").is_none();
    rendered_children_rev(dom, id, |child| {
        if !closed || dom.is_details_summary(child) {
            stack.push((child, context));
        }
    });
}

fn aria_bool(dom: &Dom, id: NodeId, key: &str) -> Option<bool> {
    match dom.attr(id, key)?.trim_ascii() {
        s if s.eq_ignore_ascii_case("true") => Some(true),
        s if s.eq_ignore_ascii_case("false") => Some(false),
        _ => None,
    }
}

fn css_rect(rect: &PxRect) -> CssRect {
    CssRect::new(
        rect.left as f32,
        rect.top as f32,
        rect.width as f32,
        rect.height as f32,
    )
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

impl SemanticNode {
    fn control(&mut self, dom: &Dom, id: NodeId, field: Option<&Field>, focusable: bool) {
        let role = self.role;
        if focusable {
            self.actions.push(Action::Focus);
        }
        if role.activatable() && !self.disabled {
            self.actions.push(Action::Activate);
        }
        if focusable || role.activatable() || role == Role::Slider {
            self.actions.push(Action::ScrollIntoView);
        }
        if !self.disabled {
            if role.takes_text() {
                self.actions.push(Action::SetSelection);
            }
            if !self.read_only {
                if role.takes_text()
                    || matches!(
                        role,
                        Role::Select | Role::ListBox | Role::SpinButton | Role::Slider
                    )
                {
                    self.actions.push(Action::SetValue);
                }
                if matches!(role, Role::Slider | Role::SpinButton) && dom.input_mutable(id) {
                    self.actions.extend([Action::Increment, Action::Decrement]);
                }
            }
        }
        if role == Role::Link {
            self.value = dom
                .attr(id, "href")
                .map(|s| crate::dom::display_text(s).into_owned());
        } else if let Some(field) = field {
            self.value = match field.kind {
                FieldKind::Password => Some(String::new()),
                FieldKind::Number => Some(field.editing_value().to_owned()),
                FieldKind::Range(_) | FieldKind::Hidden => None,
                FieldKind::File(_) => Some(field.label.clone()),
                FieldKind::Select(_) => field
                    .select
                    .as_deref()
                    .map(|select| select.selected_labels(&field.value)),
                _ => Some(field.value.clone()),
            };
        }
        if matches!(
            role,
            Role::Slider | Role::SpinButton | Role::Meter | Role::ProgressBar | Role::ScrollBar
        ) {
            if let Some(label) = dom.attr(id, "aria-valuetext") {
                self.value = Some(crate::dom::display_text(label).into_owned());
            }
            if let Some(gauge) = dom.gauge(id) {
                self.numeric_value = gauge.value;
                if gauge.value.is_some() {
                    self.numeric_min = Some(gauge.min);
                    self.numeric_max = Some(gauge.max);
                }
            } else if let Some(control) = dom.numeric_input(id) {
                self.numeric_value = field
                    .and_then(|f| control.kind.parse(&f.value))
                    .or_else(|| control.kind.parse(&dom.input_value(id)));
                self.numeric_min = control.min;
                self.numeric_max = control.max;
            } else {
                let number = |key| {
                    dom.attr(id, key)?
                        .trim_ascii()
                        .parse::<f64>()
                        .ok()
                        .filter(|n| n.is_finite())
                };
                self.numeric_value = number("aria-valuenow");
                self.numeric_min =
                    number("aria-valuemin").or_else(|| (role != Role::SpinButton).then_some(0.));
                self.numeric_max =
                    number("aria-valuemax").or_else(|| (role != Role::SpinButton).then_some(100.));
            }
        }
    }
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

    fn render_tree(dom: &Dom, focus: Option<NodeId>) -> SemanticTree {
        let base = url::Url::parse("https://example.test/").unwrap();
        let (forms, controls) = crate::http::extract_forms_arena(dom, &base, None);
        let layout = crate::layout2::lay_out_graphical(
            dom,
            &base,
            crate::layout2::Viewport::new(800., 600.),
            &forms,
            &controls,
            &Default::default(),
        );
        let tree = SemanticTree::for_document(dom, &layout.boxes, &forms, &controls, focus);
        let ids: std::collections::HashSet<_> = tree.nodes.iter().map(|n| n.id).collect();
        assert_eq!(ids.len(), tree.nodes.len());
        let children: Vec<_> = tree
            .nodes
            .iter()
            .flat_map(|n| &n.children)
            .copied()
            .collect();
        assert_eq!(children.len() + 1, tree.nodes.len());
        assert!(children.iter().all(|id| ids.contains(id)));
        assert!(ids.contains(&tree.focus));
        tree
    }

    fn named<'a>(tree: &'a SemanticTree, name: &str) -> &'a SemanticNode {
        tree.nodes
            .iter()
            .find(|n| n.name == name && n.role != Role::Text)
            .unwrap_or_else(|| {
                panic!(
                    "missing name {name}: {:?}",
                    tree.nodes
                        .iter()
                        .map(|n| (n.role, &n.name))
                        .collect::<Vec<_>>()
                )
            })
    }

    #[test]
    fn accessibility_uses_only_the_active_embedded_representation() {
        let mut dom = Dom::parse_document(
            r#"<object id=o data="file" title="Illustration">Hidden fallback <button>Alternative</button></object>"#,
        );
        let object = dom.get_by_id("o").unwrap();
        let tree = render_tree(&dom, None);
        assert_eq!(named(&tree, "Alternative").role, Role::Button);
        dom.set_embedded_image(object, Some(("https://example.org/a.png".into(), (12, 16))));
        let tree = render_tree(&dom, None);
        assert_eq!(named(&tree, "Illustration").role, Role::Image);
        assert!(
            !tree
                .nodes
                .iter()
                .any(|n| n.name.contains("fallback") || n.name == "Alternative")
        );
        dom.set_embedded_image(object, None);
        dom.install_frame_document(
            object,
            "<button>Current</button>",
            "https://example.org/sub",
        );
        let tree = render_tree(&dom, None);
        assert_eq!(named(&tree, "Current").role, Role::Button);
        assert!(
            !tree
                .nodes
                .iter()
                .any(|n| n.name.contains("fallback") || n.name == "Alternative")
        );
        dom.detach(dom.frame_document(object).unwrap());
        assert_eq!(
            named(&render_tree(&dom, None), "Alternative").role,
            Role::Button
        );
    }

    #[test]
    fn accessibility_keeps_slot_exclusions_and_omits_skipped_text() {
        let dom = Dom::parse_document(
            r#"<div><template shadowrootmode=open>
                <button>Start<slot name=label>Unused</slot><slot aria-hidden=true></slot></button>
                <slot name=hidden aria-hidden=true></slot>
                <button><slot name=empty>Fallback</slot></button>
            </template><span slot=label> here</span>hidden text<button slot=hidden>Hidden action</button></div>
            <button style="display:block;content-visibility:hidden" title="Visible">Hidden content</button>
            <button>OK<span style="display:block;content-visibility:hidden">Hidden detail</span></button>"#,
        );
        let tree = render_tree(&dom, None);
        let buttons: Vec<_> = tree
            .nodes
            .iter()
            .filter(|n| n.role == Role::Button)
            .map(|n| n.name.as_str())
            .collect();
        assert_eq!(buttons, ["Start here", "Fallback", "Visible", "OK"]);
        assert!(!tree.nodes.iter().any(|n| n.name.contains("Hidden")));
    }

    #[test]
    fn accessibility_uses_scoped_label_references_hidden_exceptions_and_description_order() {
        let dom = Dom::parse_document(
            r#"<div id=x hidden>Hidden <span hidden>detail</span></div>
            <span id=y>Visible <i hidden>no</i></span>
            <button aria-labelledby="bad x y x" aria-label=wrong title="Extra">wrong</button>
            <button title=Hint>Send <span aria-hidden=true>hidden</span></button>
            <button id=self aria-labelledby="self x" aria-label="Prefix">Other</button>
            <span id=extra hidden>Information</span>
            <input aria-describedby="extra" aria-description="bad" id=control title="hint" placeholder="unused">
            <label for=control>First</label><label for=control>Second</label>
            <label>Enclosed <input value=private title=unused></label>
            <div><template shadowrootmode=open>
                <span id=x>Scoped</span><button aria-labelledby=x>Other</button>
                <button><slot></slot></button>
            </template><span>Assigned</span></div>"#,
        );
        let tree = render_tree(&dom, None);
        assert_eq!(
            named(&tree, "Hidden detail Visible").description.as_deref(),
            Some("Extra")
        );
        assert_eq!(named(&tree, "Send").description.as_deref(), Some("Hint"));
        assert_eq!(named(&tree, "Prefix Hidden detail").role, Role::Button);
        assert_eq!(
            named(&tree, "First Second").description.as_deref(),
            Some("Information")
        );
        assert_eq!(named(&tree, "Enclosed").role, Role::TextInput);
        assert_eq!(named(&tree, "Scoped").role, Role::Button);
        assert_eq!(named(&tree, "Assigned").role, Role::Button);
    }

    #[test]
    fn accessibility_exclusions_keep_focus_and_modal_exceptions_reachable() {
        let mut dom = Dom::parse_document(
            r#"<section aria-hidden=true><button id=f aria-hidden=false>Focus</button><button>Other</button></section>
            <div role=none><button role=presentation>Native</button></div>
            <div style="display:contents"><button>Visible</button></div>
            <button>Outer <span role=button tabindex=0 aria-label="Child">text</span></button>
            <div inert><button>Inert</button><dialog open id=modal aria-label=Panel><button>Inside</button></dialog></div>"#,
        );
        let f = dom.get_by_id("f").unwrap();
        let modal = dom.get_by_id("modal").unwrap();
        let tree = render_tree(&dom, Some(f));
        assert_eq!(tree.focus, named(&tree, "Focus").id);
        assert_eq!(named(&tree, "Native").role, Role::Button);
        assert_eq!(named(&tree, "Visible").role, Role::Button);
        assert_eq!(named(&tree, "Child").role, Role::Button);
        assert!(
            !tree
                .nodes
                .iter()
                .any(|n| matches!(&*n.name, "Other" | "Inert" | "Inside"))
        );
        dom.set_dialog_modal(modal, true);
        let modal_tree = render_tree(&dom, None);
        let dialog = named(&modal_tree, "Panel");
        assert!(dialog.modal);
        assert!(modal_tree.nodes[0].children.contains(&dialog.id));
        assert_eq!(named(&modal_tree, "Inside").role, Role::Button);
        assert!(!modal_tree.nodes.iter().any(|n| n.name == "Visible"));
    }

    #[test]
    fn custom_select_accessibility_uses_visible_labels_and_current_expansion() {
        let mut dom = Dom::parse_document(
            r#"<style>select, ::picker(select) {appearance:base-select}</style>
        <select id=s aria-label=Color><button>Hidden</button>
          <option label=Ocean value=blue>alternate</option>
          <option id=second value=green>Pine</option>
        </select>
        <select multiple aria-label=Topics>
          <optgroup label=Ignored><legend>Outdoors</legend>
            <option selected value=01 label=Hiking>hike</option>
            <option value=02 disabled>Travel</option><option selected value=03>Fishing</option>
          </optgroup>
        </select>"#,
        );
        let select = dom.get_by_id("s").unwrap();
        let second = dom.get_by_id("second").unwrap();
        let closed = render_tree(&dom, None);
        let combo = named(&closed, "Color");
        assert_eq!(combo.role, Role::Select);
        assert_eq!(combo.value.as_deref(), Some("Ocean"));
        assert_eq!(combo.expanded, Some(false));
        assert!(
            !closed
                .nodes
                .iter()
                .any(|n| n.name == "Hidden" || n.name == "Pine")
        );
        assert_eq!(
            named(&closed, "Topics").value.as_deref(),
            Some("Hiking Fishing")
        );
        assert_eq!(named(&closed, "Outdoors").role, Role::Group);
        assert!(named(&closed, "Travel").disabled);
        assert_eq!(named(&closed, "Hiking").selected, Some(true));
        dom.set_picker_open(select, true);
        let open = render_tree(&dom, Some(second));
        assert_eq!(named(&open, "Color").expanded, Some(true));
        assert_eq!(named(&open, "Pine").role, Role::Option);
        assert_eq!(named(&open, "Pine").selected, Some(false));
        assert!(named(&open, "Pine").actions.contains(&Action::Focus));
        assert_eq!(open.focus, named(&open, "Pine").id);
    }

    #[test]
    fn checkbox_switch_accessibility_has_only_on_and_off_states() {
        let mut dom = Dom::parse_document(
            "<input type=checkbox switch id=x aria-label=Setting aria-checked=mixed>",
        );
        let id = dom.get_by_id("x").unwrap();
        dom.set_indeterminate(id, true);
        for checked in [false, true] {
            dom.set_checkedness(id, checked, Some(true));
            let tree = render_tree(&dom, None);
            let node = named(&tree, "Setting");
            assert_eq!(node.role, Role::Switch);
            assert_eq!(node.checked, Some(checked));
            assert!(!node.mixed);
        }
        dom.set_attr(id, "role", "checkbox");
        assert!(!named(&render_tree(&dom, None), "Setting").mixed);
        dom.remove_attr(id, "switch");
        assert!(named(&render_tree(&dom, None), "Setting").mixed);
    }

    #[test]
    fn accessibility_exposes_native_and_aria_states_and_respects_disabled_controls() {
        let dom = Dom::parse_document(
            r#"<main aria-label=Main headingoffset=2><nav aria-label=Links>Content</nav>
            <h2>Title</h2><div role="bad heading" aria-level=5>Chapter</div>
            <button disabled>Disabled</button>
            <input type=checkbox checked aria-label=Choice><div role=checkbox aria-checked=mixed aria-label=Partial>mixed</div>
            <details open><summary>Show</summary>Detail</details>
            <input aria-label=Required required readonly value=text>
            <div role=button aria-disabled=true aria-expanded=false>Collapse</div>
            <progress value=12 max=5 aria-label=Task>fallback</progress>
            <meter min=1 max=8 value=3 aria-label=Rating>rating</meter></main>"#,
        );
        let tree = render_tree(&dom, None);
        assert_eq!(named(&tree, "Main").role, Role::Main);
        assert_eq!(named(&tree, "Links").role, Role::Navigation);
        assert_eq!(named(&tree, "Title").level, Some(4));
        assert_eq!(named(&tree, "Chapter").level, Some(5));
        assert_eq!(named(&tree, "Choice").checked, Some(true));
        assert!(named(&tree, "Partial").mixed);
        assert_eq!(named(&tree, "Show").expanded, Some(true));
        assert!(named(&tree, "Required").read_only && named(&tree, "Required").required);
        assert_eq!(named(&tree, "Collapse").expanded, Some(false));
        for name in ["Disabled", "Collapse"] {
            let node = named(&tree, name);
            assert!(node.disabled && !node.actions.contains(&Action::Activate));
        }
        let progress = named(&tree, "Task");
        assert_eq!(
            (progress.role, progress.numeric_value, progress.numeric_max),
            (Role::ProgressBar, Some(5.), Some(5.))
        );
        let meter = named(&tree, "Rating");
        assert_eq!(
            (
                meter.role,
                meter.numeric_min,
                meter.numeric_value,
                meter.numeric_max
            ),
            (Role::Meter, Some(1.), Some(3.), Some(8.))
        );
    }

    #[test]
    fn accessibility_assigns_spanning_headers_and_explicit_references_without_a_dense_grid() {
        let dom = Dom::parse_document(
            r#"<table><caption>Balances</caption>
        <tr><th>Names</th><th colspan=2 id=c>Accounts</th></tr>
        <tr><th id=r scope=row>Alba</th><td>A</td><td headers="c c missing r">B</td></tr>
        <tr><th scope=row>Bea</th><td headers="">C</td><td>D</td></tr></table>"#,
        );
        let tree = render_tree(&dom, None);
        let row = named(&tree, "Alba");
        let col = named(&tree, "Accounts");
        assert_eq!(col.role, Role::ColumnHeader);
        assert_eq!(row.role, Role::RowHeader);
        assert_eq!(named(&tree, "Balances").role, Role::Table);
        let headers = |s| match named(&tree, s).table.as_deref().unwrap() {
            TableLocation::Cell { headers, .. } => headers.clone(),
            _ => panic!("missing cell location"),
        };
        assert_eq!(headers("A"), [row.id, col.id]);
        assert_eq!(headers("B"), [col.id, row.id]);
        assert!(headers("C").is_empty());
        assert_eq!(headers("D"), [named(&tree, "Bea").id, col.id]);
        let dom = Dom::parse_document(
            "<table id=t><tr><th id=h rowspan=65534 colspan=1000 scope=col>Huge</th></tr></table>",
        );
        let controls = ControlMap::default();
        let names = Names::new(&dom, &[], &controls);
        let mut tables = tables::Tables::default();
        tables.add(&dom, dom.get_by_id("t").unwrap(), &names);
        assert!(matches!(
            tables.take(dom.get_by_id("h").unwrap()).as_deref(),
            Some(TableLocation::Cell {
                row_span: 65534,
                column_span: 1000,
                ..
            })
        ));
    }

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
