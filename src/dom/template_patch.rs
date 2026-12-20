//! HTML #prepare-content-patching, #find-markers, #parsing-main-inhead.
//! Patches belong to a particular parser's stack. They never change the
//! template's contents property or apply to a later DOM insertion.
use super::*;

pub(super) struct Patch {
    template: NodeId,
    contents: NodeId,
    namespace: Namespace,
    target: NodeId,
    start: NodeId,
    end: Option<NodeId>,
}

impl Patch {
    pub(super) fn trace(&self, trace: &mut dyn FnMut(NodeId)) {
        trace(self.template);
        trace(self.contents);
        trace(self.target);
        trace(self.start);
        if let Some(id) = self.end {
            trace(id);
        }
    }
}

impl Dom {
    fn markers(&self, scope: NodeId, name: &str) -> Option<(NodeId, Option<NodeId>)> {
        let mut nodes = self.descendants(scope);
        // A child navigable's Document is a layout edge, not a descendant.
        while let Some(start) =
            nodes.next_skipping_children(|id| matches!(self.nodes[id].data, NodeData::Document))
        {
            let NodeData::ProcessingInstruction { target, data } = &self.nodes[start].data else {
                continue;
            };
            if !matches!(target.as_str(), "marker" | "start")
                || !processing_instruction::attributes(data)
                    .iter()
                    .any(|(key, value)| *key == "name" && value == name)
            {
                continue;
            }
            if target == "marker" {
                return Some((start, Some(start)));
            }
            let mut depth = 0usize;
            let mut next = self.nodes[start].next_sibling;
            while let Some(id) = next {
                if let NodeData::ProcessingInstruction { target, .. } = &self.nodes[id].data {
                    match target.as_str() {
                        "start" => depth += 1,
                        "end" if depth == 0 => return Some((start, Some(id))),
                        "end" => depth -= 1,
                        _ => {}
                    }
                }
                next = self.nodes[id].next_sibling;
            }
            return Some((start, None));
        }
        None
    }
}

impl<A: std::borrow::Borrow<RefCell<Dom>>> Sink<A> {
    pub(super) fn template_content_namespace(&self, template: &NodeId) -> Namespace {
        self.patches
            .borrow()
            .iter()
            .rev()
            .find(|patch| patch.template == *template)
            .map_or(ns!(html), |patch| patch.namespace.clone())
    }

    /// HTML #prepare-content-patching and #resolve-a-parser-context-namespace.
    /// The insertion target keeps this namespace even if the scope moves
    /// before the parser receives the rest of the template.
    fn patch_namespace(&self, dom: &Dom, target: NodeId) -> Option<Namespace> {
        let context = if matches!(dom.nodes[target].data, NodeData::Fragment) {
            dom.fragment_host(target)
                .or_else(|| {
                    self.fragment().map(|fragment| {
                        dom.fragment_host(fragment.target)
                            .unwrap_or(fragment.target)
                    })
                })
                .unwrap_or(target)
        } else {
            target
        };
        let NodeData::Element { name, .. } = &dom.nodes[context].data else {
            return Some(ns!(html));
        };
        let local = name.local.as_ref();
        if name.ns == ns!(mathml) {
            if matches!(
                local,
                "annotation-xml" | "mi" | "mo" | "mn" | "ms" | "mtext"
            ) {
                return None;
            }
            return Some(ns!(mathml));
        }
        if name.ns == ns!(svg) && !matches!(local, "desc" | "title" | "foreignObject") {
            return Some(ns!(svg));
        }
        if name.ns == ns!(html) && local == "template" {
            return Some(self.template_content_namespace(&context));
        }
        Some(ns!(html))
    }

    pub(super) fn patch_location(
        &self,
        dom: &Dom,
        contents: NodeId,
    ) -> Option<(NodeId, Option<NodeId>)> {
        let patches = self.patches.borrow();
        let patch = patches.iter().rev().find(|p| p.contents == contents)?;
        // A moved end marker no longer supplies a reference child.
        Some((
            patch.target,
            patch
                .end
                .filter(|&end| dom.nodes[end].parent == Some(patch.target)),
        ))
    }

    fn remove_for_patch(&self, dom: &mut Dom, nodes: Vec<NodeId>, scope: Option<NodeId>) {
        if nodes.is_empty() {
            return;
        }
        if let Some(effects) = &self.live_effects {
            self.flush_pending_text_record();
            // HTML #prepare-content-patching steps 19–25. Take the
            // snapshot before a removal can move the scope. A fragment
            // parser owns its own private inert document.
            let documents = scope.and_then(|node| {
                let parser = self.fragment().map_or(effects.document, |f| f.temp);
                Some((dom.owner_document(node)?, parser))
            });
            effects
                .items
                .borrow_mut()
                .push(html_parser::Effect::PatchRemove(nodes, documents));
        } else {
            for id in nodes {
                dom.parser_detach(id);
            }
        }
    }

    pub(super) fn prepare_patch(&self, dom: &mut Dom, template: NodeId, mut scope: NodeId) -> bool {
        if !dom.is_html_element(template) || dom.tag_name(template) != Some("template") {
            return false;
        }
        let Some(name) = dom
            .get_attribute_ns(template, None, "for")
            .filter(|s| !s.is_empty())
        else {
            return false;
        };
        if dom
            .get_attribute_ns(template, None, "shadowrootmode")
            .is_some_and(|s| s.eq_ignore_ascii_case("open") || s.eq_ignore_ascii_case("closed"))
        {
            return false;
        }
        // A body on the parser's stack can patch the head. A fragment
        // redirected into an existing body cannot escape its target.
        if dom.tag_name(scope) == Some("body")
            && dom.is_html_element(scope)
            && !self.fragment().is_some_and(|f| f.target == scope)
            && let Some(html) = dom.nodes[scope].parent
            && dom.tag_name(html) == Some("html")
            && dom.nodes[html].parent == dom.owner_document(scope)
        {
            scope = html;
        }
        let Some((start, end)) = dom.markers(scope, name) else {
            return false;
        };
        let target = dom.nodes[start].parent.expect("marker in scope");
        let Some(namespace) = self.patch_namespace(dom, target) else {
            return false;
        };
        let contents = dom.content_target(template);
        self.patches.borrow_mut().push(template_patch::Patch {
            template,
            contents,
            namespace,
            target,
            start,
            end,
        });
        if Some(start) != end {
            let mut retired = Vec::new();
            let mut current = dom.nodes[start].next_sibling;
            while let Some(id) = current {
                if Some(id) == end {
                    break;
                }
                retired.push(id);
                current = dom.nodes[id].next_sibling;
            }
            self.remove_for_patch(dom, retired, Some(scope));
        }
        self.queue_template_upgrade(dom, template, scope);
        true
    }

    pub(super) fn finish_patch(&self, template: &NodeId) {
        if self.fragment().is_some_and(|f| f.invalid.get()) {
            return;
        }
        let mut patches = self.patches.borrow_mut();
        let Some(i) = patches.iter().rposition(|p| p.template == *template) else {
            return;
        };
        let patch = patches.remove(i);
        let mut nodes = vec![patch.start];
        if let Some(end) = patch.end
            && end != patch.start
        {
            nodes.push(end);
        }
        self.remove_for_patch(&mut self.arena().borrow_mut(), nodes, None);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn template_for_parses_foreign_content_at_the_marker_and_restores_the_html_mode() {
        let dom = Dom::parse_document(
            r##"<!doctype html><body>
            <svg><g id="g"><?start name="graph">old<?end></g><desc><?marker name="d"></desc></svg>
            <math><mrow><?marker name="eq"></mrow></math>
            <template for="graph"><![CDATA[a<b]]><lineargradient id="fill" viewbox="1 2 3 4"/>
              <g id="nest"><div id="breakout"><circle id="circle" xlink:href="#fill"/></div></g>
              <foreignobject id="host"><p id="html">inner</p></foreignobject></template>
            <template for="d"><b id="desc">description</b></template>
            <template for="eq"><mi id="name">x</mi><mfrac id="frac"><mn>2</mn></mfrac></template>
            <div id="end">tail</div>"##,
        );
        let find = |name: &str| {
            dom.descendants(dom.document())
                .find(|&id| dom.attr(id, "id") == Some(name))
        };
        let id = |name: &str| find(name).unwrap_or_else(|| panic!("missing {name}"));
        for name in ["fill", "circle", "nest", "host"] {
            assert_eq!(dom.namespace_uri(id(name)), Some(SVG_NAMESPACE), "{name}");
        }
        assert_eq!(dom.tag_name(id("fill")), Some("linearGradient"));
        assert_eq!(
            dom.get_attribute_ns(id("fill"), None, "viewBox"),
            Some("1 2 3 4")
        );
        assert_eq!(
            dom.get_attribute_ns(id("circle"), Some("http://www.w3.org/1999/xlink"), "href"),
            Some("#fill")
        );
        assert_eq!(dom.nodes[id("circle")].parent, Some(id("nest")));
        assert!(find("breakout").is_none());
        assert!(dom.text_content(id("g")).starts_with("a<b"));
        assert!(!dom.text_content(id("g")).contains("old"));
        assert!(
            !dom.descendants(id("g"))
                .any(|i| matches!(dom.nodes[i].data, NodeData::ProcessingInstruction { .. }))
        );
        for name in ["name", "frac"] {
            assert_eq!(
                dom.namespace_uri(id(name)),
                Some("http://www.w3.org/1998/Math/MathML"),
                "{name}"
            );
        }
        for name in ["html", "desc", "end"] {
            assert_eq!(dom.namespace_uri(id(name)), Some(HTML_NAMESPACE), "{name}");
        }
        assert_eq!(
            dom.tag_name(dom.nodes[id("end")].parent.unwrap()),
            Some("body")
        );
    }

    #[test]
    fn template_for_refuses_mathml_text_and_annotation_targets_without_touching_the_marker() {
        for tag in ["mi", "mo", "mn", "ms", "mtext", "annotation-xml"] {
            let dom = Dom::parse_document(&format!(
                r#"<!doctype html><body><math><{tag}><?marker name="x"></{tag}></math><template for=x><i>data</i></template>"#
            ));
            assert!(
                dom.descendants(dom.document())
                    .any(|i| dom.tag_name(i) == Some("template")),
                "{tag}"
            );
            assert!(
                dom.descendants(dom.document())
                    .any(|i| matches!(dom.nodes[i].data, NodeData::ProcessingInstruction { .. })),
                "{tag}"
            );
            assert!(
                !dom.descendants(dom.document())
                    .any(|i| dom.tag_name(i) == Some("i")),
                "{tag}"
            );
        }
    }

    #[test]
    fn template_for_closes_open_svg_children_at_template_end_and_ignores_unrelated_end_tags() {
        let dom = Dom::parse_document(
            r#"<!doctype html><body><svg><?marker name="x"></svg><template for=x></div><g><path></template><p>after</p>"#,
        );
        let p = dom
            .descendants(dom.document())
            .find(|&i| dom.tag_name(i) == Some("p"))
            .unwrap();
        assert_eq!(dom.tag_name(dom.nodes[p].parent.unwrap()), Some("body"));
        assert!(
            !dom.descendants(dom.document())
                .any(|i| matches!(dom.nodes[i].data, NodeData::ProcessingInstruction { .. }))
        );
    }

    #[test]
    fn template_for_matches_exact_names_balances_nested_ranges_and_respects_inert_scopes() {
        for (markup, want) in [
            (
                r#"a<?start name='x'>old<?start><?end>still old<?end>b<template for=x>new</template>"#,
                "anewb",
            ),
            (
                r#"a<?marker name='a&amp;b'>b<template for='a&amp;b'>new</template>"#,
                "anewb",
            ),
            (
                r#"a<?start name="x">old<template for=x>new</template>"#,
                "anew",
            ),
            (
                r#"a<?marker name='x'>b<template for=X>new</template>"#,
                "ab",
            ),
            (
                r#"a<?marker name='x' name='x'>b<template for=x>new</template>"#,
                "ab",
            ),
            (
                r#"a<?marker name='x'>b<template><template for=x>new</template></template>"#,
                "ab",
            ),
            (
                r#"a<?marker name='x'>b<template for=x><?marker name="y"><template for=y>new</template></template>"#,
                "anewb",
            ),
        ] {
            let dom = Dom::parse_document(&format!("<!doctype html><body><div>{markup}</div>"));
            let div = dom
                .descendants(dom.document())
                .find(|&id| dom.tag_name(id) == Some("div"))
                .unwrap();
            assert_eq!(dom.text_content(div), want, "{markup}");
        }
    }
}
