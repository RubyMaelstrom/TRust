//! Paint Timing #sec-recording-paint-timing and #sec-reporting-paint-timing.
//! A Document reports each containing block's text once, and one record per
//! newly painted image request. The owner and request identities are weak
//! arena keys. Neither a DOM node nor a decoded image is kept alive by this
//! index. Removing a node in a sweep retires its keys.

use super::{Dom, NodeId};

#[derive(Default)]
pub(super) struct PaintedImages {
    document: NodeId,
    epoch: u64,
    // Multiple background layers can contribute requests for one element.
    // Retain only the most recent painted set and additions in this frame.
    requests: Vec<(String, u64)>,
}

impl PaintedImages {
    pub(super) fn retained_bytes(&self) -> usize {
        self.requests.capacity() * std::mem::size_of::<(String, u64)>()
            + self
                .requests
                .iter()
                .map(|(key, _)| key.capacity())
                .sum::<usize>()
    }
}

impl Dom {
    pub(crate) fn begin_paint_timing(&mut self) {
        self.paint_timing_epoch = self.paint_timing_epoch.wrapping_add(1);
    }

    pub(crate) fn first_text_paint(&mut self, node: NodeId, document: NodeId) -> bool {
        self.painted_text.insert(node, document) != Some(document)
    }

    pub(crate) fn first_image_paint(
        &mut self,
        node: NodeId,
        document: NodeId,
        request: &str,
    ) -> bool {
        let epoch = self.paint_timing_epoch;
        let images = self.painted_images.entry(node).or_default();
        if images.document != document {
            images.document = document;
            images.requests.clear();
        } else if images.epoch != epoch {
            images.requests.retain(|&(_, at)| at == images.epoch);
        }
        images.epoch = epoch;
        if let Some((_, at)) = images.requests.iter_mut().find(|(key, _)| key == request) {
            *at = epoch;
            return false;
        }
        images.requests.push((request.to_owned(), epoch));
        true
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn paint_timing_annotations_follow_namespaced_edits_and_parser_attributes() {
        let mut dom = Dom::parse_document("<p id=one elementtiming><p id=two>");
        let a = dom.get_by_id("one").unwrap();
        let b = dom.get_by_id("two").unwrap();
        assert!(dom.element_timing_targets.contains(&a));
        dom.remove_attribute_ns(a, None, "elementtiming");
        assert!(dom.element_timing_targets.is_empty());
        dom.set_attribute_ns(
            b,
            Some("http://example.test"),
            None,
            "elementtiming",
            "foreign",
        );
        assert!(dom.element_timing_targets.is_empty());
        dom.set_attribute_ns(b, None, None, "elementtiming", "local");
        assert!(dom.element_timing_targets.contains(&b));
        dom.remove_attribute_ns(b, None, "elementtiming");
        assert!(dom.element_timing_targets.is_empty());
    }

    #[test]
    fn paint_timing_uses_weak_document_and_request_identity_for_repeated_layers() {
        let mut dom = Dom::new();
        dom.begin_paint_timing();
        assert!(dom.first_text_paint(11, 1));
        assert!(dom.first_image_paint(11, 1, "a"));
        assert!(dom.first_image_paint(11, 1, "b"));
        assert!(!dom.first_image_paint(11, 1, "b"));
        dom.begin_paint_timing();
        assert!(!dom.first_text_paint(11, 1));
        assert!(!dom.first_image_paint(11, 1, "b"));
        assert!(dom.first_image_paint(11, 1, "c"));
        dom.begin_paint_timing();
        assert!(dom.first_image_paint(11, 1, "a"));
        assert!(!dom.first_image_paint(11, 1, "c"));
        assert!(dom.first_text_paint(11, 2));
        assert!(dom.first_image_paint(11, 2, "c"));
        for key in 0..1000 {
            dom.begin_paint_timing();
            assert!(dom.first_image_paint(11, 2, &key.to_string()));
        }
        assert!(dom.painted_images[&11].requests.len() <= 2);
    }
}
