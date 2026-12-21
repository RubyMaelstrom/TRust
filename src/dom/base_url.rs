//! HTML #document-base-url, #fallback-base-url and #set-the-frozen-base-url
//! (WHATWG HTML c4aab9ee4477). Only the first HTML base with an href in the
//! node document participates. Its href getter still uses the live fallback.

use super::{Dom, NodeId};
use crate::http::embedding::ContentPolicy;
use url::Url;

/// #set-the-frozen-base-url. A failed or prohibited href freezes the
/// fallback but skips "respond to base URL changes". A successful href
/// which resolves to that very same URL still runs those steps.
#[derive(Clone)]
pub(crate) struct FrozenBase {
    pub node: NodeId,
    pub url: Url,
    pub accepted: bool,
}

impl Dom {
    // HTML #attr-meta-http-equiv-content-security-policy takes a snapshot at
    // insertion. Removing or modifying the meta element cannot relax it.
    pub(super) fn note_content_policy_meta(&mut self, node: NodeId) {
        if !self
            .attr(node, "http-equiv")
            .is_some_and(|s| s.eq_ignore_ascii_case("content-security-policy"))
            || self.namespace_uri(node) != Some("http://www.w3.org/1999/xhtml")
            || !self.nodes[node].parent.is_some_and(|p| {
                self.tag_name(p) == Some("head")
                    && self.namespace_uri(p) == Some("http://www.w3.org/1999/xhtml")
            })
        {
            return;
        }
        let doc = self.nodes[node].owner_document;
        if self.tree_scope(node) != doc {
            return;
        }
        let Some(policy) = self.attr(node, "content").and_then(ContentPolicy::meta) else {
            return;
        };
        if self
            .properties
            .content_policies
            .get(&doc)
            .is_some_and(|policies| policies.contains(&policy))
        {
            return;
        }
        // A policy takes effect prospectively. A previously frozen base is
        // not reconsidered until the first base or its href changes.
        if self.has_base_elements
            && let Some(fallback) = self
                .properties
                .document_bases
                .get(&doc)
                .or(self.doc_url.as_ref())
                .cloned()
            && let Some(first) = self.first_base_href(doc)
            && self.descendants(doc).find(|&n| n == first || n == node) == Some(first)
        {
            self.freeze_document_base(doc, &fallback);
        }
        self.properties
            .content_policies
            .entry(doc)
            .or_default()
            .push(policy);
    }

    /// Fetch #main-fetch and CSP3 #img-src-pre-request apply even when
    /// a presentation consumer can decode the entire resource locally.
    /// HTML's URL base can be cross-origin. Match against the document
    /// URL, independently of any base element.
    pub(crate) fn image_permitted(&self, node: NodeId, source: &str) -> bool {
        if source.starts_with("blob:")
            && let Some(state) = self.properties.frozen_images.0.as_deref()
            && !state.clients.is_empty()
        {
            // Reading a previously fetched image or resolving a URL for
            // the first time must use the owning frame's original client.
            // The top-level Document cannot lend its grant to a child.
            let mut current = Some(node);
            let mut document = state.top;
            while let Some(id) = current {
                if let Some(value) = self.internal_marker(id, "data-trust-frame-root") {
                    let Ok(original) = value.parse::<NodeId>() else {
                        return false;
                    };
                    document = original;
                    break;
                }
                current = self.parent_composed(id);
            }
            if let Some((origin, policies)) = state.policies.get(&document)
                && !Self::matches_image_source(policies.iter(), source, origin)
            {
                return false;
            }
            return state
                .clients
                .get(&document)
                .is_some_and(|c| c.permits(document, source));
        }
        if !self.image_policy_permits(node, source) {
            return false;
        }
        if !source.starts_with("blob:") || self.properties.blob_images.is_empty() {
            return true;
        }
        let document = self.owner_document(node).unwrap_or_else(|| self.document());
        self.properties
            .blob_images
            .get(&document)
            .is_some_and(|client| client.permits(document, source))
    }

    pub(crate) fn set_blob_image_client(
        &mut self,
        document: NodeId,
        client: crate::page_images::BlobClient,
    ) {
        self.properties.blob_images.insert(document, client);
    }

    fn image_policy_permits(&self, node: NodeId, source: &str) -> bool {
        if self.properties.content_policies.is_empty() {
            return true;
        }
        let document = self.owner_document(node).unwrap_or_else(|| self.document());
        let Some(policies) = self.properties.content_policies.get(&document) else {
            return true;
        };
        let mut applicable = policies
            .iter()
            .filter(|p| !p.report_only && p.controls_images())
            .peekable();
        if applicable.peek().is_none() {
            return true;
        }
        let origin = self
            .properties
            .document_bases
            .get(&document)
            .or(self.doc_url.as_ref())
            .map_or_else(url::Origin::new_opaque, Url::origin);
        Self::matches_image_source(applicable, source, &origin)
    }

    fn matches_image_source<'a>(
        mut applicable: impl Iterator<Item = &'a ContentPolicy>,
        source: &str,
        origin: &url::Origin,
    ) -> bool {
        // The data: payload cannot affect source-expression matching.
        // Avoid reparsing or copying a large base64 string on every paint.
        let source = if source.starts_with("data:") {
            "data:,"
        } else {
            source
        };
        let Ok(url) = Url::parse(source) else {
            return false;
        };
        applicable.all(|p| {
            p.permits_resource(
                crate::http::script_policy::Directive::Image,
                &url,
                origin,
                false,
            )
        })
    }

    // CSP3 #img-src-pre-request and #img-src-post-request on a
    // response already held for the current document.
    pub(super) fn image_path_permitted(&self, node: NodeId, urls: &[Url]) -> bool {
        if urls.is_empty() || self.properties.content_policies.is_empty() {
            return true;
        }
        let document = self.owner_document(node).unwrap_or_else(|| self.document());
        let origin = self
            .properties
            .document_bases
            .get(&document)
            .or(self.doc_url.as_ref())
            .map_or_else(url::Origin::new_opaque, Url::origin);
        self.content_policies(node)
            .iter()
            .filter(|p| !p.report_only && p.controls_images())
            .all(|p| {
                urls.iter().enumerate().all(|(i, url)| {
                    p.permits_resource(
                        crate::http::script_policy::Directive::Image,
                        url,
                        &origin,
                        i != 0,
                    )
                })
            })
    }

    /// The serialized presentation already contains approved declarations.
    /// Preserve image checks through frontend-only relayout without treating
    /// those declarations as new author style attribute writes.
    pub(crate) fn restore_presentation_policy(&mut self, origin: &Url, policies: &[ContentPolicy]) {
        if policies.is_empty() {
            return;
        }
        let document = self.document();
        self.properties
            .content_policies
            .insert(document, policies.to_vec());
        self.properties
            .document_bases
            .insert(document, origin.clone());
    }

    pub(crate) fn content_policies(&self, node: NodeId) -> &[ContentPolicy] {
        self.properties
            .content_policies
            .get(&self.nodes[node].owner_document)
            .map_or(&[], Vec::as_slice)
    }

    pub(crate) fn add_content_policies(&mut self, document: NodeId, policies: Vec<ContentPolicy>) {
        if !policies.is_empty() {
            let hide_nonces = policies.iter().any(|p| p.header);
            self.properties
                .content_policies
                .entry(document)
                .or_default()
                .extend(policies);
            if self.nodes[document].first_child.is_some() {
                self.apply_initial_style_policy(document);
            }
            // Prebuilt parser documents already contain their elements.
            // A live parser hides each nonce at the insertion boundary.
            if hide_nonces && self.nodes[document].first_child.is_some() {
                for node in self.shadow_including_subtree(document) {
                    if self.owner_document(node) == Some(document) {
                        self.hide_nonce(node);
                    }
                }
            }
        }
    }

    pub(crate) fn inherited_content_policies(&self, frame: NodeId) -> Vec<ContentPolicy> {
        self.properties
            .content_policies
            .get(&self.nodes[frame].owner_document)
            .cloned()
            .unwrap_or_default()
    }

    pub(crate) fn read_base_url(
        &mut self,
        document: NodeId,
        fallback: &Url,
    ) -> (Option<FrozenBase>, Vec<ContentPolicy>) {
        if !self.properties.content_policies.contains_key(&document)
            || self.properties.frozen_bases.contains_key(&document)
        {
            return (self.base_record(document, fallback), Vec::new());
        }
        let Some(first) = self.first_base_href(document) else {
            return (None, Vec::new());
        };
        let mut reports = Vec::new();
        let base = self.resolve_first_base(document, first, fallback, Some(&mut reports));
        self.properties.frozen_bases.insert(document, base.clone());
        (Some(base), reports)
    }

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
        self.base_record(document, fallback).map(|base| base.url)
    }

    fn base_record(&self, document: NodeId, fallback: &Url) -> Option<FrozenBase> {
        let base = self.first_base_href(document)?;
        if let Some(value) = self.properties.frozen_bases.get(&document)
            && value.node == base
        {
            return Some(value.clone());
        }
        Some(self.resolve_first_base(document, base, fallback, None))
    }

    fn resolve_first_base(
        &self,
        document: NodeId,
        base: NodeId,
        fallback: &Url,
        mut reports: Option<&mut Vec<ContentPolicy>>,
    ) -> FrozenBase {
        let href = self
            .get_attribute_ns(base, None, "href")
            .unwrap_or_default();
        let parsed = crate::form_encoding::encoding_parse_dom_url(
            href,
            Some(fallback),
            self.document_encoding(document),
        )
        .ok()
        .filter(|url| !matches!(url.scheme(), "data" | "javascript"))
        .filter(|url| {
            let Some(list) = self.properties.content_policies.get(&document) else {
                return true;
            };
            let origin = self
                .properties
                .document_bases
                .get(&document)
                .unwrap_or(fallback)
                .origin();
            for policy in list {
                if !policy.permits(url, &origin) {
                    if let Some(queue) = reports.as_mut() {
                        queue.push(policy.clone());
                    }
                    if !policy.report_only {
                        return false;
                    }
                }
            }
            true
        });
        FrozenBase {
            node: base,
            accepted: parsed.is_some(),
            url: parsed.unwrap_or_else(|| fallback.clone()),
        }
    }

    pub(crate) fn freeze_document_base(&mut self, document: NodeId, fallback: &Url) {
        if let Some(base) = self.first_base_href(document)
            && self
                .properties
                .frozen_bases
                .get(&document)
                .is_none_or(|value| value.node != base)
        {
            let value = self.resolve_first_base(document, base, fallback, None);
            self.properties.frozen_bases.insert(document, value);
        }
    }

    pub(super) fn before_base_removal(&mut self, root: NodeId) {
        if self.properties.frozen_bases.is_empty() {
            return;
        }
        let doc = self.nodes[root].owner_document;
        if let Some(winner) = self.properties.frozen_bases.get(&doc)
            && self.is_host_including_inclusive_ancestor(root, winner.node)
        {
            self.properties.frozen_bases.remove(&doc);
        }
    }

    // An inserted subtree can take precedence over a frozen base. Do not
    // unfreeze it for later bases, foreign elements or unrelated mutations.
    pub(super) fn check_base_precedence(&mut self, document: NodeId) {
        if let Some(winner) = self.properties.frozen_bases.get(&document)
            && self.first_base_with(document, "href") != Some(winner.node)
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
            .is_some_and(|winner| winner.node == id)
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
    fn frozen_blob_images_retain_each_document_access_and_policy_after_flattening() {
        use crate::blob_url_store::Access;
        use crate::page_images::{BlobClient, PageImages};
        use std::sync::Arc;
        let mut dom = Dom::parse_document(
            "<body><i id=top></i><iframe id=one></iframe><iframe id=two></iframe><iframe id=three></iframe>",
        );
        dom.enable_live_image_requests();
        let store = crate::js::BlobMap::default();
        let images = Arc::new(PageImages::default());
        let source = "blob:https://images.example/token";
        store.add_bytes(source, vec![1, 2, 3], "image/png");
        let owner = Url::parse("https://images.example/").unwrap().origin();
        let client = |origin: &url::Origin| BlobClient {
            store: Arc::downgrade(&store),
            images: Arc::downgrade(&images),
            access: Access::new(origin, None),
        };
        let root = dom.document();
        dom.set_blob_image_client(root, client(&owner));
        for (id, origin) in [
            ("one", owner.clone()),
            ("two", url::Origin::new_opaque()),
            ("three", owner.clone()),
        ] {
            let frame = dom.get_by_id(id).unwrap();
            dom.install_frame_document(frame,&format!(
                "<body><div data-trust-frame-root='{root}'><span id='in-{id}'>example</span></div></body>"
            ),"about:srcdoc").unwrap();
            let doc = dom.frame_document(frame).unwrap();
            dom.set_blob_image_client(doc, client(&origin));
            if id == "three" {
                dom.add_content_policies(
                    doc,
                    vec![crate::http::embedding::ContentPolicy::meta("img-src 'none'").unwrap()],
                );
            }
        }
        let saved = dom.freeze_svg_images();
        let plain = dom.serialize(root);
        let live = dom.serialize_live(root, &Default::default());
        drop(dom);
        for markup in [plain, live] {
            let mut copy = Dom::parse_document(&markup);
            copy.restore_svg_images(&saved);
            let allowed = |name: &str| copy.image_permitted(copy.get_by_id(name).unwrap(), source);
            assert!(allowed("top"));
            assert!(allowed("in-one"), "{markup}");
            assert!(!allowed("in-two"), "{markup}");
            assert!(!allowed("in-three"), "{markup}");
        }
    }

    #[test]
    fn parsed_base_urls_percent_encode_the_referenced_scalars_once() {
        let page = Url::parse("https://example.test/a/").unwrap();
        let mut dom = Dom::parse_document("<base href='\u{10f800}&#x10fffe;&#1114111;/'>");
        let doc = dom.document();
        assert_eq!(
            dom.resource_base_url(doc, &page).as_str(),
            "https://example.test/a/%F4%8F%A0%80%F4%8F%BF%BE%F4%8F%BF%BF/"
        );
        dom.freeze_document_base(doc, &page);
        let element = dom.first_base_href(doc).unwrap();
        dom.set_attr(element, "href", "\u{10f800}/"); // one unpaired DOM unit
        assert_eq!(
            dom.resource_base_url(doc, &page).as_str(),
            "https://example.test/a/%EF%BF%BD/"
        );
    }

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
