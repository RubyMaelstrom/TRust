//! Shared declaration operations for CSSOM and CSS Conditional Rules.
//!
//! CSSOM #the-cssstyledeclaration-interface, CSS Syntax 3 #consume-declaration,
//! and CSS Conditional 3 #support-definition. Local CSSWG snapshot:
//! 81c27f68690138345b2b3b6af8ccc42dad3dca1d (2026-09-06).
use super::*;
use serde_json::{Value, json};

mod typed;

pub(super) fn may_observe_attribute(value: &str) -> bool {
    value.contains('\\')
        || value
            .as_bytes()
            .windows(5)
            .any(|name| name.eq_ignore_ascii_case(b"attr("))
}

/// CSSOM #update-style-attribute-for. While the updating flag is set,
/// remember whether this one write can preserve the point-query index.
#[derive(Clone, Copy, PartialEq, Eq)]
pub(super) enum InlineEdit {
    Declarations,
    Colors(NodeId),
    Background(NodeId),
}

pub(crate) type Declarations = Vec<(String, String, bool)>;

pub(crate) struct Sheet {
    pub text: String,
    /// DOM revision that published this exact rule list. Distinct from
    /// the owner version, which survives insertRule and deleteRule.
    text_revision: u64,
    /// UTF-8 offsets in text, one per top-level CSSRule. A rule may itself
    /// contain newlines, so these come from the list, never a text split.
    pub(super) rule_starts: Vec<usize>,
    pub media: String,
    pub disabled: bool,
}

#[derive(Clone, Debug, serde::Serialize)]
pub(super) struct InstructionSheet {
    pub title: String,
    pub media: String,
    pub disabled: bool,
}

/// A fetched `<link rel=stylesheet>` sheet (HTML #link-type-stylesheet,
/// CSSOM #css-style-sheets).
#[derive(Clone, Debug, Default)]
pub(crate) struct LinkedSheet {
    /// The sheet's own text: `url()` tokens absolute, `@import` rules kept.
    pub text: String,
    /// CSSOM #concept-css-style-sheet-location.
    pub location: String,
    /// The response URL, against which its `@import` URLs resolve.
    pub base: String,
    /// CSSOM #concept-css-style-sheet-origin-clean-flag.
    pub origin_clean: bool,
    pub referrer_policy: Option<crate::referrer_policy::ReferrerPolicy>,
    /// The cascade's text: `text` with its imported sheets spliced in place
    /// of their `@import` rules (CSS Cascade 5 #at-import).
    pub cascade: String,
    pub(super) instruction: Option<Box<InstructionSheet>>,
}

/// A style sheet an `@import` rule fetched (CSS Cascade 4
/// #fetch-an-import), found by its absolute request URL.
#[derive(Clone, Debug, Default)]
pub(crate) struct ImportedSheet {
    /// The sheet's own text: `url()` tokens absolute, `@import` rules kept.
    pub text: String,
    /// The response URL, against which its `@import` URLs resolve.
    pub base: String,
    /// The response was CORS-same-origin; the imported sheet's origin-clean
    /// flag also requires its parent's.
    pub cors_same_origin: bool,
    pub referrer_policy: Option<crate::referrer_policy::ReferrerPolicy>,
}

impl Dom {
    /// CSSOM View #dom-element-scrollwidth and #dom-element-scrollheight.
    /// Only the given axis matters to the quirks body exception.
    pub(crate) fn viewport_scroll_extent(&self, id: NodeId, axis: usize) -> bool {
        let Some(document) = self.owner_document(id) else {
            return false;
        };
        if !self.in_quirks_mode(document) {
            return self.node(id).parent == Some(document)
                && self.style_scope_root_element(id) == Some(id);
        }
        self.tag_name(id) == Some("body")
            && self.viewport_scroll_element_axis(document, false, Some(axis)) == Some(id)
    }

    /// CSSOM View #dom-element-clientwidth / #dom-element-clientheight.
    /// Each Document, including child navigables, has its own root and mode.
    pub(crate) fn cssom_client_viewport(&self, id: NodeId) -> bool {
        let Some(document) = self.owner_document(id) else {
            return false;
        };
        let root = self.style_scope_root_element(id);
        let quirks = self.document_mode(document) == QuirksMode::Quirks;
        if quirks {
            self.tag_name(id) == Some("body") && self.node(id).parent == root
        } else {
            root == Some(id)
        }
    }

    /// CSSOM View #potentially-scrollable and #dom-document-scrollingelement.
    /// The root's overflow:clip exception applies only to scrollingElement.
    pub(crate) fn viewport_scroll_element(&self, document: NodeId, getter: bool) -> Option<NodeId> {
        self.viewport_scroll_element_axis(document, getter, None)
    }

    fn viewport_scroll_element_axis(
        &self,
        document: NodeId,
        getter: bool,
        axis: Option<usize>,
    ) -> Option<NodeId> {
        let root = self
            .child_iter(document)
            .find(|&id| self.tag_name(id).is_some())?;
        if self.document_mode(document) != QuirksMode::Quirks {
            return Some(root);
        }
        const HTML: &str = "http://www.w3.org/1999/xhtml";
        if self.tag_name(root) != Some("html") || self.namespace_uri(root) != Some(HTML) {
            return None;
        }
        let body = self.child_iter(root).find(|&id| {
            self.tag_name(id) == Some("body") && self.namespace_uri(id) == Some(HTML)
        })?;
        if matches!(
            self.effective_display(body).as_deref(),
            Some("none" | "contents")
        ) || self.effective_display(root).as_deref() == Some("none")
        {
            return Some(body);
        }
        let parent = self.overflow_axes(root);
        let child = self.overflow_axes(body);
        let potential = axis.map_or(0..2, |i| i..i + 1).any(|axis| {
            child[axis].scrollable()
                && (parent[axis].scrollable()
                    || (getter && parent[axis] == crate::layout2::Overflow::Clip))
        });
        (!potential).then_some(body)
    }

    /// CSSOM View §7 reads computed positioning state, not an author-visible
    /// `getComputedStyle()` call. Keep this small native query allocation-light:
    /// offset walks can inspect the same ancestors thousands of times in a task.
    /// Bits 0/1 identify fixed/other non-static positioning; bit 2 identifies a
    /// fixed-position containing block (which also contains absolute positions).
    pub(crate) fn cssom_offset_style(&self, id: NodeId) -> u8 {
        let value = |property: &str| self.computed_value(id, property).unwrap_or_default();
        let position = value("position");
        let mut flags = if position.is_empty() || position.eq_ignore_ascii_case("static") {
            0
        } else if position.eq_ignore_ascii_case("fixed") {
            1
        } else {
            2
        };
        let non_none = |property| {
            let value = value(property);
            !value.is_empty() && !value.eq_ignore_ascii_case("none")
        };
        // Transforms 1 §3, Positioned Layout 3 §2.1, Containment 2 §3.2/§3.4,
        // and Will Change §2. Filter Effects 1 §5 excludes each Document root.
        let root = self.style_scope_root_element(id) == Some(id);
        let fixed_block = [
            "transform",
            "translate",
            "rotate",
            "scale",
            "perspective",
            "backdrop-filter",
        ]
        .into_iter()
        .any(non_none)
            || (!root && non_none("filter"))
            || value("contain").split_ascii_whitespace().any(|token| {
                ["layout", "paint", "strict", "content"]
                    .iter()
                    .any(|keyword| token.eq_ignore_ascii_case(keyword))
            })
            || value("will-change").split(',').any(|token| {
                [
                    "transform",
                    "translate",
                    "rotate",
                    "scale",
                    "perspective",
                    "backdrop-filter",
                    "contain",
                ]
                .iter()
                .any(|keyword| token.trim().eq_ignore_ascii_case(keyword))
                    || (!root && token.trim().eq_ignore_ascii_case("filter"))
            });
        if fixed_block {
            flags |= 4;
        }
        flags
    }

    pub(crate) fn set_cssom_inline(&mut self, id: NodeId, declarations: Declarations) -> String {
        let text = serialize(&declarations, false);
        self.set_cssom_inline_serialized(id, declarations, &text);
        text
    }

    /// CSS Backgrounds 3 #background-color and #border-color
    /// change an existing surface's color. These changes can retain
    /// point targets. A background-only edit may also avoid restyling
    /// children if none explicitly inherits the non-inherited property.
    fn inline_edit(&self, id: NodeId, next: &Declarations) -> InlineEdit {
        let is_color = |name: &str| {
            matches!(
                name,
                "background-color"
                    | "outline-color"
                    | "border-top-color"
                    | "border-left-color"
                    | "border-right-color"
                    | "border-bottom-color"
                    | "text-decoration-color"
                    | "caret-color"
                    | "column-rule-color"
            )
        };
        let old = match self.cssom_inline.get(&id) {
            Some(list) => list.as_slice(),
            None if self.inline_style_attr(id).is_none() => &[],
            None => return InlineEdit::Declarations,
        };
        // Compare the other declarations including their order and
        // priority. Keep CSS parsing, mutations, invalidation and paint
        // exactly as for all other edits.
        // CSS UI 4 #appearance-disabling-properties. A color on a
        // widget can also change its native appearance.
        if self.namespace_uri(id) != Some(HTML_NAMESPACE)
            || matches!(
                self.tag_name(id),
                Some(
                    "button"
                        | "input"
                        | "select"
                        | "option"
                        | "optgroup"
                        | "textarea"
                        | "meter"
                        | "progress"
                        | "audio"
                        | "video"
                        | "summary"
                        | "details"
                )
            )
            || !self.is_connected(id)
            || self.frame_owner(id).is_some()
            || !old
                .iter()
                .filter(|(name, _, _)| !is_color(name))
                .eq(next.iter().filter(|(name, _, _)| !is_color(name)))
            || next
                .iter()
                .any(|(_, value, _)| may_observe_attribute(value))
            || !self.color_change_keeps_point_targets(id)
            || ComputeView(self).hidden_by_user_filter(id)
        {
            return InlineEdit::Declarations;
        }
        if old
            .iter()
            .filter(|(name, _, _)| name != "background-color")
            .eq(next
                .iter()
                .filter(|(name, _, _)| name != "background-color"))
        {
            InlineEdit::Background(id)
        } else {
            InlineEdit::Colors(id)
        }
    }

    /// Only the attribute mutation on the owner node can use the proof,
    /// and only once. Any independent invalidation advances the revision.
    /// The new attribute is already installed. Check user hiding again.
    pub(super) fn consume_inline_paint_edit(&mut self, id: NodeId) -> bool {
        if !matches!(self.style_load.setting_inline,
            Some(InlineEdit::Colors(node) | InlineEdit::Background(node)) if node==id)
        {
            return false;
        }
        self.style_load.setting_inline = Some(InlineEdit::Declarations);
        self.current_style_index().is_some() && !ComputeView(self).hidden_by_user_filter(id)
    }

    /// Install the public serialization and its ordered longhand declarations
    /// in one DOM mutation (CSSOM #update-style-attribute-for).
    pub(crate) fn set_cssom_inline_serialized(
        &mut self,
        id: NodeId,
        declarations: Declarations,
        text: &str,
    ) {
        if !self.is_valid(id) || self.tag_name(id).is_none() {
            return;
        }
        // CSSOM #update-style-attribute-for: an unchanged declaration block
        // serializes to the attribute value it already has. Neither the
        // cascade's declarations nor the attribute change, so nothing is
        // invalidated (as for an idempotent setAttribute).
        let same_text = self.inline_style_attr(id) == Some(text);
        if same_text && self.cssom_inline.get(&id) == Some(&declarations) {
            return;
        }
        // Replacing this attribute invalidates a changed value or prior block.
        // Identical text can also gain an authoritative ordered declaration block.
        let first_block_with_same_text = same_text && !self.cssom_inline.contains_key(&id);
        self.note_inline_transition(id, text, Some(&declarations));
        self.style_load.setting_inline = Some(if same_text {
            InlineEdit::Declarations
        } else {
            self.inline_edit(id, &declarations)
        });
        self.set_attribute_ns(id, None, None, "style", text);
        self.style_load.setting_inline = None;
        self.cssom_inline.insert(id, declarations);
        if first_block_with_same_text {
            self.touch_attr(id, "style");
        }
    }

    pub(super) fn disassociate_sheet(&mut self, id: NodeId) {
        self.cssom_sheets.remove(&id);
        let version = self.cssom_sheet_versions.entry(id).or_default();
        *version = version.wrapping_add(1);
        self.record_style_block_change(id);
    }
    pub(super) fn reset_cssom_sheet(&mut self, id: NodeId) {
        self.disassociate_sheet(id);
        // HTML #update-a-style-block (see `style_load`).
        self.note_style_block_update(id);
    }
    pub(super) fn note_cssom_sheet_attribute(&mut self, id: NodeId, name: &str) {
        if name.eq_ignore_ascii_case("media") && self.cssom_sheets.contains_key(&id) {
            let media = self.attr(id, "media").unwrap_or("").to_owned();
            self.cssom_sheets.get_mut(&id).unwrap().media = media;
        }
        if self.tag_name(id) == Some("link") {
            // HTML #attr-link-disabled records the transition even on
            // a disconnected element. A reflected false without an
            // existing content attribute never comes through this path.
            if name == "disabled" && self.attr(id, "disabled").is_none() {
                self.update_control_state(id, |s| s.link_explicitly_enabled = true);
            }
            if matches!(name, "disabled" | "href" | "rel" | "type" | "title")
                && (!self.is_stylesheet_link(id)
                    || self.attr(id, "href").is_none_or(|s| s.trim().is_empty()))
            {
                self.remove_link_sheet(id);
            }
        } else if self.tag_name(id) == Some("style") && name == "type" {
            self.reset_cssom_sheet(id);
        }
    }
    /// HTML #update-a-style-block: a style sheet exists for a connected
    /// style element (or stylesheet link), whose shadow-including root is any
    /// Document, a DOMParser document included (CSSOM #dom-document-stylesheets).
    pub(crate) fn cssom_sheet_version(&self, id: NodeId) -> Option<u64> {
        if !self.is_dom_connected(id) || self.stream_style_open(id) || self.style_block_denied(id) {
            return None;
        }
        let associated = match self.tag_name(id) {
            Some("style") => self
                .attr(id, "type")
                .is_none_or(|v| v.is_empty() || v.eq_ignore_ascii_case("text/css")),
            None => self.is_style_pi(id) && self.external_sheets.contains_key(&id),
            Some("link") => self.external_sheets.contains_key(&id) && self.is_stylesheet_link(id),
            _ => false,
        };
        associated.then(|| self.cssom_sheet_versions.get(&id).copied().unwrap_or(0))
    }

    /// CSSOM #dom-linkstyle-sheet. Transfer source and creation metadata
    /// only when the caller needs to construct or revalidate the wrapper.
    pub(crate) fn cssom_sheet_source(&self, id: NodeId, version: u64) -> String {
        if let Some(sheet) = self.external_sheets.get(&id) {
            serde_json::to_string(&(
                version,
                &sheet.text,
                &sheet.location,
                sheet.origin_clean,
                &sheet.base,
                self.epoch(),
                &sheet.instruction,
                self.sheet_disabled(id),
            ))
        } else {
            let base = self
                .doc_url
                .as_ref()
                .map(|page| self.resource_base_url(id, page));
            serde_json::to_string(&(
                version,
                self.text_content(id),
                Option::<&str>::None,
                true,
                base.as_ref().map(url::Url::as_str),
                self.epoch(),
                Option::<&str>::None,
                self.sheet_disabled(id),
            ))
        }
        .expect("CSS sheet source is JSON serializable")
    }

    /// The imported sheet fetched for an absolute request URL, as
    /// `[text, base, CORS-same-origin]` for the CSSOM (CSSImportRule's
    /// associated style sheet), or `None` when no import fetched it.
    pub(crate) fn imported_sheet_source(&self, url: &str, document: NodeId) -> Option<String> {
        let sheet = self.imported_sheet_for_document(document, url)?;
        Some(json!([sheet.text, sheet.base, sheet.cors_same_origin]).to_string())
    }

    pub(super) fn imported_sheet_for_document(
        &self,
        document: NodeId,
        url: &str,
    ) -> Option<&ImportedSheet> {
        self.document_imported_sheets
            .get(&document)
            .and_then(|sheets| sheets.get(url))
    }

    /// CSS Cascade 5 #at-import for the cascade: `css` with each valid
    /// `@import` replaced by its fetched sheet (resolved against `base`)
    /// under the import's conditions; `None` when it has no `@import`.
    ///
    /// An applicable import whose sheet no fetch obtained is requested for
    /// `owner` (the sheet's owner node), once per URL
    /// (`take_import_requests`): a sheet inserted or changed after the
    /// document was fetched (CSS Cascade 4 #fetch-an-import).
    pub(crate) fn splice_imported_sheets(
        &self,
        css: &str,
        base: Option<&url::Url>,
        own_url: Option<&str>,
        owner: Option<NodeId>,
    ) -> Option<String> {
        if !contains_import(css) {
            return None;
        }
        crate::http::splice_imports(css, base, own_url, &|url| {
            let document = owner
                .and_then(|owner| self.owner_document(owner))
                .unwrap_or(self.document());
            let found = self
                .imported_sheet_for_document(document, url)
                .map(|sheet| crate::http::ImportedCss {
                    text: &sheet.text,
                    base: &sheet.base,
                    cors_same_origin: sheet.cors_same_origin,
                });
            if found.is_none()
                && let Some(owner) = owner
            {
                self.request_import(owner, url);
            }
            found
        })
    }

    /// An inline sheet starts origin-clean. A linked sheet records the
    /// CORS decision from the response, independently of its current href.
    pub(crate) fn owner_sheet_origin_clean(&self, owner: NodeId) -> bool {
        self.external_sheets
            .get(&owner)
            .is_none_or(|sheet| sheet.origin_clean)
    }

    /// CSSOM #concept-css-style-sheet-location and Referrer Policy
    /// #integration-with-css. A sheet keeps its first request URL even
    /// after redirects or later changes to the document's base URL.
    pub(crate) fn external_sheet_referrer(
        &self,
        owner: NodeId,
    ) -> Option<(url::Url, Option<crate::referrer_policy::ReferrerPolicy>)> {
        let sheet = self.external_sheets.get(&owner)?;
        Some((
            url::Url::parse(&sheet.location).ok()?,
            sheet.referrer_policy,
        ))
    }

    /// Request the sheet an applicable `@import` of `owner`'s sheet names,
    /// unless it was requested (or obtained) before.
    pub(crate) fn request_import(&self, owner: NodeId, url: &str) {
        let Some(document) = self.owner_document(owner) else {
            return;
        };
        if self.imported_sheet_for_document(document, url).is_some() {
            return;
        }
        let mut requests = self.import_requests.borrow_mut();
        let requested = requests.requested.entry(document).or_default();
        if !requested.contains(url) {
            requested.insert(url.to_owned());
            requests.pending.push((document, owner, url.to_owned()));
        }
    }

    /// The loader already attempted these, including indirect imports.
    /// Record failures before splicing to avoid retrying an error during
    /// style computation or when a script inspects the CSSImportRule.
    pub(crate) fn note_attempted_imports(&self, document: NodeId, urls: Vec<String>) {
        if !urls.is_empty() {
            self.import_requests
                .borrow_mut()
                .requested
                .entry(document)
                .or_default()
                .extend(urls);
        }
    }

    /// DOM #concept-node-adopt. Adoption while waiting does not grant the
    /// new owner permission to make the previous Document's request.
    pub(crate) fn take_import_requests(&self) -> Vec<(NodeId, String)> {
        let mut requests = self.import_requests.borrow_mut();
        std::mem::take(&mut requests.pending)
            .into_iter()
            .filter_map(|(document, owner, url)| {
                if self.owner_document(owner) == Some(document) {
                    Some((owner, url))
                } else {
                    if let Some(set) = requests.requested.get_mut(&document) {
                        set.remove(&url);
                    }
                    None
                }
            })
            .collect()
    }

    /// Record the import URLs the document's own sheets already name as
    /// requested: navigation fetched every import its sheets had (`PageSheet`
    /// lists only the sheets that arrived), so only imports added later
    /// need a fetch.
    pub(crate) fn note_fetched_imports(&self) {
        // Scan each sheet in place. Only parse its base when the sheet
        // actually contains an import, and avoid copying all linked CSS.
        let note = |document: NodeId, text: &str, base: Option<url::Url>| {
            let urls = crate::http::stylesheet_import_urls(text, base.as_ref());
            self.note_attempted_imports(document, urls);
        };
        for id in self.shadow_including_subtree(self.document()) {
            if self.tag_name(id) == Some("style") {
                let text = self.text_content(id);
                if contains_import(&text)
                    && let Some(document) = self.owner_document(id)
                {
                    let base = self
                        .doc_url
                        .as_ref()
                        .map(|page| self.resource_base_url(id, page));
                    note(document, &text, base);
                }
            }
        }
        for (&owner, sheet) in &self.external_sheets {
            if contains_import(&sheet.text)
                && let Some(document) = self.owner_document(owner)
            {
                note(document, &sheet.text, url::Url::parse(&sheet.base).ok());
            }
        }
        for (&document, sheets) in &self.document_imported_sheets {
            for sheet in sheets.values() {
                if contains_import(&sheet.text) {
                    note(document, &sheet.text, url::Url::parse(&sheet.base).ok());
                }
            }
        }
    }

    #[cfg(test)]
    pub(crate) fn attach_imported_sheets(&mut self, sheets: Vec<crate::http::PageSheet>) {
        self.attach_document_imports(self.document(), sheets);
    }

    /// Attach style sheets fetched for `@import` rules after the document
    /// was (`take_import_requests`); every sheet that may import them is
    /// restyled.
    pub(crate) fn attach_document_imports(
        &mut self,
        document: NodeId,
        sheets: Vec<crate::http::PageSheet>,
    ) {
        if sheets.is_empty() {
            return;
        }
        for sheet in sheets {
            self.document_imported_sheets
                .entry(document)
                .or_default()
                .insert(
                    sheet.url,
                    ImportedSheet {
                        text: author_sheet_text(sheet.text),
                        base: sheet.base,
                        cors_same_origin: sheet.cors_same_origin,
                        referrer_policy: sheet.referrer_policy,
                    },
                );
        }
        // A link's cascade text spliced the imports present when it arrived.
        let links: Vec<NodeId> = self
            .external_sheets
            .iter()
            .filter_map(|(&id, sheet)| {
                (self.owner_document(id) == Some(document) && contains_import(&sheet.text))
                    .then_some(id)
            })
            .collect();
        for id in links {
            let Some(linked) = self.external_sheets.get(&id) else {
                continue;
            };
            let base = url::Url::parse(&linked.base).ok();
            if let Some(cascade) = self.splice_imported_sheets(
                &linked.text,
                base.as_ref(),
                Some(&linked.location),
                Some(id),
            ) && let Some(linked) = self.external_sheets.get_mut(&id)
            {
                linked.cascade = cascade;
            }
        }
        self.touch_style();
    }

    pub(crate) fn set_cssom_sheet(
        &mut self,
        id: NodeId,
        text: String,
        media: String,
        disabled: bool,
    ) {
        self.set_cssom_rules(id, &[text], media, disabled);
    }

    pub(crate) fn set_cssom_rules(
        &mut self,
        id: NodeId,
        rules: &[String],
        media: String,
        disabled: bool,
    ) {
        if !matches!(self.tag_name(id), Some("style" | "link"))
            && !(self.is_style_pi(id) && self.external_sheets.contains_key(&id))
        {
            return;
        }
        let mut offset = 0;
        let rule_starts = rules
            .iter()
            .map(|rule| {
                let start = offset;
                offset += rule.len() + 1;
                start
            })
            .collect();
        self.touch_style_at(id);
        self.cssom_sheets.insert(
            id,
            Sheet {
                text: rules.join("\n"),
                rule_starts,
                text_revision: self.epoch(),
                media,
                disabled,
            },
        );
    }

    /// CSSOM #insert-a-css-rule. Publish the insertion synchronously,
    /// including normal style invalidation. If another wrapper has edited
    /// the same sheet, leave the full update to the caller.
    pub(crate) fn insert_cssom_rule(
        &mut self,
        id: NodeId,
        revision: u64,
        index: usize,
        mut rule: String,
        media: String,
        disabled: bool,
    ) -> bool {
        if self
            .cssom_sheets
            .get(&id)
            .is_none_or(|sheet| sheet.text_revision != revision || index > sheet.rule_starts.len())
        {
            return false;
        }
        self.touch_style_at(id);
        let next = self.epoch();
        let sheet = self.cssom_sheets.get_mut(&id).expect("checked sheet");
        // Match the full serialization's newline join, including an
        // insertion before the first rule and into the empty list.
        if let Some(&start) = sheet.rule_starts.get(index) {
            rule.push('\n');
            sheet.text.insert_str(start, &rule);
            for offset in &mut sheet.rule_starts[index..] {
                *offset += rule.len();
            }
            sheet.rule_starts.insert(index, start);
        } else {
            if index != 0 {
                sheet.text.push('\n');
            }
            sheet.rule_starts.push(sheet.text.len());
            sheet.text.push_str(&rule);
        }
        sheet.text_revision = next;
        sheet.media = media;
        sheet.disabled = disabled;
        true
    }
}

/// Fast rejection before tokenizing. An escaped at-keyword can still
/// be an import; let the CSS Syntax parser decide in that case.
pub(crate) fn contains_import(css: &str) -> bool {
    css.match_indices('@').any(|(i, _)| {
        let rest = &css.as_bytes()[i + 1..];
        rest.get(..6)
            .is_some_and(|s| s.eq_ignore_ascii_case(b"import"))
            || rest[..rest.len().min(6)].contains(&b'\\')
    })
}

pub(super) fn valid_property_name(name: &str) -> bool {
    let mut chars = name.chars();
    let Some(first) = chars.next() else {
        return false;
    };
    (first.is_ascii_alphabetic() || first == '-' || first == '_' || !first.is_ascii())
        && chars.all(|c| c.is_ascii_alphanumeric() || c == '-' || c == '_' || !c.is_ascii())
        && name != "-"
        && name != "--"
}

/// Reject bad strings, unmatched delimiters and top-level declaration
/// separators. Nested blocks, including semicolons in custom properties,
/// remain component values; no string is searched for syntax inside itself.
pub(crate) fn valid_value(value: &str) -> bool {
    let mut blocks = Vec::new();
    let mut quote = None;
    let mut escaped = false;
    for c in value.chars() {
        if escaped {
            escaped = false;
            continue;
        }
        if c == '\\' {
            escaped = true;
            continue;
        }
        if let Some(q) = quote {
            if c == q {
                quote = None;
            } else if matches!(c, '\n' | '\r' | '\x0c') {
                return false;
            }
            continue;
        }
        match c {
            '\'' | '"' => quote = Some(c),
            '(' => blocks.push(')'),
            '[' => blocks.push(']'),
            '{' => blocks.push('}'),
            ')' | ']' | '}' if blocks.pop() != Some(c) => return false,
            ';' | '!' if blocks.is_empty() => return false,
            _ => {}
        }
    }
    quote.is_none() && blocks.is_empty() && !escaped
}

// CSSOM #concept-declarations-specified-order stores longhands. The cascade
// expander also retains the raw background and background-position shorthands
// for internal reads. CSSOM exposes the resulting longhands, including both
// position axes (CSS Backgrounds 4 #background-position-longhands).
fn longhands(property: &str, value: &str) -> Vec<(String, String)> {
    expand_box_shorthand(property, value)
        .into_iter()
        .filter(|(name, _)| name != property || is_tracked(name))
        .filter(|(name, _)| name != "background-position")
        .map(|(name, value)| {
            if !matches!(name.as_str(), "background-size" | "background-image")
                || wide_keyword(&value).is_some()
                || pending_shorthand(&value).is_some()
                || has_substitution_function(&value)
            {
                return (name, value);
            }
            let value = match name.as_str() {
                "background-size" => {
                    background_size_value(&value, |part| Some(part.to_owned())).unwrap_or(value)
                }
                "background-image" => split_top_level_commas(&value)
                    .into_iter()
                    .map(|image| {
                        let image = image.trim();
                        let mut parser = cssparser::Parser::new(image);
                        if let Ok(url) = parser.expect_url()
                            && parser.is_exhausted()
                        {
                            format!("url({})", properties::string_text(&url))
                        } else {
                            image.to_string()
                        }
                    })
                    .collect::<Vec<_>>()
                    .join(", "),
                _ => value,
            };
            (name, value)
        })
        .collect()
}

/// CSS Backgrounds 4 #bg-position-serialization and CSS Values 4
/// #position-serialization. Serialize the x axis first. If either axis is
/// an edge and offset, a length on the other axis requires its origin too
/// so that the three- or four-component syntax can be parsed back.
fn background_position_value(x: &str, y: &str) -> Option<String> {
    let xs = split_top_level_commas(x);
    let ys = split_top_level_commas(y);
    if xs.len() != ys.len() || has_substitution_function(x) || has_substitution_function(y) {
        return None;
    }
    Some(
        xs.into_iter()
            .zip(ys)
            .map(|(x, y)| {
                let mut x = split_top_level_ws(x);
                let mut y = split_top_level_ws(y);
                if x.is_empty()
                    || y.is_empty()
                    || matches!(x[0], "x-start" | "x-end")
                    || matches!(y[0], "y-start" | "y-end")
                {
                    return None;
                }
                if x.len() == 2 || y.len() == 2 {
                    if x.len() == 1 && !matches!(x[0], "left" | "right" | "center") {
                        x.insert(0, "left");
                    }
                    if y.len() == 1 && !matches!(y[0], "top" | "bottom" | "center") {
                        y.insert(0, "top");
                    }
                }
                Some(format!("{} {}", x.join(" "), y.join(" ")))
            })
            .collect::<Option<Vec<_>>>()?
            .join(", "),
    )
}

/// CSS Backgrounds 4 #bg-size-serialization. Emit both dimensions, including
/// the default `auto auto` pair. `cover` and `contain` each use one keyword.
fn background_size_value(value: &str, length: impl Fn(&str) -> Option<String>) -> Option<String> {
    let size = |part: &str| {
        if part.eq_ignore_ascii_case("auto") {
            Some("auto".into())
        } else {
            length(part)
        }
    };
    Some(
        split_top_level_commas(value)
            .into_iter()
            .map(|layer| match split_top_level_ws(layer).as_slice() {
                [keyword]
                    if keyword.eq_ignore_ascii_case("cover")
                        || keyword.eq_ignore_ascii_case("contain") =>
                {
                    Some(keyword.to_ascii_lowercase())
                }
                [width] => Some(format!("{} auto", size(width)?)),
                [width, height] => Some(format!("{} {}", size(width)?, size(height)?)),
                _ => None,
            })
            .collect::<Option<Vec<_>>>()?
            .join(", "),
    )
}

/// CSS Backgrounds 4 #background-position and #background-size.
/// Computed positions use offsets from the top-left origin. Size dimensions
/// and offsets resolve absolute units through CSS Values math while keeping
/// percentage offsets relative to the eventual positioning area.
pub(super) fn computed_background_longhand<B: StyleBackend + ?Sized>(
    dom: &ComputeView<'_, B>,
    id: NodeId,
    pseudo: Option<PseudoEl>,
    name: &str,
    value: &str,
) -> Option<String> {
    let length = |part: &str, minimum| {
        properties::computed_length_percentage(dom, id, pseudo, part, minimum)
    };
    if name == "background-size" {
        let size = background_size_value(value, |part| length(part, 0.0));
        return Some(size.unwrap_or_else(|| "auto auto".into()));
    }
    let (start, end) = match name {
        "background-position-x" => ("left", "right"),
        "background-position-y" => ("top", "bottom"),
        _ => return None,
    };
    // An explicitly inherited value can reach this helper before the
    // ordinary resolved style path. Use the declaration owner's writing mode.
    let physical = dom.physical_background_position(id, pseudo, name, value);
    let value = physical.as_deref().unwrap_or(value);
    let offset = |part: &str| length(part, f64::NEG_INFINITY);
    let layers = split_top_level_commas(value)
        .into_iter()
        .map(|layer| {
            let parts = split_top_level_ws(layer);
            let (first, amount) = match parts.as_slice() {
                [one] => (*one, None),
                [first, amount] => (*first, Some(*amount)),
                _ => return None,
            };
            let keyword = properties::ident(first).map(|keyword| keyword.to_ascii_lowercase());
            match (keyword.as_deref(), amount) {
                (Some("center"), None) => Some("50%".into()),
                (Some(edge), None) if edge == start => Some("0%".into()),
                (Some(edge), None) if edge == end => Some("100%".into()),
                (Some(edge), Some(amount)) if edge == start => offset(amount),
                (Some(edge), Some(amount)) if edge == end => {
                    let from_start = format!("calc(100% - {amount})");
                    offset(&from_start)
                }
                (None, None) => offset(first),
                _ => None,
            }
        })
        .collect::<Option<Vec<_>>>();
    Some(layers.map_or_else(|| "0%".into(), |layers| layers.join(", ")))
}

/// The longhands a supported property name sets, in canonical order: itself
/// for a longhand or custom property, its longhands for a shorthand, and
/// nothing for an unsupported name (CSSOM #concept-declarations-specified-order).
///
/// Serializing a declaration block asks this for every candidate shorthand
/// of every declaration, and every inline-style write serializes the whole
/// block (CSSOM #update-style-attribute-for). The answer depends only on the
/// name, so supported lowercase names are expanded once per thread. That set
/// is the finite property registry; author-chosen and custom names are never
/// retained.
pub(super) fn property_names(property: &str) -> std::rc::Rc<[String]> {
    thread_local! {
        static NAMES: RefCell<FxHashMap<String, std::rc::Rc<[String]>>> =
            RefCell::new(FxHashMap::default());
    }
    if property.starts_with("--") && property != "--" {
        return std::rc::Rc::from([property.to_string()]);
    }
    if let Some(names) = NAMES.with(|cache| cache.borrow().get(property).cloned()) {
        return names;
    }
    let names: std::rc::Rc<[String]> = property_names_uncached(property).into();
    if !names.is_empty() && !property.bytes().any(|b| b.is_ascii_uppercase()) {
        NAMES.with(|cache| {
            cache
                .borrow_mut()
                .insert(property.to_string(), names.clone())
        });
    }
    names
}

fn property_names_uncached(property: &str) -> Vec<String> {
    if !valid_property_name(property) {
        return vec![];
    }
    if property.starts_with("--") {
        return vec![property.into()];
    }
    // WHATWG Compatibility #css-simple-aliases: a legacy name alias is a
    // supported property that names its standard property's longhands.
    let property = legacy_name_alias(&property.to_ascii_lowercase()).unwrap_or(property);
    let names: Vec<_> = longhands(property, "initial")
        .into_iter()
        .map(|(name, _)| name)
        .collect();
    if names.is_empty() || names.iter().any(|name| !is_tracked(name)) {
        vec![]
    } else {
        names
    }
}

/// Web Animations #processing-a-keyframes-argument. Keep the declared
/// value, including relative units, for getKeyframes(). The target's
/// style is consulted later when building the effect's tracks.
pub(super) fn keyframe_component(property: &str, value: &str) -> Option<String> {
    let declarations = expanded(property, value);
    if declarations.is_empty() {
        return None;
    }
    let result = public_value(property, get(property, &declarations));
    (!result.is_empty() || property.starts_with("--")).then_some(result)
}

/// Parse with the same component and shorthand grammars used by the cascade.
/// Each tuple is (longhand name, value, important flag).
pub(super) fn expanded(property: &str, value: &str) -> Vec<(String, String, bool)> {
    expanded_in(property, value, false)
}

/// `expanded` for a declaration block whose Document is in quirks mode.
fn expanded_in(property: &str, value: &str, quirks: bool) -> Vec<(String, String, bool)> {
    let value = strip_css_comments(value);
    // CSSOM #parse-a-css-value parses a list of component values, so the end
    // of the value closes open blocks and strings as it does in a sheet.
    let value = close_at_end_of_input(value.trim());
    let value = value.as_ref();
    if !valid_value(value)
        || property_names(property).is_empty()
        || (!property.starts_with("--") && value.is_empty())
    {
        return vec![];
    }
    let property = properties::identifier_text(property);
    let Some((name, value, false)) = parse_decl_in(&format!("{property}:{value}"), quirks) else {
        return vec![];
    };
    let expanded = longhands(&name, &value);
    // CSSOM #parse-a-css-value and CSS Conditional 3 #support-definition
    // use the same grammar as a declaration in a stylesheet. Keep relative
    // units in the declaration and use their length type for validation.
    if expanded
        .iter()
        .any(|(name, value)| !accepts_longhand(name, &grammar_lengths(value)))
    {
        return vec![];
    }
    expanded
        .into_iter()
        .map(|(name, value)| {
            // CSSOM #serialize-a-css-component-value. A unitless zero in
            // a scroll inset or SVG geometry property is a zero-pixel length.
            let value = if name == "d" {
                super::svg_path::Data::from_css(&value, false).map_or(value, |path| path.css())
            } else if (name.starts_with("scroll-padding-")
                || name.starts_with("scroll-margin-")
                || matches!(name.as_str(), "x" | "y" | "cx" | "cy" | "r" | "rx" | "ry"))
                && value.parse::<f64>() == Ok(0.)
            {
                "0px".into()
            } else if value.starts_with("calc(")
                && length_percentage_minimum(logical_to_physical(&name).unwrap_or(&name)).is_some()
            {
                sorted_length_sum(&value).unwrap_or(value)
            } else {
                declared_colors(&name, &value).unwrap_or(value)
            };
            (name, value, false)
        })
        .collect()
}

/// CSS Values 4 #calc-serialize. In a declared sum of lengths and
/// percentages the units are still relative. Sort literal terms without
/// resolving them against an element or changing the input precision.
/// Leave nested expressions, substitutions and products to their grammars.
fn sorted_length_sum(value: &str) -> Option<String> {
    use cssparser::{Parser, Token};
    let mut parser = Parser::new(value.strip_prefix("calc(")?.strip_suffix(')')?);
    let mut subtract = false;
    let mut terms = Vec::new();
    loop {
        parser.skip_whitespace();
        let from = parser.position();
        let unit = match parser.next().ok()? {
            Token::Percentage { .. } => String::new(),
            Token::Dimension { unit, .. } => unit.to_ascii_lowercase(),
            _ => return None,
        };
        let token = parser.slice_from(from);
        terms.push((
            unit,
            subtract ^ token.starts_with('-'),
            token.trim_start_matches(['+', '-']),
        ));
        if parser.is_exhausted() {
            break;
        }
        subtract = match parser.next().ok()? {
            Token::Delim('+') => false,
            Token::Delim('-') => true,
            _ => return None,
        };
    }
    if terms.is_sorted_by(|a, b| a.0 <= b.0) {
        return None;
    }
    terms.sort_by(|a, b| a.0.cmp(&b.0));
    let mut result = String::from("calc(");
    for (i, (_, negative, term)) in terms.into_iter().enumerate() {
        if i > 0 {
            result.push_str(if negative { " - " } else { " + " });
        } else if negative {
            result.push('-');
        }
        result.push_str(term);
    }
    result.push(')');
    Some(result)
}

/// The longhands whose whole value is one `<color>`.
fn color_longhand(name: &str) -> bool {
    matches!(
        name,
        "color"
            | "background-color"
            | "border-top-color"
            | "border-right-color"
            | "border-bottom-color"
            | "border-left-color"
            | "border-block-start-color"
            | "border-block-end-color"
            | "border-inline-start-color"
            | "border-inline-end-color"
            | "outline-color"
            | "column-rule-color"
            | "text-decoration-color"
            | "text-emphasis-color"
            | "caret-color"
            | "accent-color"
            | "stop-color"
            | "flood-color"
            | "lighting-color"
            | "-webkit-text-fill-color"
            | "-webkit-text-stroke-color"
            | "-webkit-tap-highlight-color"
    )
}

/// CSSOM #serialize-a-css-component-value for a `<color>` of a declared
/// value (CSS Color 4 #resolving-sRGB-values and #serializing-sRGB-values):
/// a named color, system color, `transparent` or `currentcolor` keeps its
/// ASCII-lowercase keyword; a hex color or an `rgb()`, `rgba()`, `hsl()`,
/// `hsla()` or `hwb()` value is the corresponding sRGB color, serialized as
/// `rgb()`/`rgba()` (or as its own modern form when a component is
/// missing); other color spaces use their own serialization. Relative
/// colors and `color-mix()` keep their declared form.
fn declared_color(text: &str) -> Option<String> {
    let text = text.trim();
    let mut parser = cssparser::Parser::new(text);
    if let Ok(ident) = parser.expect_ident_cloned()
        && parser.is_exhausted()
    {
        return properties::is_color(text).then(|| ident.to_ascii_lowercase());
    }
    let lower = text.to_ascii_lowercase();
    if lower.contains("from") || lower.contains("color-mix") || lower.contains("var(") {
        return None;
    }
    properties::resolved_color(text)
}

/// The declared value `value` of longhand `name` with its `<color>`
/// components serialized as CSSOM requires (see `declared_color`), or None
/// when nothing changes. A color longhand's whole value is one color; in
/// any other property's value only hex colors and the sRGB color functions
/// are colors unambiguously (an identifier there may be a font family or a
/// custom ident), so only they are rewritten. Custom properties keep their
/// token streams.
fn declared_colors(name: &str, value: &str) -> Option<String> {
    if name.starts_with("--")
        || wide_keyword(value).is_some()
        || pending_shorthand(value).is_some()
        || value.starts_with(PENDING_BOX_SHORTHAND)
        || has_substitution_function(value)
    {
        return None;
    }
    if color_longhand(name) {
        return declared_color(value).filter(|color| color != value);
    }
    if !value.contains(['#', '(']) {
        return None;
    }
    // CSS Syntax 3 #consume-a-component-value. A hash inside a URL
    // (including a quoted URL with parentheses), string, comment or
    // escaped identifier is not a color. Use token offsets throughout.
    fn visit(
        parser: &mut cssparser::Parser<'_>,
        text: &str,
        out: &mut String,
        copied: &mut usize,
        depth: usize,
    ) -> Result<(), cssparser::ParseError<()>> {
        use cssparser::Token;
        loop {
            let start = parser.position();
            let Ok(token) = parser.next_including_whitespace_and_comments() else {
                break;
            };
            let color = match token {
                Token::Hash(digits) | Token::IDHash(digits)
                    if matches!(digits.len(), 3 | 4 | 6 | 8)
                        && digits.bytes().all(|b| b.is_ascii_hexdigit()) =>
                {
                    if text[start.byte_index() + 1..].starts_with(digits.as_ref()) {
                        declared_color(parser.slice_from(start))
                    } else {
                        declared_color(&format!("#{digits}"))
                    }
                }
                Token::Function(_)
                | Token::ParenthesisBlock
                | Token::SquareBracketBlock
                | Token::CurlyBracketBlock => {
                    let mut color_fn = None;
                    let mut url = false;
                    if let Token::Function(name) = token {
                        color_fn = ["rgb", "rgba", "hsl", "hsla", "hwb"]
                            .into_iter()
                            .find(|candidate| name.eq_ignore_ascii_case(candidate));
                        url = name.eq_ignore_ascii_case("url");
                    }
                    let arguments = parser.position();
                    parser.parse_nested_block(|block| {
                        if !url && color_fn.is_none() && depth < 64 {
                            visit(block, text, out, copied, depth + 1)
                        } else {
                            while block.next_including_whitespace_and_comments().is_ok() {}
                            Ok(())
                        }
                    })?;
                    let Some(name) = color_fn else { continue };
                    let raw = parser.slice_from(start);
                    if arguments.byte_index() - start.byte_index() == name.len() + 1 {
                        declared_color(raw)
                    } else {
                        declared_color(&format!("{name}({}", parser.slice_from(arguments)))
                    }
                }
                _ => continue,
            };
            if let Some(color) = color
                && color != parser.slice_from(start)
            {
                out.push_str(&text[*copied..start.byte_index()]);
                out.push_str(&color);
                *copied = parser.position().byte_index();
            }
        }
        Ok(())
    }
    let mut out = String::new();
    let mut copied = 0;
    visit(
        &mut cssparser::Parser::new(value),
        value,
        &mut out,
        &mut copied,
        0,
    )
    .ok()?;
    if copied == 0 {
        return None;
    }
    out.push_str(&value[copied..]);
    Some(out)
}

pub(super) fn supports(property: &str, value: &str) -> bool {
    !expanded(&property.to_ascii_lowercase(), value).is_empty()
}

/// CSS Anchor Positioning 1 §2: serialize `none | <dashed-ident>#` after CSS
/// Syntax has decoded identifier escapes. Names retain their case.
pub(super) fn anchor_name_value(value: &str) -> Option<String> {
    let mut parser = cssparser::Parser::new(value);
    let names: Vec<String> = parser
        .parse_comma_separated(|parser| {
            Ok::<_, cssparser::ParseError<()>>(parser.expect_ident_cloned()?.to_string())
        })
        .ok()?;
    if !parser.is_exhausted() {
        return None;
    }
    if names.len() == 1 && names[0].eq_ignore_ascii_case("none") {
        return Some(String::from("none"));
    }
    if names
        .iter()
        .any(|name| !name.starts_with("--") || name.len() <= 2)
    {
        return None;
    }
    Some(
        names
            .iter()
            .map(|name| properties::identifier_text(name))
            .collect::<Vec<_>>()
            .join(", "),
    )
}

/// Parse the complete Conditional Rules grammar before evaluating it.
/// Invalid syntax is distinct from an unknown, false feature, so negation
/// cannot turn a malformed condition into a matching rule.
pub(super) fn condition(text: &str) -> Option<bool> {
    fn evaluate(text: &str, depth: usize) -> Option<bool> {
        if depth > 64 {
            return None;
        }
        let tokens = split_top_level_ws(text);
        if tokens.len() == 2 && tokens[0].eq_ignore_ascii_case("not") {
            return Some(!term(tokens[1], depth + 1)?);
        }
        if tokens.len() == 1 {
            return term(tokens[0], depth + 1);
        }
        if tokens.len() < 3 || tokens.len().is_multiple_of(2) {
            return None;
        }
        let and = tokens[1].eq_ignore_ascii_case("and");
        if !and && !tokens[1].eq_ignore_ascii_case("or") {
            return None;
        }
        let mut value = term(tokens[0], depth + 1)?;
        for pair in tokens[1..].chunks(2) {
            if !pair[0].eq_ignore_ascii_case(tokens[1]) {
                return None;
            }
            let next = term(pair[1], depth + 1)?;
            value = if and { value && next } else { value || next };
        }
        Some(value)
    }
    fn term(text: &str, depth: usize) -> Option<bool> {
        if depth > 64 || !valid_value(text) {
            return None;
        }
        if let Some(inner) = text.strip_prefix('(').and_then(|t| t.strip_suffix(')')) {
            if let Some(value) = evaluate(inner, depth + 1) {
                return Some(value);
            }
            if let Some((prop, value, _)) = parse_decl(inner) {
                return Some(supports(&prop, &value));
            }
            return Some(false); // <general-enclosed>
        }
        let open = text.find('(')?;
        if !valid_property_name(&text[..open]) || !text.ends_with(')') {
            return None;
        }
        if text[..open].eq_ignore_ascii_case("selector") {
            let selector = &text[open + 1..text.len() - 1];
            // Conditional Rules 4 accepts one complex selector, not a list.
            return Some(split_top_level(selector, ',').len() == 1 && selector_parses(selector));
        }
        Some(false)
    }
    let text = strip_css_comments(text);
    evaluate(text.trim(), 0)
}

/// CSS Compositing 2 `<blend-mode>`.
const BLEND_MODES: &str = "normal darken multiply color-burn lighten screen color-dodge overlay \
    soft-light hard-light difference exclusion hue saturation color luminosity";

pub(super) fn accepts_longhand(property: &str, value: &str) -> bool {
    if property.starts_with("--")
        || value.starts_with(PENDING_BOX_SHORTHAND)
        || has_substitution_function(value)
        || wide_keyword(value).is_some()
    {
        return true;
    }
    if !is_tracked(property) || value.is_empty() {
        return false;
    }
    let property = logical_to_physical(property).unwrap_or(property);
    if property == "d" {
        return super::svg_path::Data::from_css(value, false).is_some();
    }

    if property == "anchor-name" {
        return anchor_name_value(value).is_some();
    }
    // The supported properties without a dedicated check below.
    if let Some(valid) = properties::grammar::valid(property, value) {
        return valid;
    }
    // CSS Values 4 #calc-type-checking: a math function must resolve to one
    // of the property's numeric productions (`parse_decl_in` checks whole
    // declarations; this also covers longhands expanded from shorthands).
    // The literal grammar below then checks the value it stands for.
    let Ok(value) = properties::numeric::specified_literals(property, value) else {
        return false;
    };
    let lower = value.to_ascii_lowercase();
    let value = lower.as_str();
    let one_of = |values: &str| values.split_ascii_whitespace().any(|v| v == value);
    match property {
        "display" => one_of(
            "none contents block inline inline-block flow-root list-item flex inline-flex grid inline-grid table inline-table table-caption table-cell table-row table-row-group table-header-group table-footer-group table-column table-column-group -webkit-box -webkit-inline-box",
        ),
        // WHATWG Compatibility #css-keyword-mappings: `-webkit-sticky`.
        "overlay" => one_of("none auto"),
        "position" => one_of("static relative absolute fixed sticky -webkit-sticky"),
        // CSS Display 4 #visibility.
        "content-visibility" => one_of("visible hidden auto"),
        "visibility" => one_of("visible hidden force-hidden collapse"),
        "box-sizing" => one_of("content-box border-box"),
        "field-sizing" => one_of("fixed content"),
        "text-rendering" => one_of("auto optimizespeed optimizelegibility geometricprecision"),
        // CSS UI 4 #appearance-switching, including the compatibility values.
        "appearance" => one_of(
            "none auto base base-select searchfield textarea checkbox radio menulist listbox meter progress-bar button textfield menulist-button",
        ),
        // CSS Logical 1 #float-clear adds the flow-relative values.
        "float" => one_of("none left right inline-start inline-end"),
        "clear" => one_of("none left right both inline-start inline-end"),
        "direction" => one_of("ltr rtl"),
        // CSS Writing Modes 4 #unicode-bidi.
        "unicode-bidi" => one_of("normal embed isolate bidi-override isolate-override plaintext"),
        "flex-direction" => one_of("row row-reverse column column-reverse"),
        "flex-wrap" => one_of("nowrap wrap wrap-reverse"),
        // CSS Overflow 4 #overflow-control: `overlay` is a legacy alias of
        // `auto`.
        "overflow" => {
            split_top_level_ws(value).len() <= 2
                && split_top_level_ws(value).iter().all(|v| {
                    matches!(
                        *v,
                        "visible" | "hidden" | "clip" | "scroll" | "auto" | "overlay"
                    )
                })
        }
        "overflow-x" | "overflow-y" => one_of("visible hidden clip scroll auto overlay"),
        "overflow-anchor" => one_of("auto none"),
        "scroll-behavior" => one_of("auto smooth"),
        "overscroll-behavior-x" | "overscroll-behavior-y" => one_of("auto contain none chain"),
        "touch-action" => crate::touch::TouchAction::parse(value).is_some(),
        "overflow-wrap" => one_of("normal break-word anywhere"),
        "word-break" => one_of("normal break-all keep-all break-word"),
        "text-wrap-mode" => one_of("wrap nowrap"),
        "text-wrap-style" => one_of("auto balance stable pretty avoid-short-last-line"),
        "white-space" => crate::layout2::WhiteSpace::components(value).is_some(),
        "white-space-collapse" => {
            one_of("collapse preserve preserve-breaks preserve-spaces break-spaces")
        }
        "writing-mode" => one_of("horizontal-tb vertical-rl vertical-lr sideways-rl sideways-lr"),
        "text-orientation" => one_of("mixed upright sideways"),
        "text-combine-upright" => one_of("none all"),
        "text-transform" => crate::layout2::TextTransform::from_css(value).is_some(),
        "animation-composition" => split_top_level_commas(value)
            .iter()
            .all(|item| animations::Composition::parse(item).is_some()),
        // CSS Text 3 #text-align-property, with the legacy -webkit-/-moz-
        // descendant-alignment keywords layout implements.
        "text-align" => one_of(
            "start end left right center justify match-parent -webkit-match-parent \
             -webkit-left -webkit-right -webkit-center -moz-left -moz-right -moz-center",
        ),
        "text-overflow" => one_of("clip ellipsis"),
        "ruby-position" => {
            one_of("alternate over under inter-character")
                || matches!(
                    value
                        .split_ascii_whitespace()
                        .collect::<Vec<_>>()
                        .as_slice(),
                    ["alternate", "under" | "over"] | ["under" | "over", "alternate"]
                )
        }
        "math-depth" => super::mathml::depth(value).is_some(),
        "math-style" | "math-shift" => one_of("normal compact"),
        "ruby-align" => one_of("start center space-between space-around"),
        "ruby-merge" => one_of("auto separate merge"),
        "ruby-overhang" => one_of("auto spaces none"),
        "-webkit-line-clamp" => value == "none" || value.parse::<usize>().is_ok_and(|n| n > 0),
        "-webkit-box-orient" => one_of("horizontal vertical inline-axis block-axis"),
        "object-fit" => one_of("fill contain cover none scale-down"),
        "image-rendering" => one_of("auto smooth high-quality crisp-edges pixelated"),
        "table-layout" => one_of("auto fixed"),
        "border-collapse" => one_of("collapse separate"),
        "caption-side" => one_of("top bottom"),
        "list-style-position" => one_of("inside outside"),
        "column-fill" => one_of("auto balance balance-all"),
        "column-span" => one_of("none all"),
        // CSS Fragmentation 3 #break-between / #break-within (with
        // css-break-4's `always` and `all`).
        "break-before" | "break-after" => one_of(
            "auto avoid always all avoid-page page left right recto verso avoid-column column \
             avoid-region region",
        ),
        "break-inside" => one_of("auto avoid avoid-page avoid-column avoid-region"),
        "orphans" | "widows" => value.parse::<u32>().is_ok_and(|n| n > 0),
        "container-type" => one_of("normal size inline-size"),
        "interactivity" => one_of("auto inert"),
        "isolation" => one_of("auto isolate"),
        // CSS Compositing 2 #mix-blend-mode / #background-blend-mode.
        "mix-blend-mode" => one_of(&format!("{BLEND_MODES} plus-lighter")),
        "background-blend-mode" => split_top_level(value, ',').iter().all(|mode| {
            BLEND_MODES
                .split_ascii_whitespace()
                .any(|m| m == mode.trim())
        }),
        "filter" | "backdrop-filter" => crate::layout2::filter::valid(value),
        "clip-path" => value == "none" || crate::layout2::clip_path::supports(value),
        "z-index" => value == "auto" || crate::dom::css_integer(value).is_some(),
        "order" => crate::dom::css_integer(value).is_some(),
        "column-count" => value == "auto" || value.parse::<u32>().is_ok_and(|n| n > 0),
        "flex-grow" | "flex-shrink" => value.parse::<f32>().is_ok_and(|n| n.is_finite() && n >= 0.),
        "opacity" | "fill-opacity" | "stroke-opacity" | "stop-opacity" => value
            .trim_end_matches('%')
            .parse::<f32>()
            .is_ok_and(f32::is_finite),
        "font-weight" => {
            one_of("normal bold bolder lighter")
                || value
                    .parse::<f32>()
                    .is_ok_and(|n| (1. ..=1000.).contains(&n))
        }
        "font-style" => properties::fonts::font_style(value).is_some(),
        p if properties::fonts::owns(p) => properties::fonts::specified(p, value).is_some(),
        // SVG 2 painting.html #SpecifyingPaint: `<paint> = none | <color> |
        // <url> [none | <color>]? | context-fill | context-stroke`.
        "fill" | "stroke" => {
            one_of("none context-fill context-stroke")
                || supports_color_value(value)
                || crate::dom::css_url_prefix(value).is_some_and(|(_, rest)| {
                    let rest = rest.trim();
                    rest.is_empty()
                        || rest.eq_ignore_ascii_case("none")
                        || supports_color_value(rest)
                })
        }
        "text-decoration-style" => one_of("solid double dotted dashed wavy"),
        "-webkit-text-stroke-width" => text_stroke_width_px(
            value,
            crate::layout2::Units {
                zoom: 1.,
                fs: 16.,
                root: 16.,
                ch: 8.,
            },
            (100., 100.),
        )
        .is_some(),
        p if p.ends_with("-style")
            && (p.starts_with("border-") || p == "outline-style" || p == "column-rule-style") =>
        {
            one_of("none hidden solid double dotted dashed groove ridge inset outset")
                || p == "outline-style" && value == "auto"
        }
        // CSS UI 4 #caret-color and #outline-color take `auto` too.
        p if is_color_property(p) || p == "caret-color" => {
            supports_color_value(value)
                || matches!(p, "caret-color" | "outline-color") && value == "auto"
        }
        // The grammar's permitted keywords are distinct from its length arm.
        p if property_rejects_unitless_nonzero_length(p)
            && !matches!(
                p,
                "box-shadow"
                    | "text-shadow"
                    | "background-position"
                    | "background-size"
                    | "object-position"
                    | "transform-origin"
                    | "translate"
            ) =>
        {
            // CSS Scroll Snap 1 #scroll-padding and #scroll-margin.
            if p.starts_with("scroll-margin-") && value.contains('%') {
                return false;
            }
            if p.starts_with("scroll-padding-")
                && value.starts_with('-')
                && value[1..].starts_with(|c: char| c.is_ascii_digit() || c == '.')
                && value
                    .trim_end_matches(|c: char| c.is_ascii_alphabetic() || c == '%')
                    .parse::<f32>()
                    .is_ok_and(|n| n < 0.)
            {
                return false;
            }
            let allowed_keyword = match p {
                p if p.starts_with("scroll-padding-") => value == "auto",
                "width" | "height" | "min-width" | "min-height" | "flex-basis" => {
                    one_of("auto min-content max-content fit-content stretch")
                        || p == "flex-basis" && value == "content"
                }
                "max-width" | "max-height" => {
                    one_of("none min-content max-content fit-content stretch")
                }
                "top" | "right" | "bottom" | "left" | "margin-top" | "margin-right"
                | "margin-bottom" | "margin-left" | "column-width" => value == "auto",
                "font-size" => one_of(
                    "xx-small x-small small medium large x-large xx-large xxx-large smaller larger math",
                ),
                "line-height" | "letter-spacing" | "word-spacing" | "row-gap" | "column-gap" => {
                    value == "normal"
                }
                "vertical-align" => one_of(
                    "baseline sub super text-top text-bottom middle top bottom \
                     -webkit-baseline-middle",
                ),
                p if p.ends_with("-width")
                    && (p.starts_with("border-")
                        || p == "outline-width"
                        || p == "column-rule-width") =>
                {
                    one_of("thin medium thick")
                }
                _ => false,
            };
            if allowed_keyword {
                return true;
            }
            let tokens = split_top_level_ws(value);
            let max = if p.ends_with("-radius") { 2 } else { 1 };
            !tokens.is_empty()
                && tokens.len() <= max
                && tokens.iter().all(|token| {
                    use crate::layout2::value::{Len, Vp};
                    if token.parse::<f32>().is_ok_and(|n| n != 0.) {
                        return false;
                    }
                    match Len::parse(
                        token,
                        crate::layout2::Units {
                            zoom: 1.,
                            fs: 16.,
                            root: 16.,
                            ch: 8.,
                        },
                        Vp { w: 100., h: 100. },
                    ) {
                        Some(Len::Val(_)) => true,
                        Some(Len::FitContentLimit(_)) => matches!(
                            p,
                            "width"
                                | "height"
                                | "min-width"
                                | "min-height"
                                | "max-width"
                                | "max-height"
                                | "flex-basis"
                        ),
                        _ => false,
                    }
                })
        }
        _ => true,
    }
}

#[cfg(test)]
fn parse(text: &str) -> Vec<(String, String, bool)> {
    parse_in(text, false)
}

#[cfg(test)]
pub(super) fn tests_parse(text: &str) -> Vec<(String, String, bool)> {
    parse(text)
}

#[cfg(test)]
pub(super) fn tests_get(property: &str, declarations: &[(String, String, bool)]) -> String {
    get(property, declarations)
}

/// `parse` for a declaration block whose Document is in quirks mode.
pub(super) fn parse_in(text: &str, quirks: bool) -> Vec<(String, String, bool)> {
    let text = strip_css_comments(text);
    let mut result: Vec<(String, String, bool)> = vec![];
    for decl in split_top_level(&text, ';') {
        let Some((property, value, important)) = parse_decl_in(decl, quirks) else {
            continue;
        };
        for (name, value, _) in expanded_in(&property, &value, quirks) {
            if let Some(index) = result.iter().position(|(key, _, _)| *key == name) {
                if !important && result[index].2 {
                    continue;
                }
                result.remove(index);
            }
            result.push((name, value, important));
        }
    }
    result
}

// CSS Backgrounds 3 #border-shorthands and CSSOM #serialize-a-css-value.
// Omit initial components, retaining the keyword none when all three
// are initial. Resolved (used) widths still serialize independently.
fn border_side(values: &[&str]) -> String {
    let compact = values
        .iter()
        .zip(["medium", "none", "currentcolor"])
        .filter_map(|(text, initial)| (!text.eq_ignore_ascii_case(initial)).then_some(*text))
        .collect::<Vec<_>>();
    if compact.is_empty() {
        "none".into()
    } else {
        compact.join(" ")
    }
}

// CSSOM #serialize-a-css-value. Drop trailing grid lines only when
// parsing the shorter form would reproduce each omitted longhand.
fn serialize_grid_placement(lines: &[&str]) -> String {
    let mut n = lines.len();
    while n > 1 {
        let from = if n == 4 { 1 } else { 0 };
        if lines[n - 1] != grid_line_default(lines[from]) {
            break;
        }
        n -= 1;
    }
    lines[..n].join(" / ")
}

fn get(property: &str, declarations: &[(String, String, bool)]) -> String {
    let names = property_names(property);
    let values: Option<Vec<_>> = names
        .iter()
        .map(|name| declarations.iter().find(|(key, _, _)| key == name))
        .collect();
    let Some(values) = values.filter(|v| !v.is_empty()) else {
        return String::new();
    };
    if values.iter().any(|v| v.2 != values[0].2) {
        return String::new();
    }
    if values.len() == 1 {
        return if pending_shorthand(&values[0].1).is_some() {
            String::new()
        } else {
            values[0].1.clone()
        };
    }
    if values.iter().all(|v| v.1 == values[0].1) && wide_keyword(&values[0].1).is_some() {
        return values[0].1.clone();
    }
    if values.iter().any(|v| wide_keyword(&v.1).is_some()) {
        return String::new();
    }
    if let Some((shorthand, raw)) = pending_shorthand(&values[0].1) {
        return if shorthand == property && values.iter().all(|v| v.1 == values[0].1) {
            raw.to_string()
        } else {
            String::new()
        };
    }
    if values.iter().any(|v| pending_shorthand(&v.1).is_some()) {
        return String::new();
    }
    let v: Vec<_> = values.iter().map(|v| v.1.as_str()).collect();
    match property {
        "transition" => serialize_transitions(&v),
        "background" => {
            let [color, image, repeat, x, y, size, origin, clip, attachment] = v.as_slice() else {
                return String::new();
            };
            let Some(position) = background_position_value(x, y) else {
                return String::new();
            };
            background_value(&[
                color, image, repeat, &position, size, origin, clip, attachment,
            ])
        }
        "background-position" => background_position_value(v[0], v[1]).unwrap_or_default(),
        "mask" => mask_value(&v),
        "white-space" => match v.as_slice() {
            ["collapse", "wrap"] => "normal".into(),
            ["collapse", "nowrap"] => "nowrap".into(),
            ["preserve", "nowrap"] => "pre".into(),
            ["preserve", "wrap"] => "pre-wrap".into(),
            ["preserve-breaks", "wrap"] => "pre-line".into(),
            [collapse, "wrap"] => (*collapse).into(),
            _ => v.join(" "),
        },
        "text-wrap" => match v.as_slice() {
            ["wrap", "auto"] => "wrap".into(),
            ["nowrap", "auto"] => "nowrap".into(),
            ["wrap", style] => (*style).into(),
            _ => v.join(" "),
        },
        "margin" | "padding" | "scroll-margin" | "scroll-padding" | "inset" | "border-width"
        | "border-style" | "border-color" => compress_four(&v),
        // CSS Backgrounds 3 #propdef-border sets all four sides alike and
        // resets border-image; CSSOM #serialize-a-css-value returns the empty
        // string when the shorthand cannot exactly represent the longhands.
        "border-top" | "border-right" | "border-bottom" | "border-left" if v.len() == 3 => {
            border_side(&v)
        }
        "border" if v.len() == 12 + BORDER_IMAGE_LONGHANDS.len() => {
            let (sides, image) = v.split_at(12);
            if sides.chunks(3).all(|side| side == &sides[..3])
                && image
                    .iter()
                    .zip(BORDER_IMAGE_LONGHANDS)
                    .all(|(value, (_, initial))| *value == initial)
            {
                border_side(&sides[..3])
            } else {
                String::new()
            }
        }
        "font" | "font-variant" | "font-synthesis" => {
            let names = property_names(property);
            let longhand = |name: &str| {
                names
                    .iter()
                    .position(|n| n == name)
                    .and_then(|index| v.get(index))
                    .map(|value| value.to_string())
            };
            match property {
                "font" => properties::fonts::serialize_font(&longhand),
                "font-variant" => properties::fonts::serialize_variant(&longhand),
                _ => properties::fonts::serialize_synthesis(&longhand),
            }
            .unwrap_or_default()
        }
        "grid-row" | "grid-column" | "grid-area" => serialize_grid_placement(&v),
        "gap"
        | "place-items"
        | "place-self"
        | "place-content"
        | "overflow"
        | "contain-intrinsic-size"
        | "scroll-padding-block"
        | "scroll-padding-inline"
        | "scroll-margin-block"
        | "scroll-margin-inline"
            if v.len() == 2 && v[0] == v[1] =>
        {
            v[0].into()
        }
        "border-radius" if v.len() == 4 => {
            let sides: Vec<_> = v.iter().map(|v| split_top_level_ws(v)).collect();
            let x: Vec<_> = sides.iter().map(|v| v[0]).collect();
            let y: Vec<_> = sides.iter().map(|v| *v.get(1).unwrap_or(&v[0])).collect();
            let x = compress_four(&x);
            let y = compress_four(&y);
            if x == y { x } else { format!("{x} / {y}") }
        }
        _ => v.join(" "),
    }
}

/// CSS Backgrounds 3 #background and CSSOM #serialize-a-css-value: reconstruct
/// each layer in grammar order, omitting defaults only when it preserves all
/// longhands. Unequal list lengths cannot round-trip through the shorthand.
fn background_value(values: &[&str]) -> String {
    let [
        color,
        image,
        repeat,
        position,
        size,
        origin,
        clip,
        attachment,
    ] = values
    else {
        return String::new();
    };
    let lists: Vec<_> = [image, repeat, position, size, origin, clip, attachment]
        .into_iter()
        .map(|v| {
            split_top_level_commas(v)
                .into_iter()
                .map(str::trim)
                .collect::<Vec<_>>()
        })
        .collect();
    let count = lists[0].len();
    if count == 0 || lists.iter().any(|list| list.len() != count) {
        return String::new();
    }
    (0..count)
        .map(|i| {
            let mut parts = Vec::new();
            if lists[0][i] != "none" {
                parts.push(lists[0][i].to_string());
            }
            let sized = !matches!(lists[3][i], "auto" | "auto auto");
            if lists[2][i] != "0% 0%" || sized {
                parts.push(lists[2][i].to_string());
                if sized {
                    parts.push(format!("/ {}", lists[3][i]));
                }
            }
            if lists[1][i] != "repeat" {
                parts.push(lists[1][i].to_string());
            }
            if lists[6][i] != "scroll" {
                parts.push(lists[6][i].to_string());
            }
            let (origin, clip) = (lists[4][i], lists[5][i]);
            if (origin, clip) != ("padding-box", "border-box") {
                // CSS Backgrounds 4 #background: a clip-only component
                // itself sets the origin to border-box.
                if origin != "border-box" || !background_clip_only(clip) {
                    parts.push(origin.to_string());
                }
                if clip != origin {
                    parts.push(clip.to_string());
                }
            }
            if i + 1 == count && *color != "transparent" {
                parts.push((*color).to_string());
            }
            if parts.is_empty() {
                "none".to_string()
            } else {
                parts.join(" ")
            }
        })
        .collect::<Vec<_>>()
        .join(", ")
}

/// CSS Masking 1 #the-mask: each `<mask-layer>` in grammar order, omitting
/// initial components. One box serializes when mask-origin and mask-clip
/// agree (or mask-clip is `no-clip` over the initial origin, which `no-clip`
/// alone restores). Unequal list lengths cannot round-trip.
fn mask_value(values: &[&str]) -> String {
    let lists: Vec<Vec<&str>> = values
        .iter()
        .map(|v| {
            split_top_level_commas(v)
                .into_iter()
                .map(str::trim)
                .collect()
        })
        .collect();
    let [image, position, size, repeat, origin, clip, composite, mode] = lists.as_slice() else {
        return String::new();
    };
    let count = image.len();
    if count == 0 || lists.iter().any(|list| list.len() != count) {
        return String::new();
    }
    (0..count)
        .map(|i| {
            let mut parts = Vec::new();
            if image[i] != "none" {
                parts.push(image[i].to_string());
            }
            let sized = !matches!(size[i], "auto" | "auto auto");
            if position[i] != "0% 0%" || sized {
                parts.push(position[i].to_string());
                if sized {
                    parts.push(format!("/ {}", size[i]));
                }
            }
            if repeat[i] != "repeat" {
                parts.push(repeat[i].to_string());
            }
            match (origin[i], clip[i]) {
                ("border-box", "border-box") => {}
                ("border-box", "no-clip") => parts.push("no-clip".into()),
                (origin, clip) if origin == clip => parts.push(origin.into()),
                (origin, clip) => {
                    parts.push(origin.into());
                    parts.push(clip.into());
                }
            }
            if composite[i] != "add" {
                parts.push(composite[i].to_string());
            }
            if mode[i] != "match-source" {
                parts.push(mode[i].to_string());
            }
            if parts.is_empty() {
                "none".to_string()
            } else {
                parts.join(" ")
            }
        })
        .collect::<Vec<_>>()
        .join(", ")
}

/// Shorthands that declaration-block serialization tries to combine
/// longhands into, in preference order.
const SERIALIZED_SHORTHANDS: &[&str] = &[
    "background",
    "background-position",
    "mask",
    "border",
    "border-width",
    "border-style",
    "border-color",
    "border-bottom",
    "border-left",
    "border-right",
    "border-top",
    "border-radius",
    "margin",
    "padding",
    "scroll-margin",
    "scroll-padding",
    "inset",
    "font",
    "font-variant",
    "font-synthesis",
    "flex",
    "flex-flow",
    "grid-area",
    "grid-row",
    "grid-column",
    "gap",
    "contain-intrinsic-size",
    "place-content",
    "place-items",
    "place-self",
    "white-space",
    "overflow",
    "transition",
];

/// The [`SERIALIZED_SHORTHANDS`] that set `longhand`, in preference order.
/// Serialization visits each declaration, so look up only the shorthands a
/// declaration can belong to instead of expanding every shorthand for it.
fn serialized_shorthands_of(longhand: &str) -> &'static [&'static str] {
    static INDEX: std::sync::OnceLock<FxHashMap<String, Vec<&'static str>>> =
        std::sync::OnceLock::new();
    INDEX
        .get_or_init(|| {
            let mut index = FxHashMap::<String, Vec<&'static str>>::default();
            for &shorthand in SERIALIZED_SHORTHANDS {
                for name in property_names_uncached(shorthand) {
                    index.entry(name).or_default().push(shorthand);
                }
            }
            index
        })
        .get(longhand)
        .map_or(&[], Vec::as_slice)
}

/// A declared value as CSSOM serializes it (#serialize-a-css-component-
/// value): its <string>s and <url>s as #serialize-a-string and
/// #serialize-a-url make them, and its numbers in their shortest form
/// ([`crate::dom::serialize_css_value_components`]). TRust stores values as
/// written, which every consumer reads. A custom property keeps its token
/// stream (CSS Variables 2 #serializing-custom-props), and so does
/// `unicode-range` (CSS Fonts 4 #unicode-range-desc), whose `<urange>`s
/// tokenize as unrelated numbers and dimensions.
fn public_value(property: &str, value: String) -> String {
    if property.starts_with("--") || property.eq_ignore_ascii_case("unicode-range") {
        return value;
    }
    if matches!(property, "translate" | "scale" | "rotate")
        && let Some(part) = super::individual::specified(property, &value)
    {
        return crate::dom::serialize_css_value_components(&part).into_owned();
    }
    if let Some(number) = opacity_percentage_number(property, &value) {
        return number;
    }
    if value.contains('(')
        && !has_substitution_function(&value)
        && let Some(text) = super::properties::numeric::specified(property, &value)
    {
        return crate::dom::serialize_css_value_components(&text).into_owned();
    }
    if property == "touch-action"
        && let Some(action) = crate::touch::TouchAction::parse(&value)
    {
        return action.to_css();
    }
    match crate::dom::serialize_css_value_components(&value) {
        std::borrow::Cow::Borrowed(_) => value,
        std::borrow::Cow::Owned(serialized) => serialized,
    }
}

/// CSS Color 4 #serializing-opacity-values: a specified `<opacity-value>`
/// that is a literal percentage serializes as the equivalent number (0% is
/// 0, 100% is 1), unclamped. The SVG fill, stroke, stop and flood opacities
/// share the `opacity` grammar.
fn opacity_percentage_number(property: &str, value: &str) -> Option<String> {
    if !matches!(
        property,
        "opacity" | "fill-opacity" | "stroke-opacity" | "stop-opacity" | "flood-opacity"
    ) {
        return None;
    }
    let percent = value.trim().strip_suffix('%')?;
    if percent.ends_with(|c: char| c.is_ascii_whitespace()) {
        return None;
    }
    number_token(percent).map(|percent| css_number(percent / 100.0))
}

/// CSSOM #serialize-a-css-declaration-block. Internal transport preserves
/// pending-substitution values; public serialization never exposes them.
fn serialize(declarations: &Declarations, internal: bool) -> String {
    let mut done = FxHashSet::default();
    let mut result = Vec::new();
    // CSSOM #serialize-into-a-shorthand-form: all has the largest reset
    // surface. A short declaration block cannot contain every longhand, so
    // skip it without repeatedly building/comparing that surface.
    let all = (declarations.len() >= property_names("all").len()).then_some("all");
    for (name, value, important) in declarations {
        if done.contains(name) {
            continue;
        }
        let mut serialized = None;
        if !internal {
            let pending = pending_shorthand(value).map(|(name, _)| name);
            for shorthand in pending
                .into_iter()
                .chain(all)
                .chain(serialized_shorthands_of(name).iter().copied())
            {
                let names = property_names(shorthand);
                if !names.iter().any(|n| n == name) || names.iter().any(|n| done.contains(n)) {
                    continue;
                }
                let value = get(shorthand, declarations);
                if value.is_empty() {
                    continue;
                }
                // CSSOM #serialize-a-css-declaration-block: combining
                // longhands across an opposite logical mapping changes which
                // declaration wins when cssText is parsed again.
                let indices: Vec<_> = declarations
                    .iter()
                    .enumerate()
                    .filter_map(|(i, (name, _, _))| names.contains(name).then_some(i))
                    .collect();
                if let (Some(first), Some(last)) = (indices.first(), indices.last())
                    && declarations[*first..=*last].iter().any(|(name, _, _)| {
                        !names.contains(name)
                            && logical_mapping_group(name).is_some_and(|(group, logical)| {
                                names.iter().any(|longhand| {
                                    logical_mapping_group(longhand).is_some_and(
                                        |(other, mapping)| group == other && logical != mapping,
                                    )
                                })
                            })
                    })
                {
                    continue;
                }
                done.extend(names.iter().cloned());
                serialized = Some((shorthand.to_string(), value));
                break;
            }
        }
        let (name, value) = serialized.unwrap_or_else(|| {
            (
                name.clone(),
                if !internal && pending_shorthand(value).is_some() {
                    String::new()
                } else {
                    value.clone()
                },
            )
        });
        let value = if internal {
            value
        } else {
            public_value(&name, value)
        };
        result.push(format!(
            "{}: {value}{};",
            properties::identifier_text(&name),
            if *important { " !important" } else { "" }
        ));
        done.insert(name);
    }
    result.join(" ")
}

fn compress_four(v: &[&str]) -> String {
    let mut len = v.len();
    if len == 4 && v[3] == v[1] {
        len = 3;
    }
    if len == 3 && v[2] == v[0] {
        len = 2;
    }
    if len == 2 && v[1] == v[0] {
        len = 1;
    }
    v[..len].join(" ")
}

/// CSSOM #serialize-a-css-component-value, `<number>`: base ten in the
/// shortest form, rounded to at most six decimals, without scientific
/// notation, preceded by `-` when negative. Non-finite values keep CSS
/// Values 4's `infinity`/`NaN` spellings.
pub(crate) fn css_number(value: f64) -> String {
    if value.is_nan() {
        return "NaN".into();
    }
    if value.is_infinite() {
        return if value > 0.0 { "infinity" } else { "-infinity" }.into();
    }
    let mut text = format!("{value:.6}");
    if text.contains('.') {
        let trimmed = text.trim_end_matches('0').trim_end_matches('.').len();
        text.truncate(trimmed);
    }
    if text == "-0" {
        text = "0".into();
    }
    text
}

/// A CSS `<length>` in px, its number serialized as by [`css_number`]. The
/// f32 is widened through its shortest decimal form, so a specified
/// `20.7px` does not read back with single-precision noise as `20.700001px`.
pub(crate) fn css_px(px: f32) -> String {
    let widened = px.to_string().parse::<f64>().unwrap_or(f64::from(px));
    format!("{}px", css_number(widened))
}

/// A used length from layout's single-precision geometry, serialized at the
/// stable layout precision of the other used-value lengths (four decimals,
/// as `width`/`height`), so f32 noise does not surface: 30% of 200px is
/// 60.000004 in f32, but reads back as `60px`.
pub(crate) fn css_used_px(px: f32) -> String {
    let rounded = (f64::from(px) * 10_000.0).round() / 10_000.0;
    format!("{}px", css_number(rounded))
}

/// A complete `<number>` token: digits with an optional sign, fraction and
/// exponent. Rust's float parser would also accept `inf` and `NaN`, which
/// are not numbers in CSS.
fn number_token(text: &str) -> Option<f64> {
    let text = text.trim();
    let numeric = !text.is_empty()
        && text.bytes().any(|b| b.is_ascii_digit())
        && text
            .bytes()
            .all(|b| b.is_ascii_digit() || matches!(b, b'+' | b'-' | b'.' | b'e' | b'E'));
    numeric
        .then(|| text.parse::<f64>().ok())
        .flatten()
        .filter(|v| v.is_finite())
}

/// CSSOM #resolved-values for the properties whose computed value is a
/// `<number>` (or `<integer>`): the number serialized per CSSOM, so
/// `opacity: .5` reads back as `0.5` and `z-index: 03` as `3`. CSS Color 4
/// #transparency (and the SVG, Masking and Shapes `<opacity-value>`
/// properties that share its definition): a percentage computes to the
/// equivalent number, clamped to [0, 1] like any other value. `None` leaves
/// keywords and unresolved values to the caller.
pub(crate) fn resolved_number(name: &str, value: &str) -> Option<String> {
    let alpha = matches!(
        name,
        "opacity"
            | "fill-opacity"
            | "stroke-opacity"
            | "stop-opacity"
            | "flood-opacity"
            | "shape-image-threshold"
    );
    if alpha {
        let value = value.trim();
        let number = match value.strip_suffix('%') {
            Some(percent) => number_token(percent)? / 100.0,
            None => number_token(value)?,
        };
        return Some(css_number(number.clamp(0.0, 1.0)));
    }
    matches!(
        name,
        "flex-grow"
            | "flex-shrink"
            | "order"
            | "z-index"
            | "orphans"
            | "widows"
            | "column-count"
            | "-webkit-line-clamp"
            | "tab-size"
            | "stroke-miterlimit"
            | "font-size-adjust"
            | "-webkit-box-flex"
            | "-webkit-box-ordinal-group"
    )
    .then(|| number_token(value).map(css_number))
    .flatten()
}

// CSSOM #serialize-a-css-value and CSS Transitions 2
// #transition-shorthand-property. Keep a zero duration before a delay
// and spell out ambiguous custom identifiers to round-trip each list.
fn serialize_transitions(values: &[&str]) -> String {
    let lists: Vec<_> = values.iter().map(|v| split_top_level_commas(v)).collect();
    if lists.len() != transitions::LONGHANDS.len()
        || lists.iter().any(|list| list.len() != lists[0].len())
    {
        return String::new();
    }
    let mut items = Vec::new();
    for (i, property) in lists[0].iter().enumerate() {
        let property = property.trim();
        let v = |j: usize| lists[j][i].trim();
        let mut terms = Vec::new();
        let reserved_timing = transitions::Easing::parse(property).is_some();
        let reserved_behavior = matches!(property, "normal" | "allow-discrete");
        if property != "all" && !reserved_timing && !reserved_behavior {
            terms.push(property);
        }
        if v(1) != "0s" || v(3) != "0s" {
            terms.push(v(1));
        }
        if v(2) != "ease" || reserved_timing {
            terms.push(v(2));
        }
        if v(3) != "0s" {
            terms.push(v(3));
        }
        if v(4) != "normal" || reserved_behavior {
            terms.push(v(4));
        }
        if reserved_timing || reserved_behavior {
            terms.push(property);
        }
        items.push(if terms.is_empty() {
            "all".to_owned()
        } else {
            terms.join(" ")
        });
    }
    items.join(", ")
}

/// CSSOM #dom-cssstyledeclaration-getpropertyvalue on a computed style
/// declaration block (CSSOM #dom-window-getcomputedstyle), which holds only
/// longhands: a shorthand serializes from its longhands' resolved values
/// (CSSOM #serialize-a-css-value), in the shortest form that represents
/// them exactly, or as the empty string when it cannot represent them.
/// `longhand` reads a longhand's resolved value. `None` for the properties
/// this does not treat as shorthands.
pub(crate) fn resolved_shorthand(
    name: &str,
    longhand: impl Fn(&str) -> Option<String>,
) -> Option<String> {
    resolved_shorthand_of(name, &longhand)
}

fn resolved_shorthand_of(name: &str, longhand: &dyn Fn(&str) -> Option<String>) -> Option<String> {
    let sides = |pattern: &dyn Fn(&str) -> String| -> Option<Vec<String>> {
        ["top", "right", "bottom", "left"]
            .into_iter()
            .map(|side| longhand(&pattern(side)))
            .collect()
    };
    let four = |values: Option<Vec<String>>| {
        values.map_or_else(String::new, |values| {
            compress_four(&values.iter().map(String::as_str).collect::<Vec<_>>())
        })
    };
    let all =
        |names: &[&str]| -> Option<Vec<String>> { names.iter().map(|n| longhand(n)).collect() };
    let pair = |values: Option<Vec<String>>| match values {
        Some(values) if values[0] == values[1] => values[0].clone(),
        Some(values) => values.join(" "),
        None => String::new(),
    };
    Some(match name {
        "grid-row" | "grid-column" | "grid-area" => {
            let names = property_names(name);
            let values: Vec<_> = names.iter().map(|n| longhand(n)).collect::<Option<_>>()?;
            serialize_grid_placement(&values.iter().map(String::as_str).collect::<Vec<_>>())
        }
        "transition" => {
            let values = all(&transitions::LONGHANDS)?;
            serialize_transitions(&values.iter().map(String::as_str).collect::<Vec<_>>())
        }
        "contain-intrinsic-size" => pair(all(&[
            "contain-intrinsic-width",
            "contain-intrinsic-height",
        ])),
        "margin" | "padding" | "scroll-margin" | "scroll-padding" => {
            four(sides(&|side| format!("{name}-{side}")))
        }
        "inset" => four(sides(&|side| side.to_string())),
        "border-width" | "border-style" | "border-color" => {
            let kind = &name["border-".len()..];
            four(sides(&|side| format!("border-{side}-{kind}")))
        }
        // CSS Backgrounds 3 #border-radius: horizontal radii, then the
        // vertical ones after a slash when they differ.
        "border-radius" => {
            let Some(corners) = all(&[
                "border-top-left-radius",
                "border-top-right-radius",
                "border-bottom-right-radius",
                "border-bottom-left-radius",
            ]) else {
                return Some(String::new());
            };
            let pairs: Vec<Vec<&str>> = corners.iter().map(|c| split_top_level_ws(c)).collect();
            if pairs.iter().any(|pair| pair.is_empty() || pair.len() > 2) {
                return Some(String::new());
            }
            let x: Vec<&str> = pairs.iter().map(|pair| pair[0]).collect();
            let y: Vec<&str> = pairs.iter().map(|pair| *pair.last().unwrap()).collect();
            let (x, y) = (compress_four(&x), compress_four(&y));
            if x == y { x } else { format!("{x} / {y}") }
        }
        // CSS Backgrounds 3 #border-shorthands: width, style and color, each
        // of which the computed value always states.
        "border-top" | "border-right" | "border-bottom" | "border-left" => {
            let side = &name["border-".len()..];
            all(&[
                &format!("border-{side}-width"),
                &format!("border-{side}-style"),
                &format!("border-{side}-color"),
            ])
            .map_or_else(String::new, |parts| parts.join(" "))
        }
        // #propdef-border: all four sides alike, and border-image at its
        // initial value, which the shorthand can only reset.
        "border" => {
            let sides: Option<Vec<String>> = ["top", "right", "bottom", "left"]
                .into_iter()
                .map(|side| {
                    resolved_shorthand_of(&format!("border-{side}"), longhand)
                        .filter(|side| !side.is_empty())
                })
                .collect();
            let image_initial = BORDER_IMAGE_LONGHANDS.iter().all(|(name, initial)| {
                longhand(name).is_none_or(|value| {
                    value == *initial
                        || (*name == "border-image-slice" && value == "100%")
                        || (*name == "border-image-width" && value == "1")
                        || (*name == "border-image-outset" && value == "0")
                        || (*name == "border-image-repeat" && value == "stretch")
                })
            });
            match sides {
                Some(sides) if image_initial && sides.iter().all(|side| *side == sides[0]) => {
                    sides[0].clone()
                }
                _ => String::new(),
            }
        }
        // CSS Logical 1 #logical-shorthands: the start value, then the end
        // value when it differs.
        "margin-block"
        | "margin-inline"
        | "padding-block"
        | "padding-inline"
        | "inset-block"
        | "scroll-margin-block"
        | "scroll-margin-inline"
        | "scroll-padding-block"
        | "scroll-padding-inline"
        | "inset-inline"
        | "border-block-width"
        | "border-inline-width"
        | "border-block-style"
        | "border-inline-style"
        | "border-block-color"
        | "border-inline-color" => {
            let (prefix, suffix) = match name.split_once("-block") {
                Some((prefix, suffix)) => (format!("{prefix}-block"), suffix),
                None => {
                    let (prefix, suffix) = name.split_once("-inline").unwrap();
                    (format!("{prefix}-inline"), suffix)
                }
            };
            pair(all(&[
                &format!("{prefix}-start{suffix}"),
                &format!("{prefix}-end{suffix}"),
            ]))
        }
        // CSS Logical 1 #border-shorthands: like `border`, both sides alike.
        "border-block" | "border-inline" => {
            let sides: Option<Vec<String>> = ["start", "end"]
                .into_iter()
                .map(|side| {
                    resolved_shorthand_of(&format!("{name}-{side}"), longhand)
                        .filter(|side| !side.is_empty())
                })
                .collect();
            match sides {
                Some(sides) if sides[0] == sides[1] => sides[0].clone(),
                _ => String::new(),
            }
        }
        "border-block-start" | "border-block-end" | "border-inline-start" | "border-inline-end" => {
            all(&[
                &format!("{name}-width"),
                &format!("{name}-style"),
                &format!("{name}-color"),
            ])
            .map_or_else(String::new, |parts| parts.join(" "))
        }
        // CSS UI 4 #outline: `<'outline-color'> || <'outline-style'> ||
        // <'outline-width'>`, each stated like the border shorthands'.
        "outline" => all(&["outline-color", "outline-style", "outline-width"])
            .map_or_else(String::new, |parts| parts.join(" ")),
        // CSS Multi-column 1 #crs.
        "column-rule" => all(&[
            "column-rule-width",
            "column-rule-style",
            "column-rule-color",
        ])
        .map_or_else(String::new, |parts| parts.join(" ")),
        // CSS Align 3 #gap-shorthand and #place-content / #place-self: the
        // first value, then the second when it differs.
        "gap" => pair(all(&["row-gap", "column-gap"])),
        "place-content" => pair(all(&["align-content", "justify-content"])),
        "place-self" => pair(all(&["align-self", "justify-self"])),
        // CSS Overscroll 1 #overscroll-behavior-properties.
        "overscroll-behavior" => pair(all(&["overscroll-behavior-x", "overscroll-behavior-y"])),
        // CSS Flexbox 1 #flex-property: the computed value states all three
        // components (`flex: none` reads back as `0 0 auto`).
        "flex" => all(&["flex-grow", "flex-shrink", "flex-basis"])
            .map_or_else(String::new, |parts| parts.join(" ")),
        "flex-flow" => {
            all(&["flex-direction", "flex-wrap"]).map_or_else(String::new, |parts| parts.join(" "))
        }
        "font" => resolved_font(longhand).unwrap_or_default(),
        "font-variant" => properties::fonts::serialize_variant(longhand).unwrap_or_default(),
        "font-synthesis" => properties::fonts::serialize_synthesis(longhand).unwrap_or_default(),
        "background" => resolved_background(longhand).unwrap_or_default(),
        "background-position" => longhand("background-position-x")
            .zip(longhand("background-position-y"))
            .and_then(|(x, y)| background_position_value(&x, &y))
            .unwrap_or_default(),
        _ => return None,
    })
}

/// CSS Fonts 4 #font-prop: `[style] [small-caps] [weight] [width] size
/// [/ line-height] family`, omitting the components at their initial value.
/// Values the shorthand cannot express make it unrepresentable.
fn resolved_font(longhand: &dyn Fn(&str) -> Option<String>) -> Option<String> {
    properties::fonts::serialize_font(longhand)
}

/// CSS Backgrounds 3 #background, from resolved longhands: the shortest
/// serialization of each layer (`background_value`), whose final layer omits
/// a fully transparent color.
fn resolved_background(longhand: &dyn Fn(&str) -> Option<String>) -> Option<String> {
    let mut values = [
        "background-color",
        "background-image",
        "background-repeat",
        "background-position",
        "background-size",
        "background-origin",
        "background-clip",
        "background-attachment",
    ]
    .into_iter()
    .map(longhand)
    .collect::<Option<Vec<_>>>()?;
    if values[3].is_empty() {
        return None;
    }
    if crate::render::PaintColor::parse_css(&values[0]).is_some_and(|c| c.is_transparent()) {
        values[0] = "transparent".into();
    }
    let value = background_value(&values.iter().map(String::as_str).collect::<Vec<_>>());
    (!value.is_empty()).then_some(value)
}

pub(crate) fn operation(op: &str, text: &str, extra: &str) -> Value {
    match op {
        "typed-parse" | "typed-read" => typed::iterations(text, extra, op == "typed-parse"),
        "typed-separator" => Value::from(typed::separator(text)),
        "typed-tokens" => typed::tokens(text),
        "typed-color" => typed::named_color(text, extra),
        "string" => json!(properties::string_text(text)),
        "identifier" => json!(properties::identifier_text(text)),
        // CSS Values 4 #deprecated-quirky-length applies to the declaration
        // blocks of a quirks-mode Document's elements and sheets.
        "parse" => json!(parse_in(text, extra == "quirks")),
        "serialize" | "source" => json!(serialize(
            &serde_json::from_str::<Declarations>(text).unwrap_or_default(),
            op == "source"
        )),
        "counter-descriptor" => json!(counter_styles::descriptor_valid(text, extra)),
        "counter-style-valid" => json!(counter_styles::CounterStyle::parse(text).valid()),
        "counter-name" => json!(counter_styles::normalize_name(text)),
        "descriptors" => json!(
            split_top_level(text, ';')
                .into_iter()
                .filter_map(parse_decl)
                .collect::<Vec<_>>()
        ),
        "expand" => json!(expanded(text, extra)),
        "expand-quirks" => json!(expanded_in(text, extra, true)),
        "names" => json!(&*property_names(text)),
        // CSSOM #dom-cssstyledeclaration-getpropertyvalue.
        "get" => json!(public_value(
            text,
            get(
                text,
                &serde_json::from_str::<Vec<(String, String, bool)>>(extra).unwrap_or_default()
            )
        )),
        "supports" => json!(supports(text, extra)),
        "selector" => json!(selector_parses(&if extra == "nested" {
            expand_nesting(text, "*")
        } else {
            replace_nesting_tokens(text, ":scope").0
        })),
        "condition" => json!(supports_condition(text) || supports_condition(&format!("({text})"))),
        "serialize-selector" if extra == "nested" => {
            // CSS Nesting 1 #cssom: absolutize every relative selector.
            // An explicit ampersand inside an attribute string is literal.
            let selector = split_top_level(text, ',')
                .into_iter()
                .map(|part| {
                    let part = part.trim();
                    let (_, found) = replace_nesting_tokens(part, "&");
                    if !found || part.starts_with(['>', '+', '~']) {
                        format!("& {part}")
                    } else {
                        part.to_owned()
                    }
                })
                .collect::<Vec<_>>()
                .join(", ");
            json!(serialize_selector_text(&selector))
        }
        "serialize-selector" => json!(serialize_selector_text(text)),
        "public-value" => json!(public_value(text, extra.to_string())),
        "keyframes-name" => json!(keyframes_name(text)),
        "serialize-keyframes-name" => json!(serialize_keyframes_name(text)),
        "namespace-prelude" => json!(namespace_prelude(text)),
        _ => Value::Null,
    }
}

fn serialize_attribute(block: &mut cssparser::Parser<'_>) -> Option<String> {
    let mut out = String::from("[");
    block.skip_whitespace();
    // `[ns|name]`, `[*|name]`, `[|name]` or `[name]`.
    let first = block.next().ok()?.clone();
    let name = match first {
        cssparser::Token::Ident(name) => {
            if block.try_parse(|p| p.expect_delim('|')).is_ok() {
                properties::identifier_text_into(&name, &mut out);
                out.push('|');
                block.expect_ident_cloned().ok()?
            } else {
                name
            }
        }
        cssparser::Token::Delim('*') => {
            block.expect_delim('|').ok()?;
            out.push_str("*|");
            block.expect_ident_cloned().ok()?
        }
        cssparser::Token::Delim('|') => {
            out.push('|');
            block.expect_ident_cloned().ok()?
        }
        _ => return None,
    };
    properties::identifier_text_into(&name, &mut out);
    block.skip_whitespace();
    if block.is_exhausted() {
        out.push(']');
        return Some(out);
    }
    out.push_str(match block.next().ok()? {
        cssparser::Token::Delim('=') => "=",
        cssparser::Token::IncludeMatch => "~=",
        cssparser::Token::DashMatch => "|=",
        cssparser::Token::PrefixMatch => "^=",
        cssparser::Token::SuffixMatch => "$=",
        cssparser::Token::SubstringMatch => "*=",
        _ => return None,
    });
    block.skip_whitespace();
    let value = match block.next().ok()? {
        cssparser::Token::Ident(value) | cssparser::Token::QuotedString(value) => value.clone(),
        _ => return None,
    };
    let _ = cssparser::serialize_string(&value, &mut out);
    block.skip_whitespace();
    if let Ok(flag) = block.try_parse(|p| p.expect_ident_cloned()) {
        if !flag.eq_ignore_ascii_case("i") && !flag.eq_ignore_ascii_case("s") {
            return None;
        }
        out.push(' ');
        out.push_str(&flag.to_ascii_lowercase());
        block.skip_whitespace();
    }
    block.is_exhausted().then(|| {
        out.push(']');
        out
    })
}
// Selectors 4 #invalid and #attribute-selectors. Validate attribute
// grammar even in the text view of rules whose other features need no
// style match. Leave forgiving lists to their own selector-list parser.
pub(super) fn valid_style_selector(source: &str) -> bool {
    // WebVTT defines ::cue and ::cue-region only as pseudo-elements.
    // In particular, the single-colon CSS 2 alias does not apply.
    if source.contains(':')
        && (source.contains('\\')
            || source
                .as_bytes()
                .windows(4)
                .any(|s| s.eq_ignore_ascii_case(b":cue")))
    {
        let mut parser = cssparser::Parser::new(source);
        let mut colons = 0;
        while let Ok(token) = parser.next_including_whitespace() {
            match token {
                cssparser::Token::Colon => colons += 1,
                cssparser::Token::Ident(name) | cssparser::Token::Function(name)
                    if colons > 0
                        && (name.eq_ignore_ascii_case("cue")
                            || name.eq_ignore_ascii_case("cue-region")) =>
                {
                    if colons != 2 || !selector_parses(source) {
                        return false;
                    }
                    colons = 0;
                }
                _ => colons = 0,
            }
        }
    }
    // CSS Syntax 3 #consume-a-qualified-rule includes a stray
    // close-curly token in the prelude at top level. It invalidates
    // that selector, while strings, escapes and nested blocks keep
    // their own delimiters. Avoid tokenizing simple selectors twice.
    if !source.contains(['[', '}', ']', ')', ';', '\'', '"']) {
        return true;
    }
    let mut parser = cssparser::Parser::new(source);
    let mut after = false;
    while let Ok(token) = parser.next_including_whitespace() {
        if token.is_parse_error()
            || matches!(
                token,
                cssparser::Token::Semicolon | cssparser::Token::QuotedString(_)
            )
        {
            return false;
        }
        if after
            && matches!(
                token,
                cssparser::Token::Ident(_) | cssparser::Token::Delim('*')
            )
        {
            return false;
        }
        after = matches!(token, cssparser::Token::SquareBracketBlock);
        if after {
            let mut valid = false;
            let result = parser.parse_nested_block(|p| {
                valid = serialize_attribute(p).is_some();
                Ok::<_, cssparser::ParseError<()>>(())
            });
            if !valid || result.is_err() {
                return false;
            }
        }
    }
    true
}

/// CSSOM #serialize-a-selector for the parts TRust does not keep as written:
/// an attribute selector serializes its name as an identifier and its value
/// as a string (#serialize-a-simple-selector: `[lang|="en"]`, with a case
/// flag as ` i`), and other strings (`:lang("en")`) as #serialize-a-string.
pub(crate) fn serialize_selector_text(text: &str) -> String {
    let uncommented = strip_css_comments(text);
    let text = uncommented.trim();
    fn walk(parser: &mut cssparser::Parser<'_>, out: &mut String) {
        loop {
            let start = parser.position();
            let token = match parser.next_including_whitespace_and_comments() {
                Ok(token) => token.clone(),
                Err(_) => return,
            };
            match token {
                // CSSOM #serialize-a-selector. Omit an unqualified
                // universal in a compound, preserving namespace prefixes,
                // isolated universals and attribute/string contents.
                cssparser::Token::Delim('*') if !out.ends_with('|') => {
                    let state = parser.state();
                    let followed = matches!(
                        parser.next_including_whitespace_and_comments(),
                        Ok(cssparser::Token::Colon
                            | cssparser::Token::Delim('.')
                            | cssparser::Token::IDHash(_)
                            | cssparser::Token::SquareBracketBlock)
                    );
                    parser.reset(&state);
                    if !followed {
                        out.push('*');
                    }
                }
                cssparser::Token::Function(name)
                    if out.ends_with("::") && name.eq_ignore_ascii_case("picker") =>
                {
                    let mut names = Vec::new();
                    let _ = parser.parse_nested_block(|nested| {
                        while let Ok(value) = nested.expect_ident_cloned() {
                            names.push(value.to_ascii_lowercase());
                        }
                        Ok::<_, cssparser::ParseError<()>>(())
                    });
                    out.push_str("picker(");
                    out.push_str(&names.join(" "));
                    out.push(')');
                }
                cssparser::Token::QuotedString(text) => {
                    let _ = cssparser::serialize_string(&text, out);
                }
                cssparser::Token::SquareBracketBlock => {
                    let mut serialized = None;
                    let mut end = None;
                    let _ = parser.parse_nested_block(|block| {
                        let state = block.state();
                        serialized = serialize_attribute(block);
                        if serialized.is_none() {
                            block.reset(&state);
                            let mut inner = String::new();
                            walk(block, &mut inner);
                            serialized = Some(format!("[{inner}"));
                            end = Some(block.position());
                        }
                        while block.next_including_whitespace_and_comments().is_ok() {}
                        Ok::<_, cssparser::ParseError<()>>(())
                    });
                    let serialized = serialized.unwrap_or_default();
                    out.push_str(&serialized);
                    // An unparsed block keeps its own closing bracket.
                    if let Some(end) = end {
                        out.push_str(parser.slice(end..parser.position()));
                    }
                }
                cssparser::Token::Function(_) | cssparser::Token::ParenthesisBlock => {
                    out.push_str(parser.slice_from(start));
                    let mut end = None;
                    let _ = parser.parse_nested_block(|nested| {
                        walk(nested, out);
                        end = Some(nested.position());
                        Ok::<_, cssparser::ParseError<()>>(())
                    });
                    if let Some(end) = end {
                        out.push_str(parser.slice(end..parser.position()));
                    }
                }
                _ => out.push_str(parser.slice_from(start)),
            }
        }
    }
    if !text.contains(['[', '"', '\'', '*']) && !text.contains("::") {
        return text.to_string();
    }
    let mut out = String::with_capacity(text.len() + 8);
    walk(&mut cssparser::Parser::new(text), &mut out);
    out
}

/// CSS Animations 1 #typedef-keyframes-name: `<custom-ident> | <string>`,
/// as the name it stands for (escapes resolved, quotes removed).
fn keyframes_name(text: &str) -> String {
    let mut parser = cssparser::Parser::new(text);
    let name = parser.next().ok().and_then(|token| match token {
        cssparser::Token::Ident(name) | cssparser::Token::QuotedString(name) => {
            Some(name.to_string())
        }
        _ => None,
    });
    match name {
        Some(name) if parser.is_exhausted() => name,
        _ => text.trim().to_string(),
    }
}

/// CSSOM #serialize-a-css-rule for `CSSKeyframesRule`: a name that is a
/// CSS-wide keyword, `default` or `none` serializes as a string, any other
/// as an identifier.
fn serialize_keyframes_name(name: &str) -> String {
    if wide_keyword(name).is_some()
        || name.eq_ignore_ascii_case("default")
        || name.eq_ignore_ascii_case("none")
    {
        properties::string_text(name)
    } else {
        properties::identifier_text(name)
    }
}

/// An `@namespace` prelude, `<namespace-prefix>? [ <string> | <url> ]`
/// (CSS Namespaces 3 #syntax): its prefix (empty without one) and its
/// namespace URL, with string escapes resolved. `None` when invalid.
pub(super) fn namespace_prelude(text: &str) -> Option<(String, String)> {
    let mut parser = cssparser::Parser::new(text);
    parser.skip_whitespace();
    let prefix = parser
        .try_parse(|p| p.expect_ident_cloned())
        .map(|prefix| prefix.to_string())
        .unwrap_or_default();
    parser.skip_whitespace();
    let url = parser
        .try_parse(|p| {
            let value = p.expect_string_cloned()?;
            p.expect_exhausted()?;
            Ok::<_, cssparser::BasicParseError>(value.to_string())
        })
        .ok()
        .or_else(|| {
            crate::dom::css_url_prefix(&text[parser.position().byte_index()..])
                .and_then(|(url, rest)| rest.trim().is_empty().then_some(url))
        });
    url.map(|url| (prefix, url))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn declared_colors_serialize_only_color_components() {
        for raw in [
            r#"url("images/) #abc (x).png")"#,
            r#"url('保存#fff.png')"#,
            r#"url(file.svg#abc)"#,
            r#"image-set("画像 #fff" 2x)"#,
            r#"linear-gradient(in --紺色, red, blue)"#,
            r#"identifier\#abc rgb-ish(foo)"#,
            r#"url(\#abc) /* #fed */"#,
        ] {
            assert_eq!(declared_colors("background-image", raw), None, "{raw}");
        }
        let raw = r#"url("a) #abc (b"), linear-gradient(#abc, rgb(1 2 3), #\66 00)"#;
        assert_eq!(
            declared_colors("background-image", raw).as_deref(),
            Some(
                r#"url("a) #abc (b"), linear-gradient(rgb(170, 187, 204), rgb(1, 2, 3), rgb(255, 0, 0))"#
            )
        );
        assert_eq!(
            declared_colors("text-shadow", r#"0 1px r\67 b(7 8 9)"#).as_deref(),
            Some("0 1px rgb(7, 8, 9)")
        );
        assert_eq!(declared_colors("list-style-type", "書名(和文)"), None);
    }

    #[test]
    fn selectors_serialize_attribute_values_as_strings() {
        // CSSOM #serialize-a-simple-selector: `[`, an optional namespace
        // prefix and `|`, the name as an identifier, the matcher, the value
        // as a string, ` i` for the case-sensitivity flag, `]`.
        for (selector, expected) in [
            ("a[href='x']", "a[href=\"x\"]"),
            ("[ lang |= en ]", "[lang|=\"en\"]"),
            ("[data-x=foo i]", "[data-x=\"foo\" i]"),
            ("[data-x='y' S]", "[data-x=\"y\" s]"),
            ("svg|[ xlink|href ^= '#' ]", "svg|[xlink|href^=\"#\"]"),
            ("[*|id$=q], [|id*=r]", "[*|id$=\"q\"], [|id*=\"r\"]"),
            ("[a~='b\"c']", "[a~=\"b\\\"c\"]"),
            ("div:not([title='t']) > p", "div:not([title=\"t\"]) > p"),
            ("p:lang('en')", "p:lang(\"en\")"),
            ("div.c#i", "div.c#i"),
        ] {
            assert_eq!(serialize_selector_text(selector), expected, "{selector}");
        }
    }

    #[test]
    fn declaration_blocks_serialize_strings_and_urls() {
        // CSSOM #serialize-a-css-declaration-block: values as written are
        // stored; their strings and URLs serialize per #serialize-a-string
        // and #serialize-a-url, except in a custom property's token stream.
        let block = parse_in(
            "content: 'a' url(b.png); --x: 'kept'; quotes: '<' '>'",
            false,
        );
        assert_eq!(
            serialize(&block, false),
            "content: \"a\" url(\"b.png\"); --x: 'kept'; quotes: \"<\" \">\";"
        );
        assert_eq!(
            operation("get", "content", &serde_json::to_string(&block).unwrap()),
            json!("\"a\" url(\"b.png\")")
        );
        assert!(serialize(&block, true).contains("content: 'a' url(b.png);"));
    }

    #[test]
    fn cssom_line_height_units_share_the_stylesheet_grammar() {
        for (property, value) in [
            ("height", "1lh"),
            ("width", "2rlh"),
            ("line-height", "calc(1rlh + 1px)"),
            ("block-size", "max(1lh, 40%)"),
        ] {
            assert!(supports(property, value), "{property}: {value}");
            assert_eq!(
                expanded(property, value),
                [(property.into(), value.into(), false)]
            );
        }
        assert!(!supports("height", "-1lh"));
        assert!(!supports("height", "1lh junk"));
        assert!(!supports("height", "calc(1lh + 1s)"));
    }

    #[test]
    fn declared_numbers_serialize_as_cssom_components() {
        // CSSOM #serialize-a-css-component-value: a declared <number>,
        // <percentage> or dimension reads back in its shortest form with a
        // lowercase unit (GSAP's opacity probe tests `/^0.55/` against
        // `opacity: .55`); CSS Color 4 #serializing-opacity-values turns a
        // literal opacity percentage into its number, unclamped. Custom
        // properties, var() values and unicode-range keep what was written.
        let block = parse_in(
            "top: 1px; opacity: .55; margin: -.5EM +0; z-index: +03; \
             transition-duration: .30S; --n: .5; width: calc(var(--n) * .5px)",
            false,
        );
        assert_eq!(
            serialize(&block, false),
            "top: 1px; opacity: 0.55; margin: -0.5em 0; z-index: 3; \
             transition-duration: 0.3s; --n: .5; width: calc(var(--n) * .5px);"
        );
        assert!(serialize(&block, true).contains("opacity: .55;"));
        for (name, value, text) in [
            ("opacity", ".55", "0.55"),
            ("opacity", "50%", "0.5"),
            ("opacity", "150%", "1.5"),
            ("fill-opacity", "+25.0%", "0.25"),
            ("opacity", "calc(50%)", "calc(50%)"),
            ("flex-grow", "1e1", "10"),
            ("font-size", "1.0E1PX", "10px"),
            ("width", "100.1234567px", "100.123457px"),
            ("line-height", "-.0", "0"),
            (
                "transform",
                "translate3d(-20PX, 0, 0) scale(.5)",
                "translate3d(-20px, 0, 0) scale(0.5)",
            ),
            ("content", "'.5' counter(c)", "\".5\" counter(c)"),
            ("background-color", "#0e5", "#0e5"),
            ("--x", "+.50", "+.50"),
            ("unicode-range", "U+0025-00FF, u+4??", "U+0025-00FF, u+4??"),
        ] {
            assert_eq!(
                public_value(name, value.to_string()),
                text,
                "{name}: {value}"
            );
        }
    }

    #[test]
    fn css_numbers_serialize_in_the_shortest_form() {
        // CSSOM #serialize-a-css-component-value: base ten, at most six
        // decimals, no exponent, no negative zero.
        for (value, text) in [
            (0.5, "0.5"),
            (100.0, "100"),
            (1.0 / 3.0, "0.333333"),
            (-0.0, "0"),
            (-2.25, "-2.25"),
            (1e21, "1000000000000000000000"),
            (0.0000004, "0"),
            (f64::INFINITY, "infinity"),
        ] {
            assert_eq!(css_number(value), text, "{value}");
        }
        for (name, value, text) in [
            ("opacity", ".5", Some("0.5")),
            ("opacity", "50%", Some("0.5")),
            ("opacity", "1.5", Some("1")),
            ("opacity", "-1", Some("0")),
            ("fill-opacity", "+.25", Some("0.25")),
            ("flex-grow", "1e2", Some("100")),
            ("z-index", "03", Some("3")),
            ("order", "-0", Some("0")),
            ("z-index", "auto", None),
            ("opacity", "inf", None),
            ("opacity", "calc(1 / 2)", None),
            ("width", "5", None),
        ] {
            assert_eq!(
                resolved_number(name, value).as_deref(),
                text,
                "{name}: {value}"
            );
        }
    }

    #[test]
    fn typed_logical_corner_mapping_uses_both_axes_and_source_order() {
        // CSS Logical 1 #border-radius and CSS Writing Modes 4
        // #logical-to-physical. The two radii stay horizontal/vertical.
        let mut dom = Dom::parse_document("<!doctype html><div id=target></div>");
        let id = dom.get_by_id("target").unwrap();
        for (mode, dir, orientation, corner) in [
            ("horizontal-tb", "ltr", "mixed", "top-left"),
            ("horizontal-tb", "rtl", "mixed", "top-right"),
            ("vertical-rl", "ltr", "mixed", "top-right"),
            ("vertical-rl", "rtl", "mixed", "bottom-right"),
            ("vertical-lr", "rtl", "mixed", "bottom-left"),
            ("vertical-lr", "rtl", "upright", "top-left"),
            ("sideways-lr", "ltr", "mixed", "bottom-left"),
            ("sideways-rl", "rtl", "mixed", "bottom-right"),
        ] {
            let key = format!("border-{corner}-radius");
            let axes = format!(
                "writing-mode:{mode};direction:{dir};text-orientation:{orientation};font-size:10px;"
            );
            let logical = "border-start-start-radius";
            dom.set_attr(id, "style", &format!("{axes}{key}:1px;{logical}:2em 30%"));
            for name in [&*key, logical] {
                assert_eq!(
                    dom.cssom_resolved_value(id, name).as_deref(),
                    Some("20px 30%"),
                    "{axes} {name}"
                );
                assert_eq!(dom.typed_computed(id, name)[2], "direct");
            }
            dom.set_attr(id, "style", &format!("{axes}{logical}:2em 30%;{key}:1px"));
            assert_eq!(
                dom.cssom_resolved_value(id, logical).as_deref(),
                Some("1px"),
                "{axes} {key}"
            );
        }
        let names = dom.cssom_computed_names(id, None);
        for name in [
            "border-end-end-radius",
            "border-block-end-width",
            "direction",
            "margin-inline-start",
            "unicode-bidi",
        ] {
            assert_eq!(names.iter().filter(|n| *n == name).count(), 1, "{name}");
        }
        assert!(names.windows(2).all(|w| w[0] < w[1]));
        assert!(
            !names
                .iter()
                .any(|p| matches!(p.as_str(), "border-radius" | "grid-column" | "margin"))
        );
    }

    #[test]
    fn grid_placement_shorthands_expand_before_cascade_and_serialize_minimally() {
        for (key, value, canonical) in [
            ("grid-area", "hero / hero / hero / hero", "hero"),
            ("grid-area", "a / b / a / b", "a / b"),
            ("grid-area", "a / b / auto / b", "a / b / auto"),
            ("grid-area", "1 / 2 / 4 / 5", "1 / 2 / 4 / 5"),
            ("grid-row", "3 / auto", "3"),
            ("grid-column", "span 2 / auto", "span 2"),
            ("grid-row", "title / auto", "title / auto"),
            ("grid-column", "side", "side"),
        ] {
            let parsed = expanded(key, value);
            assert_eq!(
                parsed.len(),
                if key == "grid-area" { 4 } else { 2 },
                "{key}:{value}"
            );
            assert_eq!(get(key, &parsed), canonical, "{key}:{value}");
        }
        for invalid in ["auto /", "2/3/4/5/6", "span", "a/0", "foo / -1 span"] {
            assert!(expanded("grid-area", invalid).is_empty(), "{invalid}");
        }
        let d = Dom::parse_document(
            r#"<style>
            #a {grid-row-start:9;grid-column:2/4;grid-area:hero;grid-column-end:5}
            #b {grid-area:1/2/3/4!important;grid-row:7/8;grid-column:span 2!important}
            #c {--lines:2 / 3 / 4 / 5;grid-area:var(--lines);grid-row-end:6}
            </style><div id=a></div><div id=b></div><div id=c></div><div id=d></div>"#,
        );
        for (id, want) in [
            ("a", "hero / hero / hero / 5"),
            ("b", "1 / span 2 / 3"),
            ("c", "2 / 3 / 6 / 5"),
            ("d", "auto"),
        ] {
            let node = d.get_by_id(id).unwrap();
            assert_eq!(
                d.cssom_resolved_value(node, "grid-area").as_deref(),
                Some(want),
                "{id}"
            );
        }
    }

    #[test]
    fn typed_line_widths_use_computed_lengths_and_reject_percentages() {
        let mut dom = Dom::parse_document(
            "<!doctype html><div id=box style='font-size:10px;border:thick none;border-block-start-width:.77em;border-bottom-width:.2px'></div>",
        );
        dom.set_device_pixel_ratio(2.);
        let id = dom.get_by_id("box").unwrap();
        for (key, expected) in [
            ("border-top-width", "7.5px"),
            ("border-block-start-width", "7.5px"),
            ("border-left-width", "5px"),
            ("border-bottom-width", "0.5px"),
        ] {
            assert_eq!(
                dom.cssom_resolved_value(id, key).as_deref(),
                Some("0px"),
                "{key}"
            );
            assert_eq!(dom.typed_computed(id, key)[1][0], expected, "{key}");
        }
        for key in [
            "border-top-width",
            "border-width",
            "border-inline-start-width",
            "outline-width",
            "column-rule-width",
            "column-width",
        ] {
            for value in ["1%", "calc(0% + 0%)", "-1px", "-2em", "1deg"] {
                assert!(!supports(key, value), "{key}: {value}");
            }
            for value in ["0", "0px", "0.5em", "calc(1px - 4px)"] {
                assert!(supports(key, value), "{key}: {value}");
            }
        }
        for key in [
            "border-radius",
            "border-start-start-radius",
            "border-top-right-radius",
        ] {
            assert!(supports(key, "5% 2em"), "{key}");
            assert!(supports(key, "calc(-1px)"), "{key}");
            assert!(!supports(key, "5% -2em"), "{key}");
        }
    }

    #[test]
    fn computed_style_serializes_numbers_radii_and_shorthands() {
        // CSSOM #resolved-values and #serialize-a-css-value: computed numbers
        // in their shortest form, corner radii without a repeated vertical
        // radius, and shorthands (absent from a computed declaration block)
        // serialized from their longhands, or "" when they cannot represent
        // them. Values verified against headless Chromium 140 except where
        // noted.
        let dom = Dom::parse_document(
            "<!doctype html><style>\
             #a { border-radius: 20px; border-top-left-radius: 7px; opacity: .5; \
                  flex: .5 1e2 0; z-index: 03; order: -0 }\
             #b { border-radius: 10px 20% / 5px; font: italic bold 12px/1.5 serif; \
                  margin: 1px 2px; padding: 3px; position: relative; inset: 1px 2px 3px 4px; \
                  border: 2px solid red; gap: 3px 4px; opacity: 150%; flex-flow: column wrap }\
             #c { border-width: 1px 2px; border-style: solid dashed; border-color: red blue; \
                  opacity: 50%; background: url(x.png) red no-repeat; font-size: 10px; \
                  line-height: 1.15; border-bottom-left-radius: calc(-1.5em + 10px) 2.5em }\
             #d { opacity: 0.333333333; border-image: url(y.png) 30 }\
             </style><div id=a></div><div id=b></div><div id=c></div><div id=d></div>\
             <div id=e></div>",
        );
        let value = |id: &str, property: &str| {
            dom.cssom_resolved_value(dom.get_by_id(id).unwrap(), property)
                .unwrap_or_default()
        };
        for (id, property, expected) in [
            ("a", "border-top-left-radius", "7px"),
            ("a", "border-top-right-radius", "20px"),
            ("a", "border-radius", "7px 20px 20px"),
            ("a", "opacity", "0.5"),
            ("a", "flex-grow", "0.5"),
            ("a", "flex", "0.5 100 0px"),
            ("a", "z-index", "3"),
            ("a", "order", "0"),
            ("b", "border-top-left-radius", "10px 5px"),
            ("b", "border-top-right-radius", "20% 5px"),
            ("b", "border-radius", "10px 20% / 5px"),
            ("b", "opacity", "1"),
            ("b", "font", "italic 700 12px / 18px serif"),
            ("b", "margin", "1px 2px"),
            ("b", "padding", "3px"),
            ("b", "padding-inline", "3px"),
            ("b", "margin-block", "1px"),
            ("b", "inset", "1px 2px 3px 4px"),
            ("b", "border", "2px solid rgb(255, 0, 0)"),
            ("b", "border-top", "2px solid rgb(255, 0, 0)"),
            ("b", "border-width", "2px"),
            ("b", "gap", "3px 4px"),
            ("b", "flex-flow", "column wrap"),
            ("c", "border-width", "1px 2px"),
            ("c", "border-style", "solid dashed"),
            ("c", "border-color", "rgb(255, 0, 0) rgb(0, 0, 255)"),
            ("c", "border-block", "1px solid rgb(255, 0, 0)"),
            ("c", "border-inline", "2px dashed rgb(0, 0, 255)"),
            ("c", "border", ""),
            ("c", "opacity", "0.5"),
            ("c", "line-height", "11.5px"),
            ("c", "font", "10px / 11.5px sans-serif"),
            ("c", "border-bottom-left-radius", "0px 25px"),
            // CSSOM #serialize-a-css-value prefers the shortest form; Blink
            // instead lists every background longhand.
            ("c", "background", "url(x.png) no-repeat rgb(255, 0, 0)"),
            ("d", "opacity", "0.333333"),
            // The border shorthand also resets border-image, so it cannot
            // represent a non-initial one (Blink ignores border-image here).
            ("d", "border", ""),
            ("e", "border", "0px none rgb(0, 0, 0)"),
            ("e", "border-radius", "0px"),
            ("e", "margin", "0px"),
            ("e", "inset", "auto"),
            ("e", "gap", "normal"),
            ("e", "flex", "0 1 auto"),
            ("e", "background", "none"),
            ("e", "outline", "rgb(0, 0, 0) none 3px"),
            ("e", "overflow", "visible"),
            ("e", "font", "16px sans-serif"),
        ] {
            assert_eq!(value(id, property), expected, "#{id} {property}");
        }
    }

    #[test]
    fn contain_intrinsic_size_parses_and_serializes_physical_and_logical_longhands() {
        for invalid in ["auto", "-1px", "2%", "10px auto", "none none none", "2px 3"] {
            assert!(
                expanded("contain-intrinsic-size", invalid).is_empty(),
                "{invalid}"
            );
        }
        for (specified, serialization) in [
            ("none none", "none"),
            ("auto 1px auto 1px", "auto 1px"),
            ("auto 2em none", "auto 2em none"),
            ("3px auto none", "3px auto none"),
        ] {
            assert_eq!(
                get(
                    "contain-intrinsic-size",
                    &expanded("contain-intrinsic-size", specified)
                ),
                serialization,
            );
        }
        let dom = Dom::parse_document(
            "<!doctype html><div id=a style='font-size:10px; --s:auto 2em none; \
                contain-intrinsic-size:var(--s)'></div>\
             <div id=b style='writing-mode:vertical-rl; contain-intrinsic-size:3px 5px; \
                contain-intrinsic-inline-size:7px'></div>\
             <div id=c style='contain-intrinsic-size:9px; \
                contain-intrinsic-size:var(--bad,2%)'></div>\
             <div id=d style='content-visibility:auto; font-size:10px; \
                contain-intrinsic-size:calc(5px - 6px) 2em'>\
               <div id=e style='font-size:30px; contain-intrinsic-size:inherit'></div></div>",
        );
        for (id, property, expected) in [
            ("a", "contain-intrinsic-size", "auto 20px none"),
            ("b", "contain-intrinsic-width", "3px"),
            ("b", "contain-intrinsic-height", "7px"),
            ("b", "contain-intrinsic-block-size", "3px"),
            ("c", "contain-intrinsic-size", "none"),
            ("d", "contain-intrinsic-size", "auto 0px auto 20px"),
            ("e", "contain-intrinsic-size", "auto 0px auto 20px"),
        ] {
            assert_eq!(
                dom.cssom_resolved_value(dom.get_by_id(id).unwrap(), property)
                    .as_deref(),
                Some(expected),
                "#{id} {property}",
            );
        }
    }

    #[test]
    fn declared_scroll_lengths_sort_by_unit_without_losing_relative_units_or_signs() {
        let block = parse(
            "scroll-padding: calc(50px + 10%) 20px;              scroll-margin-inline: calc(3ex - 2em); scroll-padding-bottom: calc(5em - -3%);",
        );
        assert_eq!(get("scroll-padding-top", &block), "calc(10% + 50px)");
        assert_eq!(get("scroll-margin-inline", &block), "calc(-2em + 3ex)");
        assert_eq!(get("scroll-padding-bottom", &block), "calc(3% + 5em)");
        assert_eq!(sorted_length_sum("calc(2em * 3 + 5%)"), None);
        assert_eq!(sorted_length_sum("calc(2em + var(--a))"), None);
    }

    #[test]
    fn css_math_specified_serialization_unwraps_only_the_argument_and_preserves_units() {
        for (name, input, expected) in [
            (
                "scale",
                "calc(2 * sign(1em - 1px))",
                "calc(2 * sign(1em - 1px))",
            ),
            (
                "scale",
                "calc(-100% * sign(1em - 1px))",
                "calc(-100% * sign(1em - 1px))",
            ),
            (
                "transform",
                "scale(abs(-2)) scale(progress(10em, 0px, 10rem))",
                "scale(calc(2)) scale(progress(10em, 0px, 10rem))",
            ),
            (
                "opacity",
                "progress(no-clamp 2rad, 1rad, 1rad)",
                "calc(infinity)",
            ),
            ("opacity", "progress(200px, 0px, 100px)", "calc(1)"),
            (
                "opacity",
                "progress(no-clamp 0rad, 1rad, 1rad)",
                "calc(-infinity)",
            ),
            (
                "opacity",
                "progress(no-clamp 10rem - 10px, 2px + 8px, 3em)",
                "progress(no-clamp -10px + 10rem, 10px, 3em)",
            ),
            ("width", "calc(1cm * NaN)", "calc(NaN * 1px)"),
            (
                "width",
                "calc(50px * progress(100px, 0px, 100px))",
                "calc(50px)",
            ),
            ("width", "calc(var(--w) + 20px)", "calc(var(--w) + 20px)"),
            (
                "width",
                "calc((10em + 1px) * sign(1em - 10px))",
                "calc((10em + 1px) * sign(1em - 10px))",
            ),
        ] {
            let result = public_value(name, input.into());
            assert_eq!(result, expected, "{name} {input}");
            assert_eq!(public_value(name, result), expected);
        }
    }

    #[test]
    fn computed_length_percentages_simplify_math_functions() {
        // CSS Values 4 #calc-computed-value: lengths absolutize and a math
        // function simplifies at computed-value time; percentages remain,
        // serialized as a sorted calc() sum (#calc-serialize). A result with
        // no percentage clamps to the property's range (#calc-range), an
        // infinity to the largest length layout represents (#calc-ieee).
        // Without a box (display:none) CSSOM #resolved-values exposes these
        // computed values for margins and padding too.
        let dom = Dom::parse_document(
            "<!doctype html><style>div { display: none; font-size: 40px }</style>\
             <div id=t></div>",
        );
        let id = dom.get_by_id("t").unwrap();
        let mut dom = dom;
        for (property, specified, expected) in [
            ("top", "calc(10px + 5px)", "15px"),
            ("top", "calc(10px + 0.5em)", "30px"),
            ("top", "calc(10px - 0.5em)", "-10px"),
            ("top", "calc(1em + 1px)", "41px"),
            ("top", "round(17px, 5px)", "15px"),
            ("top", "mod(17px, 5px)", "2px"),
            ("top", "calc(2px * 3px / 1px)", "6px"),
            ("top", "calc(10% + 1px)", "calc(10% + 1px)"),
            ("top", "calc(50% + 60px)", "calc(50% + 60px)"),
            ("top", "calc(1px + 50% - 2.5em)", "calc(50% - 99px)"),
            ("top", "-40%", "-40%"),
            ("top", "auto", "auto"),
            ("inset-inline-start", "calc(0.25em * 2)", "20px"),
            ("margin-left", "calc(-infinity * 1px)", "-33554432px"),
            ("margin-left", "calc(1em / sign(1em - 40px))", "33554432px"),
            ("margin-left", "calc(NaN * 1px)", "0px"),
            ("margin-left", "calc(10% + 1px)", "calc(10% + 1px)"),
            ("margin-top", "max(1em, 50px)", "50px"),
            ("padding-top", "calc(-infinity * 1px)", "0px"),
            ("padding-top", "calc(10px - 0.5em)", "0px"),
            ("flex-basis", "calc(-infinity * 1px)", "0px"),
            ("flex-basis", "calc(10px + 0.5em)", "30px"),
            ("flex-basis", "calc(10%)", "10%"),
            ("flex-basis", "calc(0% + 10px)", "calc(0% + 10px)"),
            ("flex-basis", "content", "content"),
            ("min-width", "calc(10% + 40px)", "calc(10% + 40px)"),
            (
                "min-width",
                "fit-content(calc(10px + 0.5em))",
                "fit-content(30px)",
            ),
            ("max-height", "calc(1px * 3 / 3)", "1px"),
            ("column-gap", "calc(-0.5em + 10px)", "0px"),
            ("row-gap", "calc(0.5em + 10px)", "30px"),
            ("outline-offset", "calc(-0.5em)", "-20px"),
        ] {
            dom.set_attr(id, "style", &format!("{property}: {specified}"));
            assert_eq!(
                dom.cssom_resolved_value(id, property).as_deref(),
                Some(expected),
                "{property}: {specified}"
            );
        }
    }

    #[test]
    fn all_shorthand_cssom_accepts_resets_and_roundtrips_exceptions() {
        for keyword in ["initial", "inherit", "unset", "revert", "revert-layer"] {
            assert!(supports("all", keyword));
            let source = format!("direction:rtl;--tone:blue;all:{keyword}!important");
            let declarations = parse(&source);
            assert_eq!(get("all", &declarations), keyword);
            let serialized = serialize(&declarations, false);
            assert!(
                serialized.contains(&format!("all: {keyword} !important;")),
                "{serialized}"
            );
            assert_eq!(get("direction", &parse(&serialized)), "rtl");
            assert_eq!(get("--tone", &parse(&serialized)), "blue");
        }
        for invalid in ["red", "unset inherit", "initial, unset", "12px"] {
            assert!(!supports("all", invalid), "{invalid}");
        }
        assert!(supports("all", "var(--missing, unset)"));
        assert_eq!(get("all", &parse("all:unset;color:red")), "");
    }

    #[test]
    fn logical_declaration_parse_and_serialization_preserve_cascade_order() {
        let source = "direction:rtl;border-left-width:1px;border-inline-end-width:5px;\
            border-top-width:2px;border-right-width:3px;border-bottom-width:4px";
        let serialized = serialize(&parse(source), false);
        assert!(!serialized.contains("border-width:"), "{serialized}");
        let mut dom = Dom::parse_document("<div id=box></div>");
        let node = dom.get_by_id("box").unwrap();
        dom.set_cssom_inline(node, parse(&serialized));
        assert_eq!(
            dom.computed_value_resolved(node, "border-left-width")
                .as_deref(),
            Some("5px")
        );
        dom.set_cssom_inline(
            node,
            parse("direction:rtl;margin-inline-start:1px;margin-right:2px;margin-inline-start:3px"),
        );
        assert_eq!(
            dom.computed_value_resolved(node, "margin-right").as_deref(),
            Some("3px")
        );
    }

    #[test]
    fn cssom_rule_insertions_match_full_serialization_and_reject_stale_lists() {
        let mut dom = Dom::parse_document("<style id=s>p {color:red}</style><p>text</p>");
        let id = dom.get_by_id("s").unwrap();
        let mut rules = Vec::new();
        dom.set_cssom_rules(id, &rules, String::new(), false);
        let first = dom.epoch();
        for (i, rule) in [
            (0, ".α {}"),
            (1, "@media all {\nb {}\n}"),
            (1, ".青 {}"),
            (0, "x {}"),
            (3, "div {}"),
            (5, "span {}"),
        ] {
            let current = dom.epoch();
            dom.set_attr(id, "data-test", rule);
            assert!(dom.insert_cssom_rule(id, current, i, rule.into(), "screen".into(), true));
            rules.insert(i, rule.to_owned());
            let sheet = &dom.cssom_sheets[&id];
            assert_eq!(sheet.text, rules.join("\n"));
            assert!(sheet.disabled && sheet.media == "screen");
        }
        let second = dom.epoch();
        for (revision, i) in [(first, 1), (second, rules.len() + 1)] {
            assert!(!dom.insert_cssom_rule(
                id,
                revision,
                i,
                "stale {}".into(),
                String::new(),
                false
            ));
            assert_eq!(dom.epoch(), second);
        }
        dom.set_cssom_sheet(id, "c {}".into(), String::new(), false);
        assert!(!dom.insert_cssom_rule(id, second, 0, "d {}".into(), String::new(), false));
        assert_eq!(dom.cssom_sheets[&id].text, "c {}");
        let current = dom.epoch();
        dom.reset_cssom_sheet(id);
        assert!(!dom.insert_cssom_rule(id, current, 0, "e {}".into(), String::new(), false));
        assert_eq!(dom.text_content(id), "p {color:red}");
    }

    #[test]
    fn unchanged_cssom_inline_writes_invalidate_nothing() {
        let mut dom =
            Dom::parse_document("<style>p{width:var(--w)}</style><div id=root><p id=p>x</p></div>");
        let root = dom.get_by_id("root").unwrap();
        let p = dom.get_by_id("p").unwrap();
        dom.set_cssom_inline(root, parse("--w:40px;color:red"));
        assert_eq!(
            dom.computed_value_resolved(p, "width").as_deref(),
            Some("40px")
        );
        let (epoch, styles) = (dom.epoch(), dom.style_value_epoch);
        dom.take_dirty();
        dom.set_cssom_inline(root, parse("--w:40px;color:red"));
        assert_eq!((dom.epoch(), dom.style_value_epoch), (epoch, styles));
        assert!(!dom.take_dirty());
        dom.set_cssom_inline(root, parse("--w:50px;color:red"));
        assert_ne!(dom.epoch(), epoch);
        assert_eq!(
            dom.computed_value_resolved(p, "width").as_deref(),
            Some("50px")
        );
        // A direct attribute write replaces the CSSOM declarations even when
        // its text matches, so the next CSSOM write applies again.
        let text = dom.get_attribute(root, "style").unwrap().to_string();
        dom.set_attr(root, "style", &text);
        let epoch = dom.epoch();
        dom.set_cssom_inline(root, parse("--w:50px;color:red"));
        assert_ne!(dom.epoch(), epoch);
        assert_eq!(
            dom.computed_value_resolved(p, "width").as_deref(),
            Some("50px")
        );
    }

    #[test]
    fn cssom_inline_cache_tracks_only_the_null_namespace_style_attribute() {
        let mut dom = Dom::parse_document("<div id=box></div>");
        let box_id = dom.get_by_id("box").unwrap();
        let namespace = Some("urn:foreign");
        dom.set_attribute_ns(box_id, namespace, None, "style", "width:80px");
        dom.set_attribute_ns(box_id, None, None, "style", "width:20px");
        assert_eq!(dom.get_attribute(box_id, "style"), Some("width:80px"));
        assert_eq!(
            dom.computed_value_resolved(box_id, "width").as_deref(),
            Some("20px")
        );

        let declarations = parse("width:40px");
        let serialized = dom.set_cssom_inline(box_id, declarations.clone());
        dom.set_attr(box_id, "style", "width:60px");
        dom.set_attribute_ns(box_id, None, None, "STYLE", "width:70px");
        dom.remove_attribute_ns(box_id, namespace, "style");
        assert_eq!(dom.cssom_inline.get(&box_id), Some(&declarations));
        assert_eq!(dom.inline_style_attr(box_id), Some(serialized.as_str()));
        assert_eq!(
            dom.computed_value_resolved(box_id, "width").as_deref(),
            Some("40px")
        );

        dom.remove_attribute_ns(box_id, None, "style");
        assert_eq!(dom.cssom_inline.get(&box_id), None);
        assert_eq!(dom.inline_style_attr(box_id), None);
        assert_eq!(
            dom.get_attribute_ns(box_id, None, "STYLE"),
            Some("width:70px")
        );
    }

    #[test]
    fn touch_action_validates_groups_and_is_not_inherited() {
        for (value, serialized) in [
            ("PAN-y pAn-x", "pan-x pan-y"),
            ("pinch-zoom pan-up pan-right", "pan-right pan-up pinch-zoom"),
            ("pan-y pinch-zoom pan-x", "manipulation"),
            (r"pan-\78", "pan-x"),
        ] {
            assert_eq!(public_value("touch-action", value.into()), serialized);
            let dom = Dom::new();
            assert_eq!(
                dom.cssom_serialize_resolved(dom.document(), "touch-action", value),
                serialized
            );
        }
        for value in [
            "auto",
            "none",
            "manipulation",
            "pan-y pinch-zoom",
            "pan-down pan-left",
            r"pan-\78",
        ] {
            assert!(supports("touch-action", value), "{value}");
        }
        for value in [
            "pan-x pan-right",
            "pan-up pan-down",
            "none pinch-zoom",
            "pan-inline",
            "pan-x,",
        ] {
            assert!(!supports("touch-action", value), "{value}");
        }
        let dom = Dom::parse_document(
            "<style>#parent{touch-action:none} #child{touch-action:initial}\
             #explicit{touch-action:inherit} #invalid{touch-action:pan-y;touch-action:pan-y pan-up}</style>\
             <div id=parent><span id=child></span><span id=default></span><span id=explicit></span></div>\
             <div id=invalid></div>",
        );
        for (id, expected) in [
            ("parent", "none"),
            ("child", "auto"),
            ("default", "auto"),
            ("explicit", "none"),
            ("invalid", "pan-y"),
        ] {
            assert_eq!(
                dom.cssom_resolved_value(dom.get_by_id(id).unwrap(), "touch-action")
                    .as_deref(),
                Some(expected),
                "{id}"
            );
        }
    }

    #[test]
    fn blend_mode_grammars_are_exact() {
        for value in ["normal", "multiply", "plus-lighter", "LUMINOSITY"] {
            assert!(supports("mix-blend-mode", value), "{value}");
        }
        for value in ["plus-darker", "foo", "multiply screen"] {
            assert!(!supports("mix-blend-mode", value), "{value}");
        }
        assert!(supports("background-blend-mode", "multiply, screen"));
        assert!(!supports("background-blend-mode", "plus-lighter"));
        assert!(!supports("background-blend-mode", "multiply,, screen"));
    }

    #[test]
    fn anchor_name_dashed_ident_list_is_supported_and_cascades() {
        // CSS Anchor Positioning 1 §2: anchor-name is non-inherited and uses
        // a case-sensitive comma-separated list of dashed identifiers.
        for value in ["none", "NoNe", "--a", "--Card, --menu"] {
            assert!(supports("anchor-name", value), "{value}");
        }
        assert_eq!(anchor_name_value(r"n\6f ne").as_deref(), Some("none"));
        assert_eq!(anchor_name_value(r"--\43 ard").as_deref(), Some("--Card"));
        for value in ["--", "card", "--a --b", "--a,", "none, --a", "--a 1"] {
            assert!(!supports("anchor-name", value), "{value}");
        }
        assert!(!supports("position-area", "top center"));
        assert!(!supports("top", "anchor(bottom)"));

        let dom = crate::dom::Dom::parse_document(
            "<style>.anchor{anchor-name:--Card, --menu}</style>\
             <div id=anchor class=anchor><span id=child></span></div>\
             <div id=invalid style='anchor-name:card'></div>",
        );
        let anchor = dom.get_by_id("anchor").unwrap();
        let child = dom.get_by_id("child").unwrap();
        let invalid = dom.get_by_id("invalid").unwrap();
        assert_eq!(
            dom.computed_value_resolved(anchor, "anchor-name")
                .as_deref(),
            Some("--Card, --menu")
        );
        assert_eq!(
            dom.cssom_resolved_value(child, "anchor-name").as_deref(),
            Some("none")
        );
        assert_eq!(
            dom.cssom_resolved_value(invalid, "anchor-name").as_deref(),
            Some("none")
        );
        assert_eq!(expanded("anchor-name", "NoNe")[0].1, "none");
    }

    #[test]
    fn set_property_closes_values_at_end_of_input() {
        // CSSOM #parse-a-css-value / CSS Syntax 3 #consume-function: EOF
        // closes open functions and strings, so these values are valid.
        assert_eq!(
            expanded("width", "calc(1px * pow(2, sqrt(100))"),
            [(
                "width".into(),
                "calc(1px * pow(2, sqrt(100)))".into(),
                false
            )]
        );
        assert_eq!(expanded("color", "rgb(1, 2, 3")[0].1, "rgb(1, 2, 3)");
        assert_eq!(expanded("font-family", "\"Open")[0].1, "\"Open\"");
        // A newline still makes a bad string, and a stray closer or a
        // top-level `;` still invalidates the value.
        assert!(expanded("font-family", "\"Open\nSans\"").is_empty());
        assert!(expanded("width", "calc(1px])").is_empty());
        assert!(expanded("width", "1px; color: red").is_empty());
    }

    #[test]
    fn transition_shorthand_omits_defaults_without_losing_order_or_delay() {
        for (source, expected) in [
            ("all 1s", "1s"),
            (
                "normal opacity, allow-discrete display 1s ease-in 2s",
                "opacity, display 1s ease-in 2s allow-discrete",
            ),
            ("left 0s step-start -1s", "left 0s steps(1, start) -1s"),
            ("all 0s ease 0s", "all"),
            ("overlay 1s", "overlay 1s"),
            ("1s --Mixed", "--Mixed 1s"),
            ("steps(2, jump-end) 1s", "1s steps(2)"),
        ] {
            let parts = expanded("transition", source);
            assert_eq!(get("transition", &parts), expected, "{source}");
            assert_eq!(expanded("transition", expected), parts);
        }
        assert!(expanded("transition-behavior", "allow discrete").is_empty());
        assert!(expanded("transition", "opacity allow-discrete 1s normal").is_empty());
    }

    #[test]
    fn transition_shorthand_preserves_lists_and_rejects_unrepresentable_values() {
        let declarations = parse(
            "transition:height 0.3s ease-in-out, margin-top 1s cubic-bezier(0, 0, 1, 1) -100ms",
        );
        let serialized = get("transition", &declarations);
        assert_eq!(expanded("transition", &serialized), declarations);
        assert!(!serialized.contains(",  "));
        let unequal = parse("transition:height 1s;transition-property:height,width");
        assert_eq!(get("transition", &unequal), "");
        let important = parse("transition:height 1s;transition-delay:2s!important");
        assert_eq!(get("transition", &important), "");
    }

    #[test]
    fn background_shorthand_cssom_preserves_layers_resets_and_pending_values() {
        for value in [
            "#222",
            "none",
            "url(icon.png) left top / 20px 30px no-repeat fixed content-box border-box #fff",
            "linear-gradient(red, blue) left / cover no-repeat, url(tile.png) repeat-x red",
        ] {
            assert!(supports("background", value), "{value}");
            let declarations = expanded("background", value);
            assert_eq!(declarations.len(), 9);
            let serialized = get("background", &declarations);
            assert!(!serialized.is_empty(), "{value}");
            assert_eq!(
                expanded("background", &serialized),
                declarations,
                "{serialized}"
            );
        }
        let declarations = parse("background-image:url(old.png);background:#222!important");
        // CSSOM #serialize-a-css-component-value: a declared hex color is
        // its sRGB color (CSS Color 4 #serializing-sRGB-values).
        assert_eq!(get("background-color", &declarations), "rgb(34, 34, 34)");
        assert_eq!(get("background-image", &declarations), "none");
        assert!(declarations.iter().all(|d| d.2));
        assert_eq!(
            get(
                "background",
                &parse("background:url(/icon.png) top left / 10rem no-repeat")
            ),
            "url(\"/icon.png\") left top / 10rem auto no-repeat"
        );
        // Upstream background-shorthand-serialization.html: comma-separated
        // layers must omit defaults and normalize spacing independently.
        assert_eq!(
            get(
                "background",
                &parse("background:url(/icon.png) no-repeat, url(/icon.png) no-repeat")
            ),
            "url(\"/icon.png\") no-repeat, url(\"/icon.png\") no-repeat"
        );
        assert_eq!(
            get(
                "background",
                &parse(
                    "background:url(/icon.png) top left no-repeat, url(/icon.png) center / 100% 100% no-repeat, url(/icon.png) white"
                )
            ),
            "url(\"/icon.png\") left top no-repeat, url(\"/icon.png\") center center / 100% 100% no-repeat, url(\"/icon.png\") white"
        );
        let mut pending = parse("background:var(--Background,#666)");
        assert_eq!(get("background", &pending), "var(--Background,#666)");
        assert_eq!(get("background-color", &pending), "");
        assert_eq!(
            serialize(&pending, false),
            "background: var(--Background,#666);"
        );
        pending
            .iter_mut()
            .find(|d| d.0 == "background-image")
            .unwrap()
            .1 = "none".into();
        assert_eq!(get("background", &pending), "");
        assert!(!serialize(&pending, false).contains('\0'));
        assert!(!supports("background", "not-a-color"));
        assert!(property_names("not-a-property").is_empty());
    }

    #[test]
    fn background_position_axes_round_trip_through_cssom() {
        // CSS Backgrounds 4 #background-position-longhands. The final x/y
        // values can come from either shorthand or from independent setters.
        for (source, specified, computed) in [
            (
                "background: none; background-position-x: right 10px",
                "right 10px top 0%",
                "calc(100% - 10px) 0%",
            ),
            (
                "background: none; background-position-y: bottom 20px",
                "left 0% bottom 20px",
                "0% calc(100% - 20px)",
            ),
            (
                "background: center right 5%; background-position-y: 25%",
                "right 5% top 25%",
                "95% 25%",
            ),
            (
                "background: left 10px center",
                "left 10px center",
                "10px 50%",
            ),
        ] {
            let block = parse(source);
            assert_eq!(get("background", &block), specified, "{source}");
            assert_eq!(get("background-position", &block), specified, "{source}");
            for style in [source.to_owned(), serialize(&block, false)] {
                let dom = Dom::parse_document(&format!(r#"<div id=a style="{style}"></div>"#));
                let a = dom.get_by_id("a").unwrap();
                assert_eq!(
                    dom.cssom_resolved_value(a, "background-position")
                        .as_deref(),
                    Some(computed),
                    "{style}",
                );
            }
        }
        let pending = parse("background-position: var(--position)");
        assert_eq!(get("background-position", &pending), "var(--position)");
        assert_eq!(get("background-position-x", &pending), "");
        assert_eq!(
            serialize(&pending, false),
            "background-position: var(--position);"
        );
        let unequal = parse("background: none; background-position-y: top, bottom");
        assert_eq!(get("background", &unequal), "");
        assert_eq!(get("background-position", &unequal), "");
        let priority = parse("background: none; background-position-y: 20px !important");
        assert_eq!(get("background-position", &priority), "");
    }

    #[test]
    fn logical_background_positions_follow_writing_mode_for_each_layer() {
        // CSS Values 5 #position and CSS Writing Modes 4
        // #logical-to-physical (CSSWG snapshot 5e83e63e7561).
        for (mode, direction, orientation, x, y) in [
            ("horizontal-tb", "ltr", "mixed", "0%, 100%", "0%, 100%"),
            ("horizontal-tb", "RTL", "mixed", "100%, 0%", "0%, 100%"),
            ("vertical-rl", "ltr", "mixed", "100%, 0%", "0%, 100%"),
            ("vertical-lr", "rtl", "mixed", "0%, 100%", "100%, 0%"),
            ("vertical-rl", "rtl", "upright", "100%, 0%", "0%, 100%"),
            ("sideways-rl", "rtl", "mixed", "100%, 0%", "100%, 0%"),
            ("sideways-lr", "ltr", "mixed", "0%, 100%", "100%, 0%"),
            ("sideways-lr", "rtl", "mixed", "0%, 100%", "0%, 100%"),
        ] {
            let dom = Dom::parse_document(&format!(
                r#"<!doctype html><div id=test style="font-size:40px;
                writing-mode:{mode};--dir:{direction};direction:var(--dir);text-orientation:{orientation};
                background-position-x:.5em, X-START, x-end; background-position-y:.5em, y\2d start, y-end">
                <div id=single style="background-position-x:x-start;background-position-y:y-start"></div>
                </div>"#,
            ));
            let id = dom.get_by_id("test").unwrap();
            let single = dom.get_by_id("single").unwrap();
            for (axis, expected) in [("background-position-x", x), ("background-position-y", y)] {
                assert_eq!(
                    dom.cssom_resolved_value(id, axis).unwrap(),
                    format!("20px, {expected}"),
                    "{mode} / {direction} / {orientation}",
                );
                assert_eq!(
                    dom.cssom_resolved_value(single, axis).as_deref(),
                    expected.split(", ").next(),
                    "{mode} / {direction} / {orientation}",
                );
            }
        }
    }

    #[test]
    fn inherited_background_positions_keep_the_declaring_elements_physical_edge() {
        let dom = Dom::parse_document(
            r#"<!doctype html><style>
            #parent { direction: rtl; font-size: 40px;
                      --edge: x-start calc(10% + 1em); background-position-x: var(--edge); }
            #child { direction: ltr; font-size: 12px; background-position-x: inherit; }
            #child::before { content: ""; direction: rtl; background-position-x: x-start 25%; }
            </style><div id=parent><div id=child></div></div>"#,
        );
        for id in ["parent", "child"] {
            let id = dom.get_by_id(id).unwrap();
            assert_eq!(
                dom.cssom_resolved_value(id, "background-position-x")
                    .as_deref(),
                Some("calc(90% - 40px)"),
            );
            assert_eq!(
                dom.cssom_resolved_value(id, "background-position")
                    .as_deref(),
                Some("calc(90% - 40px) 0%"),
            );
        }
        let child = dom.get_by_id("child").unwrap();
        assert_eq!(
            dom.cssom_pseudo_resolved_value(child, PseudoEl::Before, "background-position-x")
                .as_deref(),
            Some("75%"),
        );
    }

    #[test]
    fn background_size_serializes_both_auto_dimensions_per_layer() {
        // CSS Backgrounds 4 #bg-size-serialization (CSSWG snapshot 5e83e63e)
        // requires two dimensions in specified and computed values. The
        // background shorthand can still omit a layer's initial size pair.
        let mut dom = Dom::parse_document("<!doctype html><div id=target></div>");
        let node = dom.get_by_id("target").unwrap();
        let computed = |dom: &Dom| dom.cssom_resolved_value(node, "background-size");
        assert_eq!(computed(&dom).as_deref(), Some("auto auto"));

        for (source, size, background) in [
            ("background-size: auto", "auto auto", ""),
            ("background-size: auto auto", "auto auto", ""),
            ("background: none", "auto auto", "none"),
            (
                "background: border-area text",
                "auto auto",
                "border-area text",
            ),
            (
                "background: 0% 0% / auto, 0% 0% / 20%, 0% 0% / cover",
                "auto auto, 20% auto, cover",
                "none, 0% 0% / 20% auto, 0% 0% / cover",
            ),
            (
                "background-image: none, none; background-size: auto, 20%, auto auto",
                "auto auto, 20% auto, auto auto",
                "",
            ),
        ] {
            let declarations = parse(source);
            assert_eq!(get("background-size", &declarations), size, "{source}");
            assert_eq!(get("background", &declarations), background, "{source}");
            let serialized = dom.set_cssom_inline(node, declarations);
            assert_eq!(
                get("background-size", &parse(&serialized)),
                size,
                "{source}"
            );
            assert_eq!(computed(&dom).as_deref(), Some(size), "{source}");
        }

        dom.set_cssom_inline(node, parse("background-size: initial"));
        assert_eq!(computed(&dom).as_deref(), Some("auto auto"));
    }

    #[test]
    fn background_size_and_position_have_canonical_computed_values() {
        // CSS Backgrounds 4 #bg-size-serialization and CSS Values 4
        // #position-serialization. Percentages retain their basis, and
        // copying computed values to a child keeps the parent's font units.
        let dom = Dom::parse_document(
            r#"<!doctype html><style>
            html { font-size: 20px }
            #a {
                font-size: 40px;
                background-size: 1rem, calc(10px - .5em) 50%, cover;
                background-position: top left, center, bottom -10px right calc(5% + .5em);
            }
            #a::before { content: ''; font-size: 10px; background-size: 2em; background-position: top right }
            #b { font-size: 10px; background-position: inherit; background-size: var(--missing, inherit) }
            #c { background-size: auto }
            </style><div id=a><div id=b></div></div><div id=c></div>"#,
        );
        let value = |id, property| {
            dom.cssom_resolved_value(dom.get_by_id(id).unwrap(), property)
                .unwrap()
        };
        for id in ["a", "b"] {
            assert_eq!(value(id, "background-size"), "20px auto, 0px 50%, cover");
            assert_eq!(
                value(id, "background-position"),
                "0% 0%, 50% 50%, calc(95% - 20px) calc(100% + 10px)"
            );
        }
        assert_eq!(value("c", "background-size"), "auto auto");
        for (property, expected) in [
            ("background-size", "20px auto"),
            ("background-position", "100% 0%"),
        ] {
            assert_eq!(
                dom.cssom_pseudo_resolved_value(
                    dom.get_by_id("a").unwrap(),
                    PseudoEl::Before,
                    property
                )
                .as_deref(),
                Some(expected),
            );
        }
    }

    #[test]
    fn background_clip_layers_serialize_in_canonical_order() {
        // CSS Backgrounds 4 #background and #background-clip: a clip-only
        // value supplies border-box as the origin unless a box is explicit.
        for (value, serialized, origins, clips) in [
            (
                "border-area border-box",
                "border-area",
                "border-box",
                "border-area",
            ),
            (
                "border-area padding-box",
                "padding-box border-area",
                "padding-box",
                "border-area",
            ),
            ("text", "text", "border-box", "text"),
            (
                r"t\65 xt BORDER-AREA",
                "border-area text",
                "border-box",
                "border-area text",
            ),
            (
                "content-box text border-area, border-area red",
                "content-box border-area text, border-area red",
                "content-box, border-box",
                "border-area text, border-area",
            ),
            (
                "0% 0% / cover border-area text",
                "0% 0% / cover border-area text",
                "border-box",
                "border-area text",
            ),
        ] {
            let declarations = expanded("background", value);
            assert_eq!(get("background", &declarations), serialized, "{value}");
            assert_eq!(get("background-origin", &declarations), origins, "{value}");
            assert_eq!(get("background-clip", &declarations), clips, "{value}");
            assert_eq!(expanded("background", serialized), declarations);
        }
        let declarations = parse(
            r"background: none; background-clip: TEXT b\6f rder-area;
               background-clip: border-area border-area",
        );
        assert_eq!(get("background-clip", &declarations), "border-area text");
        assert_eq!(
            get("background", &declarations),
            "padding-box border-area text"
        );

        for (property, invalid) in [
            ("background-clip", "text text"),
            ("background-clip", "border-area content-box"),
            ("background-clip", "border-area text,"),
            ("background-origin", "border-area"),
            ("background", "text text"),
            ("background", "border-area red text"),
            ("background", "border-area 0% 0% / auto text"),
            ("background", "border-area padding-box content-box"),
            ("background", "black 0 url(/icon.png) / cover"),
        ] {
            assert!(!supports(property, invalid), "{property}: {invalid}");
        }
    }

    #[test]
    fn background_clip_validates_layers_after_substitution() {
        let dom = Dom::parse_document(
            "<!doctype html><style>\
             #a { --clip: TEXT border-area; background-clip: var(--clip), padding-box }\
             #b { --area: border-area; --text: text; background: var(--area)var(--text) }\
             #c { --invalid: border-area padding-box; background-clip: content-box; \
                  background-clip: var(--invalid) }\
             #a::before { content: ''; background-clip: var(--clip) }\
             </style><div id=a></div><div id=b></div><div id=c></div>",
        );
        let value = |id: &str, property: &str| {
            dom.cssom_resolved_value(dom.get_by_id(id).unwrap(), property)
                .unwrap()
        };
        assert_eq!(
            value("a", "background-clip"),
            "border-area text, padding-box"
        );
        assert_eq!(value("b", "background-clip"), "border-area text");
        assert_eq!(value("b", "background-origin"), "border-box");
        assert_eq!(value("c", "background-clip"), "border-box");
        assert_eq!(
            dom.cssom_pseudo_resolved_value(
                dom.get_by_id("a").unwrap(),
                PseudoEl::Before,
                "background-clip",
            )
            .as_deref(),
            Some("border-area text")
        );
    }

    #[test]
    fn serialization_consults_only_the_shorthands_of_each_longhand() {
        // CSSOM #serialize-a-css-declaration-block tries the shorthands that
        // contain a declaration's property, in preference order. The index
        // must name exactly those shorthands, so skipping the others cannot
        // change which shorthand wins.
        for longhand in all_longhand_names() {
            let expected: Vec<_> = SERIALIZED_SHORTHANDS
                .iter()
                .copied()
                .filter(|shorthand| property_names(shorthand).contains(longhand))
                .collect();
            assert_eq!(serialized_shorthands_of(longhand), expected, "{longhand}");
        }
        assert_eq!(
            serialized_shorthands_of("margin-top"),
            ["margin"],
            "margin-top belongs only to margin"
        );
        assert!(serialized_shorthands_of("--margin-top").is_empty());

        // Memoized names match a fresh expansion, including legacy aliases,
        // and unsupported or mixed-case author names stay unsupported.
        for name in ["font", "border", "-webkit-mask", "margin-top", "--x"] {
            assert_eq!(&*property_names(name), property_names_uncached(name));
            assert_eq!(property_names(name), property_names(name));
        }
        assert!(property_names("Margin").is_empty());
        assert!(property_names("not-a-property").is_empty());

        // Many declarations still combine into shorthands and keep order.
        let mut block = String::from("margin: 1px 2px; ");
        for i in 0..200 {
            block.push_str(&format!("--v{i}: {i}; "));
        }
        block.push_str("border: 1px solid red; color: blue");
        let text = serialize(&parse(&block), false);
        assert!(text.starts_with("margin: 1px 2px; --v0: 0; --v1: 1;"));
        assert!(text.ends_with("--v199: 199; border: 1px solid red; color: blue;"));
    }

    #[test]
    fn border_shorthand_serializes_only_what_it_can_represent() {
        for side in ["border-top", "border-bottom", "border-left", "border-right"] {
            for value in ["inherit", "solid", "1px solid rgb(255, 255, 255)"] {
                let text = format!("{side}: {value};");
                assert_eq!(serialize(&parse(&text), false), text);
            }
        }
        for expected in ["pink", "2px", "none", "solid", "2px solid"] {
            let block = parse(&format!("border: {expected}"));
            assert_eq!(get("border", &block), expected);
            assert_eq!(get("border-left", &block), expected);
        }
        // CSS Backgrounds 3 #propdef-border: one width/style/color for all
        // sides, and border-image reset to its initial value. CSSOM
        // #serialize-a-css-value: otherwise the shorthand reads as "".
        let block = parse("border: 1px dotted red");
        assert_eq!(get("border", &block), "1px dotted red");
        assert_eq!(serialize(&block, false), "border: 1px dotted red;");
        assert_eq!(
            get("border", &parse("border: green double thin")),
            "thin double green"
        );
        let block = parse("border: 1px solid red; border-left-color: blue");
        assert_eq!(get("border", &block), "");
        assert!(serialize(&block, false).starts_with("border-width: 1px;"));
        let block = parse("border: 1px solid red; border-image-source: url(a.png)");
        assert_eq!(get("border", &block), "");
        assert_eq!(get("border", &parse("border: inherit")), "inherit");
    }

    #[test]
    fn mask_shorthand_cssom_round_trips_layers() {
        // CSS Masking 1 #the-mask and WHATWG Compatibility
        // #css-simple-aliases (`-webkit-mask` is a legacy name alias).
        for value in [
            "none",
            "url(dots.png) center / cover no-repeat",
            "linear-gradient(#fff 0 0) content-box, linear-gradient(#fff 0 0) exclude",
            "url(m.svg) left 4px top / 10px 20px repeat-x padding-box no-clip luminance",
        ] {
            assert!(supports("mask", value), "{value}");
            assert!(supports("-webkit-mask", value), "{value}");
            let declarations = expanded("mask", value);
            assert_eq!(declarations.len(), 8);
            let serialized = get("mask", &declarations);
            assert!(!serialized.is_empty(), "{value}");
            assert_eq!(expanded("mask", &serialized), declarations, "{serialized}");
        }
        assert_eq!(
            get(
                "mask",
                &parse("-webkit-mask:url(a.png) no-repeat center / contain")
            ),
            "url(a.png) center / contain no-repeat"
        );
        for (property, value) in [
            ("mask", "url(a.png) url(b.png)"),
            ("mask", "no-clip no-clip"),
            ("mask", "border-box padding-box no-clip"),
            ("mask", "xor"),
            ("mask-composite", "source-over"),
            ("-webkit-mask-composite", "xor"),
            ("mask-mode", "auto"),
            ("mask-origin", "no-clip"),
            ("mask-image", "red"),
            ("mask-size", "cover 10px"),
            ("mask-position", "5 5"),
        ] {
            assert!(!supports(property, value), "{property}: {value}");
        }
        for (property, value) in [
            ("-webkit-mask-image", "url(a.png), none"),
            ("mask-clip", "no-clip, content-box"),
            ("mask-repeat", "space round"),
            ("-webkit-mask-size", "50% auto, contain"),
            ("mask-position", "right 10% bottom"),
        ] {
            assert!(supports(property, value), "{property}: {value}");
        }
    }
}
