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

    /// Empty inline scripts and unsupported types do not acquire the
    /// already started flag. They can still be prepared by a later mutation.
    pub(crate) fn preparable_script(&self, node: NodeId) -> Option<ScriptKind> {
        let kind = self.script_kind(node)?;
        if self.get_attribute_ns(node, None, "src").is_none()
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
    fn child_text_parts(&self, node: NodeId) -> impl Iterator<Item = &str> {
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
