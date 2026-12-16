//! Non-owning, per-Agent discovery of live DOM Ranges.
//!
//! DOM #concept-live-range requires mutation adjustment for every surviving
//! Range, including one created in a different or destroyed Window. It does
//! not make the registry an owner of otherwise unreachable Ranges or Realms.
//! A shared JavaScript Set of WeakRefs is insufficient for non-owning discovery:
//! each WeakRef's prototype retains its creating Realm. Native weak handles
//! have neither a prototype nor an associated Realm.

use crate::dom::{Dom, NodeData};
use rustc_hash::FxHashMap;
use std::{cell::Cell, collections::BTreeSet};
use trust_js::embed::{
    Ctx, HostRetainedMemoryVisitor, RetainedManagedAllocation, Value, WeakHandle,
};

const COMPACT_FLOOR: usize = 256;
const NO_NODE: usize = usize::MAX;

struct Entry {
    identity: usize,
    range: WeakHandle,
    points: [usize; 2],
}

/// Address keys are scoped to the lifetime of a weak handle. Remove
/// them on sweep, before the engine can reuse a cell. Node IDs are
/// non-owning, including for ranges retained across a Window teardown.
#[derive(Default)]
pub(super) struct Registry {
    old: Vec<Entry>,
    young: Vec<Entry>,
    /// Index in the concatenation of old and young, in creation order.
    positions: FxHashMap<usize, usize>,
    /// One pair per distinct boundary container of each Range.
    endpoints: BTreeSet<(usize, usize)>,
    collecting_young: Cell<bool>,
}

impl Registry {
    pub(super) fn register(&mut self, identity: usize, range: WeakHandle, points: [usize; 2]) {
        self.positions
            .insert(identity, self.old.len() + self.young.len());
        self.young.push(Entry {
            identity,
            range,
            points,
        });
        for node in points {
            if node != NO_NODE {
                self.endpoints.insert((node, identity));
            }
        }
    }

    /// DOM #concept-range-bp-set. A change of offset alone needs no
    /// index update. An Attr has no arena ID or tree mutations.
    pub(super) fn retarget(&mut self, identity: usize, points: [usize; 2]) -> bool {
        let Some(&i) = self.positions.get(&identity) else {
            return false;
        };
        let entry = if i < self.old.len() {
            &mut self.old[i]
        } else {
            &mut self.young[i - self.old.len()]
        };
        if entry.points == points {
            return true;
        }
        for before in entry.points {
            if before != NO_NODE && !points.contains(&before) {
                self.endpoints.remove(&(before, identity));
            }
        }
        for after in points {
            if after != NO_NODE && !entry.points.contains(&after) {
                self.endpoints.insert((after, identity));
            }
        }
        entry.points = points;
        true
    }

    pub(super) fn may_have_ranges(&self) -> bool {
        !self.positions.is_empty()
    }

    pub(super) fn snapshot<'s>(&self, ctx: &Ctx<'s>) -> Vec<Value<'s>> {
        self.old
            .iter()
            .chain(&self.young)
            .filter_map(|entry| entry.range.upgrade(ctx).ok().flatten())
            .collect()
    }

    fn collect_positions(&self, node: usize, out: &mut Vec<usize>) {
        if node == NO_NODE {
            return;
        }
        for &(_, identity) in self.endpoints.range((node, 0)..=(node, usize::MAX)) {
            out.push(self.positions[&identity]);
        }
    }

    /// DOM #concept-node-insert, #concept-cd-replace, #concept-text-split
    /// and the live range pre-remove steps. Return candidates only.
    /// The JavaScript algorithms still decide offsets and containment.
    pub(super) fn affected<'s>(
        &self,
        ctx: &Ctx<'s>,
        node: usize,
        other: usize,
        subtree: Option<&Dom>,
    ) -> Vec<Value<'s>> {
        let mut hits = Vec::new();
        self.collect_positions(node, &mut hits);
        if other != node {
            self.collect_positions(other, &mut hits);
        }
        if let Some(dom) = subtree
            && dom.is_valid(node)
        {
            // Removing a leaf or a small subtree is common. Bound the
            // walk for a very large subtree with few live ranges, and
            // fall back to the complete snapshot in that case.
            let mut remaining = 16 + self.positions.len();
            let mut descendants = dom.descendants(node);
            while let Some(id) = descendants
                .next_skipping_children(|id| matches!(dom.node(id).data, NodeData::Document))
            {
                if remaining == 0 {
                    return self.snapshot(ctx);
                }
                remaining -= 1;
                self.collect_positions(id, &mut hits);
            }
        }
        hits.sort_unstable();
        hits.dedup();
        hits.into_iter()
            .filter_map(|i| {
                let entry = if i < self.old.len() {
                    &self.old[i]
                } else {
                    &self.young[i - self.old.len()]
                };
                entry.range.upgrade(ctx).ok().flatten()
            })
            .collect()
    }

    pub(super) fn begin_collection(&self, minor: bool) {
        self.collecting_young.set(minor);
    }

    /// A minor sweep visits only young ranges. Full sweeps re-index
    /// surviving entries as their respective generation is compacted.
    pub(super) fn sweep(&mut self) {
        let minor = self.collecting_young.get();
        let mut position = if minor { self.old.len() } else { 0 };
        let mut retain = |entry: &Entry| {
            if entry.range.is_cleared() {
                self.positions.remove(&entry.identity);
                for node in entry.points {
                    if node != NO_NODE {
                        self.endpoints.remove(&(node, entry.identity));
                    }
                }
                false
            } else {
                self.positions.insert(entry.identity, position);
                position += 1;
                true
            }
        };
        if !minor {
            self.old.retain(&mut retain);
        }
        self.young.retain(retain);
        self.old.append(&mut self.young);
        shrink(&mut self.old);
        shrink(&mut self.young);
        if self.positions.capacity() > self.positions.len().saturating_mul(4).max(COMPACT_FLOOR) {
            self.positions
                .shrink_to(self.positions.len().saturating_mul(2));
        }
    }

    pub(super) fn scan_retained_memory(&self, visitor: &mut dyn HostRetainedMemoryVisitor) {
        if self.positions.capacity() != 0 {
            visitor.allocation(RetainedManagedAllocation::new(
                "trust.live-ranges.index",
                std::ptr::from_ref(&self.positions) as usize,
                self.positions.capacity() * std::mem::size_of::<(usize, usize)>()
                    + self.endpoints.len() * std::mem::size_of::<(usize, usize)>(),
            ));
            visitor.opaque_storage();
        }
        for (name, ranges) in [
            ("trust.live-ranges.old", &self.old),
            ("trust.live-ranges.young", &self.young),
        ] {
            if ranges.capacity() != 0 {
                visitor.allocation(RetainedManagedAllocation::new(
                    name,
                    ranges.as_ptr() as usize,
                    ranges.capacity() * std::mem::size_of::<Entry>(),
                ));
                // A weak handle's table entry belongs to the engine.
                visitor.opaque_storage();
            }
        }
    }

    #[cfg(test)]
    pub(super) fn len(&self) -> usize {
        self.old.len() + self.young.len()
    }
}

fn shrink(entries: &mut Vec<Entry>) {
    if entries.capacity() > entries.len().saturating_mul(4).max(COMPACT_FLOOR) {
        entries.shrink_to(entries.len().saturating_mul(2));
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Register `count` new objects, reachable only through the registry's weak handles.
    #[inline(never)]
    fn register_unreachable(engine: &mut trust_js::Engine, registry: &mut Registry, count: usize) {
        engine.scope(|cx| {
            for _ in 0..count {
                let value = Value::Obj(cx.new_object());
                registry.register(
                    value.as_obj().unwrap().addr(),
                    WeakHandle::new(cx, &value).unwrap(),
                    [11, 12],
                );
            }
        });
    }

    #[test]
    fn range_registry_snapshots_live_ranges_without_keeping_them() {
        let mut engine = trust_js::Engine::new();
        let mut registry = Registry::default();
        engine.eval("globalThis.kept = {}", false).unwrap();
        engine.scope(|cx| {
            let global = cx.global_this();
            let kept = cx.member_get(&global, "kept").unwrap();
            registry.register(
                kept.as_obj().unwrap().addr(),
                WeakHandle::new(cx, &kept).unwrap(),
                [11, 12],
            );
            let snapshot = registry.snapshot(cx);
            assert_eq!(snapshot.len(), 1);
            assert!(cx.values_strict_equal(&snapshot[0], &kept));
        });
        register_unreachable(&mut engine, &mut registry, 1000);
        engine.collect_garbage_at_idle();
        registry.sweep();
        // The conservative stack scan may keep a few of the dropped objects; the kept one stays.
        assert!(registry.len() < 100, "{} ranges survived", registry.len());
        assert!(engine.scope(|cx| registry.snapshot(cx).len()) >= 1);
    }

    #[test]
    fn range_registry_updates_distinct_endpoints_and_deduplicates_candidates() {
        let mut engine = trust_js::Engine::new();
        let mut registry = Registry::default();
        engine.scope(|cx| {
            let a = Value::Obj(cx.new_object());
            let b = Value::Obj(cx.new_object());
            let id = a.as_obj().unwrap().addr();
            registry.register(id, WeakHandle::new(cx, &a).unwrap(), [11, 12]);
            registry.register(
                b.as_obj().unwrap().addr(),
                WeakHandle::new(cx, &b).unwrap(),
                [12, 12],
            );
            let both = registry.affected(cx, 11, 12, None);
            assert_eq!(both.len(), 2);
            assert!(cx.values_strict_equal(&both[0], &a));
            assert!(cx.values_strict_equal(&both[1], &b));
            assert!(registry.retarget(id, [11, 11]));
            assert_eq!(registry.affected(cx, 12, 12, None).len(), 1);
            assert!(registry.retarget(id, [13, 14]));
            assert!(registry.affected(cx, 11, 11, None).is_empty());
            assert_eq!(registry.affected(cx, 13, 14, None).len(), 1);
        });
    }

    #[test]
    fn range_registry_churn_keeps_metadata_bounded() {
        let mut engine = trust_js::Engine::new();
        let mut registry = Registry::default();
        for _ in 0..8 {
            register_unreachable(&mut engine, &mut registry, 4096);
            engine.collect_garbage_at_idle();
            registry.sweep();
            assert!(registry.len() < 4096, "{} ranges survived", registry.len());
            assert_eq!(registry.positions.len(), registry.len());
            assert_eq!(registry.endpoints.len(), 2 * registry.len());
        }
        assert!(registry.old.capacity() <= 4 * COMPACT_FLOOR.max(4096));
        assert!(registry.young.capacity() <= 4 * COMPACT_FLOOR.max(4096));
    }

    /// A minor collection frees young Ranges alone: its sweep forgets the dead young ones and
    /// counts the rest old, and a Range that was old when it became unreachable waits for a
    /// major collection, whose sweep visits every Range.
    #[test]
    fn range_registry_minor_sweep_forgets_dead_young_ranges_and_keeps_old_ones() {
        let mut engine = trust_js::Engine::new();
        let mut registry = Registry::default();
        engine.eval("globalThis.kept = {}", false).unwrap();
        engine.scope(|cx| {
            let global = cx.global_this();
            let kept = cx.member_get(&global, "kept").unwrap();
            registry.register(
                kept.as_obj().unwrap().addr(),
                WeakHandle::new(cx, &kept).unwrap(),
                [11, 12],
            );
        });
        registry.begin_collection(false);
        engine.collect_garbage_at_idle();
        registry.sweep();
        assert_eq!((registry.old.len(), registry.young.len()), (1, 0));
        engine.eval("globalThis.kept = null", false).unwrap();
        register_unreachable(&mut engine, &mut registry, 1000);
        registry.begin_collection(true);
        engine.scope(|cx| cx.unstable_collect_young_for_host_tests());
        registry.sweep();
        // The conservative stack scan may keep a few of the dropped objects.
        assert!(registry.young.is_empty());
        assert!(
            registry.old.len() < 100,
            "{} ranges survived",
            registry.old.len()
        );
        assert!(
            !registry.old[0].range.is_cleared(),
            "a minor collection does not free an old Range"
        );
        registry.begin_collection(false);
        engine.collect_garbage_at_idle();
        registry.sweep();
        assert!(
            registry.old.len() < 100,
            "{} ranges survived",
            registry.old.len()
        );
    }
}
