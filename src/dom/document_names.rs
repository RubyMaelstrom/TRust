//! HTML #dom-document-nameditem (whatwg/html c4aab9ee4477). Keep a
//! per-Document tree-order index of node identities. Checking whether a name
//! exists must not construct a JS wrapper, run script, or pin an old subtree.
use super::{Dom, NodeId};
use rustc_hash::FxHashMap;
use std::sync::Arc;

#[derive(Default)]
pub(in crate::dom) struct Names {
    order: Vec<Arc<str>>,
    items: FxHashMap<Arc<str>, Vec<NodeId>>,
}

impl Names {
    pub(in crate::dom) fn retained_bytes(&self) -> usize {
        self.order.capacity() * size_of::<Arc<str>>()
            + self.items.capacity() * size_of::<(Arc<str>, Vec<NodeId>)>()
            + self
                .items
                .iter()
                .map(|(name, ids)| name.len() + ids.capacity() * size_of::<NodeId>())
                .sum::<usize>()
    }

    fn add(&mut self, name: &str, node: NodeId) {
        if name.is_empty() {
            return;
        }
        if let Some(items) = self.items.get_mut(name) {
            items.push(node);
        } else {
            let key: Arc<str> = name.into();
            self.order.push(key.clone());
            self.items.insert(key, vec![node]);
        }
    }
}

impl Dom {
    fn named_element(&self, node: NodeId) -> Option<(&str, &str)> {
        let tag = self.tag_name(node)?;
        if !matches!(tag, "embed" | "form" | "iframe" | "img" | "object")
            || self.namespace_uri(node) != Some("http://www.w3.org/1999/xhtml")
        {
            return None;
        }
        let name = self.get_attribute_ns(node, None, "name").unwrap_or("");
        let id = if tag == "object" || (tag == "img" && !name.is_empty()) {
            self.get_attribute_ns(node, None, "id").unwrap_or("")
        } else {
            ""
        };
        (!id.is_empty() || !name.is_empty()).then_some((id, name))
    }

    pub(super) fn invalidate_document_names_in(&mut self, changed: &[NodeId]) {
        if self.properties.document_names.get_mut().is_empty() {
            return;
        }
        if changed.is_empty() {
            self.properties.document_names.get_mut().clear();
            return;
        }
        for &root in changed {
            let Some(document) = self.owner_document(root) else {
                continue;
            };
            if self
                .properties
                .document_names
                .get_mut()
                .contains_key(&document)
                && std::iter::once(root)
                    .chain(self.descendants(root))
                    .any(|node| self.named_element(node).is_some())
            {
                self.properties.document_names.get_mut().remove(&document);
            }
        }
    }

    pub(super) fn invalidate_document_name_attribute(&mut self, id: NodeId, attr: &str) {
        if self.properties.document_names.get_mut().is_empty() {
            return;
        }
        let candidate = match self.tag_name(id) {
            Some("img" | "object") => true,
            Some("form" | "iframe" | "embed") => attr.eq_ignore_ascii_case("name"),
            _ => false,
        };
        if candidate && let Some(doc) = self.owner_document(id) {
            self.properties.document_names.get_mut().remove(&doc);
        }
    }

    fn with_document_names<T>(&self, doc: NodeId, read: impl FnOnce(&Names) -> T) -> T {
        if let Some(names) = self.properties.document_names.borrow().get(&doc) {
            return read(names);
        }
        let mut names = Names::default();
        for node in self.descendants(doc) {
            if let Some((id, name)) = self.named_element(node)
                && self.tree_scope(node) == doc
            {
                names.add(id, node);
                if name != id {
                    names.add(name, node);
                }
            }
        }
        let result = read(&names);
        self.properties
            .document_names
            .borrow_mut()
            .insert(doc, names);
        result
    }

    pub(crate) fn document_supports_name(&self, doc: NodeId, name: &str) -> bool {
        !name.is_empty() && self.with_document_names(doc, |names| names.items.contains_key(name))
    }
    pub(crate) fn document_names(&self, doc: NodeId) -> Vec<String> {
        self.with_document_names(doc, |names| {
            names.order.iter().map(ToString::to_string).collect()
        })
    }
    pub(crate) fn document_named_items(&self, doc: NodeId, name: &str) -> Vec<NodeId> {
        self.with_document_names(doc, |names| {
            names.items.get(name).cloned().unwrap_or_default()
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn document_named_membership_is_independent_of_window_and_all() {
        let mut dom = Dom::parse_document(
            "<div id=other></div><form name=n id=ignored></form><img id=pic><object id=obj name=n></object><img name=n id=n><iframe name=child></iframe><template><form name=t></form></template>",
        );
        let doc = dom.document();
        assert_eq!(dom.document_names(doc), ["n", "obj", "child"]);
        assert_eq!(dom.document_named_items(doc, "n").len(), 3);
        let img = dom.get_by_id("pic").unwrap();
        dom.set_attr(img, "name", "photo");
        assert_eq!(
            dom.document_names(doc),
            ["n", "pic", "photo", "obj", "child"]
        );
        dom.set_attr(img, "name", "");
        assert!(!dom.document_supports_name(doc, "pic"));
        dom.set_attr(img, "name", "n");
        let form = dom.get_by_id("ignored").unwrap();
        dom.insert_before(dom.node(form).parent.unwrap(), img, Some(form));
        assert_eq!(dom.document_named_items(doc, "n")[..2], [img, form]);
        dom.detach(img);
        assert_eq!(dom.document_names(doc), ["n", "obj", "child"]);
    }
}
