//! A user stylesheet for advertising slots and sponsored links.
//! CSS Cascade 5 §6.2, CSS Display 3 §2.5. The only declaration introduced
//! is a user-important display:none. Author rules and DOM membership stay
//! intact. Consume plain hiding selectors only, never provided code, CSS
//! declarations or procedural actions. Structural conditions use the
//! normal document selector matcher and its invalidation routes.
//!
//! The subscription index answers generic class/id queries directly. A
//! Document only retains the exceptions and indexed selectors applicable
//! to this URL. The normal cascade already invalidates a changed element
//! and its descendants. Register non-local dependencies separately.

use super::*;
use crate::http::content_filter;
use std::collections::HashSet;
use std::sync::OnceLock;

mod relations;
mod slots;
use slots::Slots;

#[derive(Default)]
pub(super) struct Hiding {
    root: Option<Arc<Site>>,
    children: FxHashMap<NodeId, Arc<Site>>,
}

struct Site {
    address: Box<str>,
    rules: Arc<Rules>,
}

impl Hiding {
    /// CSSOM edits rebuild the author index but not the user's filters.
    /// Share a set across that rebuild only while the document
    /// and its filter URL still match. Each new Window starts independently.
    pub(super) fn register(&mut self, dom: &Dom, doc: NodeId, previous: Option<&StyleIndex>) {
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
                prev.hiding.root.clone()
            } else {
                prev.hiding.children.get(&doc).cloned()
            }
        });
        let site = prior
            .filter(|site| *site.address == *key)
            .unwrap_or_else(|| {
                Arc::new(Site {
                    rules: Rules::for_url(&key),
                    address: key.into_owned().into_boxed_str(),
                })
            });
        if primary {
            self.root = Some(site)
        } else {
            self.children.insert(doc, site);
        }
    }

    /// A changed filter URL can select a new set of structural rules
    /// even when all author sheets are identical.
    pub(super) fn same_inputs(&self, other: &Self) -> bool {
        let root = match (&self.root, &other.root) {
            (Some(a), Some(b)) => Arc::ptr_eq(a, b),
            (None, None) => true,
            _ => false,
        };
        root && self.children.len() == other.children.len()
            && self
                .children
                .iter()
                .all(|(id, site)| other.children.get(id).is_some_and(|s| Arc::ptr_eq(s, site)))
    }

    /// An image rule may test its parent's style attribute. Structural
    /// selectors also have to account for a style condition to the left
    /// of the subject. Conditions on the edited node are checked directly.
    pub(super) fn style_can_hide_other_nodes(&self) -> bool {
        self.root
            .as_ref()
            .is_some_and(|site| site.rules.indirect_style)
    }

    pub(super) fn dependencies(&self, root: NodeId) -> impl Iterator<Item = (NodeId, &StyleRule)> {
        self.root
            .iter()
            .map(move |site| (root, site))
            .chain(self.children.iter().map(|(&id, site)| (id, site)))
            .flat_map(|(id, site)| {
                site.rules
                    .relations
                    .dependencies()
                    .map(move |rule| (id, rule))
            })
    }

    pub(super) fn retained_bytes(&self) -> usize {
        let mut counted = FxHashSet::default();
        self.children.capacity() * std::mem::size_of::<(NodeId, Arc<Site>)>()
            + self
                .root
                .iter()
                .chain(self.children.values())
                .map(|site| {
                    size_of::<Site>()
                        + site.address.len()
                        + if counted.insert(Arc::as_ptr(&site.rules)) {
                            size_of::<Rules>() + site.rules.retained_bytes()
                        } else {
                            0
                        }
                })
                .sum::<usize>()
    }
}

#[derive(Default)]
struct Rules {
    generic: bool,
    indirect_style: bool,
    exceptions: HashSet<String>,
    classes: FxHashSet<String>,
    ids: FxHashSet<String>,
    slots: Slots,
    image_parents: Slots,
    relations: relations::Relations,
}

fn identifier(text: &str) -> bool {
    starts_selector_identifier(&text.chars().peekable())
        && text
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'_' | b'-'))
}

impl Rules {
    /// The subscription usually returns the same several hundred
    /// selectors. Keep exactly one URL-independent compiled set. Use a
    /// fixed unresolvable name to obtain a candidate without retaining a
    /// visited address. This lookup never leaves the process. Equality of
    /// every selector and exception decides whether it can be shared.
    fn for_url(url: &str) -> Arc<Self> {
        static COMMON: OnceLock<(HashSet<String>, Arc<Rules>)> = OnceLock::new();
        let engine = content_filter::engine();
        let site = engine.url_cosmetic_resources(url);
        let (selectors, rules) = COMMON.get_or_init(|| {
            let generic = engine.url_cosmetic_resources("https://filters.invalid/");
            let rules = Self::compile(
                &generic.hide_selectors,
                !generic.generichide,
                generic.exceptions,
            );
            (generic.hide_selectors, Arc::new(rules))
        });
        if site.generichide != rules.generic
            && site.exceptions == rules.exceptions
            && *selectors == site.hide_selectors
        {
            return rules.clone();
        }
        Arc::new(Self::compile(
            &site.hide_selectors,
            !site.generichide,
            site.exceptions,
        ))
    }

    fn compile(selectors: &HashSet<String>, generic: bool, exceptions: HashSet<String>) -> Self {
        let mut rules = Self {
            generic,
            exceptions,
            ..Default::default()
        };
        for selector in selectors {
            if let Some(name) = selector.strip_prefix('.').filter(|s| identifier(s)) {
                rules.classes.insert(name.to_owned());
            } else if let Some(name) = selector.strip_prefix('#').filter(|s| identifier(s)) {
                rules.ids.insert(name.to_owned());
            } else if let Some((parent, child)) = selector.rsplit_once('>')
                && child.trim() == "img"
                && rules.image_parents.add(parent.trim_end())
            {
                // Selectors 4 #child-combinators. A rule for a linked
                // image must leave all other content of the link alone.
                continue;
            } else if !rules.slots.add(selector) {
                rules.relations.add(selector);
            }
        }
        rules.slots.finish();
        rules.image_parents.finish();
        rules.relations.finish(rules.generic, &rules.exceptions);
        rules.indirect_style =
            rules.image_parents.observes_style() || rules.relations.observes_other_style();
        rules
    }

    fn hides(&self, view: StyleView<'_>, id: NodeId, tag: &str) -> bool {
        if self.relations.hides(view, id) {
            return true;
        }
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
            + self.relations.retained_bytes()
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
        let index = self.0.style_index();
        let site = if doc == self.document() {
            index.hiding.root.as_ref()
        } else {
            index.hiding.children.get(&doc)
        };
        site.is_some_and(|site| site.rules.hides(view, id, tag))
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
                .map(|site| Arc::as_ptr(&site.rules))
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
    fn content_filter_style_condition_prevents_reusing_a_point_target() {
        let mut dom = site(
            "publisher.example",
            r#"<!doctype html><div id="crt-example">Item</div>"#,
        );
        let id = dom.get_by_id("crt-example").unwrap();
        assert!(!dom.is_hidden(id));
        let before = dom.top_document_revision();
        dom.set_cssom_inline(id, cssom::parse_in("background-color:green", false));
        assert_ne!(dom.top_document_revision(), before);
        assert!(dom.is_hidden(id));
    }

    #[test]
    fn content_filter_compiled_common_rules_are_shared_without_owning_urls() {
        let a = Rules::for_url("https://reader-a.example/article?q=1");
        let b = Rules::for_url("https://reader-b.example/updates#part");
        let c = Rules::for_url("https://9gag.com/");
        let d = Rules::for_url("https://mediafire.com/download");
        assert!(Arc::ptr_eq(&a, &b));
        assert!(!Arc::ptr_eq(&a, &c));
        assert!(!Arc::ptr_eq(&a, &d));
    }

    #[test]
    fn content_filter_structural_selectors_use_the_subject_and_follow_reuse() {
        let mut dom = site(
            "publisher.example",
            r#"<!doctype html>
          <section id="box" class="banner-img">
            <p id="sponsor" class="pbl" style="display:block!important">Offer</p>
            <div><p id="nested" class="pbl">Story</p></div>
          </section>
          <section class="dd-dialog-wrapper" id="dialog">
            <div><span id="message" class="response__promoted">Offer</span></div>
          </section>
          <section class="ob_dual_right">
            <b class="odb_div" id="before">Earlier story</b>
            <h2 id="head" class="ob_ads_header">Sponsored</h2>
            <i>divider</i><b class="odb_div" id="after">Offer</b>
          </section>
          <section id="card" class="category-ad post">Story</section>"#,
        );
        let id = |name| dom.get_by_id(name).unwrap();
        let [
            outer,
            ad,
            nested,
            dialog,
            promotion,
            before,
            head,
            after,
            card,
        ] = [
            "box", "sponsor", "nested", "dialog", "message", "before", "head", "after", "card",
        ]
        .map(id);
        let hidden = |dom: &Dom, n| dom.computed_display(n).as_deref() == Some("none");
        for node in [ad, promotion, after] {
            assert!(hidden(&dom, node), "{node}");
        }
        for node in [outer, nested, dialog, before, card] {
            assert!(!hidden(&dom, node), "{node}");
        }
        dom.set_attr(outer, "class", "article");
        dom.set_attr(dialog, "class", "ordinary");
        dom.set_attr(head, "class", "article-heading");
        dom.set_attr(card, "class", "category-ad");
        for node in [ad, promotion, after] {
            assert!(!hidden(&dom, node), "{node}");
        }
        assert!(hidden(&dom, card));
        assert_eq!(dom.attr(ad, "style"), Some("display:block!important"));
        dom.set_attr(head, "class", "ob_ads_header");
        assert!(hidden(&dom, after));
        dom.append(outer, head);
        assert!(!hidden(&dom, after));
        dom.set_attr(outer, "class", "banner-img");
        assert!(hidden(&dom, ad));
        dom.append(dialog, ad);
        assert!(!hidden(&dom, ad));
    }

    #[test]
    fn content_filter_has_rules_invalidate_only_their_document_and_observe_all_children() {
        let mut dom = site(
            "9gag.com",
            r#"<!doctype html>
           <style>article{display:grid!important}</style>
           <article id=a><div id=first><b id=flag>plain</b></div></article>
           <article id=b><div id=second></div></article>"#,
        );
        let [a, b, flag, first, second] =
            ["a", "b", "flag", "first", "second"].map(|name| dom.get_by_id(name).unwrap());
        let expect = |dom: &Dom, left: &str, right: &str| {
            assert_eq!(dom.computed_display(a).as_deref(), Some(left));
            assert_eq!(dom.computed_display(b).as_deref(), Some(right));
        };
        expect(&dom, "grid", "grid");
        dom.set_attr(flag, "class", "promoted");
        expect(&dom, "none", "grid");
        dom.append(second, flag);
        expect(&dom, "grid", "none");
        dom.remove_attr(flag, "class");
        expect(&dom, "grid", "grid");
        dom.set_attr(flag, "class", "promoted");
        expect(&dom, "grid", "none");
        dom.update_document_url(
            dom.document(),
            url::Url::parse("https://publisher.example/").unwrap(),
        );
        expect(&dom, "grid", "grid");
        dom.update_document_url(
            dom.document(),
            url::Url::parse("https://9gag.com/").unwrap(),
        );
        expect(&dom, "grid", "none");
        dom.touch_style();
        dom.append(first, flag);
        expect(&dom, "none", "grid");
        dom.set_attr(flag, "class", "ordinary");
        expect(&dom, "grid", "grid");
    }

    #[test]
    fn content_filter_respects_exact_exceptions_and_rejects_whole_actions() {
        let dom = site(
            "publisher.example",
            r#"<!doctype html>
            <section class="banner-img" id=box><b class="pbl" id=card>content</b></section>"#,
        );
        let [host, child] = ["box", "card"].map(|key| dom.get_by_id(key).unwrap());
        let mut rules = relations::Relations::default();
        for selector in [
            "section",
            "*",
            ".banner-img > .pbl:visited",
            ".banner-img:has(> :hover)",
            "section:has(> b:has(img))",
            "section:has(> b)::after",
            ".banner-img:style(display:block)",
            ".banner-img > b, .other",
            ".banner-img:has(> .pbl):remove()",
            "section > .pbl::before",
        ] {
            rules.add(selector);
        }
        assert_eq!(rules.retained_bytes(), 0);
        let mut exceptions = HashSet::new();
        exceptions.insert(".banner-img > .pbl".to_string());
        rules.finish(true, &exceptions);
        assert!(!rules.hides(dom.style_view(), child));
        assert!(!rules.hides(dom.style_view(), host));
        let mut disabled = relations::Relations::default();
        disabled.finish(false, &HashSet::new());
        assert!(!disabled.hides(dom.style_view(), child));
        let mut scoped = relations::Relations::default();
        scoped.add("section:has(> b.pbl)");
        scoped.finish(false, &HashSet::new());
        assert!(scoped.hides(dom.style_view(), host));
        assert!(!scoped.hides(dom.style_view(), child));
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
