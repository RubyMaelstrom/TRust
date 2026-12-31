//! HTML #the-innertext-idl-attribute and #rendered-text-collection-steps
//! (WHATWG HTML c4aab9ee). Walk the requested DOM subtree in tree order.
//! Determine box participation and style in the flat tree. Soft line wraps
//! do not add LF, and the endpoints of an atomic inline have two sides:
//! spaces on its outside can survive when those just inside it disappear.

use super::{
    LayoutFragments, WhiteSpace,
    tree::{Embedded, embedded_representation},
};
use crate::dom::{Dom, NodeData, NodeId, PseudoEl};
use crate::text::{
    dom_context::{DomTextContexts, normalize},
    transform::TextTransform,
};
use rustc_hash::FxHashMap;

const SVG: &str = "http://www.w3.org/2000/svg";

#[derive(Clone, Copy, PartialEq, Eq)]
enum Contents {
    Normal,
    Select,
    Optgroup,
    Svg,
    SvgText,
    Table,
}

enum Step {
    Visit(NodeId, Contents),
    End {
        node: NodeId,
        required: u8,
        atomic: bool,
        separator: Option<char>,
    },
}

enum Part {
    Text {
        node: NodeId,
        parent: NodeId,
        white: WhiteSpace,
        transform: TextTransform,
    },
    Required(u8),
    Unselectable,
    Hard(char),
    StartAtom,
    EndAtom,
}

#[derive(Default)]
struct Output {
    value: String,
    required: u8,
    pending_space: bool,
    inline: bool,
}

impl Output {
    fn boundary(&mut self, count: u8) {
        self.pending_space = false;
        self.inline = false;
        self.required = self.required.max(count);
    }

    fn flush_breaks(&mut self) {
        if self.required > 0 && !self.value.is_empty() {
            self.value
                .extend(std::iter::repeat_n('\n', usize::from(self.required)));
        }
        self.required = 0;
    }

    fn space(&mut self) {
        if self.pending_space {
            self.value.push(' ');
        }
        self.pending_space = false;
    }

    fn text(&mut self, text: &str, collapsible: bool) {
        if text.is_empty() {
            return;
        }
        if collapsible && text.starts_with(' ') {
            self.pending_space = self.inline;
        }
        let body = if collapsible {
            text.trim_matches(' ')
        } else {
            text
        };
        if body.is_empty() {
            return;
        }
        self.flush_breaks();
        if collapsible && body.starts_with('\n') {
            self.pending_space = false;
        }
        self.space();
        self.value.push_str(body);
        self.inline = !body.ends_with('\n');
        self.pending_space = collapsible && self.inline && text.ends_with(' ');
    }

    fn hard(&mut self, c: char) {
        self.boundary(0);
        self.flush_breaks();
        self.value.push(c);
    }
}

fn replaced(dom: &Dom, id: NodeId, tag: &str) -> bool {
    dom.is_html_element(id)
        && match tag {
            "img" | "input" | "textarea" | "iframe" | "frame" | "video" | "audio" | "canvas"
            | "embed" | "meter" | "progress" => true,
            "object" => !matches!(embedded_representation(dom, id), Some(Embedded::Fallback)),
            _ => false,
        }
}

fn unassigned(dom: &Dom, id: NodeId) -> bool {
    let Some(parent) = dom.node(id).parent else {
        return false;
    };
    (dom.shadow_root(parent).is_some() && dom.assigned_slot(id).is_none())
        || (dom.tag_name(parent) == Some("slot") && !dom.slot_assigned_nodes(parent).is_empty())
}

// Children of an unrendered root use the DOM textContent getter. A hidden
// descendant of a rendered root instead contributes no rendered text.
// HTML #table-fa also admits a display:contents element, an empty
// inline (CSS2 §10.8) and relevant canvas fallback. The line may have no
// paint fragments at all. Check box generation rather than positive area.
pub(crate) fn in_rendered_tree(dom: &Dom, root: NodeId, for_focus: bool) -> bool {
    if !dom.is_connected(root) {
        return false;
    }
    let mut node = root;
    while let Some(tag) = dom.tag_name(node) {
        if dom.is_hidden(node)
            || dom.effective_display(node).as_deref() == Some("none")
            || dom.svg_non_rendering_element(node)
            || unassigned(dom, node)
            || (node != root && replaced(dom, node, tag) && !(for_focus && tag == "canvas"))
        {
            return false;
        }
        let Some(parent) = dom.parent_flat(node) else {
            break;
        };
        // HTML #table-fa: only children projected into a rendered
        // slot can take focus. The innerText algorithm below has its
        // own special projection for select, option and optgroup.
        if for_focus
            && dom.tag_name(parent) == Some("select")
            && dom.is_html_element(parent)
            && !dom.select_child_rendered(parent, node)
        {
            return false;
        }
        if for_focus
            && dom.tag_name(parent) == Some("details")
            && dom.is_html_element(parent)
            && dom.attr(parent, "open").is_none()
            && !dom.is_details_summary(node)
        {
            return false;
        }
        node = parent;
    }
    true
}

fn next_mode(tag: &str, display: &str, svg: bool, mode: Contents) -> Contents {
    if svg {
        return match tag {
            "text" | "textPath" | "tspan" => Contents::SvgText,
            "a" if mode == Contents::SvgText => Contents::SvgText,
            "foreignObject" => Contents::Normal,
            _ => Contents::Svg,
        };
    }
    if tag == "select" {
        return Contents::Select;
    }
    if tag == "option" {
        return Contents::Normal;
    }
    if mode == Contents::Select && tag == "optgroup" {
        return Contents::Optgroup;
    }
    if matches!(mode, Contents::Optgroup | Contents::Select) {
        return mode;
    }
    if matches!(
        display,
        "table"
            | "inline-table"
            | "table-row"
            | "table-row-group"
            | "table-header-group"
            | "table-footer-group"
    ) {
        Contents::Table
    } else {
        Contents::Normal
    }
}

/// Selection API #dom-selection-stringifier. On each path up to the
/// common ancestor, retain just the first/last intersecting child. This
/// avoids creating wrappers and walking all preceding and following
/// siblings on each Selection.toString() call.
#[derive(Default)]
struct Clip {
    first: FxHashMap<NodeId, Option<NodeId>>,
    last: FxHashMap<NodeId, Option<NodeId>>,
    start: Option<(NodeId, u32)>,
    end: Option<(NodeId, u32)>,
}

impl Clip {
    fn new(dom: &Dom, root: NodeId, points: [(NodeId, u32); 2]) -> Option<Self> {
        let mut clip = Self::default();
        for (i, (mut id, offset)) in points.into_iter().enumerate() {
            let bounds = if i == 0 {
                &mut clip.first
            } else {
                &mut clip.last
            };
            if matches!(dom.node(id).data, NodeData::Text(_) | NodeData::CData(_)) {
                if i == 0 {
                    clip.start = Some((id, offset));
                } else {
                    clip.end = Some((id, offset));
                }
            } else {
                let index = offset.checked_sub(i as u32);
                bounds.insert(id, index.and_then(|v| dom.child_iter(id).nth(v as usize)));
            }
            while id != root {
                let parent = dom.node(id).parent?;
                bounds.insert(parent, Some(id));
                id = parent;
            }
        }
        Some(clip)
    }
    fn text(&self, node: NodeId, data: &str) -> std::ops::Range<usize> {
        let mut range = 0..data.len();
        if let Some((start, from)) = self.start
            && node == start
        {
            range.start = advance_utf16(data, from);
        }
        if let Some((end, to)) = self.end
            && node == end
        {
            range.end = advance_utf16(data, to);
        }
        range
    }
}

struct Collector<'a> {
    dom: &'a Dom,
    parts: Vec<Part>,
    last: FxHashMap<(NodeId, bool), Option<NodeId>>,
}

impl Collector<'_> {
    fn last_box(&mut self, id: NodeId, cell: bool) -> bool {
        let dom = self.dom;
        let Some(mut owner) = dom.parent_flat(id) else {
            return true;
        };
        while matches!(dom.effective_display(owner).as_deref(), Some("contents"))
            || (!cell
                && !matches!(
                    dom.effective_display(owner).as_deref(),
                    Some("table" | "inline-table")
                ))
        {
            let Some(parent) = dom.parent_flat(owner) else {
                return true;
            };
            owner = parent;
        }
        let last =
            self.last.entry((owner, cell)).or_insert_with(|| {
                let mut stack = vec![owner];
                while let Some(parent) = stack.pop() {
                    for child in dom.flat_children(parent) {
                        let display = dom.effective_display(child);
                        match display.as_deref() {
                            Some("table-cell") if cell => stack.push(child),
                            Some("table-row") if !cell => stack.push(child),
                            Some(
                                "table-row-group" | "table-header-group" | "table-footer-group",
                            ) if !cell => stack.push(child),
                            Some("contents") => stack.push(child),
                            _ => {}
                        }
                    }
                    if parent != owner
                        && dom.effective_display(parent).as_deref()
                            == Some(if cell { "table-cell" } else { "table-row" })
                    {
                        return Some(parent);
                    }
                }
                None
            });
        last.is_none_or(|last| last == id)
    }

    fn collect(&mut self, root: NodeId, clip: Option<&Clip>, find: bool) {
        let dom = self.dom;
        let mut select = FxHashMap::default();
        let mut stack = vec![Step::Visit(root, Contents::Normal)];
        let may_skip = dom.may_have_content_visibility();
        while let Some(step) = stack.pop() {
            let (node, mode) = match step {
                Step::Visit(node, mode) => (node, mode),
                Step::End {
                    node,
                    required,
                    atomic,
                    separator,
                } => {
                    if let Some(c) = separator
                        && !self.last_box(node, c == '\t')
                    {
                        self.parts.push(Part::Hard(c));
                    }
                    if required > 0 {
                        self.parts.push(Part::Required(required));
                    }
                    if atomic {
                        self.parts.push(Part::EndAtom);
                    }
                    continue;
                }
            };
            let skip = may_skip
                && if find {
                    // HTML #interaction-with-details-and-hidden=until-found.
                    // Only revealable hidden subtrees take part in Find.
                    dom.is_inert(node)
                        || (dom.hides_contents(node) && !dom.hidden_until_found(node))
                } else if clip.is_some() {
                    dom.inside_hidden_contents(node)
                } else {
                    dom.inside_skipped_contents(node)
                };
            if skip || unassigned(dom, node) {
                continue;
            }
            if let NodeData::Text(data) | NodeData::CData(data) = &dom.node(node).data {
                if data.is_empty()
                    || clip.is_some_and(|c| c.text(node, data).is_empty())
                    || matches!(mode, Contents::Select | Contents::Optgroup | Contents::Svg)
                    || (mode == Contents::Table && data.chars().all(super::is_collapsible_space))
                {
                    continue;
                }
                let Some(parent) = dom.parent_flat(node) else {
                    continue;
                };
                if dom.visibility_hidden(parent) {
                    continue;
                }
                if clip.is_some()
                    && dom.user_select_memo(node, &mut select) == crate::dom::UserSelect::None
                {
                    // Exclude these glyphs from the selection only *after*
                    // whitespace processing on either side of visible ink.
                    if data.chars().any(|c| !super::is_collapsible_space(c)) {
                        self.parts.push(Part::Unselectable);
                    }
                    continue;
                }
                let white = WhiteSpace::of(dom, parent);
                let transform = dom
                    .computed_value_resolved(parent, "text-transform")
                    .as_deref()
                    .and_then(TextTransform::from_css)
                    .unwrap_or_default();
                self.parts.push(Part::Text {
                    node,
                    parent,
                    white,
                    transform,
                });
                continue;
            }
            let Some(tag) = dom.tag_name(node) else {
                if node == root && clip.is_some() {
                    children(dom, &mut stack, node, mode, clip);
                }
                continue;
            };
            if dom.is_hidden(node) {
                continue;
            }
            let svg = dom.namespace_uri(node) == Some(SVG);
            // SVG 2 #RenderingTree and #TermNeverRenderedElement.
            if svg
                && matches!(
                    tag,
                    "defs"
                        | "desc"
                        | "title"
                        | "metadata"
                        | "clipPath"
                        | "mask"
                        | "marker"
                        | "pattern"
                        | "linearGradient"
                        | "radialGradient"
                        | "script"
                        | "style"
                        | "symbol"
                        | "filter"
                )
            {
                continue;
            }
            let mut display = dom
                .cssom_resolved_value(node, "display")
                .unwrap_or_default();
            if display == "none" {
                continue;
            }
            let html = dom.is_html_element(node);
            let name = if html { tag } else { "" };
            let omitted = match mode {
                Contents::Select => !matches!(name, "optgroup" | "option"),
                Contents::Optgroup => name != "option",
                _ => false,
            };
            if name == "select" {
                display = "inline".into();
            } else if !omitted && matches!(name, "optgroup" | "option") {
                display = "block".into();
            }
            let replaced = replaced(dom, node, name);
            if node != root && !omitted && display != "contents" && !dom.visibility_hidden(node) {
                let required = match display.as_str() {
                    // MathML operands participate in a math formatting
                    // context. The outer math box determines line breaks.
                    "block math" if tag != "math" => 0,
                    _ if name == "p" => 2,
                    "block" | "flow-root" | "list-item" | "table" | "flex" | "grid"
                    | "table-caption" => 1,
                    v if v.starts_with("block ") => 1,
                    _ => 0,
                };
                let atomic = required == 0
                    && (replaced
                        || matches!(
                            display.as_str(),
                            "inline-block" | "inline-flex" | "inline-grid" | "inline-table"
                        )
                        || (svg && tag == "svg"));
                if atomic {
                    self.parts.push(Part::StartAtom);
                }
                if required > 0 {
                    self.parts.push(Part::Required(required));
                }
                if name == "br" {
                    self.parts.push(Part::Hard('\n'));
                }
                let separator = match display.as_str() {
                    "table-cell" => Some('\t'),
                    "table-row" => Some('\n'),
                    _ => None,
                };
                if atomic || required > 0 || separator.is_some() {
                    stack.push(Step::End {
                        node,
                        required,
                        atomic,
                        separator,
                    });
                }
            }
            if replaced || matches!(name, "br" | "wbr" | "template") {
                continue;
            }
            // HTML's algorithm uses child nodes in DOM order, excluding
            // generated and shadow content. A light child must still have a
            // box in the flat tree to contribute.
            let mode = next_mode(tag, &display, svg, mode);
            if find {
                stack.extend(
                    dom.flat_children(node)
                        .into_iter()
                        .rev()
                        .map(|id| Step::Visit(id, mode)),
                );
            } else {
                children(dom, &mut stack, node, mode, clip);
            }
        }
    }
}

fn children(dom: &Dom, stack: &mut Vec<Step>, node: NodeId, mode: Contents, clip: Option<&Clip>) {
    let mut child = dom.node(node).last_child;
    let mut first = dom.node(node).first_child;
    if let Some(clip) = clip {
        first = clip.first.get(&node).copied().unwrap_or(first);
        child = clip.last.get(&node).copied().unwrap_or(child);
        if first.is_none() {
            return;
        }
    }
    while let Some(id) = child {
        stack.push(Step::Visit(id, mode));
        if first == Some(id) {
            break;
        }
        child = dom.node(id).prev_sibling;
    }
}

// A typographic pseudo can split a single text node at an arbitrary
// source offset. The line breaker already knows that offset, even for
// bidi, first-letter floats, expansions (ß → SS), and soft wraps. Reuse
// those pieces and retain the source whitespace between them.
struct LaidText<'a> {
    start: u32,
    end: u32,
    text: &'a str,
}

type Typography<'a> = FxHashMap<NodeId, Vec<LaidText<'a>>>;
fn typography(fragments: Option<&LayoutFragments>) -> Typography<'_> {
    use super::flow::{Frag, FragKind};
    fn collect<'a>(frag: &'a Frag, spans: &mut Typography<'a>) {
        if let FragKind::Line(line) = &frag.kind {
            for piece in line.laid_pieces() {
                if !matches!(
                    piece.item.pseudo,
                    Some((_, PseudoEl::FirstLetter | PseudoEl::FirstLine))
                ) {
                    continue;
                }
                for span in &piece.sources {
                    if span.offset >= span.offset_end {
                        continue;
                    }
                    if let Some(text) = piece.item.text.get(span.start as usize..span.end as usize)
                    {
                        spans.entry(span.node).or_default().push(LaidText {
                            start: span.offset,
                            end: span.offset_end,
                            text,
                        });
                    }
                }
            }
        }
        for child in &frag.children {
            collect(child, spans)
        }
    }
    let mut spans = FxHashMap::default();
    if let Some(layout) = fragments {
        for root in std::iter::once(&layout.root)
            .chain(&layout.fixed)
            .chain(layout.top_layer.iter().map(|top| &top.fragment))
        {
            collect(root, &mut spans);
        }
        for runs in spans.values_mut() {
            runs.sort_by_key(|run| run.start);
        }
    }
    spans
}

fn advance_utf16(data: &str, offset: u32) -> usize {
    if data.is_ascii() {
        return (offset as usize).min(data.len());
    }
    let mut units = 0;
    for (byte, c) in data.char_indices() {
        if units >= offset {
            return byte;
        }
        units += c.len_utf16() as u32;
    }
    data.len()
}

pub(crate) fn get(dom: &Dom, root: NodeId, fragments: Option<&LayoutFragments>) -> Option<String> {
    collect_text(dom, root, fragments, None, None)
}

pub(crate) fn selected(
    dom: &Dom,
    root: NodeId,
    fragments: Option<&LayoutFragments>,
    points: [(NodeId, u32); 2],
) -> Option<String> {
    let clip = Clip::new(dom, root, points)?;
    collect_text(dom, root, fragments, Some(&clip), None)
}

/// Find needs the logical text and its source nodes, but no line breaking,
/// shaping or intrinsic sizing for descendants skipped by layout.
pub(super) fn find_text(dom: &Dom, root: NodeId, mut emit: impl FnMut(NodeId, &str)) {
    collect_text(dom, root, None, None, Some(&mut emit));
}

type TextSink<'a> = &'a mut dyn FnMut(NodeId, &str);

fn collect_text(
    dom: &Dom,
    root: NodeId,
    fragments: Option<&LayoutFragments>,
    clip: Option<&Clip>,
    mut find: Option<TextSink<'_>>,
) -> Option<String> {
    if !in_rendered_tree(dom, root, false) {
        return None;
    }
    let mut collector = Collector {
        dom,
        parts: Vec::new(),
        last: FxHashMap::default(),
    };
    collector.collect(root, clip, find.is_some());
    let contexts = DomTextContexts::new(
        dom,
        collector.parts.iter().filter_map(|part| match part {
            Part::Text {
                node, transform, ..
            } if transform.needs_context() => Some(*node),
            _ => None,
        }),
    );
    let spans = typography(fragments);
    let mut out = Output::default();
    for part in collector.parts {
        let start = out.value.len();
        let source = match &part {
            Part::Text { node, .. } => *node,
            _ => root,
        };
        match part {
            Part::Required(n) => out.boundary(n),
            Part::Unselectable => out.space(),
            Part::Hard(c) => out.hard(c),
            Part::StartAtom => {
                out.space();
                out.inline = false;
            }
            Part::EndAtom => {
                out.pending_space = false;
                out.inline = true;
            }
            Part::Text {
                node,
                parent,
                white,
                transform,
            } => {
                let (NodeData::Text(data) | NodeData::CData(data)) = &dom.node(node).data else {
                    continue;
                };
                let collapsible = white.collapses_spaces();
                let selected = clip.map_or(0..data.len(), |c| c.text(node, data));
                if selected.start > 0 && collapsible {
                    out.inline = !normalize(&data[..selected.start], white)
                        .trim_end_matches(' ')
                        .is_empty();
                }
                let mut position = selected.start;
                let mut original = data[..position].encode_utf16().count() as u32;
                let mut collapsed = if position > 0 && transform.needs_context() {
                    normalize(&data[..position], white).len()
                } else {
                    0
                };
                let single = !transform.is_math() || data.chars().count() == 1;
                let mut emit = |out: &mut Output, raw: &str, laid: Option<&str>| {
                    if raw.is_empty() {
                        return;
                    }
                    let text = normalize(raw, white);
                    if let Some(laid) = laid {
                        out.text(laid, collapsible);
                    } else {
                        let context = contexts.get(node).map(|(c, start)| (c, start + collapsed));
                        let transformed = transform.transform(
                            &text,
                            dom.inherited_lang(parent),
                            false,
                            !collapsible,
                            single,
                            context,
                        );
                        out.text(&transformed.text, collapsible);
                    }
                    collapsed += text.len();
                };
                if let Some(runs) = spans.get(&node) {
                    for run in runs {
                        if run.start < original {
                            continue;
                        }
                        let start =
                            position + advance_utf16(&data[position..], run.start - original);
                        let end = start + advance_utf16(&data[start..], run.end - run.start);
                        if end > selected.end {
                            break;
                        }
                        emit(&mut out, &data[position..start], None);
                        emit(&mut out, &data[start..end], Some(run.text));
                        position = end;
                        original = run.end;
                    }
                }
                emit(&mut out, &data[position..selected.end], None);
                if selected.end < data.len()
                    && out.pending_space
                    && !data[selected.end..].trim().is_empty()
                {
                    out.space();
                }
            }
        }
        if let Some(sink) = &mut find
            && start < out.value.len()
        {
            sink(source, &out.value[start..]);
        }
    }
    Some(out.value)
}
