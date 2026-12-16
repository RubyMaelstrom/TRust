//! HTML #association-of-controls-and-forms, #create-an-element-for-the-token
//! and #reset-the-form-owner (whatwg/html c4aab9ee4477). Normal owners are
//! derived directly. Only the parser's non-ancestor relationships need an
//! additional edge, including legacy images for named access. Membership in
//! this table is the parser inserted flag. It survives removal and reinsertion
//! of a common ancestor. An explicit form attribute or a split tree ends it.
//! DOM, form submission, and selectors share the same lookup.

use super::{Dom, NodeId, StyleView};

/// HTML #category-listed, #category-submit and #category-reset.
#[derive(Clone, Copy, PartialEq, Eq)]
pub(crate) enum FormMembers {
    Listed,
    Named,
    Submittable,
    Resettable,
}

impl Dom {
    pub(crate) fn form_named_items(&self, form: NodeId) -> Vec<NodeId> {
        self.form_members(form, FormMembers::Named)
    }

    /// The named, listed, reset and submit algorithms share a tree-order
    /// walk. Only the fieldset collection ignores owners. A pre-customized
    /// control is not listed until its constructor has finished successfully.
    pub(crate) fn form_members(&self, container: NodeId, kind: FormMembers) -> Vec<NodeId> {
        let fieldset = self.tag_name(container) == Some("fieldset");
        let scope = if fieldset {
            container
        } else {
            self.tree_scope(container)
        };
        let view = self.style_view();
        let mut descendants = self.descendants(scope);
        std::iter::from_fn(|| {
            descendants.next_skipping_children(|node| {
                matches!(self.nodes[node].data, super::NodeData::Document)
            })
        })
        .filter(|&node| {
            let Some(tag) = self.tag_name(node) else {
                return false;
            };
            let matches = match tag {
                "button" => kind != FormMembers::Resettable,
                "input" => {
                    fieldset
                        || matches!(kind, FormMembers::Resettable | FormMembers::Submittable)
                        || !self
                            .attr(node, "type")
                            .is_some_and(|v| v.eq_ignore_ascii_case("image"))
                }
                "select" | "textarea" => true,
                "output" => kind != FormMembers::Submittable,
                "object" | "fieldset" => matches!(kind, FormMembers::Listed | FormMembers::Named),
                "img" => kind == FormMembers::Named,
                _ => self.ce_registries.form_controls.contains(&node),
            };
            matches
                && self.is_html_element(node)
                && (fieldset || view.form_owner(node) == Some(container))
        })
        .collect()
    }

    /// HTML #reset-the-form-owners-with-a-form-attribute. Only a connected
    /// tree with a matching explicit control needs a tree-order traversal.
    pub(crate) fn form_dependents(&self, target: NodeId, changed: Option<NodeId>) -> Vec<NodeId> {
        let controls = &self.ce_registries.form_controls;
        if controls.is_empty() || !self.is_dom_connected(target) {
            return Vec::new();
        }
        let scope = self.tree_scope(target);
        let mut matches = controls.iter().copied().filter(|&node| {
            self.get_attribute_ns(node, None, "form")
                .is_some_and(|name| {
                    !name.is_empty() && changed.is_none_or(|id| self.attr(id, "id") == Some(name))
                })
                && self.tree_scope(node) == scope
        });
        let Some(first) = matches.next() else {
            return Vec::new();
        };
        if matches.next().is_none() {
            return vec![first];
        }
        let mut result = Vec::new();
        self.style_view().visit_tree_descendants(scope, |node| {
            if controls.contains(&node)
                && self
                    .get_attribute_ns(node, None, "form")
                    .is_some_and(|name| {
                        !name.is_empty()
                            && changed.is_none_or(|id| self.attr(id, "id") == Some(name))
                    })
            {
                result.push(node);
            }
            true
        });
        result
    }

    /// DOM pre-insert performs removal followed by insertion. The native
    /// mutation is atomic, but a custom control observes both transitions.
    /// Read its intermediate state under the detached light-tree root.
    pub(crate) fn detached_custom_control(
        &self,
        id: NodeId,
        root: NodeId,
    ) -> (Option<NodeId>, bool) {
        let view = self.style_view();
        // A containing shadow tree remains a separate tree even when
        // its host is temporarily disconnected.
        let root = if view.is_inclusive_ancestor(root, id) {
            root
        } else {
            view.tree_scope(id)
        };
        let mut owner = None;
        let mut cur = id;
        while cur != root {
            let Some(parent) = self.nodes[cur].parent else {
                break;
            };
            if self.tag_name(parent) == Some("form") && self.is_html_element(parent) {
                owner = Some(parent);
                break;
            }
            cur = parent;
        }
        (
            owner,
            self.get_attribute_ns(id, None, "disabled").is_some()
                || view.disabled_below(id, Some(root)),
        )
    }

    pub(crate) fn form_owner(&self, id: NodeId) -> Option<NodeId> {
        self.style_view().form_owner(id)
    }

    pub(super) fn inclusive_form_ancestor(&self, start: NodeId) -> Option<NodeId> {
        let mut node = start;
        loop {
            if self.tag_name(node) == Some("form") && self.is_html_element(node) {
                return Some(node);
            }
            if matches!(self.nodes[node].data, super::NodeData::Document) {
                return None;
            }
            node = self.nodes[node].parent?;
        }
    }

    pub(super) fn associate_parser_control(&mut self, id: NodeId, form: NodeId, parent: NodeId) {
        // Attribute filtering and customized built-in construction precede
        // this step. Look at the element, not the input token.
        if (self.tag_name(id) != Some("img") && self.get_attribute_ns(id, None, "form").is_some())
            || self.inclusive_form_ancestor(parent) == Some(form)
            || self.tree_scope(parent) != self.tree_scope(form)
        {
            return;
        }
        self.parser_form_owners.insert(id, form);
    }

    pub(super) fn reset_separated_forms(&mut self, root: NodeId) {
        if self.parser_form_owners.is_empty() {
            return;
        }
        // Common case: a single control moved. No directory-wide scan, even
        // on a page with many table-associated controls.
        if self.nodes[root].first_child.is_none() && self.tag_name(root) != Some("form") {
            if let Some(&form) = self.parser_form_owners.get(&root)
                && self.tree_scope(root) != self.tree_scope(form)
            {
                self.parser_form_owners.remove(&root);
            }
            return;
        }
        // A removed form may have left its controls behind, just as a
        // removed control may have left its form. Compare the live roots
        // after unlinking. The two endpoints then remain in the same tree,
        // which also means either endpoint keeps the other alive in GC.
        let mut owners = std::mem::take(&mut self.parser_form_owners);
        owners.retain(|&control, form| self.tree_scope(control) == self.tree_scope(*form));
        self.parser_form_owners = owners;
    }

    pub(super) fn reset_form_attribute(&mut self, id: NodeId) {
        if !self.parser_form_owners.is_empty() && self.tag_name(id) != Some("img") {
            self.parser_form_owners.remove(&id);
        }
    }
}

impl<'a> StyleView<'a> {
    fn content_attribute(&self, node: NodeId, local: &str) -> Option<&'a str> {
        self.nodes
            .attrs_in_no_namespace(node)
            .find_map(|(name, value)| (name == local).then_some(value))
    }

    pub(super) fn form_owner(&self, id: NodeId) -> Option<NodeId> {
        if !self.state.parser_form_owners.is_empty()
            && let Some(&form) = self.state.parser_form_owners.get(&id)
        {
            return Some(form);
        }
        let is_form = |node| self.tag_name(node) == Some("form") && self.is_html_element(node);
        if self.tag_name(id) != Some("img")
            && let Some(name) = self.content_attribute(id, "form")
            && self.is_connected(id)
        {
            if name.is_empty() {
                return None;
            }
            let scope = self.tree_scope(id);
            return self
                .descendants(scope)
                .find(|&node| {
                    self.content_attribute(node, "id") == Some(name)
                        && self.tree_scope(node) == scope
                })
                .filter(|&node| is_form(node));
        }
        let mut parent = self.nodes.parent_of(id);
        while let Some(node) = parent {
            // A child document is a root even though the presentation arena
            // records its frame as its parent.
            if self.nodes.is_document(node) {
                break;
            }
            if is_form(node) {
                return Some(node);
            }
            parent = self.nodes.parent_of(node);
        }
        None
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn with_id(dom: &Dom, name: &str) -> NodeId {
        dom.descendants(dom.document())
            .find(|&id| dom.attr(id, "id") == Some(name))
            .unwrap()
    }

    #[test]
    fn parser_form_owner_radio_group_and_foster_parenting() {
        // The input before the table was inserted later than the form.
        // The controls have no explicit reference to the form.
        let mut dom = Dom::parse_document(
            "<table><form id=f><input id=a type=radio name=x required>\
             <tr><td><input id=b type=radio name=x checked></td></tr></table><div id=box></div>",
        );
        let (f, a, b, target) = (
            with_id(&dom, "f"),
            with_id(&dom, "a"),
            with_id(&dom, "b"),
            with_id(&dom, "box"),
        );
        assert_eq!(dom.form_owner(a), Some(f));
        assert_eq!(dom.form_owner(b), Some(f));
        assert_eq!(dom.form_named_items(f), vec![a, b]);
        assert!(dom.style_view().validity(a).valid());
        dom.move_before(b, target, None).unwrap();
        assert_eq!(dom.form_owner(b), Some(f));
        dom.append(target, b);
        assert_eq!(dom.form_owner(b), None);
        assert!(!dom.style_view().validity(a).valid());
    }

    #[test]
    fn parser_form_owner_fragment_context_includes_templates_but_stops_at_content_root() {
        let mut dom = Dom::parse_document("<form><template id=t></template></form>");
        let template = with_id(&dom, "t");
        let nodes = dom.parse_fragment_in(
            Some(template),
            "<form><input></form><table><form></form></table>",
        );
        assert_eq!(dom.tag_name(nodes[0]), Some("form"));
        assert_eq!(dom.tag_name(nodes[1]), Some("table"));
        assert!(
            dom.descendants(nodes[1])
                .any(|n| dom.tag_name(n) == Some("form"))
        );
        let div = dom.create_element("div");
        dom.append(nodes[0], div);
        let nested = dom.parse_fragment_in(Some(div), "<form><input></form>");
        assert_eq!(nested.len(), 1);
        assert_eq!(dom.tag_name(nested[0]), Some("input"));
        assert_eq!(dom.form_owner(nested[0]), None);
    }
}
