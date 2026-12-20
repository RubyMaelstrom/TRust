//! HTML Rendering #the-select-element-2 and CSS Forms 1 #pickers.
//! The select and its popover compute appearance independently. A native
//! popup is still possible with a custom button. A list box has no popup.
//! These decisions belong to the computed style, including during parallel
//! style resolution, and never modify the author's DOM.

use super::{ComputeView, Dom, HTML_NAMESPACE, NodeId, PseudoEl, StyleBackend, cssom};

pub(super) const ICON: &str = "counter(fake-counter-name, disclosure-open)";

fn base(value: Option<String>) -> bool {
    value.as_deref().is_some_and(|s| {
        let s = s.trim();
        s.eq_ignore_ascii_case("base") || s.eq_ignore_ascii_case("base-select")
    })
}

impl super::StyleView<'_> {
    /// HTML #the-button-element. Text and comments do not consume the
    /// first element slot. Being inert is independent of appearance.
    pub(super) fn inert_select_button(&self, node: NodeId) -> bool {
        self.tag_name(node) == Some("button")
            && self.namespace_uri(node) == Some(HTML_NAMESPACE)
            && self.nodes.parent(node).is_some_and(|parent| {
                self.tag_name(parent) == Some("select")
                    && self.namespace_uri(parent) == Some(HTML_NAMESPACE)
                    && self
                        .child_iter(parent)
                        .find(|&id| self.nodes.is_element(id))
                        == Some(node)
            })
    }
}

impl Dom {
    pub(crate) fn uses_custom_select_ui(&self, id: NodeId) -> bool {
        self.base_select(id)
            && (!ComputeView(self).ua_select_menu(id) || self.custom_select_picker(id))
    }

    pub(crate) fn select_popover_order(&self, select: NodeId) -> Option<usize> {
        self.selects
            .popovers
            .iter()
            .find(|entry| entry.select == select)
            .map(|entry| entry.order)
    }

    pub(crate) fn select_popup_offset(&self, select: NodeId) -> Option<crate::core::CssPoint> {
        self.selects
            .popovers
            .iter()
            .find(|entry| entry.select == select)
            .map(|entry| entry.offset)
    }

    pub(crate) fn set_select_popup_offset(
        &mut self,
        select: NodeId,
        offset: crate::core::CssPoint,
        record: bool,
    ) -> bool {
        let Some(popup) = self
            .selects
            .popovers
            .iter_mut()
            .find(|entry| entry.select == select)
        else {
            return false;
        };
        if popup.offset == offset || !offset.x.is_finite() || !offset.y.is_finite() {
            return false;
        }
        popup.offset = offset;
        self.scroll_epoch = self.scroll_epoch.wrapping_add(1);
        if record {
            self.scroll_changes.push((
                crate::render::picker_scroll_key(select),
                f64::from(offset.y),
                f64::from(offset.x),
            ));
        }
        true
    }

    pub(crate) fn set_select_anchor_shift(&mut self, select: NodeId, shift: crate::core::CssPoint) {
        if let Some(popup) = self
            .selects
            .popovers
            .iter_mut()
            .find(|entry| entry.select == select)
            && shift.x.is_finite()
            && shift.y.is_finite()
            && shift != popup.shift
        {
            popup.shift = shift;
            self.layout_presentation_epoch = self.layout_presentation_epoch.wrapping_add(1);
            self.invalidate_transition_layout(&[select]);
            self.dirty_attributed = false;
            self.mark_presentation_dirty();
        }
    }

    pub(crate) fn select_anchor_shift(&self, select: NodeId) -> crate::core::CssPoint {
        self.selects
            .popovers
            .iter()
            .find(|entry| entry.select == select)
            .map_or_else(Default::default, |entry| entry.shift)
    }

    pub(super) fn record_select_popover(&mut self, select: NodeId, open: bool) {
        if let Some(index) = self
            .selects
            .popovers
            .iter()
            .position(|entry| entry.select == select)
        {
            let old = self.selects.popovers.remove(index);
            if old.offset != Default::default() {
                self.scroll_epoch = self.scroll_epoch.wrapping_add(1);
                self.scroll_changes
                    .push((crate::render::picker_scroll_key(select), 0., 0.));
            }
        }
        if open && self.custom_select_picker(select) {
            self.selects.popovers.push(super::select::Popover {
                select,
                order: self.top_layer.len(),
                ..Default::default()
            });
        }
    }

    pub(super) fn forget_layer_position(&mut self, id: NodeId) {
        if !self.selects.popovers.is_empty()
            && let Some(index) = self.top_layer.iter().position(|&layer| layer == id)
        {
            for entry in &mut self.selects.popovers {
                if entry.order > index {
                    entry.order -= 1;
                }
            }
        }
    }

    /// Whether this direct child is assigned to a rendered UA slot.
    /// Check along the focus path, even when no layout has been requested.
    pub(crate) fn select_child_rendered(&self, select: NodeId, child: NodeId) -> bool {
        self.base_select(select)
            && (!ComputeView(self).ua_select_menu(select)
                || self.select_button(select) == Some(child)
                || (self.style_view().picker_open(select) && self.custom_select_picker(select)))
    }

    pub(crate) fn css_widget_surface(&self, id: NodeId) -> bool {
        match self.tag_name(id) {
            Some("select") => self.base_select(id),
            Some(tag @ ("button" | "input" | "textarea")) => ComputeView(self).css_control(id, tag),
            _ => false,
        }
    }

    pub(crate) fn base_select(&self, id: NodeId) -> bool {
        ComputeView(self).base_select(id)
    }

    pub(crate) fn base_dropdown(&self, id: NodeId) -> bool {
        ComputeView(self).base_dropdown(id)
    }

    pub(crate) fn custom_select_picker(&self, id: NodeId) -> bool {
        ComputeView(self).custom_select_picker(id)
    }

    pub(crate) fn base_select_content(&self, id: NodeId) -> bool {
        ComputeView(self).base_select_content(id)
    }

    pub(crate) fn select_button(&self, select: NodeId) -> Option<NodeId> {
        ComputeView(self).select_button(select)
    }

    /// HTML #clone-selected-option-into-select-button. Only the label is
    /// copied for the fallback text. An explicit <selectedcontent> instead
    /// uses the real cloned descendants maintained by dom::select.
    pub(crate) fn select_button_text(&self, select: NodeId) -> String {
        self.first_selected_option(select)
            .map_or_else(String::new, |option| self.option_label_value(option).0)
    }

    /// CSS Counter Styles 3 #disclosure-open. An open disclosure points
    /// towards block-end, including in vertical writing modes.
    pub(super) fn select_disclosure(&self, id: NodeId) -> &'static str {
        match ComputeView(self)
            .flow_relative_sides(id, Some(PseudoEl::PickerIcon))
            .block[1]
        {
            "left" => "◂",
            "right" => "▸",
            _ => "▾",
        }
    }
}

impl<B: StyleBackend + ?Sized> ComputeView<'_, B> {
    fn select_has_popup(&self, id: NodeId) -> bool {
        self.tag_name(id) == Some("select")
            && self.namespace_uri(id) == Some(HTML_NAMESPACE)
            && self.ua_select_menu(id)
    }

    pub(super) fn base_select(&self, id: NodeId) -> bool {
        self.tag_name(id) == Some("select")
            && self.namespace_uri(id) == Some(HTML_NAMESPACE)
            && base(self.computed_value_resolved(id, "appearance"))
    }

    pub(super) fn base_dropdown(&self, id: NodeId) -> bool {
        self.select_has_popup(id) && base(self.computed_value_resolved(id, "appearance"))
    }

    pub(super) fn custom_select_picker(&self, id: NodeId) -> bool {
        self.base_dropdown(id)
            && base(self.pseudo_layout_value(id, PseudoEl::SelectPicker, "appearance"))
    }

    pub(super) fn select_button(&self, id: NodeId) -> Option<NodeId> {
        self.child_iter(id)
            .find(|&child| self.style_view().nodes.is_element(child))
            .filter(|&first| {
                self.tag_name(first) == Some("button")
                    && self.namespace_uri(first) == Some(HTML_NAMESPACE)
            })
    }

    pub(super) fn base_select_button(&self, id: NodeId) -> bool {
        self.style_view().nodes.parent(id).is_some_and(|parent| {
            self.base_dropdown(parent) && self.select_button(parent) == Some(id)
        })
    }

    fn select_content_owner(&self, id: NodeId) -> Option<NodeId> {
        let node = if self.tag_name(id) == Some("legend") {
            let parent = self.style_view().nodes.parent(id)?;
            if self.tag_name(parent) != Some("optgroup")
                || self.namespace_uri(parent) != Some(HTML_NAMESPACE)
            {
                return None;
            }
            parent
        } else {
            id
        };
        self.style_view().option_nearest_select(node)
    }

    pub(super) fn base_select_content(&self, id: NodeId) -> bool {
        self.namespace_uri(id) == Some(HTML_NAMESPACE)
            && self.select_content_owner(id).is_some_and(|select| {
                self.base_select(select)
                    && (!self.ua_select_menu(select)
                        || base(self.pseudo_layout_value(
                            select,
                            PseudoEl::SelectPicker,
                            "appearance",
                        )))
            })
    }

    fn in_option_group(&self, id: NodeId) -> bool {
        let mut current = self.style_view().nodes.parent(id);
        while let Some(parent) = current {
            if self.namespace_uri(parent) == Some(HTML_NAMESPACE) {
                match self.tag_name(parent) {
                    Some("select") => return false,
                    Some("optgroup") => return true,
                    _ => {}
                }
            }
            current = self.style_view().nodes.parent(parent);
        }
        false
    }

    pub(super) fn select_part_applies(&self, id: NodeId, which: PseudoEl) -> bool {
        match which {
            // The picker has to be addressable before its own appearance
            // can be computed (CSS Forms #picker-pseudo).
            PseudoEl::SelectPicker => self.select_has_popup(id),
            PseudoEl::PickerBefore | PseudoEl::PickerAfter => self.custom_select_picker(id),
            PseudoEl::FileSelectorButton => self.is_file_input(id),
            PseudoEl::PickerIcon => self.base_dropdown(id),
            PseudoEl::Checkmark => {
                (self.tag_name(id) == Some("option") && self.base_select_content(id))
                    || self.base_checkable(id)
            }
            _ => true,
        }
    }

    pub(super) fn select_ua_display(&self, id: NodeId) -> Option<&'static str> {
        match self.tag_name(id)? {
            "select" if self.base_dropdown(id) => Some("inline-flex"),
            "input" if self.base_checkable(id) => Some("inline-flex"),
            "button" if self.base_select_button(id) => Some("contents"),
            "option" if self.base_select_content(id) => Some("flex"),
            _ => None,
        }
    }

    // HTML #the-select-element-2. Resolve flow-relative UA edges here,
    // allowing the existing physical author cascade to override each side.
    pub(super) fn select_ua_value(&self, id: NodeId, tag: &str, name: &str) -> Option<String> {
        if name == "appearance" {
            return None;
        }
        if name == "font-weight" && tag == "optgroup" {
            return Some("bolder".into());
        }
        if name == "display" {
            return self.select_ua_display(id).map(String::from);
        }
        if !matches!(
            name,
            "width"
                | "height"
                | "min-width"
                | "min-height"
                | "border-top-left-radius"
                | "border-top-right-radius"
                | "border-bottom-left-radius"
                | "border-bottom-right-radius"
                | "border-top-width"
                | "border-right-width"
                | "border-bottom-width"
                | "border-left-width"
                | "border-top-style"
                | "border-right-style"
                | "border-bottom-style"
                | "border-left-style"
                | "padding-top"
                | "padding-right"
                | "padding-bottom"
                | "padding-left"
                | "color"
                | "background-color"
                | "row-gap"
                | "column-gap"
                | "align-items"
                | "overflow"
                | "overflow-x"
                | "overflow-y"
                | "white-space"
                | "text-wrap-mode"
                | "white-space-collapse"
                | "cursor"
                | "user-select"
                | "font-weight"
        ) {
            return None;
        }
        let select = tag == "select";
        if select {
            if !self.base_select(id) {
                return None;
            }
        } else if tag == "optgroup" || !self.base_select_content(id) {
            return None;
        }
        let menu = select && self.ua_select_menu(id);
        let option = tag == "option";
        let button_or_option = menu || option;
        let result = match name {
            "user-select" if select => "none",
            "cursor" if select => {
                if self.style_view().actually_disabled(id, tag) {
                    "not-allowed"
                } else {
                    "default"
                }
            }
            "color" if button_or_option && self.style_view().actually_disabled(id, tag) => {
                "color-mix(in oklab, currentcolor 50%, transparent)"
            }
            "background-color"
                if button_or_option && !self.style_view().actually_disabled(id, tag) =>
            {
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
            | "border-right-width"
            | "border-bottom-width"
            | "border-left-width"
                if select =>
            {
                "1px"
            }
            "border-top-style"
            | "border-right-style"
            | "border-bottom-style"
            | "border-left-style"
                if select =>
            {
                "solid"
            }
            "border-top-left-radius"
            | "border-top-right-radius"
            | "border-bottom-left-radius"
            | "border-bottom-right-radius"
                if menu =>
            {
                "0.5em"
            }
            "row-gap" | "column-gap" if button_or_option => "0.5em",
            "overflow" | "overflow-x" | "overflow-y" if select && !menu => "auto",
            "white-space" | "text-wrap-mode" if option => "nowrap",
            "white-space-collapse" if option => "collapse",
            "align-items" if option => "center",
            "font-weight" if option && self.in_option_group(id) => "normal",
            "padding-top" | "padding-right" | "padding-bottom" | "padding-left"
                if !select || menu =>
            {
                if self
                    .flow_relative_sides(id, None)
                    .inline
                    .contains(&&name[8..])
                {
                    "0.5em"
                } else if menu {
                    "0.25em"
                } else {
                    "0px"
                }
            }
            "min-width" | "min-height" if !select || menu => {
                let inline = self.flow_relative_sides(id, None).horizontal == (name == "min-width");
                if inline {
                    if menu {
                        "calc-size(auto, max(size, 24px))"
                    } else if option {
                        "24px"
                    } else {
                        return None;
                    }
                } else {
                    let line = self.line_height_px(id, None);
                    return Some(if menu {
                        format!("calc-size(auto, max(size, 24px, {}))", cssom::css_px(line))
                    } else {
                        cssom::css_px(if option { line.max(24.) } else { line })
                    });
                }
            }
            "width" | "height"
                if select
                    && !menu
                    && self.flow_relative_sides(id, None).horizontal != (name == "width")
                    && self.computed_value_resolved(id, "field-sizing").as_deref()
                        != Some("content") =>
            {
                let rows = self.style_view().select_display_size(id);
                return Some(cssom::css_px(
                    self.line_height_px(id, None).max(24.) * rows as f32,
                ));
            }
            _ => return None,
        };
        Some(result.into())
    }

    pub(super) fn select_part_value(
        &self,
        id: NodeId,
        which: PseudoEl,
        prop: &str,
    ) -> Option<String> {
        let result = match (which, prop) {
            (PseudoEl::Checkmark, "content") => "\"✓\" / \"\"",
            (PseudoEl::Checkmark, "visibility") if !self.style_view().option_selectedness(id) => {
                "hidden"
            }
            (PseudoEl::PickerIcon, "content") => ICON,
            (PseudoEl::PickerIcon, "display") => "block",
            (PseudoEl::PickerIcon, side)
                if side.starts_with("margin-")
                    && side[7..] == *self.flow_relative_sides(id, Some(which)).inline[0] =>
            {
                "auto"
            }
            (PseudoEl::SelectPicker, "appearance") => "auto",
            (PseudoEl::SelectPicker, "display") if self.style_view().picker_open(id) => "block",
            (PseudoEl::SelectPicker, "display") => "none",
            (PseudoEl::SelectPicker, "position") => "fixed",
            (PseudoEl::SelectPicker, "box-sizing") => "border-box",
            (PseudoEl::SelectPicker, "color") => "canvastext",
            (PseudoEl::SelectPicker, "background-color") => "canvas",
            (
                PseudoEl::SelectPicker,
                "border-top-width"
                | "border-right-width"
                | "border-bottom-width"
                | "border-left-width",
            ) => "1px",
            (
                PseudoEl::SelectPicker,
                "border-top-style"
                | "border-right-style"
                | "border-bottom-style"
                | "border-left-style",
            ) => "solid",
            (
                PseudoEl::SelectPicker,
                "margin-top" | "margin-right" | "margin-bottom" | "margin-left" | "padding-top"
                | "padding-right" | "padding-bottom" | "padding-left",
            ) => "0px",
            (PseudoEl::SelectPicker, "overflow" | "overflow-x" | "overflow-y") => "auto",
            (PseudoEl::SelectPicker, "position-area") => "self-end span-self-end",
            (PseudoEl::SelectPicker, "position-try-order") => "most-block-size",
            (PseudoEl::SelectPicker, "position-try-fallbacks") => {
                "self-start span-self-end, self-end span-self-start, self-start span-self-start"
            }
            (PseudoEl::SelectPicker, "min-width" | "min-height")
                if self.flow_relative_sides(id, Some(which)).horizontal
                    == (prop == "min-width") =>
            {
                "anchor-size(self-inline)"
            }
            (PseudoEl::SelectPicker, "max-width" | "max-height")
                if self.flow_relative_sides(id, Some(which)).horizontal
                    != (prop == "max-width") =>
            {
                "stretch"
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
    fn custom_select_slotted_pseudo_styles_apply_to_the_assigned_control() {
        let mut dom = Dom::parse_document(
            r#"<div id=h><select id=s style="appearance:base">
            <option>A</option></select></div>"#,
        );
        let h = dom.get_by_id("h").unwrap();
        let s = dom.get_by_id("s").unwrap();
        let root = dom.attach_shadow(h);
        let slot = dom.create_element("slot");
        dom.append(root, slot);
        dom.set_adopted_styles(
            root,
            r#"slot::slotted(select)::picker(SELECT) {appearance:base}
            ::slotted(*)::picker-icon {content:"Open"}"#,
        );
        assert!(dom.custom_select_picker(s));
        assert_eq!(
            dom.pseudo_content(s, PseudoEl::PickerIcon).as_deref(),
            Some("Open")
        );
        assert_eq!(dom.pseudo_content(slot, PseudoEl::PickerIcon), None);
        dom.set_attr(slot, "name", "other");
        assert!(!dom.custom_select_picker(s));
        assert_eq!(
            dom.pseudo_content(s, PseudoEl::PickerIcon).as_deref(),
            Some("▾")
        );
    }

    #[test]
    fn custom_select_popup_content_is_independent_of_the_button_flex_context() {
        let mut dom = Dom::parse_document(
            r#"<div style="text-rendering:optimizelegibility"><style>
            select,::picker(select){appearance:base}
            select select { appearance:auto }
            </style><select id=s><option id=o>One</option></select></div>"#,
        );
        let s = dom.get_by_id("s").unwrap();
        let inner = dom.create_element("select");
        dom.append(s, inner);
        assert_eq!(
            dom.cssom_resolved_value(inner, "display").as_deref(),
            Some("inline-block")
        );
        assert_eq!(
            dom.cssom_resolved_value(inner, "text-rendering").as_deref(),
            Some("optimizelegibility")
        );
        assert_eq!(
            dom.cssom_pseudo_resolved_value(s, PseudoEl::PickerIcon, "appearance")
                .as_deref(),
            Some("base")
        );
        let option = dom.get_by_id("o").unwrap();
        assert_eq!(
            dom.cssom_pseudo_resolved_value(option, PseudoEl::Checkmark, "text-rendering")
                .as_deref(),
            Some("optimizelegibility")
        );
    }

    #[test]
    fn custom_select_selector_syntax_and_serialization_keep_nested_contents() {
        for (raw, canonical) in [
            ("*::picker( SELECT )", "::picker(select)"),
            ("::slotted(*)::picker-icon", "::slotted(*)::picker-icon"),
            ("*.x > *::checkmark", ".x > ::checkmark"),
            (
                r#"*|*[data-x="*::picker(SELECT)"]::picker(SELECT)"#,
                r#"*|*[data-x="*::picker(SELECT)"]::picker(select)"#,
            ),
        ] {
            assert!(super::super::SelectorList::parse(raw).is_some(), "{raw}");
            assert_eq!(cssom::serialize_selector_text(raw), canonical);
        }
        for raw in [
            "::picker",
            "::picker()",
            "::picker(option)",
            "::picker(select,select)",
            "::picker-icon()",
            "::checkmark()",
            "::before::picker(select)",
            "::picker(select) *",
        ] {
            assert!(super::super::SelectorList::parse(raw).is_none(), "{raw}");
        }
    }

    #[test]
    fn select_base_appearance_keeps_picker_and_button_independent() {
        let mut dom = Dom::parse_document(
            r#"<!doctype html><style>
            select {appearance:base-select;field-sizing:fixed!important}
            .custom::picker( select ) {appearance:base}
            .custom::picker-icon {content:"down"}
            option::checkmark {color:teal}
            </style><div style="font-size:22px">
            <select id="s"> <button id="b">header</button><option id="a">first
            <option id="z" label="last" selected>second</select></div>"#,
        );
        let s = dom.get_by_id("s").unwrap();
        let b = dom.get_by_id("b").unwrap();
        let a = dom.get_by_id("a").unwrap();
        let z = dom.get_by_id("z").unwrap();
        assert_eq!(dom.select_button(s), Some(b));
        assert_eq!(dom.select_button_text(s), "last");
        assert_eq!(dom.effective_display(b).as_deref(), Some("contents"));
        assert_eq!(dom.effective_display(s).as_deref(), Some("inline-flex"));
        assert_eq!(
            dom.cssom_resolved_value(b, "font-size").as_deref(),
            Some("22px")
        );
        assert_eq!(
            dom.cssom_resolved_value(s, "field-sizing").as_deref(),
            Some("content")
        );
        assert_eq!(
            dom.pseudo_content(s, PseudoEl::PickerIcon).as_deref(),
            Some("▾")
        );
        assert!(!dom.custom_select_picker(s));
        assert_eq!(dom.effective_display(a).as_deref(), Some("block"));
        dom.set_attr(s, "class", "custom");
        assert!(dom.custom_select_picker(s));
        assert_eq!(
            dom.pseudo_content(s, PseudoEl::PickerIcon).as_deref(),
            Some("down")
        );
        assert_eq!(dom.effective_display(a).as_deref(), Some("flex"));
        assert_eq!(
            dom.pseudo_content(a, PseudoEl::Checkmark).as_deref(),
            Some("✓")
        );
        assert_eq!(
            dom.cssom_pseudo_resolved_value(a, PseudoEl::Checkmark, "visibility")
                .as_deref(),
            Some("hidden")
        );
        assert_eq!(
            dom.cssom_pseudo_resolved_value(z, PseudoEl::Checkmark, "visibility")
                .as_deref(),
            Some("visible")
        );
        dom.set_attr(s, "size", "4");
        assert!(!dom.custom_select_picker(s));
        assert!(dom.base_select_content(z));
        assert_eq!(dom.effective_display(s).as_deref(), Some("inline-block"));
        assert_eq!(
            dom.cssom_pseudo_resolved_value(s, PseudoEl::SelectPicker, "appearance"),
            None
        );
        assert_eq!(dom.pseudo_content(s, PseudoEl::PickerIcon), None);
        assert_eq!(dom.effective_display(b).as_deref(), Some("inline-block"));
        assert_eq!(
            dom.cssom_resolved_value(s, "field-sizing").as_deref(),
            Some("fixed")
        );
    }

    #[test]
    fn select_base_appearance_slotting_and_cascade_follow_live_mutations() {
        let mut dom = Dom::parse_document(
            r#"<!doctype html><style>
            select {appearance:base} ::picker(select) {appearance:base-select}
            option::checkmark { content:attr(data-mark) }
            select::picker-icon { content:none }
            </style>
            <select id=s><option id=a data-mark="*">x</option><button id=b>ignored</button></select>
            <select id=t style="appearance:auto"><option id=c>native</select>"#,
        );
        let s = dom.get_by_id("s").unwrap();
        let b = dom.get_by_id("b").unwrap();
        let a = dom.get_by_id("a").unwrap();
        let c = dom.get_by_id("c").unwrap();
        assert_eq!(dom.select_button(s), None);
        assert_eq!(dom.pseudo_content(s, PseudoEl::PickerIcon), None);
        assert_eq!(
            dom.pseudo_content(a, PseudoEl::Checkmark).as_deref(),
            Some("*")
        );
        assert!(!dom.base_select_content(c));
        assert_eq!(dom.effective_display(c).as_deref(), Some("block"));
        dom.detach(a);
        assert_eq!(dom.select_button(s), Some(b));
        assert_eq!(dom.effective_display(b).as_deref(), Some("contents"));
    }
}
