//! HTML Rendering #the-page, #flow-content-3, #sections-and-headings,
//! #lists and #margin-collapsing-quirks. Resolve the user agent's
//! logical box edges in the same cascade as author rules, so layout,
//! inheritance, CSSOM and the retained style records see one value.

use super::*;

/// Structural inputs independent of the matching CSS rules. Keep these
/// in the shared row's key, including the special case of a blank first
/// paragraph in a quirks-mode cell.
#[derive(Clone, Copy, Default, Eq, PartialEq, Hash)]
pub(super) struct EdgeContext {
    trims: [bool; 2],
    nested_list: bool,
    frame_body: bool,
    heading: u8,
}

/// HTML #inter-element-whitespace. A nonbreaking space is substantial.
fn substantial(nodes: style_view::NodesRef<'_>, node: NodeId) -> bool {
    match nodes.text(node) {
        Some(text) => !text.trim_ascii().is_empty(),
        None => nodes.is_element(node),
    }
}

impl Dom {
    /// HTML #margin-collapsing-quirks depends on the blankness of a
    /// default-margin child and on the first/last substantial child of
    /// its container. A newly inserted subtree gets its own invalidation;
    /// here only its surviving neighbors can gain or lose a trim.
    pub(super) fn invalidate_margin_trims(
        &mut self,
        parent: NodeId,
        changed: &[NodeId],
        may_change_blank: bool,
    ) {
        if !self.in_quirks_mode(parent) {
            return;
        }
        let margins = |tag: Option<&str>| {
            matches!(
                tag,
                Some(
                    "blockquote"
                        | "dir"
                        | "dl"
                        | "h1"
                        | "h2"
                        | "h3"
                        | "h4"
                        | "h5"
                        | "h6"
                        | "listing"
                        | "menu"
                        | "ol"
                        | "p"
                        | "plaintext"
                        | "pre"
                        | "ul"
                        | "xmp"
                )
            )
        };
        let tag = self.tag_name(parent);
        let cell = matches!(tag, Some("td" | "th"));
        if !cell && tag != Some("body") {
            if may_change_blank
                && margins(tag)
                && self.nodes[parent]
                    .parent
                    .is_some_and(|id| matches!(self.tag_name(id), Some("td" | "th" | "body")))
            {
                self.invalidate_style_subtree(parent, false);
            }
            return;
        }
        let nodes = self.style_view().nodes;
        let all_inserted =
            !changed.is_empty() && changed.iter().all(|&n| nodes.parent(n) == Some(parent));
        let set = (changed.len() > 8).then(|| changed.iter().copied().collect::<FxHashSet<_>>());
        let find = |end: bool| {
            let start = if end {
                nodes.last_child(parent)
            } else {
                nodes.first_child(parent)
            };
            let mut crossed = !all_inserted;
            let mut current = start;
            while let Some(node) = current {
                if set
                    .as_ref()
                    .map_or_else(|| changed.contains(&node), |set| set.contains(&node))
                {
                    crossed = true;
                } else if substantial(nodes, node) {
                    return (crossed && margins(self.tag_name(node))).then_some(node);
                }
                current = if end {
                    nodes.prev_sibling(node)
                } else {
                    nodes.next_sibling(node)
                };
            }
            None
        };
        let start = find(false);
        let end = if cell { find(true) } else { None };
        if let Some(node) = start {
            self.invalidate_style_subtree(node, false);
        }
        if let Some(node) = end.filter(|_| start != end) {
            self.invalidate_style_subtree(node, false);
        }
    }
}

impl<B: StyleBackend + ?Sized> ComputeView<'_, B> {
    pub(super) fn edge_context(&self, id: NodeId, tag: &str) -> EdgeContext {
        let mut context = EdgeContext::default();
        if !matches!(
            tag,
            "body"
                | "div"
                | "p"
                | "dl"
                | "pre"
                | "listing"
                | "plaintext"
                | "xmp"
                | "blockquote"
                | "figure"
                | "ul"
                | "ol"
                | "menu"
                | "dir"
                | "h1"
                | "h2"
                | "h3"
                | "h4"
                | "h5"
                | "h6"
        ) {
            return context;
        }
        let view = self.style_view();
        let nodes = view.nodes;
        if tag == "div" {
            context.frame_body = self.internal_marker(id, "data-trust-frame-body").is_some()
                && nodes.parent(id).is_some_and(|parent| {
                    self.internal_marker(parent, "data-trust-frame").is_some()
                });
            return context;
        }
        if matches!(tag, "h1" | "h2" | "h3" | "h4" | "h5" | "h6") {
            context.heading = view.heading_level(id, tag).unwrap_or(0) as u8;
        }
        if matches!(tag, "dir" | "menu" | "ol" | "ul" | "dl") {
            context.nested_list = std::iter::successors(nodes.parent(id), |&n| nodes.parent(n))
                .any(|parent| {
                    matches!(
                        self.tag_name(parent),
                        Some("dir" | "menu" | "ol" | "ul" | "dl")
                    ) && self.namespace_uri(parent) == Some(HTML_NAMESPACE)
                });
        }
        if !self.in_quirks_mode(id) || matches!(tag, "figure" | "body") {
            return context;
        }
        let Some(parent) = nodes.parent(id) else {
            return context;
        };
        let cell = matches!(self.tag_name(parent), Some("td" | "th"));
        if (!cell && self.tag_name(parent) != Some("body"))
            || self.namespace_uri(parent) != Some(HTML_NAMESPACE)
        {
            return context;
        }
        let substantial = |node| substantial(nodes, node);
        let first = !std::iter::successors(nodes.prev_sibling(id), |&n| nodes.prev_sibling(n))
            .any(substantial);
        let last = cell
            && !std::iter::successors(nodes.next_sibling(id), |&n| nodes.next_sibling(n))
                .any(substantial);
        let blank = (first || last) && !self.child_iter(id).any(substantial);
        context.trims = [first || last && blank, first && blank || last && tag == "p"];
        context
    }

    pub(super) fn ua_edge(&self, id: NodeId, tag: &str, name: &str) -> Option<&'static str> {
        // Avoid computing the writing mode for elements with no UA edges.
        let (prefix, side) = name.split_once('-')?;
        let padding = prefix == "padding";
        match (tag, padding) {
            ("body", false) if self.namespace_uri(id) == Some(HTML_NAMESPACE) => {
                return Some("8px");
            }
            ("div", false) if self.internal_marker(id, "data-trust-frame-body").is_some() => {
                return self.edge_context(id, tag).frame_body.then_some("8px");
            }
            ("dir" | "menu" | "ol" | "ul" | "fieldset", _)
            | (
                "p" | "dl" | "pre" | "listing" | "plaintext" | "xmp" | "blockquote" | "figure"
                | "dd" | "h1" | "h2" | "h3" | "h4" | "h5" | "h6" | "hr" | "form",
                false,
            )
            | ("legend", true) => {}
            _ => return None,
        }
        if self.namespace_uri(id) != Some(HTML_NAMESPACE) {
            return None;
        }
        let sides = self.flow_relative_sides(id, None);
        if let Some(edge) = sides.inline.iter().position(|&s| s == side) {
            return match tag {
                "blockquote" | "figure" => Some("40px"),
                "dd" if edge == 0 && !padding => Some("40px"),
                "ul" | "ol" | "dir" | "menu" if edge == 0 && padding => Some("40px"),
                "fieldset" if padding => Some("0.75em"),
                "fieldset" | "legend" => Some("2px"),
                "hr" => Some("auto"),
                _ => None,
            };
        }
        let edge = sides.block.iter().position(|&s| s == side)?;
        if padding {
            return (tag == "fieldset").then_some(["0.35em", "0.625em"][edge]);
        }
        match tag {
            "fieldset" => return None,
            "form" => return (self.in_quirks_mode(id) && edge == 1).then_some("1em"),
            "hr" => return Some("0.5em"),
            "dd" => return None,
            _ => {}
        }
        let context = self.edge_context(id, tag);
        if context.trims[edge] || context.nested_list {
            return Some("0px");
        }
        Some(match context.heading {
            1 => "0.67em",
            2 => "0.83em",
            4 => "1.33em",
            5 => "1.67em",
            6..=9 => "2.33em",
            _ => "1em",
        })
    }

    /// :heading() uses the computed level (including headingoffset and
    /// headingreset), not necessarily the digit in the local name.
    pub(super) fn ua_font_factor(&self, id: NodeId, tag: &str) -> Option<f32> {
        if self.namespace_uri(id) != Some(HTML_NAMESPACE) {
            return None;
        }
        Some(match tag {
            "small" | "sub" | "sup" => 1.0 / 1.2,
            "big" => 1.2,
            "h1" | "h2" | "h3" | "h4" | "h5" | "h6" => {
                match self.style_view().heading_level(id, tag)? {
                    1 => 2.0,
                    2 => 1.5,
                    3 => 1.17,
                    4 => 1.0,
                    5 => 0.83,
                    _ => 0.67,
                }
            }
            _ => return None,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn logical_ua_edges_use_the_real_axis_the_heading_level_and_the_cascade() {
        let mut dom = Dom::parse_document(
            r#"<!doctype html><body>
            <div id=section headingoffset=2>
              <h1 id=h>A</h1>
              <h1 id=reset headingreset style="margin-bottom:initial">B</h1>
            </div>
            <ol id=o dir=rtl><li><dl id=d><dd id=e>X</dd></dl></li></ol>
            <ul id=u style="writing-mode:vertical-rl"><li>Y</li></ul>
        "#,
        );
        let value = |dom: &Dom, id: &str, property: &str| {
            dom.cssom_resolved_value(dom.get_by_id(id).unwrap(), property)
                .unwrap()
        };
        assert_eq!(value(&dom, "h", "margin-top"), "18.72px");
        assert_eq!(value(&dom, "reset", "margin-top"), "21.44px");
        assert_eq!(value(&dom, "reset", "margin-bottom"), "0px");
        assert_eq!(value(&dom, "o", "padding-left"), "0px");
        assert_eq!(value(&dom, "o", "padding-right"), "40px");
        assert_eq!(value(&dom, "o", "margin-right"), "0px");
        assert_eq!(value(&dom, "d", "margin-top"), "0px");
        assert_eq!(value(&dom, "e", "margin-inline-start"), "40px");
        assert_eq!(value(&dom, "u", "padding-top"), "40px");
        assert_eq!(value(&dom, "u", "margin-right"), "16px");
        dom.remove_attr(dom.get_by_id("section").unwrap(), "headingoffset");
        assert_eq!(value(&dom, "h", "margin-top"), "21.44px");
        dom.set_attr(dom.get_by_id("o").unwrap(), "dir", "ltr");
        assert_eq!(value(&dom, "e", "margin-left"), "40px");
        assert_eq!(value(&dom, "e", "margin-right"), "0px");
    }

    #[test]
    fn default_margin_trims_follow_substantial_siblings_and_blankness() {
        let mut dom = Dom::parse_document("<body> \n<!--blank--><p id=a></p><p id=b></p>");
        let value = |dom: &Dom, id: &str, property: &str| {
            dom.cssom_resolved_value(dom.get_by_id(id).unwrap(), property)
                .unwrap()
        };
        assert_eq!(value(&dom, "a", "margin-top"), "0px");
        assert_eq!(value(&dom, "a", "margin-bottom"), "0px");
        assert_eq!(value(&dom, "b", "margin-top"), "16px");
        let a = dom.get_by_id("a").unwrap();
        let text = dom.create_text("nonblank");
        dom.append(a, text);
        assert_eq!(value(&dom, "a", "margin-bottom"), "16px");
        dom.detach(a);
        assert_eq!(value(&dom, "b", "margin-top"), "0px");
        let b = dom.get_by_id("b").unwrap();
        let child = dom.create_text(" ");
        dom.append(b, child);
        assert_eq!(value(&dom, "b", "margin-bottom"), "0px");
        dom.set_text(child, "\u{a0}");
        assert_eq!(value(&dom, "b", "margin-bottom"), "16px");
        dom.set_text(child, " ");
        assert_eq!(value(&dom, "b", "margin-bottom"), "0px");
    }
}
