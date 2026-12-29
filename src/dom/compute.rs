//! Style computation, generic over where its inputs and memo storage live.
//!
//! The cascade, computed values (CSS Cascade 5 #computed, #inheriting) and
//! the typed style records run on `ComputeView<B>`. On the page thread `B`
//! is the `Dom` itself, with its caches; a parallel style pass gives each
//! worker its own backend with per-thread memo storage. One implementation,
//! monomorphized per backend: the page thread's code is the same as calling
//! the DOM directly.

use super::color_scheme::ColorScheme;
use super::*;
use crate::layout2::{BoxStyle, InlineStyle};

/// The style algorithms' receiver: a reference to their backend.
pub(super) struct ComputeView<'a, B: ?Sized>(pub(super) &'a B);

impl<B: ?Sized> Clone for ComputeView<'_, B> {
    fn clone(&self) -> Self {
        *self
    }
}

impl<B: ?Sized> Copy for ComputeView<'_, B> {}

impl<B: ?Sized> std::ops::Deref for ComputeView<'_, B> {
    type Target = B;
    #[inline]
    fn deref(&self) -> &B {
        self.0
    }
}

/// What style computation reads and memoizes besides its algorithms: the
/// document (through `StyleView`), document-level style state, and per-node
/// memo storage. The DOM's own caches are page-thread state; a worker
/// backend brings its own.
pub(super) trait StyleBackend {
    type Index: std::ops::Deref<Target = StyleIndex>;

    fn style_view(&self) -> StyleView<'_>;
    /// The parsed style index, built if needed.
    fn style_index(&self) -> Self::Index;
    /// Apply deferred style invalidations before reading memoized values.
    fn flush_style_invalidations(&self);
    fn matched_rules(&self, id: NodeId) -> std::rc::Rc<Vec<u32>>;

    fn style_value_epoch(&self) -> u64;
    fn style_epoch(&self) -> u64;
    fn epoch(&self) -> u64;
    fn inline_style_epoch(&self) -> u64;
    fn viewport_px(&self) -> (f32, f32);
    fn device_pixel_ratio(&self) -> f32;
    fn doc_url(&self) -> Option<&url::Url>;
    fn page_support(&self) -> &color_scheme::PageSupport;
    fn properties(&self) -> &properties::State;
    fn render_clickables(&self) -> &std::collections::HashSet<NodeId>;
    fn render_live(&self) -> bool;
    /// Media elements are inline players (`Dom::inline_media`).
    fn inline_media(&self) -> bool;
    /// The node document's base URL for presentational hints.
    fn document_base(&self, id: NodeId) -> html_hints::DocumentBase;
    /// The `::slotted()` rules matching a light-DOM element.
    fn slotted_rules<'i>(&self, index: &'i StyleIndex, id: NodeId) -> Vec<(&'i StyleRule, u16)>;
    /// The `::part()` rules matching an element of a shadow tree.
    fn part_rules<'i>(&self, index: &'i StyleIndex, id: NodeId) -> Vec<PartMatch<'i>>;
    /// CSS Conditional 5 #container-rule: whether `query` holds for `subject`.
    fn container_matches(
        &self,
        query: &container_queries::Query,
        subject: NodeId,
        pseudo: bool,
    ) -> bool;
    /// Record that `subject`'s style read `container`'s size (CSS Conditional 5
    /// #container-lengths), so layout settles again when it resizes.
    fn record_container_read(&self, subject: NodeId, container: NodeId, axes: u8, units: bool);
    fn container_size(&self, container: NodeId) -> Option<[f32; 2]>;
    /// Flat-tree children (CSS Scoping #flat-tree).
    fn flat_children(&self, id: NodeId) -> Vec<NodeId>;

    /// CSS Transitions 1 #application and CSS Animations 1 origins.
    fn transition_value(&self, id: NodeId, name: &str) -> Option<String>;
    fn transition_affects(&self, name: &str) -> bool;
    fn css_transitions_active(&self) -> bool;
    fn animation_value(&self, id: NodeId, name: &str) -> Option<String>;
    fn animation_private_row(&self, id: NodeId) -> bool;
    fn animation_will_change(&self, _: NodeId, _: &str, _: usize) -> Option<bool> {
        None
    }
    /// The transition- or animation-origin value of `name` on `id`'s
    /// `which` pseudo-element.
    fn pseudo_origin(&self, id: NodeId, which: PseudoEl, name: &str) -> Option<String>;

    fn computed_cache(&self) -> &RefCell<ComputedCache>;
    fn cascaded_cache(&self) -> &RefCell<NodeCache<std::rc::Rc<CascadedMaps>>>;
    fn custom_prop_cache(&self) -> &RefCell<CustomPropCache>;
    fn style_sharing(&self) -> &RefCell<style_sharing::State>;
    fn hidden_cache(&self) -> &RefCell<NodeCache<BoxGeneration>>;
    fn font_cache(&self) -> &RefCell<NodeCache<f32>>;
    fn font_units_cache(&self) -> &RefCell<NodeCache<(u64, crate::layout2::Units)>>;
    fn zoom_cache(&self) -> &RefCell<NodeCache<f64>>;
    fn decoration_cache(&self) -> &RefCell<NodeCache<(bool, bool)>>;

    // Document queries, through the view.
    /// The arena's Document.
    fn document(&self) -> NodeId {
        self.style_view().state.document
    }
    fn is_valid(&self, id: NodeId) -> bool {
        self.style_view().nodes.contains(id)
    }
    fn render_clickable(&self, id: NodeId) -> bool {
        self.render_live() && self.render_clickables().contains(&id)
    }
    fn tag_name(&self, id: NodeId) -> Option<&str> {
        self.style_view().nodes.tag_name(id)
    }
    fn attr(&self, id: NodeId, name: &str) -> Option<&str> {
        self.style_view().nodes.attr(id, name)
    }
    fn inline_style_attr(&self, id: NodeId) -> Option<&str> {
        self.style_view().nodes.inline_style_attr(id)
    }
    fn namespace_uri(&self, id: NodeId) -> Option<&str> {
        self.style_view().nodes.namespace_uri(id)
    }
    fn child_iter(&self, id: NodeId) -> impl Iterator<Item = NodeId> + '_ {
        self.style_view().nodes.child_iter(id)
    }
    fn descendants(&self, root: NodeId) -> Descendants<'_> {
        self.style_view().nodes.descendants(root)
    }
    fn tree_scope(&self, id: NodeId) -> NodeId {
        self.style_view().tree_scope(id)
    }
    fn style_parent(&self, id: NodeId) -> Option<NodeId> {
        self.style_view().style_parent(id)
    }
    fn parent_composed(&self, id: NodeId) -> Option<NodeId> {
        self.style_view().parent_composed(id)
    }
    fn shadow_root(&self, host: NodeId) -> Option<NodeId> {
        self.style_view().shadow_root(host)
    }
    fn in_quirks_mode(&self, id: NodeId) -> bool {
        self.style_view().in_quirks_mode(id)
    }
    fn input_type(&self, id: NodeId) -> String {
        self.style_view().input_type(id)
    }
    fn is_popover_showing(&self, id: NodeId) -> bool {
        self.style_view().is_popover_showing(id)
    }
    fn has_fullscreen_flag(&self, id: NodeId) -> bool {
        self.style_view().has_fullscreen_flag(id)
    }
    fn is_dialog_modal(&self, id: NodeId) -> bool {
        self.style_view().is_modal(id)
    }
    fn top_layer_order(&self, id: NodeId) -> Option<usize> {
        let view = self.style_view();
        let order = view.top_layer_order(id)?;
        // CSS Position 4 #rendered-in-the-top-layer. Transition sampling
        // temporarily suppresses the transition origin while computing
        // the after-change style, exposing the new UA rule.
        let auto = self.transition_value(id, "overlay").map_or_else(
            || {
                !view
                    .state
                    .element_states
                    .get(&id)
                    .is_some_and(|e| e.pending_overlay_removal)
            },
            |sample| sample == "auto",
        );
        auto.then_some(order)
    }
}

impl StyleBackend for Dom {
    type Index = std::rc::Rc<StyleIndex>;

    fn animation_will_change(&self, id: NodeId, name: &str, occurrence: usize) -> Option<bool> {
        Dom::animation_will_change(self, id, name, occurrence)
    }

    #[inline]
    #[cfg_attr(feature = "architecture-diagnostics", track_caller)]
    fn tag_name(&self, id: NodeId) -> Option<&str> {
        // Keeps the architecture diagnostics' DOM read accounting.
        Dom::tag_name(self, id)
    }

    #[inline]
    fn style_view(&self) -> StyleView<'_> {
        Dom::style_view(self)
    }
    #[inline]
    fn style_index(&self) -> Self::Index {
        Dom::style_index(self)
    }
    #[inline]
    fn flush_style_invalidations(&self) {
        Dom::flush_style_invalidations(self)
    }
    #[inline]
    fn matched_rules(&self, id: NodeId) -> std::rc::Rc<Vec<u32>> {
        Dom::matched_rules(self, id)
    }
    #[inline]
    fn style_value_epoch(&self) -> u64 {
        self.style_value_epoch
    }
    #[inline]
    fn style_epoch(&self) -> u64 {
        self.style_epoch
    }
    #[inline]
    fn epoch(&self) -> u64 {
        self.epoch
    }
    #[inline]
    fn inline_style_epoch(&self) -> u64 {
        self.inline_style_epoch
    }
    #[inline]
    fn viewport_px(&self) -> (f32, f32) {
        self.viewport_px
    }
    #[inline]
    fn device_pixel_ratio(&self) -> f32 {
        self.device_pixel_ratio
    }
    #[inline]
    fn doc_url(&self) -> Option<&url::Url> {
        self.doc_url.as_ref()
    }
    #[inline]
    fn page_support(&self) -> &color_scheme::PageSupport {
        &self.page_color_schemes
    }
    #[inline]
    fn properties(&self) -> &properties::State {
        &self.properties
    }
    #[inline]
    fn render_clickables(&self) -> &std::collections::HashSet<NodeId> {
        &self.render_clickables
    }
    #[inline]
    fn render_live(&self) -> bool {
        self.render_live
    }
    #[inline]
    fn inline_media(&self) -> bool {
        self.inline_media
    }
    #[inline]
    fn document_base(&self, id: NodeId) -> html_hints::DocumentBase {
        Dom::document_base(self, id)
    }
    #[inline]
    fn slotted_rules<'i>(&self, index: &'i StyleIndex, id: NodeId) -> Vec<(&'i StyleRule, u16)> {
        Dom::slotted_rules(self, index, id)
    }
    #[inline]
    fn part_rules<'i>(&self, index: &'i StyleIndex, id: NodeId) -> Vec<PartMatch<'i>> {
        Dom::part_rules(self, index, id)
    }
    #[inline]
    fn container_matches(
        &self,
        query: &container_queries::Query,
        subject: NodeId,
        pseudo: bool,
    ) -> bool {
        query.matches(self, subject, pseudo)
    }
    #[inline]
    fn record_container_read(&self, subject: NodeId, container: NodeId, axes: u8, units: bool) {
        Dom::record_container_read(self, subject, container, axes, units)
    }
    #[inline]
    fn container_size(&self, container: NodeId) -> Option<[f32; 2]> {
        self.container_sizes.borrow().get(&container).copied()
    }
    #[inline]
    fn flat_children(&self, id: NodeId) -> Vec<NodeId> {
        Dom::flat_children(self, id)
    }
    #[inline]
    fn transition_value(&self, id: NodeId, name: &str) -> Option<String> {
        if self.animations.composed_value((id, None), name).is_some() {
            None
        } else {
            self.transitions.value(id, name)
        }
    }
    #[inline]
    fn transition_affects(&self, name: &str) -> bool {
        self.transitions.affects_computation(name)
    }
    #[inline]
    fn css_transitions_active(&self) -> bool {
        Dom::css_transitions_active(self)
    }
    #[inline]
    fn animation_value(&self, id: NodeId, name: &str) -> Option<String> {
        self.animations
            .value(id, name)
            .or_else(|| self.svg_animation_style(id, name))
    }
    #[inline]
    fn animation_private_row(&self, id: NodeId) -> bool {
        self.animations.private_row(id) || self.has_svg_presentation(id)
    }
    #[inline]
    fn pseudo_origin(&self, id: NodeId, which: PseudoEl, name: &str) -> Option<String> {
        self.pseudo_origin_value(id, which, name)
    }
    #[inline]
    fn computed_cache(&self) -> &RefCell<ComputedCache> {
        &self.computed_cache
    }
    #[inline]
    fn cascaded_cache(&self) -> &RefCell<NodeCache<std::rc::Rc<CascadedMaps>>> {
        &self.cascaded_cache
    }
    #[inline]
    fn custom_prop_cache(&self) -> &RefCell<CustomPropCache> {
        &self.custom_prop_cache
    }
    #[inline]
    fn style_sharing(&self) -> &RefCell<style_sharing::State> {
        &self.style_sharing
    }
    #[inline]
    fn hidden_cache(&self) -> &RefCell<NodeCache<BoxGeneration>> {
        &self.hidden_cache
    }
    #[inline]
    fn font_cache(&self) -> &RefCell<NodeCache<f32>> {
        &self.font_cache
    }
    #[inline]
    fn font_units_cache(&self) -> &RefCell<NodeCache<(u64, crate::layout2::Units)>> {
        &self.font_units_cache
    }
    #[inline]
    fn zoom_cache(&self) -> &RefCell<NodeCache<f64>> {
        &self.zoom_cache
    }
    #[inline]
    fn decoration_cache(&self) -> &RefCell<NodeCache<(bool, bool)>> {
        &self.decoration_cache
    }
}

impl Dom {
    /// CSS Viewport 1 #zoom-property. Frame descendants share the
    /// graphical layout's coordinates, so the embedding scale participates
    /// in layout too. CSSOM View converts back at the document boundary.
    pub(crate) fn effective_zoom(&self, id: NodeId) -> f64 {
        ComputeView(self).effective_zoom(id)
    }

    pub(crate) fn document_zoom(&self, id: NodeId) -> f64 {
        self.frame_owner(id)
            .map_or(1., |frame| self.effective_zoom(frame))
    }
    pub(crate) fn document_density(&self, id: NodeId) -> f32 {
        (f64::from(self.device_pixel_ratio()) * self.document_zoom(id)) as f32
    }
}

impl<B: StyleBackend + ?Sized> ComputeView<'_, B> {
    /// Accumulate along the flattened tree. A slot's style applies to
    /// assigned nodes, and a child Document inherits the container's
    /// scale independently of CSS inheritance. Walk iteratively since a
    /// geometry read can be the first access to a deeply nested branch.
    pub(crate) fn effective_zoom(&self, id: NodeId) -> f64 {
        if !self.is_valid(id) {
            return 1.;
        }
        self.flush_style_invalidations();
        let epoch = self.style_value_epoch();
        let get = |node| self.zoom_cache().borrow().get(node, epoch).copied();
        if let Some(z) = get(id) {
            return z;
        }
        let parent = |node| {
            self.style_parent(node)
                .or_else(|| self.style_view().frame_owner(node))
        };
        let mut cursor = parent(id);
        let mut pending = Vec::new();
        let mut product = 1.;
        while let Some(ancestor) = cursor {
            if let Some(zoom) = get(ancestor) {
                product = zoom;
                break;
            }
            pending.push(ancestor);
            cursor = parent(ancestor);
        }
        for node in pending.into_iter().rev().chain([id]) {
            if self.tag_name(node).is_some()
                && let Some(value) = self.computed_value_resolved(node, "zoom")
                && let Ok(factor) = value.parse::<f64>()
                && factor > 0.
            {
                product =
                    (product * factor).clamp(f64::from(f32::MIN_POSITIVE), f64::from(f32::MAX));
            }
            self.zoom_cache().borrow_mut().put(node, epoch, product);
        }
        product
    }
}

impl crate::layout2::UnitSource for Dom {
    #[inline]
    fn effective_zoom(&self, id: NodeId) -> f64 {
        Dom::effective_zoom(self, id)
    }
    #[inline]
    fn font_px(&self, id: NodeId) -> f32 {
        Dom::font_px(self, id)
    }
    #[inline]
    fn root_font_px(&self) -> f32 {
        Dom::root_font_px(self)
    }
    #[inline]
    fn computed_value_resolved(&self, id: NodeId, name: &str) -> Option<String> {
        Dom::computed_value_resolved(self, id, name)
    }
    #[inline]
    fn viewport_px(&self) -> (f32, f32) {
        Dom::viewport_px(self)
    }
    #[inline]
    fn cached_font_units(
        &self,
        id: NodeId,
        compute: impl FnOnce() -> crate::layout2::Units,
    ) -> crate::layout2::Units {
        Dom::cached_font_units(self, id, compute)
    }
}

impl<B: StyleBackend + ?Sized> crate::layout2::UnitSource for ComputeView<'_, B> {
    #[inline]
    fn effective_zoom(&self, id: NodeId) -> f64 {
        ComputeView::effective_zoom(self, id)
    }
    #[inline]
    fn font_px(&self, id: NodeId) -> f32 {
        ComputeView::font_px(self, id)
    }
    #[inline]
    fn root_font_px(&self) -> f32 {
        ComputeView::root_font_px(self)
    }
    #[inline]
    fn computed_value_resolved(&self, id: NodeId, name: &str) -> Option<String> {
        ComputeView::computed_value_resolved(self, id, name)
    }
    #[inline]
    fn viewport_px(&self) -> (f32, f32) {
        self.0.viewport_px()
    }
    #[inline]
    fn cached_font_units(
        &self,
        id: NodeId,
        compute: impl FnOnce() -> crate::layout2::Units,
    ) -> crate::layout2::Units {
        ComputeView::cached_font_units(self, id, compute)
    }
}

impl<B: StyleBackend + ?Sized> ComputeView<'_, B> {
    /// CSS Display 3 #transformations, including flex/grid items through
    /// an ancestor with display:contents. Used by CSSOM and containment.
    pub(super) fn display_is_blockified(&self, id: NodeId) -> bool {
        if self
            .computed_value(id, "float")
            .is_some_and(|float| !float.trim().eq_ignore_ascii_case("none"))
            || self
                .computed_value(id, "position")
                .is_some_and(|position| matches!(position.trim(), "absolute" | "fixed"))
        {
            return true;
        }
        let mut child = id;
        let mut parent = self.style_parent(id);
        while let Some(node) = parent {
            // HTML #the-select-element-2. Only the button slot's boxes
            // participate in the dropdown's flex formatting context.
            // Other children belong to the separate popover.
            let display = if self.tag_name(node) == Some("select")
                && self.base_dropdown(node)
                && self.select_button(node) != Some(child)
            {
                self.pseudo_layout_value(node, PseudoEl::SelectPicker, "display")
            } else {
                self.effective_display(node)
            };
            match display.as_deref() {
                Some("contents") => {
                    child = node;
                    parent = self.style_parent(node);
                }
                Some(display) => {
                    return matches!(display, "flex" | "inline-flex" | "grid" | "inline-grid")
                        || display
                            .split_ascii_whitespace()
                            .any(|word| matches!(word, "flex" | "grid"));
                }
                None => return false,
            }
        }
        false
    }
}

impl crate::layout2::StyleSource for Dom {
    #[inline]
    fn display_is_blockified(&self, id: NodeId) -> bool {
        Dom::display_is_blockified(self, id)
    }
    #[inline]
    fn namespace_uri(&self, id: NodeId) -> Option<&str> {
        Dom::namespace_uri(self, id)
    }
    #[inline]
    fn tag_name(&self, id: NodeId) -> Option<&str> {
        Dom::tag_name(self, id)
    }
    #[inline]
    fn attr(&self, id: NodeId, name: &str) -> Option<&str> {
        Dom::attr(self, id, name)
    }
    #[inline]
    fn internal_marker(&self, id: NodeId, name: &str) -> Option<&str> {
        Dom::internal_marker(self, id, name)
    }
    #[inline]
    fn parent(&self, id: NodeId) -> Option<NodeId> {
        self.node(id).parent
    }
    #[inline]
    fn is_element(&self, id: NodeId) -> bool {
        style_view::NodesRef::new(&self.nodes).is_element(id)
    }
    #[inline]
    fn device_pixel_ratio(&self) -> f32 {
        Dom::device_pixel_ratio(self)
    }
    #[inline]
    fn render_clickable(&self, id: NodeId) -> bool {
        Dom::render_clickable(self, id)
    }
    #[inline]
    fn inherited_lang(&self, id: NodeId) -> Option<&str> {
        Dom::inherited_lang(self, id)
    }
    #[inline]
    fn is_document_element(&self, id: NodeId) -> bool {
        Dom::is_document_element(self, id)
    }
    #[inline]
    fn computed_display(&self, id: NodeId) -> Option<String> {
        Dom::computed_display(self, id)
    }
    #[inline]
    fn effective_display(&self, id: NodeId) -> Option<String> {
        Dom::effective_display(self, id)
    }
    #[inline]
    fn css_animation_definitions(&self, id: NodeId) -> Vec<CssAnimationDefinition> {
        Dom::css_animation_definitions(self, id)
    }
    #[inline]
    fn legacy_line_clamp(&self, id: NodeId) -> Option<usize> {
        Dom::legacy_line_clamp(self, id)
    }
    #[inline]
    fn auto_content_state(&self, id: NodeId) -> Option<bool> {
        Dom::auto_content_state(self, id)
    }
    fn remembered_contain_intrinsic_sizes(
        &self,
        id: NodeId,
        auto: [bool; 2],
        vertical: bool,
    ) -> Option<[Option<f32>; 2]> {
        Dom::remembered_contain_intrinsic_sizes(self, id, auto, vertical)
    }
    fn size_container_kind(&self, id: NodeId) -> u8 {
        Dom::size_container_kind(self, id)
    }
    #[inline]
    fn effective_opacity(&self, id: NodeId) -> f32 {
        Dom::effective_opacity(self, id)
    }
    #[inline]
    fn text_decoration(&self, id: NodeId) -> (bool, bool) {
        Dom::text_decoration(self, id)
    }
    #[inline]
    fn author_declares(&self, id: NodeId, prop: &str) -> bool {
        Dom::author_declares(self, id, prop)
    }
    #[inline]
    fn font_size_zero(&self, id: NodeId) -> Option<bool> {
        Dom::font_size_zero(self, id)
    }
    #[inline]
    fn paint_suppressed(&self, id: NodeId) -> bool {
        Dom::paint_suppressed(self, id)
    }
    #[inline]
    fn visibility_hidden(&self, id: NodeId) -> bool {
        Dom::visibility_hidden(self, id)
    }
    #[inline]
    fn document_font_set(&self, id: NodeId) -> Option<std::sync::Arc<crate::text::FontSet>> {
        Dom::document_font_set(self, id)
    }
    #[inline]
    fn retained_box_style(
        &self,
        id: NodeId,
        context: BoxContext,
        compute: impl FnOnce() -> BoxStyle,
    ) -> BoxStyle {
        Dom::retained_box_style(self, id, context, compute)
    }
    #[inline]
    fn retained_inline_style(
        &self,
        id: NodeId,
        parent: &InlineStyle,
        base: &url::Url,
        compute: impl FnOnce() -> InlineStyle,
    ) -> InlineStyle {
        Dom::retained_inline_style(self, id, parent, base, compute)
    }
}

impl<B: StyleBackend + ?Sized> crate::layout2::StyleSource for ComputeView<'_, B> {
    #[inline]
    fn display_is_blockified(&self, id: NodeId) -> bool {
        ComputeView::display_is_blockified(self, id)
    }
    #[inline]
    fn namespace_uri(&self, id: NodeId) -> Option<&str> {
        self.0.style_view().nodes.namespace_uri(id)
    }
    #[inline]
    fn tag_name(&self, id: NodeId) -> Option<&str> {
        self.0.tag_name(id)
    }
    #[inline]
    fn attr(&self, id: NodeId, name: &str) -> Option<&str> {
        self.0.attr(id, name)
    }
    #[inline]
    fn internal_marker(&self, id: NodeId, name: &str) -> Option<&str> {
        ComputeView::internal_marker(self, id, name)
    }
    #[inline]
    fn parent(&self, id: NodeId) -> Option<NodeId> {
        self.0.style_view().nodes.parent(id)
    }
    #[inline]
    fn is_element(&self, id: NodeId) -> bool {
        self.0.style_view().nodes.is_element(id)
    }
    #[inline]
    fn device_pixel_ratio(&self) -> f32 {
        self.0.device_pixel_ratio()
    }
    #[inline]
    fn render_clickable(&self, id: NodeId) -> bool {
        self.0.render_clickable(id)
    }
    #[inline]
    fn inherited_lang(&self, id: NodeId) -> Option<&str> {
        self.0.style_view().inherited_lang(id)
    }
    #[inline]
    fn is_document_element(&self, id: NodeId) -> bool {
        ComputeView::is_document_element(self, id)
    }
    #[inline]
    fn computed_display(&self, id: NodeId) -> Option<String> {
        ComputeView::computed_display(self, id)
    }
    #[inline]
    fn effective_display(&self, id: NodeId) -> Option<String> {
        ComputeView::effective_display(self, id)
    }
    #[inline]
    fn css_animation_definitions(&self, id: NodeId) -> Vec<CssAnimationDefinition> {
        ComputeView::css_animation_definitions(self, id)
    }
    #[inline]
    fn legacy_line_clamp(&self, id: NodeId) -> Option<usize> {
        ComputeView::legacy_line_clamp(self, id)
    }
    #[inline]
    fn auto_content_state(&self, id: NodeId) -> Option<bool> {
        self.0
            .style_view()
            .state
            .auto_content_state
            .get(&id)?
            .skipped
    }
    fn size_container_kind(&self, id: NodeId) -> u8 {
        ComputeView::size_container_kind(self, id)
    }
    #[inline]
    fn effective_opacity(&self, id: NodeId) -> f32 {
        ComputeView::effective_opacity(self, id)
    }
    #[inline]
    fn text_decoration(&self, id: NodeId) -> (bool, bool) {
        ComputeView::text_decoration(self, id)
    }
    #[inline]
    fn author_declares(&self, id: NodeId, prop: &str) -> bool {
        ComputeView::author_declares(self, id, prop)
    }
    #[inline]
    fn font_size_zero(&self, id: NodeId) -> Option<bool> {
        ComputeView::font_size_zero(self, id)
    }
    #[inline]
    fn paint_suppressed(&self, id: NodeId) -> bool {
        ComputeView::paint_suppressed(self, id)
    }
    #[inline]
    fn visibility_hidden(&self, id: NodeId) -> bool {
        ComputeView::visibility_hidden(self, id)
    }
    #[inline]
    fn document_font_set(&self, id: NodeId) -> Option<std::sync::Arc<crate::text::FontSet>> {
        ComputeView::document_font_set(self, id)
    }
    #[inline]
    fn retained_box_style(
        &self,
        id: NodeId,
        context: BoxContext,
        compute: impl FnOnce() -> BoxStyle,
    ) -> BoxStyle {
        ComputeView::retained_box_style(self, id, context, compute)
    }
    #[inline]
    fn retained_inline_style(
        &self,
        id: NodeId,
        parent: &InlineStyle,
        base: &url::Url,
        compute: impl FnOnce() -> InlineStyle,
    ) -> InlineStyle {
        ComputeView::retained_inline_style(self, id, parent, base, compute)
    }
}

// The DOM's entry points into style computation (`ComputeView`).
impl Dom {
    #[inline]
    pub(super) fn subtree_omitted_from_box_tree(&self, id: NodeId) -> bool {
        ComputeView(self).subtree_omitted_from_box_tree(id)
    }
    #[inline]
    pub fn is_hidden(&self, id: NodeId) -> bool {
        ComputeView(self).is_hidden(id)
    }
    #[inline]
    pub(super) fn box_generation(&self, id: NodeId) -> BoxGeneration {
        ComputeView(self).box_generation(id)
    }
    #[inline]
    pub fn paint_suppressed(&self, id: NodeId) -> bool {
        ComputeView(self).paint_suppressed(id)
    }
    #[inline]
    pub fn visibility_hidden(&self, id: NodeId) -> bool {
        self.typed_memo(
            id,
            |typed| typed.visibility_hidden,
            |typed, hidden| typed.visibility_hidden = Some(hidden),
            || ComputeView(self).visibility_hidden(id),
        )
    }

    /// A typed result derived from `id`'s computed values, memoized beside
    /// them in the computed cache (`computed_cache::Typed`): stamped like
    /// them and dropped by each of their evictions, so the paint, geometry
    /// and accessibility passes of every rendering update stop re-reading
    /// and re-parsing the same strings. `computed_value` answers from
    /// transition- and animation-origin values before its cache. Bypass
    /// these records for the whole document if any sample can affect them,
    /// including through inheritance, pseudo-elements or custom properties.
    pub(crate) fn typed_memo<T: Copy>(
        &self,
        id: NodeId,
        read: impl FnOnce(&computed_cache::Typed) -> Option<T>,
        write: impl FnOnce(&mut computed_cache::Typed, T),
        compute: impl FnOnce() -> T,
    ) -> T {
        self.flush_style_invalidations();
        if self.transitions.blocks_typed_memo() || self.animations.blocks_typed_memo() {
            return compute();
        }
        let stamp = (
            self.style_value_epoch,
            crate::font_system::page_font_epoch(),
        );
        {
            let cache = self.computed_cache.borrow();
            if cache.0 == stamp
                && let Some(value) = cache.1.typed(id).as_ref().and_then(read)
            {
                return value;
            }
        }
        let value = compute();
        let mut cache = self.computed_cache.borrow_mut();
        if cache.0 == stamp {
            cache.1.update_typed(id, |typed| write(typed, value));
        }
        value
    }
    #[inline]
    pub fn effective_opacity(&self, id: NodeId) -> f32 {
        ComputeView(self).effective_opacity(id)
    }
    #[inline]
    pub(crate) fn css_animation_definitions(&self, id: NodeId) -> Vec<CssAnimationDefinition> {
        ComputeView(self)
            .css_animation_definitions_with_composition(id, self.css_composition_can_composite(id))
    }
    #[inline]
    pub fn computed_display(&self, id: NodeId) -> Option<String> {
        ComputeView(self).computed_display(id)
    }
    #[inline]
    pub fn effective_display(&self, id: NodeId) -> Option<String> {
        ComputeView(self).effective_display(id)
    }
    #[inline]
    pub(crate) fn legacy_line_clamp(&self, id: NodeId) -> Option<usize> {
        ComputeView(self).legacy_line_clamp(id)
    }
    #[inline]
    pub(crate) fn legacy_box_vertical(&self, id: NodeId) -> bool {
        ComputeView(self).legacy_box_vertical(id)
    }
    #[inline]
    pub fn establishes_anonymous_table(&self, id: NodeId) -> bool {
        ComputeView(self).establishes_anonymous_table(id)
    }
    #[inline]
    pub(super) fn logical_property(
        &self,
        id: NodeId,
        pseudo: Option<PseudoEl>,
        name: &str,
    ) -> Option<String> {
        ComputeView(self).logical_property(id, pseudo, name)
    }
    #[inline]
    pub fn computed_value(&self, id: NodeId, name: &str) -> Option<String> {
        ComputeView(self).computed_value(id, name)
    }
    #[inline]
    pub fn computed_value_resolved(&self, id: NodeId, name: &str) -> Option<String> {
        ComputeView(self).computed_value_resolved(id, name)
    }
    #[inline]
    pub(crate) fn cached_font_units(
        &self,
        id: NodeId,
        compute: impl FnOnce() -> crate::layout2::Units,
    ) -> crate::layout2::Units {
        ComputeView(self).cached_font_units(id, compute)
    }
    #[inline]
    pub fn font_size_zero(&self, id: NodeId) -> Option<bool> {
        ComputeView(self).font_size_zero(id)
    }
    #[inline]
    pub(crate) fn document_element(&self) -> Option<NodeId> {
        ComputeView(self).document_element()
    }
    #[inline]
    pub(crate) fn is_document_element(&self, id: NodeId) -> bool {
        ComputeView(self).is_document_element(id)
    }
    #[inline]
    pub(crate) fn root_font_px(&self) -> f32 {
        ComputeView(self).root_font_px()
    }
    #[inline]
    pub(super) fn style_scope_root_element(&self, id: NodeId) -> Option<NodeId> {
        ComputeView(self).style_scope_root_element(id)
    }
    #[inline]
    pub(crate) fn font_px(&self, id: NodeId) -> f32 {
        ComputeView(self).font_px(id)
    }
    #[inline]
    pub(crate) fn is_details_summary(&self, id: NodeId) -> bool {
        ComputeView(self).is_details_summary(id)
    }
    #[inline]
    pub fn text_decoration(&self, id: NodeId) -> (bool, bool) {
        ComputeView(self).text_decoration(id)
    }
    #[inline]
    pub(super) fn cascaded(&self, id: NodeId, prop: &str) -> Option<String> {
        ComputeView(self).cascaded(id, prop)
    }
    #[inline]
    pub(crate) fn author_declares(&self, id: NodeId, prop: &str) -> bool {
        ComputeView(self).author_declares(id, prop)
    }
    #[inline]
    pub(crate) fn author_cascades(&self, id: NodeId, prop: &str) -> bool {
        ComputeView(self).author_cascades(id, prop)
    }
    #[inline]
    pub(super) fn cascaded_maps(&self, id: NodeId) -> std::rc::Rc<CascadedMaps> {
        ComputeView(self).cascaded_maps(id)
    }
    #[inline]
    pub(super) fn custom_prop(&self, id: NodeId, name: &str) -> Option<String> {
        ComputeView(self).custom_prop(id, name)
    }
    #[inline]
    pub(super) fn resolve_vars(&self, id: NodeId, value: &str) -> String {
        ComputeView(self).resolve_vars(id, value)
    }
    #[inline]
    pub(super) fn resolve_vars_owned(&self, id: NodeId, value: String) -> String {
        ComputeView(self).resolve_vars_owned(id, value)
    }
    #[inline]
    pub(super) fn resolve_pending_shorthand(
        &self,
        id: NodeId,
        name: &str,
        value: &str,
    ) -> Option<String> {
        ComputeView(self).resolve_pending_shorthand(id, name, value)
    }
    #[inline]
    pub(super) fn resolve_pseudo_pending_shorthand(
        &self,
        id: NodeId,
        which: PseudoEl,
        name: &str,
        value: &str,
    ) -> Option<String> {
        ComputeView(self).resolve_pseudo_pending_shorthand(id, which, name, value)
    }
    #[inline]
    pub(super) fn resolve_pseudo_vars(&self, id: NodeId, which: PseudoEl, value: &str) -> String {
        ComputeView(self).resolve_pseudo_vars(id, which, value)
    }
    #[inline]
    pub fn pseudo_style(&self, id: NodeId, which: PseudoEl, prop: &str) -> Option<String> {
        ComputeView(self).pseudo_style(id, which, prop)
    }
    #[inline]
    pub(crate) fn has_marker_style(&self, id: NodeId) -> bool {
        ComputeView(self).has_marker_style(id)
    }
    #[inline]
    pub(crate) fn has_placeholder_style(&self, id: NodeId) -> bool {
        ComputeView(self).has_placeholder_style(id)
    }
    #[inline]
    pub(crate) fn pseudo_layout_value(
        &self,
        id: NodeId,
        which: PseudoEl,
        prop: &str,
    ) -> Option<String> {
        ComputeView(self).pseudo_layout_value(id, which, prop)
    }
    #[inline]
    pub(crate) fn baked_pseudo_value(
        &self,
        id: NodeId,
        which: PseudoEl,
        prop: &str,
    ) -> Option<String> {
        ComputeView(self).baked_pseudo_value(id, which, prop)
    }
    #[inline]
    pub(crate) fn document_font_set(
        &self,
        id: NodeId,
    ) -> Option<std::sync::Arc<crate::text::FontSet>> {
        ComputeView(self).document_font_set(id)
    }
    #[inline]
    pub(crate) fn scope_font_set(
        &self,
        id: NodeId,
    ) -> Option<std::sync::Arc<crate::text::FontSet>> {
        ComputeView(self).scope_font_set(id)
    }
    #[inline]
    pub(crate) fn retained_box_style(
        &self,
        id: NodeId,
        context: BoxContext,
        compute: impl FnOnce() -> BoxStyle,
    ) -> BoxStyle {
        ComputeView(self).retained_box_style(id, context, compute)
    }
    #[inline]
    pub(crate) fn retained_inline_style(
        &self,
        id: NodeId,
        parent: &InlineStyle,
        base: &url::Url,
        compute: impl FnOnce() -> InlineStyle,
    ) -> InlineStyle {
        ComputeView(self).retained_inline_style(id, parent, base, compute)
    }
    #[inline]
    pub(crate) fn color_scheme(&self, id: NodeId) -> ColorScheme {
        ComputeView(self).color_scheme(id)
    }
    #[inline]
    pub(super) fn is_color_scheme_meta(&self, id: NodeId) -> bool {
        ComputeView(self).is_color_scheme_meta(id)
    }
    #[inline]
    pub(crate) fn size_container_kind(&self, node: NodeId) -> u8 {
        ComputeView(self).size_container_kind(node)
    }
    #[inline]
    pub(in crate::dom) fn registration_document(&self, id: NodeId) -> NodeId {
        ComputeView(self).registration_document(id)
    }
    #[inline]
    pub(in crate::dom) fn property_base(&self, id: NodeId) -> Option<&url::Url> {
        ComputeView(self).property_base(id)
    }
}

#[cfg(test)]
mod typed_memo_tests {
    use super::*;

    #[test]
    fn typed_memo_keeps_unaffected_styles_during_motion_and_rejects_mixed_samples() {
        let mut dom = Dom::parse_document(
            "<style>@keyframes slide { from { transform:translateX(0) } to { transform:translateX(100px) } }
             @keyframes hide { from { visibility:visible } to { visibility:hidden } }
             #p { animation:slide 2s linear both }
             #p.mixed { animation:slide 2s linear both, hide 1s linear both }
             #x { overflow:hidden } #x.open { overflow:auto }</style>
             <div id=p><div id=x></div></div>",
        );
        dom.set_viewport_px(640., 480.);
        let p = dom.get_by_id("p").unwrap();
        let x = dom.get_by_id("x").unwrap();
        dom.update_css_animations(0.);
        dom.update_css_animations(0.5);
        assert!(!dom.animations.supplies_no_values());
        let axes = dom.overflow_axes(x);
        assert_eq!(axes, [crate::layout2::Overflow::Hidden; 2]);
        assert_eq!(
            dom.typed_memo(
                x,
                |row| row.overflow,
                |_, _| unreachable!(),
                || panic!("lost overflow memo")
            ),
            axes
        );
        dom.set_attr(x, "class", "open");
        assert_eq!(dom.overflow_axes(x), [crate::layout2::Overflow::Auto; 2]);
        dom.set_attr(p, "class", "mixed");
        dom.update_css_animations(0.5);
        dom.update_css_animations(1.75);
        assert!(dom.animations.blocks_typed_memo());
        assert!(dom.visibility_hidden(x));
        dom.set_attr(p, "class", "");
        dom.update_css_animations(1.75);
        assert!(!dom.animations.blocks_typed_memo());
        assert!(!dom.visibility_hidden(x));
    }

    #[test]
    fn typed_memo_checks_the_transition_origin_independently() {
        let mut dom = Dom::parse_document(
            "<style>#p { opacity:1; visibility:visible; transition:opacity 2s linear, visibility 2s linear }
             #p.fade { opacity:.3 } #p.hide { opacity:.3; visibility:hidden }</style>
             <div id=p><span id=x>visible</span></div>",
        );
        dom.set_viewport_px(640., 480.);
        let p = dom.get_by_id("p").unwrap();
        let x = dom.get_by_id("x").unwrap();
        dom.update_css_transitions(0.);
        dom.set_attr(p, "class", "fade");
        dom.update_css_transitions(0.);
        dom.update_css_transitions(0.5);
        assert!(dom.css_transitions_active());
        assert!(!dom.transitions.blocks_typed_memo());
        assert!(!dom.visibility_hidden(x));
        dom.set_attr(p, "class", "hide");
        dom.update_css_transitions(0.5);
        dom.update_css_transitions(1.);
        assert!(dom.transitions.blocks_typed_memo());
        assert!(!dom.visibility_hidden(x));
        dom.update_css_transitions(3.);
        assert!(dom.visibility_hidden(x));
    }

    #[test]
    fn typed_memo_follows_class_inheritance_and_sheet_changes() {
        // The memo answers exactly as the string path does after every
        // change that reaches an element's computed values.
        let mut dom = Dom::parse_document(
            "<style>.h{overflow:hidden} .s{overflow-x:scroll} .v{visibility:hidden}\
             .c{visibility:collapse}</style><div id=p><span id=a class=h>x</span></div>",
        );
        let (p, a) = (dom.get_by_id("p").unwrap(), dom.get_by_id("a").unwrap());
        let check = |dom: &Dom| {
            for id in [p, a] {
                let axes = crate::layout2::Overflow::axes_from_longhands(
                    dom.computed_value_resolved(id, "overflow-x"),
                    dom.computed_value_resolved(id, "overflow-y"),
                );
                assert_eq!(dom.overflow_axes(id), axes);
                // The typed answer is read twice: the second comes from the memo.
                assert_eq!(dom.overflow_axes(id), axes);
                let hidden = matches!(
                    dom.computed_value(id, "visibility").as_deref(),
                    Some("hidden" | "force-hidden" | "collapse")
                );
                assert_eq!(dom.visibility_hidden(id), hidden);
                assert_eq!(dom.visibility_hidden(id), hidden);
            }
        };
        check(&dom);
        dom.set_attr(a, "class", "s");
        check(&dom);
        dom.set_attr(p, "class", "v");
        check(&dom);
        assert!(dom.visibility_hidden(a), "inherited from the parent");
        dom.set_attr(p, "class", "");
        check(&dom);
        dom.set_attr(a, "style", "visibility:collapse;overflow:clip auto");
        check(&dom);
        let style = dom.create_element("style");
        let css = dom.create_text("span{visibility:hidden!important}");
        dom.append(style, css);
        let head = dom.document_element().unwrap();
        dom.append(head, style);
        check(&dom);
        assert!(dom.visibility_hidden(a));
    }
    #[test]
    fn layout_memos_follow_position_containment_and_direction_changes() {
        // `position_scheme`, `paint_contained` and `scroll_reverse` answer
        // from the memo exactly as from the computed strings, through class,
        // inherited-direction and sheet changes.
        use crate::layout2::Pos;
        let mut dom = Dom::parse_document(
            "<style>.a{position:absolute} .s{position:-webkit-sticky} .c{contain:content}\
             .r{direction:rtl} .f{display:flex;flex-direction:row-reverse}</style>\
             <div id=p><div id=x>x</div></div>",
        );
        let (p, x) = (dom.get_by_id("p").unwrap(), dom.get_by_id("x").unwrap());
        let read = |dom: &Dom| {
            let first = (
                dom.position_scheme(x),
                dom.paint_contained(x),
                crate::layout2::scroll_reverse(dom, x),
            );
            assert_eq!(first.0, Pos::of(dom, x));
            assert_eq!(
                first,
                (
                    dom.position_scheme(x),
                    dom.paint_contained(x),
                    crate::layout2::scroll_reverse(dom, x),
                ),
                "the memo repeats the answer"
            );
            first
        };
        assert_eq!(read(&dom), (Pos::Static, false, [false, false]));
        dom.set_attr(x, "class", "a c");
        assert_eq!(read(&dom), (Pos::Absolute, true, [false, false]));
        dom.set_attr(x, "class", "s");
        assert_eq!(read(&dom), (Pos::Sticky, false, [false, false]));
        dom.set_attr(p, "class", "r");
        assert_eq!(
            read(&dom),
            (Pos::Sticky, false, [true, false]),
            "inherited rtl"
        );
        dom.set_attr(x, "class", "f");
        assert_eq!(
            read(&dom),
            (Pos::Static, false, [false, false]),
            "row-reverse in rtl"
        );
        let style = dom.create_element("style");
        let css = dom.create_text("#x{position:fixed;contain:strict}");
        dom.append(style, css);
        let root = dom.document_element().unwrap();
        dom.append(root, style);
        assert_eq!(read(&dom), (Pos::Fixed, true, [false, false]));
    }

    #[test]
    fn the_css_image_memo_follows_classes_inheritance_variables_and_sheets() {
        // `names_css_images` answers as reading the four image-valued
        // properties would, through every change that reaches them.
        let mut dom = Dom::parse_document(
            "<style>.b{background-image:url(b.png)} .c{cursor:url(c.cur),auto}\
             .v{--img:url(v.png)} .u{list-style-image:var(--img)}</style>\
             <div id=p><span id=a>x</span></div>",
        );
        let (p, a) = (dom.get_by_id("p").unwrap(), dom.get_by_id("a").unwrap());
        let check = |dom: &Dom| {
            for id in [p, a] {
                let names = Dom::CSS_IMAGE_PROPERTIES.iter().any(|property| {
                    dom.computed_value_resolved(id, property)
                        .is_some_and(|value| {
                            !css_image_urls(&value, dom.device_pixel_ratio()).is_empty()
                        })
                });
                assert_eq!(dom.names_css_images(id), names);
                assert_eq!(dom.names_css_images(id), names);
            }
        };
        check(&dom);
        assert!(!dom.names_css_images(a));
        dom.set_attr(a, "class", "b");
        check(&dom);
        assert!(dom.names_css_images(a));
        dom.set_attr(a, "class", "");
        dom.set_attr(p, "class", "c");
        check(&dom);
        assert!(dom.names_css_images(a), "cursor is inherited");
        dom.set_attr(p, "class", "v");
        dom.set_attr(a, "class", "u");
        check(&dom);
        assert!(dom.names_css_images(a), "through an inherited variable");
        dom.set_attr(p, "class", "");
        check(&dom);
        assert!(!dom.names_css_images(a), "the variable is gone");
        let style = dom.create_element("style");
        let css = dom.create_text("span{content:url(s.png)}");
        dom.append(style, css);
        let head = dom.document_element().unwrap();
        dom.append(head, style);
        check(&dom);
        assert!(dom.names_css_images(a));
    }
}
