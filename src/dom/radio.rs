//! HTML #radio-button-group and #reset-the-form-owner (WHATWG HTML
//! c4aab9ee). Index only the checked members. A parser default that was
//! unchecked by a later button stays unchecked when that button leaves.
//! The checked attribute stays intact.

use super::*;

#[derive(Clone, Debug, Hash, PartialEq, Eq)]
struct Group {
    tree: NodeId,
    form: Option<NodeId>,
    name: Arc<str>,
}

#[derive(Default)]
pub(super) struct State {
    checked: FxHashMap<Group, NodeId>,
    membership: FxHashMap<NodeId, Group>,
}

impl State {
    pub(super) fn is_empty(&self) -> bool {
        self.membership.is_empty()
    }

    pub(super) fn remove(&mut self, id: NodeId) {
        if let Some(old) = self.membership.remove(&id)
            && self.checked.get(&old) == Some(&id)
        {
            self.checked.remove(&old);
        }
    }
    pub(super) fn retain(&mut self, live: &dyn Fn(NodeId) -> bool) {
        self.membership.retain(|&id, _| live(id));
        self.checked.retain(|_, id| live(*id));
    }
    pub(super) fn move_node(&mut self, id: NodeId, into: &mut Self) {
        if let Some(key) = self.membership.remove(&id) {
            if self.checked.get(&key) == Some(&id) {
                self.checked.remove(&key);
                into.checked.insert(key.clone(), id);
            }
            into.membership.insert(id, key);
        }
    }
    pub(super) fn retained_bytes(&self) -> usize {
        (self.checked.capacity() + self.membership.capacity()) * size_of::<(Group, NodeId)>()
            + self
                .membership
                .values()
                .map(|g| g.name.len())
                .sum::<usize>()
    }
}

impl Dom {
    fn named_radio(&self, id: NodeId) -> Option<&str> {
        if self.tag_name(id) != Some("input")
            || !self.is_html_element(id)
            || !self
                .get_attribute_ns(id, None, "type")
                .is_some_and(|ty| ty.eq_ignore_ascii_case("radio"))
        {
            return None;
        }
        self.get_attribute_ns(id, None, "name")
            .filter(|name| !name.is_empty())
    }

    /// HTML #radio-button-group, including a control which is the
    /// detached tree's root. Canceling a click rechecks this after
    /// listeners have had a chance to change the type, name or owner.
    pub(crate) fn same_radio_group(&self, a: NodeId, b: NodeId) -> bool {
        if !self.is_valid(a) || !self.is_valid(b) {
            return false;
        }
        if a == b {
            return self.is_html_element(a)
                && self.tag_name(a) == Some("input")
                && self
                    .get_attribute_ns(a, None, "type")
                    .is_some_and(|kind| kind.eq_ignore_ascii_case("radio"));
        }
        self.named_radio(a)
            .is_some_and(|name| self.named_radio(b) == Some(name))
            && self.tree_scope(a) == self.tree_scope(b)
            && self.form_owner(a) == self.form_owner(b)
    }

    /// The reference taken by legacy pre-activation. The checked
    /// index already encodes owner, tree and exact nonempty name.
    pub(crate) fn checked_radio_in_group(&self, input: NodeId) -> Option<NodeId> {
        if self.checkedness(input) {
            return Some(input);
        }
        let name = self.named_radio(input)?;
        let tree = self.tree_scope(input);
        let form = self.form_owner(input);
        if self.is_dom_connected(input) {
            return self
                .radios
                .checked
                .get(&Group {
                    tree,
                    form,
                    name: name.into(),
                })
                .copied();
        }
        // Detached radio groups may contain multiple defaults before
        // an exclusivity trigger. Resolve those in tree order.
        std::iter::once(tree)
            .chain(self.descendants(tree))
            .find(|id| {
                self.radios.membership.get(id).is_some_and(|group| {
                    group.tree == tree && group.form == form && group.name.as_ref() == name
                })
            })
    }

    pub(super) fn radio_state_changed(&mut self, id: NodeId) {
        self.sync_checked_radio(id, true);
    }

    fn sync_checked_radio(&mut self, id: NodeId, explicit: bool) {
        let Some(name) = self.named_radio(id).filter(|_| self.checkedness(id)) else {
            if !self.radios.is_empty() {
                self.radios.remove(id);
            }
            return;
        };
        let tree = self.tree_scope(id);
        let form = self.form_owner(id);
        let connected = self.is_dom_connected(id);
        let previous = self.radios.membership.get(&id);
        let owner_changed = previous.and_then(|key| key.form) != form;
        if let Some(old) = previous
            && !owner_changed
            && old.tree == tree
            && old.name.as_ref() == name
            && ((connected && self.radios.checked.get(old) == Some(&id))
                || (!connected && !explicit && self.radios.checked.get(old) != Some(&id)))
        {
            return;
        }
        let name = previous
            .filter(|g| g.name.as_ref() == name)
            .map_or_else(|| Arc::from(name), |g| g.name.clone());
        let key = Group { tree, form, name };
        self.radios.remove(id);
        self.radios.membership.insert(id, key.clone());
        if !connected {
            // Appending two already-checked ownerless inputs to a detached
            // container is not a connectivity, name, type or form-owner
            // change. They can coexist until one of those triggers occurs.
            if (explicit || owner_changed) && (tree != id || self.nodes[id].first_child.is_some()) {
                let others: Vec<_> = self
                    .radios
                    .membership
                    .iter()
                    .filter_map(|(&node, group)| (node != id && *group == key).then_some(node))
                    .collect();
                for other in others {
                    self.set_checkedness(other, false, None);
                }
            }
            return;
        }
        // Other members may be moving in the same bulk operation.
        // Only an actual destination-group peer can be displaced.
        if let Some(other) = self.radios.checked.insert(key, id)
            && other != id
            && self.tree_scope(other) == tree
            && self.form_owner(other) == form
        {
            self.set_checkedness(other, false, None);
        }
    }

    pub(super) fn radio_created(&mut self, id: NodeId) {
        if self.tag_name(id) == Some("input") && self.attr(id, "checked").is_some() {
            self.radio_state_changed(id);
        }
    }

    pub(super) fn radio_attribute_changed(&mut self, id: NodeId, attr: &str) {
        if attr.eq_ignore_ascii_case("id") {
            self.reassociate_external_radios();
        } else if self.tag_name(id) == Some("input") && self.is_html_element(id) {
            if attr.eq_ignore_ascii_case("checked") && !self.checked_dirty(id) {
                self.reset_checkedness(id);
            } else if ["name", "form", "type"]
                .iter()
                .any(|k| attr.eq_ignore_ascii_case(k))
            {
                self.radio_state_changed(id);
            }
        }
    }

    fn reassociate_external_radios(&mut self) {
        if self.form_reference_inputs.is_empty() || self.radios.is_empty() {
            return;
        }
        let refs: Vec<_> = self
            .form_reference_inputs
            .iter()
            .copied()
            .filter(|node| self.radios.membership.contains_key(node))
            .filter(|&node| self.form_owner(node) != self.radios.membership[&node].form)
            .collect();
        if refs.len() < 2 {
            for id in refs {
                self.radio_state_changed(id);
            }
            return;
        }
        // HTML #reset-the-form-owners-with-a-form-attribute uses tree order.
        let mut roots = FxHashSet::default();
        let refs: FxHashSet<_> = refs.into_iter().collect();
        for &id in &refs {
            let root = self.tree_scope(id);
            if roots.insert(root) {
                let ordered: Vec<_> = self
                    .descendants(root)
                    .filter(|n| refs.contains(n))
                    .collect();
                for node in ordered {
                    self.radio_state_changed(node);
                }
            }
        }
    }

    pub(super) fn radio_tree_changed(&mut self, root: NodeId) {
        if self.radios.is_empty() {
            return;
        }
        if self.radios.membership.contains_key(&root) {
            self.sync_checked_radio(root, false);
        }
        let children = self.nodes[root].first_child.is_some();
        if children {
            let group: Vec<_> = self
                .descendants(root)
                .filter(|node| self.radios.membership.contains_key(node))
                .collect();
            for member in group {
                self.sync_checked_radio(member, false);
            }
        }
        if !self.form_reference_inputs.is_empty() && (children || self.attr(root, "id").is_some()) {
            self.reassociate_external_radios();
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn radio_group_can_include_the_detached_root_itself() {
        let mut dom = Dom::new();
        let parent = dom.create_element("input");
        let child = dom.create_element("input");
        for node in [parent, child] {
            dom.set_attr(node, "type", "radio");
            dom.set_attr(node, "name", "g");
        }
        dom.set_checkedness(child, true, Some(true));
        dom.append(parent, child);
        dom.set_checkedness(parent, true, Some(true));
        assert!(dom.checkedness(parent));
        assert!(!dom.checkedness(child));
    }

    #[test]
    fn radio_group_in_detached_container_waits_for_the_first_real_trigger() {
        let mut dom = Dom::parse_document("<main></main>");
        let container = dom.create_element("div");
        let radios = dom.parse_fragment_in(
            Some(container),
            "<input type=radio checked name=x><input type=radio checked name=x>",
        );
        dom.replace_all_children(container, radios);
        let nodes = dom.children(container);
        assert!(nodes.iter().all(|&id| dom.checkedness(id)));
        dom.set_checkedness(nodes[0], true, Some(true));
        assert!(!dom.checkedness(nodes[1]));
        dom.reset_checkedness(nodes[1]);
        assert!(!dom.checkedness(nodes[0]));
        let radios = dom.parse_fragment_in(
            Some(container),
            "<input type=radio checked name=x><input type=radio checked name=x>",
        );
        dom.replace_all_children(container, radios);
        let nodes = dom.children(container);
        let main = dom
            .descendants(dom.document())
            .find(|&n| dom.tag_name(n) == Some("main"))
            .unwrap();
        dom.append(main, container);
        assert!(!dom.checkedness(nodes[0]) && dom.checkedness(nodes[1]));
    }

    #[test]
    fn radio_group_follows_owner_id_and_tree_changes_without_reviving_old_defaults() {
        let mut dom = Dom::parse_document(
            "<form id=a><input id=x type=radio checked name=q><input id=y type=radio checked name=q></form><form id=b><input id=z type=radio name=q checked></form><input type=radio name=q form=b id=u><input type=radio name=q id=v checked>",
        );
        let [x, y, z, u, v] = ["x", "y", "z", "u", "v"].map(|id| dom.get_by_id(id).unwrap());
        let state = |dom: &Dom| [x, y, z, u, v].map(|id| dom.checkedness(id));
        assert_eq!(state(&dom), [false, true, true, false, true]);
        dom.detach(y);
        assert_eq!(state(&dom), [false, true, true, false, true]);
        dom.set_checkedness(u, true, Some(true));
        assert_eq!(state(&dom), [false, true, false, true, true]);
        dom.set_checkedness(x, true, Some(true));
        dom.set_attr(u, "form", "a");
        assert_eq!(state(&dom), [false, true, false, true, true]);
        dom.set_attr(dom.get_by_id("a").unwrap(), "id", "other");
        assert_eq!(state(&dom), [false, true, false, true, false]);
        assert!(!dom.checked_dirty(v));
        dom.reset_checkedness(v);
        assert_eq!(state(&dom), [false, true, false, false, true]);
        dom.set_attr(u, "name", "Q");
        dom.set_checkedness(u, true, Some(true));
        assert!(dom.checkedness(v));
        dom.set_attr(u, "name", "q");
        assert!(!dom.checkedness(v));
        dom.set_attr(u, "type", "text");
        dom.reset_checkedness(v);
        dom.set_attr(u, "type", "radio");
        assert!(!dom.checkedness(v));
        dom.set_attr(u, "name", "");
        dom.reset_checkedness(v);
        assert!(dom.checkedness(u) && dom.checkedness(v));
    }
}
