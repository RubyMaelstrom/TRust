//! CSS Sizing 4 #last-remembered and CSSWG #7527, #7529, #7564, #7598,
//! #7606 and #7807. Remember logical content sizes during resize observation
//! for actual boxes that are not skipping their contents.

use super::*;
use std::sync::{Arc, Weak};

#[derive(Default)]
pub(super) struct Observations {
    entries: FxHashMap<NodeId, Observation>,
    layout: Weak<crate::layout2::LayoutFragments>,
}

#[derive(Default)]
struct Observation {
    auto: [bool; 2],
    vertical: bool,
    size: [Option<f32>; 2],
}

impl Observations {
    pub(super) fn retained_bytes(&self) -> usize {
        self.entries.capacity() * std::mem::size_of::<(NodeId, Observation)>()
    }

    pub(super) fn forget(&mut self, id: NodeId) {
        self.entries.remove(&id);
    }
}

impl Dom {
    pub(crate) fn has_contain_intrinsic_observations(&self) -> bool {
        !self.contain_intrinsic_sizes.borrow().entries.is_empty()
    }

    /// A box gaining or losing auto starts or stops observing that axis.
    /// Losing the box itself keeps the old size until a rendering opportunity
    /// observes a disconnection (CSSWG #6220 and #7527).
    pub(super) fn remembered_contain_intrinsic_sizes(
        &self,
        id: NodeId,
        mut auto: [bool; 2],
        vertical: bool,
    ) -> Option<[Option<f32>; 2]> {
        if auto == [false; 2] && !self.has_contain_intrinsic_observations() {
            return None;
        }
        let mut state = self.contain_intrinsic_sizes.borrow_mut();
        if auto == [false; 2] && !state.entries.contains_key(&id) {
            return None;
        }
        let display = self.effective_display(id)?;
        if !self.generates_principal_box(id)
            || (matches!(display.as_str(), "inline" | "ruby")
                && !crate::layout2::Containment::replaced(self, id)
                && !self.display_is_blockified(id))
            || self.inside_skipped_contents(id)
        {
            return None;
        }
        if auto == [false; 2] {
            state.forget(id);
            return None;
        }
        if vertical {
            auto.swap(0, 1);
        }
        let entry = state.entries.entry(id).or_default();
        entry.auto = auto;
        entry.vertical = vertical;
        for (size, auto) in entry.size.iter_mut().zip(auto) {
            if !auto {
                *size = None;
            }
        }
        let mut size = entry.size;
        if vertical {
            size.swap(0, 1);
        }
        (size != [None; 2] && self.skips_contents(id)).then_some(size)
    }

    pub(crate) fn record_contain_intrinsic_sizes(
        &self,
        layout: &Arc<crate::layout2::LayoutFragments>,
    ) {
        let mut state = self.contain_intrinsic_sizes.borrow_mut();
        if state.entries.is_empty() || state.layout.as_ptr() == Arc::as_ptr(layout) {
            return;
        }
        state.layout = Arc::downgrade(layout);
        state.entries.retain(|&id, _| self.is_connected(id));
        let mut measured: FxHashMap<_, _> = state
            .entries
            .iter()
            .filter(|&(&id, _)| !self.skips_contents(id) && !self.inside_skipped_contents(id))
            .map(|(&id, entry)| (id, (entry.vertical, None::<[f32; 2]>)))
            .collect();
        if measured.is_empty() {
            return;
        }
        layout.for_each_content_size(|id, mut size| {
            let Some((vertical, observed)) = measured.get_mut(&id) else {
                return;
            };
            let zoom = self.effective_zoom(id) as f32;
            size = size.map(|px| px / zoom);
            if *vertical {
                size.swap(0, 1);
            }
            // CSSWG #7598: stitch fragments together along the block axis.
            *observed =
                Some(observed.map_or(size, |prior| [prior[0].max(size[0]), prior[1] + size[1]]));
        });
        for (id, (_, size)) in measured {
            if let Some(size) = size
                && let Some(entry) = state.entries.get_mut(&id)
            {
                entry.size = [0, 1].map(|axis| entry.auto[axis].then_some(size[axis]));
            }
        }
    }
}
