//! HTML #speculative-html-parsing, WHATWG c4aab9ee4477. Resume at the
//! script end tag in Data, with a private copy of the tree builder's
//! insertion state. No mutation hooks, element reactions or scripts run.
//! Mock nodes and their identifiers never escape this module.

use super::*;
use crate::dom::ScriptKind;
use crate::referrer_policy::ReferrerPolicy;
use html5ever::tendril::StrTendril;
use rustc_hash::{FxHashMap, FxHashSet};
use url::Url;

const MAX_ANCESTORS: usize = 128;
const MAX_ELEMENTS: usize = 768;
const MAX_REQUESTS: usize = 24;
const MAX_INPUT: usize = 64 * 1024;

/// Request inputs only. A speculation cannot install a sheet or run a
/// script. The real element still goes through its regular loader.
#[derive(Debug)]
pub(crate) struct SpeculativeFetch {
    pub url: Url,
    pub destination: &'static str,
    pub initiator: &'static str,
    pub credentials: Option<crate::http::CredentialsMode>,
    pub policy: Option<ReferrerPolicy>,
    pub integrity: Option<String>,
    pub module: bool,
    pub render_blocking: bool,
}

// Only the tree builder's retained elements and their paths can be
// insertion targets. Copy those paths without copying a large preceding
// document or retaining the page arena while a network operation runs.
struct MockTree<'a> {
    source: &'a Dom,
    sink: &'a RefCell<Dom>,
    mapped: FxHashMap<NodeId, NodeId>,
    attributes: usize,
}

impl MockTree<'_> {
    fn copy(&mut self, id: NodeId) -> Option<NodeId> {
        if let Some(&mapped) = self.mapped.get(&id) {
            return Some(mapped);
        }
        let mut walk = Vec::new();
        let mut node = id;
        while !self.mapped.contains_key(&node) {
            if self.mapped.len() + walk.len() >= MAX_ANCESTORS {
                return None;
            }
            let data = self.source.nodes.get(node)?;
            if !matches!(
                data.data,
                NodeData::Element {
                    template_contents: None,
                    ..
                }
            ) || self.source.shadow_root(node).is_some()
            {
                return None;
            }
            walk.push(node);
            node = data.parent?;
        }
        let mut parent = self.mapped[&node];
        let mut sink = self.sink.borrow_mut();
        for old in walk.into_iter().rev() {
            let NodeData::Element { name, attrs, .. } = &self.source.node(old).data else {
                return None;
            };
            self.attributes += attrs.len();
            if self.attributes > MAX_ELEMENTS {
                return None;
            }
            let new = sink.new_node(NodeData::Element {
                name: name.clone(),
                attrs: attrs.clone(),
                template_contents: None,
            });
            sink.append_fresh(parent, new);
            self.mapped.insert(old, new);
            parent = new;
        }
        Some(parent)
    }
}

impl DocumentParser {
    /// Read at most one already buffered chunk. Do not consume input,
    /// wait for the network, or infer the end of an incomplete token.
    pub(crate) fn speculate(
        &self,
        input: &BufferQueue,
        page: &Url,
        budget: &Cell<usize>,
    ) -> Vec<SpeculativeFetch> {
        let Builder::Html(parser) = &self.0 else {
            return Vec::new();
        };
        let tree = &parser.sink.0;
        let Some(effects) = &tree.sink.live_effects else {
            return Vec::new();
        };
        if budget.get() == 0
            || effects.fragment.is_some()
            || tree.sink.filter.is_some()
            || !tree.sink.patches.borrow().is_empty()
        {
            return Vec::new();
        }
        let Some(tail) = input.pop_front() else {
            return Vec::new();
        };
        // A tendril clone shares bytes. Restore the queue before doing
        // any work that could fail or decline a speculative parse.
        input.push_front(tail.clone());
        let limit = budget.get().min(MAX_INPUT).min(tail.len());
        let prefix = &tail[..tail.floor_char_boundary(limit)];
        budget.set(budget.get() - prefix.len());
        if !prefix.as_bytes().contains(&b'<') {
            return Vec::new();
        }
        let end = prefix
            .match_indices('<')
            .nth(MAX_ELEMENTS)
            .map_or(prefix.len(), |(index, _)| index);
        let document = effects.document;
        let original = tree.sink.dom.borrow();
        // A policy can also govern redirects. Leave such requests to
        // the actual element's authorization steps, never a partial copy.
        if !original.content_policies(document).is_empty()
            || !original.scripting_enabled_for(document)
        {
            return Vec::new();
        }
        let mut base = original.resource_base_url(document, page);
        let mut fixed_base = original.first_base_with(document, "href").is_some();
        let encoding = original.document_encoding(document);
        let (width, height) = original.viewport_px();
        let viewport = crate::layout2::Viewport::new(width, height);
        let density = original.device_pixel_ratio();
        let arena = Rc::new(RefCell::new(Dom::new()));
        let root = arena.borrow().document();
        let sink = Sink {
            current_line: Default::default(),
            patches: Default::default(),
            integration_points: Default::default(),
            dom: arena.clone(),
            allow_declarative_shadow_roots: tree.sink.allow_declarative_shadow_roots,
            filter: None,
            live_effects: None,
        };
        let fork = {
            let mut copy = MockTree {
                source: &original,
                sink: &arena,
                mapped: FxHashMap::default(),
                attributes: 0,
            };
            copy.mapped.insert(document, root);
            let Some(fork) = tree.fork_for_speculation(sink, |&id| copy.copy(id)) else {
                return Vec::new();
            };
            for &id in tree.sink.integration_points.borrow().iter() {
                if let Some(&new) = copy.mapped.get(&id) {
                    fork.sink.integration_points.borrow_mut().insert(new);
                }
            }
            fork
        };
        let start = arena.borrow().nodes.next_identity();
        let stream = BufferQueue::default();
        stream.push_back(StrTendril::from(&prefix[..end]));
        let tokenizer = Tokenizer::new(BoundaryTree(fork), html_parse_opts().tokenizer);
        let mut closed = FxHashSet::default();
        loop {
            match tokenizer.feed(&stream) {
                TokenizerResult::Done => break,
                TokenizerResult::Script(Boundary::Script(id)) => {
                    closed.insert(id);
                }
                _ => {}
            }
        }
        let dom = arena.borrow();
        let mut policy = None;
        let mut images_only = false;
        let mut viewport_pending = false;
        let mut result = Vec::new();
        // Allocation order is token order in this local uncollected
        // arena. Tree order can differ because of table foster parenting.
        for node in dom.live_ids().filter(|&id| id >= start) {
            let Some(tag) = dom.tag_name(node) else {
                continue;
            };
            if dom.owner_document(node) != Some(root) || !dom.is_connected(node) {
                continue;
            }
            let attr = |a| dom.get_attribute_ns(node, None, a);
            if matches!(tag, "base" | "meta")
                && dom.is_html_element(node)
                && dom.tree_scope(node) == root
            {
                if tag == "base"
                    && !fixed_base
                    && let Some(value) = attr("href")
                {
                    fixed_base = true;
                    if images_only {
                        break;
                    }
                    if let Ok(url) =
                        crate::form_encoding::encoding_parse_dom_url(value, Some(&base), encoding)
                        && !matches!(url.scheme(), "javascript" | "data")
                    {
                        base = url;
                    }
                }
                if tag == "meta" {
                    if attr("http-equiv")
                        .is_some_and(|value| value.eq_ignore_ascii_case("content-security-policy"))
                    {
                        // A prospective policy belongs to the mock tree,
                        // never the actual Document. Speculate only where
                        // every possible HTTP(S) image hop is authorized.
                        if let Some(csp) =
                            attr("content").and_then(crate::http::embedding::ContentPolicy::meta)
                        {
                            if csp.directive_tokens("upgrade-insecure-requests").is_some()
                                || csp
                                    .directive_tokens("img-src")
                                    .or_else(|| csp.directive_tokens("default-src"))
                                    .is_none_or(|mut list| !list.any(|source| source == "*"))
                            {
                                break;
                            }
                            images_only = true;
                        }
                    }
                    if attr("name").is_some_and(|value| value.eq_ignore_ascii_case("viewport"))
                        && attr("content").is_some_and(|s| !s.is_empty())
                    {
                        viewport_pending = true;
                    }
                    if attr("name").is_some_and(|value| value.eq_ignore_ascii_case("referrer"))
                        && let Some(next) = attr("content").and_then(ReferrerPolicy::parse_meta)
                    {
                        policy = Some(next);
                    }
                }
                continue;
            }
            // A pending viewport change can affect link media and
            // responsive source selection. Wait for the real environment.
            if viewport_pending
                && ((tag == "link" && (attr("media").is_some() || attr("imagesrcset").is_some()))
                    || (tag == "img"
                        && (attr("srcset").is_some()
                            || dom
                                .node(node)
                                .parent
                                .is_some_and(|p| dom.tag_name(p) == Some("picture")))))
            {
                continue;
            }
            let resolve = |source: &str| {
                if source.trim().is_empty() {
                    return None;
                }
                crate::form_encoding::encoding_parse_dom_url(source, Some(&base), encoding).ok()
            };
            let image = || {
                crate::responsive_image::select_at_base(
                    &dom, node, &base, encoding, viewport, density,
                )
                .and_then(|selected| Url::parse(&selected.source).ok())
            };
            let lazy =
                || attr("loading").is_some_and(|loading| loading.eq_ignore_ascii_case("lazy"));
            let html = dom.is_html_element(node);
            let (url, destination, initiator, module) = match tag {
                "script" if closed.contains(&node) => {
                    let Some(kind @ (ScriptKind::Classic | ScriptKind::Module)) =
                        dom.script_kind(node)
                    else {
                        continue;
                    };
                    (
                        dom.script_source(node).and_then(resolve),
                        "script",
                        "script",
                        kind == ScriptKind::Module,
                    )
                }
                "link" if html => {
                    let rel = |keyword: &str| {
                        attr("rel").is_some_and(|words| {
                            words
                                .split_ascii_whitespace()
                                .any(|word| word.eq_ignore_ascii_case(keyword))
                        })
                    };
                    if attr("media").is_some_and(|m| {
                        !m.trim().is_empty() && !original.media_matches_for(document, m)
                    }) {
                        continue;
                    }
                    let href = || attr("href").and_then(resolve);
                    if rel("stylesheet")
                        && !rel("alternate")
                        && attr("disabled").is_none()
                        && attr("type")
                            .is_none_or(|ty| ty.is_empty() || ty.eq_ignore_ascii_case("text/css"))
                    {
                        (href(), "style", "css", false)
                    } else if rel("modulepreload")
                        && crate::js::modulepreload_destination(attr("as").unwrap_or_default())
                            == Some("script")
                    {
                        (href(), "script", "link", true)
                    } else if rel("preload")
                        && !rel("stylesheet")
                        && let Some(destination) =
                            attr("as").and_then(crate::js::preload_destination)
                        && crate::js::preload_type_matches(attr("type").unwrap_or(""), destination)
                    {
                        let url = if destination == "image" {
                            image()
                        } else {
                            href()
                        };
                        (url, destination, "link", false)
                    } else {
                        continue;
                    }
                }
                "img" if html && !lazy() => {
                    // A picture already open at the script boundary can
                    // have earlier sources outside our copied ancestor path.
                    if dom.node(node).parent.is_some_and(|parent| {
                        parent < start && dom.tag_name(parent) == Some("picture")
                    }) {
                        continue;
                    }
                    (image(), "image", "img", false)
                }
                "video" if html && !lazy() => {
                    (attr("poster").and_then(resolve), "image", "video", false)
                }
                // SVG 2 #ImageElement, #processingURL-fetch. An empty
                // unqualified href still takes precedence over xlink:href.
                "image" if dom.namespace_uri(node) == Some(super::super::SVG_NAMESPACE) => {
                    let href = attr("href").or_else(|| {
                        dom.get_attribute_ns(node, Some("http://www.w3.org/1999/xlink"), "href")
                    });
                    (
                        href.filter(|h| !h.trim_start().starts_with('#'))
                            .and_then(resolve),
                        "image",
                        "image",
                        false,
                    )
                }
                _ => continue,
            };
            if images_only && destination != "image" {
                continue;
            }
            let Some(url) = url else { continue };
            if !matches!(url.scheme(), "http" | "https") {
                continue;
            }
            result.push(SpeculativeFetch {
                url,
                destination,
                module,
                initiator,
                // HTML #poster-frame always uses no-CORS with the document policy.
                credentials: if initiator == "video" {
                    None
                } else {
                    crate::js::element_cors_credentials(attr("crossorigin"), module)
                },
                policy: if initiator == "video" {
                    policy
                } else {
                    attr("referrerpolicy")
                        .and_then(ReferrerPolicy::parse_attribute)
                        .or(policy)
                },
                integrity: if matches!(tag, "link" | "script") {
                    attr("integrity").map(str::to_owned)
                } else {
                    None
                },
                render_blocking: crate::js::resource_render_blocking(&dom, node, true, usize::MAX),
            });
            if result.len() >= MAX_REQUESTS {
                break;
            }
        }
        result
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn pause(source: &str) -> (Rc<RefCell<Dom>>, DocumentParser, BufferQueue, Url) {
        let page = Url::parse("https://example.test/d/doc").unwrap();
        let mut dom = Dom::new();
        let doc = dom.document();
        dom.update_document_url(doc, page.clone());
        let arena = Rc::new(RefCell::new(dom));
        let parser = DocumentParser::new(arena.clone());
        let input = BufferQueue::default();
        input.push_back(StrTendril::from(source));
        loop {
            match parser.step(&input) {
                Boundary::Effects => {
                    let _ = parser.take_effects();
                }
                Boundary::Script(_) => break,
                _ => panic!("script must suspend the parser"),
            }
        }
        (arena, parser, input, page)
    }

    #[test]
    fn speculative_builder_retains_tree_state_and_cannot_consume_live_input() {
        let (dom, parser, input, page) = pause(
            r#"<!doctype html><script src=one></script><base href="/assets/"><meta name=referrer content=no-referrer><template><script src=inert></script></template><script type="text/plain" src=plain></script><link href="a.css" rel="stylesheet"><script type=module src="module?x=&Gbreve;"></script><script src="two" nomodule></script><p id=last>"#,
        );
        let old = dom.borrow().node_count();
        let budget = Cell::new(1024);
        let requests = parser.speculate(&input, &page, &budget);
        assert_eq!(requests.len(), 2, "{requests:?}");
        assert_eq!(
            requests[0].url.as_str(),
            "https://example.test/assets/a.css"
        );
        assert_eq!(requests[0].destination, "style");
        assert!(requests[1].module);
        assert_eq!(
            requests[1].url.as_str(),
            "https://example.test/assets/module?x=%C4%9E"
        );
        assert_eq!(
            requests[1].policy,
            ReferrerPolicy::parse_meta("no-referrer")
        );
        assert!(requests[1].credentials.is_some());
        assert_eq!(dom.borrow().node_count(), old);
        assert!(dom.borrow().get_by_id("last").is_none());
        assert!(budget.get() < 1024 && !input.is_empty());
        while !matches!(parser.step(&input), Boundary::InputNeeded) {
            let _ = parser.take_effects();
        }
        assert!(dom.borrow().get_by_id("last").is_some());
    }

    #[test]
    fn speculative_builder_selects_eager_images_and_link_sources_in_token_order() {
        let (dom, parser, input, page) = pause(
            r##"<script src=one></script><img src=first>
                <base href="/images/"><picture><source srcset="bad" type="image/other">
                <source media="(min-width: 600px)" srcset="small 1x, good 2x"><br>
                <img src=wrong crossorigin=anonymous></picture>
                <link rel=preload as=IMAGE imagesrcset="tiny 320w, wide 800w" imagesizes=400px>
                <svg><image href="drawing" xlink:href="ignored"/><image href="#local"/></svg>
                <video crossorigin poster=poster></video>
                <img loading=LAZY src=lazy><video loading=lazy poster=late></video>
                <link rel=preload as=font crossorigin href=font>
                <link rel=preload as=script type="text/css" href=wrong>
                <link rel=preload as=style media="(min-width: 1400px)" href=big>
                <link rel=preload as=unsupported href=no>"##,
        );
        dom.borrow_mut().set_viewport_px(800., 600.);
        dom.borrow_mut().set_device_pixel_ratio(2.);
        let jobs = parser.speculate(&input, &page, &Cell::new(4096));
        let seen = jobs
            .iter()
            .map(|job| {
                (
                    job.url.path(),
                    job.destination,
                    job.initiator,
                    job.credentials.is_some(),
                )
            })
            .collect::<Vec<_>>();
        assert_eq!(
            seen,
            [
                ("/d/first", "image", "img", false),
                ("/images/good", "image", "img", true),
                ("/images/wide", "image", "link", false),
                ("/images/drawing", "image", "image", false),
                ("/images/poster", "image", "video", false),
                ("/images/font", "font", "link", true),
            ]
        );
    }

    #[test]
    fn speculative_builder_does_not_guess_with_an_incomplete_picture_source_set() {
        let (_, parser, input, page) = pause(
            r#"<picture><source srcset="before"><script src=one></script><img src=wrong></picture><img src=ok>"#,
        );
        let jobs = parser.speculate(&input, &page, &Cell::new(1024));
        assert_eq!(jobs.len(), 1);
        assert_eq!(jobs[0].url.path(), "/d/ok");
    }

    #[test]
    fn speculative_builder_respects_prospective_policy_and_viewport_without_mutating_them() {
        let (dom, parser, input, page) = pause(
            r#"<script src=one></script><meta name=viewport content="width=400">
                <link rel=stylesheet href=conditional media="(min-width: 500px)">
                <meta http-equiv="content-security-policy" content="default-src 'none'; img-src *">
                <script src=no></script><img srcset="uncertain 500w"><img src=yes>
                <meta http-equiv="content-security-policy" content="img-src 'none'"><img src=no>"#,
        );
        dom.borrow_mut().set_viewport_px(900., 600.);
        let jobs = parser.speculate(&input, &page, &Cell::new(1024));
        assert_eq!(jobs.len(), 1, "{jobs:?}");
        assert_eq!(jobs[0].url.path(), "/d/yes");
        assert!(
            dom.borrow()
                .content_policies(dom.borrow().document())
                .is_empty()
        );
    }

    #[test]
    fn speculative_builder_uses_foreign_content_and_obeys_security_and_input_boundaries() {
        let (_, parser, input, page) = pause(
            r#"<script src=one></script><math><script src=ignored></script></math><script src=first></script><meta http-equiv="content-security-policy" content="script-src 'none'"><script src=blocked></script>"#,
        );
        let requests = parser.speculate(&input, &page, &Cell::new(1024));
        assert_eq!(requests.len(), 1, "{requests:?}");
        assert_eq!(requests[0].url.path(), "/d/first");
        let (_, parser, input, page) = pause(
            r#"<script src=one></script><link rel=stylesheet href=inactive disabled><link href=other rel=stylesheet type="text/plain"><script src=unfinished>"#,
        );
        assert!(parser.speculate(&input, &page, &Cell::new(1024)).is_empty());
        assert!(parser.speculate(&input, &page, &Cell::new(0)).is_empty());
    }
}
