//! Used content visibility (CSS Containment 2 #content-visibility and
//! #skips-its-contents). The container keeps its own CSS box. Skipped
//! descendants remain measurable when an API explicitly requests layout.

use super::*;

type Revision = (u64, u64, u64);

#[derive(Default)]
pub(super) struct State {
    pub(super) auto: FxHashMap<NodeId, Auto>,
    participation: std::cell::Cell<Option<(Revision, bool)>>,
    auto_participation: std::cell::Cell<Option<(Revision, bool)>>,
    ancestors: RefCell<(Option<Revision>, FxHashMap<NodeId, u8>)>,
    focus_change_pending: bool,
}

#[derive(Default)]
pub(super) struct Auto {
    pub(super) skipped: Option<bool>,
    /// Last viewport sample. Noninitial samples affect rendering on the
    /// subsequent rendering opportunity (CSS Containment 2 #cv-notes).
    near: Option<bool>,
}

const HIDDEN: u8 = 1;
const AUTO: u8 = 2;

pub(super) fn declaration_may_be_auto(value: &str) -> bool {
    let value = value.trim();
    !["hidden", "visible", "initial", "unset"]
        .iter()
        .any(|keyword| value.eq_ignore_ascii_case(keyword))
}

fn may_declare_content_visibility(text: &str) -> bool {
    text.as_bytes().contains(&b'\\')
        || text
            .as_bytes()
            .windows(18)
            .any(|word| word.eq_ignore_ascii_case(b"content-visibility"))
}

impl State {
    pub(super) fn retained_bytes(&self) -> usize {
        self.auto.capacity() * std::mem::size_of::<(NodeId, Auto)>()
            + self.ancestors.borrow().1.capacity() * std::mem::size_of::<(NodeId, u8)>()
    }

    pub(super) fn forget(&mut self, id: NodeId) {
        self.auto.remove(&id);
        self.ancestors.get_mut().1.remove(&id);
    }
}

impl Dom {
    pub(crate) fn content_visibility_may_be_declared_in(source: &str) -> bool {
        may_declare_content_visibility(source)
    }

    fn content_visibility_revision(&self) -> Revision {
        (
            self.epoch(),
            self.style_value_epoch,
            self.layout_presentation_epoch,
        )
    }

    /// Both stylesheet and inline declarations participate. The document-wide
    /// negative result avoids walking flat-tree ancestors for each paint/hit.
    pub(crate) fn may_have_content_visibility(&self) -> bool {
        let cache = &self.content_visibility.participation;
        if let Some((revision, found)) = cache.get()
            && revision == self.content_visibility_revision()
        {
            return found;
        }
        let found = self.style_index().has_content_visibility
            || self.animations.supplies_content_visibility()
            || self.nodes.iter().any(|node| {
                matches!(&node.data, NodeData::Element { attrs, .. } if attrs.iter().any(|attr| {
                    &*attr.name.local == "style" && may_declare_content_visibility(&attr.value)
                }))
            });
        cache.set(Some((self.content_visibility_revision(), found)));
        found
    }

    /// Literal hidden/visible declarations never need viewport sampling.
    /// Keep substitution and animation sources conservative.
    pub(crate) fn may_have_auto_content_visibility(&self) -> bool {
        if !self.may_have_content_visibility() {
            return false;
        }
        let cache = &self.content_visibility.auto_participation;
        let revision = self.content_visibility_revision();
        if let Some((at, found)) = cache.get()
            && at == revision
        {
            return found;
        }
        let found = self.style_index().has_auto_content_visibility
            || self.animations.supplies_content_visibility()
            || self.nodes.iter().any(|node| {
                matches!(&node.data, NodeData::Element { attrs, .. } if attrs.iter().any(|attr| {
                    &*attr.name.local == "style" && may_declare_content_visibility(&attr.value)
                        && parse_declaration_block(&attr.value, false).into_iter()
                            .any(|(key, value, _)| key == "content-visibility" && declaration_may_be_auto(&value))
                }))
            });
        cache.set(Some((revision, found)));
        found
    }

    pub(crate) fn auto_content_state(&self, id: NodeId) -> Option<bool> {
        self.content_visibility.auto.get(&id)?.skipped
    }

    pub(crate) fn auto_content_proximity(&self, id: NodeId) -> Option<bool> {
        self.content_visibility.auto.get(&id)?.near
    }

    pub(crate) fn record_auto_content_proximity(&mut self, id: NodeId, near: bool) {
        self.content_visibility.auto.entry(id).or_default().near = Some(near);
    }

    pub(crate) fn tracked_auto_content_nodes(&self) -> impl Iterator<Item = NodeId> + '_ {
        self.content_visibility.auto.keys().copied()
    }

    pub(super) fn note_auto_content_focus_change(
        &mut self,
        previous: Option<NodeId>,
        current: Option<NodeId>,
    ) {
        if self.content_visibility.auto.is_empty() || self.content_visibility.focus_change_pending {
            return;
        }
        for target in previous.into_iter().chain(current) {
            let mut ancestors = std::iter::successors(Some(target), |&node| self.parent_flat(node));
            if ancestors.any(|node| {
                self.content_visibility
                    .auto
                    .get(&node)
                    .is_some_and(|auto| auto.near != Some(true))
            }) {
                self.content_visibility.focus_change_pending = true;
                return;
            }
        }
    }

    pub(crate) fn take_auto_content_focus_change(&mut self) -> bool {
        std::mem::take(&mut self.content_visibility.focus_change_pending)
    }

    /// The style or connection change already invalidated layout. Discard
    /// the observation without registering another transition to "skipped".
    pub(crate) fn reset_auto_content_observation(&mut self, id: NodeId) {
        self.content_visibility.auto.remove(&id);
    }

    pub(crate) fn reset_auto_content_observations(&mut self) {
        self.content_visibility.auto.clear();
    }

    /// CSS Containment 2 #proximity-to-the-viewport: disconnecting an auto
    /// element resets its observation, even if it is reinserted this turn.
    pub(super) fn reset_auto_content_subtree_observations(&mut self, root: NodeId) {
        if self.content_visibility.auto.is_empty() {
            return;
        }
        let mut auto = std::mem::take(&mut self.content_visibility.auto);
        self.visit_shadow_including_subtree(root, |id| {
            auto.remove(&id);
            !auto.is_empty()
        });
        self.content_visibility.auto = auto;
    }

    pub(crate) fn set_auto_content_state(&mut self, id: NodeId, skipped: Option<bool>) -> bool {
        let old = match skipped {
            Some(value) => self
                .content_visibility
                .auto
                .entry(id)
                .or_default()
                .skipped
                .replace(value),
            None => self
                .content_visibility
                .auto
                .remove(&id)
                .and_then(|state| state.skipped),
        };
        if old == skipped {
            return false;
        }
        // Until its initial viewport determination an auto element is not
        // currently relevant. A change of used containment can affect all
        // ancestors' geometry as well as descendant paint and generated text.
        if old.unwrap_or(true) != skipped.unwrap_or(true) {
            self.layout_presentation_epoch = self.layout_presentation_epoch.wrapping_add(1);
            self.paint_journal.note(id);
            self.invalidate_layout_paths([id]);
            self.record_local_geometry_dirty(id, DirtyKind::Attr);
            self.dirty_nodes.push((id, DirtyKind::Attr));
            self.dirty = true;
        }
        true
    }

    pub(crate) fn auto_content_visibility(&self, id: NodeId) -> bool {
        self.tag_name(id).is_some()
            && self
                .computed_value_resolved(id, "content-visibility")
                .as_deref()
                == Some("auto")
            && crate::layout2::Containment::content_visibility_applies(self, id)
    }

    pub(crate) fn used_containment(&self, id: NodeId) -> crate::layout2::Containment {
        crate::layout2::Containment::for_element(self, id)
    }

    fn own_skipped_contents(&self, id: NodeId) -> u8 {
        if self.tag_name(id).is_none() {
            return 0;
        }
        let flag = match self
            .computed_value_resolved(id, "content-visibility")
            .as_deref()
        {
            Some("hidden") => HIDDEN,
            Some("auto") if self.auto_content_state(id).unwrap_or(true) => AUTO,
            _ => return 0,
        };
        if crate::layout2::Containment::content_visibility_applies(self, id) {
            flag
        } else {
            0
        }
    }

    pub(crate) fn skips_contents(&self, id: NodeId) -> bool {
        self.may_have_content_visibility() && self.own_skipped_contents(id) != 0
    }

    fn skipped_ancestor_flags(&self, id: NodeId) -> u8 {
        if !self.is_valid(id) || !self.may_have_content_visibility() {
            return 0;
        }
        let cache = &self.content_visibility.ancestors;
        let revision = self.content_visibility_revision();
        {
            let mut cache = cache.borrow_mut();
            if cache.0 != Some(revision) {
                cache.1.clear();
                cache.0 = Some(revision);
            }
        }
        // Cache the inclusive flag on each ancestor. Siblings share this
        // lookup, including when the parent has the initial visible value.
        let mut next = self.parent_flat(id);
        let mut path = Vec::new();
        let mut flags = 0;
        while let Some(node) = next {
            if let Some(value) = cache.borrow().1.get(&node) {
                flags = *value;
                break;
            }
            path.push(node);
            next = self.parent_flat(node);
        }
        for node in path.into_iter().rev() {
            flags |= self.own_skipped_contents(node);
            cache.borrow_mut().1.insert(node, flags);
        }
        flags
    }

    pub(crate) fn inside_hidden_contents(&self, id: NodeId) -> bool {
        self.skipped_ancestor_flags(id) & HIDDEN != 0
    }

    pub(crate) fn inside_skipped_contents(&self, id: NodeId) -> bool {
        self.skipped_ancestor_flags(id) != 0
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn content_visibility_skips_only_eligible_principal_boxes_and_their_contents() {
        let mut dom = Dom::parse_document(
            r#"<style>
          #box, #inline, #cell, #transparent { content-visibility:hidden }
          #auto { content-visibility:auto }
        </style>
        <div id=box><b id=child>hidden text</b></div><span id=inline><b id=shown>a</b></span>
        <div id=transparent style="display:contents"><b id=hoisted>b</b></div>
        <table><tr><td id=cell><i id=table-content>c</i></td></tr></table>
        <div id=auto><b id=auto-content>d</b></div>"#,
        );
        let id = |name| dom.get_by_id(name).unwrap();
        let (
            box_,
            child,
            inline,
            shown,
            transparent,
            hoisted,
            cell,
            table_content,
            auto,
            auto_content,
        ) = (
            id("box"),
            id("child"),
            id("inline"),
            id("shown"),
            id("transparent"),
            id("hoisted"),
            id("cell"),
            id("table-content"),
            id("auto"),
            id("auto-content"),
        );
        assert!(dom.skips_contents(box_));
        assert!(!dom.inside_hidden_contents(box_));
        assert!(dom.inside_hidden_contents(child));
        for element in [inline, transparent, cell] {
            assert!(!dom.skips_contents(element));
        }
        for element in [shown, hoisted, table_content] {
            assert!(!dom.inside_skipped_contents(element));
        }
        let used = dom.used_containment(box_);
        assert!(used.style && used.paint && used.layout && used.size == 2);
        assert_eq!(
            dom.computed_value_resolved(box_, "contain")
                .as_deref()
                .unwrap_or("none"),
            "none"
        );
        assert!(dom.inside_skipped_contents(auto_content));
        assert!(!dom.inside_hidden_contents(auto_content));
        assert!(dom.set_auto_content_state(auto, Some(false)));
        assert!(!dom.inside_skipped_contents(auto_content));
        let used = dom.used_containment(auto);
        assert!(used.layout && used.style && used.paint && used.size == 0);
        assert!(!dom.set_auto_content_state(auto, Some(false)));
        dom.set_attr(box_, "style", "content-visibility: visible");
        assert!(!dom.inside_hidden_contents(child));
    }

    #[test]
    fn content_visibility_applies_to_blockified_items_and_outer_svg() {
        let dom = Dom::parse_document(
            r#"<style>.skip {content-visibility:hidden}</style>
            <div style="display:flex"><span style="display:contents"><span class=skip id=flex></span></span></div>
            <span class=skip id=abs style="position:absolute"></span>
            <svg class=skip id=outer><g class=skip id=inner style="display:block"></g></svg>"#,
        );
        for name in ["flex", "abs", "outer"] {
            let id = dom.get_by_id(name).unwrap();
            assert!(dom.skips_contents(id), "{name}");
            assert_eq!(dom.used_containment(id).size, 2, "{name}");
        }
        assert!(!dom.skips_contents(dom.get_by_id("inner").unwrap()));
    }

    #[test]
    fn equal_styles_with_different_viewport_relevance_keep_their_used_size() {
        use crate::layout2::{BoxStyle, value::Vp};
        let mut dom = Dom::parse_document(
            "<style>p {content-visibility:auto}</style><p id=a>x</p><p id=b>y</p>",
        );
        let a = dom.get_by_id("a").unwrap();
        let b = dom.get_by_id("b").unwrap();
        let vp = Vp { w: 400., h: 300. };
        assert!(BoxStyle::of(&dom, a, vp).skips_contents);
        dom.set_auto_content_state(a, Some(false));
        for _ in 0..2 {
            assert_eq!(BoxStyle::of(&dom, a, vp).size_container, 0);
            assert_eq!(BoxStyle::of(&dom, b, vp).size_container, 2);
        }
        dom.set_auto_content_state(b, Some(false));
        assert!(!BoxStyle::of(&dom, b, vp).skips_contents);
    }

    #[test]
    fn content_visibility_inline_participation_follows_changes_and_reparenting() {
        let mut dom =
            Dom::parse_document("<main id=m><div id=scope></div><p id=p>sample</p></main>");
        let scope = dom.get_by_id("scope").unwrap();
        let paragraph = dom.get_by_id("p").unwrap();
        assert!(!dom.may_have_content_visibility());
        assert!(!dom.may_have_auto_content_visibility());
        dom.set_attr(scope, "style", "CONTENT-VISIBILITY: hidden");
        assert!(dom.may_have_content_visibility());
        assert!(!dom.may_have_auto_content_visibility());
        assert!(dom.skips_contents(scope));
        assert!(!dom.inside_skipped_contents(paragraph));
        dom.append(scope, paragraph);
        assert!(dom.inside_hidden_contents(paragraph));
        dom.remove_attr(scope, "style");
        assert!(!dom.may_have_content_visibility());
        assert!(!dom.inside_skipped_contents(paragraph));
        dom.set_attr(
            scope,
            "style",
            "--show:auto; content-visibility:var(--show)",
        );
        assert!(dom.may_have_auto_content_visibility());
        assert!(dom.auto_content_visibility(scope));
    }

    #[test]
    fn content_visibility_hidden_only_stylesheet_needs_no_auto_sampling() {
        let dom = Dom::parse_document(
            "<style>p {content-visibility:hidden} b {content-visibility:visible}</style><p>test</p>",
        );
        assert!(dom.may_have_content_visibility());
        assert!(!dom.may_have_auto_content_visibility());
        let dom = Dom::parse_document(
            "<style>p {content-visibility:var(--show,auto)}</style><p>test</p>",
        );
        assert!(dom.may_have_auto_content_visibility());
    }
}
