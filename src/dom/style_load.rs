//! The arena side of a style sheet's load processing (local whatwg/html
//! e5071a20, 2026-09-04): a `style` element runs "update a style block"
//! when the parser pops it, and when, outside the parser, it becomes
//! connected or disconnected or its children change (#the-style-element);
//! once the attempts to obtain its style sheet's critical subresources (the
//! sheets its `@import` rules import, transitively: #critical-subresources)
//! are complete, it fires `load` (or `error` when one failed), and it delays
//! its document's load event until then. A linked style sheet's critical
//! subresources likewise delay the load event (#link-type-stylesheet).
//!
//! The arena records each style block update (the sheet is removed and, for
//! a connected element, created again) while a page Realm takes the record,
//! and answers whether a sheet's critical subresources are complete from the
//! `@import` rules of its source and the imported sheets fetched so far
//! (CSS Cascade 5 #fetch-an-import). The platform prelude runs the steps.

use super::*;

/// The policy list is append-only for the lifetime of a Document.
/// Index it instead of copying a potentially large policy per violation.
#[derive(serde::Serialize)]
pub(crate) struct InlineViolation {
    #[serde(skip)]
    document: NodeId,
    node: NodeId,
    attribute: bool,
    policy: usize,
    sample: String,
    line: u32,
}

#[derive(Default)]
pub(crate) struct State {
    pub(super) setting_inline: Option<cssom::InlineEdit>,
    denied: FxHashSet<NodeId>,
    violations: Vec<InlineViolation>,
    /// Whether style block updates are recorded (a page Realm takes them).
    recording: bool,
    open: FxHashSet<NodeId>,
    /// `style` elements whose style block was updated, in order, each once.
    updates: Vec<NodeId>,
    /// CSSOM #prolog. Only instructions crossing the document element
    /// boundary or whose data changed need to restart their fetch.
    instructions: Vec<NodeId>,
    preferred: FxHashMap<NodeId, String>,
}

impl State {
    pub(super) fn retained_bytes(&self) -> usize {
        (self.updates.capacity() + self.open.capacity() + self.instructions.capacity())
            * std::mem::size_of::<NodeId>()
            + self.preferred.capacity() * std::mem::size_of::<(NodeId, String)>()
            + self.preferred.values().map(String::capacity).sum::<usize>()
            + self.denied.capacity() * std::mem::size_of::<NodeId>()
            + self.violations.capacity() * std::mem::size_of::<InlineViolation>()
            + self
                .violations
                .iter()
                .map(|v| v.sample.capacity())
                .sum::<usize>()
    }

    /// A collected element has no load event to fire: the record holds its
    /// elements weakly.
    pub(super) fn retain(&mut self, keep: impl Fn(NodeId) -> bool) {
        self.updates.retain(|&id| keep(id));
        self.open.retain(|&id| keep(id));
        self.instructions.retain(|&id| keep(id));
        self.preferred.retain(|&id, _| keep(id));
        self.denied.retain(|&id| keep(id));
        self.violations.retain(|v| keep(v.document) && keep(v.node));
    }
}

/// Whether obtaining a style sheet's critical subresources is complete.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum CriticalSubresources {
    /// Some are still being obtained.
    Pending,
    /// All attempts are complete and one failed.
    Failed,
    /// All attempts succeeded (or there are none).
    Complete,
}

impl CriticalSubresources {
    pub(crate) fn keyword(self) -> &'static str {
        match self {
            Self::Pending => "pending",
            Self::Failed => "failed",
            Self::Complete => "done",
        }
    }
}

/// How far obtaining one `@import` URL got.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum ImportState {
    Obtained,
    /// Requested, and its fetch is queued or in flight.
    Pending,
    /// Requested, and its fetch completed without a style sheet.
    Failed,
    /// Never requested.
    Unrequested,
}

impl Dom {
    /// CSP3 #should-block-inline (e3461f7c). Check the original text,
    /// not the CSS parser's serialization. Reports are delivered by
    /// the element's realm even for report-only policies.
    fn inline_violates_policy(&mut self, id: NodeId, attribute: bool) -> bool {
        use crate::http::script_policy::Behavior;
        if self.properties.content_policies.is_empty()
            || !self
                .content_policies(id)
                .iter()
                .any(|p| p.controls_styles(attribute))
        {
            return false;
        }
        let text;
        let (kind, source, nonce) = if attribute {
            let Some(value) = self.get_attribute_ns(id, None, "style") else {
                return false;
            };
            (Behavior::StyleAttribute, value, "")
        } else {
            text = self.child_text_content(id);
            (Behavior::Style, text.as_str(), self.script_nonce(id))
        };
        let source = super::display_text(source);
        let mut denied = false;
        let mut pending = Vec::new();
        for (index, policy) in self.content_policies(id).iter().enumerate() {
            if policy.permits_inline(kind, &source, nonce, false) {
                continue;
            }
            denied |= !policy.report_only;
            if self.style_load.recording {
                pending.push(InlineViolation {
                    document: self.nodes[id].owner_document,
                    node: id,
                    attribute,
                    policy: index,
                    sample: if policy.report_sample(kind) {
                        source.chars().take(40).collect()
                    } else {
                        String::new()
                    },
                    line: self.script_line(id),
                });
            }
        }
        self.style_load.violations.extend(pending);
        denied
    }

    /// HTML #the-style-attribute and CSSOM #update-style-attribute-for.
    /// Retain the content attribute for DOM reads and serialization. An
    /// empty declaration list prevents a later CSSOM edit from reactivating
    /// denied declarations. CSSOM's updating flag skips reparsing writes
    /// that came from the declaration block itself.
    pub(super) fn check_style_attribute(&mut self, id: NodeId) {
        if self.style_load.setting_inline.is_none() && self.inline_violates_policy(id, true) {
            self.cssom_inline.insert(id, Vec::new());
        }
    }

    pub(crate) fn cssom_attribute_text(&self, id: NodeId) -> Option<&str> {
        let raw = self.get_attribute_ns(id, None, "style")?;
        if !raw.is_empty() && self.cssom_inline.get(&id).is_some_and(Vec::is_empty) {
            return Some("");
        }
        Some(raw)
    }

    /// HTML #update-a-style-block. The previous sheet was disassociated
    /// before reaching this step. Do not create a replacement if blocked.
    fn check_style_block(&mut self, id: NodeId) {
        if self.stream_style_open(id) {
            return;
        }
        if !self.properties.content_policies.is_empty()
            && self.is_dom_connected(id)
            && self
                .attr(id, "type")
                .is_none_or(|v| v.is_empty() || v.eq_ignore_ascii_case("text/css"))
            && self.inline_violates_policy(id, false)
        {
            self.style_load.denied.insert(id);
        } else {
            self.style_load.denied.remove(&id);
        }
    }

    pub(crate) fn style_block_denied(&self, id: NodeId) -> bool {
        self.style_load.denied.contains(&id)
    }

    pub(crate) fn take_style_violations(&mut self, document: NodeId) -> Vec<InlineViolation> {
        let all = std::mem::take(&mut self.style_load.violations);
        let (mine, other) = all.into_iter().partition(|v| v.document == document);
        self.style_load.violations = other;
        mine
    }

    /// A prebuilt document receives its response policies after tree
    /// construction. The live parser already ran the checks in token order.
    pub(super) fn apply_initial_style_policy(&mut self, document: NodeId) {
        if !self
            .content_policies(document)
            .iter()
            .any(|p| p.controls_styles(false) || p.controls_styles(true))
        {
            return;
        }
        for id in self.shadow_including_subtree(document) {
            if self.owner_document(id) != Some(document) {
                continue;
            }
            if self.get_attribute_ns(id, None, "style").is_some()
                && !self.cssom_inline.contains_key(&id)
            {
                self.check_style_attribute(id);
            }
            if self.tag_name(id) == Some("style") {
                self.check_style_block(id);
            }
        }
    }

    /// CSSOM #requirements-on-user-agents-implementing-the-xml-stylesheet-processing-instruction.
    /// Run on removal *before* unlinking and on insertion *after* linking.
    /// The document element crossing an instruction also changes its status.
    pub(super) fn prolog_change(&mut self, parent: NodeId, node: NodeId) {
        if !matches!(self.nodes[parent].data, NodeData::Document) {
            return;
        }
        if self.is_prolog_pi(node) {
            self.invalidate_instruction(node);
        } else if self.tag_name(node).is_some() {
            let mut cursor = self.nodes[node].next_sibling;
            while let Some(sibling) = cursor {
                if self.is_style_pi(sibling) {
                    self.invalidate_instruction(sibling);
                }
                if self.tag_name(sibling).is_some() {
                    break;
                }
                cursor = self.nodes[sibling].next_sibling;
            }
        }
    }

    pub(super) fn invalidate_instruction(&mut self, node: NodeId) {
        if self.external_sheets.remove(&node).is_some() {
            self.reset_cssom_sheet(node);
            self.touch_style_at(node);
        }
        if self.style_load.recording && self.is_connected(node) {
            self.style_load.instructions.push(node);
        }
    }

    pub(crate) fn take_instruction_updates(&mut self) -> Vec<NodeId> {
        std::mem::take(&mut self.style_load.instructions)
    }

    pub(crate) fn instruction_blocks_script(&self, node: NodeId) -> bool {
        self.style_instruction(node).is_some_and(|pi| {
            !pi.alternate
                && (pi.media.trim().is_empty() || self.media_matches_for(node, &pi.media))
                && (pi.title.is_empty()
                    || self
                        .style_load
                        .preferred
                        .get(&self.nodes[node].owner_document)
                        .is_none_or(|title| title == pi.title.as_ref()))
        })
    }

    /// CSSOM #add-a-css-style-sheet steps 4–6. The first non-alternate
    /// sheet with a nonempty title chooses the preferred set in *addition*
    /// order, which need not coincide with the eventual tree order.
    fn prefer_title(&mut self, document: NodeId, title: &str) {
        if !title.is_empty() && !self.style_load.preferred.contains_key(&document) {
            self.style_load.preferred.insert(document, title.to_owned());
            for (&id, other) in &mut self.external_sheets {
                if let Some(meta) = &mut other.instruction
                    && self.nodes[id].owner_document == document
                    && !meta.title.is_empty()
                {
                    meta.disabled = meta.title != title;
                    if let Some(edited) = self.cssom_sheets.get_mut(&id) {
                        edited.disabled = meta.disabled;
                    }
                }
            }
        }
    }

    pub(super) fn register_sheet_title(&mut self, id: NodeId) {
        let document = self.nodes[id].owner_document;
        if self.style_load.preferred.contains_key(&document)
            || self.attr(id, "title").is_none_or(str::is_empty)
            || self.tree_scope(id) != document
            || self.link_is_alternate(id)
            || self.cssom_sheet_version(id).is_none()
        {
            return;
        }
        let title = self.attr(id, "title").unwrap().to_owned();
        self.prefer_title(document, &title);
    }

    /// CSSOM #add-a-css-style-sheet. A CSSOM edit to a particular
    /// sheet's disabled flag is independent of HTMLLinkElement.disabled.
    pub(crate) fn sheet_disabled(&self, id: NodeId) -> bool {
        if let Some(sheet) = self.cssom_sheets.get(&id) {
            return sheet.disabled;
        }
        if let Some(metadata) = self
            .external_sheets
            .get(&id)
            .and_then(|s| s.instruction.as_ref())
        {
            return metadata.disabled;
        }
        let Some(title) = self.attr(id, "title").filter(|t| !t.is_empty()) else {
            return false;
        };
        let document = self.nodes[id].owner_document;
        if self.tree_scope(id) != document {
            return false;
        }
        self.style_load.preferred.get(&document).map_or_else(
            || self.link_is_alternate(id),
            |preferred| preferred != title,
        )
    }

    /// CSSOM #add-a-css-style-sheet and #enable-a-css-style-sheet-set.
    /// Keep the preferred title even when its first sheet is removed.
    pub(super) fn attach_instruction(&mut self, node: NodeId, sheet: &mut cssom::LinkedSheet) {
        let Some(pi) = self.style_instruction(node) else {
            return;
        };
        let document = self.nodes[node].owner_document;
        let title = pi.title.into_owned();
        let media = pi.media.into_owned();
        let alternate = pi.alternate;
        if !alternate {
            self.prefer_title(document, &title);
        }
        let disabled =
            !title.is_empty() && self.style_load.preferred.get(&document) != Some(&title);
        sheet.instruction = Some(Box::new(cssom::InstructionSheet {
            title,
            media,
            disabled,
        }));
    }

    /// HTML #update-a-style-block. Keep the sheet out of CSSOM and
    /// cascade until its parser pops the element, even between chunks.
    pub(super) fn stream_style_open(&self, node: NodeId) -> bool {
        self.style_load.open.contains(&node)
    }

    pub(super) fn begin_stream_style(&mut self, node: NodeId) {
        self.style_load.open.insert(node);
    }

    pub(super) fn finish_stream_style(&mut self, node: NodeId) {
        if self.style_load.open.remove(&node) && self.is_valid(node) {
            self.reset_cssom_sheet(node);
            self.touch_style_at(node);
        }
    }

    /// The style block of `id` was updated.
    pub(super) fn note_style_block_update(&mut self, id: NodeId) {
        if self.tag_name(id) == Some("style") {
            self.check_style_block(id);
            self.register_sheet_title(id);
        }
        self.record_style_block_change(id);
        if self.style_load.recording && self.tag_name(id) == Some("style") {
            self.note_render_style(id);
        }
    }

    /// Invalidate any pending event even on disconnection, which
    /// removes a sheet without checking the former text against CSP.
    pub(super) fn record_style_block_change(&mut self, id: NodeId) {
        if self.style_load.recording
            && self.tag_name(id) == Some("style")
            && !self.stream_style_open(id)
            && !self.style_load.updates.contains(&id)
        {
            self.style_load.updates.push(id);
        }
    }

    /// A style update can have been recorded before the node was
    /// connected. Determine blocking independently of deduplication.
    pub(super) fn note_render_style(&self, id: NodeId) {
        if self.style_load.recording
            && !self.stream_style_open(id)
            && crate::js::has_render_token(self, id)
            && self.cssom_sheet_version(id).is_some()
            && crate::js::resource_render_blocking(self, id, false, 0)
        {
            self.block_render_resource(id, render_blocking::Resource::Style, false);
        }
    }

    /// The parser popped `style` element `id` off the stack of open elements.
    pub(crate) fn note_parser_style_block(&mut self, id: NodeId) {
        if self.stream_style_open(id) {
            self.finish_stream_style(id);
        } else {
            self.note_style_block_update(id);
        }
    }

    /// Start or stop recording style block updates; stopping forgets them.
    pub(crate) fn set_style_load_recording(&mut self, recording: bool) {
        self.style_load.recording = recording;
        if !recording {
            self.style_load.updates = Vec::new();
            self.style_load.instructions = Vec::new();
            self.style_load.violations = Vec::new();
        }
    }

    pub(crate) fn has_style_block_updates(&self) -> bool {
        !self.style_load.updates.is_empty() || !self.style_load.violations.is_empty()
    }

    pub(crate) fn take_style_block_updates(&mut self) -> Vec<NodeId> {
        std::mem::take(&mut self.style_load.updates)
    }

    /// Return updates another Window Realm of this arena takes, ahead of any
    /// recorded since they were taken.
    pub(crate) fn restore_style_block_updates(&mut self, mut updates: Vec<NodeId>) {
        updates.append(&mut self.style_load.updates);
        self.style_load.updates = updates;
    }

    /// How far obtaining the sheet an `@import` of absolute URL `url`
    /// imports got; `in_flight` reports the fetches the host has started.
    pub(crate) fn document_import_state(
        &self,
        document: NodeId,
        url: &str,
        in_flight: &dyn Fn(&str) -> bool,
    ) -> ImportState {
        if self.imported_sheet_for_document(document, url).is_some() {
            return ImportState::Obtained;
        }
        let requests = self.import_requests.borrow();
        if in_flight(url)
            || requests
                .pending
                .iter()
                .any(|(doc, _, queued)| *doc == document && queued == url)
        {
            ImportState::Pending
        } else if requests
            .requested
            .get(&document)
            .is_some_and(|set| set.contains(url))
        {
            ImportState::Failed
        } else {
            ImportState::Unrequested
        }
    }

    /// HTML #critical-subresources of the style sheet `owner` (a `style`
    /// element, or a `link` whose sheet arrived) has from its source: the
    /// sheets its applicable `@import` rules import, transitively (a cycle
    /// imports nothing). An import nothing requested yet is requested for
    /// `owner`.
    pub(crate) fn critical_subresources(
        &self,
        owner: NodeId,
        in_flight: &dyn Fn(&str) -> bool,
    ) -> CriticalSubresources {
        if self.style_block_denied(owner) {
            return CriticalSubresources::Failed;
        }
        if !self.is_valid(owner) || !self.is_dom_connected(owner) {
            return CriticalSubresources::Complete;
        }
        let (text, base) = match self.tag_name(owner) {
            Some("style") => (
                self.text_content(owner),
                self.doc_url
                    .as_ref()
                    .map(|page| self.resource_base_url(owner, page)),
            ),
            Some("link") | None => match self.external_sheets.get(&owner) {
                Some(sheet) => (sheet.text.clone(), url::Url::parse(&sheet.base).ok()),
                None => return CriticalSubresources::Complete,
            },
            _ => return CriticalSubresources::Complete,
        };
        let mut seen = Vec::new();
        let mut failed = false;
        if self.pending_imports_of(
            owner,
            &text,
            base.as_ref(),
            in_flight,
            &mut seen,
            &mut failed,
        ) {
            CriticalSubresources::Pending
        } else if failed {
            CriticalSubresources::Failed
        } else {
            CriticalSubresources::Complete
        }
    }

    fn pending_imports_of(
        &self,
        owner: NodeId,
        css: &str,
        base: Option<&url::Url>,
        in_flight: &dyn Fn(&str) -> bool,
        seen: &mut Vec<String>,
        failed: &mut bool,
    ) -> bool {
        if !cssom::contains_import(css) {
            return false;
        }
        for import in crate::http::stylesheet_imports(css) {
            // CSS Cascade 5 #fetch-an-import: an unparsable URL or a false
            // supports() condition fetches nothing.
            let url = match base {
                Some(base) => base.join(&import.url),
                None => url::Url::parse(&import.url),
            };
            let Ok(url) = url else {
                continue;
            };
            if !import.condition.supports_hold() {
                continue;
            }
            let url = url.to_string();
            if seen.contains(&url) {
                continue;
            }
            seen.push(url.clone());
            let document = self.owner_document(owner).unwrap_or(self.document());
            match self.document_import_state(document, &url, in_flight) {
                ImportState::Obtained => {
                    let Some(sheet) = self.imported_sheet_for_document(document, &url) else {
                        continue;
                    };
                    let base = url::Url::parse(&sheet.base).ok();
                    if self.pending_imports_of(
                        owner,
                        &sheet.text,
                        base.as_ref(),
                        in_flight,
                        seen,
                        failed,
                    ) {
                        return true;
                    }
                }
                ImportState::Pending => return true,
                ImportState::Failed => *failed = true,
                ImportState::Unrequested => {
                    self.request_import(owner, &url);
                    return true;
                }
            }
        }
        false
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn style_block_updates_are_recorded_once_while_asked_for() {
        let mut dom = Dom::parse_document("<!doctype html><head id=head></head><body></body>");
        let head = dom.get_by_id("head").unwrap();
        let quiet = dom.create_element("style");
        dom.append(head, quiet);
        assert!(!dom.has_style_block_updates());
        dom.set_style_load_recording(true);
        let style = dom.create_element("style");
        let text = dom.create_text("p{color:red}");
        dom.append(style, text);
        dom.append(head, style);
        let replaced = dom.create_text("p{color:blue}");
        dom.replace_all_children(style, vec![replaced]);
        assert_eq!(dom.take_style_block_updates(), vec![style]);
        dom.detach(style);
        assert_eq!(dom.take_style_block_updates(), vec![style]);
    }

    #[test]
    fn critical_subresources_follow_the_import_graph() {
        let mut dom = Dom::parse_document(
            "<!doctype html><style id=s>@import url(a.css); @import url(b.css) supports(nonsense: 1);\
             p{color:red}</style><style id=plain>p{}</style>",
        );
        dom.set_doc_url(Some(url::Url::parse("https://example.com/page").unwrap()));
        let style = dom.get_by_id("s").unwrap();
        let plain = dom.get_by_id("plain").unwrap();
        let idle = |_: &str| false;
        assert_eq!(
            dom.critical_subresources(plain, &idle),
            CriticalSubresources::Complete
        );
        // The unrequested import is requested for its owner.
        assert_eq!(
            dom.critical_subresources(style, &idle),
            CriticalSubresources::Pending
        );
        assert_eq!(
            dom.take_import_requests(),
            vec![(style, String::from("https://example.com/a.css"))]
        );
        let in_flight = |url: &str| url == "https://example.com/a.css";
        assert_eq!(
            dom.critical_subresources(style, &in_flight),
            CriticalSubresources::Pending
        );
        // Requested and no longer in flight without a sheet: failed.
        assert_eq!(
            dom.critical_subresources(style, &idle),
            CriticalSubresources::Failed
        );
        // An obtained sheet's own imports are critical too.
        dom.attach_imported_sheets(vec![crate::http::PageSheet {
            link_href: None,
            url: String::from("https://example.com/a.css"),
            base: String::from("https://example.com/a.css"),
            text: String::from("@import url(c.css);"),
            cors_same_origin: true,
            referrer_policy: None,
        }]);
        assert_eq!(
            dom.critical_subresources(style, &idle),
            CriticalSubresources::Pending
        );
        dom.attach_imported_sheets(vec![crate::http::PageSheet {
            link_href: None,
            url: String::from("https://example.com/c.css"),
            base: String::from("https://example.com/c.css"),
            text: String::from("@import url(a.css); p{}"),
            cors_same_origin: true,
            referrer_policy: None,
        }]);
        assert_eq!(
            dom.critical_subresources(style, &idle),
            CriticalSubresources::Complete
        );
    }
}
