//! Script type and readiness, shared by the speculative resource scanner,
//! parser drivers and dynamic post-connection steps. WHATWG HTML c4aab9ee4477
//! #prepare-the-script-element and MIME Sniffing #javascript-mime-type.

use super::{Dom, HTML_NAMESPACE, NodeData, NodeId, SVG_NAMESPACE};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum ScriptKind {
    Classic,
    Module,
    ImportMap,
    SpeculationRules,
    /// Recognized, so mark it already started. The classic-only nomodule
    /// or event/for gate prevents evaluation.
    Suppressed,
}

impl ScriptKind {
    pub(crate) fn keyword(self) -> &'static str {
        match self {
            Self::Classic => "classic",
            Self::Module => "module",
            Self::ImportMap => "importmap",
            Self::SpeculationRules => "speculationrules",
            Self::Suppressed => "suppressed",
        }
    }
    pub(crate) fn is_metadata(self) -> bool {
        matches!(self, Self::ImportMap | Self::SpeculationRules)
    }
}

fn trim_html(value: &str) -> &str {
    value.trim_matches(['\t', '\n', '\x0c', '\r', ' '])
}

fn classify(ty: Option<&str>, lang: Option<&str>) -> Option<ScriptKind> {
    use ScriptKind::*;
    match ty {
        Some("") => Some(Classic),
        // Only the explicitly supplied classic MIME essence can be
        // padded with ASCII whitespace. Parameters are not part of it.
        Some(t) if crate::http::javascript_mime_essence_matches(trim_html(t)) => Some(Classic),
        Some(t) if t.eq_ignore_ascii_case("module") => Some(Module),
        Some(t) if t.eq_ignore_ascii_case("importmap") => Some(ImportMap),
        Some(t) if t.eq_ignore_ascii_case("speculationrules") => Some(SpeculationRules),
        Some(_) => None,
        None => match lang {
            None | Some("") => Some(Classic),
            Some(language) => {
                crate::http::javascript_mime_essence_matches(&format!("text/{language}"))
                    .then_some(Classic)
            }
        },
    }
}

impl Dom {
    pub(crate) fn script_line(&self, id: NodeId) -> u32 {
        self.element_states.get(&id).map_or(0, |s| s.script_line)
    }

    pub(crate) fn nonce(&self, id: NodeId) -> &str {
        self.element_states
            .get(&id)
            .and_then(|s| s.nonce.as_deref())
            .or_else(|| self.get_attribute_ns(id, None, "nonce"))
            .unwrap_or("")
    }

    pub(crate) fn set_nonce(&mut self, id: NodeId, nonce: Option<String>) {
        self.update_control_state(id, |state| state.nonce = nonce);
    }

    pub(crate) fn should_hide_nonce(&self, id: NodeId) -> bool {
        !self.properties.content_policies.is_empty()
            && self
                .get_attribute_ns(id, None, "nonce")
                .is_some_and(|s| !s.is_empty())
            && matches!(
                self.namespace_uri(id),
                Some(HTML_NAMESPACE | SVG_NAMESPACE | "http://www.w3.org/1998/Math/MathML")
            )
            && self.content_policies(id).iter().any(|p| p.header)
            && self.is_dom_connected(id)
            && self.scripting_enabled_for(id)
    }

    pub(crate) fn hide_nonce(&mut self, id: NodeId) -> Option<String> {
        if !self.should_hide_nonce(id) {
            return None;
        }
        let old = self.get_attribute_ns(id, None, "nonce")?.to_owned();
        let nonce = self.nonce(id).to_owned();
        self.set_attribute_ns(id, None, None, "nonce", "");
        self.set_nonce(id, Some(nonce));
        Some(old)
    }

    /// CSP3 #is-element-nonceable. Never grant a script permission on
    /// the basis of a duplicate or ambiguous attribute.
    pub(crate) fn script_nonce(&self, id: NodeId) -> &str {
        let nonce = self.nonce(id);
        if nonce.is_empty() {
            return "";
        }
        if self
            .element_states
            .get(&id)
            .is_some_and(|s| s.duplicate_attributes)
        {
            return "";
        }
        if let NodeData::Element { attrs, .. } = &self.nodes[id].data {
            let ambiguous = |text: &str| {
                text.as_bytes().split(|b| *b == b'<').skip(1).any(|tail| {
                    [b"link".as_slice(), b"script", b"style"].iter().any(|tag| {
                        tail.get(..tag.len())
                            .is_some_and(|v| v.eq_ignore_ascii_case(tag))
                    })
                })
            };
            if self.tag_name(id) == Some("script")
                && attrs.iter().any(|a| {
                    ambiguous(&a.name.local)
                        || a.name.prefix.as_ref().is_some_and(|p| ambiguous(p))
                        || ambiguous(&a.value)
                })
            {
                return "";
            }
        }
        nonce
    }

    /// SVG 2 #ScriptElement uses href in place of HTML src. Legacy
    /// xlink:href only participates when href is absent (#XLinkRefAttrs).
    pub(crate) fn script_source(&self, node: NodeId) -> Option<&str> {
        if self.namespace_uri(node) == Some(SVG_NAMESPACE) {
            self.get_attribute_ns(node, None, "href").or_else(|| {
                self.get_attribute_ns(node, Some("http://www.w3.org/1999/xlink"), "href")
            })
        } else {
            self.get_attribute_ns(node, None, "src")
        }
    }

    /// No source-string allocation, including for non-executable data blocks.
    pub(crate) fn script_kind(&self, node: NodeId) -> Option<ScriptKind> {
        if self.tag_name(node) != Some("script") {
            return None;
        }
        let ns = self.namespace_uri(node)?;
        if ns != HTML_NAMESPACE && ns != SVG_NAMESPACE {
            return None;
        }
        let attr = |name| self.get_attribute_ns(node, None, name);
        let ty = attr("type");
        let language = if ty.is_none() && ns == HTML_NAMESPACE {
            attr("language")
        } else {
            None
        };
        let kind = classify(ty, language)?;
        if ns == HTML_NAMESPACE && kind == ScriptKind::Classic {
            if attr("nomodule").is_some() {
                return Some(ScriptKind::Suppressed);
            }
            if let (Some(target), Some(event)) = (attr("for"), attr("event")) {
                let event = trim_html(event);
                if !trim_html(target).eq_ignore_ascii_case("window")
                    || !(event.eq_ignore_ascii_case("onload")
                        || event.eq_ignore_ascii_case("onload()"))
                {
                    return Some(ScriptKind::Suppressed);
                }
            }
        }
        Some(kind)
    }

    /// HTML #script-force-async and SVG 2 #ScriptElement. This is a
    /// property of the element, including across adoption and wrapping
    /// in a different realm. No author-scripted accessor participates.
    pub(crate) fn script_force_async(&self, id: NodeId) -> bool {
        self.element_states
            .get(&id)
            .is_some_and(|s| s.script_force_async)
    }

    pub(crate) fn set_script_force_async(&mut self, id: NodeId, force: bool) {
        if self.script_force_async(id) != force {
            self.update_control_state(id, |state| state.script_force_async = force);
        }
    }

    /// A non-parser-created script starts with force async set. Adding an
    /// async attribute (including while cloning) clears it.
    pub(crate) fn initialize_dynamic_script(&mut self, node: NodeId) {
        if self.tag_name(node) == Some("script")
            && matches!(
                self.namespace_uri(node),
                Some(HTML_NAMESPACE | SVG_NAMESPACE)
            )
        {
            self.set_script_force_async(node, self.get_attribute_ns(node, None, "async").is_none());
        }
    }

    /// HTML #prepare-the-script-element steps 1–12. If type, source or
    /// connectivity prevents preparation, the parser association is lost
    /// and the element can be prepared again as a dynamic script.
    pub(crate) fn prepare_parser_script(&mut self, node: NodeId) -> Option<ScriptKind> {
        if self.script_started(node) {
            return None;
        }
        let kind = self.preparable_script(node);
        if kind.is_none() {
            self.initialize_dynamic_script(node);
        }
        kind
    }

    /// HTML #prepare-the-script-element. A script that made it past
    /// the early returns is already started when the intended document
    /// check fails. Moving it back must not trigger dynamic preparation.
    pub(crate) fn prepare_document_script(
        &mut self,
        node: NodeId,
        intended: NodeId,
    ) -> Option<ScriptKind> {
        let kind = self.prepare_parser_script(node)?;
        if self.owner_document(node) != Some(intended) {
            self.mark_script_started(node);
            return None;
        }
        Some(kind)
    }

    /// Empty inline scripts and unsupported types do not acquire the
    /// already started flag. They can still be prepared by a later mutation.
    pub(crate) fn preparable_script(&self, node: NodeId) -> Option<ScriptKind> {
        let kind = self.script_kind(node)?;
        if self.script_source(node).is_none()
            && !self.child_text_parts(node).any(|part| !part.is_empty())
        {
            return None;
        }
        if !self.is_dom_connected(node) {
            return None;
        }
        Some(if self.scripting_enabled_for(node) {
            kind
        } else {
            ScriptKind::Suppressed
        })
    }

    pub(crate) fn script_started(&self, node: NodeId) -> bool {
        self.started_scripts.contains(&node)
    }

    /// DOM #concept-child-text-content, including CDATASection children.
    pub(super) fn child_text_parts(&self, node: NodeId) -> impl Iterator<Item = &str> {
        self.child_iter(node)
            .filter_map(|child| match &self.nodes[child].data {
                NodeData::Text(text) | NodeData::CData(text) => Some(text.as_str()),
                _ => None,
            })
    }

    pub(crate) fn child_text_content(&self, node: NodeId) -> String {
        self.child_text_parts(node).collect()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use ScriptKind::*;

    #[test]
    fn parser_script_moved_away_and_back_respects_the_preparation_boundary() {
        let mut dom = Dom::parse_document("<!doctype html><body id=original>");
        let original = dom.document();
        let body = dom.get_by_id("original").unwrap();
        let other = dom.create_document("text/html");
        let root = dom.create_element("html");
        dom.append(other, root);
        for (kind, src, text, started) in [
            ("", None, "1", true),
            ("module", Some("m.js"), "", true),
            ("", Some(""), "", true),
            ("invalid", Some("a.js"), "", false),
            ("", None, "", false),
        ] {
            let node = dom.create_element("script");
            dom.set_attr(node, "type", kind);
            if let Some(src) = src {
                dom.set_attr(node, "src", src);
            }
            if !text.is_empty() {
                dom.append_text(node, text);
            }
            dom.append(root, node);
            assert_eq!(dom.owner_document(node), Some(other));
            assert_eq!(dom.prepare_document_script(node, original), None);
            assert_eq!(dom.script_started(node), started, "{kind} {src:?} {text}");
            dom.remove_attr(node, "type");
            dom.set_attr(node, "src", "next.js");
            dom.append(body, node);
            assert_eq!(
                dom.prepare_document_script(node, original),
                (!started).then_some(Classic)
            );
        }
    }

    #[test]
    fn script_kinds_use_ascii_case_and_only_trim_explicit_classic_essences() {
        for (ty, lang, expected) in [
            (None, None, Some(Classic)),
            (None, Some(""), Some(Classic)),
            (None, Some("JaVaScRiPt1.5"), Some(Classic)),
            (None, Some(" JavaScript "), None),
            (None, Some("module"), None),
            (Some(""), Some("ignored"), Some(Classic)),
            (Some(" "), None, None),
            (
                Some(" application/X-ECMASCRIPT\r\n\x0c"),
                None,
                Some(Classic),
            ),
            (Some("text/javascript; charset=utf-8"), None, None),
            (Some("text/javascript\u{a0}"), None, None),
            (Some("\x0btext/javascript"), None, None),
            (Some("MOdulE"), Some("vbscript"), Some(Module)),
            (Some(" module"), None, None),
            (Some("importmap\t"), None, None),
            (Some("iMpoRTmap"), None, Some(ImportMap)),
            (Some("sPeCuLaTionRuLes"), None, Some(SpeculationRules)),
            (Some("speculationrules "), None, None),
        ] {
            assert_eq!(
                classify(ty, lang),
                expected,
                "type={ty:?} language={lang:?}"
            );
        }
    }

    #[test]
    fn script_kinds_match_speculative_discovery() {
        let markup = r#"<script type=" module " src="ignored"></script>
            <script type="MoDuLe" src="mod.js"></script>
            <script type="text/jscript" src="old.js"></script>
            <script nomodule src="fallback.js"></script>
            <script type=" " src="blank"></script>
            <script language="javascript1.3" src="classic.js"></script>
            <script type="text/javascript;charset=utf-8" src="data"></script>
            <script for="document" event="load" src="ignored.js"></script>"#;
        assert_eq!(
            crate::js::external_scripts(markup),
            ["old.js", "classic.js"]
        );
        assert_eq!(crate::js::module_preloads(markup), ["mod.js"]);
        let jobs = crate::js::external_resources(markup);
        let urls: Vec<_> = jobs.iter().map(|job| job.source.as_str()).collect();
        assert_eq!(urls, ["old.js", "classic.js", "mod.js"]);
    }
}
