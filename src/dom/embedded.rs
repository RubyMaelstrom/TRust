//! HTML #the-object-element, #the-embed-element and #navigable-container.
//! Keep an element's resource separate from its author DOM. Parent-owned
//! fallback nodes survive every image/document transition. A child Document
//! uses the same presentation edge as an iframe, with a separate tree scope.

use super::{Dom, NodeId, StyleView};

impl StyleView<'_> {
    pub(super) fn is_child_viewport(&self, node: NodeId) -> bool {
        match self.tag_name(node) {
            Some("iframe" | "frame") => true,
            Some("object" | "embed") => self.frame_document(node).is_some(),
            _ => false,
        }
    }
}

pub(super) struct NavigationImage {
    pub(super) source: String,
    pending: Option<std::sync::Arc<crate::page_images::FetchedImage>>,
}

impl Dom {
    /// HTML #read-media. The main resource is the navigation response,
    /// already fetched. Hand it to this host's first request only. The
    /// remaining marker lets layout paint that request under the new
    /// CSP, which still applies to subsequent and author-created images.
    pub(crate) fn restore_navigation_image(&mut self, url: &url::Url) {
        let host = self.descendants(self.document()).find(|&id| {
            self.tag_name(id) == Some("img") && self.attr(id, "src") == Some(url.as_str())
        });
        if let Some(node) = host {
            self.properties.navigation_images.insert(
                node,
                NavigationImage {
                    source: url.to_string(),
                    pending: None,
                },
            );
        }
    }

    pub(crate) fn install_navigation_image(
        &mut self,
        node: NodeId,
        source: String,
        image: std::sync::Arc<crate::page_images::FetchedImage>,
    ) {
        self.properties.navigation_images.insert(
            node,
            NavigationImage {
                source,
                pending: Some(image),
            },
        );
    }

    pub(crate) fn take_navigation_image(
        &mut self,
        node: NodeId,
        source: &str,
    ) -> Option<std::sync::Arc<crate::page_images::FetchedImage>> {
        let image = self.properties.navigation_images.get_mut(&node)?;
        if image.source == source && image.pending.is_some() {
            return image.pending.take();
        }
        // Even assigning the same URL again starts a new request. No
        // subsequent load is exempt from the document's policy.
        self.properties.navigation_images.remove(&node);
        None
    }

    pub(crate) fn permits_img_request(&self, node: NodeId, source: &str) -> bool {
        self.image_permitted(node, source)
            || self
                .properties
                .navigation_images
                .get(&node)
                .is_some_and(|image| image.source == source)
    }

    pub(crate) fn is_child_viewport(&self, node: NodeId) -> bool {
        self.style_view().is_child_viewport(node)
    }

    pub(crate) fn embedded_image(&self, node: NodeId) -> Option<(&str, (u32, u32))> {
        let (source, size) = self.properties.embedded_images.get(&node)?;
        Some((source, *size))
    }

    pub(crate) fn set_embedded_image(&mut self, node: NodeId, image: Option<(String, (u32, u32))>) {
        match image {
            Some(image) => {
                self.properties.embedded_images.insert(node, image);
            }
            None if self.properties.embedded_images.remove(&node).is_none() => return,
            None => {}
        }
        // Changing between fallback and a replaced box changes formatting
        // structure, even if both happen to have identical external sizes.
        self.invalidate_layout_paths([node]);
        self.image_changed(node);
    }

    pub(crate) fn suppressed_embed(&self, node: NodeId) -> bool {
        let mut parent = self.node(node).parent;
        while let Some(id) = parent {
            if matches!(self.node(id).data, super::NodeData::Document) {
                break;
            }
            if self.is_html_element(id) {
                match self.tag_name(id) {
                    Some("audio" | "video") => return true,
                    Some("object")
                        if self.embedded_image(id).is_some()
                            || self.frame_document(id).is_some() =>
                    {
                        return true;
                    }
                    _ => {}
                }
            }
            parent = self.node(id).parent;
        }
        false
    }

    /// HTML #being-rendered. Neither offscreen placement, transparent paint
    /// nor visibility:hidden prevents creation of an associated CSS box.
    pub(crate) fn embedded_rendered(&self, node: NodeId) -> bool {
        self.is_connected(node)
            && self.is_html_element(node)
            && matches!(self.tag_name(node), Some("object" | "embed"))
            && !self.suppressed_embed(node)
            && self.generates_principal_box(node)
            && !self.omitted_from_flat_box_tree(node)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn image_document_supplies_one_request_without_loosening_the_new_policy() {
        use crate::http::embedding::ContentPolicy;
        let url = url::Url::parse("https://example.org/photo").unwrap();
        let mut dom = Dom::parse_document("<img id=host src=photo><img id=other src=photo>");
        let document = dom.document();
        dom.update_document_url(document, url.clone());
        dom.add_content_policies(
            document,
            vec![ContentPolicy::meta("img-src 'none'").unwrap()],
        );
        let node = dom.get_by_id("host").unwrap();
        let other = dom.get_by_id("other").unwrap();
        let image = std::sync::Arc::new(crate::page_images::FetchedImage::new(
            200,
            crate::img::red_png().into(),
            vec![url.clone()],
            None,
        ));
        dom.install_navigation_image(node, url.to_string(), image.clone());
        assert!(!dom.permits_img_request(other, url.as_str()));
        assert!(!dom.permits_img_request(node, "https://example.org/different"));
        assert!(!dom.image_permitted(node, url.as_str()));
        let supplied = dom.take_navigation_image(node, url.as_str()).unwrap();
        assert!(std::sync::Arc::ptr_eq(&image, &supplied));
        assert!(dom.permits_img_request(node, url.as_str()));
        // A new request to the very same URL no longer has an override.
        assert!(dom.take_navigation_image(node, url.as_str()).is_none());
        assert!(!dom.permits_img_request(node, url.as_str()));
        dom.install_navigation_image(node, url.to_string(), image);
        assert!(
            dom.take_navigation_image(node, "https://example.org/new")
                .is_none()
        );
        assert!(dom.take_navigation_image(node, url.as_str()).is_none());
    }

    #[test]
    fn embedded_document_survives_fallback_edits_and_is_absent_from_markup() {
        let mut dom = Dom::parse_document(r#"<object id=o><b>Fallback</b></object>"#);
        let object = dom.get_by_id("o").unwrap();
        let body = dom
            .install_frame_document(object, "<p>Child</p>", "https://child.test")
            .unwrap();
        let document = dom.frame_document(object).unwrap();
        assert_eq!(dom.inner_html(object), "<b>Fallback</b>");
        assert!(!dom.serialize_js(object).contains("Child"));
        assert_eq!(dom.text_content(body), "Child");
        let text = dom.create_text("Updated");
        dom.replace_all_children(object, vec![text]);
        assert_eq!(dom.frame_document(object), Some(document));
        assert_eq!(dom.inner_html(object), "Updated");
        assert_eq!(dom.child_collection_len(object, false), 1);
        assert_eq!(dom.text_content(body), "Child");
    }

    #[test]
    fn embedded_object_switches_resources_without_adopting_its_fallback() {
        let mut dom = Dom::parse_document(
            r#"<object id=o data="x">
            <p id=p>fallback <embed id=e src=y></p></object>
            <audio><embed id=a src=z></audio><div style="display:none"><object id=h data=x></object></div>"#,
        );
        let [object, para, nested, media, hidden] =
            ["o", "p", "e", "a", "h"].map(|s| dom.get_by_id(s).unwrap());
        assert!(dom.embedded_rendered(object) && dom.embedded_rendered(nested));
        assert!(!dom.embedded_rendered(media) && !dom.embedded_rendered(hidden));
        dom.set_embedded_image(object, Some(("https://example.com/x".into(), (14, 16))));
        assert!(!dom.embedded_rendered(nested));
        assert!(dom.is_connected(para));
        dom.set_embedded_image(object, None);
        let body = dom
            .install_frame_document(object, "<body>Child</body>", "https://example.com/")
            .unwrap();
        assert!(dom.is_child_viewport(object));
        assert_eq!(dom.frame_owner(body), Some(object));
        assert!(dom.scripting_enabled_for(body));
        assert_eq!(dom.text_content(object), "\n            fallback ");
        assert_eq!(dom.text_content(body), "Child");
        assert_eq!(dom.frame_owner(para), None);
        assert_eq!(dom.node(para).parent, Some(object));
        assert!(!dom.embedded_rendered(nested));
        dom.detach(dom.frame_document(object).unwrap());
        assert!(dom.embedded_rendered(nested));
        assert!(!dom.is_child_viewport(object));
    }
}
