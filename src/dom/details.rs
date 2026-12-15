//! HTML #the-details-element (whatwg/html c4aab9ee4477, 66165–66339).
//! Opening a member closes a peer. Moving or renaming an open member
//! leaves the prior member open and closes the newcomer instead.
//!
//! Only open, named elements are indexed. Root identity is checked at
//! lookup so disconnected subtrees and shadow trees stay independent after
//! a move. Pending parser notifications carry identities, never JS wrappers.
use super::*;

#[derive(Default)]
pub(in crate::dom) struct State {
    members: FxHashMap<Arc<str>, FxHashSet<NodeId>>,
    group: FxHashMap<NodeId, Arc<str>>,
    pending: FxHashMap<NodeId, Change>,
    order: u64,
}

#[derive(Debug)]
pub(crate) struct Change {
    pub(crate) old_open: bool,
    pub(crate) open: bool,
    // Automatic closures also need the DOM attribute mutation steps.
    pub(crate) removed: Option<String>,
    order: u64,
}

impl State {
    fn change(&mut self, id: NodeId, old_open: bool, open: bool) {
        self.order += 1;
        let change = self.pending.entry(id).or_insert(Change {
            old_open,
            open,
            removed: None,
            order: self.order,
        });
        change.open = open;
        change.order = self.order;
    }

    fn unregister(&mut self, id: NodeId) -> Option<Arc<str>> {
        let name = self.group.remove(&id)?;
        if let Some(group) = self.members.get_mut(&name) {
            group.remove(&id);
            if group.is_empty() {
                self.members.remove(&name);
            }
        }
        Some(name)
    }

    fn register(&mut self, id: NodeId, name: Arc<str>) {
        self.members.entry(name.clone()).or_default().insert(id);
        self.group.insert(id, name);
    }

    pub(in crate::dom) fn move_node(&mut self, id: NodeId, to: &mut Self) {
        if let Some(name) = self.unregister(id) {
            to.register(id, name);
        }
        if let Some(change) = self.pending.remove(&id) {
            to.order += 1;
            to.pending.insert(
                id,
                Change {
                    order: to.order,
                    ..change
                },
            );
        }
    }

    pub(in crate::dom) fn remove(&mut self, id: NodeId) {
        self.unregister(id);
        self.pending.remove(&id);
    }

    pub(in crate::dom) fn retain(&mut self, live: &dyn Fn(NodeId) -> bool) {
        self.pending.retain(|&id, _| live(id));
        self.group.retain(|&id, _| live(id));
        self.members.retain(|_, members| {
            members.retain(|&id| live(id));
            !members.is_empty()
        });
    }

    pub(in crate::dom) fn retained_bytes(&self) -> usize {
        self.group.capacity() * size_of::<(NodeId, Arc<str>)>()
            + self.pending.capacity() * size_of::<(NodeId, Change)>()
            + self.members.capacity() * size_of::<(Arc<str>, FxHashSet<NodeId>)>()
            + self.group.values().map(|name| name.len()).sum::<usize>()
            + self
                .members
                .values()
                .map(|group| group.capacity() * size_of::<NodeId>())
                .sum::<usize>()
            + self
                .pending
                .values()
                .filter_map(|c| c.removed.as_ref())
                .map(String::capacity)
                .sum::<usize>()
    }
}

impl Dom {
    fn is_details(&self, id: NodeId) -> bool {
        matches!(&self.nodes[id].data, NodeData::Element{name,..} if name.ns==ns!(html) && name.local==local_name!("details"))
    }

    /// The fallback summary in the UA shadow tree retargets user
    /// interaction to its host (HTML #the-details-and-summary-elements).
    pub(crate) fn has_default_summary(&self, id: NodeId) -> bool {
        self.is_details(id)
            && !self
                .child_iter(id)
                .any(|child| self.is_details_summary(child))
    }

    pub(super) fn details_created(&mut self, id: NodeId) {
        if self.is_details(id) && self.get_attribute_ns(id, None, "open").is_some() {
            self.details_changed(id, false);
        }
    }

    pub(super) fn copy_parsed_details(&mut self, id: NodeId, other: &Dom, from: NodeId) {
        // Fragment parsing has its own temporary arena. An initially open
        // element may already have been closed there by insertion.
        if let Some(change) = other.details.pending.get(&from)
            && !change.open
        {
            self.details.change(id, change.old_open, false);
        }
    }

    pub(super) fn details_before_change(&self, id: NodeId, attr: &str) -> Option<bool> {
        ((attr.eq_ignore_ascii_case("open") || attr.eq_ignore_ascii_case("name"))
            && self.is_details(id))
        .then(|| self.get_attribute_ns(id, None, "open").is_some())
    }

    pub(super) fn details_changed(&mut self, id: NodeId, old_open: bool) {
        let open = self.get_attribute_ns(id, None, "open").is_some();
        if old_open != open {
            self.details.change(id, old_open, open);
        }
        self.details.unregister(id);
        if !open {
            return;
        }
        let Some(name) = self
            .get_attribute_ns(id, None, "name")
            .filter(|s| !s.is_empty())
        else {
            return;
        };
        let name: Arc<str> = name.into();
        self.details.register(id, name);
        self.enforce_details_group(id, !old_open);
    }

    pub(super) fn details_entered_tree(&mut self, id: NodeId) {
        if !self.details.group.is_empty() && self.is_details(id) {
            self.enforce_details_group(id, false);
        }
    }

    pub(super) fn details_subtree_entered_tree(&mut self, root: NodeId) {
        if self.details.group.is_empty() {
            return;
        }
        self.details_entered_tree(root);
        if self.nodes[root].first_child.is_some() {
            let open: Vec<_> = self
                .descendants(root)
                .filter(|node| self.details.group.contains_key(node))
                .collect();
            for item in open {
                self.enforce_details_group(item, false);
            }
        }
    }

    fn enforce_details_group(&mut self, id: NodeId, opening: bool) {
        let groups = &self.details;
        let Some(name) = groups.group.get(&id) else {
            return;
        };
        let members = &groups.members[name];
        if members.len() < 2 {
            return;
        }
        if self.nodes[id].parent.is_none() && self.nodes[id].first_child.is_none() {
            return;
        }
        let root = self.tree_scope(id);
        let Some(&other) = members
            .iter()
            .find(|&&candidate| candidate != id && self.tree_scope(candidate) == root)
        else {
            return;
        };
        let close = if opening { other } else { id };
        let old = self
            .get_attribute_ns(close, None, "open")
            .map(str::to_owned);
        self.remove_attribute_ns(close, None, "open");
        if let Some(change) = self.details.pending.get_mut(&close) {
            change.removed = old;
        }
    }

    pub(crate) fn has_details_changes(&self) -> bool {
        !self.details.pending.is_empty()
    }

    pub(crate) fn take_details_changes(&mut self, node: NodeId) -> Vec<(NodeId, Change)> {
        let document = self.nodes[node].owner_document;
        let mut changes = Vec::new();
        let pending = &mut self.details.pending;
        if pending.is_empty() {
            return changes;
        }
        let mut keep = FxHashMap::default();
        for (id, change) in pending.drain() {
            if self.nodes[id].owner_document == document {
                changes.push((id, change));
            } else {
                keep.insert(id, change);
            }
        }
        if pending.capacity() > 256 && pending.capacity() > keep.len().saturating_mul(4) {
            *pending = keep;
        } else {
            pending.extend(keep);
        }
        changes.sort_unstable_by_key(|(_, change)| change.order);
        changes
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn details_groups_keep_first_parser_member_and_close_either_side_of_a_move() {
        let mut dom = Dom::parse_document(
            "<details open name=x id=a></details><details name=x open id=b></details><details name=X open id=c></details>",
        );
        let a = dom.get_by_id("a").unwrap();
        let b = dom.get_by_id("b").unwrap();
        let c = dom.get_by_id("c").unwrap();
        let states = |dom: &Dom| [a, b, c].map(|id| dom.attr(id, "open").is_some());
        assert_eq!(states(&dom), [true, false, true]);
        let changes = dom.take_details_changes(a);
        assert_eq!(
            changes
                .iter()
                .map(|(id, c)| (*id, c.old_open, c.open))
                .collect::<Vec<_>>(),
            [(a, false, true), (b, false, false), (c, false, true)]
        );
        dom.set_attr(b, "open", "value");
        assert_eq!(states(&dom), [false, true, true]);
        dom.set_attr(c, "name", "x");
        assert_eq!(states(&dom), [false, true, false]);
        let root = dom.node(a).parent.unwrap();
        dom.detach(a);
        dom.set_attr(a, "open", "");
        assert_eq!(states(&dom), [true, true, false]);
        dom.insert_before(root, a, Some(b));
        assert_eq!(states(&dom), [false, true, false]);
        dom.set_attr(c, "name", "");
        dom.set_attr(c, "open", "");
        assert_eq!(states(&dom), [false, true, true]);
    }
}
