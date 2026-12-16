//! WHATWG HTML c4aab9ee, #the-properties-of-an-item, #json,
//! #drag-and-drop-processing-model. Read the DOM tree, never flattened
//! rendering edges to a different Document or a shadow tree.

use super::{Dom, NodeData, NodeId, replace_lone_surrogates};
use rustc_hash::{FxHashMap, FxHashSet};
use std::rc::Rc;
use url::Url;

fn url_attribute(tag: &str) -> Option<&'static str> {
    match tag {
        "audio" | "embed" | "iframe" | "img" | "source" | "track" | "video" => Some("src"),
        "a" | "area" | "link" => Some("href"),
        "object" => Some("data"),
        _ => None,
    }
}

fn resolved(dom: &Dom, node: NodeId, attr: &str, base: &Url) -> Option<String> {
    let input = dom.get_attribute_ns(node, None, attr)?;
    crate::form_encoding::encoding_parse_dom_url(
        input,
        Some(base),
        dom.node_document_encoding(node),
    )
    .ok()
    .map(String::from)
}

impl Dom {
    /// A URL property is resolved at attribute assignment. Changing the
    /// document base later changes a hyperlink's *drag URL*, not its
    /// property value. Do not resolve or retain unrelated resources.
    pub(super) fn note_property_url(&mut self, node: NodeId, changed: Option<&str>) {
        let Some(attr) = self.tag_name(node).and_then(url_attribute) else {
            return;
        };
        if let Some(name) = changed {
            if name.eq_ignore_ascii_case(attr) {
                self.properties.microdata_urls.remove(&node);
            } else if !name.eq_ignore_ascii_case("itemprop") {
                return;
            }
        }
        if self.attr(node, "itemprop").is_none()
            || self.attr(node, attr).is_none()
            || !self.is_html_element(node)
            || self.properties.microdata_urls.contains_key(&node)
        {
            return;
        }
        let Some(document) = self.owner_document(node) else {
            return;
        };
        let Some(base) = self
            .properties
            .document_bases
            .get(&document)
            .or_else(|| self.doc_url())
        else {
            return;
        };
        let base = if changed.is_none() && document == self.document() {
            self.doc_url().unwrap_or(base).clone()
        } else {
            self.resource_base_url(node, base)
        };
        let value = resolved(self, node, attr, &base).unwrap_or_default();
        self.properties.microdata_urls.insert(node, value);
    }

    /// The optional selection contains the DOM start and end boundary
    /// points. An element drag has just one node, never its descendants.
    pub(crate) fn drag_data(
        &self,
        source: NodeId,
        selection: Option<[(NodeId, u32); 2]>,
        base: &Url,
    ) -> (String, String) {
        let mut data = Extractor::new(self, source, base);
        let nodes = if let Some(points) = selection {
            data.selected(points)
        } else {
            vec![source]
        };
        let mut urls = String::new();
        let mut items = String::from("{\"items\":[");
        for node in nodes {
            if !self.is_html_element(node) {
                continue;
            }
            let url = match self.tag_name(node) {
                Some("a") => resolved(self, node, "href", base),
                Some("img") => resolved(self, node, "src", base),
                _ => None,
            };
            if let Some(url) = url
                && urls.len().saturating_add(url.len()) < MAX_BYTES
            {
                if !urls.is_empty() {
                    urls.push_str("\r\n");
                }
                urls.push_str(&url);
            }
            if self.attr(node, "itemscope").is_some()
                && self.attr(node, "itemprop").is_none()
                && data.remaining != 0
                && items.len() < MAX_BYTES
            {
                if let Some(item) = data.item(node) {
                    if !items.ends_with('[') {
                        items.push(',');
                    }
                    items.push_str(&item);
                } else {
                    data.remaining = 0;
                }
            }
        }
        items.push_str("]}");
        (items, urls)
    }
}

// A graph of shared itemref properties can expand exponentially. Charge
// both visits and output, and bound native recursion independently.
const MAX_BYTES: usize = 16 * 1024 * 1024;
struct Tree<'a> {
    nodes: Vec<NodeId>,
    order: FxHashMap<NodeId, usize>,
    ids: FxHashMap<&'a str, NodeId>,
}
struct Extractor<'a> {
    dom: &'a Dom,
    base: &'a Url,
    root: NodeId,
    tree: Option<Tree<'a>>,
    path: Vec<NodeId>,
    remaining: usize,
    visits: usize,
}
impl<'a> Extractor<'a> {
    fn new(dom: &'a Dom, node: NodeId, base: &'a Url) -> Self {
        Self {
            dom,
            base,
            root: dom.tree_scope(node),
            tree: None,
            path: vec![],
            remaining: MAX_BYTES,
            visits: 1_000_000,
        }
    }
    fn tree(&mut self) -> &Tree<'a> {
        self.tree.get_or_insert_with(|| {
            let mut nodes = vec![self.root];
            let mut descendants = self.dom.descendants(self.root);
            while let Some(node) = descendants
                .next_skipping_children(|n| matches!(self.dom.node(n).data, NodeData::Document))
            {
                if !matches!(self.dom.node(node).data, NodeData::Document) {
                    nodes.push(node);
                }
            }
            let mut order = FxHashMap::default();
            let mut ids = FxHashMap::default();
            for (index, &node) in nodes.iter().enumerate() {
                order.insert(node, index);
                if let Some(id) = self.dom.get_attribute_ns(node, None, "id") {
                    ids.entry(id).or_insert(node);
                }
            }
            Tree { nodes, order, ids }
        })
    }
    /// DOM #concept-range-bp-position. A boundary in an element is
    /// before its child at offset, or past its entire subtree at length.
    fn selected(&mut self, [(start, a), (end, b)]: [(NodeId, u32); 2]) -> Vec<NodeId> {
        let dom = self.dom;
        let tree = self.tree();
        let boundary = |node, offset: u32, is_end: bool| -> Option<usize> {
            let index = *tree.order.get(&node)?;
            if matches!(dom.node(node).data, NodeData::Text(_) | NodeData::CData(_)) {
                return Some(index + usize::from(is_end));
            }
            if let Some(child) = dom.child_iter(node).nth(offset as usize) {
                return tree.order.get(&child).copied();
            }
            let mut item = node;
            loop {
                if let Some(next) = dom.node(item).next_sibling
                    && let Some(&i) = tree.order.get(&next)
                {
                    return Some(i);
                }
                let Some(parent) = dom
                    .node(item)
                    .parent
                    .filter(|id| tree.order.contains_key(id))
                else {
                    return Some(tree.nodes.len());
                };
                item = parent;
            }
        };
        let (Some(lo), Some(hi)) = (boundary(start, a, false), boundary(end, b, true)) else {
            return vec![];
        };
        let mut ancestors = FxHashSet::default();
        for n in [start, end] {
            let mut item = Some(n);
            while let Some(node) = item {
                if !ancestors.insert(node) {
                    break;
                }
                item = dom.node(node).parent;
            }
        }
        tree.nodes
            .iter()
            .enumerate()
            .filter_map(|(i, &node)| {
                ((lo..hi).contains(&i) || ancestors.contains(&node)).then_some(node)
            })
            .collect()
    }
    fn charge(&mut self, n: usize) -> Option<()> {
        self.remaining = self.remaining.checked_sub(n)?;
        Some(())
    }
    fn properties(&mut self, root: NodeId) -> Option<Vec<NodeId>> {
        let dom = self.dom;
        let mut seen = FxHashSet::default();
        seen.insert(root);
        let mut pending = dom.children(root);
        pending.reverse();
        let mut properties = vec![];
        let refs = dom.get_attribute_ns(root, None, "itemref");
        if let Some(refs) = refs {
            let tree = self.tree();
            pending.extend(
                refs.split_ascii_whitespace()
                    .filter_map(|id| tree.ids.get(id).copied()),
            );
        }
        while let Some(node) = pending.pop() {
            self.visits = self.visits.checked_sub(1)?;
            if dom.tag_name(node).is_none() || !seen.insert(node) {
                continue;
            }
            if !dom.is_html_element(node) || dom.get_attribute_ns(node, None, "itemscope").is_none()
            {
                let before = pending.len();
                pending.extend(dom.child_iter(node));
                pending[before..].reverse();
            }
            if dom.is_html_element(node) && dom.get_attribute_ns(node, None, "itemprop").is_some() {
                properties.push(node);
            }
        }
        if refs.is_some() {
            let tree = self.tree();
            properties.sort_unstable_by_key(|id| tree.order.get(id).copied());
        }
        Some(properties)
    }

    fn property_value(&self, node: NodeId) -> String {
        let dom = self.dom;
        let value = |name| {
            dom.get_attribute_ns(node, None, name)
                .unwrap_or("")
                .to_string()
        };
        match dom.tag_name(node).unwrap_or_default() {
            "meta" => value("content"),
            "meter" | "data" => value("value"),
            "time" => dom.get_attribute_ns(node, None, "datetime").map_or_else(
                || {
                    let mut text = String::new();
                    for child in dom.child_iter(node) {
                        if let NodeData::Text(s) | NodeData::CData(s) = &dom.node(child).data {
                            text.push_str(s);
                        }
                    }
                    text
                },
                str::to_owned,
            ),
            tag if url_attribute(tag).is_some() => dom
                .properties
                .microdata_urls
                .get(&node)
                .cloned()
                .unwrap_or_else(|| {
                    resolved(dom, node, url_attribute(tag).unwrap(), self.base).unwrap_or_default()
                }),
            _ => dom.text_content(node),
        }
    }

    fn item(&mut self, root: NodeId) -> Option<String> {
        if self.path.contains(&root) {
            return Some("\"ERROR\"".into());
        }
        if self.path.len() >= 128 {
            return None;
        }
        self.path.push(root);
        let dom = self.dom;
        let mut output = String::from("{");
        if let Some(types) = dom.get_attribute_ns(root, None, "itemtype") {
            let types = types.split_ascii_whitespace().collect::<Vec<_>>();
            if !types.is_empty() {
                output.push_str("\"type\":");
                output.push_str(&serde_json::to_string(&types).ok()?);
                output.push(',');
            }
        }
        if let Some(id) = resolved(dom, root, "itemid", self.base) {
            output.push_str("\"id\":");
            output.push_str(&serde_json::to_string(&id).ok()?);
            output.push(',');
        }
        output.push_str("\"properties\":{");
        self.charge(output.len())?;
        // Retain first occurrence order without losing duplicate values.
        let mut names: FxHashMap<&str, usize> = FxHashMap::default();
        let mut properties: Vec<(&str, Vec<Rc<str>>)> = Vec::new();
        for node in self.properties(root)? {
            let Some(attr) = dom.get_attribute_ns(node, None, "itemprop") else {
                continue;
            };
            let mut tokens = attr.split_ascii_whitespace().peekable();
            if tokens.peek().is_none() {
                continue;
            }
            let value: Rc<str> = if dom.get_attribute_ns(node, None, "itemscope").is_some() {
                self.item(node)?.into()
            } else {
                let value = self.property_value(node);
                serde_json::to_string(&replace_lone_surrogates(&value))
                    .ok()?
                    .into()
            };
            let mut seen = FxHashSet::default();
            for key in tokens {
                if !seen.insert(key) {
                    continue;
                }
                self.charge(key.len() + value.len() + 6)?;
                let index = *names.entry(key).or_insert_with(|| {
                    properties.push((key, Vec::new()));
                    properties.len() - 1
                });
                properties[index].1.push(value.clone());
            }
        }
        for (i, (key, values)) in properties.iter().enumerate() {
            if i != 0 {
                output.push(',');
            }
            output.push_str(&serde_json::to_string(key).ok()?);
            output.push_str(":[");
            for (j, value) in values.iter().enumerate() {
                if j != 0 {
                    output.push(',');
                }
                output.push_str(value);
            }
            output.push(']');
        }
        output.push_str("}}");
        self.path.pop();
        Some(output)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn drag_data_property_order_references_cycles_and_value_types() {
        let html = r#"<p id=related itemprop="name name alias">first</p>
            <section itemscope itemtype="https://example.test/Type other" itemid="p/1" itemref="related related missing" id=person>
            <b itemprop=name>second</b><time datetime="2024-02-29" itemprop=date>Thursday</time>
            <div itemprop="work job" itemscope id=book><a href="a b" itemprop=url>link</a>
            <meta itemprop=isbn content="5"><data itemprop=size value=10>ten</data>
            <span id=author itemprop=owner itemscope itemref=book></span></div></section>"#;
        let dom = Dom::parse_document(html);
        let base = Url::parse("https://example.test/root/").unwrap();
        let (json, urls) = dom.drag_data(dom.get_by_id("person").unwrap(), None, &base);
        assert_eq!(urls, "");
        let object: serde_json::Value = serde_json::from_str(&json).unwrap();
        let item = &object["items"][0];
        assert_eq!(
            item["type"],
            serde_json::json!(["https://example.test/Type", "other"])
        );
        assert_eq!(item["id"], "https://example.test/root/p/1");
        let p = &item["properties"];
        assert_eq!(p["name"], serde_json::json!(["first", "second"]));
        assert_eq!(p["alias"][0], "first");
        assert_eq!(p["date"][0], "2024-02-29");
        assert_eq!(p["work"], p["job"]);
        let book = &p["work"][0]["properties"];
        assert_eq!(book["url"][0], "https://example.test/root/a%20b");
        assert_eq!(book["isbn"][0], "5");
        assert_eq!(book["size"][0], "10");
        assert_eq!(book["owner"][0]["properties"]["work"][0], "ERROR");
    }

    #[test]
    fn drag_data_selection_includes_ancestors_and_uses_each_url_at_its_own_time() {
        let old = Url::parse("https://example.test/old/").unwrap();
        let next = Url::parse("https://example.test/new/").unwrap();
        let mut dom = Dom::parse_document(
            "<p itemscope id=item><a id=link itemprop=url href=before>one</a><img src=two><a href=three>3</a></p>",
        );
        dom.update_document_url(dom.document(), old);
        let link = dom.get_by_id("link").unwrap();
        dom.set_attr(link, "href", "one");
        dom.update_document_url(dom.document(), next.clone());
        let p = dom.get_by_id("item").unwrap();
        let text = dom.children(link)[0];
        let (json, urls) = dom.drag_data(text, Some([(text, 1), (p, 2)]), &next);
        assert_eq!(
            json,
            r#"{"items":[{"properties":{"url":["https://example.test/old/one"]}}]}"#
        );
        assert_eq!(
            urls,
            "https://example.test/new/one\r\nhttps://example.test/new/two"
        );
        let (json, urls) = dom.drag_data(link, None, &next);
        assert_eq!(json, r#"{"items":[]}"#);
        assert_eq!(urls, "https://example.test/new/one");
    }
}
