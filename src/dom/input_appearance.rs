//! CSS Forms 1 #stylesheet-checkbox-radio and HTML Rendering
//! #the-input-element-as-a-file-upload-control. The control remains the
//! sole focus, hit-test and form target. The parts have their own CSS boxes.
use super::{ComputeView, Dom, HTML_NAMESPACE, NodeId, PseudoEl, StyleBackend};

impl Dom {
    pub(crate) fn base_checkable(&self, id: NodeId) -> bool {
        ComputeView(self).base_checkable(id)
    }
    pub(crate) fn is_file_input(&self, id: NodeId) -> bool {
        ComputeView(self).is_file_input(id)
    }
}

impl<B: StyleBackend + ?Sized> ComputeView<'_, B> {
    pub(super) fn is_file_input(&self, id: NodeId) -> bool {
        self.tag_name(id) == Some("input")
            && self.namespace_uri(id) == Some(HTML_NAMESPACE)
            && self
                .attr(id, "type")
                .is_some_and(|ty| ty.eq_ignore_ascii_case("file"))
    }

    pub(super) fn base_input(&self, id: NodeId) -> bool {
        self.tag_name(id) == Some("input")
            && self.namespace_uri(id) == Some(HTML_NAMESPACE)
            && self.computed_value_resolved(id, "appearance").as_deref() == Some("base")
    }

    pub(super) fn base_checkable(&self, id: NodeId) -> bool {
        self.tag_name(id) == Some("input")
            && self.attr(id, "type").is_some_and(|ty| {
                ty.eq_ignore_ascii_case("radio")
                    || (ty.eq_ignore_ascii_case("checkbox") && self.attr(id, "switch").is_none())
            })
            && self.base_input(id)
    }

    pub(super) fn checkable_ua(&self, id: NodeId, prop: &str) -> Option<&'static str> {
        let declaration = match prop {
            "align-items" | "justify-content" | "align-content" => "center",
            "width" | "height" => "1em",
            "display" => "inline-flex",
            "border-top-width"
            | "border-right-width"
            | "border-bottom-width"
            | "border-left-width" => "1px",
            "border-top-style"
            | "border-right-style"
            | "border-bottom-style"
            | "border-left-style" => "solid",
            "border-top-left-radius"
            | "border-bottom-left-radius"
            | "border-top-right-radius"
            | "border-bottom-right-radius"
                if self
                    .attr(id, "type")
                    .is_some_and(|v| v.eq_ignore_ascii_case("radio")) =>
            {
                "50%"
            }
            _ => return None,
        };
        self.base_checkable(id).then_some(declaration)
    }

    pub(super) fn checkmark_ua(&self, id: NodeId, prop: &str) -> Option<String> {
        let radio = self
            .attr(id, "type")
            .is_some_and(|ty| ty.eq_ignore_ascii_case("radio"));
        let view = self.style_view();
        let checked = view.checkedness(id);
        let mixed = !radio && view.indeterminate(id);
        Some(
            match prop {
                "content" if radio => "\"\"",
                "content" if mixed => "\"─\" / \"\"",
                "content" => "\"✓\" / \"\"",
                "visibility" if !checked && !mixed => "hidden",
                "background-color" if radio && checked => "currentcolor",
                "width" | "height" if radio && checked => "100%",
                "border-top-left-radius"
                | "border-bottom-left-radius"
                | "border-top-right-radius"
                | "border-bottom-right-radius"
                    if radio && checked =>
                {
                    return self.computed_value_resolved(id, prop);
                }
                // CSS Display #transformations: the inline-block radio mark
                // and inline text checkmark are both flex items by default.
                "display" => match self.effective_display(id).as_deref() {
                    Some("flex" | "inline-flex" | "grid" | "inline-grid") => "block",
                    _ if radio && checked => "inline-block",
                    _ => "inline",
                },
                _ => return None,
            }
            .into(),
        )
    }

    /// CSS Pseudo 4 #file-selector-button-pseudo allows all author
    /// properties. The UA button sits at the end of the inline axis.
    pub(super) fn file_button_ua(&self, id: NodeId, prop: &str) -> Option<String> {
        let base = self.base_input(id);
        Some(
            match prop {
                "display" if base => "inline-flex",
                "display" => "inline-block",
                "appearance" => "auto",
                "box-sizing" => "border-box",
                "text-align" | "align-content" => "center",
                "user-select" => "none",
                "white-space" | "text-wrap-mode" => "nowrap",
                "border-top-style"
                | "border-left-style"
                | "border-bottom-style"
                | "border-right-style" => "solid",
                "border-top-width"
                | "border-left-width"
                | "border-bottom-width"
                | "border-right-width" => "1px",
                "border-top-left-radius"
                | "border-top-right-radius"
                | "border-bottom-left-radius"
                | "border-bottom-right-radius" => "4px",
                "background-color" if !base => "buttonface",
                "color" if !base => "buttontext",
                "border-top-color"
                | "border-left-color"
                | "border-bottom-color"
                | "border-right-color"
                    if !base =>
                {
                    "buttonborder"
                }
                "padding-top" | "padding-bottom" | "padding-right" | "padding-left" => {
                    let sides = self.flow_relative_sides(id, Some(PseudoEl::FileSelectorButton));
                    if sides.inline.contains(&&prop[8..]) {
                        "0.5em"
                    } else {
                        "0.25em"
                    }
                }
                margin
                    if margin.starts_with("margin-")
                        && margin[7..]
                            == *self
                                .flow_relative_sides(id, Some(PseudoEl::FileSelectorButton))
                                .inline[0] =>
                {
                    "0.5em"
                }
                "row-gap" | "column-gap" if base => "0.5em",
                "min-height" | "min-width" if base => "24px",
                _ => return None,
            }
            .into(),
        )
    }
}

// CSS UI 4 #appearance-switching and CSS Forms 1 Appendix A. The latter
// is a proposed UA sheet. Give controls with base appearance transparent
// CSS surfaces and inherited typography. Keep native paint for widget
// types whose internal parts are still supplied by the platform.
impl<B: StyleBackend + ?Sized> ComputeView<'_, B> {
    pub(super) fn css_control(&self, id: NodeId, tag: &str) -> bool {
        self.namespace_uri(id) == Some(HTML_NAMESPACE)
            && self.computed_value_resolved(id, "appearance").as_deref() == Some("base")
            && match tag {
                "button" | "textarea" => true,
                "input" => {
                    !matches!(self.input_type(id).as_str(), "range" | "image" | "hidden")
                        && !(self.attr(id, "switch").is_some()
                            && self
                                .attr(id, "type")
                                .is_some_and(|s| s.eq_ignore_ascii_case("checkbox")))
                }
                _ => false,
            }
    }
    pub(super) fn basic_control_ua(&self, id: NodeId, tag: &str, prop: &str) -> Option<String> {
        if !matches!(
            prop,
            "display"
                | "box-sizing"
                | "user-select"
                | "color"
                | "cursor"
                | "text-align"
                | "min-width"
                | "min-height"
                | "row-gap"
                | "column-gap"
                | "align-items"
                | "border-top-width"
                | "border-right-width"
                | "border-bottom-width"
                | "border-left-width"
                | "border-left-style"
                | "border-top-style"
                | "border-right-style"
                | "border-bottom-style"
                | "padding-left"
                | "padding-right"
                | "padding-top"
                | "padding-bottom"
                | "border-top-left-radius"
                | "border-top-right-radius"
                | "border-bottom-left-radius"
                | "border-bottom-right-radius"
                | "background-color"
        ) || !self.css_control(id, tag)
        {
            return None;
        }
        let ty = if tag == "input" {
            self.input_type(id)
        } else {
            String::new()
        };
        let button =
            tag == "button" || matches!(ty.as_str(), "button" | "color" | "reset" | "submit");
        let text = tag == "textarea"
            || matches!(
                ty.as_str(),
                "text" | "email" | "url" | "tel" | "search" | "password"
            );
        let result = match prop {
            "box-sizing" => "border-box",
            "display" if button => "inline-flex",
            "user-select" if button => "none",
            "text-align" if button => "start",
            "row-gap" | "column-gap" if button => "0.5em",
            "cursor" if text => "text",
            "color" if button && self.style_view().actually_disabled(id, tag) => {
                "color-mix(in oklab, currentcolor 50%, transparent)"
            }
            "background-color" if button && !self.style_view().actually_disabled(id, tag) => {
                let view = self.style_view();
                if view.matches_active(id) {
                    "color-mix(in oklab, currentcolor 20%, transparent)"
                } else if view.state.hover_chain.contains(&id) {
                    "color-mix(in oklab, currentcolor 10%, transparent)"
                } else {
                    return None;
                }
            }
            "border-top-width"
            | "border-left-width"
            | "border-right-width"
            | "border-bottom-width"
                if ty != "file" =>
            {
                "1px"
            }
            "border-top-style"
            | "border-left-style"
            | "border-right-style"
            | "border-bottom-style"
                if ty != "file" =>
            {
                "solid"
            }
            "border-top-left-radius"
            | "border-bottom-left-radius"
            | "border-top-right-radius"
            | "border-bottom-right-radius"
                if button || text =>
            {
                "4px"
            }
            "padding-left" | "padding-right" | "padding-top" | "padding-bottom"
                if button && ty != "color" =>
            {
                if self
                    .flow_relative_sides(id, None)
                    .inline
                    .contains(&&prop[8..])
                {
                    "0.5em"
                } else {
                    "0.25em"
                }
            }
            "min-width" | "min-height" if button => {
                if self.flow_relative_sides(id, None).horizontal == (prop == "min-width") {
                    "24px"
                } else {
                    return Some(super::cssom::css_px(self.line_height_px(id, None).max(24.)));
                }
            }
            _ => return None,
        };
        Some(result.into())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn base_checkable_visibility_follows_dirty_and_indeterminate_state() {
        let mut dom = Dom::parse_document(
            r#"<style>
            input {appearance:base}
            #radio {font-size:30px}
            </style>
            <input id=box type=checkbox><input id=radio type=radio>
            <input id=plain type=checkbox style="appearance:auto"><input id=switch type=checkbox switch>"#,
        );
        let mark = PseudoEl::Checkmark;
        let read = |dom: &Dom, id, name: &str| dom.cssom_pseudo_resolved_value(id, mark, name);
        let c = dom.get_by_id("box").unwrap();
        let r = dom.get_by_id("radio").unwrap();
        assert_eq!(
            dom.cssom_resolved_value(c, "font-size").as_deref(),
            Some("24px")
        );
        assert_eq!(dom.effective_display(r).as_deref(), Some("inline-flex"));
        for id in [c, r] {
            assert_eq!(read(&dom, id, "visibility").as_deref(), Some("hidden"));
            assert!(dom.pseudo_generated(id, mark));
            dom.set_checkedness(id, true, Some(true));
            assert_eq!(read(&dom, id, "visibility").as_deref(), Some("visible"));
        }
        assert_eq!(read(&dom, r, "width").as_deref(), Some("100%"));
        assert_eq!(dom.pseudo_content(c, mark).as_deref(), Some("✓"));
        dom.set_checkedness(c, false, None);
        dom.set_indeterminate(c, true);
        assert_eq!(read(&dom, c, "visibility").as_deref(), Some("visible"));
        assert_eq!(dom.pseudo_content(c, mark).as_deref(), Some("─"));
        for name in ["plain", "switch"] {
            let id = dom.get_by_id(name).unwrap();
            assert!(!dom.pseudo_generated(id, mark));
            assert_eq!(read(&dom, id, "content"), None);
        }
        dom.set_attr(r, "type", "text");
        assert!(!dom.pseudo_generated(r, mark));
    }

    #[test]
    fn file_selector_button_inherits_and_follows_type_changes() {
        let mut dom = Dom::parse_document(
            r#"
            <style>input {background:green}input::file-selector-button {color:green;background-color:inherit}</style>
            <input id=upload type=file>"#,
        );
        let id = dom.get_by_id("upload").unwrap();
        let button = PseudoEl::FileSelectorButton;
        assert!(dom.pseudo_generated(id, button));
        for name in ["color", "background-color"] {
            assert_eq!(
                dom.cssom_pseudo_resolved_value(id, button, name).as_deref(),
                Some("rgb(0, 128, 0)")
            );
        }
        dom.set_attr(id, "type", "text");
        assert!(!dom.pseudo_generated(id, button));
        dom.set_attr(id, "type", "file");
        assert!(dom.pseudo_generated(id, button));
    }
}
