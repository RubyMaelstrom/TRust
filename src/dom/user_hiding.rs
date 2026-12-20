//! A user stylesheet for advertising slots and sponsored links.
//! CSS Cascade 5 §6.2, CSS Display 3 §2.5. The only declaration introduced
//! is a user-important display:none. Author rules and DOM membership stay
//! intact. Consume plain hiding selectors only, never provided code, CSS
//! declarations, procedural selectors or queries over the rest of the page.
//!
//! The subscription index answers generic class/id queries directly. A
//! Document only retains the exceptions and indexed selectors applicable
//! to this URL. Attribute changes already invalidate the element and its
//! descendants. No mutation observer or whole-tree rescan is needed.

use super::*;
use crate::http::content_filter;
use std::collections::HashSet;
use std::sync::OnceLock;

mod slots;
use slots::Slots;

#[derive(Default)]
pub(super) struct Hiding {
    root: Option<Site>,
    children: FxHashMap<NodeId, Site>,
}

struct Site {
    address: Box<str>,
    rules: OnceLock<Box<Rules>>,
}

impl Hiding {
    /// CSSOM edits rebuild the author index but not the user's filters.
    /// Move an initialized set across that rebuild only while the document
    /// and its filter URL still match. Each new Window starts independently.
    pub(super) fn register(&mut self, dom: &Dom, doc: NodeId, previous: Option<&mut StyleIndex>) {
        if !content_filter::enabled() {
            return;
        }
        let primary = doc == dom.document();
        // The document URL determines exceptions. Ignore a cross-origin
        // <base>, which changes only resource resolution.
        let url = dom.properties.document_bases.get(&doc).or(if primary {
            dom.doc_url.as_ref()
        } else {
            None
        });
        let Some(url) = url.filter(|url| matches!(url.scheme(), "http" | "https")) else {
            return;
        };
        let key = content_filter::cosmetic_key(url);
        let prior = previous.and_then(|prev| {
            if primary {
                prev.hiding.root.take()
            } else {
                prev.hiding.children.remove(&doc)
            }
        });
        let site = prior
            .filter(|site| *site.address == *key)
            .unwrap_or_else(|| Site {
                address: key.into_owned().into_boxed_str(),
                rules: OnceLock::new(),
            });
        if primary {
            self.root = Some(site)
        } else {
            self.children.insert(doc, site);
        }
    }

    pub(super) fn retained_bytes(&self) -> usize {
        self.children.capacity() * std::mem::size_of::<(NodeId, Site)>()
            + self
                .root
                .iter()
                .chain(self.children.values())
                .map(|site| {
                    site.address.len()
                        + site
                            .rules
                            .get()
                            .map_or(0, |r| std::mem::size_of::<Rules>() + r.retained_bytes())
                })
                .sum::<usize>()
    }
}

#[derive(Default)]
struct Rules {
    generic: bool,
    exceptions: HashSet<String>,
    classes: FxHashSet<String>,
    ids: FxHashSet<String>,
    slots: Slots,
    image_parents: Slots,
}

fn identifier(text: &str) -> bool {
    starts_selector_identifier(&text.chars().peekable())
        && text
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'_' | b'-'))
}

impl Rules {
    fn new(url: &str) -> Self {
        let site = content_filter::engine().url_cosmetic_resources(url);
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
            } else if let Some((parent, child)) = selector.rsplit_once('>')
                && child.trim() == "img"
            {
                // Selectors 4 #child-combinators. A rule for a linked
                // image must leave all other content of the link alone.
                rules.image_parents.add(parent.trim_end());
            } else {
                rules.slots.add(&selector);
            }
        }
        rules.slots.finish();
        rules.image_parents.finish();
        rules
    }

    fn hides(&self, view: StyleView<'_>, id: NodeId, tag: &str) -> bool {
        if tag == "img"
            && let Some(parent) = view.selector_parent(id)
            && view.namespace_uri(parent) == Some(HTML_NAMESPACE)
            && let Some(parent_tag) = view.tag_name(parent)
            && view
                .nodes
                .attrs_in_no_namespace(parent)
                .any(|(attr, value)| {
                    self.image_parents
                        .matches(view, parent, parent_tag, attr, value)
                })
        {
            return true;
        }
        let mut ident = None;
        let mut class = None;
        for (attr, value) in view.nodes.attrs_in_no_namespace(id) {
            match attr {
                "class" => class = Some(value),
                "id" => ident = Some(value),
                _ => {}
            }
            if self.slots.matches(view, id, tag, attr, value) {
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
        // A name may be the index key for a longer selector.
        self.generic
            && content_filter::engine()
                .hidden_class_id_selectors(classes, ident, &self.exceptions)
                .iter()
                .any(|selector| slots::generic_matches(selector, view, id))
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
            + self.slots.retained_bytes()
            + self.image_parents.retained_bytes()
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
        if tag != "img" && view.nodes.attrs_in_no_namespace(id).next().is_none() {
            return false;
        }
        let doc = view.nodes.owner_document(id);
        let index = self.0.style_index();
        let site = if doc == self.document() {
            index.hiding.root.as_ref()
        } else {
            index.hiding.children.get(&doc)
        };
        site.is_some_and(|site| {
            site.rules
                .get_or_init(|| Box::new(Rules::new(&site.address)))
                .hides(view, id, tag)
        })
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
    fn content_filter_reuses_only_the_current_documents_rules() {
        let mut dom = site(
            "news.example",
            "<!doctype html><div id=ad_banner>story</div>",
        );
        let node = dom.get_by_id("ad_banner").unwrap();
        assert!(dom.computed_display(node).as_deref() == Some("none"));
        let rules = |dom: &Dom| {
            let index = dom.style_index();
            index
                .hiding
                .root
                .as_ref()
                .and_then(|site| site.rules.get())
                .map(|r| std::ptr::from_ref(r.as_ref()))
        };
        let cached = rules(&dom).unwrap();
        dom.touch_style();
        drop(dom.style_index());
        assert_eq!(rules(&dom), Some(cached));
        dom.update_document_url(
            dom.document(),
            url::Url::parse("https://mediafire.com/download").unwrap(),
        );
        assert_ne!(dom.computed_display(node).as_deref(), Some("none"));
    }

    #[test]
    fn content_filter_conditionals_follow_live_attributes_and_real_children() {
        let mut dom = site(
            "publisher.example",
            r#"<!doctype html>
            <a id=link href="https://track.fiverr.com/visit/click" style="display:flex!important">
                offer<img><span><img id=nested></span><img id=direct>
            </a>
            <div id=slot data-block-type="news"></div>
            <p data-freestar-ad></p>"#,
        );
        let link = dom.get_by_id("link").unwrap();
        let image = dom.get_by_id("direct").unwrap();
        let plain = dom.query(dom.document(), &SelectorList::parse("img").unwrap(), true)[0];
        let nested = dom.get_by_id("nested").unwrap();
        let hidden = |dom: &Dom, id| dom.computed_display(id).as_deref() == Some("none");
        assert!(!hidden(&dom, link));
        assert!(hidden(&dom, plain));
        assert!(hidden(&dom, image));
        assert!(!hidden(&dom, nested));
        assert!(dom.text_content(link).contains("offer"));
        dom.set_attr(link, "href", "https://publisher.example/article");
        assert!(!hidden(&dom, image));
        assert!(!hidden(&dom, plain));
        dom.set_attr(link, "href", "https://prf.hn/click/one");
        assert!(!hidden(&dom, image));
        dom.set_attr(link, "href", "https://prf.hn/click/one/adref:two");
        assert!(hidden(&dom, image));
        assert!(!hidden(&dom, link));
        dom.set_attr(link, "href", "https://aads.com/campaigns/third");
        assert!(hidden(&dom, link));
        assert_eq!(dom.attr(link, "style"), Some("display:flex!important"));
        dom.set_attr(link, "href", "/campaigns/third");
        assert_eq!(dom.computed_display(link).as_deref(), Some("flex"));
        dom.set_attr(link, "href", "https://aads.com/Campaigns/third");
        assert!(!hidden(&dom, link));
        let slot = dom.get_by_id("slot").unwrap();
        assert!(!hidden(&dom, slot));
        dom.set_attr(slot, "data-block-type", "ad");
        assert!(hidden(&dom, slot));
        dom.set_attr(slot, "data-block-type", "article");
        assert!(!hidden(&dom, slot));
        let p = dom.query(dom.document(), &SelectorList::parse("p").unwrap(), true)[0];
        assert!(!hidden(&dom, p));
        dom.set_attr(p, "id", "feature");
        assert!(hidden(&dom, p));
        dom.remove_attr(p, "id");
        assert!(!hidden(&dom, p));
    }

    #[test]
    fn content_filter_never_truncates_a_selector_to_its_first_condition() {
        let mut rules = Rules::default();
        for unsupported in [
            "[data-sponsor] span",
            "[data-sponsor]:hover",
            "p.ad:has(> img)",
            r#"[id^="ad"] + div"#,
            "[id],[title]",
            "[data-sponsor]::after",
            "[data-sponsor][*|style]",
            "[data-sponsor][href*=\"x\" u]",
        ] {
            rules.slots.add(unsupported);
        }
        rules.slots.finish();
        assert_eq!(rules.slots.retained_bytes(), 0);
        let mut dom = site(
            "publisher.example",
            r#"<!doctype html>
            <p id=ad-item data-sponsor class=ad>offer</p><div id=ad-new></div>"#,
        );
        let p = dom.get_by_id("ad-item").unwrap();
        let div = dom.get_by_id("ad-new").unwrap();
        let check = |dom: &Dom, rules: &Rules, node| {
            rules.hides(dom.style_view(), node, dom.tag_name(node).unwrap())
        };
        rules.slots.add(r#"div[id^="ad"][style]"#);
        rules.slots.add(r#"p.ad[id^="ad"][title$="\5d X" i]"#);
        rules.slots.finish();
        assert!(!check(&dom, &rules, p));
        assert!(!check(&dom, &rules, div));
        dom.set_attr(p, "title", "[box]x");
        assert!(check(&dom, &rules, p));
        dom.set_attr(p, "class", "adventure");
        assert!(!check(&dom, &rules, p));
        dom.set_attr(div, "style", "");
        assert!(check(&dom, &rules, div));
    }

    #[test]
    fn content_filter_prefix_index_keeps_overlapping_and_scoped_rules_separate() {
        let mut rules = Rules::default();
        let prefixes = [
            "abz", "aab", "abc", "abcd", "ab", "ab", "abb", "abcx", "b", "ñ", "🎒",
        ];
        for p in prefixes {
            rules.slots.add(&format!(r#"a[href^="{p}"]"#));
        }
        rules.slots.add(r#"a[href^=""]"#);
        rules.slots.add(r#"div[href^="a"]"#);
        rules.slots.finish();
        let mut dom = site("publisher.example", r#"<!doctype html><a id=link></a>"#);
        let link = dom.get_by_id("link").unwrap();
        for v in [
            "", "a", "aa", "aaa", "aad", "aabbb", "ab", "aba", "abzz", "ac", "b", "ba", "cb", "Ñ",
            "ñé", "🎒123", "🎓", "x",
        ] {
            dom.set_attr(link, "href", v);
            assert_eq!(
                rules.hides(dom.style_view(), link, "a"),
                prefixes.iter().any(|p| v.starts_with(p)),
                "{v}"
            );
        }
    }
}
