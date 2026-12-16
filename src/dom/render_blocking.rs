//! WHATWG HTML #render-blocking-mechanism and #link-type-expect
//! (c4aab9ee4477). Membership is determined at insertion or request
//! setup, while a document may still admit blockers. A later body
//! prevents additions, but does not release existing blockers.
use super::{Dom, NodeId};
use rustc_hash::FxHashMap;
use std::cell::RefCell;
use std::time::{Duration, Instant};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Resource {
    Script,
    Stylesheet(u64),
    Style,
}

#[derive(Clone)]
struct Hold {
    document: NodeId,
    // A link may also fetch a stylesheet. Either reason is sufficient.
    expect: bool,
    resource: Option<(Resource, bool)>, // request and implicit blocking
}

#[derive(Default, Clone)]
pub(super) struct Blockers {
    holds: RefCell<FxHashMap<NodeId, Hold>>,
    deadlines: FxHashMap<NodeId, Instant>,
}

impl Blockers {
    pub(super) fn retained_bytes(&self) -> usize {
        self.holds
            .try_borrow()
            .map_or(0, |m| m.capacity() * std::mem::size_of::<(NodeId, Hold)>())
            + self.deadlines.capacity() * std::mem::size_of::<(NodeId, Instant)>()
    }

    pub(super) fn forget(&mut self, node: NodeId) {
        self.holds.get_mut().remove(&node);
        self.deadlines.remove(&node);
    }
}

impl Dom {
    /// #render-blocked permits a UA timeout. Keep one absolute
    /// deadline per active parser generation. Do not rearm it when
    /// a page changes a link, polls a timer or adds a new blocker.
    pub(crate) fn begin_render_blocking(&mut self, document: NodeId) {
        self.render_blockers
            .holds
            .get_mut()
            .retain(|_, h| h.document != document);
        self.render_blockers
            .deadlines
            .insert(document, Instant::now() + Duration::from_secs(10));
    }

    pub(crate) fn render_blocking_limit(&self, document: NodeId) -> Option<Instant> {
        self.render_blockers
            .deadlines
            .get(&document)
            .copied()
            .filter(|at| *at > Instant::now())
    }

    pub(crate) fn allows_render_blocking(&self, document: NodeId) -> bool {
        self.document_content_type(document) == "text/html"
            && self
                .child_iter(document)
                .find(|&node| self.tag_name(node).is_some())
                .filter(|&node| self.is_html_element(node) && self.tag_name(node) == Some("html"))
                .is_none_or(|html| {
                    !self.child_iter(html).any(|id| {
                        matches!(self.tag_name(id), Some("body" | "frameset"))
                            && self.is_html_element(id)
                    })
                })
    }

    /// Record this specific request, so a superseded response cannot
    /// release the replacement. The caller has checked eligibility.
    pub(crate) fn block_render_resource(&self, node: NodeId, resource: Resource, implicit: bool) {
        let Some(document) = self.owner_document(node) else {
            return;
        };
        self.render_blockers
            .holds
            .borrow_mut()
            .entry(node)
            .or_insert(Hold {
                document,
                expect: false,
                resource: None,
            })
            .resource = Some((resource, implicit));
    }

    pub(crate) fn render_style_version(&self, node: NodeId) -> Option<u64> {
        matches!(
            self.render_blockers.holds.borrow().get(&node)?.resource,
            Some((Resource::Style, _))
        )
        .then(|| self.cssom_sheet_version(node))
        .flatten()
    }

    pub(crate) fn has_render_style(&self, document: NodeId) -> bool {
        self.render_blockers
            .holds
            .borrow()
            .values()
            .any(|h| h.document == document && matches!(h.resource, Some((Resource::Style, _))))
    }

    pub(crate) fn unblock_render_resource(&self, node: NodeId, resource: Resource) {
        let mut set = self.render_blockers.holds.borrow_mut();
        if let Some(hold) = set.get_mut(&node)
            && hold.resource.is_some_and(|(r, _)| r == resource)
        {
            hold.resource = None;
            if !hold.expect {
                set.remove(&node);
            }
        }
    }

    pub(super) fn remove_disconnected_blockers(&self) {
        if !self.render_blockers.holds.borrow().is_empty() {
            self.render_blockers.holds.borrow_mut().retain(|&id, h| {
                self.owner_document(id) == Some(h.document) && self.is_connected(id)
            });
        }
    }

    fn creates_expect(&self, node: NodeId) -> bool {
        self.attr(node, "href").is_some_and(|s| !s.is_empty())
            && self.attr(node, "rel").is_some_and(|rels| {
                rels.split_ascii_whitespace()
                    .any(|token| token.eq_ignore_ascii_case("expect"))
            })
            && crate::js::has_render_token(self, node)
            && self.is_html_element(node)
            && self.is_connected(node)
            && self
                .attr(node, "media")
                .is_none_or(|m| m.is_empty() || self.media_matches_for(node, m))
    }

    pub(super) fn render_attribute_changed(&self, node: NodeId, name: &str) {
        if name == "blocking" && !crate::js::has_render_token(self, node) {
            let mut set = self.render_blockers.holds.borrow_mut();
            if let Some(hold) = set.get_mut(&node) {
                hold.expect = false;
                if !hold.resource.is_some_and(|(_, implicit)| implicit) {
                    set.remove(&node);
                }
            }
        }
        if matches!(name, "rel" | "href" | "blocking" | "media")
            && self.tag_name(node) == Some("link")
        {
            self.process_render_link(node);
        }
    }

    pub(crate) fn process_render_link(&self, node: NodeId) {
        let Some(document) = self.owner_document(node) else {
            return;
        };
        let can_wait = self.render_blockers.deadlines.contains_key(&document)
            && self.creates_expect(node)
            && self.expect_url(node, document).is_some();
        let mut set = self.render_blockers.holds.borrow_mut();
        if !can_wait {
            if let Some(hold) = set.get_mut(&node) {
                hold.expect = false;
                if hold.resource.is_none() {
                    set.remove(&node);
                }
            }
        } else if self.allows_render_blocking(document) {
            set.entry(node)
                .or_insert(Hold {
                    document,
                    expect: true,
                    resource: None,
                })
                .expect = true;
        }
    }

    fn expect_url(&self, node: NodeId, document: NodeId) -> Option<url::Url> {
        let current = self
            .properties
            .document_bases
            .get(&document)
            .or(self.doc_url.as_ref())?;
        let base = self.resource_base_url(node, current);
        let url = crate::form_encoding::encoding_parse_dom_url(
            self.attr(node, "href")?,
            Some(&base),
            self.document_encoding(document),
        )
        .ok()?;
        crate::fragment::same_document(current, &url).then_some(url)
    }

    /// HTML #finish-parsing-the-children. A script in the next
    /// token can change the ID before there is a rendering opportunity.
    /// Release an already satisfied link irrevocably at the pop. Other
    /// matches may still be on the stack and must wait for their own pop.
    pub(super) fn finish_render_target(&self, node: NodeId) {
        if self.render_blockers.holds.borrow().is_empty() {
            return;
        }
        let id = self.attr(node, "id").filter(|s| !s.is_empty());
        let name = (self.tag_name(node) == Some("a") && self.is_html_element(node))
            .then(|| self.attr(node, "name"))
            .flatten()
            .filter(|s| !s.is_empty());
        if id.is_none() && name.is_none() {
            return;
        }
        let Some(doc) = self.owner_document(node) else {
            return;
        };
        if self
            .render_blockers
            .holds
            .borrow()
            .iter()
            .any(|(&link, h)| {
                h.document == doc
                    && h.expect
                    && self
                        .expect_url(link, doc)
                        .and_then(|url| {
                            url.fragment().map(|f| {
                                let matches =
                                    |value: &str| Some(value) == id || Some(value) == name;
                                matches(f)
                                    || (f.contains('%') && matches(&crate::fragment::decode(f)))
                            })
                        })
                        .unwrap_or(false)
            })
        {
            self.has_render_blocker(doc, true, |other| other != node, |_, _| true);
        }
    }

    /// #process-internal-resource-links, immediately before a rendering
    /// opportunity. Share one tree-order index across all outstanding
    /// links. A target on the parser stack is still being built, even
    /// when it is already discoverable by a script in the document.
    pub(crate) fn has_render_blocker(
        &self,
        document: NodeId,
        loading: bool,
        open: impl Fn(NodeId) -> bool,
        pending: impl Fn(NodeId, Resource) -> bool,
    ) -> bool {
        let mut set = self.render_blockers.holds.borrow_mut();
        let mut targets = None;
        let mut blocked = false;
        set.retain(|&node, h| {
            if h.document != document {
                return true;
            }
            if self.owner_document(node) != Some(document) || !self.is_connected(node) {
                return false;
            }
            if h.expect {
                h.expect = loading
                    && self.creates_expect(node)
                    && self.expect_url(node, document).is_some_and(|url| {
                        let Some(fragment) = url.fragment().filter(|f| !f.is_empty()) else {
                            return true;
                        };
                        let targets = targets
                            .get_or_insert_with(|| crate::fragment::targets_in(self, document));
                        // A missing target, #, and the non-element top fallback
                        // all wait for the parser to reach the end.
                        crate::fragment::position(fragment, targets, document)
                            .is_none_or(|id| id == document || open(id))
                    });
            }
            if let Some((resource, implicit)) = h.resource
                && ((!implicit && !crate::js::has_render_token(self, node))
                    || !pending(node, resource))
            {
                h.resource = None;
            }
            let keep = h.expect || h.resource.is_some();
            blocked |= keep;
            keep
        });
        blocked
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn head() -> (Dom, NodeId, NodeId) {
        let mut dom = Dom::new();
        let document = dom.document();
        dom.update_document_url(
            document,
            url::Url::parse("https://example.test/page.html?q=1").unwrap(),
        );
        dom.begin_render_blocking(document);
        let html = dom.create_element("html");
        let head = dom.create_element("head");
        dom.append(document, html);
        dom.append(html, head);
        (dom, html, head)
    }

    fn expect(dom: &mut Dom, head: NodeId, href: &str) -> NodeId {
        let link = dom.create_element("link");
        dom.set_attr(link, "rel", "alternate ExPeCt");
        dom.set_attr(link, "blocking", "other RENDER");
        dom.set_attr(link, "href", href);
        dom.append(head, link);
        link
    }

    fn waiting(dom: &Dom, open: Option<NodeId>) -> bool {
        dom.has_render_blocker(dom.document(), true, |node| Some(node) == open, |_, _| true)
    }

    #[test]
    fn expect_selects_a_same_document_fragment_and_waits_for_its_end_tag() {
        let (mut dom, html, h) = head();
        let outside = expect(&mut dom, h, "page.html#x");
        assert!(
            !waiting(&dom, None),
            "the query participates in the comparison"
        );
        dom.set_attr(outside, "href", "page.html?q=1#caf%C3%A9");
        assert!(waiting(&dom, None));
        let body = dom.create_element("body");
        dom.append(html, body);
        let target = dom.create_element("a");
        dom.set_attr(target, "name", "café");
        assert!(waiting(&dom, None), "not in the document tree");
        dom.append(body, target);
        assert!(waiting(&dom, Some(target)));
        let div = dom.create_element("div");
        dom.set_attr(div, "id", "café");
        dom.append(body, div);
        assert!(waiting(&dom, Some(div)), "IDs win over earlier names");
        assert!(!waiting(&dom, None));
        dom.detach(div);
        dom.detach(target);
        assert!(!waiting(&dom, None), "a released link stays released");
        expect(&mut dom, h, "#missing");
        assert!(!waiting(&dom, None), "a body prevents admission");
    }

    #[test]
    fn parsing_the_target_is_irreversible_even_when_the_next_script_renames_it() {
        let (mut dom, html, h) = head();
        expect(&mut dom, h, "#first");
        let body = dom.create_element("body");
        dom.append(html, body);
        let target = dom.create_element("div");
        dom.set_attr(target, "id", "first");
        dom.append(body, target);
        assert!(waiting(&dom, Some(target)));
        dom.finish_render_target(target);
        dom.set_attr(target, "id", "changed");
        assert!(!waiting(&dom, None));
    }

    #[test]
    fn expect_updates_membership_and_top_waits_for_interactive() {
        let (mut dom, html, h) = head();
        let one = expect(&mut dom, h, "#");
        let two = expect(&mut dom, h, "#top");
        assert!(waiting(&dom, None));
        dom.set_attr(one, "media", "not all");
        dom.remove_attr(two, "blocking");
        assert!(!waiting(&dom, None));
        dom.remove_attr(one, "media");
        dom.set_attr(two, "blocking", "render");
        let body = dom.create_element("body");
        dom.append(html, body);
        dom.detach(one);
        assert!(waiting(&dom, None));
        dom.set_attr(two, "href", "https://other.test/#top");
        assert!(!waiting(&dom, None));
        dom.detach(body);
        dom.set_attr(two, "href", "#top");
        assert!(waiting(&dom, None));
        assert!(!dom.has_render_blocker(dom.document(), false, |_| false, |_, _| true));
    }

    #[test]
    fn render_resource_replacement_survives_stale_completions_and_independent_link_changes() {
        let (mut dom, _, h) = head();
        let link = expect(&mut dom, h, "#pending");
        dom.block_render_resource(link, Resource::Stylesheet(1), true);
        dom.block_render_resource(link, Resource::Stylesheet(2), true);
        dom.unblock_render_resource(link, Resource::Stylesheet(1));
        dom.remove_attr(link, "blocking");
        assert!(
            waiting(&dom, None),
            "the current sheet still blocks implicitly"
        );
        dom.unblock_render_resource(link, Resource::Stylesheet(2));
        assert!(!waiting(&dom, None));
        dom.set_attr(link, "blocking", "render");
        assert!(waiting(&dom, None));
        dom.detach(h);
        assert!(
            !waiting(&dom, None),
            "removing an ancestor disconnects the link"
        );
    }
}
