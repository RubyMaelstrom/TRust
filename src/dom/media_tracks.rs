//! The arena side of HTML's out-of-band text tracks (#sourcing-out-of-band-
//! text-tracks, local whatwg/html e5071a20, 2026-09-04): "when a track
//! element's parent element changes and the new parent is a media element"
//! its text track joins that media element's list of text tracks, and when
//! the old parent was one it leaves the list, each with a queued addtrack or
//! removetrack event, automatic text track selection and the track
//! processing model. A media element's list of text tracks starts with its
//! `track` element children in tree order, which the arena itself holds; so
//! only the parent changes need recording.
//!
//! Every tree operation that changes a node's parent (insertion, removal,
//! replace-all, moves, cloning, parsing, and arena transfers) reports a
//! `track` element entering or leaving an `audio` or `video` element here,
//! in order. Parser-created elements have no wrapper until script touches
//! them, which is why this is native: the platform prelude takes the
//! journal at its next mutation-observer microtask (or at the parser's
//! media element boundaries) and runs the steps the changes call for.

//! HTML #concept-media-load-algorithm uses the same child-list changes
//! for source selection. Its position between two adjacent nodes is
//! represented by the node immediately before it. This takes constant
//! time per mutation, including removal of an in-flight candidate, and
//! visits siblings only while searching for the next candidate.

use super::*;

/// Values sent to the platform's processTrackChanges.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[repr(u8)]
pub(crate) enum Change {
    RemoveTrack,
    AddTrack,
    InsertSource,
    CreatedWithSrc,
    Advance,
    Poster,
    /// HTML #playing-the-media-resource, including pending play()
    /// before a source URL or native decoder exists.
    RemoveMedia,
}

/// HTML #concept-media-load-algorithm, mode children. The candidate
/// can be removed while the resource fetch and the search continue.
#[derive(Clone, Debug, Default)]
pub(super) struct Cursor {
    before: Option<NodeId>,
    candidate: Option<NodeId>,
}

#[derive(Default)]
pub(crate) struct State {
    pub(super) has_media: bool,
    changes: Vec<(NodeId, NodeId, Change)>,
}

impl State {
    pub(super) fn retained_bytes(&self) -> usize {
        self.changes.capacity() * std::mem::size_of::<(NodeId, NodeId, Change)>()
    }

    /// Hand the changes whose media element moves to another arena of the
    /// group (`Dom::transplant_subtree`) to that arena, in order. The others
    /// stay with their media element, whose Realm runs their steps; a track
    /// element among them that moved is still their target.
    pub(super) fn transplant(&mut self, into: &mut State, moved: &FxHashSet<NodeId>) {
        into.has_media |= self.has_media;
        if !self
            .changes
            .iter()
            .any(|(_, media, _)| moved.contains(media))
        {
            return;
        }
        let (gone, kept): (Vec<_>, Vec<_>) = std::mem::take(&mut self.changes)
            .into_iter()
            .partition(|(_, media, _)| moved.contains(media));
        self.changes = kept;
        into.changes.extend(gone);
    }
}

impl Dom {
    fn is_html_element_named(&self, id: NodeId, names: &[&str]) -> bool {
        matches!(&self.nodes[id].data, NodeData::Element { name, .. }
            if name.ns == ns!(html) && names.contains(&&*name.local))
    }

    /// HTML #media-element: an HTML `audio` or `video` element.
    pub(crate) fn is_media_element(&self, id: NodeId) -> bool {
        self.is_valid(id) && self.is_html_element_named(id, &["audio", "video"])
    }

    /// `child` entered (`entered`) or left `parent`'s children.
    pub(super) fn note_track_parent_change(
        &mut self,
        parent: NodeId,
        child: NodeId,
        entered: bool,
    ) {
        // DOM #concept-node-remove runs removing steps for *every*
        // shadow-including descendant. Record the exact elements now:
        // a reaction can move one out of the removed tree before the
        // stable-state pause, and a frame's Document is a separate tree.
        if !entered
            && self.media_tracks.has_media
            && self.inline_media
            && self.is_connected(parent)
            && matches!(self.nodes[child].data, NodeData::Element { .. })
        {
            let mut removed = Vec::new();
            self.visit_html_subtree(child, false, |id, name| {
                if matches!(name, "video" | "audio") {
                    removed.push((id, id, Change::RemoveMedia));
                }
                true
            });
            self.media_tracks.changes.extend(removed);
        }
        if !self.is_html_element_named(parent, &["audio", "video"]) {
            return;
        }
        let track = self.is_html_element_named(child, &["track"]);
        if track {
            let kind = if entered {
                Change::AddTrack
            } else {
                Change::RemoveTrack
            };
            self.media_tracks.changes.push((child, parent, kind));
        }
        if !entered {
            return;
        }
        if self.is_html_element_named(child, &["source"]) && self.attr(parent, "src").is_none() {
            self.media_tracks
                .changes
                .push((child, parent, Change::InsertSource));
        } else if self
            .media_cursor(parent)
            .is_some_and(|p| p.before == self.nodes[child].prev_sibling)
        {
            self.media_tracks
                .changes
                .push((child, parent, Change::Advance));
        }
    }

    pub(super) fn note_created_media(&mut self, id: NodeId) {
        if self.is_html_element_named(id, &["video"]) && self.attr(id, "poster").is_some() {
            self.media_tracks.changes.push((id, id, Change::Poster));
        }
        if self.is_html_element_named(id, &["audio", "video"]) && self.attr(id, "src").is_some() {
            self.media_tracks
                .changes
                .push((id, id, Change::CreatedWithSrc));
        }
    }

    fn media_cursor(&self, media: NodeId) -> Option<&Cursor> {
        self.element_states.get(&media)?.media_cursor.as_deref()
    }

    /// Called before the old sibling information is discarded. A move
    /// within the same parent keeps the candidate but still shifts the
    /// boundary if the preceding sibling moved.
    pub(super) fn media_child_left(
        &mut self,
        parent: NodeId,
        child: NodeId,
        previous: Option<NodeId>,
        same_parent: bool,
    ) {
        if !self.is_html_element_named(parent, &["audio", "video"]) {
            return;
        }
        let Some(cursor) = self
            .element_states
            .get_mut(&parent)
            .and_then(|s| s.media_cursor.as_deref_mut())
        else {
            return;
        };
        if cursor.before == Some(child) {
            cursor.before = previous;
        }
        if !same_parent && cursor.candidate == Some(child) {
            cursor.candidate = None;
        }
    }

    pub(crate) fn reset_media_cursor(&mut self, media: NodeId) {
        if let Some(s) = self.element_states.get_mut(&media) {
            s.media_cursor = None;
        }
    }
    pub(crate) fn media_candidate(&self, media: NodeId) -> Option<NodeId> {
        self.media_cursor(media)?.candidate
    }
    pub(crate) fn after_media_pointer(&self, media: NodeId) -> Option<NodeId> {
        match self.media_cursor(media)?.before {
            Some(node) => self.nodes[node].next_sibling,
            None => self.nodes[media].first_child,
        }
    }

    pub(crate) fn next_media_candidate(&mut self, media: NodeId, first: bool) -> Option<NodeId> {
        let mut node = if first {
            self.nodes[media].first_child
        } else {
            self.after_media_pointer(media)
        };
        let mut before = None;
        while let Some(id) = node {
            before = Some(id);
            if self.is_html_element_named(id, &["source"]) {
                break;
            }
            node = self.nodes[id].next_sibling;
        }
        if first && node.is_none() {
            self.reset_media_cursor(media);
            return None;
        }
        let cursor = self
            .element_states
            .entry(media)
            .or_default()
            .media_cursor
            .get_or_insert_with(Default::default);
        if before.is_some() {
            cursor.before = before;
        }
        cursor.candidate = node;
        node
    }

    /// Whether any media child change awaits the platform.
    pub(crate) fn has_track_changes(&self) -> bool {
        !self.media_tracks.changes.is_empty()
    }

    /// Take the recorded media child changes, in order.
    pub(crate) fn take_track_changes(&mut self) -> Vec<(NodeId, NodeId, Change)> {
        std::mem::take(&mut self.media_tracks.changes)
    }

    /// Return changes another Window Realm of this arena takes, ahead of
    /// any recorded since they were taken.
    pub(crate) fn restore_track_changes(&mut self, mut changes: Vec<(NodeId, NodeId, Change)>) {
        changes.append(&mut self.media_tracks.changes);
        self.media_tracks.changes = changes;
    }

    /// The pending changes keep their nodes until the platform takes them,
    /// as a queued task keeps its target.
    pub(super) fn visit_track_change_roots(&self, visit: &mut impl FnMut(NodeId)) {
        for &(track, media, _) in &self.media_tracks.changes {
            visit(track);
            visit(media);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn media_source_pointer_survives_insert_remove_move_and_replace_all() {
        let mut dom = Dom::parse_document(
            "<video id=v><source id=a>text<source id=b><source id=c></video><audio id=u></audio>",
        );
        let [v, u, a, b, c] = ["v", "u", "a", "b", "c"].map(|id| dom.get_by_id(id).unwrap());
        assert_eq!(dom.next_media_candidate(v, true), Some(a));
        let earlier = dom.create_element("source");
        dom.insert_before(v, earlier, Some(a));
        let inserted = dom.create_element("source");
        let right = dom.node(a).next_sibling;
        dom.insert_before(v, inserted, right);
        assert_eq!(dom.next_media_candidate(v, false), Some(inserted));
        dom.detach(inserted);
        assert_eq!(dom.media_candidate(v), None);
        assert_eq!(dom.next_media_candidate(v, false), Some(b));
        dom.move_before(b, u, None).unwrap();
        assert_eq!(dom.media_candidate(v), None);
        assert_eq!(dom.next_media_candidate(v, false), Some(c));
        assert_eq!(dom.next_media_candidate(v, false), None);
        dom.move_before(a, v, None).unwrap();
        assert_eq!(dom.next_media_candidate(v, false), Some(a));
        let replacement = dom.create_element("source");
        dom.replace_all_children(v, vec![replacement]);
        assert_eq!(dom.media_candidate(v), None);
        assert_eq!(dom.next_media_candidate(v, false), Some(replacement));
    }

    #[test]
    fn track_parent_changes_are_journaled_in_order() {
        // HTML #sourcing-out-of-band-text-tracks: parsing, insertion, a
        // move and removal each change a track element's parent.
        let mut dom = Dom::parse_document(
            "<video id=v><track id=t1></video><audio id=a></audio><div id=d></div>",
        );
        let video = dom.get_by_id("v").unwrap();
        let audio = dom.get_by_id("a").unwrap();
        let div = dom.get_by_id("d").unwrap();
        let t1 = dom.get_by_id("t1").unwrap();
        assert_eq!(
            dom.take_track_changes(),
            vec![(t1, video, Change::AddTrack)]
        );
        dom.append(audio, t1);
        assert_eq!(
            dom.take_track_changes(),
            vec![
                (t1, video, Change::RemoveTrack),
                (t1, audio, Change::AddTrack)
            ]
        );
        dom.append(div, t1);
        assert_eq!(
            dom.take_track_changes(),
            vec![(t1, audio, Change::RemoveTrack)]
        );
        // A track in any other parent, and other children of media
        // elements, are not text tracks of a media element.
        let source = dom.create_element("source");
        dom.append(video, source);
        dom.detach(t1);
        assert_eq!(
            dom.take_track_changes(),
            vec![(source, video, Change::InsertSource)]
        );
        let t2 = dom.create_element("track");
        dom.append(video, t2);
        dom.replace_all_children(video, Vec::new());
        assert_eq!(
            dom.take_track_changes(),
            vec![
                (t2, video, Change::AddTrack),
                (t2, video, Change::RemoveTrack)
            ]
        );
    }
}
