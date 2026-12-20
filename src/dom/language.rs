//! HTML #language, #attr-meta-http-equiv-content-language, Selectors 4
//! #the-lang-pseudo, RFC 4647 §3.3.2 and RFC 5646 §§2.1, 4.5.
//! Keep the original language string for DOM and text consumers. Only
//! matching uses canonical subtags and the registry's extlang prefixes.

use super::{Dom, NodeData, NodeId};
use std::borrow::Cow;
use std::collections::BTreeMap;

mod registry;

#[derive(Clone)]
pub(super) struct DefaultLanguage {
    pub(super) tag: Box<str>,
    pragma: bool,
}

impl Dom {
    /// HTTP is the last fallback. A pragma can already have been
    /// processed during a one-shot parse before response metadata arrives.
    pub(crate) fn set_document_language(&mut self, document: NodeId, header: Option<&str>) {
        if self
            .document_languages
            .get(&document)
            .is_some_and(|entry| entry.pragma)
        {
            return;
        }
        self.set_language_fallback(document, header, false);
    }

    fn set_language_fallback(&mut self, document: NodeId, tag: Option<&str>, pragma: bool) {
        let old = self.document_languages.get(&document);
        if old.map(|entry| entry.tag.as_ref()) == tag {
            if pragma && let Some(entry) = self.document_languages.get_mut(&document) {
                entry.pragma = true;
            }
            return;
        }
        if let Some(tag) = tag {
            self.document_languages.insert(
                document,
                DefaultLanguage {
                    tag: tag.into(),
                    pragma,
                },
            );
        } else {
            self.document_languages.remove(&document);
        }
        // The fallback also applies to detached nodes of this Document.
        // Invalidate selector and text metrics even for an empty new meta.
        self.touch();
    }

    /// Only insertion in a document tree runs this pragma. Removing or
    /// editing the meta element cannot retract an earlier valid result.
    pub(super) fn note_language_meta(&mut self, node: NodeId) {
        if !self.is_html_element(node)
            || !self
                .get_attribute_ns(node, None, "http-equiv")
                .is_some_and(|s| s.eq_ignore_ascii_case("content-language"))
        {
            return;
        }
        let doc = self.tree_scope(node);
        if !matches!(self.nodes[doc].data, NodeData::Document) {
            return;
        }
        let Some(candidate) = self
            .get_attribute_ns(node, None, "content")
            .filter(|s| !s.contains(','))
            .and_then(|s| s.split_ascii_whitespace().next())
            .map(str::to_owned)
        else {
            return;
        };
        self.set_language_fallback(doc, Some(&candidate), true);
    }
}

/// Thousands of descendants can inherit one language. Memoize a single
/// bounded string comparison per parsed :lang() instead of parsing the same
/// tag, sorting its extensions and consulting the registry on every match.
/// Key by content so edits, adoption and selector reuse need no invalidation.
#[derive(Debug)]
pub(super) struct Ranges {
    values: Vec<String>,
    first: std::sync::OnceLock<(Box<str>, bool)>,
}

impl PartialEq for Ranges {
    fn eq(&self, other: &Self) -> bool {
        self.values == other.values
    }
}
impl Eq for Ranges {}

impl Ranges {
    pub(super) fn retained_bytes(&self) -> usize {
        std::mem::size_of::<Self>()
            .saturating_add(self.values.capacity() * std::mem::size_of::<String>())
            .saturating_add(self.values.iter().map(String::capacity).sum::<usize>())
            .saturating_add(self.first.get().map_or(0, |(language, _)| language.len()))
    }

    pub(super) fn matches(&self, language: Option<&str>) -> bool {
        let tag = language.unwrap_or("");
        if tag.is_empty() {
            return self.values.iter().any(String::is_empty);
        }
        if tag.len() <= 64 {
            let (first, result) = self.first.get_or_init(|| (tag.into(), self.test(tag)));
            if first.as_ref() == tag {
                return *result;
            }
        }
        self.test(tag)
    }

    fn test(&self, language: &str) -> bool {
        let Some(tag) = canonical(language, false) else {
            return false;
        };
        self.values.iter().any(|range| extended_filter(&tag, range))
    }
}

/// An invalid CSS argument invalidates the selector. A syntactically
/// valid CSS argument with an ill-formed language range matches nothing.
pub(super) fn parse_ranges(raw: &str) -> Option<Box<Ranges>> {
    let mut parser = cssparser::Parser::new(raw);
    let mut ranges = Vec::new();
    loop {
        let value = match parser.next().ok()? {
            cssparser::Token::Ident(value) | cssparser::Token::QuotedString(value) => value,
            _ => return None,
        };
        if let Some(tag) = canonical(value.as_ref(), true) {
            ranges.push(tag.into_owned());
        }
        if parser.is_exhausted() {
            return Some(Box::new(Ranges {
                values: ranges,
                first: Default::default(),
            }));
        }
        parser.expect_comma().ok()?;
    }
}

fn extended_filter(tag: &str, range: &str) -> bool {
    let mut subtags = tag.split('-');
    for (i, part) in range.split('-').enumerate() {
        loop {
            let Some(subtag) = subtags.next() else {
                return false;
            };
            if part == "*" || part.eq_ignore_ascii_case(subtag) {
                break;
            }
            // The first subtag is anchored. No wildcard can skip a
            // singleton extension or the private-use boundary.
            if i == 0 || subtag.len() == 1 {
                return false;
            }
        }
    }
    true
}

fn alpha(part: &str) -> bool {
    part.as_bytes().iter().all(u8::is_ascii_alphabetic)
}

fn region(part: &str) -> bool {
    match part.len() {
        2 => alpha(part),
        3 => part.as_bytes().iter().all(u8::is_ascii_digit),
        _ => false,
    }
}

fn short_lower<const N: usize>(part: &str) -> Option<[u8; N]> {
    let mut bytes: [u8; N] = part.as_bytes().try_into().ok()?;
    bytes.make_ascii_lowercase();
    Some(bytes)
}

/// A very common "en" or "en-US" needs no allocation. Check aliases
/// here too since "iw" and historical region codes need substitution.
fn plain_tag(input: &str) -> bool {
    let (first, suffix) = input
        .split_once('-')
        .map_or((input, None), |(a, b)| (a, Some(b)));
    let Some(primary) = short_lower::<2>(first) else {
        return false;
    };
    if !alpha(first) || registry::language(std::str::from_utf8(&primary).unwrap()).is_some() {
        return false;
    }
    if let Some(suffix) = suffix {
        if !region(suffix) {
            return false;
        }
        if let Some(code) = short_lower::<2>(suffix) {
            return registry::region(std::str::from_utf8(&code).unwrap()).is_none();
        }
    }
    true
}

fn canonical(input: &str, range: bool) -> Option<Cow<'_, str>> {
    if input.is_empty() || plain_tag(input) || (range && input == "*") {
        return Some(Cow::Borrowed(input));
    }
    if !input.is_ascii() {
        return None;
    }
    let lower = input.to_ascii_lowercase();
    let mut raw = lower.as_str();
    if let Some(replacement) = registry::tag(raw) {
        if raw == replacement {
            // Grandfathered with no preferred form, e.g. i-default.
            return Some(Cow::Borrowed(replacement));
        }
        raw = replacement;
    }
    let mut parts = raw.split('-').peekable();
    let primary = parts.next()?;
    let private = primary == "x";
    if private {
        if parts.peek().is_none() || !parts.all(alphanumeric) {
            return None;
        }
        return Some(Cow::Owned(raw.to_owned()));
    }
    if !(range && primary == "*" || (2..=8).contains(&primary.len()) && alpha(primary)) {
        return None;
    }
    let mut main = registry::language(primary).unwrap_or(primary);
    let mut extra = String::new();
    if primary.len() <= 3 {
        // RFC 5646 §2.1 permits up to three syntactic extlangs.
        // A registered one has a prefix and its own preferred primary.
        for i in 0..3 {
            let Some(code) = parts.next_if(|p| p.len() == 3 && alpha(p)) else {
                break;
            };
            if let Some(prefix) = registry::prefix(code) {
                if i != 0 || (prefix != primary && primary != "*") {
                    return None;
                }
                main = code;
            } else {
                push_subtag(&mut extra, code);
            }
        }
    }
    let mut result = String::with_capacity(raw.len() + 4);
    if let Some(prefix) = registry::prefix(main) {
        result.push_str(if primary == "*" { "*" } else { prefix });
        result.push('-');
    }
    result.push_str(main);
    result.push_str(&extra);
    if let Some(script) = parts.next_if(|p| p.len() == 4 && alpha(p)) {
        push_subtag(&mut result, script);
    }
    if let Some(place) = parts.next_if(|p| region(p)) {
        push_subtag(&mut result, registry::region(place).unwrap_or(place));
    }
    let mut variants = rustc_hash::FxHashSet::default();
    while let Some(variant) = parts.next_if(|p| {
        alphanumeric(p) && (p.len() >= 5 || p.len() == 4 && p.as_bytes()[0].is_ascii_digit())
    }) {
        let preferred = registry::variant(variant).unwrap_or(variant);
        if !variants.insert(preferred) {
            return None;
        }
        push_subtag(&mut result, preferred);
    }
    let mut extensions = BTreeMap::new();
    while let Some(key) = parts.next_if(|p| p.len() == 1 && *p != "x" && alphanumeric(p)) {
        let mut suffix = String::new();
        while let Some(part) = parts.next_if(|p| p.len() >= 2 && alphanumeric(p)) {
            push_subtag(&mut suffix, part);
        }
        if suffix.is_empty() || extensions.insert(key, suffix).is_some() {
            return None;
        }
    }
    for (key, suffix) in extensions {
        push_subtag(&mut result, key);
        result.push_str(&suffix);
    }
    if let Some(marker) = parts.next() {
        if marker != "x" || parts.peek().is_none() {
            return None;
        }
        push_subtag(&mut result, marker);
        for part in parts {
            if !alphanumeric(part) {
                return None;
            }
            push_subtag(&mut result, part);
        }
    }
    Some(Cow::Owned(result))
}

fn alphanumeric(s: &str) -> bool {
    (1..=8).contains(&s.len()) && s.as_bytes().iter().all(u8::is_ascii_alphanumeric)
}
fn push_subtag(result: &mut String, part: &str) {
    result.push('-');
    result.push_str(part);
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::dom::SelectorList;

    #[test]
    fn language_memo_depends_on_the_tag_and_keeps_selector_equality_pure() {
        let a = parse_ranges("de-DE,he").unwrap();
        let b = parse_ranges("de-DE,he").unwrap();
        assert!(!a.matches(None));
        assert!(!a.matches(Some(&"x".repeat(512))));
        assert!(a.first.get().is_none());
        assert!(a.matches(Some("de-Latn-DE-1996")));
        assert!(!b.matches(Some("de-AT")));
        assert_eq!(a, b);
        for tag in [
            "de-Latn-DE-1996",
            "de-AT",
            "iw",
            "en",
            "",
            "de-DE",
            "x-de-de",
        ] {
            assert_eq!(a.matches(Some(tag)), b.matches(Some(tag)));
        }
        assert!(!a.matches(Some("de-AT")));
        assert!(b.matches(Some("de-DE")));
        assert_eq!(a, b);
    }

    #[test]
    fn language_ranges_use_canonical_extlangs_and_extended_filtering() {
        for (tag, raw, expected) in [
            ("de-Latn-DE-1996", "DE-de", true),
            ("de-Latn-DE-1996", r#""*-DE""#, true),
            ("fr-Latn-CH", r"\*-ch", true),
            ("fr-x-CH", r"\*-ch", false),
            ("fr-Latn-CH", "CH", false),
            ("en-x-foobar", "en-foobar", false),
            ("en-x-foobar", "en-x-foobar", true),
            ("en-b-abc-a-def", "en-a-def-b-abc", true),
            ("en-GB-oed", "en-GB-oxendict", true),
            ("en-GB-oxendict", "en-GB-oed", true),
            ("zh-Hakka", "zh-hak", true),
            ("hak-CN", "zh", true),
            ("zh-Hant", "hak", false),
            ("sgn-BR", "bzs", true),
            ("sgn-bzs", "sgn-BR", true),
            ("i-navajo", "nv", true),
            ("iw-IL", "he", true),
            ("he-IL", "iw", true),
            ("de-DD", "de-DE", true),
            ("el-Grek", "de, fr, el", true),
            ("i-default", "I-Default", true),
            ("und", r#""*""#, true),
            ("", r#""*""#, false),
            ("", r#""""#, true),
            ("xyzzy", "xyzzy", true),
            ("åå", "åå", false),
            ("fr-ninechars", "fr", false),
            ("fr-a-sub-a-ext", "fr", false),
            ("fr-abcde-abcde", "fr", false),
            ("fr-CH", r#""", fr"#, true),
            ("fr-CH", r#""not a tag",fr"#, true),
            ("fr", r#""fr-""#, false),
        ] {
            let ranges = parse_ranges(raw).unwrap();
            assert_eq!(
                ranges.matches(Some(tag)),
                expected,
                "{tag} :lang({raw}) {ranges:?}"
            );
        }
        for raw in [
            "", "*,en", "en,", ",fr", "en,,fr", "42", "fr de", "'en' fr", "url(fr)",
        ] {
            assert!(parse_ranges(raw).is_none(), "{raw}");
        }
    }

    fn selected(dom: &Dom, id: NodeId, selector: &str) -> bool {
        dom.matches(id, &SelectorList::parse(selector).unwrap())
    }

    #[test]
    fn language_uses_namespaces_and_dom_parent_including_shadow_hosts() {
        let mut dom = Dom::parse_document(
            r#"<main lang=en-CA><div id=host><span id=child xml:lang=fr></span></div><svg id=svg lang=it></svg></main>"#,
        );
        let host = dom.get_by_id("host").unwrap();
        let child = dom.get_by_id("child").unwrap();
        let svg = dom.get_by_id("svg").unwrap();
        let foreign = dom.create_element_ns("urn:test", None, "test");
        dom.append(host, foreign);
        dom.set_attr(foreign, "lang", "fr");
        let shadow = dom.attach_shadow(host);
        let slot = dom.create_element("slot");
        dom.append(shadow, slot);
        assert!(selected(&dom, slot, ":lang(en-CA)"));
        dom.set_attr(slot, "lang", "es");
        assert!(selected(&dom, slot, ":lang(es)"));
        assert!(selected(&dom, child, ":lang(en)"));
        assert!(selected(&dom, foreign, ":lang(en)"));
        assert!(selected(&dom, svg, ":lang(it)"));
        let xml = Some("http://www.w3.org/XML/1998/namespace");
        dom.set_attribute_ns(foreign, xml, Some("xml"), "lang", "fa");
        dom.set_attribute_ns(svg, xml, Some("xml"), "lang", "de-Latn-DE");
        assert!(selected(&dom, foreign, ":lang(fa)"));
        assert!(selected(&dom, svg, ":lang(de-DE)"));
        dom.set_attr(child, "lang", "");
        assert!(selected(&dom, child, r#":lang("")"#));
        assert!(!selected(&dom, child, r#":lang("*")"#));
    }

    #[test]
    fn language_meta_fallback_is_document_scoped_and_set_only_on_insertion() {
        let mut dom = Dom::parse_document(
            "<style>:lang(hr){color:red}:lang(fr){color:blue}</style><div id=x></div>",
        );
        let doc = dom.document();
        let x = dom.get_by_id("x").unwrap();
        let other = dom.create_document("text/html");
        let detached = dom.create_element("small");
        dom.set_document_language(doc, Some("hr"));
        dom.set_document_language(other, Some("es"));
        assert_eq!(
            dom.computed_value_resolved(x, "color").as_deref(),
            Some("red")
        );
        let meta = dom.create_element("meta");
        dom.set_attr(meta, "http-equiv", "Content-Language");
        dom.set_attr(meta, "content", "en,fr");
        dom.append(x, meta);
        dom.set_attr(meta, "content", "  fr extra  ");
        assert_eq!(dom.inherited_lang(x), Some("hr"));
        dom.detach(meta);
        dom.append(x, meta);
        dom.detach(meta);
        assert_eq!(
            dom.computed_value_resolved(x, "color").as_deref(),
            Some("blue")
        );
        assert_eq!(dom.inherited_lang(detached), Some("fr"));
        dom.adopt_node(other, detached).unwrap();
        assert_eq!(dom.inherited_lang(detached), Some("es"));
        let shadow = dom.attach_shadow(x);
        dom.set_attr(meta, "content", "de");
        dom.append(shadow, meta);
        assert_eq!(dom.inherited_lang(x), Some("fr"));
        dom.set_document_language(doc, Some("it"));
        assert!(selected(&dom, x, ":lang(fr)"));
        let parsed =
            Dom::parse_document("<meta http-equiv=content-language content=de><p id=p></p>");
        assert_eq!(
            parsed.inherited_lang(parsed.get_by_id("p").unwrap()),
            Some("de")
        );
    }
}
