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
                        break;
                    }
                    if attr("name").is_some_and(|value| value.eq_ignore_ascii_case("referrer"))
                        && let Some(next) = attr("content").and_then(ReferrerPolicy::parse_meta)
                    {
                        policy = Some(next);
                    }
                }
                continue;
            }
            let (source, destination, module) = match tag {
                "script" if closed.contains(&node) => {
                    let Some(kind @ (ScriptKind::Classic | ScriptKind::Module)) =
                        dom.script_kind(node)
                    else {
                        continue;
                    };
                    let Some(source) = dom.script_source(node) else {
                        continue;
                    };
                    (source, "script", kind == ScriptKind::Module)
                }
                "link" if dom.is_html_element(node) && attr("disabled").is_none() => {
                    let rel = |keyword: &str| {
                        attr("rel").is_some_and(|words| {
                            words
                                .split_ascii_whitespace()
                                .any(|word| word.eq_ignore_ascii_case(keyword))
                        })
                    };
                    let Some(source) = attr("href") else { continue };
                    if attr("media")
                        .is_some_and(|m| !m.is_empty() && !original.media_matches_for(document, m))
                    {
                        continue;
                    }
                    if rel("stylesheet")
                        && !rel("alternate")
                        && attr("type").is_none_or(|ty| ty.eq_ignore_ascii_case("text/css"))
                    {
                        (source, "style", false)
                    } else if rel("modulepreload")
                        && crate::js::modulepreload_destination(attr("as").unwrap_or_default())
                            == Some("script")
                    {
                        (source, "script", true)
                    } else {
                        continue;
                    }
                }
                _ => continue,
            };
            if source.trim().is_empty() {
                continue;
            }
            let Ok(url) =
                crate::form_encoding::encoding_parse_dom_url(source, Some(&base), encoding)
            else {
                continue;
            };
            if !matches!(url.scheme(), "http" | "https") {
                continue;
            }
            result.push(SpeculativeFetch {
                url,
                destination,
                module,
                credentials: crate::js::element_cors_credentials(attr("crossorigin"), module),
                policy: attr("referrerpolicy")
                    .and_then(ReferrerPolicy::parse_attribute)
                    .or(policy),
                integrity: attr("integrity").map(str::to_owned),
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
