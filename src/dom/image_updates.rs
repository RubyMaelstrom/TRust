//! HTML #when-to-obtain-images, #reacting-to-dom-mutations and
//! #update-the-image-data. The page actor consumes these updates in
//! insertion order. An adoption of a newly created image keeps its place.
//! If script updates an image synchronously, its earlier pending work is
//! obsolete. A later mutation must rejoin at the end of the queue.

use super::NodeId;
use rustc_hash::FxHashMap;

type Update = (NodeId, bool);
const INDEX_AT: usize = 32;

#[derive(Clone, Default)]
pub(super) struct ImageUpdates {
    // Keep small batches contiguous. Large fragment edits get an index
    // and can leave holes, compacted as soon as half the slots are dead.
    pub(super) order: Vec<Option<Update>>,
    pub(super) positions: FxHashMap<NodeId, usize>,
}

impl ImageUpdates {
    pub(super) fn is_empty(&self) -> bool {
        self.order.is_empty()
    }

    pub(super) fn iter(&self) -> impl Iterator<Item = &Update> {
        self.order.iter().flatten()
    }

    pub(super) fn contains(&self, id: NodeId) -> bool {
        if self.positions.is_empty() {
            self.iter().any(|&(queued, _)| queued == id)
        } else {
            self.positions.contains_key(&id)
        }
    }

    /// A new arena node cannot be present already.
    pub(super) fn created(&mut self, id: NodeId) {
        debug_assert!(!self.contains(id));
        self.append((id, false));
    }

    pub(super) fn insert(&mut self, update: Update) -> bool {
        if self.contains(update.0) {
            return false;
        }
        self.append(update);
        true
    }

    fn append(&mut self, update: Update) {
        let slot = self.order.len();
        self.order.push(Some(update));
        if !self.positions.is_empty() {
            self.positions.insert(update.0, slot);
        } else if self.order.len() == INDEX_AT {
            self.reindex();
        }
    }

    pub(super) fn remove(&mut self, id: NodeId) {
        if self.positions.is_empty() {
            if let Some(slot) = self
                .order
                .iter()
                .position(|v| v.is_some_and(|(node, _)| node == id))
            {
                self.order.remove(slot);
            }
        } else if let Some(slot) = self.positions.remove(&id) {
            self.order[slot] = None;
            if self.positions.len() <= self.order.len() / 2 {
                self.order.retain(Option::is_some);
                self.reindex();
            }
        }
    }

    fn reindex(&mut self) {
        if self.order.len() < INDEX_AT {
            self.positions = FxHashMap::default();
            return;
        }
        self.positions.clear();
        self.positions.reserve(self.order.len());
        for (slot, &(node, _)) in self.order.iter().flatten().enumerate() {
            self.positions.insert(node, slot);
        }
    }

    pub(super) fn retain(&mut self, mut keep: impl FnMut(&Update) -> bool) {
        let len = self.order.len();
        self.order.retain(|v| v.as_ref().is_some_and(&mut keep));
        if len != self.order.len() {
            self.reindex();
        }
    }

    pub(super) fn extend(&mut self, updates: Vec<Update>) {
        self.order.reserve(updates.len());
        for update in updates {
            self.insert(update);
        }
    }

    pub(super) fn take(&mut self) -> Vec<Update> {
        std::mem::take(self).order.into_iter().flatten().collect()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn image_updates_match_an_ordered_list_across_compaction_and_reinsertion() {
        let mut queue = ImageUpdates::default();
        let mut list = Vec::new();
        for node in 1..=INDEX_AT * 8 {
            queue.created(node);
            list.push((node, false));
        }
        for node in (1..=INDEX_AT * 8).step_by(2) {
            assert!(!queue.insert((node, true)));
            queue.remove(node);
            queue.remove(node);
            list.retain(|&(id, _)| id != node);
            assert!(!queue.contains(node));
        }
        for node in (1..=INDEX_AT * 8).rev().step_by(3) {
            let expected = !list.iter().any(|&(id, _)| id == node);
            assert_eq!(queue.insert((node, true)), expected);
            if expected {
                list.push((node, true));
            }
        }
        for limit in [101, 33, 32, 31, 9, 3, 0] {
            queue.retain(|&(id, _)| id <= limit);
            list.retain(|&(id, _)| id <= limit);
            for id in 1..=INDEX_AT * 8 {
                assert_eq!(queue.contains(id), list.iter().any(|&(i, _)| i == id));
            }
            assert_eq!(queue.clone().take(), list);
        }
        assert!(queue.is_empty());
    }

    #[test]
    fn image_updates_drain_only_live_nodes_and_preserve_the_first_creation() {
        let mut updates = ImageUpdates::default();
        updates.extend((1..=100).map(|id| (id, false)).collect());
        updates.remove(21);
        assert!(updates.insert((21, true)));
        updates.remove(45);
        updates.extend(vec![(22, true), (45, false), (21, false)]);
        let order = updates.take();
        assert_eq!(order.len(), 100);
        assert_eq!(order[20], (22, false));
        assert_eq!(order[98..], [(21, true), (45, false)]);
        assert!(updates.is_empty());
        assert!(!updates.contains(45));
    }
}
