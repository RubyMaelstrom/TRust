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

#[derive(Default)]
pub(crate) struct State {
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
    }

    /// A collected element has no load event to fire: the record holds its
    /// elements weakly.
    pub(super) fn retain(&mut self, keep: impl Fn(NodeId) -> bool) {
        self.updates.retain(|&id| keep(id));
        self.open.retain(|&id| keep(id));
        self.instructions.retain(|&id| keep(id));
        self.preferred.retain(|&id, _| keep(id));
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
            || !self.attr(id, "title").is_some_and(|s| !s.is_empty())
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
            self.register_sheet_title(id);
        }
        if self.style_load.recording
            && self.tag_name(id) == Some("style")
            && !self.stream_style_open(id)
            && !self.style_load.updates.contains(&id)
        {
            self.style_load.updates.push(id);
        }
        if self.style_load.recording && self.tag_name(id) == Some("style") {
            self.note_render_style(id);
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
        self.note_style_block_update(id);
    }

    /// Start or stop recording style block updates; stopping forgets them.
    pub(crate) fn set_style_load_recording(&mut self, recording: bool) {
        self.style_load.recording = recording;
        if !recording {
            self.style_load.updates = Vec::new();
            self.style_load.instructions = Vec::new();
        }
    }

    pub(crate) fn has_style_block_updates(&self) -> bool {
        !self.style_load.updates.is_empty()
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
        if in_flight(url) || requests.0.iter().any(|(_, queued)| queued == url) {
            ImportState::Pending
        } else if requests.1.contains(url) {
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
            if !crate::http::import_supports_holds(&import.condition) {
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
