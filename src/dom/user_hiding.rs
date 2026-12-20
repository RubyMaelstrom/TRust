//! A deliberately small user stylesheet for empty advertising slots.
//! CSS Cascade 5 §6.2, CSS Display 3 §2.5. The only declaration introduced
//! is a user-important display:none. Author rules and DOM membership stay
//! intact. Consume plain hiding selectors only, never provided code, CSS
//! declarations, procedural selectors or queries over the rest of the page.
//!
//! The subscription index answers generic class/id queries directly. A
//! Document only retains its own exceptions and a small set of additional
//! selectors. Changes to an element's attributes already invalidate its
//! retained display, so no mutation observer or whole-tree rescan is needed.

use super::*;
use crate::http::content_filter;
use std::collections::HashSet;
use std::sync::OnceLock;

#[derive(Default)]
pub(super) struct Hiding {
    root: OnceLock<Rules>,
    children: FxHashMap<NodeId, OnceLock<Rules>>,
}

impl Hiding {
    pub(super) fn child(&mut self, document: NodeId) {
        self.children.entry(document).or_default();
    }

    pub(super) fn retained_bytes(&self) -> usize {
        self.children.capacity() * std::mem::size_of::<(NodeId, OnceLock<Rules>)>()
            + std::iter::once(&self.root)
                .chain(self.children.values())
                .filter_map(OnceLock::get)
                .map(Rules::retained_bytes)
                .sum::<usize>()
    }
}

#[derive(Default)]
struct Rules {
    generic: bool,
    exceptions: HashSet<String>,
    classes: FxHashSet<String>,
    ids: FxHashSet<String>,
    slots: FxHashMap<String, Vec<Slot>>,
}

struct Slot {
    tag: Option<String>,
    prefix: Option<String>,
}

fn identifier(text: &str) -> bool {
    !text.is_empty()
        && text
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'_' | b'-'))
}

impl Rules {
    fn new(url: &url::Url) -> Self {
        let site = content_filter::cosmetic_rules(url);
        let mut rules = Self {
            generic: !site.generichide,
            exceptions: site.exceptions,
            ..Default::default()
        };
        for selector in site.hide_selectors {
            if let Some(name) = selector.strip_prefix('.').filter(|s| identifier(s)) {
                rules.classes.insert(name.to_owned());
            } else if let Some(name) = selector.strip_prefix('#').filter(|s| identifier(s)) {
                rules.ids.insert(name.to_owned());
            } else if selector.contains("[id^=")
                || selector.contains("[class^=")
                || selector.contains("[data-")
            {
                rules.add_slot(&selector);
            }
        }
        rules
    }

    // Plain presence of a data attribute, or a literal case-sensitive id
    // or class prefix. Leave descendant, stateful and compound conditions
    // alone. A partial match cannot hide an otherwise unrelated subtree.
    fn add_slot(&mut self, selector: &str) {
        let Some((tag, tail)) = selector.split_once('[') else {
            return;
        };
        if !tag.is_empty() && !identifier(tag) {
            return;
        }
        let Some(inner) = tail.strip_suffix(']') else {
            return;
        };
        let (name, prefix) = if inner.starts_with("data-") && identifier(inner) {
            (inner, None)
        } else if let Some((name, text)) = inner.split_once("^=\"")
            && matches!(name, "class" | "id")
            && let Some(prefix) = text.strip_suffix('"').filter(|s| identifier(s))
        {
            (name, Some(prefix.to_owned()))
        } else {
            return;
        };
        self.slots.entry(name.to_owned()).or_default().push(Slot {
            tag: (!tag.is_empty()).then(|| tag.to_ascii_lowercase()),
            prefix,
        });
    }

    fn slot_matches(&self, tag: &str, attr: &str, value: &str) -> bool {
        self.slots.get(attr).is_some_and(|rules| {
            rules.iter().any(|slot| {
                slot.tag.as_deref().is_none_or(|name| name == tag)
                    && slot
                        .prefix
                        .as_deref()
                        .is_none_or(|prefix| value.starts_with(prefix))
            })
        })
    }

    fn hides(&self, view: StyleView<'_>, id: NodeId, tag: &str) -> bool {
        let mut ident = None;
        let mut class = None;
        for (attr, value) in view.nodes.attrs_in_no_namespace(id) {
            match attr {
                "class" => class = Some(value),
                "id" => ident = Some(value),
                name if name.starts_with("data-") => {}
                _ => continue,
            }
            if self.slot_matches(tag, attr, value) {
                return true;
            }
        }
        if ident.is_none() && class.is_none() {
            return false;
        }
        let classes = class.unwrap_or("").split_ascii_whitespace();
        if ident.is_some_and(|id| self.ids.contains(id))
            || (!self.classes.is_empty() && classes.clone().any(|c| self.classes.contains(c)))
        {
            return true;
        }
        // Generic lookups can also return a *complex* selector keyed
        // by one name. Accept only exact, single-token class/id selectors.
        self.generic
            && content_filter::engine()
                .hidden_class_id_selectors(classes, ident, &self.exceptions)
                .iter()
                .any(|selector| selector.strip_prefix(['.', '#']).is_some_and(identifier))
    }

    fn retained_bytes(&self) -> usize {
        let strings = self.classes.capacity() + self.ids.capacity() + self.exceptions.capacity();
        strings * std::mem::size_of::<String>()
            + self
                .classes
                .iter()
                .chain(self.ids.iter())
                .chain(self.exceptions.iter())
                .map(String::capacity)
                .sum::<usize>()
            + self.slots.capacity() * std::mem::size_of::<(String, Vec<Slot>)>()
            + self
                .slots
                .iter()
                .map(|(name, slots)| {
                    name.capacity()
                        + slots.capacity() * std::mem::size_of::<Slot>()
                        + slots
                            .iter()
                            .map(|slot| {
                                slot.tag.as_ref().map_or(0, String::capacity)
                                    + slot.prefix.as_ref().map_or(0, String::capacity)
                            })
                            .sum::<usize>()
                })
                .sum::<usize>()
    }
}

impl<B: StyleBackend + ?Sized> ComputeView<'_, B> {
    pub(super) fn hidden_by_user_filter(&self, id: NodeId) -> bool {
        let view = self.style_view();
        let Some(tag) = view.nodes.tag_name(id) else {
            return false;
        };
        if matches!(tag, "html" | "head" | "body")
            || view.nodes.namespace_uri(id) != Some(HTML_NAMESPACE)
            || !content_filter::enabled()
        {
            return false;
        }
        let doc = view.nodes.owner_document(id);
        let primary = doc == self.document();
        // The Document URL determines filter exceptions. A cross-origin
        // <base> changes resource resolution only.
        let url = self
            .0
            .properties()
            .document_bases
            .get(&doc)
            .or_else(|| primary.then(|| self.0.doc_url()).flatten());
        let Some(url) = url.filter(|url| matches!(url.scheme(), "http" | "https")) else {
            return false;
        };
        let index = self.0.style_index();
        let hiding = &index.hiding;
        let rules = if primary {
            &hiding.root
        } else if let Some(child) = hiding.children.get(&doc) {
            child
        } else {
            return false;
        };
        rules.get_or_init(|| Rules::new(url)).hides(view, id, tag)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn site(host: &str, body: &str) -> Dom {
        let mut dom = Dom::parse_document(body);
        dom.update_document_url(
            dom.document(),
            url::Url::parse(&format!("https://{host}/")).unwrap(),
        );
        dom
    }

    #[test]
    fn content_filter_user_hiding_follows_live_attributes_and_preserves_the_author_dom() {
        let mut dom = site(
            "publisher.example",
            r#"<!doctype html><body><div style="display:flex!important" id=target class="card ad-slot"><span id=child>offer</span></div></body>"#,
        );
        let target = dom.get_by_id("target").unwrap();
        let display = |dom: &Dom| dom.computed_value_resolved(target, "display").unwrap();
        assert_eq!(display(&dom), "none");
        assert_eq!(dom.text_content(target), "offer");
        assert!(dom.get_by_id("child").is_some());
        assert_eq!(dom.attr(target, "style"), Some("display:flex!important"));
        // Both class names designate ads in this subscription.
        dom.set_attr(target, "class", "advertorial card");
        assert_eq!(display(&dom), "none");
        dom.set_attr(target, "class", "program card");
        assert_eq!(display(&dom), "flex");
        dom.set_attr(target, "data-ad-cls", "test");
        assert_eq!(display(&dom), "none");
        dom.remove_attr(target, "data-ad-cls");
        assert_eq!(display(&dom), "flex");
        dom.set_attr(target, "id", "div-gpt-ad-524");
        assert_eq!(display(&dom), "none");
        dom.set_attr(target, "id", "visible");
        assert_eq!(display(&dom), "flex");
    }

    #[test]
    fn content_filter_user_hiding_respects_site_exceptions_and_private_schemes() {
        const MARKUP: &str = "<!doctype html><div id=ad_banner>visible?</div>";
        let hidden = |dom: &Dom| {
            dom.computed_display(dom.get_by_id("ad_banner").unwrap())
                .as_deref()
                == Some("none")
        };
        assert!(hidden(&site("publisher.example", MARKUP)));
        assert!(!hidden(&site("mediafire.com", MARKUP)));
        let mut local = Dom::parse_document(MARKUP);
        local.set_doc_url(Some(url::Url::parse("file:///local.html").unwrap()));
        assert!(!hidden(&local));
        let with_base = site(
            "publisher.example",
            &format!("{MARKUP}<base href='https://mediafire.com/'>"),
        );
        assert!(hidden(&with_base));
    }

    #[test]
    fn content_filter_never_truncates_a_selector_to_its_first_condition() {
        let mut rules = Rules::default();
        for invalid in [
            "[data-sponsor] span",
            "[data-sponsor]:hover",
            "div[id^=\"ad\"][style]",
            "p.ad[id^=\"ad\"]",
            "[id^=\"ad\" i]",
        ] {
            rules.add_slot(invalid);
        }
        assert!(rules.slots.is_empty());
        rules.add_slot("div[id^=\"ad\"]");
        assert!(!rules.slot_matches("span", "id", "ad-item"));
        assert!(rules.slot_matches("div", "id", "ad-item"));
    }
}
