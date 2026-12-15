//! HTML #document-base-url, #fallback-base-url and #set-the-frozen-base-url
//! (WHATWG HTML c4aab9ee4477). Only the first HTML base with an href in the
//! node document participates. Its href getter still uses the live fallback.

use super::{Dom, NodeId};
use url::Url;

impl Dom {
    pub(crate) fn first_base_with(&self, document: NodeId, attribute: &str) -> Option<NodeId> {
        if !self.has_base_elements {
            return None;
        }
        self.descendants(document).find(|&node| {
            self.tag_name(node) == Some("base")
                && self.owner_document(node) == Some(document)
                && self.namespace_uri(node) == Some("http://www.w3.org/1999/xhtml")
                && self.get_attribute_ns(node, None, attribute).is_some()
        })
    }

    fn first_base_href(&self, document: NodeId) -> Option<NodeId> {
        if let Some((epoch, root, first)) = self.resource_base_element_cache.get()
            && epoch == self.epoch
            && root == document
        {
            return first;
        }
        let first = self.first_base_with(document, "href");
        self.resource_base_element_cache
            .set(Some((self.epoch, document, first)));
        first
    }

    /// Until the fallback changes the frozen result can be computed on demand.
    /// Snapshot it before a history rewrite, even if nobody read baseURI yet.
    /// This avoids rescanning large trees during parsing or ordinary insertion.
    pub(crate) fn base_for_document(&self, document: NodeId, fallback: &Url) -> Option<Url> {
        let base = self.first_base_href(document)?;
        if let Some((id, value)) = self.properties.frozen_bases.get(&document)
            && *id == base
        {
            return Some(value.clone());
        }
        Some(self.resolve_first_base(document, base, fallback))
    }

    fn resolve_first_base(&self, document: NodeId, base: NodeId, fallback: &Url) -> Url {
        let href = self
            .get_attribute_ns(base, None, "href")
            .unwrap_or_default();
        let href = super::replace_lone_surrogates(href);
        crate::form_encoding::encoding_parse_url(
            &href,
            Some(fallback),
            self.document_encoding(document),
        )
        .ok()
        .filter(|url| !matches!(url.scheme(), "data" | "javascript"))
        .unwrap_or_else(|| fallback.clone())
    }

    pub(crate) fn freeze_document_base(&mut self, document: NodeId, fallback: &Url) {
        if let Some(base) = self.first_base_href(document)
            && self
                .properties
                .frozen_bases
                .get(&document)
                .is_none_or(|(id, _)| *id != base)
        {
            let value = self.resolve_first_base(document, base, fallback);
            self.properties.frozen_bases.insert(document, (base, value));
        }
    }

    pub(super) fn before_base_removal(&mut self, root: NodeId) {
        if self.properties.frozen_bases.is_empty() {
            return;
        }
        let doc = self.nodes[root].owner_document;
        if let Some(&(winner, _)) = self.properties.frozen_bases.get(&doc)
            && self.is_host_including_inclusive_ancestor(root, winner)
        {
            self.properties.frozen_bases.remove(&doc);
        }
    }

    // An inserted subtree can take precedence over a frozen base. Do not
    // unfreeze it for later bases, foreign elements or unrelated mutations.
    pub(super) fn check_base_precedence(&mut self, document: NodeId) {
        if let Some(&(winner, _)) = self.properties.frozen_bases.get(&document)
            && self.first_base_with(document, "href") != Some(winner)
        {
            self.properties.frozen_bases.remove(&document);
        }
    }

    pub(super) fn reset_base_href(&mut self, id: NodeId, name: &str) -> bool {
        if self.properties.frozen_bases.is_empty()
            || !name.eq_ignore_ascii_case("href")
            || self.tag_name(id) != Some("base")
        {
            return false;
        }
        let doc = self.nodes[id].owner_document;
        if self
            .properties
            .frozen_bases
            .get(&doc)
            .is_some_and(|(winner, _)| *winner == id)
        {
            self.properties.frozen_bases.remove(&doc);
            return true;
        }
        false
    }

    pub(crate) fn resource_base_url(&self, id: NodeId, page_url: &Url) -> Url {
        let document = self.owner_document(id).unwrap_or(self.document());
        let fallback = self
            .properties
            .document_bases
            .get(&document)
            .unwrap_or(page_url);
        self.base_for_document(document, fallback)
            .unwrap_or_else(|| fallback.clone())
    }

    pub(crate) fn update_document_url(&mut self, document: NodeId, fallback: Url) {
        self.properties
            .document_bases
            .insert(document, fallback.clone());
        if document == self.document() {
            let base = self
                .base_for_document(document, &fallback)
                .unwrap_or(fallback);
            self.set_doc_url(Some(base));
        } else if let Some(frame) = self.frame_owner(document) {
            self.properties.document_bases.insert(frame, fallback);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn frozen_base_survives_rewrites_until_a_first_base_transition() {
        let page = Url::parse("https://example.test/old/page.html").unwrap();
        let next = Url::parse("https://example.test/new/page.html").unwrap();
        let mut dom = Dom::parse_document(
            "<head><base target=other><base href='assets/' id=a><base href='other/' id=b></head><body><a id=x></a>",
        );
        let doc = dom.document();
        let a = dom.get_by_id("a").unwrap();
        let b = dom.get_by_id("b").unwrap();
        let head = dom.node(a).parent.unwrap();
        let x = dom.get_by_id("x").unwrap();
        dom.freeze_document_base(doc, &page);
        dom.update_document_url(doc, next.clone());
        let path = |dom: &Dom| dom.resource_base_url(x, &next).path().to_owned();
        assert_eq!(path(&dom), "/old/assets/");
        dom.set_attr(b, "href", "later/");
        assert_eq!(path(&dom), "/old/assets/");
        dom.insert_before(head, b, Some(a));
        dom.detach(b);
        assert_eq!(path(&dom), "/new/assets/");
        dom.freeze_document_base(doc, &next);
        dom.update_document_url(doc, page.clone());
        dom.set_attr(a, "href", "assets/");
        assert_eq!(path(&dom), "/old/assets/");
    }

    #[test]
    fn invalid_first_base_blocks_later_candidates_and_queries_use_document_encoding() {
        let page = Url::parse("https://example.test/x").unwrap();
        let mut dom =
            Dom::parse_document("<base id=f href='data:/,bad'><base href='https://other.test/'>");
        let doc = dom.document();
        let f = dom.get_by_id("f").unwrap();
        for href in ["data:/,bad", "javaScript:/bad", "https://["] {
            dom.set_attr(f, "href", href);
            assert_eq!(dom.resource_base_url(doc, &page), page);
        }
        dom.set_document_encoding(doc, encoding_rs::WINDOWS_1252);
        dom.set_attr(f, "href", "?é");
        assert_eq!(dom.resource_base_url(doc, &page).query(), Some("%E9"));
        dom.remove_attr(f, "href");
        assert_eq!(
            dom.resource_base_url(doc, &page).host_str(),
            Some("other.test")
        );
    }
}
