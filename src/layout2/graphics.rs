//! Renderer-neutral graphical paint extraction from canonical fragments.
//!
//! CSS 2.2 Appendix E remains the ordering authority. This module turns that
//! traversal into a stateful TRust display list; it does not contain Vello,
//! framebuffer, DPI, winit, Ratatui, or terminal-cell types.

use std::collections::{HashMap, HashSet};
use std::f32::consts::{FRAC_PI_2, PI, SQRT_2};
use std::str::FromStr as _;

use url::Url;

use crate::core::{CssPoint, CssSize};
use crate::dom::{Dom, NodeId, PseudoEl};
use crate::render::{
    Affine2d, BlendMode, CompositeOperator, CompositingLayer, CornerRadii, CssAnimationPoint,
    CssAnimationScope, CssPaintAnimation, CssRect, CssTransformFrame, DecorationStyle,
    DisplayCommand, GradientInterpolation, GradientStop, HitRegion, ImageFit, ImageHandle,
    ImageOwner, ImageRequest, ImageSampling, LineCap, LineJoin, MarqueeBehavior, MarqueeDirection,
    MarqueeScope, PagePaint, PaintBrush, PaintColor, PaintLine, PaintShape, PathElement,
    RunSelection, ScrollContainer, StickyConstraint, StrokeStyle, TextDecorationPaint,
    TextShadowPaint, TextSourceSpan, TopLayerEntry,
};

use super::ImageSizes;
use super::NO_NODE;
use super::Units;
use super::flow::{Clip, Frag, FragKind, TopFrag};
use super::inline::{EmptyInlineBox, InlineBoxKey, InlineOpacity, Piece};
use super::overflow::{ScrollAreas, overflow_axes, viewport_overflow_disabled};
use super::style::{BORDER_STYLES, Outline, OutlineStyle, outline_of};
use super::value::{Len, Vp};

mod gauge;
mod paint_cache;
mod range;
mod touch;
pub(crate) use paint_cache::PaintCache;
#[cfg(test)]
pub(crate) use paint_cache::audit::read as audit_read;

/// Computed-style source used by graphical box decoration. Generated boxes
/// retain the originating element plus pseudo identity because they have no
/// addressable DOM node of their own (CSS Pseudo 4 §4.1).
#[derive(Clone, Copy)]
enum PaintStyle {
    Element(NodeId),
    Pseudo(NodeId, PseudoEl),
}

impl PaintStyle {
    fn of(fragment: &Frag) -> Option<Self> {
        fragment
            .paint
            .pseudo
            .map(|(node, pseudo)| Self::Pseudo(node, pseudo))
            .or_else(|| (fragment.node != NO_NODE).then_some(Self::Element(fragment.node)))
    }

    fn node(self) -> NodeId {
        match self {
            Self::Element(node) | Self::Pseudo(node, _) => node,
        }
    }

    fn image_owner(self, property: &'static str) -> ImageOwner {
        ImageOwner::Css {
            node: self.node(),
            pseudo: match self {
                Self::Element(_) => None,
                Self::Pseudo(_, pseudo) => Some(pseudo),
            },
            property,
        }
    }

    fn value(self, dom: &Dom, property: &str) -> Option<String> {
        match self {
            Self::Element(NO_NODE) => None,
            Self::Element(node) => dom.computed_value_resolved(node, property),
            Self::Pseudo(node, pseudo) => dom.pseudo_layout_value(node, pseudo, property),
        }
    }

    fn content_skipped(self, dom: &Dom) -> bool {
        // CSS Containment 2 #skips-its-contents and CSS Pseudo 4
        // #generated-content: generated children belong to their host's
        // contents. A top-layer backdrop is a separate box behind the host.
        let include_own = matches!(self, Self::Pseudo(_, pseudo) if pseudo != PseudoEl::Backdrop);
        content_paint_skipped(dom, self.node(), include_own)
    }
}

fn content_paint_skipped(dom: &Dom, node: NodeId, include_own: bool) -> bool {
    node != NO_NODE
        && (dom.inside_skipped_contents(node) || (include_own && dom.skips_contents(node)))
}

fn fragment_paint_skipped(dom: &Dom, frag: &Frag) -> bool {
    PaintStyle::of(frag).is_some_and(|style| style.content_skipped(dom))
}

fn fragment_skips_children(dom: &Dom, frag: &Frag) -> bool {
    frag.paint.skips_contents
        || fragment_paint_skipped(dom, frag)
        || (frag.node != NO_NODE && dom.skips_contents(frag.node))
}

struct Builder<'a> {
    dom: &'a Dom,
    /// CSS Backgrounds 3 #body-background: canvas propagation is constant
    /// during this immutable paint transaction. Recompute for each paint so
    /// root/body style changes cannot leave a stale source behind.
    document_root: Option<NodeId>,
    canvas_background_source: Option<NodeId>,
    base: &'a Url,
    images: &'a ImageSizes,
    fixed: &'a [Frag],
    viewport_w: f32,
    viewport_h: f32,
    /// Canvas background layers with `background-attachment: fixed`, pinned
    /// to the viewport below the scrolling document.
    fixed_under: Vec<DisplayCommand>,
    fixed_depth: usize,
    /// Finite extent used when a CSS clip is unbounded on one axis. CSS
    /// Overflow L3 §3 defines that axis as unclipped; display-list paths,
    /// unlike CSS clip edges, cannot contain ±∞, so the extent must cover the
    /// paintable document and leave the final viewport clip to the compositor.
    clip_extent: CssRect,
    commands: Vec<DisplayCommand>,
    lines: Vec<PaintLine>,
    image_requests: Vec<ImageRequest>,
    image_owners: Vec<ImageOwner>,
    canvas_images: Vec<(NodeId, crate::render::CanvasImage)>,
    image_handles: rustc_hash::FxHashSet<ImageHandle>,
    scroll_containers: Vec<ScrollContainer>,
    scrolling: std::borrow::Cow<'a, ScrollAreas>,
    sticky_constraints: Vec<StickyConstraint>,
    sticky_indices: rustc_hash::FxHashMap<NodeId, usize>,
    marquee_scopes: rustc_hash::FxHashMap<NodeId, MarqueeScope>,
    /// CSS 2.2 `clip:rect()` regions keyed by the positioned element that
    /// establishes them. Unlike overflow clips these are not represented in
    /// the fragment geometry, so the paint adapter carries them down the flat
    /// ancestor chain for every descendant command.
    legacy_clips: rustc_hash::FxHashMap<NodeId, CssRect>,
    /// Blockified replaced elements have a principal border box separate
    /// from their anonymous content line. Keep its used geometry for radii.
    replaced_border_boxes: rustc_hash::FxHashMap<NodeId, CssRect>,
    /// Some hit region belongs to a media element (`note_media_hit`).
    has_media_hits: bool,
    /// Overflow clips round the padding edge, independently of whether the
    /// box exposes a user scrolling mechanism (hidden/clip do not).
    rounded_overflow_clips: rustc_hash::FxHashMap<NodeId, PaintShape>,
    /// Keep rectangular overflow clips attached to their generating boxes.
    /// A flattened fragment clip loses which side of a scroll transform each
    /// edge belongs on, especially at a child document's viewport boundary.
    overflow_clips: rustc_hash::FxHashMap<NodeId, Clip>,
    scroll_tree: std::borrow::Cow<'a, super::spatial::ScrollTree>,
    patch_boundaries: Vec<super::GraphicalPatchBoundary>,
    boundaries: Vec<super::GraphicalBoundary>,
    /// Absolute overflow clips already active in the display list. A clip
    /// inherited from outside a transformed stacking context must be pushed
    /// before that transform and retained for the context's descendants.
    hard_clips: Vec<CssRect>,
    transformed_clips: Vec<CssRect>,
    /// Scrollports already emitted around the current paint subtree. Scroll
    /// clipping is in the scroll container's coordinate system, so a
    /// descendant stacking-context transform must be nested inside these
    /// clips rather than wrapping them. Keeping the active prefix lets the
    /// ordinary fragment painter add only newly-entered scrollports.
    scroll_nodes: Vec<(NodeId, bool)>,
    scroll_indices: rustc_hash::FxHashMap<NodeId, usize>,
    /// Some box has a `backdrop-filter`: groups for every Backdrop Root
    /// trigger are then emitted so backdrop filters stop at the right
    /// element (Filter Effects 2 #BackdropRoot).
    backdrop_filters: bool,
    /// Per element whose text a run lays out: its `::selection` paint, or
    /// `None` where `user-select` is `none` (`Builder::run_selection`).
    selection_paint: rustc_hash::FxHashMap<NodeId, Option<crate::render::HighlightPaint>>,
    /// Used `user-select` values resolved so far (`Dom::user_select_memo`).
    user_select: rustc_hash::FxHashMap<NodeId, crate::dom::UserSelect>,
    /// The last element `run_selection` resolved: consecutive runs mostly
    /// share one.
    last_selection_paint: Option<(NodeId, Option<crate::render::HighlightPaint>)>,
    /// The document styles `::selection` (`Dom::has_selection_rules`).
    selection_rules: bool,
    /// UTF-16 boundary indexes for original Text data copied by transformed
    /// runs. A long node split over many lines is indexed only once.
    original_text_indices: rustc_hash::FxHashMap<NodeId, Vec<usize>>,
    /// Elements whose images are replaced content (`PagePaint::replaced_images`).
    replaced_images: HashSet<NodeId>,
    /// Source order used when one inline formatting context interleaves
    /// generated opacity groups and its separately laid positioned boxes.
    inline_source_order: std::cell::OnceCell<InlineSourceOrder>,
    /// The retained leaf cache of this paint (`paint_cache`); `None` paints
    /// every fragment afresh.
    retained: Option<Box<paint_cache::Session>>,
    /// What the leaf being recorded reads and requests (`paint_cache`).
    recording: std::cell::RefCell<Option<paint_cache::Recording>>,
}

/// Whether `fragment` or a descendant has a `backdrop-filter`.
fn has_backdrop_filter(fragment: &Frag) -> bool {
    fragment.paint.backdrop || fragment.children.iter().any(has_backdrop_filter)
}

impl<'a> Builder<'a> {
    /// What a selection makes of a text run (Selection API §2): the DOM text
    /// it lays out, unless its element's used `user-select` is `none` (CSS
    /// UI 4 #content-selection: such text neither starts nor shows a
    /// selection), and how its originating element's `::selection` paints
    /// (CSS Pseudo 4 #highlight-styling). The element is the parent of the
    /// run's Text node, which a selection's highlight belongs to.
    fn run_selection(&mut self, sources: &[TextSourceSpan], style: PaintStyle) -> RunSelection {
        let Some(element) = sources
            .first()
            .and_then(|span| self.dom.node(span.node).parent)
        else {
            return RunSelection::default();
        };
        let paint = match self.last_selection_paint {
            Some((last, paint)) if last == element => paint,
            _ => {
                let (dom, rules) = (self.dom, self.selection_rules);
                let user_select = &mut self.user_select;
                let paint = *self.selection_paint.entry(element).or_insert_with(|| {
                    (dom.user_select_memo(element, user_select) != crate::dom::UserSelect::None)
                        .then(|| {
                            if rules {
                                super::selection_highlight(dom, element)
                            } else {
                                crate::render::HighlightPaint::Ua
                            }
                        })
                });
                self.last_selection_paint = Some((element, paint));
                paint
            }
        };
        match paint {
            Some(highlight) => RunSelection {
                sources: Some(std::sync::Arc::from(sources)),
                // CSS Text #text-transform-property / CSS Pseudo
                // #first-letter-styling: a pseudo's own transform must not
                // change copied text either. Use the run's actual style.
                original: style
                    .value(self.dom, "text-transform")
                    .filter(|value| value.trim() != "none")
                    .map(|_| {
                        let mut original = sources
                            .iter()
                            .filter_map(|span| {
                                let crate::dom::NodeData::Text(text) =
                                    &self.dom.node(span.node).data
                                else {
                                    return None;
                                };
                                let indices = self
                                    .original_text_indices
                                    .entry(span.node)
                                    .or_insert_with(|| {
                                        let mut indices = Vec::with_capacity(text.len() + 1);
                                        for (byte, c) in text.char_indices() {
                                            indices
                                                .extend(std::iter::repeat_n(byte, c.len_utf16()));
                                        }
                                        indices.push(text.len());
                                        indices
                                    });
                                let start = *indices.get(span.offset as usize)?;
                                let end = *indices.get(span.offset_end as usize)?;
                                Some(crate::render::selection::OriginalText {
                                    node: span.node,
                                    offset: span.offset,
                                    offset_end: span.offset_end,
                                    text: text[start..end].to_string(),
                                })
                            })
                            .collect::<Vec<_>>();
                        original.sort_by_key(|source| (source.node, source.offset));
                        original.into()
                    }),
                highlight,
                ..RunSelection::default()
            },
            None => RunSelection {
                unselectable: true,
                paint_timing_sources: Some(std::sync::Arc::from(sources)),
                ..RunSelection::default()
            },
        }
    }

    fn viewport(&self) -> Vp {
        Vp {
            w: self.viewport_w,
            h: self.viewport_h,
        }
    }

    fn content_skipped(&self, node: NodeId, include_own: bool) -> bool {
        if node == NO_NODE || !self.dom.may_have_content_visibility() {
            return false;
        }
        let skipped = content_paint_skipped(self.dom, node, include_own);
        if let Some(recording) = self.recording.borrow_mut().as_mut() {
            recording.read(paint_cache::Read::ContentVisibility(
                node,
                include_own,
                skipped,
            ));
        }
        skipped
    }

    /// The blockified replaced element's principal border box, if it has one.
    fn replaced_border_box(&self, node: NodeId) -> Option<CssRect> {
        let found = self.replaced_border_boxes.get(&node).copied();
        if let Some(recording) = self.recording.borrow_mut().as_mut() {
            recording.read(paint_cache::Read::ReplacedBorder(node, found));
        }
        found
    }

    /// The decoded size of image `source`, if the page has it.
    fn image_size(&self, source: &str) -> Option<(u32, u32)> {
        let found = self.images.get(source).copied();
        if let Some(recording) = self.recording.borrow_mut().as_mut() {
            recording.read(paint_cache::Read::ImageSize(source.to_string(), found));
        }
        found
    }

    /// The intrinsic ratio of an SVG `source` that has a ratio but no size.
    fn svg_ratio(&self, source: &str) -> Option<f32> {
        let found = paint_cache::svg_ratio(source);
        if let Some(recording) = self.recording.borrow_mut().as_mut() {
            recording.read(paint_cache::Read::SvgRatio(
                source.to_string(),
                found.map(f32::to_bits),
            ));
        }
        found
    }

    /// A painted `Image` replaced the content of `node`.
    fn note_replaced_image(&mut self, node: NodeId) {
        if let Some(recording) = self.recording.get_mut().as_mut() {
            recording.replaced.push(node);
        }
        self.replaced_images.insert(node);
    }

    /// A hit region of `node`: when it is a media element, the paint names
    /// its external playback target (`PagePaint::media_targets`).
    fn note_media_hit(&mut self, node: NodeId) {
        if node != NO_NODE && matches!(self.dom.tag_name(node), Some("video" | "audio")) {
            if let Some(recording) = self.recording.get_mut().as_mut() {
                recording.media_hits = true;
            }
            self.has_media_hits = true;
        }
    }

    // The paint adapter's inputs are distinct borrowed engine products. A
    // parameter object would only move these references without simplifying
    // ownership or call sites.
    #[allow(clippy::too_many_arguments)]
    fn new(
        dom: &'a Dom,
        base: &'a Url,
        images: &'a ImageSizes,
        root: &Frag,
        fixed: &'a [Frag],
        top_layer: &[TopFrag],
        flow_bottom: f32,
        viewport_w: f32,
        viewport_h: f32,
        retained_geometry: Option<&'a super::LayoutFragments>,
    ) -> Self {
        let document_root = dom.document_element();
        let mut this = Self {
            dom,
            document_root,
            canvas_background_source: document_root.map(|root| canvas_background_node(dom, root)),
            base,
            images,
            fixed,
            viewport_w,
            viewport_h,
            fixed_under: Vec::new(),
            fixed_depth: 0,
            clip_extent: paint_extent(root, fixed, top_layer, flow_bottom),
            commands: Vec::new(),
            lines: Vec::new(),
            image_requests: Vec::new(),
            image_owners: Vec::new(),
            canvas_images: Vec::new(),
            image_handles: Default::default(),
            scroll_containers: Vec::new(),
            scrolling: retained_geometry.map_or_else(
                || std::borrow::Cow::Owned(ScrollAreas::for_layout(dom, root, fixed, top_layer)),
                |geometry| std::borrow::Cow::Borrowed(geometry.scroll_areas(dom)),
            ),
            sticky_constraints: Vec::new(),
            sticky_indices: Default::default(),
            marquee_scopes: Default::default(),
            legacy_clips: Default::default(),
            replaced_border_boxes: Default::default(),
            has_media_hits: false,
            rounded_overflow_clips: Default::default(),
            overflow_clips: Default::default(),
            scroll_tree: retained_geometry.map_or_else(
                || {
                    std::borrow::Cow::Owned(super::spatial::ScrollTree::new(
                        dom,
                        root,
                        fixed,
                        top_layer,
                        Vp {
                            w: viewport_w,
                            h: viewport_h,
                        },
                    ))
                },
                |geometry| std::borrow::Cow::Borrowed(geometry.scroll_tree(dom)),
            ),
            patch_boundaries: Vec::new(),
            boundaries: Vec::new(),
            hard_clips: Vec::new(),
            transformed_clips: Vec::new(),
            scroll_nodes: Vec::new(),
            scroll_indices: Default::default(),
            backdrop_filters: has_backdrop_filter(root)
                || fixed.iter().any(has_backdrop_filter)
                || top_layer
                    .iter()
                    .any(|top| has_backdrop_filter(&top.fragment)),
            selection_paint: Default::default(),
            original_text_indices: Default::default(),
            user_select: Default::default(),
            last_selection_paint: None,
            selection_rules: dom.has_selection_rules(),
            replaced_images: Default::default(),
            inline_source_order: Default::default(),
            retained: None,
            recording: Default::default(),
        };
        this.collect_legacy_clips(root);
        this.collect_scroll_containers(root, false);
        this.collect_patch_boundaries(root);
        this.collect_sticky(root);
        this.collect_marquees(root);
        // Fixed-positioned fragments are retained outside the normal-flow
        // fragment tree for compositing. CSS Position 3 changes their
        // containing block and viewport attachment, but descendants still
        // establish ordinary CSS Overflow scroll containers and interaction
        // boundaries.
        for fixed in fixed {
            this.collect_legacy_clips(fixed);
            this.collect_scroll_containers(fixed, true);
            this.collect_patch_boundaries(fixed);
            this.collect_sticky(fixed);
            this.collect_marquees(fixed);
        }
        for top in top_layer {
            this.collect_legacy_clips(&top.fragment);
            this.collect_scroll_containers(&top.fragment, top.fixed);
            this.collect_patch_boundaries(&top.fragment);
            this.collect_sticky(&top.fragment);
            this.collect_marquees(&top.fragment);
        }
        // CSS Position 3 #stacking and #stickypos-insets. Each sticky
        // box forms a stacking context. Index the first constraint per
        // node without changing their order, so many headers don't
        // require a linear search for every stacking context.
        if this.sticky_constraints.len() > 1 {
            this.sticky_indices.reserve(this.sticky_constraints.len());
            for (index, constraint) in this.sticky_constraints.iter().enumerate() {
                this.sticky_indices.entry(constraint.node).or_insert(index);
            }
        }
        for index in 0..this.scroll_containers.len() {
            let node = this.scroll_containers[index].node;
            this.scroll_containers[index].ancestors = this.scroll_ancestor_nodes(node);
        }
        // Unbounded clip axes must also cover content retained outside an
        // iframe's initial viewport, ready to be scrolled into view.
        for container in &this.scroll_containers {
            this.clip_extent.width = this
                .clip_extent
                .width
                .max(container.viewport.x + container.content.width - this.clip_extent.x);
            this.clip_extent.height = this
                .clip_extent
                .height
                .max(container.viewport.y + container.content.height - this.clip_extent.y);
        }
        this
    }

    fn scroll_ancestor_nodes(&self, node: NodeId) -> Vec<NodeId> {
        self.scroll_tree
            .chain(node, false)
            .filter(|link| link.axes.iter().any(|axis| *axis))
            .map(|link| link.scroll_key())
            .collect()
    }

    /// Emit one descendant paint command inside its nearest marquee's fixed
    /// clip and sampled translation. The marquee element's own box paint uses
    /// the ordinary command path, so borders/backgrounds never move.
    fn push_marquee_content(&mut self, node: NodeId, command: DisplayCommand) {
        self.push_clipped_marquee_content(node, command, None);
    }

    fn push_clipped_marquee_content(
        &mut self,
        node: NodeId,
        command: DisplayCommand,
        clip: Option<PaintShape>,
    ) {
        let scope = self.marquee_scope(node, true);
        if let Some(scope) = scope.clone() {
            self.push_marquee_scope(scope);
        }
        let clipped = clip.is_some();
        if let Some(shape) = clip {
            self.commands.push(DisplayCommand::PushClip(shape));
        }
        self.commands.push(command);
        if clipped {
            self.commands.push(DisplayCommand::PopClip);
        }
        if scope.is_some() {
            self.pop_marquee_scope();
        }
    }

    /// CSS Backgrounds 3 #corner-clipping. The border shape limits
    /// pointer hits on the box itself. Keep overflow-visible descendants
    /// independent, and share the clip with both hit-test paths.
    fn push_box_hit(&mut self, hit: HitRegion, shape: PaintShape) {
        let rounded = matches!(shape, PaintShape::RoundedRect { .. });
        if rounded {
            self.commands.push(DisplayCommand::PushClip(shape));
        }
        self.commands.push(DisplayCommand::HitRegion(hit));
        if rounded {
            self.commands.push(DisplayCommand::PopClip);
        }
    }

    // SVG 2 #hit-testing. Graphics in an inline SVG are targets in this
    // document. A referenced SVG image still has only its host image box.
    fn svg_hits(
        &mut self,
        root: NodeId,
        object: CssRect,
        clip: PaintShape,
        inherited: Option<&crate::doc::Link>,
    ) {
        // Hit targets depend on the SVG descendants and referenced resources.
        paint_cache::taint(paint_cache::Taint::Svg);
        let targets = self.dom.svg_hit_targets(root, object);
        if targets.is_empty() {
            return;
        }
        let scroll_target = self.hit_scroll_target(root);
        let scope = self.marquee_scope(root, true);
        if let Some(scope) = scope.clone() {
            self.push_marquee_scope(scope);
        }
        self.commands.push(DisplayCommand::PushClip(clip));
        for target in targets {
            let node = target.node;
            let link = self
                .dom
                .svg_link(node, root, self.base)
                .or_else(|| inherited.cloned());
            self.commands.push(DisplayCommand::HitRegion(HitRegion {
                rect: target.rect,
                geometry: Some(target.geometry),
                node,
                scroll_target,
                actor: interaction_actor(self.dom, node),
                link,
                cursor: cursor_value(self.dom, node).or_else(|| Some("auto".to_owned())),
            }));
        }
        self.commands.push(DisplayCommand::PopClip);
        if scope.is_some() {
            self.pop_marquee_scope();
        }
    }

    // HTML #image-map-processing-model. Areas have no CSS boxes of
    // their own. Put their hit regions in the image's transform and clip
    // stacks in reverse tree order. The earliest matching one wins even
    // when it is a dead area. The image still owns the scroll target.
    fn image_map(&mut self, image: NodeId, content: CssRect, clip: Option<PaintShape>) {
        // Resolution depends on the map's subtree, potentially far away
        // from this fragment. A newly inserted map can also start matching.
        paint_cache::taint(paint_cache::Taint::ImageMap);
        let Some(areas) = self.dom.image_map_areas(image) else {
            return;
        };
        let scroll_target = self.hit_scroll_target(image);
        let scope = self.marquee_scope(image, true);
        if let Some(scope) = scope.clone() {
            self.push_marquee_scope(scope);
        }
        let clipped = clip.is_some();
        if let Some(clip) = clip {
            self.commands.push(DisplayCommand::PushClip(clip));
        }
        for area in areas.iter().rev() {
            let Some(rect) = area.bounds(content) else {
                continue;
            };
            let node = area.node;
            if !self.dom.point_hit_testable(node) {
                continue;
            }
            let clip = area.clip(content);
            let shaped = clip.is_some();
            if let Some(shape) = clip {
                self.commands.push(DisplayCommand::PushClip(shape));
            }
            self.commands.push(DisplayCommand::HitRegion(HitRegion {
                geometry: None,
                rect,
                node,
                scroll_target,
                actor: interaction_actor(self.dom, node),
                link: self.dom.image_map_link(node, self.base),
                cursor: cursor_value(self.dom, node)
                    .or_else(|| cursor_value(self.dom, image))
                    .or_else(|| Some("auto".to_owned())),
            }));
            if shaped {
                self.commands.push(DisplayCommand::PopClip);
            }
        }
        if clipped {
            self.commands.push(DisplayCommand::PopClip);
        }
        if scope.is_some() {
            self.pop_marquee_scope();
        }
    }

    fn marquee_scope(&self, node: NodeId, include_node: bool) -> Option<MarqueeScope> {
        // Most pages have no marquee: skip the flat-tree ancestor walk.
        if self.marquee_scopes.is_empty() {
            return None;
        }
        let mut current = if node == NO_NODE {
            None
        } else if include_node {
            Some(node)
        } else {
            self.dom.parent_flat(node)
        };
        while let Some(id) = current {
            if let Some(scope) = self.marquee_scopes.get(&id) {
                return Some(scope.clone());
            }
            current = self.dom.parent_flat(id);
        }
        None
    }

    fn push_marquee_scope(&mut self, scope: MarqueeScope) {
        self.commands
            .push(DisplayCommand::PushClip(PaintShape::Rect(scope.viewport)));
        self.commands.push(DisplayCommand::BeginMarquee(scope));
    }

    fn pop_marquee_scope(&mut self) {
        self.commands.push(DisplayCommand::EndMarquee);
        self.commands.push(DisplayCommand::PopClip);
    }

    fn image(&mut self, source: String, owner: ImageOwner) -> ImageHandle {
        let handle = ImageHandle::for_source(&source);
        if let Some(recording) = self.recording.get_mut().as_mut()
            && !recording.images.iter().any(|(seen, ..)| *seen == handle)
        {
            recording.images.push((handle, source.clone(), owner));
        }
        if self.image_handles.insert(handle) {
            self.image_requests.push(ImageRequest { handle, source });
            self.image_owners.push(owner);
        }
        handle
    }

    fn replaced_image(&mut self, node: NodeId, source: Option<&String>) -> Option<ImageHandle> {
        // HTML #the-video-element: the poster frame while the show poster
        // flag is set and there is one, else the current frame of video
        // (nothing until the first frame).
        if node != NO_NODE
            && let Some(presentation) = self.dom.media_presentation(node)
        {
            paint_cache::taint(paint_cache::Taint::Media);
            if presentation.show_poster
                && let Some(poster) = source
            {
                return Some(self.image(
                    resolve_image_source(self.base, poster),
                    ImageOwner::Element(node),
                ));
            }
            if presentation.surface == 0
                && let Some(canvas) = self.dom.stream_canvas(node)
            {
                let handle = canvas.handle;
                if self.image_handles.insert(handle) {
                    self.canvas_images.push((node, canvas));
                }
                return Some(handle);
            }
            return (self.dom.tag_name(node) == Some("video"))
                .then(|| ImageHandle::for_video(presentation.surface));
        }
        if source.is_none() && node != NO_NODE && self.dom.canvas_size(node).is_some() {
            paint_cache::taint(paint_cache::Taint::Canvas);
            let canvas = self.dom.canvas_image(node)?;
            let handle = canvas.handle;
            if self.image_handles.insert(handle) {
                self.canvas_images.push((node, canvas));
            }
            Some(handle)
        } else {
            source.map(|source| {
                self.image(
                    resolve_image_source(self.base, source),
                    ImageOwner::Element(node),
                )
            })
        }
    }

    fn effective_clip(&self, node: NodeId, hard: Option<Clip>) -> Option<CssRect> {
        // An ancestor clip already established outside a transformed subtree
        // must not also become a primitive-local clip inside that transform.
        // CSS Transforms 1 #transform-rendering keeps the ancestor's coordinate
        // system fixed; reapplying it clips sprite images before their offset.
        self.clip_chain(node, hard)
            .filter(|clip| !self.transformed_clips.contains(clip))
    }

    fn ancestor_clip(&self, node: NodeId, hard: Option<Clip>) -> Option<CssRect> {
        self.clip_chain(node, hard)
    }

    fn clip_chain(&self, node: NodeId, hard: Option<Clip>) -> Option<CssRect> {
        // CSS Overflow 3 #scrolling / HTML #the-page: a scrollport clips in
        // its own coordinate system, before translating the child canvas.
        // `Frag::clip` flattens those edges for terminal painting/geometry;
        // applying it again inside BeginScroll permanently hides content
        // beyond the initial iframe viewport. The scoped overflow chain below
        // retains each edge at its owner, including clips within the content.
        let clip = hard
            .filter(|_| !self.scroll_nodes.iter().any(|(_, scroll)| *scroll))
            .map(|clip| self.clip_rect(clip));
        let legacy = self.legacy_clip(node);
        if let Some(recording) = self.recording.borrow_mut().as_mut() {
            recording.read(paint_cache::Read::LegacyClip(node, legacy));
        }
        legacy.map_or(clip, |legacy| intersect_css_rects(clip, legacy))
    }

    fn legacy_clip(&self, node: NodeId) -> Option<CssRect> {
        // Only `clip: rect()` regions need the flat-tree ancestor walk.
        if self.legacy_clips.is_empty() {
            return None;
        }
        let mut clip = None;
        let mut current = (node != NO_NODE).then_some(node);
        while let Some(id) = current {
            if let Some(rect) = self.legacy_clips.get(&id) {
                clip = intersect_css_rects(clip, *rect);
            }
            current = self.dom.parent_flat(id);
        }
        clip
    }

    fn collect_legacy_clips(&mut self, fragment: &Frag) {
        if fragment.node != NO_NODE
            && matches!(fragment.kind, FragKind::Block | FragKind::TableCell(_))
        {
            let node = fragment.node;
            if let Some(shape) = rounded_overflow_clip(self.dom, fragment) {
                self.rounded_overflow_clips.insert(node, shape);
            }
            if let Some(clip) = rectangular_overflow_clip(self.dom, fragment) {
                self.overflow_clips.insert(node, clip);
            }
        }
        if fragment.node != NO_NODE
            && matches!(fragment.kind, FragKind::Block)
            && matches!(
                self.dom.tag_name(fragment.node),
                Some("img" | "svg" | "canvas" | "video")
            )
        {
            self.replaced_border_boxes.insert(
                fragment.node,
                CssRect::new(fragment.x, fragment.y, fragment.w, fragment.h),
            );
        }
        if fragment.node != NO_NODE
            && matches!(fragment.kind, FragKind::Block | FragKind::TableCell(_))
            && let Some(rect) = legacy_clip_rect(
                self.dom,
                fragment.node,
                CssRect::new(fragment.x, fragment.y, fragment.w, fragment.h),
            )
        {
            self.legacy_clips.insert(fragment.node, rect);
        }
        for child in &fragment.children {
            self.collect_legacy_clips(child);
        }
    }

    fn clip_rect(&self, clip: Clip) -> CssRect {
        if !(clip.x0.is_finite()
            && clip.y0.is_finite()
            && clip.x1.is_finite()
            && clip.y1.is_finite())
            && let Some(recording) = self.recording.borrow_mut().as_mut()
        {
            recording.read(paint_cache::Read::ClipExtent(self.clip_extent));
        }
        let extent_right = self.clip_extent.x + self.clip_extent.width;
        let extent_bottom = self.clip_extent.y + self.clip_extent.height;
        let x0 = if clip.x0.is_finite() {
            clip.x0
        } else {
            self.clip_extent.x
        };
        let y0 = if clip.y0.is_finite() {
            clip.y0
        } else {
            self.clip_extent.y
        };
        let x1 = if clip.x1.is_finite() {
            clip.x1
        } else {
            extent_right
        };
        let y1 = if clip.y1.is_finite() {
            clip.y1
        } else {
            extent_bottom
        };
        CssRect::new(x0, y0, (x1 - x0).max(0.0), (y1 - y0).max(0.0))
    }

    fn push_hard_clip(&mut self, clip: CssRect) -> bool {
        if self.hard_clips.last() == Some(&clip) {
            return false;
        }
        self.commands
            .push(DisplayCommand::PushClip(PaintShape::Rect(clip)));
        self.hard_clips.push(clip);
        true
    }

    fn pop_hard_clip(&mut self) {
        self.commands.push(DisplayCommand::PopClip);
        self.hard_clips.pop();
    }

    fn push_scroll_ancestors(&mut self, node: NodeId) -> usize {
        self.push_scroll_chain(node, false)
    }

    fn push_scroll_content_chain(&mut self, node: NodeId) -> usize {
        self.push_scroll_chain(node, true)
    }

    /// The scrollports and clips around `node`, innermost first. A
    /// retained leaf checks this iterator against its recorded chain
    /// without allocating a temporary vector for every cache hit.
    fn scroll_chain_links(
        &self,
        node: NodeId,
        include_node: bool,
    ) -> impl Iterator<Item = (NodeId, PaintShape, bool)> + '_ {
        // CSS Overflow 3 §2.3 clips the contents of a scroll container to
        // its scrollport.  A shadow tree is attached to the light tree through
        // its host (DOM §4.2.2), so paint ancestry must cross that boundary:
        // otherwise a custom element's host box is clipped but the image/text
        // painted by its shadow tree escapes the same scrollport.
        self.scroll_tree
            .chain(node, include_node)
            .filter_map(move |link| {
                let id = link.scroll_key();
                let container = self
                    .scroll_indices
                    .get(&id)
                    .map(|&index| &self.scroll_containers[index]);
                let shape = self
                    .rounded_overflow_clips
                    .get(&id)
                    .cloned()
                    .or_else(|| {
                        container.map(|container| {
                            // The scrollport continues to size the scrolling
                            // area even when overflow-clip-margin clips earlier.
                            let viewport = container.viewport;
                            let bounds = link.viewport_clip().map_or(viewport, |clip| {
                                let x = clip.x.max(viewport.x);
                                let y = clip.y.max(viewport.y);
                                let end_x = (clip.x + clip.width).min(viewport.x + viewport.width);
                                let end_y =
                                    (clip.y + clip.height).min(viewport.y + viewport.height);
                                CssRect::new(x, y, (end_x - x).max(0.), (end_y - y).max(0.))
                            });
                            PaintShape::Rect(bounds)
                        })
                    })
                    .or_else(|| {
                        self.overflow_clips
                            .get(&id)
                            .map(|clip| PaintShape::Rect(self.clip_rect(*clip)))
                    })
                    .or_else(|| link.picker_clip().map(PaintShape::Rect));
                Some((
                    id,
                    shape?,
                    container.is_some_and(|container| container.textarea.is_none())
                        && link.axes.iter().any(|axis| *axis),
                ))
            })
    }

    fn push_scroll_chain(&mut self, node: NodeId, include_node: bool) -> usize {
        if node == NO_NODE {
            return 0;
        }
        // Painting and the retained record use outermost-first order.
        let mut chain: Vec<_> = self.scroll_chain_links(node, include_node).collect();
        chain.reverse();
        if let Some(recording) = self.recording.get_mut().as_mut() {
            recording.read_chain(node, include_node, &chain);
        }
        let common = self
            .scroll_nodes
            .iter()
            .zip(&chain)
            .take_while(|(active, requested)| active.0 == requested.0 && active.1 == requested.2)
            .count();
        // Paint traversal is properly nested: a caller can only request the
        // active ancestor chain or extend it. If a future paint path violates
        // that invariant, retain the complete requested chain instead of
        // dropping an outer clip; the normal pop below restores the active
        // prefix after the nested scope.
        let common = if common == self.scroll_nodes.len() {
            common
        } else {
            0
        };
        for (node, shape, scroll) in &chain[common..] {
            self.commands.push(DisplayCommand::PushClip(shape.clone()));
            if *scroll {
                self.commands.push(DisplayCommand::BeginScroll(*node));
            }
        }
        self.scroll_nodes.extend(
            chain[common..]
                .iter()
                .map(|(node, _, scroll)| (*node, *scroll)),
        );
        chain.len() - common
    }

    fn pop_scroll_ancestors(&mut self, count: usize) {
        for _ in 0..count {
            if self.scroll_nodes.pop().is_some_and(|(_, scroll)| scroll) {
                self.commands.push(DisplayCommand::EndScroll);
            }
            self.commands.push(DisplayCommand::PopClip);
        }
    }

    fn collect_scroll_containers(&mut self, fragment: &Frag, fixed: bool) {
        if fragment_paint_skipped(self.dom, fragment) {
            return;
        }
        let node = fragment.node;
        if let Some(owner) = fragment.select_popup()
            && let Some(area) = self
                .scrolling
                .pickers
                .iter()
                .find(|area| area.node == owner)
                .copied()
            && area.axes.iter().any(|&axis| axis)
        {
            // CSS Position 4 #top-styling and CSS Overscroll 1
            // #scroll-chain. The menu has no scrollable ancestors
            // between it and the viewport, even inside an overflow box.
            let key = crate::render::picker_scroll_key(owner);
            let read = |name: &str| {
                self.dom
                    .pseudo_layout_value(owner, crate::dom::PseudoEl::SelectPicker, name)
            };
            let visible = !matches!(read("visibility").as_deref(), Some("hidden" | "collapse"));
            self.scroll_indices
                .insert(key, self.scroll_containers.len());
            self.scroll_containers.push(ScrollContainer {
                node: key,
                actor: self
                    .scroll_actor(owner)
                    .map(crate::render::picker_scroll_key),
                viewport: area.viewport,
                content: area.content,
                offset: area.clamp(self.dom.select_popup_offset(owner).unwrap_or_default()),
                horizontal: visible && fragment.paint.overflow[0].user_scrollable(),
                vertical: visible && fragment.paint.overflow[1].user_scrollable(),
                reverse: area.reverse,
                contain_overscroll: ["overscroll-behavior-x", "overscroll-behavior-y"]
                    .map(|name| matches!(read(name).as_deref(), Some("none" | "contain"))),
                fixed,
                ..Default::default()
            });
        }
        if node != NO_NODE && self.scroll_tree.axes(node).into_iter().any(|axis| axis) {
            let tag = self.dom.tag_name(node);
            let nested_viewport = self.dom.is_child_viewport(node);
            let viewport = if nested_viewport {
                fragment.content_box()
            } else {
                fragment.scroll_padding_box()
            };
            if tag == Some("input") && self.collect_input_scrollport(node, fixed) {
                // The native editor owns this port. Its outer control
                // does not contribute an additional block scroller.
            } else if tag == Some("textarea") {
                if let Some((_, piece)) = super::control_piece(fragment, node) {
                    self.collect_textarea_scrollport(piece, viewport, fixed);
                }
            } else {
                let extent = self.scrolling.nodes.get(&node);
                let content = CssSize::new(
                    extent
                        .map_or(viewport.width, |r| r.width as f32)
                        .max(viewport.width),
                    extent
                        .map_or(viewport.height, |r| r.height as f32)
                        .max(viewport.height),
                );
                self.add_scroll_container(ScrollContainer {
                    node,
                    actor: self.scroll_actor(node),
                    viewport,
                    content,
                    offset: CssPoint::new(
                        self.dom.scroll_metric(node, 1).unwrap_or(0.0) as f32,
                        self.dom.scroll_metric(node, 0).unwrap_or(0.0) as f32,
                    ),
                    // HTML's nested viewport supplies scroll mechanisms only
                    // on axes whose child document overflows that viewport.
                    horizontal: fragment.paint.overflow[0].user_scrollable()
                        || (nested_viewport && content.width > viewport.width),
                    vertical: fragment.paint.overflow[1].user_scrollable()
                        || (nested_viewport && content.height > viewport.height),
                    fixed,
                    ..Default::default()
                });
            }
        }
        if let FragKind::Line(line) = &fragment.kind {
            for piece in &line.pieces {
                if piece.replaced_box.is_none() || !matches!(piece.item.kind, super::ItemKind::Form)
                {
                    continue;
                }
                let node = piece.item.node;
                match self.dom.tag_name(node) {
                    Some("input") => {
                        self.collect_input_scrollport(node, fixed);
                    }
                    Some("textarea") if !line.sideways => {
                        if let Some(viewport) =
                            super::overflow::inline_textarea_scrollport(fragment, piece)
                        {
                            self.collect_textarea_scrollport(piece, viewport, fixed);
                        }
                    }
                    _ => {}
                }
            }
        }
        if !fragment.paint.skips_contents && (node == NO_NODE || !self.dom.skips_contents(node)) {
            for child in &fragment.children {
                self.collect_scroll_containers(child, fixed);
            }
        }
    }

    /// Single-line editors can reuse their shaped run at any offset.
    /// A short value needs no scroll commands or extra display-list data.
    fn collect_input_scrollport(&mut self, node: NodeId, fixed: bool) -> bool {
        let Some(link) = self.scroll_tree.scrollport(node) else {
            return false;
        };
        let Some((viewport, content)) = link.input_area() else {
            return false;
        };
        let Some(extra) = link.input_range.filter(|&value| value > 0.) else {
            return true;
        };
        if self.scroll_indices.contains_key(&node) {
            return true;
        }
        let reverse = super::overflow::scroll_reverse(self.dom, node);
        let offset = |axis: usize| {
            if !link.axes[axis] {
                return 0.;
            }
            let value = self.dom.scroll_metric(node, (1 - axis) as u8).unwrap_or(0.);
            super::clamp_scroll_axis(value, f64::from(extra), reverse[axis]) as f32
        };
        let offset = CssPoint::new(offset(0), offset(1));
        self.add_scroll_container(ScrollContainer {
            node,
            actor: self.scroll_actor(node),
            viewport,
            content,
            offset,
            horizontal: link.axes[0],
            vertical: link.axes[1],
            fixed,
            ..Default::default()
        });
        true
    }

    fn collect_textarea_scrollport(
        &mut self,
        piece: &super::inline::Piece,
        viewport: CssRect,
        fixed: bool,
    ) {
        let node = piece.item.node;
        // A new offset requires a new window of laid lines from the actor.
        let Some(actor) = self.scroll_actor(node) else {
            return;
        };
        let [horizontal, vertical] = super::overflow::textarea_overflow(self.dom, node)
            .map(super::overflow::Overflow::user_scrollable);
        if self.scroll_indices.contains_key(&node) || !(horizontal || vertical) {
            return;
        }
        self.add_scroll_container(ScrollContainer {
            node,
            actor: Some(actor),
            viewport,
            content: CssSize::new(viewport.width, viewport.height),
            textarea: Some(crate::render::TextareaScrollContent {
                value: piece.control_text.clone(),
                padding: CssSize::new(
                    (viewport.width - piece.paint_width).max(0.0),
                    (viewport.height - piece.paint_height).max(0.0),
                ),
            }),
            offset: piece
                .control_text
                .as_ref()
                .map_or(CssPoint::default(), |text| text.scroll),
            horizontal,
            vertical,
            fixed,
            ..Default::default()
        });
    }

    fn hit_scroll_target(&self, node: NodeId) -> Option<NodeId> {
        let target = self.input_scroll_target(node);
        if let Some(recording) = self.recording.borrow_mut().as_mut() {
            recording.read(paint_cache::Read::ScrollTarget(node, target));
        }
        target
    }

    fn input_scroll_target(&self, node: NodeId) -> Option<NodeId> {
        if self.scroll_indices.is_empty() {
            return None;
        }
        // CSS Overscroll Behavior #scroll-chain follows containing blocks.
        // Inline hits without a box of their own use their flat parent's space.
        let mut owner = node;
        while owner != NO_NODE && !self.scroll_tree.has_space(owner) {
            owner = self.dom.parent_flat(owner)?;
        }
        self.scroll_tree
            .chain(owner, true)
            .find(|link| self.scroll_indices.contains_key(&link.scroll_key()))
            .map(|link| link.scroll_key())
    }

    fn scroll_actor(&self, node: NodeId) -> Option<NodeId> {
        if self.dom.render_live() {
            Some(node)
        } else {
            self.dom
                .internal_marker(node, "data-trust-node")
                .and_then(|value| value.parse().ok())
        }
    }

    fn add_scroll_container(&mut self, mut container: ScrollContainer) {
        let node = container.node;
        // CSS Overflow 3 #scroll-visibility also applies to a wheel over a
        // visible descendant. Keep the scrollport for programmatic scrolling.
        if self.dom.visibility_hidden(node) {
            container.horizontal = false;
            container.vertical = false;
        }
        container.reverse = super::overflow::scroll_reverse(self.dom, node);
        container.contain_overscroll =
            ["overscroll-behavior-x", "overscroll-behavior-y"].map(|property| {
                self.dom
                    .computed_value_resolved(node, property)
                    .is_some_and(|v| matches!(v.trim(), "contain" | "none"))
            });
        self.scroll_indices
            .entry(node)
            .or_insert(self.scroll_containers.len());
        self.scroll_containers.push(container);
    }

    fn collect_patch_boundaries(&mut self, fragment: &Frag) {
        if fragment.node != NO_NODE
            && !self.dom.is_scroll_container(fragment.node)
            && !self.dom.is_hscroll_container(fragment.node)
            && self
                .dom
                .establishes_independent_formatting_context(fragment.node)
            && let Some(actor) = if self.dom.render_live() {
                Some(fragment.node)
            } else {
                self.dom
                    .internal_marker(fragment.node, "data-trust-node")
                    .and_then(|value| value.parse().ok())
            }
        {
            self.patch_boundaries.push(super::GraphicalPatchBoundary {
                actor,
                node: fragment.node,
            });
        }
        for child in &fragment.children {
            self.collect_patch_boundaries(child);
        }
    }

    fn collect_sticky(&mut self, fragment: &Frag) {
        self.sticky_constraints.extend(
            super::sticky::collect(
                self.dom,
                fragment,
                Vp {
                    w: self.viewport_w,
                    h: self.viewport_h,
                },
                Some(&self.scrolling),
            )
            .into_iter()
            .map(|geometry| geometry.constraint),
        );
    }

    fn collect_marquees(&mut self, fragment: &Frag) {
        if fragment.node != NO_NODE && self.dom.tag_name(fragment.node) == Some("marquee") {
            let viewport = fragment.scroll_padding_box();
            let content = marquee_content_bounds(fragment).unwrap_or(viewport);
            let behavior = match self
                .dom
                .attr(fragment.node, "behavior")
                .map(str::trim)
                .map(str::to_ascii_lowercase)
                .as_deref()
            {
                Some("slide") => MarqueeBehavior::Slide,
                Some("alternate") => MarqueeBehavior::Alternate,
                _ => MarqueeBehavior::Scroll,
            };
            let direction = match self
                .dom
                .attr(fragment.node, "direction")
                .map(str::trim)
                .map(str::to_ascii_lowercase)
                .as_deref()
            {
                Some("right") => MarqueeDirection::Right,
                Some("up") => MarqueeDirection::Up,
                Some("down") => MarqueeDirection::Down,
                _ => MarqueeDirection::Left,
            };
            let mut delay_ms = self
                .dom
                .attr(fragment.node, "scrolldelay")
                .and_then(crate::dom::non_negative_integer)
                .unwrap_or(85);
            if self.dom.attr(fragment.node, "truespeed").is_none() && delay_ms < 60 {
                delay_ms = 60;
            }
            let scroll_distance = self
                .dom
                .attr(fragment.node, "scrollamount")
                .and_then(crate::dom::non_negative_integer)
                .unwrap_or(6) as f32;
            let loop_count = self
                .dom
                .attr(fragment.node, "loop")
                .and_then(crate::dom::non_negative_integer)
                .filter(|count| *count >= 1);
            let pause = self.dom.marquee_pause(fragment.node);
            self.marquee_scopes.insert(
                fragment.node,
                MarqueeScope {
                    viewport,
                    content,
                    behavior,
                    direction,
                    scroll_interval_seconds: delay_ms as f32 / 1_000.0,
                    scroll_distance,
                    loop_count,
                    running: pause.stopped_at.is_none(),
                    paused_at_seconds: pause.stopped_at,
                    paused_total_seconds: pause.paused_total,
                },
            );
        }
        for child in &fragment.children {
            self.collect_marquees(child);
        }
    }
}

fn marquee_content_bounds(fragment: &Frag) -> Option<CssRect> {
    fn union(a: CssRect, b: CssRect) -> CssRect {
        let left = a.x.min(b.x);
        let top = a.y.min(b.y);
        let right = (a.x + a.width).max(b.x + b.width);
        let bottom = (a.y + a.height).max(b.y + b.height);
        CssRect::new(left, top, right - left, bottom - top)
    }
    fn collect(fragment: &Frag, bounds: &mut Option<CssRect>) {
        let rect = CssRect::new(
            fragment.x,
            fragment.y,
            fragment.w.max(0.0),
            fragment.h.max(0.0),
        );
        *bounds = Some(bounds.map_or(rect, |old| union(old, rect)));
        for child in &fragment.children {
            collect(child, bounds);
        }
    }
    let mut bounds = None;
    for child in &fragment.children {
        collect(child, &mut bounds);
    }
    bounds
}

#[allow(clippy::too_many_arguments)]
pub(super) fn paint(
    dom: &Dom,
    base: &Url,
    images: &ImageSizes,
    root: &Frag,
    fixed: &[Frag],
    top_layer: &[TopFrag],
    flow_bottom: f32,
    viewport_w: f32,
    viewport_h: f32,
) -> (
    PagePaint,
    Vec<super::GraphicalPatchBoundary>,
    Vec<super::GraphicalBoundary>,
) {
    paint_in_spaces(
        dom,
        base,
        images,
        root,
        fixed,
        top_layer,
        flow_bottom,
        viewport_w,
        viewport_h,
        None,
        false,
    )
}

/// Paint retained fragments. With `cache`, a live Dom's retained leaf cache
/// (`paint_cache`) supplies what it can prove unchanged.
pub(super) fn paint_retained(
    dom: &Dom,
    base: &Url,
    images: &ImageSizes,
    fragments: &super::LayoutFragments,
    cache: bool,
) -> (
    PagePaint,
    Vec<super::GraphicalPatchBoundary>,
    Vec<super::GraphicalBoundary>,
) {
    paint_in_spaces(
        dom,
        base,
        images,
        &fragments.root,
        &fragments.fixed,
        &fragments.top_layer,
        fragments.flow_bottom,
        fragments.viewport.width,
        fragments.viewport.height,
        Some(fragments),
        cache,
    )
}

type Painted = (
    PagePaint,
    Vec<super::GraphicalPatchBoundary>,
    Vec<super::GraphicalBoundary>,
);

/// One paint, through the retained leaf cache when `cache` and the Dom allow
/// it. With verification on (`TRUST_PAINT_VERIFY`, always under `cfg(test)`)
/// the result is compared with a full paint by a fresh builder; the full
/// result wins and the cache is dropped on any difference (tests panic).
#[allow(clippy::too_many_arguments)]
fn paint_in_spaces(
    dom: &Dom,
    base: &Url,
    images: &ImageSizes,
    root: &Frag,
    fixed: &'_ [Frag],
    top_layer: &[TopFrag],
    flow_bottom: f32,
    viewport_w: f32,
    viewport_h: f32,
    retained_geometry: Option<&super::LayoutFragments>,
    cache: bool,
) -> Painted {
    let run = |cache: bool| {
        paint_once(
            dom,
            base,
            images,
            root,
            fixed,
            top_layer,
            flow_bottom,
            viewport_w,
            viewport_h,
            retained_geometry,
            cache,
        )
    };
    let started = std::time::Instant::now();
    let had_units = dom.has_container_unit_dependencies();
    let (mut painted, mut session) = run(cache);
    // Slider parts and other paint-only styles can make the first read of
    // a container length (CSS Conditional 5 #container-lengths). Publish
    // sizes from the existing complete layout before returning that paint.
    if !had_units
        && dom.has_container_unit_dependencies()
        && dom.document_element() == Some(root.node)
        && super::session::settle_container_sizes(dom, root, fixed, top_layer)
    {
        // Discard chunks built with the old size environment.
        drop(session);
        (painted, session) = run(cache);
    }
    let Some(mut session) = session else {
        return painted;
    };
    let elapsed = started.elapsed();
    let mut mismatch = false;
    if paint_cache::verify_enabled() {
        let (full, _) = run(false);
        if painted != full {
            mismatch = true;
            paint_cache::report_mismatch(&session, dom, &painted, &full);
            session.poison();
            painted = full;
        }
    }
    paint_cache::finish(*session, dom, elapsed, mismatch);
    painted
}

#[allow(clippy::too_many_arguments)]
fn paint_once(
    dom: &Dom,
    base: &Url,
    images: &ImageSizes,
    root: &Frag,
    fixed: &'_ [Frag],
    top_layer: &[TopFrag],
    flow_bottom: f32,
    viewport_w: f32,
    viewport_h: f32,
    retained_geometry: Option<&super::LayoutFragments>,
    cache: bool,
) -> (Painted, Option<Box<paint_cache::Session>>) {
    let mut builder = Builder::new(
        dom,
        base,
        images,
        root,
        fixed,
        top_layer,
        flow_bottom,
        viewport_w,
        viewport_h,
        retained_geometry,
    );
    if cache {
        builder.retained = paint_cache::begin(&mut builder);
    }
    // CSS Backgrounds 3 §§2.11.1–2: the root background becomes the canvas
    // background. For HTML, when the root has its initial transparent/none
    // background, the first BODY child's computed background is propagated to
    // the canvas instead. Its image positioning area remains the root box,
    // while its painting area is the complete canvas, including the margins
    // around a centered body and any viewport space below the document.
    let root_background = if root.node != NO_NODE && builder.document_root == Some(root.node) {
        let canvas = CssRect::new(
            0.0,
            0.0,
            viewport_w.max(root.x + root.w).max(1.0),
            viewport_h.max(flow_bottom).max(root.max_bottom()).max(1.0),
        );
        let style_node = builder.canvas_background_source.unwrap_or(root.node);
        let style = PaintStyle::Element(style_node);
        let color = background_color(dom, style_node).filter(|color| !color.is_transparent());
        // CSS Color Adjust 1 #color-scheme-effect: the root's color scheme
        // sets the canvas surface.
        let surface = canvas_surface(dom, root.node);
        // CSS Compositing 1 #background-blend-mode: blended layers act as if
        // rendered into an isolated group over the background color, whose
        // initial backdrop is transparent black (#isolatedgroups). The canvas
        // surface (CSS Backgrounds 3 §2.11.1) is behind that group and must
        // not take part in the blend. Over an opaque background color the
        // group's result is the same as blending onto the page background.
        if background_blends(dom, style) && !color.is_some_and(is_opaque) {
            paint_isolated_canvas_background(root, style, canvas, color, &mut builder);
            surface
        } else {
            paint_background_images_for_style(
                root,
                style,
                PaintShape::Rect(canvas),
                &mut builder,
                Some(canvas),
                None,
            );
            // The canvas surface is opaque Canvas (white without a dark
            // scheme); a translucent root background color is drawn over it.
            match color {
                Some(color) if !is_opaque(color) => Some(source_over(
                    color,
                    surface.unwrap_or(PaintColor::Rgba(255, 255, 255, 255)),
                )),
                color => color.or(surface),
            }
        }
    } else {
        None
    };
    build_sc(root, &mut builder);
    // v1 graphical patch segments cover document-flow primitives. Fixed-layer
    // ranges live in separate vectors and need a layer discriminator before
    // they can participate; do not publish ambiguous offsets.
    let boundaries = std::mem::take(&mut builder.boundaries);
    let mut patch_boundaries = std::mem::take(&mut builder.patch_boundaries);
    patch_boundaries.sort_unstable_by_key(|boundary| (boundary.actor, boundary.node));
    patch_boundaries.dedup_by_key(|boundary| boundary.actor);
    let primitives = std::mem::take(&mut builder.commands);
    let mut fixed: Vec<_> = fixed.iter().collect();
    fixed.sort_by_key(|fragment| fragment.paint.z.unwrap_or(0));
    let mut fixed_primitives = Vec::new();
    for fragment in fixed {
        let start = builder.commands.len();
        build_sc(fragment, &mut builder);
        let commands = builder.commands.split_off(start);
        fixed_primitives.extend(commands);
    }
    // CSS Positioned Layout 4 §3: each top-layer entry paints as its own
    // stacking context after the document, in ordered-set order. Its fragment
    // was laid against the ICB and carries no DOM-ancestor clipping.
    let mut top_layer_entries = Vec::new();
    for top in top_layer {
        let start = builder.commands.len();
        build_sc(&top.fragment, &mut builder);
        top_layer_entries.push(TopLayerEntry {
            fixed: top.fixed,
            primitives: builder.commands.split_off(start),
        });
    }
    let (width, height) = builder.scrolling.document;
    let width = width.max(viewport_w).max(0.);
    let height = height.max(flow_bottom).max(viewport_h).max(0.);
    let locked = viewport_overflow_disabled(dom);
    if locked[1]
        && let Some((_, principal)) = builder
            .scroll_containers
            .iter_mut()
            .filter(|container| {
                container.vertical
                    && crate::render::picker_scroll_owner(container.node).is_none()
                    && container.textarea.is_none()
                    && container.viewport.width > 0.0
                    && container.viewport.height > 0.0
                    && container.content.height - container.viewport.height > f32::EPSILON
            })
            .filter_map(|container| {
                dom.principal_scroller(container.node, false)
                    .map(|kind| (kind, container))
            })
            .min_by_key(|(kind, _)| *kind)
    {
        principal.principal = true;
    }
    let mut paint = PagePaint {
        width,
        height,
        user_scroll_size: Some(CssSize::new(
            if locked[0] { viewport_w } else { width },
            if locked[1] { viewport_h } else { height },
        )),
        background: root_background,
        lines: builder.lines,
        primitives,
        fixed_under_primitives: std::mem::take(&mut builder.fixed_under),
        fixed_primitives,
        fixed_interleaved: true,
        top_layer: top_layer_entries,
        browser_media: Vec::new(),
        media_targets: Default::default(),
        image_requests: builder.image_requests,
        image_owners: builder.image_owners,
        canvas_images: builder.canvas_images,
        scroll_containers: builder.scroll_containers,
        sticky_constraints: builder.sticky_constraints,
        timeline_origin_ms: dom.document_timeline_origin(),
        replaced_images: std::mem::take(&mut builder.replaced_images),
    };
    if builder.has_media_hits {
        paint.media_targets = media_targets(dom, base, &paint);
    }
    if dom.inline_media() && dom.has_media_controls() {
        use crate::render::media_controls::MediaControlsAnchor;
        // HTML #expose-a-user-interface-to-the-user: an inline media
        // element's controls overlay its box (HTML Rendering: "overlaid
        // above the page content without causing any layout changes").
        paint.collect_browser_media(|hit| {
            let state = dom.media_presentation(hit.node)?.controls?;
            if dom.paint_suppressed(hit.node)
                || dom.visibility_hidden(hit.node)
                || dom.skips_contents(hit.node)
            {
                return None;
            }
            Some(MediaControlsAnchor {
                rect: builder
                    .replaced_border_boxes
                    .get(&hit.node)
                    .copied()
                    .unwrap_or(hit.rect),
                state,
                video: dom.tag_name(hit.node) == Some("video"),
                caption: dom.media_captions(hit.node).and_then(|c| {
                    (!c.data.choices.is_empty()).then(|| {
                        c.data
                            .selected
                            .and_then(|i| c.data.choices.get(i))
                            .cloned()
                            .unwrap_or_default()
                    })
                }),
            })
        });
    }
    let session = builder.retained.take();
    ((paint, patch_boundaries, boundaries), session)
}

/// The external playback target (`layout2::media_target`) of each media
/// element with a hit region in `paint`: what its context menu offers to open
/// in mpv. HTML #the-video-element lets a user agent represent video as "a
/// link to an external video playback utility", and the media elements'
/// User interface section (#attr-media-controls) puts such features in "the
/// media element's context menu", as they "should not interfere with the
/// page's normal rendering".
fn media_targets(dom: &Dom, base: &Url, paint: &PagePaint) -> HashMap<NodeId, Url> {
    let mut targets = HashMap::new();
    let lists = [
        &paint.fixed_under_primitives,
        &paint.primitives,
        &paint.fixed_primitives,
    ]
    .into_iter()
    .chain(paint.top_layer.iter().map(|entry| &entry.primitives));
    for commands in lists {
        for command in commands {
            if let DisplayCommand::HitRegion(hit) = command
                && !targets.contains_key(&hit.node)
                && matches!(dom.tag_name(hit.node), Some("video" | "audio"))
                && let Some(target) = crate::layout2::media_target(dom, base, hit.node)
            {
                targets.insert(hit.node, target);
            }
        }
    }
    targets
}

/// CSS 2.2 Appendix E order for one real stacking context. Opacity and
/// transforms wrap the context atomically, as required by CSS Color and CSS
/// Transforms; children never observe a renderer-specific layer object.
fn build_sc(fragment: &Frag, builder: &mut Builder<'_>) {
    if fragment_paint_skipped(builder.dom, fragment) {
        return;
    }
    let boundary_start = builder.commands.len();
    let boundary_line_start = builder.lines.len();
    let boundary = graphical_boundary(fragment, builder);
    // CSS Overflow 3 §2.3 and CSS Transforms 1 §3: a scrollport is the
    // viewport through which a transformed descendant is seen. Emit the
    // ancestor scrollport before this stacking context's transform, so the
    // scrollport remains fixed in its own coordinate system instead of being
    // scaled/translated along with the page layer.
    let scroll_depth = match fragment.paint.pseudo {
        // CSS Position 4 #top-styling. The backdrop and the select
        // popover are root siblings. Generated picker labels also
        // escape the button's ancestor scroll and clip chain.
        Some((
            _,
            PseudoEl::Backdrop
            | PseudoEl::SelectPicker
            | PseudoEl::PickerBefore
            | PseudoEl::PickerAfter,
        )) => 0,
        // CSS Pseudo 4 #generated-content: other generated children follow
        // their originating element's overflow before applying a transform.
        Some((origin, _)) => builder.push_scroll_content_chain(origin),
        None => builder.push_scroll_ancestors(fragment.node),
    };
    let sticky = match builder.sticky_constraints.as_slice() {
        [] => None,
        [only] => (only.node == fragment.node).then_some(only),
        constraints => builder
            .sticky_indices
            .get(&fragment.node)
            .map(|&i| &constraints[i]),
    };
    let is_sticky = sticky.is_some();
    if let Some(constraint) = sticky {
        builder
            .commands
            .push(DisplayCommand::BeginSticky(constraint.clone()));
    }
    let animation = paint_animation_scope(fragment, builder);
    let transform = paint_transform(fragment, builder);
    let animated_transform = animation
        .as_ref()
        .is_some_and(CssAnimationScope::owns_transform);
    // CSS Overflow 3 §3.1 requires hidden overflow to clip descendants,
    // while CSS Transforms 1 §2 paints a transformed element's layer in its
    // parent stacking context. `Frag::clip` is already in absolute parent
    // coordinates, so establish it before the child's transform; pushing it
    // afterwards would transform the ancestor clip a second time.
    let inherited_clip = (transform.is_some() || animated_transform)
        .then(|| builder.ancestor_clip(fragment.node, fragment.clip))
        .flatten();
    let context_clip = inherited_clip.is_some_and(|clip| builder.push_hard_clip(clip));
    if let Some(clip) = inherited_clip {
        builder.transformed_clips.push(clip);
    }
    if let Some(animation) = &animation {
        builder
            .commands
            .push(DisplayCommand::BeginCssAnimation(animation.clone()));
    }
    let transformed = if let Some(transform) = transform.filter(|_| !animated_transform) {
        builder
            .commands
            .push(DisplayCommand::PushTransform(transform));
        true
    } else {
        false
    };
    // CSS Masking 1 §5: clip the complete stacking context, including its
    // own background, scrolling contents, and hit regions. Keep zero-area
    // clips active; they are how closed drawers suppress all their paint.
    let shape_clip = PaintStyle::of(fragment).and_then(|style| {
        let value = style.value(builder.dom, "clip-path")?;
        super::clip_path::ClipPath::for_fragment(
            builder.dom,
            style.node(),
            &value,
            fragment,
            super::value::Vp {
                w: builder.viewport_w,
                h: builder.viewport_h,
            },
            Some(builder.base),
        )
    });
    if let Some(shape) = &shape_clip {
        builder
            .commands
            .push(DisplayCommand::PushClip(shape.clone()));
    }
    // CSS Masking 1 #placement: filter effects, clipping, masking and
    // opacity apply to the group, in that order.
    let mask = mask_paint(fragment, builder);
    let layers = push_layer(
        fragment,
        builder,
        mask.as_ref().map(|mask| mask.bounds),
        animation
            .as_ref()
            .is_some_and(CssAnimationScope::owns_opacity),
    );
    paint_cache::paint_leaf(fragment, builder);
    let mut positioned = PositionedChildren::default();
    collect_positioned(builder, fragment, &mut positioned);
    positioned.negative.sort_by_key(|(z, _)| *z);
    positioned.positive.sort_by_key(|(z, _)| *z);
    for (_, child) in positioned.negative {
        build_positioned(child, builder, &positioned.inline);
    }
    inflow_backgrounds(fragment, builder);
    paint_floats(fragment, builder);
    inflow_content(fragment, builder);
    for child in positioned.zero {
        build_positioned(child, builder, &positioned.inline);
    }
    for (_, child) in positioned.positive {
        build_positioned(child, builder, &positioned.inline);
    }
    if layers.filtered {
        builder.commands.push(DisplayCommand::PopLayer);
    }
    if let Some(mask) = mask {
        // CSS Masking 1 #MaskValues: the group's alpha is multiplied by the
        // mask layers' combined alpha; uncovered regions are transparent.
        // The layers composite in their own isolated group
        // (#the-mask-composite).
        builder
            .commands
            .push(DisplayCommand::PushLayer(CompositingLayer {
                compose: CompositeOperator::DestinationIn,
                ..CompositingLayer::new(1.0, BlendMode::Normal, std::sync::Arc::from([]))
            }));
        builder.commands.extend(mask.commands);
        builder.commands.push(DisplayCommand::PopLayer);
    }
    if layers.outer {
        builder.commands.push(DisplayCommand::PopLayer);
    }
    if shape_clip.is_some() {
        builder.commands.push(DisplayCommand::PopClip);
    }
    if transformed {
        builder.commands.push(DisplayCommand::PopTransform);
    }
    if animation.is_some() {
        builder.commands.push(DisplayCommand::EndCssAnimation);
    }
    if context_clip {
        builder.pop_hard_clip();
    }
    if inherited_clip.is_some() {
        builder.transformed_clips.pop();
    }
    if is_sticky {
        builder.commands.push(DisplayCommand::EndSticky);
    }
    builder.pop_scroll_ancestors(scroll_depth);
    if let Some((actor, node, rect)) = boundary {
        builder.boundaries.push(super::GraphicalBoundary {
            actor,
            node,
            rect,
            commands: boundary_start..builder.commands.len(),
            lines: boundary_line_start..builder.lines.len(),
        });
    }
}

/// Resolve the CSS Animations keyframe values supported by the graphical
/// display list into retained tracks. CSS Animations 1 §3 samples the
/// animated value without relaying out the document. Insets store deltas from
/// stable layout geometry; transforms own an absolute group matrix, allowing
/// even singular initial transforms to animate. Percentages on `top` use the fixed-position
/// containing block (CSS Positioned Layout 3 §3.5), while transform
/// percentages use the element's own border box (CSS Transforms 1 §9).
fn paint_animation_scope(fragment: &Frag, builder: &Builder<'_>) -> Option<CssAnimationScope> {
    // Scripted stacks (including any CSS effects underneath) are
    // already sampled on the document timeline by the page actor.
    if fragment.node == NO_NODE
        || fragment.paint.pseudo.is_some()
        || builder.dom.has_script_animation(fragment.node)
        || builder.dom.observed_css_animation(fragment.node)
    {
        return None;
    }
    // Terminal layout also builds a graphical snapshot, but its cell
    // compositor does not sample these stacks. Keep its actor sampling.
    if crate::text::cell_metrics().is_some()
        && builder.dom.css_composition_can_composite(fragment.node)
    {
        return None;
    }
    let definitions = builder.dom.css_animation_definitions(fragment.node);
    if definitions.is_empty() {
        return None;
    }
    let retained_stack = builder.dom.css_composition_can_composite(fragment.node);
    if !retained_stack
        && definitions.iter().any(|definition| {
            definition
                .keyframes
                .iter()
                .any(|frame| frame.transform.is_some() || frame.opacity.is_some())
                && builder
                    .dom
                    .css_animation_clock(fragment.node, &definition.name, 0)
                    .is_some()
        })
    {
        // A resident actor samples every transform/opacity stack. Unsupported
        // geometry and animation properties masked by !important must not
        // fall back to an independent, raw-keyframe paint animation.
        return None;
    }
    let units = Units::used(builder.dom, fragment.node);
    let viewport = Vp {
        w: builder.viewport_w,
        h: builder.viewport_h,
    };
    let underlying_top = builder
        .dom
        .computed_value_resolved(fragment.node, "top")
        .as_deref()
        .and_then(|value| Len::parse(value, units, viewport))
        .and_then(|value| value.resolve(Some(builder.viewport_h)))
        .unwrap_or(0.0);
    // The animation scope owns one absolute group opacity (CSS Color 4
    // #transparency); missing endpoints take the underlying value.
    let static_opacity = fragment.paint.opacity.clamp(0.0, 1.0);
    let underlying_opacity = builder
        .dom
        .computed_value_resolved(fragment.node, "opacity")
        .as_deref()
        .and_then(parse_opacity)
        .unwrap_or(1.0);
    // CSS Animations 1 §3.3: missing transform keyframes take the static
    // transform, which the animation replaces while it applies.
    let (reference, transform_origin) = super::transform::animation_origin(
        |property| builder.dom.computed_value_resolved(fragment.node, property),
        units,
        viewport,
        fragment,
    );
    let transform_origin_z = builder
        .dom
        .computed_value_resolved(fragment.node, "transform-origin")
        .and_then(|value| super::transform::origin_depth(&value, units, viewport))
        .unwrap_or(0.);
    let individual_transform = super::transform::animation_individuals(
        |property| builder.dom.computed_value_resolved(fragment.node, property),
        units,
        viewport,
        reference,
    );
    let underlying_transform = builder
        .dom
        .computed_value_resolved(fragment.node, "transform")
        .and_then(|value| super::transform::animation_steps(&value, units, viewport, reference))
        .unwrap_or_default();
    let mut animations = Vec::new();
    let mut occurrences = std::collections::HashMap::<String, usize>::new();
    for definition in definitions {
        let occurrence = occurrences.entry(definition.name.clone()).or_default();
        // Web Animations 1 #playing-an-animation-section: the page actor
        // resolved this animation's start time when it became ready (or holds
        // its current time while paused). Without an actor, a script-free
        // document's animations start with its timeline.
        let (start_seconds, hold_seconds) = builder
            .dom
            .css_animation_clock(fragment.node, &definition.name, *occurrence)
            .map_or(
                (0.0, (!definition.running).then_some(0.0)),
                |(start, hold)| (start as f32, hold.map(|hold| hold as f32)),
            );
        *occurrence += 1;
        let mut opacity = definition
            .keyframes
            .iter()
            .filter_map(|frame| {
                Some(CssAnimationPoint {
                    offset: frame.offset,
                    value: CssPoint::new(parse_opacity(frame.opacity.as_deref()?)?, 0.0),
                })
            })
            .collect::<Vec<_>>();
        complete_animation_track_with(&mut opacity, CssPoint::new(underlying_opacity, 0.0));
        let mut position = definition
            .keyframes
            .iter()
            .filter_map(|frame| {
                let value = frame
                    .top
                    .as_deref()
                    .and_then(|value| Len::parse(value, units, viewport))
                    .and_then(|value| value.resolve(Some(builder.viewport_h)))?;
                Some(CssAnimationPoint {
                    offset: frame.offset,
                    value: CssPoint::new(0.0, value - underlying_top),
                })
            })
            .collect::<Vec<_>>();
        if retained_stack {
            // Mixed layout tracks are sampled by the actor. Applying their
            // keyframes again as a graphical delta would compose `top`
            // twice (and discard an additive underlying inset).
            position.clear();
        }
        let mut transform = definition
            .keyframes
            .iter()
            .filter_map(|frame| {
                Some(CssTransformFrame {
                    offset: frame.offset,
                    steps: super::transform::animation_steps(
                        frame.transform.as_deref()?,
                        units,
                        viewport,
                        reference,
                    )?,
                })
            })
            .collect::<Vec<_>>();
        complete_animation_track(&mut position);
        if !transform.is_empty() {
            transform.sort_by(|a, b| a.offset.total_cmp(&b.offset));
            if transform.first().is_some_and(|frame| frame.offset > 0.0) {
                transform.insert(
                    0,
                    CssTransformFrame {
                        offset: 0.0,
                        steps: underlying_transform.clone(),
                    },
                );
            }
            if transform.last().is_some_and(|frame| frame.offset < 1.0) {
                transform.push(CssTransformFrame {
                    offset: 1.0,
                    steps: underlying_transform.clone(),
                });
            }
        }
        if position.is_empty() && transform.is_empty() && opacity.is_empty() {
            continue;
        }
        animations.push(CssPaintAnimation {
            name: definition.name,
            duration_seconds: definition.duration_seconds,
            delay_seconds: definition.delay_seconds,
            iteration_count: definition.iteration_count,
            direction: definition.direction,
            fill_mode: definition.fill_mode,
            timing_function: definition.timing_function,
            running: definition.running,
            start_seconds,
            hold_seconds,
            position,
            transform,
            transform_origin,
            transform_origin_z,
            individual_transform,
            static_transform: super::transform::matrix(fragment),
            static_opacity,
            opacity,
        });
    }
    let composition = builder
        .dom
        .css_composition_stack(fragment.node)
        .map(|stack| crate::render::ComposedPaint {
            stack,
            units,
            viewport,
            reference,
            origin: transform_origin,
            origin_z: transform_origin_z,
            individuals: individual_transform,
        });
    if composition.is_none() && builder.dom.css_composition_can_composite(fragment.node) {
        return None;
    }
    (!animations.is_empty()).then_some(CssAnimationScope {
        animations,
        composition,
    })
}

/// CSS Animations 1 §3.3 synthesizes missing 0%/100% values from the
/// underlying style. The graphical subset represents that style as a zero
/// delta, so adding endpoints here also makes interpolation well-defined.
fn complete_animation_track(track: &mut Vec<CssAnimationPoint>) {
    complete_animation_track_with(track, CssPoint::default());
}

/// A CSS `<alpha-value>`: a number or percentage, clamped to [0, 1].
fn parse_opacity(value: &str) -> Option<f32> {
    let value = value.trim();
    let number = match value.strip_suffix('%') {
        Some(percent) => percent.trim().parse::<f32>().ok()? / 100.0,
        None => value.parse::<f32>().ok()?,
    };
    number.is_finite().then(|| number.clamp(0.0, 1.0))
}

fn complete_animation_track_with(track: &mut Vec<CssAnimationPoint>, underlying: CssPoint) {
    if track.is_empty() {
        return;
    }
    track.sort_by(|a, b| a.offset.total_cmp(&b.offset));
    if track.first().is_some_and(|point| point.offset > 0.0) {
        track.insert(
            0,
            CssAnimationPoint {
                offset: 0.0,
                value: underlying,
            },
        );
    }
    if track.last().is_some_and(|point| point.offset < 1.0) {
        track.push(CssAnimationPoint {
            offset: 1.0,
            value: underlying,
        });
    }
}

enum PositionedChild<'f> {
    Fragment(&'f Frag),
    Auto(&'f Frag),
    Fixed(usize),
    GeneratedInline(usize),
}

/// One translucent inline box and all the line fragments it occupies.
struct GeneratedInlineGroup<'f> {
    key: InlineBoxKey,
    paint: InlineOpacity,
    lines: Vec<GeneratedInlineLine<'f>>,
}

struct GeneratedInlineLine<'f> {
    fragment: &'f Frag,
    pieces: Vec<&'f Piece>,
    empty_boxes: Vec<EmptyInlineBox>,
}

#[derive(Default)]
struct PositionedChildren<'f> {
    negative: Vec<(i32, PositionedChild<'f>)>,
    zero: Vec<PositionedChild<'f>>,
    positive: Vec<(i32, PositionedChild<'f>)>,
    inline: Vec<GeneratedInlineGroup<'f>>,
    inline_indices: rustc_hash::FxHashMap<InlineBoxKey, usize>,
}

impl<'f> PositionedChildren<'f> {
    fn push(&mut self, z: i32, child: PositionedChild<'f>) {
        match z.cmp(&0) {
            std::cmp::Ordering::Less => self.negative.push((z, child)),
            std::cmp::Ordering::Equal => self.zero.push(child),
            std::cmp::Ordering::Greater => self.positive.push((z, child)),
        }
    }

    fn collect_inline(&mut self, fragment: &'f Frag, line: &'f super::flow::LineFrag) {
        for piece in &line.pieces {
            if let Some((key, paint)) = inline_opacity_box(piece) {
                self.inline_line(fragment, key, paint).pieces.push(piece);
            }
        }
        for empty in &line.empty_boxes {
            if let Some(paint) = empty.entry.opacity_group {
                self.inline_line(fragment, empty.entry.key, paint)
                    .empty_boxes
                    .push(*empty);
            }
        }
    }

    fn inline_line(
        &mut self,
        fragment: &'f Frag,
        key: InlineBoxKey,
        paint: InlineOpacity,
    ) -> &mut GeneratedInlineLine<'f> {
        let group = *self.inline_indices.entry(key).or_insert_with(|| {
            let index = self.inline.len();
            self.inline.push(GeneratedInlineGroup {
                key,
                paint,
                lines: Vec::new(),
            });
            index
        });
        let lines = &mut self.inline[group].lines;
        if lines
            .last()
            .is_none_or(|last| !std::ptr::eq(last.fragment, fragment))
        {
            lines.push(GeneratedInlineLine {
                fragment,
                pieces: Vec::new(),
                empty_boxes: Vec::new(),
            });
        }
        lines.last_mut().unwrap()
    }
}

fn inline_opacity_box(piece: &Piece) -> Option<(InlineBoxKey, InlineOpacity)> {
    piece
        .boxes
        .as_ref()?
        .chain
        .iter()
        .find_map(|entry| entry.opacity_group.map(|paint| (entry.key, paint)))
}

fn build_positioned(
    child: PositionedChild<'_>,
    builder: &mut Builder<'_>,
    inline: &[GeneratedInlineGroup<'_>],
) {
    match child {
        PositionedChild::Fragment(fragment) => build_sc(fragment, builder),
        PositionedChild::Auto(fragment) => build_pseudo(fragment, builder),
        PositionedChild::Fixed(index) => build_fixed(index, builder),
        PositionedChild::GeneratedInline(index) => {
            let group = &inline[index];
            let scroll_depth = builder.push_scroll_content_chain(group.key.0);
            // CSS Color 4 #transparency: composite the whole inline box
            // together, including backgrounds and runs on different lines.
            builder
                .commands
                .push(DisplayCommand::PushLayer(CompositingLayer::new(
                    group.paint.alpha,
                    BlendMode::Normal,
                    std::sync::Arc::from([]),
                )));
            for line in &group.lines {
                paint_fragment_in_scope(line.fragment, builder, Some((group.key, line)));
            }
            builder.commands.push(DisplayCommand::PopLayer);
            builder.pop_scroll_ancestors(scroll_depth);
        }
    }
}

fn build_fixed(index: usize, builder: &mut Builder<'_>) {
    let Some(fragment) = builder.fixed.get(index) else {
        return;
    };
    // CSS Positioned Layout 3 #stacking / CSS2 Appendix E.2: fixed boxes
    // participate at their stacking level and tree position even when they
    // cover the viewport. An auto-z box paints above in-flow backgrounds;
    // moving it into a viewport underlay would let the body hide its pixels.
    let outer = builder.fixed_depth == 0;
    if outer {
        builder.commands.push(DisplayCommand::BeginFixed);
    }
    builder.fixed_depth += 1;
    build_sc(fragment, builder);
    builder.fixed_depth -= 1;
    if outer {
        builder.commands.push(DisplayCommand::EndFixed);
    }
}

/// A graphical patch range must be atomic in CSS 2.2 Appendix-E order and its
/// interior layout must not affect outside layout. A real stacking context is
/// atomic for paint; an independent formatting context provides the layout
/// boundary. Anything less stays on the full-layout fallback.
fn graphical_boundary(fragment: &Frag, builder: &Builder<'_>) -> Option<(usize, NodeId, CssRect)> {
    if fragment.node == NO_NODE
        || !fragment.paint.sc
        || !builder
            .dom
            .establishes_independent_formatting_context(fragment.node)
        || builder.dom.is_scroll_container(fragment.node)
        || builder.dom.is_hscroll_container(fragment.node)
    {
        return None;
    }
    let actor = if builder.dom.render_live() {
        fragment.node
    } else {
        builder
            .dom
            .internal_marker(fragment.node, "data-trust-node")?
            .parse()
            .ok()?
    };
    Some((
        actor,
        fragment.node,
        CssRect::new(fragment.x, fragment.y, fragment.w, fragment.h),
    ))
}

fn build_pseudo(fragment: &Frag, builder: &mut Builder<'_>) {
    paint_cache::paint_leaf(fragment, builder);
    inflow_backgrounds(fragment, builder);
    paint_floats(fragment, builder);
    inflow_content(fragment, builder);
}

fn inflow_backgrounds(fragment: &Frag, builder: &mut Builder<'_>) {
    if fragment_skips_children(builder.dom, fragment) {
        return;
    }
    for child in &fragment.children {
        if child.paint.sc || child.paint.positioned || child.paint.float {
            continue;
        }
        if matches!(child.kind, FragKind::Block | FragKind::TableCell(_)) {
            paint_cache::paint_leaf(child, builder);
        }
        inflow_backgrounds(child, builder);
    }
}

fn inflow_content(fragment: &Frag, builder: &mut Builder<'_>) {
    if fragment_skips_children(builder.dom, fragment) {
        return;
    }
    for child in &fragment.children {
        if child.paint.sc || child.paint.positioned || child.paint.float {
            continue;
        }
        if !matches!(child.kind, FragKind::Block | FragKind::TableCell(_)) {
            paint_cache::paint_leaf(child, builder);
        }
        inflow_content(child, builder);
    }
}

fn paint_floats(fragment: &Frag, builder: &mut Builder<'_>) {
    if fragment_skips_children(builder.dom, fragment) {
        return;
    }
    for child in &fragment.children {
        if child.paint.sc || child.paint.positioned {
            continue;
        }
        if child.paint.float {
            paint_cache::paint_leaf(child, builder);
            inflow_backgrounds(child, builder);
            paint_floats(child, builder);
            inflow_content(child, builder);
        } else {
            paint_floats(child, builder);
        }
    }
}

fn collect_positioned<'a>(
    builder: &Builder<'_>,
    fragment: &'a Frag,
    children: &mut PositionedChildren<'a>,
) {
    if fragment_skips_children(builder.dom, fragment) {
        return;
    }
    let start = children.inline.len();
    for child in &fragment.children {
        if let FragKind::Line(line) = &child.kind {
            children.collect_inline(child, line);
        }
    }
    let groups = start..children.inline.len();
    if groups.is_empty() {
        for child in &fragment.children {
            collect_positioned_child(builder, child, children);
        }
        return;
    }

    // CSS 2 Appendix E #stacking-defs: ties follow logical rendering tree
    // order. Within this IFC the flow pass emits line boxes before the
    // floats, atomic inlines and out-of-flow boxes it has placed. Merge the
    // generated inline groups into that sequence using their source order.
    enum Sibling<'f> {
        Fragment(&'f Frag),
        Generated(usize),
    }
    let mut siblings: Vec<_> = fragment
        .children
        .iter()
        .filter(|child| !matches!(child.kind, FragKind::Line(_)))
        .map(Sibling::Fragment)
        .chain(groups.map(Sibling::Generated))
        .collect();
    if siblings.len() > 1 {
        let order = builder
            .inline_source_order
            .get_or_init(|| InlineSourceOrder::new(builder.dom));
        siblings.sort_by_key(|sibling| {
            let key = match *sibling {
                Sibling::Fragment(fragment) => {
                    let fragment = match fragment.kind {
                        FragKind::Fixed(index) => builder.fixed.get(index).unwrap_or(fragment),
                        _ => fragment,
                    };
                    fragment
                        .paint
                        .pseudo
                        .map_or((fragment.node, None), |(node, pseudo)| (node, Some(pseudo)))
                }
                Sibling::Generated(index) => children.inline[index].key,
            };
            order.of(key)
        });
    }
    for sibling in siblings {
        match sibling {
            Sibling::Fragment(fragment) => collect_positioned_child(builder, fragment, children),
            Sibling::Generated(index) => children.push(
                children.inline[index].paint.z,
                PositionedChild::GeneratedInline(index),
            ),
        }
    }
}

fn collect_positioned_child<'a>(
    builder: &Builder<'_>,
    child: &'a Frag,
    children: &mut PositionedChildren<'a>,
) {
    if let FragKind::Fixed(index) = child.kind {
        let z = builder
            .fixed
            .get(index)
            .and_then(|fragment| fragment.paint.z)
            .unwrap_or(0);
        children.push(z, PositionedChild::Fixed(index));
    } else if child.paint.sc {
        children.push(child.paint.z.unwrap_or(0), PositionedChild::Fragment(child));
    } else {
        if child.paint.positioned {
            children.zero.push(PositionedChild::Auto(child));
        }
        collect_positioned(builder, child, children);
    }
}

struct InlineSourceOrder(rustc_hash::FxHashMap<NodeId, [usize; 2]>);

impl InlineSourceOrder {
    fn new(dom: &Dom) -> Self {
        let mut order = rustc_hash::FxHashMap::<NodeId, [usize; 2]>::default();
        let mut stack = vec![(dom.document(), false)];
        for position in 0.. {
            let Some((node, end)) = stack.pop() else {
                break;
            };
            if end {
                if let Some(entry) = order.get_mut(&node) {
                    entry[1] = position;
                }
            } else {
                order.insert(node, [position, position]);
                stack.push((node, true));
                stack.extend(
                    dom.flat_children(node)
                        .into_iter()
                        .rev()
                        .map(|node| (node, false)),
                );
            }
        }
        Self(order)
    }

    fn of(&self, (node, pseudo): InlineBoxKey) -> (usize, bool) {
        let [start, end] = self.0.get(&node).copied().unwrap_or([usize::MAX; 2]);
        match pseudo {
            Some(PseudoEl::Before) => (start, true),
            Some(PseudoEl::After) => (end, false),
            _ => (start, false),
        }
    }
}

fn paint_fragment(fragment: &Frag, builder: &mut Builder<'_>) {
    paint_fragment_in_scope(fragment, builder, None);
}

fn paint_fragment_in_scope(
    fragment: &Frag,
    builder: &mut Builder<'_>,
    generated_inline: Option<(InlineBoxKey, &GeneratedInlineLine<'_>)>,
) {
    if fragment.flow.hidden || fragment.flow.elided {
        return;
    }
    if let FragKind::MathBar(owner) = fragment.kind {
        if builder.dom.visibility_hidden(owner) || builder.content_skipped(owner, true) {
            return;
        }
        let depth = builder.push_scroll_content_chain(owner);
        let area = CssRect::new(fragment.x, fragment.y, fragment.w, fragment.h);
        let clip = builder.effective_clip(owner, fragment.clip);
        if let Some(rect) = clip {
            builder.push_marquee_content(owner, DisplayCommand::PushClip(PaintShape::Rect(rect)));
        }
        builder.push_marquee_content(
            owner,
            DisplayCommand::Fill {
                shape: PaintShape::Rect(area),
                brush: PaintBrush::Solid(text_color(builder.dom, owner, false)),
            },
        );
        if clip.is_some() {
            builder.push_marquee_content(owner, DisplayCommand::PopClip);
        }
        builder.pop_scroll_ancestors(depth);
        return;
    }
    if let Some(PaintStyle::Element(node)) = PaintStyle::of(fragment) {
        touch::record(builder, node, false);
    }
    if let Some(collapsed) = &fragment.paint.collapsed_borders
        && collapsed.cell.is_none()
    {
        paint_cache::taint(paint_cache::Taint::Collapsed);
        paint_collapsed_borders(fragment, collapsed, builder);
        return;
    }
    let style = PaintStyle::of(fragment);
    if style.is_some_and(|style| {
        matches!(
            style.value(builder.dom, "visibility").as_deref(),
            Some("hidden" | "collapse")
        )
    }) {
        return;
    }
    let style_node = style.map(PaintStyle::node).unwrap_or(fragment.node);
    let skips_contents = fragment.paint.skips_contents
        || (matches!(style, Some(PaintStyle::Element(_)))
            && builder.content_skipped(style_node, true));
    // Match the root-sibling exception in build_sc. Reinstating an
    // ancestor's scrollport here cuts off the layer during raster and
    // hit testing even though the measured child rectangles are correct.
    let clip_node = if matches!(
        style,
        Some(PaintStyle::Pseudo(
            _,
            PseudoEl::Backdrop
                | PseudoEl::SelectPicker
                | PseudoEl::PickerBefore
                | PseudoEl::PickerAfter
        ))
    ) {
        NO_NODE
    } else if fragment.node == NO_NODE && fragment.paint.split_inline != NO_NODE {
        fragment.paint.split_inline
    } else {
        style_node
    };
    let scroll_depth = builder.push_scroll_ancestors(clip_node);
    // Anonymous lines acquire their scroll scope per piece below. Their
    // inherited clip is in content coordinates too: establishing it here,
    // before BeginScroll, would leave it at the card's unscrolled position.
    let anonymous_line = fragment.node == NO_NODE && matches!(fragment.kind, FragKind::Line(_));
    let fragment_clip = (!anonymous_line)
        .then(|| builder.ancestor_clip(clip_node, fragment.clip))
        .flatten();
    let pushed_fragment_clip = fragment_clip.is_some_and(|clip| builder.push_hard_clip(clip));
    // A descendant block's background, border, outline, and hit region are
    // part of the marquee contents just as its text and replaced images are.
    // Wrap the complete fragment paint while excluding the marquee's own
    // principal box, whose viewport border/background stays stationary.
    let marquee_scope = matches!(fragment.kind, FragKind::Block | FragKind::TableCell(_))
        .then(|| builder.marquee_scope(fragment.node, false))
        .flatten();
    if let Some(scope) = marquee_scope.clone() {
        builder.push_marquee_scope(scope);
    }
    let rect = CssRect::new(fragment.x, fragment.y, fragment.w, fragment.h);
    // CSSOM View #dom-document-elementsfrompoint. Preserve the
    // enclosing inline at its depth in paint order even when all
    // its visible content is an in-flow block (Builder::split_inline).
    if fragment.node == NO_NODE
        && fragment.paint.split_inline != NO_NODE
        && matches!(fragment.kind, FragKind::Block)
        && rect.width > 0.
        && rect.height > 0.
        && builder.dom.point_hit_testable(fragment.paint.split_inline)
    {
        inline_hit(
            builder,
            fragment.paint.split_inline,
            rect,
            PaintShape::Rect(rect),
        );
    }
    if let FragKind::TableCell(layers) = &fragment.kind {
        // CSS 2.2 §17.5.1: row-group, row, then cell. Paint only inside
        // occupied cell rectangles, leaving border-spacing transparent.
        let shape = PaintShape::Rect(rect);
        for (node, area) in layers.iter() {
            let style = PaintStyle::Element(*node);
            if matches!(
                style.value(builder.dom, "visibility").as_deref(),
                Some("hidden" | "collapse")
            ) {
                continue;
            }
            paint_background_color(builder, fragment, style, &shape, None);
            let origin = CssRect::new(fragment.x + area[0], fragment.y + area[1], area[2], area[3]);
            paint_background_images_for_style(
                fragment,
                style,
                shape.clone(),
                builder,
                Some(rect),
                Some(origin),
            );
        }
    }
    if let Some(style) = style.filter(|_| fragment.w > 0.0 && fragment.h > 0.0) {
        let hit_rect = rect;
        let rect = fragment.decoration_box();
        let radii = border_radii(builder.dom, style, rect);
        let shape = rounded_shape(rect, radii);
        paint_box_shadows(builder, style, rect, radii, fragment.border, false);
        let is_root = builder.document_root == Some(fragment.node);
        let is_canvas_body = builder.canvas_background_source == Some(fragment.node)
            || nested_canvas_background_source(builder.dom, fragment.node) == Some(fragment.node);
        if !is_root && !is_canvas_body {
            if fragment.node != NO_NODE {
                paint_native_control_surface(fragment, radii, builder);
            }
            let isolated = begin_background_isolation(builder, style);
            paint_background_color(builder, fragment, style, &shape, None);
            paint_background_images(fragment, shape.clone(), builder, None);
            if isolated {
                builder.commands.push(DisplayCommand::PopLayer);
            }
        }
        paint_box_shadows(builder, style, rect, radii, fragment.border, true);
        // Each iframe owns a child navigable with its own document canvas.
        // Paint that canvas below the child document, inside the iframe's
        // scrollport, rather than on the nested BODY's finite CSS box. CSS
        // Backgrounds 3 §2.11 makes the propagated root/body background cover
        // the entire canvas; a `height:100%` body can therefore remain only
        // one viewport tall while overflowing descendants extend the canvas.
        // Keeping this underlay in the frame's scroll scope preserves ordinary
        // `background-attachment: scroll` positioning as the viewport moves.
        if fragment.node != NO_NODE
            && !skips_contents
            && builder.dom.is_child_viewport(fragment.node)
        {
            paint_nested_document_canvas(fragment, builder);
        }
        paint_borders(fragment, radii, builder);
        if !skips_contents {
            paint_column_rules(fragment, style, builder);
        }
        if let Some(collapsed) = &fragment.paint.collapsed_borders
            && collapsed.cell.is_some()
        {
            // A positioned cell paints after its table's collapsed borders
            // (CSS 2.2 Appendix E); repaint them over its background. The
            // clip covers every device pixel the background touched, so its
            // antialiased edge cannot show through the snapped bands.
            paint_cache::taint(paint_cache::Taint::Collapsed);
            let ratio = builder.dom.device_pixel_ratio().max(f32::EPSILON);
            let (left, top) = ((rect.x * ratio).floor(), (rect.y * ratio).floor());
            let right = ((rect.x + rect.width) * ratio).ceil();
            let bottom = ((rect.y + rect.height) * ratio).ceil();
            let area = CssRect::new(
                left / ratio,
                top / ratio,
                (right - left) / ratio,
                (bottom - top) / ratio,
            );
            builder
                .commands
                .push(DisplayCommand::PushClip(PaintShape::Rect(area)));
            emit_collapsed_borders(fragment, collapsed, builder);
            builder.commands.push(DisplayCommand::PopClip);
        }
        if !skips_contents {
            paint_number_spin_buttons(fragment, builder);
            paint_select_indicator(fragment, builder);
        }
        // CSS Pseudo 4 §4.1 generates a real box even for content:"". Its hit
        // target is the originating element, including when positioned outside
        // that element's principal box (the stretched-link card pattern).
        // Resolve inherited eligibility on the pseudo itself: pointer-events:auto
        // can override pointer-events:none on the originating element.
        let node = style.node();
        let hit_testable = match style {
            PaintStyle::Element(node) => builder.dom.point_hit_testable(node),
            PaintStyle::Pseudo(..) => {
                // The walk below reads ancestors' links, attributes and
                // clickable state; those are covered by the paint journal
                // (an ancestor's change dirties its descendants).
                // HTML #inert-subtrees: the originating element's inertness
                // (an `inert` ancestor or a blocking modal dialog) applies.
                let mut suppressed = style.value(builder.dom, "visibility").as_deref()
                    == Some("force-hidden")
                    || builder.dom.is_inert(node);
                let mut ancestor = Some(node);
                while let Some(id) = ancestor {
                    suppressed |= builder
                        .dom
                        .computed_value_resolved(id, "visibility")
                        .as_deref()
                        == Some("force-hidden");
                    ancestor = builder.dom.parent_composed(id);
                }
                !suppressed
                    && style.value(builder.dom, "pointer-events").as_deref() != Some("none")
                    && style.value(builder.dom, "interactivity").as_deref() != Some("inert")
            }
        };
        if hit_testable {
            let link = if matches!(style, PaintStyle::Pseudo(..)) {
                let mut current = Some(node);
                let mut link = None;
                while let Some(id) = current {
                    if builder.dom.tag_name(id) == Some("a")
                        && let Some(href) = builder.dom.attr(id, "href")
                    {
                        link = Some(if builder.dom.render_clickable(id) {
                            crate::doc::Link::JsClick {
                                node: id,
                                href: href.to_string(),
                            }
                        } else {
                            crate::http::resolve(builder.base, href)
                        });
                        break;
                    }
                    current = builder.dom.parent_composed(id);
                }
                link
            } else {
                None
            };
            builder.note_media_hit(node);
            builder.push_box_hit(
                HitRegion {
                    geometry: None,
                    rect: hit_rect,
                    node,
                    scroll_target: builder.hit_scroll_target(clip_node),
                    actor: interaction_actor(builder.dom, node),
                    link,
                    cursor: style.value(builder.dom, "cursor"),
                },
                shape,
            );
        }
    }
    if let FragKind::Line(line) = &fragment.kind {
        if generated_inline.is_none() {
            builder.lines.push(PaintLine {
                rect: CssRect::new(fragment.x, fragment.y, line.width, line.height),
                baseline: fragment.y + line.baseline,
                ascent: line.ascent,
                descent: line.descent,
            });
        }
        let normal_pieces = if generated_inline.is_some() {
            &[][..]
        } else {
            line.pieces.as_slice()
        };
        let pieces = normal_pieces.iter().chain(
            generated_inline
                .into_iter()
                .flat_map(|(_, part)| part.pieces.iter().copied()),
        );
        let empty = generated_inline.map_or(line.empty_boxes.as_slice(), |(_, part)| {
            part.empty_boxes.as_slice()
        });
        paint_inline_box_decorations(
            builder,
            fragment,
            line,
            anonymous_line,
            generated_inline.map(|(key, _)| key),
            pieces.clone(),
            empty,
        );
        for piece in pieces {
            if generated_inline.is_none() && inline_opacity_box(piece).is_some() {
                continue;
            }
            let node = piece.item.node;
            let style_node = piece.item.style_node;
            // CSS Lists 3 #marker-pseudo: generated markers belong to the list
            // item even though they have no DOM identity of their own. Use
            // their style host for paint ancestry, retaining NO_NODE for hits.
            let paint_node = if node == NO_NODE { style_node } else { node };
            if builder.content_skipped(paint_node, false)
                || piece.item.pseudo.is_some_and(|(host, pseudo)| {
                    pseudo != PseudoEl::Backdrop && builder.content_skipped(host, true)
                })
            {
                continue;
            }
            let skips_contents = skips_contents || builder.content_skipped(paint_node, true);
            // CSS Pseudo 4 #placeholder-pseudo: a text control showing its
            // placeholder paints that text with its ::placeholder style; the
            // control's box keeps its own.
            let placeholder = matches!(piece.item.pseudo, Some((_, PseudoEl::Placeholder)));
            if if let Some((node, pseudo)) = piece.item.pseudo.filter(|_| !placeholder) {
                matches!(
                    builder
                        .dom
                        .pseudo_layout_value(node, pseudo, "visibility")
                        .as_deref(),
                    Some("hidden" | "collapse")
                )
            } else if style_node == NO_NODE {
                piece.item.invisible
            } else {
                // SVG visibility is inherited. A visible descendant can
                // override it, and some SVG pointer values ignore it.
                builder.dom.visibility_hidden(style_node)
                    && !(node != NO_NODE
                        && builder.dom.tag_name(node) == Some("svg")
                        && builder.dom.namespace_uri(node) == Some("http://www.w3.org/2000/svg"))
            } {
                continue;
            }
            // Line boxes are anonymous (`NO_NODE`), but their pieces retain
            // the generating DOM node. Use that node for the scrollport chain
            // so inline text/replaced content inside a shadow tree receives
            // the same clip and scroll transform as element fragments.
            let form_piece = matches!(piece.item.kind, super::ItemKind::Form);
            let textarea = form_piece && builder.dom.tag_name(node) == Some("textarea");
            let input_scroll = form_piece
                && builder.scroll_indices.contains_key(&node)
                && builder
                    .scroll_tree
                    .scrollport(node)
                    .is_some_and(|link| link.input_range.is_some());
            let piece_scroll_depth = if fragment.paint.outside_marker
                || (anonymous_line && (textarea || input_scroll))
            {
                // Only a text control's value scrolls. Its border,
                // background and hit region stay in place.
                builder.push_scroll_ancestors(paint_node)
            } else if anonymous_line {
                builder.push_scroll_content_chain(paint_node)
            } else {
                0
            };
            // CSS Overflow 3 #scrolling: move a descendant's own overflow
            // clip with the descendant, through the stationary scrollport.
            // Scope the whole piece, including its hit region, after the
            // scroll transform; a hover-created stacking context must not
            // change which pixels/links survive clipping.
            let piece_clip = anonymous_line
                .then(|| builder.ancestor_clip(paint_node, fragment.clip))
                .flatten()
                .is_some_and(|clip| builder.push_hard_clip(clip));
            // Writing-mode's internal paint rotation does not change the
            // element's physical CSS axes for touch-action.
            if piece.item.pseudo.is_none() {
                touch::record(
                    builder,
                    style_node,
                    piece.item.image.is_some() || form_piece,
                );
            }
            let writing_transform = line.sideways.then_some(Affine2d([
                0.,
                1.,
                -1.,
                0.,
                fragment.x + fragment.y + fragment.w,
                fragment.y - fragment.x,
            ]));
            if let Some(transform) = writing_transform {
                builder
                    .commands
                    .push(DisplayCommand::PushTransform(transform));
            }
            if form_piece {
                paint_cache::taint(paint_cache::Taint::Form);
            }
            let piece_rect = form_piece
                .then(|| {
                    CssRect::new(
                        fragment.x + piece.x,
                        fragment.y + piece.y,
                        piece.box_width,
                        piece.box_height,
                    )
                })
                .filter(|_| style_node != NO_NODE);
            let control_rect = piece.paint_control_box.then_some(piece_rect).flatten();
            if let Some(rect) = control_rect {
                paint_atomic_box(
                    builder,
                    fragment,
                    style_node,
                    rect,
                    piece.item.link.clone(),
                    true,
                );
            }
            let mut clip = builder.effective_clip(paint_node, fragment.clip);
            if writing_transform.is_some() {
                clip = clip.map(|rect| {
                    CssRect::new(
                        fragment.x + rect.y - fragment.y,
                        fragment.y + fragment.w - (rect.x - fragment.x) - rect.width,
                        rect.height,
                        rect.width,
                    )
                });
            }
            // HTML Rendering #the-input-element-as-a-checkbox-and-radio-button-widgets:
            // the widget is the control's whole content. It fills the content
            // box, so CSS `width`/`height` size it; `appearance: none` leaves
            // only the CSS box. The label clip below does not apply to it.
            let checkable = piece_rect
                .filter(|_| !skips_contents && piece.item.pseudo.is_none())
                .and_then(|rect| Some((checkable_control(builder.dom, style_node)?, rect)));
            if let Some((Some(widget), rect)) = checkable {
                paint_checkable_widget(builder, node, style_node, widget, rect, clip);
            }
            if !skips_contents
                && let Some(mark) = piece.picker
                && let Some(rect) = piece_rect
            {
                use super::inline::PickerMark;
                let pushed = clip.is_some_and(|r| builder.push_hard_clip(r));
                match mark {
                    PickerMark::Arrow(left) => paint_drop_arrow(builder, style_node, rect, left),
                    PickerMark::Swatch([r, g, b, a]) => {
                        // HTML #the-input-element-as-a-color-well: the value
                        // paints the single inset child of the button's box.
                        let x = (rect.width * 0.1).min(4.);
                        let y = (rect.height * 0.15).min(4.);
                        let rect = CssRect::new(
                            rect.x + x,
                            rect.y + y,
                            rect.width - 2. * x,
                            rect.height - 2. * y,
                        );
                        builder.commands.push(DisplayCommand::FillRect {
                            rect,
                            color: PaintColor::Rgba(r, g, b, a),
                        });
                    }
                }
                if pushed {
                    builder.commands.push(DisplayCommand::PopClip);
                }
            }
            if let Some(control) = piece.control_track.as_deref().filter(|_| !skips_contents) {
                let content = CssRect::new(
                    fragment.x + piece.x + piece.paint_x,
                    fragment.y + piece.y + piece.paint_y,
                    piece.paint_width,
                    piece.paint_height,
                );
                if let Some(indication) = control.gauge {
                    gauge::paint(builder, node, content, control, indication, clip);
                } else {
                    range::paint(builder, node, content, control, &piece.item.link, clip);
                }
            }
            if piece_rect.is_some() {
                // A control's label is clipped to its content paint rectangle,
                // not merely to the outer border box. This is the same box
                // used to place the glyphs, so authored padding cannot become
                // a second nested control surface or an overflow escape hatch.
                let mut label_rect = CssRect::new(
                    fragment.x + piece.x + piece.paint_x,
                    fragment.y + piece.y + piece.paint_y,
                    piece.paint_width,
                    piece.paint_height,
                );
                if builder.dom.input_spin_buttons(style_node)
                    && let Some(rect) = piece_rect
                {
                    let right = rect.x + rect.width - rect.width.clamp(8.0, 18.0);
                    label_rect.width = label_rect.width.min((right - label_rect.x).max(0.0));
                }
                // A multiline control's text scrolls within, and clips to,
                // its padding box.
                if let Some(text) = &piece.control_text {
                    let [top, right, bottom, left] = text.scrollport;
                    label_rect = CssRect::new(
                        label_rect.x - left,
                        label_rect.y - top,
                        label_rect.width + left + right,
                        label_rect.height + top + bottom,
                    );
                }
                clip = intersect_css_rects(clip, label_rect);
            }
            if let Some(label) = piece
                .shaped
                .as_ref()
                .filter(|_| !skips_contents && checkable.is_none())
            {
                let content_origin = CssPoint::new(
                    fragment.x + piece.x + piece.paint_x,
                    fragment.y + piece.y + piece.paint_y,
                );
                // A multiline control (`<textarea>`) carries its value as
                // laid-out line runs whose wrapping, alignment and indent
                // are already resolved. Every other piece paints one run.
                let runs: Vec<(CssPoint, &crate::text::ShapedText)> = match &piece.control_text {
                    Some(text) => text
                        .lines
                        .iter()
                        .map(|line| {
                            (
                                CssPoint::new(content_origin.x + line.x, content_origin.y + line.y),
                                &line.shaped,
                            )
                        })
                        .collect(),
                    None => {
                        let mut origin = content_origin;
                        if form_piece && style_node != NO_NODE {
                            origin.x += control_text_inset(
                                builder.dom,
                                style_node,
                                piece,
                                label.advance,
                                placeholder,
                                Vp {
                                    w: builder.viewport_w,
                                    h: builder.viewport_h,
                                },
                            );
                        }
                        vec![(origin, label)]
                    }
                };
                let paint_style = piece
                    .item
                    .pseudo
                    .map_or(PaintStyle::Element(style_node), |(node, pseudo)| {
                        PaintStyle::Pseudo(node, pseudo)
                    });
                let current_color = match piece.item.pseudo {
                    Some((node, pseudo)) => {
                        text_color_for_style(builder.dom, PaintStyle::Pseudo(node, pseudo))
                    }
                    None => text_color(builder.dom, style_node, piece.item.link.is_some()),
                };
                let color = paint_style
                    .value(builder.dom, "-webkit-text-fill-color")
                    .as_deref()
                    .and_then(|value| resolve_color_for_style(builder.dom, paint_style, value))
                    .unwrap_or(current_color);
                let viewport = Vp {
                    w: builder.viewport_w,
                    h: builder.viewport_h,
                };
                let mut decoration = TextDecorationPaint {
                    color: decoration_color(builder.dom, style_node).unwrap_or(current_color),
                    style: decoration_style(builder.dom, style_node),
                    thickness: decoration_metric(
                        builder.dom,
                        style_node,
                        "text-decoration-thickness",
                        viewport,
                    ),
                    underline_offset: decoration_metric(
                        builder.dom,
                        style_node,
                        "text-underline-offset",
                        viewport,
                    ),
                };
                let mut lines = if style_node == NO_NODE {
                    (false, false)
                } else {
                    builder.dom.text_decoration(style_node)
                };
                let placeholder_paint = placeholder
                    .then(|| PlaceholderPaint::of(builder.dom, paint_style, current_color));
                if let Some(own) = placeholder_paint.as_ref().and_then(|p| p.decoration) {
                    // A decoration ::placeholder declares itself is drawn in
                    // its own decoration color, above any it inherits.
                    lines.0 |= own.underline;
                    lines.1 |= own.strikethrough;
                    decoration.color = own.color;
                    decoration.style = own.style;
                }
                let shadows = match &placeholder_paint {
                    Some(paint) => paint.shadows.clone(),
                    None => text_shadows(builder.dom, style_node, current_color),
                };
                let stroke_width = paint_style
                    .value(builder.dom, "-webkit-text-stroke-width")
                    .as_deref()
                    .and_then(|value| {
                        crate::dom::text_stroke_width_px(
                            value,
                            super::Units {
                                zoom: 1.,
                                fs: label.runs.first().map_or(16., |run| run.font_size),
                                root: builder.dom.root_font_px(),
                                ch: label.runs.first().map_or(8., |run| run.font_size * 0.5),
                            },
                            builder.dom.viewport_px(),
                        )
                    })
                    .filter(|width| *width > 0.);
                let outset = shadows
                    .iter()
                    .map(|shadow| {
                        shadow.offset.x.abs() + shadow.blur_radius * 3. + shadow.spread.abs()
                    })
                    .fold(stroke_width.unwrap_or(0.), f32::max)
                    + 2.;
                if let Some([left, right]) = piece
                    .shaping
                    .as_ref()
                    .and_then(|context| context.clip(outset))
                {
                    // Keep full glyphs, clipped at the source's caret edges.
                    // Bound the open sides by actual ink plus effects: huge
                    // sentinel widths rounded fractional caret edges in f32.
                    clip = intersect_css_rects(
                        clip,
                        CssRect::new(
                            content_origin.x + left,
                            -super::value::LENGTH_LIMIT,
                            (right - left).max(0.),
                            super::value::LENGTH_LIMIT * 2.,
                        ),
                    );
                }
                let label_hidden = placeholder_paint.as_ref().is_some_and(|p| p.hidden);
                // Selection API §2 and CSS Pseudo 4 #highlight-bounds:
                // laid-out DOM Text keeps its source spans even when the
                // inline context uses a form kind for activation routing.
                // Native control values and generated labels have no spans.
                let mut selection = if piece.sources.is_empty() {
                    RunSelection::default()
                } else {
                    RunSelection {
                        line_start: piece.line_start,
                        ..builder.run_selection(&piece.sources, paint_style)
                    }
                };
                let label_layer = placeholder_paint
                    .as_ref()
                    .is_some_and(|p| !p.hidden && p.opacity < 1.0);
                // CSS Transforms 1 #transform-rendering and CSS Overflow 3
                // #scrolling: value, selection and caret share these scopes.
                // Own one marquee scope around the whole slot, so replacing
                // its paint can keep the transforms and hits intact.
                let label_marquee = (textarea || input_scroll)
                    .then(|| builder.marquee_scope(node, true))
                    .flatten();
                if let Some(scope) = label_marquee.clone() {
                    builder.push_marquee_scope(scope);
                }
                let label_owner = if textarea || input_scroll {
                    NO_NODE
                } else {
                    node
                };
                // Clip the input value at the stationary field edge
                // before translating its glyphs. Scroll offsets use
                // physical axes outside any line-writing rotation.
                let scroll_clip = input_scroll.then(|| clip.take()).flatten();
                if let Some(bounds) = scroll_clip {
                    // Keep the stationary text box and its full scroll
                    // scope together for native feedback. The glyph's own
                    // clip is deliberately empty under this transform.
                    builder.commands.push(DisplayCommand::BeginInputText {
                        node,
                        clip: bounds,
                        origin: runs.first().map_or(content_origin, |(origin, _)| *origin),
                    });
                    let physical = if let Some(matrix) = writing_transform {
                        builder.commands.push(DisplayCommand::PopTransform);
                        super::transform::bounds(matrix, bounds)
                    } else {
                        bounds
                    };
                    builder
                        .commands
                        .push(DisplayCommand::PushClip(PaintShape::Rect(physical)));
                    builder.commands.push(DisplayCommand::BeginScroll(node));
                    if let Some(matrix) = writing_transform {
                        builder.commands.push(DisplayCommand::PushTransform(matrix));
                    }
                }
                if textarea && let Some(clip) = clip {
                    let scroll = piece
                        .control_text
                        .as_ref()
                        .map_or(CssPoint::default(), |text| text.scroll);
                    builder.commands.push(DisplayCommand::BeginTextareaText {
                        node,
                        origin: CssPoint::new(
                            content_origin.x - scroll.x,
                            content_origin.y - scroll.y,
                        ),
                        clip,
                    });
                }
                if let Some(paint) = placeholder_paint.as_ref().filter(|_| label_layer) {
                    builder.push_marquee_content(
                        label_owner,
                        DisplayCommand::PushLayer(CompositingLayer::new(
                            paint.opacity,
                            BlendMode::Normal,
                            std::sync::Arc::from([]),
                        )),
                    );
                }
                if let Some(background) = placeholder_paint
                    .as_ref()
                    .filter(|p| !p.hidden)
                    .and_then(|p| p.background)
                {
                    if let Some(clip) = clip {
                        builder.push_marquee_content(
                            label_owner,
                            DisplayCommand::PushClip(PaintShape::Rect(clip)),
                        );
                    }
                    // Each line of the placeholder spans the content box, as
                    // the block that Blink lays the text in does.
                    for (origin, shaped) in &runs {
                        builder.push_marquee_content(
                            label_owner,
                            DisplayCommand::FillRect {
                                rect: CssRect::new(
                                    content_origin.x,
                                    origin.y,
                                    piece.paint_width,
                                    shaped.line_height,
                                ),
                                color: background,
                            },
                        );
                    }
                    if clip.is_some() {
                        builder.push_marquee_content(label_owner, DisplayCommand::PopClip);
                    }
                }
                for (origin, shaped) in runs {
                    let mut shaped = shaped.clone();
                    if style_node != NO_NODE {
                        (shaped.underline, shaped.strikethrough) = lines;
                    }
                    if label_hidden {
                        if scroll_clip.is_none() {
                            push_label_hit_region(
                                builder,
                                label_owner,
                                piece,
                                piece_rect,
                                clip,
                                origin,
                                &shaped,
                            );
                        }
                        continue;
                    }
                    builder.push_marquee_content(
                        label_owner,
                        DisplayCommand::GlyphRun {
                            origin,
                            shaped: shaped.clone(),
                            color,
                            decoration,
                            shadows: shadows.clone(),
                            clip,
                            node,
                            link: piece.item.link.clone(),
                            // Only a text piece's single run is selectable.
                            selection: std::mem::take(&mut selection),
                        },
                    );
                    // WHATWG Compatibility #the-webkit-text-stroke-width: stroke
                    // glyph edges even when their foreground fill is transparent.
                    // Reuse the shaped outline (including font variation/skew)
                    // and the shared path command so both raster backends agree.
                    if let Some(width) = stroke_width {
                        let stroke_color = paint_style
                            .value(builder.dom, "-webkit-text-stroke-color")
                            .as_deref()
                            .and_then(|value| {
                                resolve_color_for_style(builder.dom, paint_style, value)
                            })
                            .unwrap_or(current_color);
                        let mut path = Vec::new();
                        crate::text::append_glyph_path(&mut path, &shaped, origin);
                        if let Some(clip) = clip {
                            builder.push_marquee_content(
                                label_owner,
                                DisplayCommand::PushClip(PaintShape::Rect(clip)),
                            );
                        }
                        builder.push_marquee_content(
                            label_owner,
                            DisplayCommand::Stroke {
                                shape: PaintShape::Path(path),
                                brush: PaintBrush::Solid(stroke_color),
                                style: StrokeStyle::solid(width),
                            },
                        );
                        if clip.is_some() {
                            builder.push_marquee_content(label_owner, DisplayCommand::PopClip);
                        }
                    }
                    // HTML #the-input-element-as-a-text-entry-widget,
                    // CSS Overflow 3 #scrolling. The single-line editor
                    // already has a stationary hit region over its box.
                    // Only the glyphs move. An extra hit for the whole
                    // translated value would outgrow the control.
                    if scroll_clip.is_none() {
                        push_label_hit_region(
                            builder,
                            label_owner,
                            piece,
                            piece_rect,
                            clip,
                            origin,
                            &shaped,
                        );
                    }
                }
                if label_layer {
                    builder.push_marquee_content(label_owner, DisplayCommand::PopLayer);
                }
                if scroll_clip.is_some() {
                    if writing_transform.is_some() {
                        builder.commands.push(DisplayCommand::PopTransform);
                    }
                    builder.commands.push(DisplayCommand::EndScroll);
                    builder.commands.push(DisplayCommand::PopClip);
                    if let Some(matrix) = writing_transform {
                        builder.commands.push(DisplayCommand::PushTransform(matrix));
                    }
                    builder.commands.push(DisplayCommand::EndInputText(node));
                }
                if textarea && clip.is_some() {
                    builder.commands.push(DisplayCommand::EndTextareaText(node));
                }
                if label_marquee.is_some() {
                    builder.pop_marquee_scope();
                }
            } else if piece.item.graphical_image.is_some()
                || piece.item.image.is_some()
                // CSS 2 Appendix E #each-box: an inline replaced box paints
                // its own background and borders even before it has content.
                || matches!(piece.replaced_box, Some(super::inline::ReplacedBox::Content { .. }))
                || (node != NO_NODE && builder.dom.canvas_size(node).is_some())
                // HTML Rendering #embedded-content-rendering-rules: an inline
                // player is a replaced element, with its box, background and
                // hit region, before it has a frame or poster to show.
                || (node != NO_NODE
                    && builder.dom.inline_media()
                    && matches!(builder.dom.tag_name(node), Some("video" | "audio")))
            {
                if node != NO_NODE
                    && (builder.dom.canvas_size(node).is_some()
                        || builder.dom.media_presentation(node).is_some())
                {
                    paint_cache::taint(paint_cache::Taint::Canvas);
                }
                let handle = if skips_contents {
                    None
                } else {
                    builder.replaced_image(
                        node,
                        piece
                            .item
                            .graphical_image
                            .as_ref()
                            .or(piece.item.image.as_ref()),
                    )
                };
                let rect = CssRect::new(
                    fragment.x + piece.x + piece.paint_x,
                    fragment.y + piece.y + piece.paint_y,
                    piece.paint_width,
                    piece.paint_height,
                );
                let ratio = builder.dom.device_pixel_ratio();
                // CSS Backgrounds 3 §4.2/§4.3: replaced pixels clip to the
                // curved CONTENT edge, independent of overflow. Object-fit's
                // painted rectangle may be smaller than this content box.
                let content = snap_to_device_pixels(
                    CssRect::new(
                        fragment.x + piece.x,
                        fragment.y + piece.y,
                        piece.box_width,
                        piece.box_height,
                    ),
                    ratio,
                );
                let inline_border = piece
                    .replaced_box
                    .filter(|_| builder.replaced_border_box(node).is_none())
                    .and_then(|replaced| match replaced {
                        super::inline::ReplacedBox::Content { .. } => Some(replaced.outsets().0),
                        super::inline::ReplacedBox::Border { .. } => None,
                    })
                    .map(|[top, right, bottom, left]| {
                        snap_to_device_pixels(
                            CssRect::new(
                                fragment.x + piece.x - left,
                                fragment.y + piece.y - top,
                                piece.box_width + left + right,
                                piece.box_height + top + bottom,
                            ),
                            ratio,
                        )
                    });
                if let Some(rect) = inline_border {
                    paint_atomic_box(
                        builder,
                        fragment,
                        node,
                        rect,
                        piece.item.link.clone(),
                        false,
                    );
                }
                let border = builder
                    .replaced_border_box(node)
                    .or(inline_border)
                    .unwrap_or(content);
                let radii = (style_node != NO_NODE)
                    .then(|| border_radii(builder.dom, PaintStyle::Element(style_node), border));
                let content_clip = radii
                    .filter(|r| r.corners.iter().any(|&(x, y)| x > 0. && y > 0.))
                    .map(|r| rounded_shape(content, inset_radii(r, border, content)));
                let source = piece
                    .item
                    .graphical_image
                    .as_ref()
                    .or(piece.item.image.as_ref());
                // HTML #the-canvas-element: a canvas's natural dimensions are
                // its bitmap's, which layout already fitted (`replaced::size`).
                let natural_size_known = match source {
                    Some(source) => [source.clone(), resolve_image_source(builder.base, source)]
                        .iter()
                        .filter_map(|source| builder.image_size(source))
                        .any(|(w, h)| w > 0 && h > 0 && (w, h) != (u32::MAX, u32::MAX)),
                    None => {
                        node != NO_NODE
                            && (builder.dom.canvas_size(node).is_some()
                                || builder.dom.media_natural_size(node).is_some())
                    }
                };
                if let Some(handle) = handle {
                    if node != NO_NODE {
                        builder.note_replaced_image(node);
                    }
                    builder.push_clipped_marquee_content(
                        node,
                        DisplayCommand::Image {
                            rect: snap_to_device_pixels(rect, ratio),
                            handle,
                            source_rect: None,
                            // Layout already resolved object-fit and
                            // object-position into the paint rectangle
                            // (css-images-3 §5.5/§5.6), so the object fills
                            // it. Only an image whose natural size layout
                            // did not know keeps its aspect ratio.
                            fit: if natural_size_known {
                                ImageFit::Fill
                            } else {
                                ImageFit::Contain
                            },
                            sampling: if if style_node == NO_NODE {
                                piece.item.pixelated
                            } else {
                                matches!(
                                    builder
                                        .dom
                                        .computed_value_resolved(style_node, "image-rendering")
                                        .as_deref(),
                                    Some(
                                        "pixelated"
                                            | "crisp-edges"
                                            | "-moz-crisp-edges"
                                            | "-webkit-optimize-contrast"
                                    )
                                )
                            } {
                                ImageSampling::Nearest
                            } else {
                                ImageSampling::Smooth
                            },
                            // css-images-3 #the-object-fit: replaced
                            // elements clip their content to the content box.
                            clip: if piece.item.crop {
                                intersect_css_rects(clip, content)
                            } else {
                                clip
                            },
                            node,
                            link: piece.item.link.clone(),
                        },
                        content_clip.clone(),
                    );
                }
                // WebVTT #processing-model. Cues belong to the video,
                // including in pointer-transparent and control-less players.
                // They neither intercept clicks nor change the CSS box.
                if !skips_contents
                    && node != NO_NODE
                    && builder.dom.tag_name(node) == Some("video")
                    && let Some(presentation) = builder.dom.media_presentation(node)
                    && !presentation.show_poster
                    && let Some(captions) = builder.dom.media_captions(node)
                    && !captions.data.tracks.is_empty()
                {
                    let scope = builder.marquee_scope(node, true);
                    if let Some(scope) = scope.clone() {
                        builder.push_marquee_scope(scope);
                    }
                    let reserved = if presentation.controls.is_some_and(|ui| ui.visible) {
                        let bar = crate::render::media_controls::media_controls_layout(
                            border, true, false,
                        )
                        .bar;
                        (content.y + content.height - bar.y).clamp(0., content.height.max(0.))
                    } else {
                        0.
                    };
                    builder.commands.push(DisplayCommand::PushClip(
                        content_clip.clone().unwrap_or(PaintShape::Rect(content)),
                    ));
                    builder
                        .commands
                        .push(DisplayCommand::PushTransform(Affine2d::translate(
                            content.x, content.y,
                        )));
                    let context = crate::dom::captions::Context {
                        page: builder.dom,
                        video: node,
                        width: content.width,
                        height: content.height,
                    };
                    let mut display = captions.display.borrow_mut();
                    display.append(
                        &context,
                        builder.base,
                        &captions.data,
                        reserved,
                        builder.images,
                        &mut builder.commands,
                    );
                    for (source, _) in &display.images {
                        builder.image(
                            source.clone(),
                            PaintStyle::Element(node).image_owner("background-image"),
                        );
                    }
                    builder.commands.push(DisplayCommand::PopTransform);
                    builder.commands.push(DisplayCommand::PopClip);
                    if scope.is_some() {
                        builder.pop_marquee_scope();
                    }
                }
                let object = snap_to_device_pixels(rect, ratio);
                // Hit testing of the outermost element follows its box.
                let server_map = node != NO_NODE
                    && builder.dom.tag_name(node) == Some("img")
                    && builder.dom.attr(node, "ismap").is_some();
                let rect = if piece.item.crop || server_map {
                    content
                } else {
                    rect
                };
                if style_node == NO_NODE || builder.dom.point_hit_testable(style_node) {
                    builder.note_media_hit(node);
                    builder.push_clipped_marquee_content(
                        node,
                        DisplayCommand::HitRegion(HitRegion {
                            geometry: None,
                            rect,
                            node,
                            scroll_target: builder.hit_scroll_target(node),
                            actor: interaction_actor(builder.dom, node),
                            link: piece.item.link.clone(),
                            cursor: cursor_value(builder.dom, style_node),
                        }),
                        content_clip.clone(),
                    );
                    if !skips_contents
                        && node != NO_NODE
                        && builder.dom.tag_name(node) == Some("img")
                        && builder.dom.attr(node, "usemap").is_some()
                    {
                        builder.image_map(node, content, content_clip.clone());
                    }
                }
                // A descendant can override pointer-events:none on its host.
                if !skips_contents
                    && node != NO_NODE
                    && builder.dom.tag_name(node) == Some("svg")
                    && builder.dom.namespace_uri(node) == Some("http://www.w3.org/2000/svg")
                {
                    builder.svg_hits(
                        node,
                        object,
                        content_clip.unwrap_or(PaintShape::Rect(content)),
                        piece.item.link.as_ref(),
                    );
                }
            }
            if writing_transform.is_some() {
                builder.commands.push(DisplayCommand::PopTransform);
            }
            if piece_clip {
                builder.pop_hard_clip();
            }
            builder.pop_scroll_ancestors(piece_scroll_depth);
        }
    }
    if style.is_some() && fragment.w > 0.0 && fragment.h > 0.0 {
        paint_outline(fragment, builder);
    }
    if marquee_scope.is_some() {
        builder.pop_marquee_scope();
    }
    if pushed_fragment_clip {
        builder.pop_hard_clip();
    }
    builder.pop_scroll_ancestors(scroll_depth);
}

/// CSS 2.2 §11.1.2 legacy clipping rectangle. The four offsets are from the
/// positioned element's border box; `auto` leaves that edge at the border
/// edge. Percentages are not part of the legacy grammar.
fn legacy_clip_rect(dom: &Dom, node: NodeId, border_box: CssRect) -> Option<CssRect> {
    if !dom.position_scheme(node).out_of_flow() {
        return None;
    }
    let value = dom.computed_value_resolved(node, "clip")?;
    let value = value.trim();
    let inner = value.get(5..value.len().checked_sub(1)?).filter(|_| {
        value
            .get(..5)
            .is_some_and(|head| head.eq_ignore_ascii_case("rect("))
    })?;
    let normalized = inner.replace(',', " ");
    let parts: Vec<&str> = normalized.split_whitespace().collect();
    let [top, right, bottom, left] = parts.as_slice() else {
        return None;
    };
    let units = Units::used(dom, node);
    let edge = |value: &str, auto: f32| {
        value
            .trim()
            .eq_ignore_ascii_case("auto")
            .then_some(auto)
            .or_else(|| crate::layout2::css_length_px(value, units))
    };
    let top = edge(top, 0.0)?;
    let right = edge(right, border_box.width)?;
    let bottom = edge(bottom, border_box.height)?;
    let left = edge(left, 0.0)?;
    Some(CssRect::new(
        border_box.x + left,
        border_box.y + top,
        (right - left).max(0.0),
        (bottom - top).max(0.0),
    ))
}

fn intersect_css_rects(existing: Option<CssRect>, rect: CssRect) -> Option<CssRect> {
    let Some(existing) = existing else {
        return Some(rect);
    };
    let x0 = existing.x.max(rect.x);
    let y0 = existing.y.max(rect.y);
    let x1 = (existing.x + existing.width).min(rect.x + rect.width);
    let y1 = (existing.y + existing.height).min(rect.y + rect.height);
    // An empty intersection remains an active zero-area clip. Returning None
    // would mean "unclipped" to every caller and leak exactly the content the
    // two disjoint clips are required to suppress.
    Some(CssRect::new(x0, y0, (x1 - x0).max(0.0), (y1 - y0).max(0.0)))
}

/// Direct `<input>` controls and inline-level replaced elements are atomic
/// pieces inside an anonymous line box, but CSS backgrounds, borders,
/// shadows, outlines, and pointer hit testing apply to their complete
/// border box just as they do to a normal fragment (CSS 2 Appendix E step
/// 7.2.1, CSS UI 4 §7.2 / HTML Rendering §15.5). Reuse the canonical
/// fragment decorators over a temporary geometry-only fragment; `native`
/// adds a control's native surface and indicators.
fn paint_atomic_box(
    builder: &mut Builder<'_>,
    parent: &Frag,
    node: NodeId,
    rect: CssRect,
    link: Option<crate::doc::Link>,
    native: bool,
) {
    if rect.width <= 0.0 || rect.height <= 0.0 {
        return;
    }
    let clip = builder.effective_clip(node, parent.clip);
    let pushed_clip = clip.is_some_and(|clip| builder.push_hard_clip(clip));
    let style = super::style::BoxStyle::of(
        builder.dom,
        node,
        super::value::Vp {
            w: builder.viewport_w,
            h: builder.viewport_h,
        },
    );
    let control = Frag {
        flow: Default::default(),
        node,
        x: rect.x,
        y: rect.y,
        w: rect.width,
        h: rect.height,
        border: style.border,
        css_size: None,
        content_size: None,
        content_offset: [0.0; 2],
        paint: Default::default(),
        clip: parent.clip,
        kind: FragKind::Block,
        children: Vec::new(),
    };
    let radii = border_radii(builder.dom, PaintStyle::Element(node), rect);
    let shape = rounded_shape(rect, radii);
    let style = PaintStyle::Element(node);
    paint_box_shadows(builder, style, rect, radii, control.border, false);
    if native {
        paint_native_control_surface(&control, radii, builder);
    }
    paint_background_color(builder, &control, style, &shape, None);
    paint_background_images(&control, shape.clone(), builder, None);
    paint_box_shadows(builder, style, rect, radii, control.border, true);
    paint_borders(&control, radii, builder);
    if native && !builder.content_skipped(node, true) {
        paint_number_spin_buttons(&control, builder);
        paint_select_indicator(&control, builder);
    }
    if builder.dom.point_hit_testable(node) {
        builder.push_box_hit(
            HitRegion {
                geometry: None,
                rect,
                node,
                scroll_target: builder.hit_scroll_target(node),
                actor: interaction_actor(builder.dom, node),
                link,
                cursor: cursor_value(builder.dom, node),
            },
            shape,
        );
    }
    paint_outline_box(
        builder,
        PaintStyle::Element(node),
        rect,
        outline_of(builder.dom, node, Units::used(builder.dom, node)),
    );
    if pushed_clip {
        builder.pop_hard_clip();
    }
}

/// HTML Rendering §15.5 permits a user agent to supply a native appearance for
/// form controls. CSS UI's `appearance:auto` is the opt-in/default state; an
/// author-requested `appearance:none`, an explicit background, or an explicit
/// border leaves the authored paint in charge. The graphical frontend needs a
/// real surface for native text/button widgets because terminal brackets are
/// intentionally emitted only by the terminal adapter.
fn paint_native_control_surface(fragment: &Frag, radii: CornerRadii, builder: &mut Builder<'_>) {
    let node = fragment.node;
    if builder.dom.tag_name(node) == Some("select")
        || (builder.dom.tag_name(node) == Some("input")
            && builder
                .dom
                .attr(node, "type")
                .is_some_and(|ty| ty.eq_ignore_ascii_case("range")))
    {
        builder.commands.push(DisplayCommand::ControlBorderBox {
            node,
            rect: CssRect::new(fragment.x, fragment.y, fragment.w, fragment.h),
        });
    }
    // HTML Rendering gives checkboxes, radios and ranges their own widget
    // parts inside the CSS box. Those parts paint the native appearance.
    let has_internal_widget = builder.dom.tag_name(node) == Some("input")
        && builder.dom.attr(node, "type").is_some_and(|kind| {
            matches!(
                kind.to_ascii_lowercase().as_str(),
                "checkbox" | "radio" | "range"
            )
        });
    let is_control = matches!(
        builder.dom.tag_name(node),
        Some("button" | "select" | "textarea")
    ) || (builder.dom.tag_name(node) == Some("input")
        && !builder
            .dom
            .attr(node, "type")
            .is_some_and(|kind| kind.eq_ignore_ascii_case("hidden")));
    // CSS UI 4 #appearance-switching: only host-language widgets have a
    // native surface. Making an ordinary div editable does not turn its
    // CSS box into an input/textarea with a UA background and border.
    if !is_control
        || has_internal_widget
        || builder.dom.css_widget_surface(node)
        || builder
            .dom
            .computed_value_resolved(node, "appearance")
            .is_some_and(|value| value.trim().eq_ignore_ascii_case("none"))
        || builder
            .dom
            .computed_value_resolved(node, "-webkit-appearance")
            .is_some_and(|value| value.trim().eq_ignore_ascii_case("none"))
    {
        return;
    }
    paint_cache::taint(paint_cache::Taint::Form);

    // CSS UI 4 #appearance-disabling-properties: an author-origin cascaded
    // value counts even when it is `initial` or `unset`, whose computed
    // value is the transparent, borderless initial value rather than the
    // UA's native surface.
    let background_declared = builder.dom.author_cascades(node, "background-color")
        || builder.dom.author_cascades(node, "background-image");
    // An authored border style replaces the native edge with the CSS border.
    // An authored color or width alone restyles the UA border, as in Gecko
    // and Blink: `border-color: transparent` hides a button's border, and a
    // colored field keeps a border in that color.
    let border_declared = BORDER_STYLES
        .into_iter()
        .any(|property| builder.dom.author_cascades(node, property));
    let edge_width = builder
        .dom
        .computed_value_resolved(node, "border-top-width")
        .and_then(|value| {
            LengthBasis::of(builder.dom, node, builder.viewport()).resolve(&value, 0.0)
        })
        .unwrap_or(1.0);
    // CSS Color Adjust 1 #color-scheme-effect: form controls take the
    // default colors of the element's color scheme.
    let scheme = builder.dom.color_scheme(node);
    let surface = scheme_color(
        scheme,
        if builder.dom.tag_name(node) == Some("button") {
            "buttonface"
        } else {
            "field"
        },
    );
    let edge = border_color(builder.dom, PaintStyle::Element(node), 0)
        .unwrap_or_else(|| scheme_color(scheme, "buttonborder"));
    let rect = CssRect::new(fragment.x, fragment.y, fragment.w, fragment.h);
    if !background_declared {
        builder.commands.push(DisplayCommand::Fill {
            shape: rounded_shape(rect, radii),
            brush: PaintBrush::Solid(surface),
        });
    }
    if !border_declared && edge_width > 0.0 && !edge.is_transparent() {
        let half = edge_width / 2.0;
        builder.commands.push(DisplayCommand::Stroke {
            shape: rounded_shape(
                CssRect::new(
                    rect.x + half,
                    rect.y + half,
                    (rect.width - edge_width).max(0.0),
                    (rect.height - edge_width).max(0.0),
                ),
                radii,
            ),
            brush: PaintBrush::Solid(edge),
            style: StrokeStyle::solid(edge_width),
        });
    }
}

/// The native widget of a checkbox, switch or radio button input.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum CheckableWidget {
    Checkbox,
    Switch,
    Radio,
}

/// `Some(widget)` for a checkbox/radio input with its native appearance,
/// `Some(None)` when CSS UI 4 #appearance-switching turned it off, and
/// `None` for any other element.
fn checkable_control(dom: &Dom, node: NodeId) -> Option<Option<CheckableWidget>> {
    if dom.tag_name(node) != Some("input") {
        return None;
    }
    let widget = match dom.input_type(node).as_str() {
        "checkbox" if dom.attr(node, "switch").is_some() => CheckableWidget::Switch,
        "checkbox" => CheckableWidget::Checkbox,
        "radio" => CheckableWidget::Radio,
        _ => return None,
    };
    let disabled = |property| {
        dom.computed_value_resolved(node, property)
            .is_some_and(|value| value.trim().eq_ignore_ascii_case("none"))
    };
    Some((!disabled("appearance") && !disabled("-webkit-appearance")).then_some(widget))
}

fn checkable_content(dom: &Dom, node: NodeId, border_box: CssRect, vp: Vp) -> Option<CssRect> {
    let style = super::style::BoxStyle::of(dom, node, vp);
    let edge = |side: usize| {
        style.border[side]
            + style.padding[side]
                .resolve(Some(border_box.width))
                .unwrap_or(0.)
    };
    let (top, right, bottom, left) = (edge(0), edge(1), edge(2), edge(3));
    let width = border_box.width - left - right;
    let height = border_box.height - top - bottom;
    (width > 0. && height > 0.)
        .then(|| CssRect::new(border_box.x + left, border_box.y + top, width, height))
}

/// The same track, thumb and displacement for paint and pointer input.
struct SwitchGeometry {
    track: CssRect,
    thumb: CssRect,
    vertical: bool,
    travel: f32,
}

fn switch_geometry(dom: &Dom, node: NodeId, content: CssRect, position: f32) -> SwitchGeometry {
    let (vertical, reversed) = dom.inline_axis(node);
    let (length, breadth) = if vertical {
        (content.height, content.width)
    } else {
        (content.width, content.height)
    };
    // Retain distinct thumb positions even in a square CSS box.
    let diameter = breadth.min(length * 0.6);
    let inset = (breadth - diameter) / 2.;
    let track = if vertical {
        CssRect::new(content.x + inset, content.y, diameter, length)
    } else {
        CssRect::new(content.x, content.y + inset, length, diameter)
    };
    let travel = length - diameter;
    let offset = travel * if reversed { 1. - position } else { position };
    let thumb = CssRect::new(
        track.x + if vertical { 0. } else { offset },
        track.y + if vertical { offset } else { 0. },
        diameter,
        diameter,
    );
    SwitchGeometry {
        track,
        thumb,
        vertical,
        travel: if reversed { -travel } else { travel },
    }
}

/// HTML #checkbox-state-(type=checkbox). Grab the thumb only, leaving
/// presses on the track and CSS-only widgets to ordinary click handling.
pub(crate) fn switch_thumb_drag(
    dom: &Dom,
    node: NodeId,
    bounds: CssRect,
    point: CssPoint,
) -> Option<(bool, f32)> {
    if checkable_control(dom, node) != Some(Some(CheckableWidget::Switch)) {
        return None;
    }
    let (w, h) = dom.viewport_px();
    let content = checkable_content(dom, node, bounds, Vp { w, h })?;
    let geometry = switch_geometry(dom, node, content, u8::from(dom.checkedness(node)) as f32);
    (geometry.thumb.contains(point) && geometry.travel.abs() > 0.)
        .then_some((geometry.vertical, geometry.travel))
}

/// Fit the checkbox or radio into a centered square, or a switch along
/// the control's inline axis. Colors follow the element's
/// color scheme; a checked widget uses its accent color (CSS UI 4
/// #widget-accent) with a contrasting mark. Checkedness is the state that
/// `:checked` matches.
fn paint_checkable_widget(
    builder: &mut Builder<'_>,
    node: NodeId,
    style_node: NodeId,
    widget: CheckableWidget,
    border_box: CssRect,
    clip: Option<CssRect>,
) {
    paint_cache::taint(paint_cache::Taint::Form);
    let dom = builder.dom;
    let Some(content) = checkable_content(
        dom,
        style_node,
        border_box,
        Vp {
            w: builder.viewport_w,
            h: builder.viewport_h,
        },
    ) else {
        return;
    };
    let side = content.width.min(content.height);
    let square = CssRect::new(
        content.x + (content.width - side) / 2.0,
        content.y + (content.height - side) / 2.0,
        side,
        side,
    );
    let scheme = dom.color_scheme(style_node);
    let mixed = widget == CheckableWidget::Checkbox && dom.indeterminate(style_node);
    let checked = mixed || dom.checkedness(style_node);
    let disabled = dom.actually_disabled(style_node, "input");
    let accent = dom
        .computed_value_resolved(style_node, "accent-color")
        .filter(|value| !value.trim().eq_ignore_ascii_case("auto"))
        .and_then(|value| resolve_color_for_style(dom, PaintStyle::Element(style_node), &value))
        .unwrap_or_else(|| scheme_color(scheme, "accentcolor"));
    let faded = |color: PaintColor| match color {
        PaintColor::Rgba(r, g, b, a) if disabled => PaintColor::Rgba(r, g, b, a / 2),
        other => other,
    };
    let field = faded(scheme_color(scheme, "field"));
    let border = faded(if checked {
        accent
    } else {
        scheme_color(scheme, "buttonborder")
    });
    // A 13px widget, the HTML Rendering default size, has a 1px edge.
    let unit = side / 13.0;
    let stroke = unit.max(1.0);
    let inset = |rect: CssRect, by: f32| {
        CssRect::new(
            rect.x + by,
            rect.y + by,
            (rect.width - 2.0 * by).max(0.0),
            (rect.height - 2.0 * by).max(0.0),
        )
    };
    let mut commands = Vec::new();
    match widget {
        CheckableWidget::Switch => {
            let position = dom
                .switch_position(style_node)
                .unwrap_or(u8::from(checked) as f32);
            let SwitchGeometry { track, thumb, .. } =
                switch_geometry(dom, style_node, content, position);
            let diameter = thumb.width;
            let radius = diameter / 2.;
            let fill = if checked {
                accent
            } else {
                scheme_color(scheme, "buttonborder")
            };
            commands.push(DisplayCommand::Fill {
                shape: rounded_shape(
                    track,
                    CornerRadii {
                        corners: [(radius, radius); 4],
                    },
                ),
                brush: PaintBrush::Solid(faded(fill)),
            });
            commands.push(DisplayCommand::Fill {
                shape: circle_shape(inset(thumb, diameter * 0.115)),
                brush: PaintBrush::Solid(faded(contrasting_mark(fill))),
            });
        }
        CheckableWidget::Checkbox => {
            let radius = 2.0 * unit;
            let radii = CornerRadii {
                corners: [(radius, radius); 4],
            };
            commands.push(DisplayCommand::Fill {
                shape: rounded_shape(square, radii),
                brush: PaintBrush::Solid(if checked { faded(accent) } else { field }),
            });
            let half = stroke / 2.0;
            commands.push(DisplayCommand::Stroke {
                shape: rounded_shape(inset(square, half), radii),
                brush: PaintBrush::Solid(border),
                style: StrokeStyle::solid(stroke),
            });
            if checked {
                let point =
                    |x: f32, y: f32| CssPoint::new(square.x + x * side, square.y + y * side);
                let mut mark = StrokeStyle::solid((1.8 * unit).max(1.5));
                mark.cap = LineCap::Round;
                mark.join = LineJoin::Round;
                commands.push(DisplayCommand::Stroke {
                    shape: PaintShape::Path(if mixed {
                        vec![
                            PathElement::MoveTo(point(0.24, 0.50)),
                            PathElement::LineTo(point(0.76, 0.50)),
                        ]
                    } else {
                        vec![
                            PathElement::MoveTo(point(0.24, 0.52)),
                            PathElement::LineTo(point(0.42, 0.70)),
                            PathElement::LineTo(point(0.77, 0.31)),
                        ]
                    }),
                    brush: PaintBrush::Solid(faded(contrasting_mark(accent))),
                    style: mark,
                });
            }
        }
        CheckableWidget::Radio => {
            let half = stroke / 2.0;
            commands.push(DisplayCommand::Fill {
                shape: circle_shape(square),
                brush: PaintBrush::Solid(field),
            });
            commands.push(DisplayCommand::Stroke {
                shape: circle_shape(inset(square, half)),
                brush: PaintBrush::Solid(border),
                style: StrokeStyle::solid(stroke),
            });
            if checked {
                commands.push(DisplayCommand::Fill {
                    shape: circle_shape(inset(square, side * 0.25)),
                    brush: PaintBrush::Solid(faded(accent)),
                });
            }
        }
    }
    if let Some(clip) = clip {
        builder.push_marquee_content(node, DisplayCommand::PushClip(PaintShape::Rect(clip)));
    }
    for command in commands {
        builder.push_marquee_content(node, command);
    }
    if clip.is_some() {
        builder.push_marquee_content(node, DisplayCommand::PopClip);
    }
}

/// The mark drawn on an accent-colored widget: white, as in Gecko, unless
/// its WCAG 2 contrast ratio with `background` falls below 3:1, the AA
/// large-text floor that CSS Color 5 #contrast-color asks contrasting
/// colors to meet; black then contrasts more.
fn contrasting_mark(background: PaintColor) -> PaintColor {
    let PaintColor::Rgba(r, g, b, _) = background else {
        return PaintColor::Rgba(255, 255, 255, 255);
    };
    let linear = |channel: u8| {
        let c = f32::from(channel) / 255.0;
        if c <= 0.04045 {
            c / 12.92
        } else {
            ((c + 0.055) / 1.055).powf(2.4)
        }
    };
    let luminance = 0.2126 * linear(r) + 0.7152 * linear(g) + 0.0722 * linear(b);
    if 1.05 / (luminance + 0.05) >= 3.0 {
        PaintColor::Rgba(255, 255, 255, 255)
    } else {
        PaintColor::Rgba(0, 0, 0, 255)
    }
}

/// The ellipse inscribed in `rect`, as four cubic Bézier quarter arcs.
fn circle_shape(rect: CssRect) -> PaintShape {
    // The control-point distance that best approximates a quarter circle.
    const KAPPA: f32 = 0.552_284_8;
    let (rx, ry) = (rect.width / 2.0, rect.height / 2.0);
    let (cx, cy) = (rect.x + rx, rect.y + ry);
    let (kx, ky) = (rx * KAPPA, ry * KAPPA);
    let p = CssPoint::new;
    PaintShape::Path(vec![
        PathElement::MoveTo(p(cx + rx, cy)),
        PathElement::CurveTo(p(cx + rx, cy + ky), p(cx + kx, cy + ry), p(cx, cy + ry)),
        PathElement::CurveTo(p(cx - kx, cy + ry), p(cx - rx, cy + ky), p(cx - rx, cy)),
        PathElement::CurveTo(p(cx - rx, cy - ky), p(cx - kx, cy - ry), p(cx, cy - ry)),
        PathElement::CurveTo(p(cx + kx, cy - ry), p(cx + rx, cy - ky), p(cx + rx, cy)),
        PathElement::Close,
    ])
}

/// HTML Rendering §15.5.6 leaves the exact number-control UI to the user
/// agent, but explicitly calls a spinbox with up/down controls a reasonable
/// rendering for `type=number`. Keep the affordance in the graphical display
/// list (the terminal frontend uses its own character-cell adaptation), and
/// suppress it when CSS UI requests `appearance:none`.
fn paint_number_spin_buttons(fragment: &Frag, builder: &mut Builder<'_>) {
    let node = fragment.node;
    if node == NO_NODE
        || !builder.dom.input_spin_buttons(node)
        || fragment.w < 8.0
        || fragment.h < 8.0
    {
        return;
    }
    paint_cache::taint(paint_cache::Taint::Form);
    let rect = CssRect::new(fragment.x, fragment.y, fragment.w, fragment.h);
    let rail = fragment.w.clamp(8.0, 18.0);
    let center_x = rect.x + rect.width - rail * 0.5 - 1.0;
    let midpoint = rect.y + rect.height * 0.5;
    let half_width = (rail * 0.22).max(1.5);
    let inset = (rect.height * 0.16).max(1.5);
    let color = text_color(builder.dom, node, false);
    let up = PaintShape::Polygon {
        points: vec![
            CssPoint::new(center_x - half_width, midpoint - inset),
            CssPoint::new(center_x + half_width, midpoint - inset),
            CssPoint::new(center_x, rect.y + inset),
        ],
        evenodd: false,
    };
    let down = PaintShape::Polygon {
        points: vec![
            CssPoint::new(center_x - half_width, midpoint + inset),
            CssPoint::new(center_x + half_width, midpoint + inset),
            CssPoint::new(center_x, rect.y + rect.height - inset),
        ],
        evenodd: false,
    };
    for shape in [up, down] {
        builder.commands.push(DisplayCommand::Fill {
            shape,
            brush: PaintBrush::Solid(color),
        });
    }
}

/// HTML Rendering #the-select-element-2: the drop-down button belongs to the
/// widget's box, independently of the selected option's label.
fn paint_select_indicator(fragment: &Frag, builder: &mut Builder<'_>) {
    use super::inline::select_indicator_side;
    use super::style::LEFT;

    if fragment.paint.pseudo.is_some() {
        return;
    }
    let Some(side) = select_indicator_side(builder.dom, fragment.node) else {
        return;
    };
    let [top, right, bottom, left] = fragment.border;
    paint_drop_arrow(
        builder,
        fragment.node,
        CssRect::new(
            fragment.x + left,
            fragment.y + top,
            fragment.w - left - right,
            fragment.h - top - bottom,
        ),
        side == LEFT,
    );
}

fn paint_drop_arrow(builder: &mut Builder<'_>, node: NodeId, rect: CssRect, left: bool) {
    let rail = rect.width.min(super::inline::SELECT_INDICATOR_WIDTH);
    let height = rect.height;
    if rail <= 0. || height <= 0. {
        return;
    }
    paint_cache::taint(paint_cache::Taint::Form);
    let x = if left {
        rect.x + rail / 2.
    } else {
        rect.x + rect.width - rail / 2.
    };
    let y = rect.y + height / 2.;
    let half_width = (rail * 0.35).min(4.0);
    let half_height = (height * 0.25).min(2.0);
    let mut style = StrokeStyle::solid((rail.min(height) * 0.25).min(1.5));
    style.cap = LineCap::Round;
    builder.commands.push(DisplayCommand::Stroke {
        shape: PaintShape::Path(vec![
            PathElement::MoveTo(CssPoint::new(x - half_width, y - half_height)),
            PathElement::LineTo(CssPoint::new(x, y + half_height)),
            PathElement::LineTo(CssPoint::new(x + half_width, y - half_height)),
        ]),
        brush: PaintBrush::Solid(text_color(builder.dom, node, false)),
        style,
    });
}

/// A system color of `scheme` (CSS Color 4 #css-system-colors).
fn scheme_color(scheme: crate::dom::color_scheme::ColorScheme, name: &str) -> PaintColor {
    crate::dom::color_scheme::system_color(name, scheme)
        .and_then(PaintColor::parse_css)
        .unwrap_or(PaintColor::Rgba(255, 255, 255, 255))
}

/// The canvas surface a root element's color scheme supplies when no
/// background reaches the canvas: none for light, the page's default.
fn canvas_surface(dom: &Dom, root: NodeId) -> Option<PaintColor> {
    let scheme = dom.color_scheme(root);
    (scheme == crate::dom::color_scheme::ColorScheme::Dark).then(|| scheme_color(scheme, "canvas"))
}

/// Paint a CSS Basic User Interface 4 §3 outline. Unlike a border, the
/// outline is outside the border edge and does not affect layout. The
/// outline's exact stacking is intentionally UA-defined; emitting it at the
/// end of this fragment's paint keeps it visible over the fragment's own text
/// while preserving the surrounding Appendix E traversal.
fn paint_outline(fragment: &Frag, builder: &mut Builder<'_>) {
    if fragment.flow.hidden || fragment.flow.elided {
        return;
    }
    let Some(style) = PaintStyle::of(fragment) else {
        return;
    };
    paint_outline_box(
        builder,
        style,
        CssRect::new(fragment.x, fragment.y, fragment.w, fragment.h),
        fragment.paint.outline,
    );
}

fn paint_outline_box(
    builder: &mut Builder<'_>,
    source: PaintStyle,
    border_box: CssRect,
    outline: Outline,
) {
    if !outline.paints() {
        return;
    }
    let width = outline.width;
    let outset = outline.offset + width;
    let outer = CssRect::new(
        border_box.x - outset,
        border_box.y - outset,
        (border_box.width + outset * 2.0).max(0.0),
        (border_box.height + outset * 2.0).max(0.0),
    );
    // CSS UI 4 #outline-props: the outline follows the border-radius
    // curve, grown by the outset-adjusted border radius, so a square corner
    // stays square.
    let outer_radii = outset_radii(
        border_radii(builder.dom, source, border_box),
        border_box,
        outset,
    );
    let color = source
        .value(builder.dom, "outline-color")
        .and_then(|value| resolve_color_for_style(builder.dom, source, &value))
        .unwrap_or_else(|| {
            // CSS UI 4 #outline-color: auto uses the accent for an automatic
            // outline and currentColor for other outline styles.
            if outline.style == OutlineStyle::Auto {
                scheme_color(builder.dom.color_scheme(source.node()), "accentcolor")
            } else {
                text_color_for_style(builder.dom, source)
            }
        });
    // CSS UI 4 #outline-style: the border styles keep their meaning. Like
    // the box's border, the outline is a band around its edge, here of one
    // width, style and color on every side.
    let style = match outline.style {
        OutlineStyle::Dashed => "dashed",
        OutlineStyle::Dotted => "dotted",
        OutlineStyle::Double => "double",
        OutlineStyle::Groove => "groove",
        OutlineStyle::Ridge => "ridge",
        OutlineStyle::Inset => "inset",
        OutlineStyle::Outset => "outset",
        _ => "solid",
    };
    paint_border_edges(
        builder,
        BorderEdges {
            rect: outer,
            radii: outer_radii,
            widths: [width; 4],
            styles: [style; 4],
            colors: [color; 4],
        },
        false,
    );
}

/// CSS Backgrounds 3 #outset-adjusted-border-radius: the radii of `edge`
/// expanded by `outset`, which grow less where a corner is small for its
/// box, and stay zero (square) where they are zero.
fn outset_radii(radii: CornerRadii, edge: CssRect, outset: f32) -> CornerRadii {
    expanded_radii(radii, edge, [(outset, outset); 4])
}

fn expanded_radii(radii: CornerRadii, edge: CssRect, offsets: [(f32, f32); 4]) -> CornerRadii {
    CornerRadii {
        corners: std::array::from_fn(|i| {
            let (x, y) = radii.corners[i];
            let ratio = |radius: f32, length: f32| if length > 0. { radius / length } else { 0. };
            let coverage = 2. * ratio(x, edge.width).min(ratio(y, edge.height));
            let adjust = |radius: f32, outset: f32| {
                if outset <= 0. || radius > outset || coverage > 1. {
                    return (radius + outset).max(0.);
                }
                let ratio = radius / outset;
                radius + outset * (1. - (1. - ratio).powi(3) * (1. - coverage.powi(3)))
            };
            (adjust(x, offsets[i].0), adjust(y, offsets[i].1))
        }),
    }
}

/// The resident page actor serializes its own node identity into presentation
/// markup. Arena ids belong only to this parse/layout pass and must never be
/// confused with actor ids when dispatching Pointer Events or form updates.
fn interaction_actor(dom: &Dom, node: NodeId) -> Option<usize> {
    if node == NO_NODE {
        return None;
    }
    if dom.render_live() {
        // Layout and hit testing address the canonical arena directly. The
        // exact painted node is the Pointer Events target; dispatch/default
        // activation then follows the DOM event path inside the actor.
        return Some(node);
    }
    let mut current = Some(node);
    while let Some(node) = current {
        if let Some(actor) = dom
            .internal_marker(node, "data-trust-hover")
            .and_then(|value| value.parse().ok())
        {
            return Some(actor);
        }
        if let Some(marker) = dom.internal_marker(node, "data-trust-click")
            && let Some(actor) = marker
                .strip_prefix("x-trust-js:")
                .and_then(|rest| rest.split(':').next())
                .and_then(|value| value.parse().ok())
        {
            return Some(actor);
        }
        if matches!(
            dom.tag_name(node),
            Some("form" | "input" | "button" | "select" | "textarea")
        ) && let Some(actor) = dom
            .internal_marker(node, "data-trust-node")
            .and_then(|value| value.parse().ok())
        {
            return Some(actor);
        }
        if let Some(href) = dom.attr(node, "href")
            && let Some(marker) = href.strip_prefix("x-trust-js:")
            && let Some(actor) = marker
                .split(':')
                .next()
                .and_then(|value| value.parse().ok())
        {
            return Some(actor);
        }
        current = dom.node(node).parent;
    }
    None
}

/// The compositing groups [`push_layer`] opened around a stacking context.
#[derive(Clone, Copy, Default)]
struct ContextLayers {
    /// The group composited with the context's opacity and blend mode.
    outer: bool,
    /// A masked context's filters, in a group inside `outer`.
    filtered: bool,
}

/// Open the stacking context's compositing groups. `mask` is the paint
/// bound of a masked context's mask (`None` when a `no-clip` layer leaves
/// it unbounded), whose group needs an isolated backdrop of its own.
fn push_layer(
    fragment: &Frag,
    builder: &mut Builder<'_>,
    mask: Option<Option<CssRect>>,
    animated_opacity: bool,
) -> ContextLayers {
    let Some(style) = PaintStyle::of(fragment) else {
        return ContextLayers::default();
    };
    let opacity = if animated_opacity {
        1.0
    } else {
        fragment.paint.opacity.clamp(0.0, 1.0)
    };
    let blend = style
        .value(builder.dom, "mix-blend-mode")
        .as_deref()
        .map(blend_mode)
        .unwrap_or_default();
    // CSS Compositing 1 #isolation: `isolate` groups descendants so their
    // blend modes stop at this element.
    let isolate = style
        .value(builder.dom, "isolation")
        .is_some_and(|value| value.trim().eq_ignore_ascii_case("isolate"));
    let border_box = CssRect::new(fragment.x, fragment.y, fragment.w, fragment.h);
    let filters = resolve_filter_references(
        &fragment.paint.filters,
        style,
        "filter",
        border_box,
        builder,
    );
    // CSS Display 3 #visibility suppresses the box's own paint, including
    // its filtered backdrop. Keep its Backdrop Root for visible descendants
    // (Filter Effects 2 #BackdropRoot).
    let backdrop = (fragment.paint.backdrop
        && !matches!(
            style.value(builder.dom, "visibility").as_deref(),
            Some("hidden" | "collapse" | "force-hidden")
        ))
    .then(|| backdrop_filter(fragment, style, builder))
    .flatten();
    // Filter Effects 2 #BackdropRoot: filter, opacity below 1, a mask or
    // clip-path, a backdrop-filter, a blend mode, or will-change naming one
    // of those. Only needed once some box uses a backdrop filter.
    let backdrop_root = builder.backdrop_filters
        && ((!animated_opacity && fragment.paint.opacity < 1.0)
            || !filters.is_empty()
            || mask.is_some()
            || fragment.paint.backdrop
            || blend != BlendMode::Normal
            || has_clip_path_value(builder.dom, style)
            || will_change_backdrop_root(builder.dom, style));
    if let Some(clip) = mask {
        // Filters apply before the mask, which applies before opacity, so a
        // masked context's filters get their own group; the mask group then
        // composites onto the filtered result. Painting outside the mask's
        // painting areas is discarded either way, so bound the group there.
        // The element's own backdrop is drawn in its innermost group, under
        // its filters; that group is the Backdrop Root for its content.
        let filtered = !filters.is_empty();
        builder
            .commands
            .push(DisplayCommand::PushLayer(CompositingLayer {
                clip,
                backdrop: (!filtered).then(|| backdrop.clone()).flatten(),
                backdrop_root: !filtered && backdrop_root,
                ..CompositingLayer::new(opacity, blend, std::sync::Arc::from([]))
            }));
        if filtered {
            builder
                .commands
                .push(DisplayCommand::PushLayer(CompositingLayer {
                    backdrop,
                    backdrop_root,
                    ..CompositingLayer::new(1.0, BlendMode::Normal, filters)
                }));
        }
        return ContextLayers {
            outer: true,
            filtered,
        };
    }
    if opacity < 1.0
        || blend != BlendMode::Normal
        || isolate
        || !filters.is_empty()
        || backdrop.is_some()
        || backdrop_root
    {
        builder
            .commands
            .push(DisplayCommand::PushLayer(CompositingLayer {
                backdrop,
                backdrop_root,
                ..CompositingLayer::new(opacity, blend, filters)
            }));
        ContextLayers {
            outer: true,
            filtered: false,
        }
    } else {
        ContextLayers::default()
    }
}

/// Filter Effects 1 #FilterProperty `<url>`: resolve each reference to an
/// SVG `filter` element, of this document or an external resource document
/// (`dom::svg_external`), for the box whose border box is `border_box` (its
/// object bounding box and user space origin). "If the filter references a
/// non-existent object or the referenced object is not a filter element,
/// then the whole filter chain is ignored."
fn resolve_filter_references(
    filters: &std::sync::Arc<[crate::render::CssFilter]>,
    style: PaintStyle,
    property: &'static str,
    border_box: CssRect,
    builder: &mut Builder<'_>,
) -> std::sync::Arc<[crate::render::CssFilter]> {
    use crate::render::CssFilter;
    let node = style.node();
    if !filters
        .iter()
        .any(|filter| matches!(filter, CssFilter::Reference(_)))
    {
        return filters.clone();
    }
    let dom = builder.dom;
    let document_url = dom.style_resource_base(node, builder.base).into_owned();
    let sheet = dom.svg_sheet_base(node, property);
    let origin = dom.resource_document_url(node, &document_url).origin();
    let (fill_paint, stroke_paint) = dom.svg_filter_paints(node);
    let is_filter = |dom: &Dom, target: NodeId| {
        dom.tag_name(target) == Some("filter")
            && dom.namespace_uri(target) == Some("http://www.w3.org/2000/svg")
    };
    let mut resolved = Vec::with_capacity(filters.len());
    for filter in filters.iter() {
        let CssFilter::Reference(url) = filter else {
            resolved.push(filter.clone());
            continue;
        };
        // A reference that does not resolve (yet), or names no `filter`
        // element, makes the whole list ignored; so does a network error
        // fetching its document (#origin-restrictions: as if `none`).
        let graph = if local_reference(url, builder.base) {
            let target = dom.svg_resource_target(node, url, Some(builder.base));
            paint_cache::taint(paint_cache::Taint::Svg);
            dom.note_svg_resource_use(node, target);
            let Some(target) = target.filter(|&target| is_filter(dom, target)) else {
                return std::sync::Arc::from([]);
            };
            dom.svg_filter_graph_for(
                target,
                border_box,
                &crate::dom::FilterUse {
                    fill_paint,
                    stroke_paint,
                    document_url: Some(&document_url),
                    origin: Some(&origin),
                },
            )
        } else {
            let Some(absolute) = sheet
                .as_deref()
                .unwrap_or(&document_url)
                .join(url.trim())
                .ok()
                .filter(|absolute| absolute.fragment().is_some_and(|f| !f.is_empty()))
            else {
                return std::sync::Arc::from([]);
            };
            let crate::dom::ExternalSvg::Loaded(document) =
                dom.external_svg_with_sheet(node, &absolute, &document_url, sheet.as_deref())
            else {
                return std::sync::Arc::from([]);
            };
            let Some(target) = absolute
                .fragment()
                .and_then(|fragment| document.target(fragment))
                .filter(|&target| is_filter(&document.dom, target))
            else {
                return std::sync::Arc::from([]);
            };
            document.dom.svg_filter_graph_for(
                target,
                border_box,
                &crate::dom::FilterUse {
                    fill_paint,
                    stroke_paint,
                    document_url: Some(&document.url),
                    origin: Some(&origin),
                },
            )
        };
        // #feImageElement: the images the primitives draw are page images.
        for image in graph.images() {
            builder.image(image.source.to_string(), style.image_owner(property));
        }
        resolved.push(CssFilter::Graph(std::sync::Arc::new(graph)));
    }
    std::sync::Arc::from(resolved)
}

/// Filter Effects 2 #BackdropFilterProperty: the element's filter list and
/// border box shape (#backdrop-filter-operation step 4), or `None` when the
/// list is `none` or its references are invalid.
fn backdrop_filter(
    fragment: &Frag,
    style: PaintStyle,
    builder: &mut Builder<'_>,
) -> Option<std::sync::Arc<crate::render::BackdropFilter>> {
    let dom = builder.dom;
    let value = style.value(dom, "backdrop-filter")?;
    let units = Units::used(dom, style.node());
    let viewport = builder.viewport();
    let length = |text: &str| Len::parse(text, units, viewport)?.resolve(None);
    let filters = super::filter::filters(&value, &length, text_color_for_style(dom, style))?;
    let border_box = CssRect::new(fragment.x, fragment.y, fragment.w, fragment.h);
    let filters = resolve_filter_references(
        &filters.into(),
        style,
        "backdrop-filter",
        border_box,
        builder,
    );
    if filters.is_empty() {
        return None;
    }
    Some(std::sync::Arc::new(crate::render::BackdropFilter {
        filters,
        shape: rounded_shape(border_box, border_radii(dom, style, border_box)),
    }))
}

fn has_clip_path_value(dom: &Dom, style: PaintStyle) -> bool {
    style
        .value(dom, "clip-path")
        .is_some_and(|value| !value.trim().eq_ignore_ascii_case("none"))
}

/// Filter Effects 2 #BackdropRoot: "a will-change value specifying any
/// property that would create a Backdrop Root on non-initial value".
fn will_change_backdrop_root(dom: &Dom, style: PaintStyle) -> bool {
    style.value(dom, "will-change").is_some_and(|value| {
        value.split(',').any(|token| {
            matches!(
                token.trim().to_ascii_lowercase().as_str(),
                "filter"
                    | "opacity"
                    | "mask"
                    | "mask-image"
                    | "mask-border"
                    | "clip-path"
                    | "backdrop-filter"
                    | "mix-blend-mode"
            )
        })
    })
}

/// A stacking context's mask (CSS Masking 1 #positioned-masks): its layer
/// commands, bottom layer first, for a destination-in group.
struct MaskPaint {
    commands: Vec<DisplayCommand>,
    /// The union of the painted layers' painting areas, outside which the
    /// mask is transparent; `None` when a `no-clip` layer is unbounded.
    bounds: Option<CssRect>,
}

/// CSS Masking 1 #MaskValues: "apply the luminance-to-alpha coefficients
/// (as defined in the feColorMatrix filter primitive)" to the straight
/// color. Filter Effects 1 #feColorMatrixElement `luminanceToAlpha` uses the
/// sRGB/BT.709 coefficients 0.2126, 0.7152, 0.0722 (SVG 1.1's rounded
/// 0.2125/0.7154/0.0721 were superseded). An `<image>` mask layer has no
/// `mask` element, so no `color-interpolation` applies: sRGB values are used.
const LUMINANCE_TO_ALPHA: [f32; 20] = [
    0.0, 0.0, 0.0, 0.0, 0.0, //
    0.0, 0.0, 0.0, 0.0, 0.0, //
    0.0, 0.0, 0.0, 0.0, 0.0, //
    0.2126, 0.7152, 0.0722, 0.0, 0.0,
];

/// Build the mask of a stacking context from its `mask-*` layers (CSS
/// Masking 1 #layering). Each layer is sized, positioned, tiled and clipped
/// like a background layer, but with the mask's own box defaults: both
/// mask-origin and mask-clip are initially `border-box`.
fn mask_paint(fragment: &Frag, builder: &mut Builder<'_>) -> Option<MaskPaint> {
    let style = PaintStyle::of(fragment)?;
    let dom = builder.dom;
    let images = style.value(dom, "mask-image")?;
    if !super::style::has_mask_image(&images) {
        return None;
    }
    let images = split_top_level(&images, ',');
    let list = |property: &str, initial: &str| {
        style
            .value(dom, property)
            .unwrap_or_else(|| initial.to_string())
    };
    let (modes, composites) = (
        list("mask-mode", "match-source"),
        list("mask-composite", "add"),
    );
    let (origins, clips) = (
        list("mask-origin", "border-box"),
        list("mask-clip", "border-box"),
    );
    let (sizes, positions, repeats) = (
        list("mask-size", "auto"),
        list("mask-position", "0% 0%"),
        list("mask-repeat", "repeat"),
    );
    let [modes, composites, origins, clips, sizes, positions, repeats] = [
        &modes,
        &composites,
        &origins,
        &clips,
        &sizes,
        &positions,
        &repeats,
    ]
    .map(|value| split_top_level(value, ','));
    let border_box = CssRect::new(fragment.x, fragment.y, fragment.w, fragment.h);
    let padding_box = padding_box_with_style(fragment);
    let content_box = content_box_with_style(dom, fragment, padding_box, builder.viewport());
    let border_shape = rounded_shape(border_box, border_radii(dom, style, border_box));
    let lengths = LengthBasis::of(dom, style.node(), builder.viewport());
    // #the-mask-clip / #the-mask-origin: a box-generating element uses
    // content-box for fill-box and border-box for stroke-box and view-box.
    let mask_box = |value: &str| match value.trim() {
        "content-box" | "fill-box" => content_box,
        "padding-box" => padding_box,
        _ => border_box,
    };
    let start = builder.commands.len();
    // `None` until a layer paints; then the union of painting areas, or
    // `Some(None)` once an unclipped layer paints.
    let mut bounds: Option<Option<CssRect>> = None;
    let last = images.len() - 1;
    for (index, image) in images.iter().enumerate().rev() {
        // #the-mask-composite: the bottom layer has no layer below it to
        // composite with, so its operator is ignored.
        let compose = match layer_value(&composites, index, "add") {
            _ if index == last => CompositeOperator::SourceOver,
            "subtract" => CompositeOperator::SourceOut,
            "intersect" => CompositeOperator::SourceIn,
            "exclude" => CompositeOperator::Xor,
            _ => CompositeOperator::SourceOver,
        };
        // #the-mask-image: a <url> naming an element of this document is a
        // <mask-source>. One that is not a `mask` element counts as a
        // transparent black layer. A `mask` element positions, sizes and
        // clips its own layer (#layering, #the-mask-clip), and its mask values
        // are rendered with its `mask-type` unless `mask-mode` overrides it
        // (#the-mask-mode); its image is then used as an alpha mask.
        let mode = layer_value(&modes, index, "match-source");
        let mode_override = match mode {
            "luminance" => Some(true),
            "alpha" => Some(false),
            _ => None,
        };
        let mask_source = css_url(image.trim()).and_then(|url| {
            if local_reference(&url, builder.base) {
                let target = dom.svg_resource_target(style.node(), &url, Some(builder.base));
                paint_cache::taint(paint_cache::Taint::Svg);
                dom.note_svg_resource_use(style.node(), target);
                return Some(target.and_then(|mask| {
                    dom.svg_mask_image(
                        mask,
                        border_box,
                        subtree_bounds(fragment),
                        mode_override,
                        Some(builder.base),
                    )
                }));
            }
            // A URL with a fragment may name a `mask` element of another
            // document (#the-mask-image `<url>`): until that document has
            // loaded, or after a network error (#priv-sec: as if `none`),
            // the layer is transparent black. A loaded document whose
            // fragment names no `mask` element, or a response that is no
            // document, makes the URL a CSS image.
            let document_url = dom.style_resource_base(style.node(), builder.base);
            let sheet = dom.svg_sheet_base(style.node(), "mask-image");
            let absolute = sheet
                .as_deref()
                .unwrap_or(&document_url)
                .join(url.trim())
                .ok()?;
            absolute
                .fragment()
                .filter(|fragment| !fragment.is_empty())?;
            match dom.external_svg_with_sheet(
                style.node(),
                &absolute,
                &document_url,
                sheet.as_deref(),
            ) {
                crate::dom::ExternalSvg::Loaded(document) => {
                    let mask = absolute
                        .fragment()
                        .and_then(|fragment| document.target(fragment))?;
                    (document.dom.tag_name(mask) == Some("mask")).then_some(())?;
                    Some(document.dom.svg_mask_image(
                        mask,
                        border_box,
                        subtree_bounds(fragment),
                        mode_override,
                        Some(&document.url),
                    ))
                }
                crate::dom::ExternalSvg::NotDocument => None,
                crate::dom::ExternalSvg::Pending | crate::dom::ExternalSvg::Failed => Some(None),
            }
        });
        // #the-mask-mode: `match-source` is alpha for an <image>.
        let luminance = mask_source.is_none() && mode == "luminance";
        let grouped = compose != CompositeOperator::SourceOver || luminance;
        let group_start = builder.commands.len();
        if grouped {
            builder
                .commands
                .push(DisplayCommand::PushLayer(CompositingLayer {
                    compose,
                    ..CompositingLayer::new(1.0, BlendMode::Normal, std::sync::Arc::from([]))
                }));
        }
        let clip_value = layer_value(&clips, index, "border-box");
        let mut unclipped = clip_value == "no-clip";
        let mut clip = if unclipped {
            subtree_bounds(fragment)
        } else {
            mask_box(clip_value)
        };
        let source_image;
        let mut layer = ImageLayer {
            image: image.trim(),
            style,
            positioning: mask_box(layer_value(&origins, index, "border-box")),
            clip,
            clip_shape: if unclipped {
                PaintShape::Rect(clip)
            } else {
                background_clip_shape(clip, &border_shape, border_box)
            },
            border_shape: &border_shape,
            border_box,
            size: layer_value(&sizes, index, "auto"),
            position: layer_value(&positions, index, "0% 0%"),
            repeat: layer_value(&repeats, index, "repeat"),
            lengths,
            cors: true,
        };
        if let Some(Some((url, region))) = &mask_source {
            source_image = format!("url(\"{url}\")");
            unclipped = false;
            clip = *region;
            layer = ImageLayer {
                image: &source_image,
                positioning: *region,
                clip,
                clip_shape: PaintShape::Rect(clip),
                size: "100% 100%",
                position: "0% 0%",
                repeat: "no-repeat",
                ..layer
            };
        }
        let tiles = builder.commands.len();
        let painted = match &mask_source {
            Some(None) => false,
            _ => paint_image_layer(builder, layer),
        };
        if painted && luminance {
            // #MaskValues: the luminance of the straight color, multiplied
            // by the alpha of the tiles just painted into this layer's group.
            let tiles = builder.commands[tiles..].to_vec();
            builder
                .commands
                .push(DisplayCommand::PushLayer(CompositingLayer {
                    compose: CompositeOperator::DestinationIn,
                    ..CompositingLayer::new(
                        1.0,
                        BlendMode::Normal,
                        std::sync::Arc::from([crate::render::CssFilter::ColorMatrix(
                            LUMINANCE_TO_ALPHA,
                        )]),
                    )
                }));
            builder.commands.extend(tiles);
            builder.commands.push(DisplayCommand::PopLayer);
        }
        if grouped {
            // An empty source still clears the layers below for the
            // operators that keep only the source (intersect, subtract).
            if !painted
                && matches!(
                    compose,
                    CompositeOperator::SourceOver | CompositeOperator::Xor
                )
            {
                builder.commands.truncate(group_start);
            } else {
                builder.commands.push(DisplayCommand::PopLayer);
            }
        }
        if painted {
            bounds = Some(match bounds {
                None if unclipped => None,
                None => Some(clip),
                Some(Some(union)) if !unclipped => Some(crate::render::union_rect(union, clip)),
                Some(_) => None,
            });
        }
    }
    let commands = builder.commands.split_off(start);
    Some(MaskPaint {
        commands,
        // With no painted layer the mask is transparent black everywhere.
        bounds: bounds.unwrap_or(Some(CssRect::new(border_box.x, border_box.y, 0.0, 0.0))),
    })
}

/// Whether a CSS `url()` names this document (a fragment-only URL, or the
/// document's own URL with a fragment): CSS Values 4 #local-urls.
fn local_reference(url: &str, base: &Url) -> bool {
    let url = url.trim();
    if url.starts_with('#') {
        return true;
    }
    let Ok(mut resolved) = base.join(url) else {
        return false;
    };
    if resolved.fragment().is_none() {
        return false;
    }
    resolved.set_fragment(None);
    let mut document = base.clone();
    document.set_fragment(None);
    resolved == document
}

/// The border boxes of `fragment` and its descendants: the area an
/// unclipped (`no-clip`) mask layer must cover for the masked group.
fn subtree_bounds(fragment: &Frag) -> CssRect {
    let mut bounds = CssRect::new(fragment.x, fragment.y, fragment.w, fragment.h);
    for child in &fragment.children {
        let child = subtree_bounds(child);
        if child.width.is_finite() && child.height.is_finite() {
            bounds = crate::render::union_rect(bounds, child);
        }
    }
    bounds
}

fn paint_transform(fragment: &Frag, _builder: &Builder<'_>) -> Option<Affine2d> {
    let matrix = super::transform::matrix(fragment);
    (!matrix.is_identity()).then_some(matrix)
}

fn paint_background_images(
    fragment: &Frag,
    shape: PaintShape,
    builder: &mut Builder<'_>,
    canvas: Option<CssRect>,
) {
    if let Some(style) = PaintStyle::of(fragment) {
        paint_background_images_for_style(fragment, style, shape, builder, canvas, None);
    }
}

/// Return the root and propagated background source of a realized iframe
/// document. The child document is retained below its iframe owner in TRust's
/// arena, but it remains a distinct document/canvas for CSS painting.
fn frame_canvas_background(dom: &Dom, frame: NodeId) -> Option<(NodeId, NodeId)> {
    if !dom.is_child_viewport(frame) {
        return None;
    }
    let root = dom
        .children(dom.frame_document(frame)?)
        .into_iter()
        .find(|&child| dom.tag_name(child) == Some("html"))?;
    Some((root, canvas_background_node(dom, root)))
}

/// If `node` is the BODY supplying a nested document's canvas background,
/// return that source node. This suppresses the ordinary BODY-box paint after
/// the same values have been propagated to the iframe canvas.
fn nested_canvas_background_source(dom: &Dom, node: NodeId) -> Option<NodeId> {
    if node == NO_NODE || dom.tag_name(node) != Some("body") {
        return None;
    }
    let root = dom.parent_flat(node)?;
    if dom.tag_name(root) != Some("html") {
        return None;
    }
    let frame = dom.frame_owner(root)?;
    paint_cache::taint(paint_cache::Taint::Frame);
    let (document_root, source) = frame_canvas_background(dom, frame)?;
    (document_root == root).then_some(source)
}

fn paint_nested_document_canvas(fragment: &Frag, builder: &mut Builder<'_>) {
    paint_cache::taint(paint_cache::Taint::Frame);
    let Some((root, style_node)) = frame_canvas_background(builder.dom, fragment.node) else {
        return;
    };
    let Some(container) = builder
        .scroll_containers
        .iter()
        .find(|container| container.node == fragment.node)
        .cloned()
    else {
        return;
    };

    // The infinite CSS canvas only needs a finite retained representation out
    // to this viewport's scrolling-area edges. At every legal scroll offset,
    // that rectangle still completely covers the iframe scrollport.
    let canvas = CssRect::new(
        container.viewport.x,
        container.viewport.y,
        container.content.width.max(container.viewport.width),
        container.content.height.max(container.viewport.height),
    );
    builder
        .commands
        .push(DisplayCommand::PushClip(PaintShape::Rect(
            container.viewport,
        )));
    // CSS Compositing 1 #background-blend-mode: blended layers blend only
    // with each other and the canvas background color, never with the
    // embedding document behind the frame.
    let isolated = begin_background_isolation(builder, PaintStyle::Element(style_node));
    builder
        .commands
        .push(DisplayCommand::BeginScroll(container.node));
    // CSS Color Adjust 1 #color-scheme-effect: an embedded document whose
    // root's color scheme differs from the embedding element's gets an
    // opaque Canvas instead of a transparent canvas.
    let differs = builder.dom.color_scheme(root) != builder.dom.color_scheme(fragment.node);
    if let Some(color) = background_color(builder.dom, style_node)
        .filter(|color| !color.is_transparent())
        .or_else(|| differs.then(|| scheme_color(builder.dom.color_scheme(root), "canvas")))
    {
        builder.commands.push(DisplayCommand::Fill {
            shape: PaintShape::Rect(canvas),
            brush: PaintBrush::Solid(color),
        });
    }
    paint_background_images_for_style(
        fragment,
        PaintStyle::Element(style_node),
        PaintShape::Rect(canvas),
        builder,
        Some(canvas),
        // The nested root's box starts at its viewport origin and extends over
        // the scrollable document. It is not the embedding iframe's border or
        // padding box, whose geometry `fragment` otherwise describes.
        Some(canvas),
    );
    builder.commands.push(DisplayCommand::EndScroll);
    if isolated {
        builder.commands.push(DisplayCommand::PopLayer);
    }
    builder.commands.push(DisplayCommand::PopClip);
}

/// Return the element whose computed background is propagated to the canvas.
///
/// CSS Backgrounds 3 §2.11.2 gives HTML a special case: if the root's
/// `background-image` is `none` and its `background-color` is transparent, the
/// first direct `body` child supplies the canvas background. The body's used
/// background values are then treated as if they were specified on the root;
/// callers therefore use the root fragment for geometry while reading style
/// from this returned node.
fn canvas_background_node(dom: &Dom, root: NodeId) -> NodeId {
    let root_image = dom
        .computed_value_resolved(root, "background-image")
        .is_some_and(|value| !value.trim().eq_ignore_ascii_case("none"));
    let root_color = background_color(dom, root);
    if root_image || root_color.is_some_and(|color| !color.is_transparent()) {
        return root;
    }
    dom.children(root)
        .into_iter()
        .find(|&child| {
            dom.tag_name(child) == Some("body")
                && !dom.inside_skipped_contents(child)
                && dom.computed_value_resolved(child, "display").as_deref() != Some("none")
        })
        .unwrap_or(root)
}

fn paint_background_images_for_style(
    fragment: &Frag,
    style: PaintStyle,
    shape: PaintShape,
    builder: &mut Builder<'_>,
    canvas: Option<CssRect>,
    positioning_override: Option<CssRect>,
) {
    let Some(value) = style.value(builder.dom, "background-image") else {
        return;
    };
    let images = split_top_level(&value, ',');
    // CSS Backgrounds 3 #background-image: `none` counts as a layer but
    // draws nothing. Preserve indices in mixed lists (and the separately
    // painted color's bottom-layer clip), while avoiding image geometry and
    // style resolution when no layer can draw an image.
    if images
        .iter()
        .all(|layer| layer.trim().is_empty() || layer.trim().eq_ignore_ascii_case("none"))
    {
        return;
    }
    let border_box = fragment.decoration_box();
    let padding_box = padding_box_with_style(fragment);
    let content_box =
        content_box_with_style(builder.dom, fragment, padding_box, builder.viewport());
    let lengths = LengthBasis::of(builder.dom, style.node(), builder.viewport());
    let clip_value = style
        .value(builder.dom, "background-clip")
        .unwrap_or_else(|| "border-box".into());
    let origin_value = style
        .value(builder.dom, "background-origin")
        .unwrap_or_else(|| "padding-box".into());
    let clip_layers = split_top_level(&clip_value, ',');
    let origin_layers = split_top_level(&origin_value, ',');
    let repeat_value = style
        .value(builder.dom, "background-repeat")
        .unwrap_or_else(|| "repeat".into());
    let size_value = style
        .value(builder.dom, "background-size")
        .unwrap_or_else(|| "auto auto".into());
    let repeat_layers = split_top_level(&repeat_value, ',');
    // CSS Backgrounds 4 #background-position-longhands and #layering.
    // The shorthand expands to both axes. Match each list independently to
    // the image layers, including the initial offset for an unset axis.
    let axis_x = style.value(builder.dom, "background-position-x");
    let axis_y = style.value(builder.dom, "background-position-y");
    let positions_x = axis_x
        .as_deref()
        .map(|value| split_top_level(value, ','))
        .unwrap_or_default();
    let positions_y = axis_y
        .as_deref()
        .map(|value| split_top_level(value, ','))
        .unwrap_or_default();
    let size_layers = split_top_level(&size_value, ',');
    let attachment_value = style
        .value(builder.dom, "background-attachment")
        .unwrap_or_else(|| "scroll".into());
    let attachment_layers = split_top_level(&attachment_value, ',');
    let blend_value = style
        .value(builder.dom, "background-blend-mode")
        .unwrap_or_else(|| "normal".into());
    let blend_layers = split_top_level(&blend_value, ',');
    // CSS Backgrounds 3 #background-attachment: `fixed` is relative to the
    // viewport of the element's own document, which for a frame's document
    // is the frame's scrollport. (A serialized presentation arena has the
    // frame's `data-trust-frame` wrapper in its place.)
    let dom = builder.dom;
    let owner = dom.frame_owner(style.node()).or_else(|| {
        std::iter::successors(dom.node(style.node()).parent, |&node| dom.node(node).parent)
            .find(|&node| dom.internal_marker(node, "data-trust-frame").is_some())
    });
    let frame = owner.and_then(|frame| {
        builder
            .scroll_containers
            .iter()
            .find(|container| container.node == frame)
            .map(|container| (frame, container.viewport))
    });
    if owner.is_some() {
        paint_cache::taint(paint_cache::Taint::Frame);
    }
    let viewport = frame.map_or(
        CssRect::new(0.0, 0.0, builder.viewport_w, builder.viewport_h),
        |(_, viewport)| viewport,
    );
    // A fixed canvas layer's commands move to the viewport-pinned underlay
    // once that layer is done (every path below ends its iteration), after
    // closing the layer's blend group. A frame's canvas instead paints such
    // a layer outside the frame's scroll, re-entering it afterwards.
    let mut fixed_start: Option<usize> = None;
    let mut rescroll: Option<NodeId> = None;
    let mut blending = false;
    let pin_fixed = |builder: &mut Builder<'_>,
                     start: &mut Option<usize>,
                     rescroll: &mut Option<NodeId>,
                     blending: &mut bool| {
        if std::mem::take(blending) {
            builder.commands.push(DisplayCommand::PopLayer);
        }
        if let Some(start) = start.take() {
            let commands = builder.commands.split_off(start);
            builder.fixed_under.extend(commands);
        }
        if let Some(frame) = rescroll.take() {
            builder.commands.push(DisplayCommand::BeginScroll(frame));
        }
    };
    // CSS Backgrounds paints the first listed layer closest to the viewer, so
    // emit in reverse order after the background color.
    for (index, layer) in images.iter().enumerate().rev() {
        pin_fixed(builder, &mut fixed_start, &mut rescroll, &mut blending);
        let layer = layer.trim();
        if layer.eq_ignore_ascii_case("none") || layer.is_empty() {
            continue;
        }
        // CSS Backgrounds 3 #background-attachment: a fixed layer is
        // positioned against the viewport. On the canvas it also paints the
        // viewport and stays there while the document scrolls; other boxes
        // keep their painting area (their snapshot is exact at scroll 0).
        let fixed = layer_value(&attachment_layers, index, "scroll")
            .trim()
            .eq_ignore_ascii_case("fixed");
        let canvas = if fixed && canvas.is_some() {
            match frame {
                Some((frame, _)) => {
                    builder.commands.push(DisplayCommand::EndScroll);
                    rescroll = Some(frame);
                }
                None => fixed_start = Some(builder.commands.len()),
            }
            Some(viewport)
        } else {
            canvas
        };
        // CSS Compositing 1 #background-blend-mode: each layer blends with
        // the layers and color beneath it.
        let blend = blend_mode(layer_value(&blend_layers, index, "normal"));
        if blend != BlendMode::Normal {
            builder
                .commands
                .push(DisplayCommand::PushLayer(CompositingLayer::new(
                    1.0,
                    blend,
                    std::sync::Arc::from([]),
                )));
            blending = true;
        }
        // CSS Backgrounds 3 #background-attachment: a `local` layer is fixed
        // to the element's contents. In a scroll container it scrolls with
        // them, positioned and painted over the scrollable overflow area;
        // elsewhere `local` behaves as `scroll`.
        let local_area = (!fixed
            && canvas.is_none()
            && layer_value(&attachment_layers, index, "scroll")
                .trim()
                .eq_ignore_ascii_case("local"))
        .then(|| {
            builder
                .scroll_containers
                .iter()
                .find(|container| container.node == fragment.node)
                .map(|container| {
                    CssRect::new(
                        container.viewport.x,
                        container.viewport.y,
                        container.content.width.max(container.viewport.width),
                        container.content.height.max(container.viewport.height),
                    )
                })
        })
        .flatten();
        let local_depth = local_area.map(|_| builder.push_scroll_content_chain(fragment.node));
        let shape = if fixed && canvas.is_some() {
            PaintShape::Rect(viewport)
        } else if let Some(area) = local_area {
            PaintShape::Rect(area)
        } else {
            shape.clone()
        };
        let positioning_override = if fixed {
            Some(viewport)
        } else {
            local_area.or(positioning_override)
        };
        let origin = layer_value(&origin_layers, index, "padding-box");
        let positioning = positioning_override
            .unwrap_or_else(|| background_box(origin, border_box, padding_box, content_box));
        let clip_value = layer_value(&clip_layers, index, "border-box");
        let clip = canvas
            .or(local_area)
            .unwrap_or_else(|| background_box(clip_value, border_box, padding_box, content_box));
        // The border mask clips the layer once, including its outer radius.
        // Use the rectangle for tiling to preserve coverage at that edge.
        let rectangular_limit = PaintShape::Rect(clip);
        let border_limit = if background_clip_has_border_area(clip_value) {
            &rectangular_limit
        } else {
            &shape
        };
        let position = if positions_x.is_empty() && positions_y.is_empty() {
            std::borrow::Cow::Borrowed("0% 0%")
        } else {
            let x = position_edge(layer_value(&positions_x, index, "0%"), false);
            let y = position_edge(layer_value(&positions_y, index, "0%"), true);
            std::borrow::Cow::Owned(format!("{x} {y}"))
        };
        let paint = |builder: &mut Builder<'_>, clip_shape| {
            paint_image_layer(
                builder,
                ImageLayer {
                    image: layer,
                    style,
                    positioning,
                    clip,
                    clip_shape,
                    border_shape: border_limit,
                    border_box,
                    size: layer_value(&size_layers, index, "auto auto"),
                    position: &position,
                    repeat: layer_value(&repeat_layers, index, "repeat"),
                    lengths,
                    cors: false,
                },
            )
        };
        if canvas.is_some() {
            // CSS Backgrounds 4 #root-background: the canvas has its own
            // painting area, independent of the root/body background clip.
            paint(builder, shape.clone());
        } else if local_area.is_some() {
            // #background-attachment: the scrollable overflow area excludes
            // the border area. Text and a local layer scroll together.
            let shape = if background_clip_has_text(clip_value) {
                background_text_shape(fragment, builder.dom)
            } else if background_clip_has_border_area(clip_value) {
                PaintShape::Rect(CssRect::default())
            } else {
                shape.clone()
            };
            paint(builder, shape);
        } else {
            paint_background_layer(builder, fragment, style, &shape, clip_value, paint);
        }
        if let Some(depth) = local_depth {
            builder.pop_scroll_ancestors(depth);
        }
    }
    pin_fixed(builder, &mut fixed_start, &mut rescroll, &mut blending);
}

/// One image layer of a box: CSS Backgrounds 3 §§2.4-2.9 size, position and
/// tile it within its positioning area and clip it to its painting area.
/// CSS Masking 1 #positioned-masks reuses these definitions for mask layers.
struct ImageLayer<'a> {
    image: &'a str,
    /// Retain the originating element and pseudo for CSS resource policy.
    style: PaintStyle,
    positioning: CssRect,
    /// The painting area, and its (possibly rounded or glyph) shape.
    clip: CssRect,
    clip_shape: PaintShape,
    border_shape: &'a PaintShape,
    border_box: CssRect,
    size: &'a str,
    position: &'a str,
    repeat: &'a str,
    lengths: LengthBasis,
    /// A `<url>` image is fetched with a CORS request in Anonymous mode
    /// (CSS Masking 1 #priv-sec, for mask layers).
    cors: bool,
}

/// Paint `layer`, returning whether it painted anything: an unloaded or
/// failed image (CSS Images 3 #invalid-image) still counts as a layer but
/// draws nothing.
/// The most tiles one background layer paints; see `paint_image_layer`.
const MAX_BACKGROUND_TILES: usize = 65_536;

fn paint_image_layer(builder: &mut Builder<'_>, layer: ImageLayer<'_>) -> bool {
    let ImageLayer {
        image,
        style,
        positioning,
        clip,
        clip_shape,
        border_shape,
        border_box,
        size,
        position,
        repeat,
        lengths,
        cors,
    } = layer;
    let node = style.node();
    let Some(selected) = crate::dom::select_css_image(image, builder.dom.device_pixel_ratio())
    else {
        return false;
    };
    let image = selected.value.as_ref();
    // A gradient is an image with no natural size or ratio: CSS
    // Backgrounds 3 #background-size resolves its `auto` axes, and
    // cover/contain, to the positioning area. It is then positioned,
    // repeated and clipped exactly like any other image (§§2.4-2.6).
    let gradient = is_gradient(image);
    let (handle, (mut tile_w, mut tile_h)) = if gradient {
        (None, gradient_size(size, positioning, lengths))
    } else if let Some(url) = css_url(image).filter(|url| !url.is_empty()) {
        let base = builder.dom.style_resource_base(node, builder.base);
        let mut source = resolve_image_source(&base, &url);
        // CSS Images 4 #fetching-images. A blocked background has no
        // image data or natural dimensions, even from a data: URL.
        if !builder.dom.image_permitted(node, &source) {
            return false;
        }
        if cors && !source.starts_with("data:") && !source.starts_with("blob:") {
            source =
                crate::img::cors_image_source(&source, crate::http::CredentialsMode::SameOrigin);
        }
        let property = if cors {
            "mask-image"
        } else {
            "background-image"
        };
        let handle = builder.image(source.clone(), style.image_owner(property));
        // CSS Backgrounds 3 #background-size: auto/auto with a natural
        // ratio but neither natural dimension uses contain. SVG decoder
        // fallback pixels are not intrinsic width/height. This also keeps
        // the exact ratio for contain/cover and a single definite axis.
        let ratio_only = builder.svg_ratio(&source);
        let density = if ratio_only.is_some() {
            1.
        } else {
            selected.density
        };
        if density == 0. {
            // A zero raster resolution cannot supply finite natural sizes.
            return false;
        }
        // CSS Backgrounds 3 #background-image and CSS Images 3
        // #invalid-image: a loading image, or one that failed to load,
        // still counts as a layer but draws nothing. Only decoded
        // resources have an entry (pending ones carry a sentinel).
        let Some(natural) = builder
            .image_size(&source)
            .filter(|(w, h)| *w > 0 && *h > 0 && *w != u32::MAX && *h != u32::MAX)
            .map(|(w, h)| (w as f32 / density, h as f32 / density))
        else {
            return false;
        };
        (
            Some(handle),
            background_size(size, natural, positioning, ratio_only, lengths),
        )
    } else {
        return false;
    };
    let mut repeat = parse_background_repeat(repeat);
    if !tile_w.is_finite() || !tile_h.is_finite() || tile_w <= 0.0 || tile_h <= 0.0 {
        return false;
    }
    let (mut start_x, mut start_y) =
        background_position(position, positioning, (tile_w, tile_h), lengths);
    if matches!(repeat, BackgroundRepeat::Round) {
        let nx = (positioning.width / tile_w).round().max(1.0);
        let ny = (positioning.height / tile_h).round().max(1.0);
        tile_w = positioning.width / nx;
        tile_h = positioning.height / ny;
        (start_x, start_y) = background_position(position, positioning, (tile_w, tile_h), lengths);
        repeat = BackgroundRepeat::Repeat;
    }
    // CSS repeats an image without limit, but here each tile is a display
    // command. A layer that would need more than MAX_BACKGROUND_TILES of them
    // (a tiny tile over a large area) paints nothing instead of building a
    // display list of millions of commands that every frame then copies.
    let tiles_along = |extent: f32, tile: f32, repeated: bool| {
        if repeated {
            (extent / tile).ceil() + 1.0
        } else {
            1.0
        }
    };
    let tiles = match repeat {
        BackgroundRepeat::Space => {
            (positioning.width / tile_w).floor().max(1.0)
                * (positioning.height / tile_h).floor().max(1.0)
        }
        _ => {
            let x = matches!(repeat, BackgroundRepeat::Repeat | BackgroundRepeat::RepeatX);
            let y = matches!(repeat, BackgroundRepeat::Repeat | BackgroundRepeat::RepeatY);
            tiles_along(clip.width, tile_w, x) * tiles_along(clip.height, tile_h, y)
        }
    };
    if tiles.is_nan() || tiles > MAX_BACKGROUND_TILES as f32 {
        return false;
    }
    let tile = match handle {
        Some(handle) => LayerTile::Image(handle),
        None => match parse_gradient(image, CssRect::new(0.0, 0.0, tile_w, tile_h), lengths) {
            Some(brush) => LayerTile::Gradient(brush),
            None => return false,
        },
    };
    // Most gradients are one tile covering the whole painting area:
    // fill the clip shape directly, as a single command.
    let placed = CssRect::new(
        positioning.x + start_x,
        positioning.y + start_y,
        tile_w,
        tile_h,
    );
    if let LayerTile::Gradient(_) = tile
        && !matches!(repeat, BackgroundRepeat::Space)
        && placed.x <= clip.x
        && placed.y <= clip.y
        && placed.x + placed.width >= clip.x + clip.width
        && placed.y + placed.height >= clip.y + clip.height
        && let DisplayCommand::Fill { brush, .. } = tile.command(placed, node)
    {
        fill_background(builder, clip_shape, brush, border_shape);
        return true;
    }
    if matches!(repeat, BackgroundRepeat::Space) {
        // `space` preserves the intrinsic tile size and distributes
        // the remaining space between complete tiles. If only one
        // tile fits on an axis, CSS falls back to no-repeat there.
        let nx = (positioning.width / tile_w).floor() as usize;
        let ny = (positioning.height / tile_h).floor() as usize;
        builder.commands.push(DisplayCommand::PushClip(clip_shape));
        paint_spaced_background(
            builder,
            clip,
            node,
            &tile,
            positioning,
            (tile_w, tile_h),
            (start_x, start_y),
            nx,
            ny,
        );
        builder.commands.push(DisplayCommand::PopClip);
        return true;
    }
    builder.commands.push(DisplayCommand::PushClip(clip_shape));
    builder
        .commands
        .push(DisplayCommand::PushClip(background_clip_shape(
            clip,
            border_shape,
            border_box,
        )));
    // CSS Backgrounds 3 §§2.4 and 2.6: size and position the image
    // first, then repeat it as needed to cover the painting area.
    let x_repeat = matches!(repeat, BackgroundRepeat::Repeat | BackgroundRepeat::RepeatX);
    let y_repeat = matches!(repeat, BackgroundRepeat::Repeat | BackgroundRepeat::RepeatY);
    if !x_repeat {
        start_x += positioning.x;
    }
    if !y_repeat {
        start_y += positioning.y;
    }
    let x0 = if x_repeat {
        let absolute_start = positioning.x + start_x;
        positioning.x + (absolute_start - positioning.x).rem_euclid(tile_w) - tile_w
    } else {
        start_x
    };
    let y0 = if y_repeat {
        let absolute_start = positioning.y + start_y;
        positioning.y + (absolute_start - positioning.y).rem_euclid(tile_h) - tile_h
    } else {
        start_y
    };
    let x_end = clip.x + clip.width;
    let y_end = clip.y + clip.height;
    // Repeated tiles meet on device pixels, as in Gecko and Blink:
    // two antialiased edges sharing a fractional pixel would let
    // the content beneath show through as a seam.
    let ratio = builder.dom.device_pixel_ratio();
    let snap = |value: f32, repeat: bool| {
        if repeat {
            (value * ratio).round() / ratio
        } else {
            value
        }
    };
    let mut y = y0;
    let mut count = 0usize;
    while y < y_end && count < 4096 {
        let mut x = x0;
        let mut x_count = 0usize;
        while x < x_end && x_count < 4096 {
            let (left, top) = (snap(x, x_repeat), snap(y, y_repeat));
            let rect = CssRect::new(
                left,
                top,
                snap(x + tile_w, x_repeat) - left,
                snap(y + tile_h, y_repeat) - top,
            );
            builder.commands.push(tile.command(rect, node));
            if !x_repeat {
                break;
            }
            x += tile_w;
            x_count += 1;
        }
        if !y_repeat {
            break;
        }
        y += tile_h;
        count += 1;
    }
    builder.commands.push(DisplayCommand::PopClip);
    builder.commands.push(DisplayCommand::PopClip);
    true
}

/// Round a replaced element's content edges to device pixels, as Gecko and
/// Blink do. CSS leaves pixel snapping undefined (css-images-3
/// #the-image-rendering only governs scaling), but without it an image at
/// its natural size and a fractional offset, such as one centered in an
/// odd-width column, is resampled across pixel boundaries and blurs.
fn snap_to_device_pixels(rect: CssRect, ratio: f32) -> CssRect {
    if !(ratio.is_finite() && ratio > 0.0) {
        return rect;
    }
    let snap = |value: f32| (value * ratio).round() / ratio;
    let (left, top) = (snap(rect.x), snap(rect.y));
    CssRect::new(
        left,
        top,
        snap(rect.x + rect.width) - left,
        snap(rect.y + rect.height) - top,
    )
}

/// What one background layer paints into each of its tiles.
enum LayerTile {
    Image(ImageHandle),
    /// Laid out for a tile at the origin, and translated to each tile.
    Gradient(PaintBrush),
}

impl LayerTile {
    fn command(&self, rect: CssRect, node: NodeId) -> DisplayCommand {
        match self {
            Self::Image(handle) => DisplayCommand::Image {
                rect,
                handle: *handle,
                source_rect: None,
                // `rect` is the used background image size after CSS
                // Backgrounds §2.9. Rendering at intrinsic pixels here ignores
                // an authored `background-size` (a 2x source paints about twice
                // as large); fill the already aspect-correct tile exactly.
                fit: ImageFit::Fill,
                sampling: ImageSampling::Smooth,
                clip: None,
                node,
                link: None,
            },
            Self::Gradient(brush) => {
                let shift = |point: CssPoint| CssPoint::new(point.x + rect.x, point.y + rect.y);
                let mut brush = brush.clone();
                match &mut brush {
                    PaintBrush::LinearGradient { start, end, .. } => {
                        *start = shift(*start);
                        *end = shift(*end);
                    }
                    PaintBrush::RadialGradient { center, .. }
                    | PaintBrush::ConicGradient { center, .. } => *center = shift(*center),
                    PaintBrush::Solid(_) => {}
                }
                DisplayCommand::Fill {
                    shape: PaintShape::Rect(rect),
                    brush,
                }
            }
        }
    }
}

fn is_gradient(layer: &str) -> bool {
    let lower = layer.trim_start().to_ascii_lowercase();
    [
        "linear-gradient(",
        "radial-gradient(",
        "repeating-linear-gradient(",
        "repeating-radial-gradient(",
        "conic-gradient(",
        "repeating-conic-gradient(",
    ]
    .iter()
    .any(|prefix| lower.starts_with(prefix))
}

/// CSS Backgrounds 3 #background-size for an image without natural
/// dimensions or ratio: an `auto` axis, and cover/contain, take the
/// positioning area's size.
fn gradient_size(value: &str, area: CssRect, lengths: LengthBasis) -> (f32, f32) {
    let tokens = split_ws(value);
    if tokens.first().is_some_and(|token| {
        token.eq_ignore_ascii_case("cover") || token.eq_ignore_ascii_case("contain")
    }) {
        return (area.width, area.height);
    }
    (
        tokens
            .first()
            .and_then(|token| background_length(token, area.width, lengths))
            .unwrap_or(area.width),
        tokens
            .get(1)
            .and_then(|token| background_length(token, area.height, lengths))
            .unwrap_or(area.height),
    )
}

// A glyph mask can extend beyond the background border; ordinary background
// box shapes are already bounded and need no extra stateful clip commands.
fn fill_background(
    builder: &mut Builder<'_>,
    shape: PaintShape,
    brush: PaintBrush,
    border: &PaintShape,
) {
    let text = matches!(shape, PaintShape::Path(_));
    if text {
        builder
            .commands
            .push(DisplayCommand::PushClip(border.clone()));
    }
    builder.commands.push(DisplayCommand::Fill { shape, brush });
    if text {
        builder.commands.push(DisplayCommand::PopClip);
    }
}

fn background_clip_has_border_area(clip: &str) -> bool {
    matches!(clip, "border-area" | "border-area text")
}

fn background_clip_has_text(clip: &str) -> bool {
    matches!(clip, "text" | "border-area text")
}

/// CSS Backgrounds 4 #background-color: the color uses the bottom
/// image layer's clip, even if that layer's image is `none`.
fn paint_background_color(
    builder: &mut Builder<'_>,
    fragment: &Frag,
    style: PaintStyle,
    border: &PaintShape,
    fallback: Option<PaintColor>,
) {
    let Some(color) = background_color_for_style(builder.dom, style)
        .or(fallback)
        .filter(|color| !color.is_transparent())
    else {
        return;
    };
    let clips = style
        .value(builder.dom, "background-clip")
        .unwrap_or_default();
    let images = style
        .value(builder.dom, "background-image")
        .unwrap_or_else(|| "none".into());
    let index = split_top_level(&images, ',').len().saturating_sub(1);
    let clip = layer_value(&split_top_level(&clips, ','), index, "border-box");
    if background_clip_has_border_area(clip) {
        // A solid color can paint the coverage directly. Group translucent
        // colors so the text and border overlap only once.
        let (opaque, opacity) = match color {
            PaintColor::Rgba(r, g, b, a) => (PaintColor::Rgba(r, g, b, 255), f32::from(a) / 255.),
            other => (other, 1.),
        };
        if opacity < 1. {
            builder
                .commands
                .push(DisplayCommand::PushLayer(CompositingLayer::new(
                    opacity,
                    BlendMode::Normal,
                    std::sync::Arc::from([]),
                )));
        }
        paint_background_border_area(builder, fragment, style, border, clip, opaque);
        if opacity < 1. {
            builder.commands.push(DisplayCommand::PopLayer);
        }
        return;
    }
    paint_background_layer(builder, fragment, style, border, clip, |builder, shape| {
        fill_background(builder, shape, PaintBrush::Solid(color), border);
        true
    });
}

/// CSS Backgrounds 4 #background-clip (CSSWG snapshot 5e83e63e): clip a
/// border-area layer to the painted border strokes, ignoring border-color
/// alpha. Combine the stroke and glyph coverage in one mask when both are
/// specified, so a translucent background composites once where they overlap.
fn paint_background_layer(
    builder: &mut Builder<'_>,
    fragment: &Frag,
    style: PaintStyle,
    border: &PaintShape,
    clip: &str,
    paint: impl FnOnce(&mut Builder<'_>, PaintShape) -> bool,
) {
    let rect = fragment.decoration_box();
    if !background_clip_has_border_area(clip) {
        if background_clip_has_text(clip) {
            let shape = background_text_shape(fragment, builder.dom);
            paint(builder, shape);
            return;
        }
        let padding = padding_box_with_style(fragment);
        let content = content_box_with_style(builder.dom, fragment, padding, builder.viewport());
        let area = background_box(clip, rect, padding, content);
        paint(builder, background_clip_shape(area, border, rect));
        return;
    }
    // An isolated group holds this layer's pixels. Destination-in multiplies
    // them by the mask coverage without affecting the preceding backgrounds.
    let start = builder.commands.len();
    builder.commands.push(isolated_group());
    if !paint(builder, PaintShape::Rect(rect)) {
        builder.commands.truncate(start);
        return;
    }
    builder
        .commands
        .push(DisplayCommand::PushLayer(CompositingLayer {
            compose: CompositeOperator::DestinationIn,
            ..CompositingLayer::new(1.0, BlendMode::Normal, std::sync::Arc::from([]))
        }));
    paint_background_border_area(
        builder,
        fragment,
        style,
        border,
        clip,
        PaintColor::Rgba(0, 0, 0, 255),
    );
    builder.commands.push(DisplayCommand::PopLayer);
    builder.commands.push(DisplayCommand::PopLayer);
}

/// Paint the coverage shared by a solid background and an image layer's
/// alpha mask. A border image still paints above this as part of the border.
fn paint_background_border_area(
    builder: &mut Builder<'_>,
    fragment: &Frag,
    style: PaintStyle,
    border: &PaintShape,
    clip: &str,
    opaque: PaintColor,
) {
    if !fragment.paint.border_collapsed {
        let radii = match border {
            PaintShape::RoundedRect { radii, .. } => *radii,
            _ => CornerRadii::default(),
        };
        paint_border_strokes(fragment, style, radii, Some(opaque), builder);
    }
    if background_clip_has_text(clip) {
        let text = background_text_shape(fragment, builder.dom);
        fill_background(builder, text, PaintBrush::Solid(opaque), border);
    }
}

/// CSS Backgrounds 4 #valdef-background-clip-text: clipping includes in-flow
/// and floated descendants, independently of text color. Positioned
/// out-of-flow descendants do not contribute to the mask.
fn background_text_shape(fragment: &Frag, dom: &Dom) -> PaintShape {
    // The path is made of this fragment's descendant lines.
    paint_cache::taint(paint_cache::Taint::TextClip);
    fn collect(f: &Frag, dom: &Dom, path: &mut Vec<crate::render::PathElement>) {
        if fragment_skips_children(dom, f) {
            return;
        }
        if let FragKind::Line(line) = &f.kind {
            for piece in &line.pieces {
                let node = piece.item.style_node;
                if node != NO_NODE
                    && (dom.visibility_hidden(node) || content_paint_skipped(dom, node, true))
                {
                    continue;
                }
                let Some(label) = &piece.shaped else {
                    continue;
                };
                let origin =
                    CssPoint::new(f.x + piece.x + piece.paint_x, f.y + piece.y + piece.paint_y);
                // A multiline control's value is its laid-out line runs.
                let runs: Vec<(CssPoint, &crate::text::ShapedText)> = match &piece.control_text {
                    Some(text) => text
                        .lines
                        .iter()
                        .map(|line| {
                            (
                                CssPoint::new(origin.x + line.x, origin.y + line.y),
                                &line.shaped,
                            )
                        })
                        .collect(),
                    None => vec![(origin, label)],
                };
                for (origin, shaped) in runs {
                    let mut shaped = shaped.clone();
                    if node != NO_NODE {
                        (shaped.underline, shaped.strikethrough) = dom.text_decoration(node);
                    }
                    crate::text::append_text_path(
                        path,
                        &shaped,
                        origin,
                        decoration_style(dom, node),
                    );
                }
            }
        }
        for child in &f.children {
            if matches!(child.kind, FragKind::Oof(..) | FragKind::Fixed(_))
                || (child.node != NO_NODE
                    && dom
                        .computed_value_resolved(child.node, "position")
                        .is_some_and(|v| matches!(v.as_str(), "absolute" | "fixed")))
            {
                continue;
            }
            collect(child, dom, path);
        }
    }
    let mut path = Vec::new();
    collect(fragment, dom, &mut path);
    PaintShape::Path(path)
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum BackgroundRepeat {
    Repeat,
    RepeatX,
    RepeatY,
    NoRepeat,
    Space,
    Round,
}

fn parse_background_repeat(value: &str) -> BackgroundRepeat {
    let tokens = split_ws(value);
    if tokens.len() > 1 {
        let first = tokens[0].to_ascii_lowercase();
        let second = tokens[1].to_ascii_lowercase();
        return match (first.as_str(), second.as_str()) {
            ("repeat", "no-repeat") => BackgroundRepeat::RepeatX,
            ("no-repeat", "repeat") => BackgroundRepeat::RepeatY,
            ("no-repeat", "no-repeat") => BackgroundRepeat::NoRepeat,
            ("space", "space") => BackgroundRepeat::Space,
            ("round", "round") => BackgroundRepeat::Round,
            _ => BackgroundRepeat::Repeat,
        };
    }
    match tokens
        .first()
        .map(|token| token.to_ascii_lowercase())
        .as_deref()
    {
        Some("no-repeat") => BackgroundRepeat::NoRepeat,
        Some("repeat-x") => BackgroundRepeat::RepeatX,
        Some("repeat-y") => BackgroundRepeat::RepeatY,
        Some("space") => BackgroundRepeat::Space,
        Some("round") => BackgroundRepeat::Round,
        _ => BackgroundRepeat::Repeat,
    }
}

fn layer_value<'a>(layers: &[&'a str], index: usize, default: &'a str) -> &'a str {
    if layers.is_empty() {
        default
    } else {
        layers[index % layers.len()].trim()
    }
}

fn background_box(value: &str, border: CssRect, padding: CssRect, content: CssRect) -> CssRect {
    match value.trim().to_ascii_lowercase().as_str() {
        "content-box" => content,
        "padding-box" => padding,
        _ => border,
    }
}

fn padding_box_with_style(fragment: &Frag) -> CssRect {
    let [top, right, bottom, left] = fragment.border;
    let rect = fragment.decoration_box();
    CssRect::new(
        rect.x + left,
        rect.y + top,
        (rect.width - left - right).max(0.0),
        (rect.height - top - bottom).max(0.0),
    )
}

fn content_box_with_style(dom: &Dom, fragment: &Frag, padding: CssRect, viewport: Vp) -> CssRect {
    let width_basis = padding.width.max(0.0);
    let style = PaintStyle::of(fragment);
    let lengths = LengthBasis::of(dom, style.map_or(NO_NODE, PaintStyle::node), viewport);
    let pad = ["top", "right", "bottom", "left"].map(|side| {
        style
            .and_then(|style| style.value(dom, &format!("padding-{side}")))
            .as_deref()
            .and_then(|value| lengths.resolve(value, width_basis))
            .unwrap_or(0.0)
            .max(0.0)
    });
    CssRect::new(
        padding.x + pad[3],
        padding.y + pad[0],
        (padding.width - pad[1] - pad[3]).max(0.0),
        (padding.height - pad[0] - pad[2]).max(0.0),
    )
}

fn background_size(
    value: &str,
    natural: (f32, f32),
    area: CssRect,
    ratio_only: Option<f32>,
    lengths: LengthBasis,
) -> (f32, f32) {
    // Keep a nonzero ratio basis even for a zero-size positioning area: a
    // definite background width/height must still resolve its other axis.
    let natural = ratio_only.map_or(natural, |ratio| (ratio, 1.0));
    let tokens = split_ws(value);
    if tokens
        .first()
        .is_some_and(|token| token.eq_ignore_ascii_case("cover"))
    {
        let scale = (area.width / natural.0).max(area.height / natural.1);
        return (natural.0 * scale, natural.1 * scale);
    }
    if tokens
        .first()
        .is_some_and(|token| token.eq_ignore_ascii_case("contain"))
    {
        let scale = (area.width / natural.0).min(area.height / natural.1);
        return (natural.0 * scale, natural.1 * scale);
    }
    let width = tokens
        .first()
        .and_then(|token| background_length(token, area.width, lengths));
    let height = tokens
        .get(1)
        .and_then(|token| background_length(token, area.height, lengths));
    match (width, height) {
        (Some(w), Some(h)) => (w, h),
        (Some(w), None) => (w, natural.1 * w / natural.0),
        (None, Some(h)) => (natural.0 * h / natural.1, h),
        _ if ratio_only.is_some() => {
            let scale = (area.width / natural.0).min(area.height / natural.1);
            (natural.0 * scale, natural.1 * scale)
        }
        _ => natural,
    }
}

fn background_length(value: &str, basis: f32, lengths: LengthBasis) -> Option<f32> {
    if value.eq_ignore_ascii_case("auto") {
        return None;
    }
    // CSS Backgrounds 3 #background-size: a width or height that resolves
    // to zero means the image is not displayed, as if transparent.
    lengths.resolve(value, basis).map(|value| value.max(0.0))
}

pub(super) fn background_position(
    value: &str,
    area: CssRect,
    image: (f32, f32),
    lengths: LengthBasis,
) -> (f32, f32) {
    let tokens = split_ws(value);
    if tokens.len() >= 3 {
        return edge_offset_position(&tokens, area, image, lengths).unwrap_or((0.0, 0.0));
    }
    let (x, y) = match tokens.as_slice() {
        [] => ("0%", "0%"),
        [one] if matches!(one.to_ascii_lowercase().as_str(), "top" | "bottom") => ("50%", *one),
        [one] => (*one, "50%"),
        // CSS Backgrounds 3 #background-position: two keywords can occur
        // in either order. A vertical first keyword (or horizontal second
        // keyword) assigns the axes before resolving percentage offsets.
        [x, y]
            if matches!(x.to_ascii_lowercase().as_str(), "top" | "bottom")
                || matches!(y.to_ascii_lowercase().as_str(), "left" | "right") =>
        {
            (*y, *x)
        }
        [x, y, ..] => (*x, *y),
    };
    (
        background_position_component(x, area.width, image.0, false, lengths),
        background_position_component(y, area.height, image.1, true, lengths),
    )
}

/// The three- and four-value `<bg-position>` forms (CSS Backgrounds 3
/// #background-position): each edge keyword may be followed by an offset
/// from that edge, and `center` takes whichever axis remains.
fn edge_offset_position(
    tokens: &[&str],
    area: CssRect,
    image: (f32, f32),
    lengths: LengthBasis,
) -> Option<(f32, f32)> {
    let keyword = |token: &str| {
        let lower = token.to_ascii_lowercase();
        matches!(
            lower.as_str(),
            "left" | "right" | "top" | "bottom" | "center"
        )
        .then_some(lower)
    };
    let (mut x, mut y, mut centers) = (None, None, 0);
    let mut index = 0;
    while index < tokens.len() {
        let edge = keyword(tokens[index])?;
        let offset = tokens
            .get(index + 1)
            .filter(|token| keyword(token).is_none())
            .copied();
        index += 1 + usize::from(offset.is_some());
        let axis = match edge.as_str() {
            "left" | "right" => &mut x,
            "top" | "bottom" => &mut y,
            _ if offset.is_none() => {
                centers += 1;
                continue;
            }
            _ => return None,
        };
        if axis.replace((edge, offset)).is_some() {
            return None;
        }
    }
    for _ in 0..centers {
        if x.is_none() {
            x = Some(("center".into(), None));
        } else if y.is_none() {
            y = Some(("center".into(), None));
        } else {
            return None;
        }
    }
    let resolve = |(edge, offset): (String, Option<&str>), area: f32, image: f32| {
        let offset = offset
            .and_then(|offset| lengths.resolve(offset, area - image))
            .unwrap_or(0.0);
        match edge.as_str() {
            "right" | "bottom" => area - image - offset,
            "center" => (area - image) / 2.0,
            _ => offset,
        }
    };
    Some((
        resolve(x.unwrap_or(("center".into(), None)), area.width, image.0),
        resolve(y.unwrap_or(("center".into(), None)), area.height, image.1),
    ))
}

/// One computed background-position-x or -y value as an edge keyword
/// with an optional offset, so both axes combine into a valid
/// `<bg-position>`. A bare offset is from the left or top edge.
fn position_edge(value: &str, vertical: bool) -> String {
    let mut tokens = value.split_whitespace();
    let first = tokens.next().unwrap_or("0%");
    let rest: Vec<&str> = tokens.collect();
    let edge = match first.to_ascii_lowercase().as_str() {
        "center" => return "center".into(),
        "left" if !vertical => "left",
        "right" if !vertical => "right",
        "top" if vertical => "top",
        "bottom" if vertical => "bottom",
        _ => {
            let start = if vertical { "top" } else { "left" };
            return format!("{start} {value}");
        }
    };
    if rest.is_empty() {
        edge.to_string()
    } else {
        format!("{edge} {}", rest.join(" "))
    }
}

fn background_position_component(
    value: &str,
    area: f32,
    image: f32,
    vertical: bool,
    lengths: LengthBasis,
) -> f32 {
    match value.trim().to_ascii_lowercase().as_str() {
        "left" if !vertical => 0.0,
        "top" if vertical => 0.0,
        "center" => (area - image) / 2.0,
        "right" if !vertical => area - image,
        "bottom" if vertical => area - image,
        // A percentage (also inside calc()) is of the area minus the image.
        other => lengths.resolve(other, area - image).unwrap_or(0.0),
    }
}

fn background_clip_shape(clip: CssRect, original: &PaintShape, border: CssRect) -> PaintShape {
    if clip == border {
        original.clone()
    } else if let PaintShape::RoundedRect { radii, .. } = original {
        // CSS Backgrounds 3 §3.11/§5.2: the padding and content edges retain
        // the outer corner curve after subtracting the intervening border
        // and padding widths. A rectangular clip paints square corners inside
        // an otherwise rounded button when background-clip is padding-box.
        rounded_shape(clip, inset_radii(*radii, border, clip))
    } else {
        PaintShape::Rect(clip)
    }
}

#[allow(clippy::too_many_arguments)]
fn paint_spaced_background(
    builder: &mut Builder<'_>,
    clip: CssRect,
    node: NodeId,
    layer: &LayerTile,
    area: CssRect,
    tile: (f32, f32),
    start: (f32, f32),
    nx: usize,
    ny: usize,
) {
    builder
        .commands
        .push(DisplayCommand::PushClip(PaintShape::Rect(clip)));
    let (tile_w, tile_h) = tile;
    let gap_x = if nx > 1 {
        (area.width - nx as f32 * tile_w) / (nx - 1) as f32
    } else {
        0.0
    };
    let gap_y = if ny > 1 {
        (area.height - ny as f32 * tile_h) / (ny - 1) as f32
    } else {
        0.0
    };
    let y_count = ny.clamp(1, 4096);
    let x_count = nx.clamp(1, 4096);
    for row in 0..y_count {
        for col in 0..x_count {
            let x = area.x + start.0 + col as f32 * (tile_w + gap_x);
            let y = area.y + start.1 + row as f32 * (tile_h + gap_y);
            builder
                .commands
                .push(layer.command(CssRect::new(x, y, tile_w, tile_h), node));
        }
    }
    builder.commands.push(DisplayCommand::PopClip);
}

/// A rounded contour and its reverse form a nonzero-winding border ring.
/// CSS Backgrounds 3 #corner-shaping subtracts each side's inset from the
/// corresponding outer radius, including unequal border widths.
fn rounded_contour(rect: CssRect, radii: CornerRadii, reverse: bool) -> Vec<PathElement> {
    let x = rect.x;
    let y = rect.y;
    let r = x + rect.width;
    let b = y + rect.height;
    let [(tlx, tly), (trx, try_), (brx, bry), (blx, bly)] = radii.corners;
    let k = 0.5522848;
    let point = CssPoint::new;
    let start = point(x + tlx, y);
    let path = vec![
        PathElement::MoveTo(start),
        PathElement::LineTo(point(r - trx, y)),
        PathElement::CurveTo(
            point(r - trx + k * trx, y),
            point(r, y + try_ - k * try_),
            point(r, y + try_),
        ),
        PathElement::LineTo(point(r, b - bry)),
        PathElement::CurveTo(
            point(r, b - bry + k * bry),
            point(r - brx + k * brx, b),
            point(r - brx, b),
        ),
        PathElement::LineTo(point(x + blx, b)),
        PathElement::CurveTo(
            point(x + blx - k * blx, b),
            point(x, b - bly + k * bly),
            point(x, b - bly),
        ),
        PathElement::LineTo(point(x, y + tly)),
        PathElement::CurveTo(
            point(x, y + tly - k * tly),
            point(x + tlx - k * tlx, y),
            start,
        ),
        PathElement::Close,
    ];
    if !reverse {
        return path;
    }
    let mut previous = start;
    let mut segments = Vec::new();
    for segment in path.into_iter().skip(1) {
        match segment {
            PathElement::LineTo(end) => {
                segments.push(PathElement::LineTo(previous));
                previous = end;
            }
            PathElement::CurveTo(a, b, end) => {
                segments.push(PathElement::CurveTo(b, a, previous));
                previous = end;
            }
            _ => {}
        }
    }
    let mut out = vec![PathElement::MoveTo(start)];
    out.extend(segments.into_iter().rev());
    out.push(PathElement::Close);
    out
}

fn border_ring(
    rect: CssRect,
    radii: CornerRadii,
    widths: [f32; 4],
    start: f32,
    end: f32,
) -> PaintShape {
    let inset = |fraction: f32| {
        CssRect::new(
            rect.x + widths[3] * fraction,
            rect.y + widths[0] * fraction,
            (rect.width - (widths[1] + widths[3]) * fraction).max(0.),
            (rect.height - (widths[0] + widths[2]) * fraction).max(0.),
        )
    };
    let outer = inset(start);
    let inner = inset(end);
    let mut path = rounded_contour(outer, inset_radii(radii, rect, outer), false);
    if inner.width > 0. && inner.height > 0. {
        path.extend(rounded_contour(
            inner,
            inset_radii(radii, rect, inner),
            true,
        ));
    }
    PaintShape::Path(path)
}

/// The light and dark relief of a 3D border style. CSS Backgrounds 3
/// #border-style leaves the exact colors to the UA; like Gecko
/// (`NS_GetSpecial3DColors`), the light side keeps the border color and the
/// dark side is two thirds of it, except that black uses 70%/30% gray so
/// its relief stays visible.
fn border_shade(color: PaintColor, light: bool) -> PaintColor {
    let PaintColor::Rgba(r, g, b, a) = color else {
        return color;
    };
    if (r, g, b) == (0, 0, 0) {
        let gray = if light { 178 } else { 76 };
        return PaintColor::Rgba(gray, gray, gray, a);
    }
    if light {
        return color;
    }
    let dark = |v: u8| (f32::from(v) * (2.0 / 3.0)) as u8;
    PaintColor::Rgba(dark(r), dark(g), dark(b), a)
}

/// CSS 2.2 Appendix E step 7.2.1.4.1 and CSS Backgrounds 3
/// #box-decoration-break: each line fragment of a non-replaced inline box
/// paints its shadow, background and border beneath the line's content. The
/// fragment spans the box's pieces on this line horizontally and its content
/// area (its own font's ascent to descent, CSS 2.2 §10.6.1) plus vertical
/// padding and border; with `slice`, the start/end edges appear only where
/// the box begins/ends.
fn paint_inline_box_decorations<'p>(
    builder: &mut Builder<'_>,
    fragment: &Frag,
    line: &super::flow::LineFrag,
    anonymous_line: bool,
    generated_inline: Option<InlineBoxKey>,
    pieces: impl Iterator<Item = &'p Piece> + Clone,
    empty_boxes: &[EmptyInlineBox],
) {
    struct Run {
        node: super::inline::InlineBoxKey,
        decorated: bool,
        hit: CssRect,
        left: f32,
        right: f32,
        top: f32,
        bottom: f32,
        left_edge: bool,
        right_edge: bool,
    }
    // A relatively positioned box paints at its offset (CSS 2 §9.4.3), which
    // its fragments and content area include.
    // CSS 2 §10.8 / Appendix E #each-box: empty inline boxes retain their
    // font-based content area and paint their background and borders too.
    let runs =
        super::inline::line_box_fragments_in_groups(pieces.clone(), empty_boxes, |entry, group| {
            (entry.decorated || entry.key.1.is_none()) && group == generated_inline
        })
        .into_iter()
        .map(|run| {
            let (top, bottom) = run
                .entry
                .content_area(fragment.y, line.height, line.baseline);
            Run {
                node: run.entry.key,
                decorated: run.entry.decorated,
                hit: super::measure::inline_hit_rect(fragment, line, &run),
                left: fragment.x + run.x0,
                right: fragment.x + run.x1,
                top,
                bottom,
                left_edge: run.left_edge,
                right_edge: run.right_edge,
            }
        });
    for run in runs {
        let (node, pseudo) = run.node;
        let style = match pseudo {
            None => PaintStyle::Element(node),
            Some(which) => PaintStyle::Pseudo(node, which),
        };
        if builder.content_skipped(
            node,
            pseudo.is_some_and(|which| which != PseudoEl::Backdrop),
        ) {
            continue;
        }
        let hidden = match pseudo {
            None => builder.dom.visibility_hidden(node),
            Some(_) => style
                .value(builder.dom, "visibility")
                .is_some_and(|value| matches!(value.trim(), "hidden" | "collapse")),
        };
        if hidden {
            continue;
        }
        // CSSOM View §5 and CSS 2 Appendix E. Inline ancestors have
        // their own boxes even without decoration or direct text.
        // Paint their hit regions under the descendants in this line.
        if !run.decorated || line.sideways {
            if pseudo.is_none()
                && run.hit.width > 0.
                && run.hit.height > 0.
                && builder.dom.point_hit_testable(node)
            {
                let depth = if anonymous_line {
                    builder.push_scroll_content_chain(node)
                } else {
                    0
                };
                let clipped = anonymous_line
                    .then(|| builder.ancestor_clip(node, fragment.clip))
                    .flatten()
                    .is_some_and(|clip| builder.push_hard_clip(clip));
                inline_hit(builder, node, run.hit, PaintShape::Rect(run.hit));
                if clipped {
                    builder.pop_hard_clip();
                }
                builder.pop_scroll_ancestors(depth);
            }
            continue;
        }
        let (top, bottom) = (run.top, run.bottom);
        let box_style = match pseudo {
            None => super::style::BoxStyle::of(builder.dom, node, builder.viewport()),
            Some(which) => {
                super::style::BoxStyle::of_pseudo(builder.dom, node, which, builder.viewport())
            }
        };
        let basis = Some(fragment.w);
        let pad = |side: usize| box_style.padding[side].resolve(basis).unwrap_or(0.0);
        let [bt, br, bb, bl] = box_style.border;
        let border = [
            bt,
            if run.right_edge { br } else { 0.0 },
            bb,
            if run.left_edge { bl } else { 0.0 },
        ];
        let y = top - pad(super::style::TOP) - bt;
        let rect = CssRect::new(
            run.left,
            y,
            (run.right - run.left).max(0.0),
            bottom + pad(super::style::BOTTOM) + bb - y,
        );
        if rect.width <= 0.0 || rect.height <= 0.0 {
            continue;
        }
        let mut paint = fragment.paint.clone();
        paint.pseudo = pseudo.map(|which| (node, which));
        let decoration = Frag {
            flow: fragment.flow,
            node,
            x: rect.x,
            y: rect.y,
            w: rect.width,
            h: rect.height,
            border,
            css_size: None,
            content_size: None,
            content_offset: [border[3], border[0]],
            paint,
            clip: fragment.clip,
            kind: FragKind::Block,
            children: text_clip_line(builder.dom, style, fragment, line, run.node, pieces.clone())
                .into_iter()
                .collect(),
        };
        let mut radii = border_radii(builder.dom, style, rect);
        if !run.left_edge {
            radii.corners[0] = (0.0, 0.0);
            radii.corners[3] = (0.0, 0.0);
        }
        if !run.right_edge {
            radii.corners[1] = (0.0, 0.0);
            radii.corners[2] = (0.0, 0.0);
        }
        let scroll_depth = if fragment.paint.outside_marker {
            builder.push_scroll_ancestors(node)
        } else if anonymous_line {
            builder.push_scroll_content_chain(node)
        } else {
            0
        };
        let clipped = anonymous_line
            .then(|| builder.ancestor_clip(node, fragment.clip))
            .flatten()
            .is_some_and(|clip| builder.push_hard_clip(clip));
        let shape = rounded_shape(rect, radii);
        let slice = (run.left_edge, run.right_edge);
        paint_sliced_box_shadows(builder, style, rect, radii, border, slice, false);
        let isolated = begin_background_isolation(builder, style);
        paint_background_color(builder, &decoration, style, &shape, None);
        paint_background_images(&decoration, shape, builder, None);
        if isolated {
            builder.commands.push(DisplayCommand::PopLayer);
        }
        paint_sliced_box_shadows(builder, style, rect, radii, border, slice, true);
        paint_borders(&decoration, radii, builder);
        if pseudo.is_none() && builder.dom.point_hit_testable(node) {
            inline_hit(builder, node, rect, rounded_shape(rect, radii));
        }
        if clipped {
            builder.pop_hard_clip();
        }
        builder.pop_scroll_ancestors(scroll_depth);
    }
}

fn inline_hit(builder: &mut Builder<'_>, node: NodeId, rect: CssRect, shape: PaintShape) {
    let link = if builder.dom.tag_name(node) == Some("a") {
        builder.dom.attr(node, "href").map(|href| {
            if builder.dom.render_clickable(node) {
                crate::doc::Link::JsClick {
                    node,
                    href: href.to_owned(),
                }
            } else {
                crate::http::resolve(builder.base, href)
            }
        })
    } else {
        None
    };
    builder.push_box_hit(
        HitRegion {
            geometry: None,
            node,
            rect,
            link,
            scroll_target: builder.hit_scroll_target(node),
            actor: interaction_actor(builder.dom, node),
            cursor: cursor_value(builder.dom, node),
        },
        shape,
    );
}

/// CSS Backgrounds 4 #valdef-background-clip-text: a text-clipped background
/// is masked by the text of the element and its in-flow descendants. For an
/// inline box that is its pieces on this line, which `background_text_shape`
/// finds as a line child of the box's decoration fragment.
fn text_clip_line<'p>(
    dom: &Dom,
    style: PaintStyle,
    fragment: &Frag,
    line: &super::flow::LineFrag,
    node: super::inline::InlineBoxKey,
    pieces: impl Iterator<Item = &'p Piece>,
) -> Option<Frag> {
    let clips = style.value(dom, "background-clip")?;
    if !split_top_level(&clips, ',')
        .iter()
        .any(|clip| background_clip_has_text(clip.trim()))
    {
        return None;
    }
    let pieces = pieces
        .filter(|piece| {
            piece
                .boxes
                .as_ref()
                .is_some_and(|boxes| boxes.chain.iter().any(|entry| entry.key == node))
        })
        .cloned()
        .collect();
    Some(Frag {
        flow: fragment.flow,
        node: fragment.node,
        x: fragment.x,
        y: fragment.y,
        w: fragment.w,
        h: fragment.h,
        border: [0.0; 4],
        css_size: None,
        content_size: None,
        content_offset: [0.0; 2],
        paint: Default::default(),
        clip: fragment.clip,
        kind: FragKind::Line(std::sync::Arc::new(super::flow::LineFrag {
            sideways: line.sideways,
            atom_boxes: Vec::new(),
            band: line.band,
            alignment_offset: line.alignment_offset,
            justification: line.justification,
            pieces,
            contains_atomic_inline: false,
            empty_boxes: Vec::new(),
            width: line.width,
            height: line.height,
            baseline: line.baseline,
            ascent: line.ascent,
            descent: line.descent,
            forced: line.forced,
            laid: None,
        })),
        children: Vec::new(),
    })
}

/// CSS Backgrounds and Borders §6: background first, then border. A uniform
/// solid border is one filled ring and a uniform dashed one one stroked
/// path; non-uniform sides retain each side's own color/style and CSS-pixel
/// width.
fn paint_borders(fragment: &Frag, radii: CornerRadii, builder: &mut Builder<'_>) {
    let Some(style) = PaintStyle::of(fragment) else {
        return;
    };
    // CSS Tables 3 #drawing-collapsed-borders-1 and -2: a collapsed table
    // and its cells paint no borders of their own; the table's resolved
    // grid edges are painted once each by `paint_collapsed_borders`.
    if fragment.paint.border_collapsed {
        return;
    }
    if paint_border_image(fragment, style, builder) {
        return;
    }
    paint_border_strokes(fragment, style, radii, None, builder);
}

/// HTML Rendering #the-fieldset-and-legend-elements. Clip the border
/// alone. Punch the opening in one winding path so translucent edges and
/// corners are drawn once, including when inline margins are negative.
fn push_legend_clip(builder: &mut Builder<'_>, fragment: &Frag, area: CssRect) -> bool {
    let Some(opening) = fragment.legend_opening(area) else {
        return false;
    };
    let mut path = rounded_contour(area, CornerRadii::default(), false);
    path.extend(rounded_contour(opening, CornerRadii::default(), true));
    builder
        .commands
        .push(DisplayCommand::PushClip(PaintShape::Path(path)));
    true
}

fn paint_border_strokes(
    fragment: &Frag,
    style: PaintStyle,
    radii: CornerRadii,
    color_override: Option<PaintColor>,
    builder: &mut Builder<'_>,
) {
    if fragment.border.iter().all(|v| *v <= 0.0) {
        return;
    }
    // CSS Backgrounds 3 #corner-transitions. A zero-width side leaves
    // the corner to its neighbor. Retain all four inputs if even a tiny
    // width could pass the uniform dashed stroke tolerance below.
    let uniform_widths = matching_border_widths(fragment.border);
    let needed = fragment.border.map(|w| uniform_widths || w != 0.);
    let styles: [_; 4] = std::array::from_fn(|side| {
        if needed[side] {
            style.value(builder.dom, BORDER_STYLES[side])
        } else {
            None
        }
    });
    let styles = styles
        .each_ref()
        .map(|kind| match kind.as_deref().unwrap_or("none") {
            // The relief styles cover a continuous band. Their shading has no
            // effect on the coverage used for a clipped background.
            "groove" | "ridge" | "inset" | "outset" if color_override.is_some() => "solid",
            kind => kind,
        });
    let colors = color_override.map_or_else(
        || {
            let mut fallback = None;
            std::array::from_fn(|side| {
                if !needed[side] {
                    return PaintColor::Foreground;
                }
                border_color(builder.dom, style, side).unwrap_or_else(|| {
                    *fallback.get_or_insert_with(|| text_color_for_style(builder.dom, style))
                })
            })
        },
        |color| [color; 4],
    );
    let rect = fragment.decoration_box();
    let clipped = push_legend_clip(builder, fragment, rect);
    paint_border_edges(
        builder,
        BorderEdges {
            rect,
            radii,
            widths: fragment.border,
            styles,
            colors,
        },
        false,
    );
    if clipped {
        builder.commands.push(DisplayCommand::PopClip);
    }
}

/// css-multicol-1 #column-gaps-and-rules: each rule in the middle of its
/// column gap, the column height long, drawn just above the multicol
/// container's border in `column-rule-style` and `column-rule-color`. The
/// rules scroll along with the columns.
fn paint_column_rules(fragment: &Frag, style: PaintStyle, builder: &mut Builder<'_>) {
    let Some(rules) = fragment.paint.column_rules.as_deref() else {
        return;
    };
    let rule_style = style
        .value(builder.dom, "column-rule-style")
        .unwrap_or_else(|| "none".into())
        .trim()
        .to_ascii_lowercase();
    let color = style
        .value(builder.dom, "column-rule-color")
        .and_then(|value| resolve_color_for_style(builder.dom, style, &value))
        .unwrap_or_else(|| text_color_for_style(builder.dom, style));
    let scroll_depth = builder.push_scroll_content_chain(fragment.node);
    for &[x, y, height] in &rules.lines {
        paint_border_edges(
            builder,
            BorderEdges {
                rect: CssRect::new(
                    fragment.x + x - rules.width / 2.0,
                    fragment.y + y,
                    rules.width,
                    height.max(0.0),
                ),
                radii: CornerRadii::default(),
                widths: [0.0, 0.0, 0.0, rules.width],
                styles: ["none", "none", "none", rule_style.as_str()],
                colors: [color; 4],
            },
            false,
        );
    }
    builder.pop_scroll_ancestors(scroll_depth);
}

/// The two edges of a band `width` wide centered on `center`, in device
/// pixels. CSS 2.2 §17.6.2 centers collapsed borders on the grid lines and
/// requires "a consistent rule for rounding off in the case of an odd
/// number of discrete units": the band's start rounds to the nearest device
/// pixel and it keeps its width, so abutting bands neither gap nor overlap.
fn snap_band(center: f32, width: f32, ratio: f32) -> (f32, f32) {
    let device = (width * ratio).round();
    let start = (center * ratio - device / 2.0).round();
    (start / ratio, (start + device) / ratio)
}

/// CSS 2.2 §17.6.2: paint each of a collapsed table's resolved grid edges
/// once, centered on its grid line, with the width, style and color of the
/// border that won it (§17.6.2.1). Where edges meet, the one that wins
/// there by the same rules covers the junction and the others stop at its
/// band; collinear edges of one appearance join into one run so dashes and
/// dots continue across cells. CSS Tables 3 #border-style-overrides: inset
/// draws as ridge and outset as groove.
fn paint_collapsed_borders(
    fragment: &Frag,
    collapsed: &super::table::CollapsedRef,
    builder: &mut Builder<'_>,
) {
    let table = collapsed.paint.borders.table;
    if matches!(
        PaintStyle::Element(table)
            .value(builder.dom, "visibility")
            .as_deref(),
        Some("hidden" | "collapse")
    ) {
        return;
    }
    let scroll_depth = builder.push_scroll_ancestors(table);
    let clip = builder.ancestor_clip(table, fragment.clip);
    let clipped = clip.is_some_and(|clip| builder.push_hard_clip(clip));
    let marquee = builder.marquee_scope(table, false);
    if let Some(scope) = marquee.clone() {
        builder.push_marquee_scope(scope);
    }
    emit_collapsed_borders(fragment, collapsed, builder);
    if marquee.is_some() {
        builder.pop_marquee_scope();
    }
    if clipped {
        builder.pop_hard_clip();
    }
    builder.pop_scroll_ancestors(scroll_depth);
}

/// The display commands of `paint_collapsed_borders`, in the caller's
/// paint scope.
fn emit_collapsed_borders(
    fragment: &Frag,
    collapsed: &super::table::CollapsedRef,
    builder: &mut Builder<'_>,
) {
    use super::table::{CollapsedEdge, EdgeStyle};
    let paint = &collapsed.paint;
    let borders = &paint.borders;
    let (nrows, ncols) = (borders.nrows, borders.ncols);
    if paint.xs.len() != ncols + 1 || paint.ys.len() != nrows + 1 {
        return;
    }
    let ratio = builder.dom.device_pixel_ratio();
    let ratio = if ratio.is_finite() && ratio > 0.0 {
        ratio
    } else {
        1.0
    };
    let [origin_x, origin_y] = collapsed.origin;
    let xs: Vec<f32> = paint.xs.iter().map(|x| fragment.x + origin_x + x).collect();
    let ys: Vec<f32> = paint.ys.iter().map(|y| fragment.y + origin_y + y).collect();
    // The grid lines and the steps along them to paint: every edge, or for
    // a positioned cell (clipped to its border box by the caller) the edges
    // around it and those whose junction bands reach into it.
    let (rows, cols) = match collapsed.cell {
        Some([row, col, row_end, col_end]) => (
            row.saturating_sub(1)..(row_end + 1).min(nrows),
            col.saturating_sub(1)..(col_end + 1).min(ncols),
        ),
        None => (0..nrows, 0..ncols),
    };
    let (row_lines, col_lines) = match collapsed.cell {
        Some([row, col, row_end, col_end]) => (row..row_end + 1, col..col_end + 1),
        None => (0..nrows + 1, 0..ncols + 1),
    };
    // Junction (r, c) joins the edges to its left, above, right and below:
    // the arm of the edge that wins there (if any), and the widths of the
    // widest horizontal and vertical edges meeting at it.
    const LEFT_ARM: u8 = 0;
    const UP_ARM: u8 = 1;
    const RIGHT_ARM: u8 = 2;
    const DOWN_ARM: u8 = 3;
    let width = |edge: Option<&CollapsedEdge>| edge.map_or(0.0, |edge| edge.width);
    let junction = |r: usize, c: usize| {
        let arms = [
            c.checked_sub(1).and_then(|c| borders.horizontal(r, c)),
            r.checked_sub(1).and_then(|r| borders.vertical(r, c)),
            (c < ncols).then(|| borders.horizontal(r, c)).flatten(),
            (r < nrows).then(|| borders.vertical(r, c)).flatten(),
        ];
        let mut winner: Option<(u8, &CollapsedEdge)> = None;
        for (arm, edge) in arms.into_iter().enumerate() {
            if let Some(edge) = edge
                && winner.is_none_or(|(_, best)| edge.beats(best))
            {
                winner = Some((arm as u8, edge));
            }
        }
        (
            winner.map(|(arm, _)| arm),
            width(arms[LEFT_ARM as usize]).max(width(arms[RIGHT_ARM as usize])),
            width(arms[UP_ARM as usize]).max(width(arms[DOWN_ARM as usize])),
        )
    };
    let mut colors = HashMap::<(NodeId, u8), PaintColor>::new();
    let mut color_of = |edge: &CollapsedEdge| {
        *colors.entry((edge.source, edge.side)).or_insert_with(|| {
            let style = PaintStyle::Element(edge.source);
            let side = edge.side as usize & 3;
            border_color(builder.dom, style, side)
                .unwrap_or_else(|| text_color_for_style(builder.dom, style))
        })
    };
    // (horizontal, line center, start, end, style, width, color)
    type Run = (bool, f32, f32, f32, EdgeStyle, f32, PaintColor);
    let mut runs: Vec<Run> = Vec::new();
    for horizontal in [true, false] {
        let (lines, steps) = if horizontal {
            (row_lines.clone(), cols.clone())
        } else {
            (col_lines.clone(), rows.clone())
        };
        for line in lines {
            let mut open: Option<Run> = None;
            for step in steps.clone() {
                let (edge, before, after, center, from, to) = if horizontal {
                    (
                        borders.horizontal(line, step),
                        junction(line, step),
                        junction(line, step + 1),
                        ys[line],
                        xs[step],
                        xs[step + 1],
                    )
                } else {
                    (
                        borders.vertical(step, line),
                        junction(step, line),
                        junction(step + 1, line),
                        xs[line],
                        ys[step],
                        ys[step + 1],
                    )
                };
                let Some(edge) = edge else {
                    runs.extend(open.take());
                    continue;
                };
                // This edge's arm seen from the junctions at its two ends,
                // and the extent the crossing edges' bands cover there.
                let (from_arm, to_arm, cross_before, cross_after) = if horizontal {
                    (RIGHT_ARM, LEFT_ARM, before.2, after.2)
                } else {
                    (DOWN_ARM, UP_ARM, before.1, after.1)
                };
                let band_before = snap_band(from, cross_before, ratio);
                let band_after = snap_band(to, cross_after, ratio);
                let start = if before.0 == Some(from_arm) {
                    band_before.0
                } else {
                    band_before.1
                };
                let end = if after.0 == Some(to_arm) {
                    band_after.1
                } else {
                    band_after.0
                };
                let color = color_of(edge);
                let through = before.0 == Some(from_arm) || before.0 == Some(to_arm);
                match &mut open {
                    Some(run)
                        if through
                            && run.4 == edge.style
                            && run.5 == edge.width
                            && run.6 == color =>
                    {
                        run.3 = end;
                    }
                    _ => {
                        runs.extend(open.take());
                        open = Some((
                            horizontal, center, start, end, edge.style, edge.width, color,
                        ));
                    }
                }
            }
            runs.extend(open);
        }
    }
    for (horizontal, center, start, end, style, width, color) in runs {
        if end <= start {
            continue;
        }
        let (near, far) = snap_band(center, width, ratio);
        let rect = if horizontal {
            CssRect::new(start, near, end - start, far - near)
        } else {
            CssRect::new(near, start, far - near, end - start)
        };
        if style == EdgeStyle::Solid {
            builder.commands.push(DisplayCommand::Fill {
                shape: PaintShape::Rect(rect),
                brush: PaintBrush::Solid(color),
            });
            continue;
        }
        // A horizontal run paints as a box's top side and a vertical one as
        // its left side, so the 3D styles keep their top-left relief.
        let side = if horizontal { 0 } else { 3 };
        let mut widths = [0.0; 4];
        widths[side] = far - near;
        let mut styles = ["none"; 4];
        styles[side] = style.keyword();
        paint_border_edges(
            builder,
            BorderEdges {
                rect,
                radii: CornerRadii::default(),
                widths,
                styles,
                colors: [color; 4],
            },
            true,
        );
    }
}

fn matching_border_widths([top, right, bottom, left]: [f32; 4]) -> bool {
    (top - right).abs() < 0.01 && (top - bottom).abs() < 0.01 && (top - left).abs() < 0.01
}

/// Paint the band of each of a box's border edges, or of its outline.
fn paint_border_edges(builder: &mut Builder<'_>, edges: BorderEdges<'_>, collapse: bool) {
    let BorderEdges {
        rect,
        radii,
        widths,
        styles,
        colors,
    } = edges;
    let [top, right, bottom, left] = widths;
    let owners = corner_owners(widths, &styles);
    let splits = corner_splits(rect, radii, widths, &owners);
    // The bands of ring that solid, double and 3D sides fill, each as the
    // fractions of the border width it spans and its color. #line-style
    // permits UA-chosen band thickness and shading, but double must have a
    // gap and the 3D styles must preserve their opposite relief.
    let fills: [Option<Vec<(f32, f32, PaintColor)>>; 4] = std::array::from_fn(|side| {
        let color = colors[side];
        if widths[side] <= 0. {
            return None;
        }
        let mut kind = styles[side];
        if collapse {
            kind = match kind {
                "inset" => "ridge",
                "outset" => "groove",
                other => other,
            };
        }
        let raised = side == 0 || side == 3;
        let light = match kind {
            "ridge" | "outset" => raised,
            _ => !raised,
        };
        Some(match kind {
            "solid" => vec![(0., 1., color)],
            "double" => vec![(0., 1. / 3., color), (2. / 3., 1., color)],
            "groove" | "ridge" => vec![
                (0., 0.5, border_shade(color, light)),
                (0.5, 1., border_shade(color, !light)),
            ],
            "inset" | "outset" => vec![(0., 1., border_shade(color, light))],
            _ => return None,
        })
    });
    // Adjoining sides that fill alike are filled together: clipping each
    // to its own part of the shared corner would antialias both clips on
    // the same line and let the background show through between them, a
    // seam Gecko and Blink do not draw.
    let breaks = (0..4)
        .filter(|&side| fills[side].is_some() && fills[side] != fills[(side + 3) % 4])
        .collect::<Vec<_>>();
    if breaks.is_empty()
        && let Some(bands) = &fills[0]
    {
        for &(start, end, color) in bands {
            builder.commands.push(DisplayCommand::Fill {
                shape: border_ring(rect, radii, widths, start, end),
                brush: PaintBrush::Solid(color),
            });
        }
    }
    for &first in &breaks {
        let Some(bands) = &fills[first] else {
            continue;
        };
        let count = (1..4)
            .take_while(|offset| fills[(first + offset) % 4] == fills[first])
            .count()
            + 1;
        builder
            .commands
            .push(DisplayCommand::PushClip(sides_clip(first, count, &splits)));
        for &(start, end, color) in bands {
            builder.commands.push(DisplayCommand::Fill {
                shape: border_ring(rect, radii, widths, start, end),
                brush: PaintBrush::Solid(color),
            });
        }
        builder.commands.push(DisplayCommand::PopClip);
    }
    let uniform = matching_border_widths(widths)
        && styles.iter().all(|s| s == &styles[0])
        && colors.iter().all(|c| *c == colors[0]);
    if uniform && top > 0.0 && styles[0] == "dashed" {
        // CSS Backgrounds 3 #corner-shaping: the outer edge follows the
        // border radii and the padding edge those radii less the border
        // width, so a uniform dashed border is dashed along the ring's
        // center line.
        let inset = top / 2.0;
        let center = CssRect::new(
            rect.x + inset,
            rect.y + inset,
            (rect.width - top).max(0.0),
            (rect.height - top).max(0.0),
        );
        // A rounded corner whose radius is at most half the width leaves
        // the center line's corner square, and its mitered stroke would
        // cover the rounded outer corner, so keep the stroke within the
        // border area's ring. Larger radii already put the stroke's edges
        // on the curves, and a second antialiased edge would thin them.
        let clipped = radii
            .corners
            .iter()
            .any(|&(x, y)| x > 0. && y > 0. && x.min(y) <= inset);
        if clipped {
            builder.commands.push(DisplayCommand::PushClip(border_ring(
                rect, radii, widths, 0., 1.,
            )));
        }
        builder.commands.push(DisplayCommand::Stroke {
            shape: rounded_shape(center, inset_radii(radii, rect, center)),
            brush: PaintBrush::Solid(colors[0]),
            style: stroke_for_border(top, styles[0]),
        });
        if clipped {
            builder.commands.push(DisplayCommand::PopClip);
        }
        return;
    }
    let sides = [
        (
            top,
            CssPoint::new(rect.x, rect.y + top / 2.0),
            CssPoint::new(rect.x + rect.width, rect.y + top / 2.0),
        ),
        (
            right,
            CssPoint::new(rect.x + rect.width - right / 2.0, rect.y),
            CssPoint::new(rect.x + rect.width - right / 2.0, rect.y + rect.height),
        ),
        (
            bottom,
            CssPoint::new(rect.x, rect.y + rect.height - bottom / 2.0),
            CssPoint::new(rect.x + rect.width, rect.y + rect.height - bottom / 2.0),
        ),
        (
            left,
            CssPoint::new(rect.x + left / 2.0, rect.y),
            CssPoint::new(rect.x + left / 2.0, rect.y + rect.height),
        ),
    ];
    for (index, (width, start, end)) in sides.into_iter().enumerate() {
        if width <= 0.0 || styles[index] != "dashed" {
            continue;
        }
        // CSS Backgrounds 3 #corner-transitions: adjoining sides meet
        // between the outer and inner corners, including transparent sides
        // and a zero-sized padding box (the usual CSS triangle).
        builder
            .commands
            .push(DisplayCommand::PushClip(sides_clip(index, 1, &splits)));
        if radii.corners.iter().all(|&(x, y)| x <= 0. || y <= 0.) {
            builder.commands.push(DisplayCommand::Stroke {
                shape: PaintShape::Path(vec![PathElement::MoveTo(start), PathElement::LineTo(end)]),
                brush: PaintBrush::Solid(colors[index]),
                style: stroke_for_border(width, styles[index]),
            });
        } else {
            // #corner-shaping: every style follows the curve, so dash the
            // ring's center line, kept within the ring where the adjoining
            // side is thinner.
            let half = widths.map(|width| width / 2.);
            let middle = CssRect::new(
                rect.x + half[3],
                rect.y + half[0],
                (rect.width - half[1] - half[3]).max(0.),
                (rect.height - half[0] - half[2]).max(0.),
            );
            builder.commands.push(DisplayCommand::PushClip(border_ring(
                rect, radii, widths, 0., 1.,
            )));
            builder.commands.push(DisplayCommand::Stroke {
                shape: PaintShape::Path(rounded_contour(
                    middle,
                    inset_radii(radii, rect, middle),
                    false,
                )),
                brush: PaintBrush::Solid(colors[index]),
                style: stroke_for_border(width, styles[index]),
            });
            builder.commands.push(DisplayCommand::PopClip);
        }
        builder.commands.push(DisplayCommand::PopClip);
    }
    paint_dotted_sides(builder, edges);
}

/// Paint one inline box fragment's outer or inner shadows.
/// CSS Backgrounds 3 #box-decoration-break `slice`: shadows belong to the
/// unbroken box, so a fragment casts none from the edges where it is cut.
fn paint_sliced_box_shadows(
    builder: &mut Builder<'_>,
    style: PaintStyle,
    rect: CssRect,
    radii: CornerRadii,
    border: [f32; 4],
    (starts, ends): (bool, bool),
    inset: bool,
) {
    if starts && ends {
        paint_box_shadows(builder, style, rect, radii, border, inset);
        return;
    }
    const REACH: f32 = 1.0e5;
    let left = if starts { rect.x } else { rect.x - REACH };
    let right = rect.x + rect.width + if ends { 0.0 } else { REACH };
    let unbroken = CssRect::new(left, rect.y, right - left, rect.height);
    let clip_left = if starts { left - REACH } else { rect.x };
    let clip_right = if ends {
        right + REACH
    } else {
        rect.x + rect.width
    };
    let pushed = builder.push_hard_clip(CssRect::new(
        clip_left,
        rect.y - REACH,
        clip_right - clip_left,
        rect.height + 2.0 * REACH,
    ));
    paint_box_shadows(builder, style, unbroken, radii, border, inset);
    if pushed {
        builder.pop_hard_clip();
    }
}

/// CSS Backgrounds 3 #shadow-layers: outer box-shadows are drawn immediately
/// below the element's background and inner shadows immediately above it,
/// below the borders, so callers paint each kind at its own step. Per
/// #shadow-shape an outer shadow is cast by the border box (`rect`) and an
/// inner shadow inside the padding box, whose corners follow the inner
/// border edge. The first shadow is on top, so emit the list back to front.
fn paint_box_shadows(
    builder: &mut Builder<'_>,
    style: PaintStyle,
    rect: CssRect,
    radii: CornerRadii,
    border: [f32; 4],
    inset: bool,
) {
    let Some(value) = style.value(builder.dom, "box-shadow") else {
        return;
    };
    let lengths = LengthBasis::of(builder.dom, style.node(), builder.viewport());
    let border_shape = rounded_shape(rect, radii);
    let shape = if inset {
        let [top, right, bottom, left] = border;
        let padding = CssRect::new(
            rect.x + left,
            rect.y + top,
            (rect.width - left - right).max(0.0),
            (rect.height - top - bottom).max(0.0),
        );
        background_clip_shape(padding, &border_shape, rect)
    } else {
        border_shape
    };
    for shadow in split_top_level(&value, ',').into_iter().rev() {
        if shadow.trim().eq_ignore_ascii_case("none") {
            continue;
        }
        let tokens = split_ws(shadow);
        if tokens.iter().any(|t| t.eq_ignore_ascii_case("inset")) != inset {
            continue;
        }
        // CSS Backgrounds 3 #shadow-color: an absent color is currentColor.
        let color = tokens
            .iter()
            .find_map(|token| resolve_color_for_style(builder.dom, style, token))
            .unwrap_or_else(|| text_color_for_style(builder.dom, style));
        let lengths: Vec<f32> = tokens
            .iter()
            .filter_map(|token| lengths.resolve(token, 0.0))
            .collect();
        if lengths.len() < 2 {
            continue;
        }
        builder.commands.push(DisplayCommand::Shadow {
            shape: shape.clone(),
            color,
            offset: CssPoint::new(lengths[0], lengths[1]),
            blur_radius: lengths.get(2).copied().unwrap_or(0.0).max(0.0),
            spread: lengths.get(3).copied().unwrap_or(0.0),
            inset,
        });
    }
}

/// CSS Text Decoration 4 §4: parse each comma-separated shadow independently;
/// its first two lengths are offsets, followed by optional non-negative blur
/// and spread distances. The first authored layer is frontmost, so retain
/// author order and let the renderer paint the vector back-to-front.
fn text_shadows(dom: &Dom, node: NodeId, current_color: PaintColor) -> Vec<TextShadowPaint> {
    if node == NO_NODE {
        return Vec::new();
    }
    text_shadows_for_style(
        dom,
        PaintStyle::Element(node),
        Units::used(dom, node),
        current_color,
    )
}

/// `text_shadows` of an element or pseudo-element `style`, whose font-relative
/// lengths resolve against `units`.
fn text_shadows_for_style(
    dom: &Dom,
    style: PaintStyle,
    units: Units,
    current_color: PaintColor,
) -> Vec<TextShadowPaint> {
    let Some(value) = style.value(dom, "text-shadow") else {
        return Vec::new();
    };
    if value.trim().eq_ignore_ascii_case("none") {
        return Vec::new();
    }
    // Resource-bound hostile declarations while keeping substantially more
    // layers than ordinary outline recipes (Burgeritchi uses 26).
    split_top_level(&value, ',')
        .into_iter()
        .take(128)
        .filter_map(|shadow| {
            let tokens = split_ws(shadow);
            let inset = tokens
                .iter()
                .any(|token| token.eq_ignore_ascii_case("inset"));
            let color = tokens
                .iter()
                .find_map(|token| resolve_color_for_style(dom, style, token))
                .unwrap_or(current_color);
            let lengths = tokens
                .iter()
                .filter_map(|token| super::css_length_px(token, units))
                .collect::<Vec<_>>();
            if lengths.len() < 2 || lengths.len() > 4 {
                return None;
            }
            let blur_radius = lengths.get(2).copied().unwrap_or(0.0);
            let spread = lengths.get(3).copied().unwrap_or(0.0);
            if blur_radius < 0.0 || spread < 0.0 {
                return None;
            }
            Some(TextShadowPaint {
                color,
                offset: CssPoint::new(lengths[0], lengths[1]),
                blur_radius,
                spread,
                inset,
            })
        })
        .collect()
}

/// The paint of a text control's `::placeholder` text besides its color and
/// font. CSS Pseudo 4 #placeholder-pseudo applies the ::first-line
/// properties (#first-line-styling): `opacity` (a group opacity over the
/// text, its shadows and background), the background properties (TRust
/// paints `background-color` behind each line across the content box, but
/// no background images), text shadows and the text decoration properties,
/// besides `visibility`.
struct PlaceholderPaint {
    opacity: f32,
    hidden: bool,
    background: Option<PaintColor>,
    shadows: Vec<TextShadowPaint>,
    /// A decoration the pseudo-element declares itself, rather than one
    /// propagated from the control (CSS Text Decoration 3 #line-decoration).
    decoration: Option<OwnDecoration>,
}

#[derive(Clone, Copy)]
struct OwnDecoration {
    underline: bool,
    strikethrough: bool,
    color: PaintColor,
    style: DecorationStyle,
}

impl PlaceholderPaint {
    fn of(dom: &Dom, style: PaintStyle, current_color: PaintColor) -> Self {
        let node = style.node();
        let value = |property: &str| style.value(dom, property);
        let opacity = value("opacity")
            .as_deref()
            .and_then(parse_opacity)
            .unwrap_or(1.0);
        let hidden = opacity <= 0.0
            || matches!(
                value("visibility").as_deref().map(str::trim),
                Some("hidden" | "collapse")
            );
        let background = value("background-color")
            .as_deref()
            .and_then(|color| resolve_color_for_style(dom, style, color))
            .filter(|color| !color.is_transparent());
        let mut units = Units::used(dom, node);
        if let PaintStyle::Pseudo(_, which) = style
            && dom.pseudo_declares(node, which, "font-size")
            && let Some(size) = value("font-size").as_deref().and_then(|size| {
                crate::dom::font_size_px_at(size, units.fs, dom.root_font_px(), dom.viewport_px())
            })
        {
            units.fs = size;
            units.ch = size * 0.5;
        }
        let shadows = text_shadows_for_style(dom, style, units, current_color);
        let lines = value("text-decoration-line").unwrap_or_default();
        let underline = lines.split_whitespace().any(|line| line == "underline");
        let strikethrough = lines.split_whitespace().any(|line| line == "line-through");
        let decoration = (underline || strikethrough).then(|| OwnDecoration {
            underline,
            strikethrough,
            color: value("text-decoration-color")
                .as_deref()
                .and_then(|color| resolve_color_for_style(dom, style, color))
                .unwrap_or(current_color),
            style: match value("text-decoration-style").as_deref().map(str::trim) {
                Some("double") => DecorationStyle::Double,
                Some("dotted") => DecorationStyle::Dotted,
                Some("dashed") => DecorationStyle::Dashed,
                Some("wavy") => DecorationStyle::Wavy,
                _ => DecorationStyle::Solid,
            },
        });
        Self {
            opacity,
            hidden,
            background,
            shadows,
            decoration,
        }
    }
}

/// The fill colors graphical paint gives a text control's own text and its
/// `::placeholder` text (`-webkit-text-fill-color`, else `color`), and the
/// placeholder's group opacity, for editing overlays that repaint them.
pub(crate) fn control_text_paint(dom: &Dom, node: NodeId) -> (PaintColor, PaintColor, f32) {
    let fill = |style: PaintStyle| {
        let current = text_color_for_style(dom, style);
        style
            .value(dom, "-webkit-text-fill-color")
            .as_deref()
            .and_then(|value| resolve_color_for_style(dom, style, value))
            .unwrap_or(current)
    };
    let placeholder = PaintStyle::Pseudo(node, PseudoEl::Placeholder);
    let opacity = placeholder
        .value(dom, "opacity")
        .as_deref()
        .and_then(parse_opacity)
        .unwrap_or(1.0);
    (fill(PaintStyle::Element(node)), fill(placeholder), opacity)
}

pub(super) fn control_indent(dom: &Dom, style_node: NodeId, piece: &Piece, vp: Vp) -> f32 {
    control_indent_for_width(dom, style_node, piece.paint_width, vp)
}

pub(super) fn control_indent_for_width(dom: &Dom, style_node: NodeId, width: f32, vp: Vp) -> f32 {
    // CSS Text 3 #text-indent-property: the control's
    // inner line inherits indentation, including
    // negative lengths. Move its text, never its
    // content clip or hit target.
    dom.computed_value_resolved(style_node, "text-indent")
        .and_then(|v| Len::parse(&v, Units::used(dom, style_node), vp))
        .and_then(|v| v.resolve(Some(width)))
        .unwrap_or(0.0)
}

pub(super) fn control_text_inset(
    dom: &Dom,
    style_node: NodeId,
    piece: &Piece,
    advance: f32,
    placeholder: bool,
    vp: Vp,
) -> f32 {
    let indent = control_indent(dom, style_node, piece, vp);
    let reverse = advance + indent > piece.paint_width
        && super::overflow::input_axis(dom, style_node)
            .is_some_and(|axis| super::overflow::scroll_reverse(dom, style_node)[axis]);
    let align = if placeholder {
        super::style::placeholder_align(dom, style_node)
    } else {
        super::style::block_align(dom, style_node)
    };
    line_inset(piece.paint_width, advance, indent, reverse, align)
}

pub(super) fn line_inset(
    width: f32,
    advance: f32,
    indent: f32,
    reverse: bool,
    align: super::style::Align2,
) -> f32 {
    if advance + indent > width && reverse {
        // A reversed scroll area starts at the right or bottom edge.
        return width - advance - indent;
    }
    let spare = (width - indent - advance).max(0.0);
    indent
        + match align {
            super::style::Align2::Center => spare / 2.0,
            super::style::Align2::Right => spare,
            _ => 0.0,
        }
}

/// The hit region of one painted run of an inline piece's text.
fn push_label_hit_region(
    builder: &mut Builder<'_>,
    marquee_owner: NodeId,
    piece: &super::inline::Piece,
    piece_rect: Option<CssRect>,
    clip: Option<CssRect>,
    origin: CssPoint,
    shaped: &crate::text::ShapedText,
) {
    // CSS Display 4 #box-generation and CSS Shadow 1 #slots:
    // display:contents removes the principal box, but the text it
    // contributes still targets its DOM parent. The flattened box
    // owner can instead be the enclosing host or block.
    let node = piece
        .sources
        .first()
        .and_then(|source| {
            if source.node == NO_NODE || !builder.dom.is_valid(source.node) {
                return None;
            }
            let parent = builder.dom.node(source.node).parent?;
            builder.dom.tag_name(parent).is_some().then_some(parent)
        })
        .unwrap_or(piece.item.node);
    let style_node = piece.item.style_node;
    let mut rect = CssRect::new(origin.x, origin.y, shaped.advance, shaped.line_height);
    // CSS Overflow 3 #overflow-control: a control's text is clipped to its
    // content box (a textarea's to its scrollport), so text drawn nowhere
    // must not take the clicks of the content beside or below the control.
    let clipped_away = piece_rect.is_some() && {
        rect = intersect_css_rects(clip, rect).unwrap_or(rect);
        rect.width <= 0.0 || rect.height <= 0.0
    };
    if !clipped_away && (style_node == NO_NODE || builder.dom.point_hit_testable(style_node)) {
        builder.note_media_hit(node);
        builder.push_marquee_content(
            marquee_owner,
            DisplayCommand::HitRegion(HitRegion {
                geometry: None,
                rect,
                node,
                scroll_target: builder.hit_scroll_target(node),
                actor: interaction_actor(builder.dom, node),
                link: piece.item.link.clone(),
                cursor: cursor_value(builder.dom, style_node),
            }),
        );
    }
}

/// A border or outline stroke along the center of its band. Corners join
/// mitered, so that square corners stay square (CSS Backgrounds 3
/// #corner-shaping).
fn stroke_for_border(width: f32, style: &str) -> StrokeStyle {
    let mut stroke = StrokeStyle::solid(width);
    stroke.join = LineJoin::Miter;
    if style == "dashed" {
        stroke.dash = vec![width * 3.0, width * 2.0];
    }
    stroke
}

/// Which adjoining side paints a corner's transition region (CSS
/// Backgrounds 3 #corner-transitions). Corner `c` joins the incoming side
/// `(c + 3) % 4` to the outgoing side `c`, in top/right/bottom/left order.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum CornerOwner {
    /// The sides meet on the line from the outer to the inner corner.
    Split,
    Incoming,
    Outgoing,
}

fn visible_border(width: f32, style: &str) -> bool {
    width > 0. && !matches!(style, "none" | "hidden")
}

/// Like Gecko, a `dotted` side never paints part of a dot in a corner it
/// shares with another style: that side takes the whole corner, and the
/// thicker of two dotted sides draws their corner.
fn corner_owners<S: AsRef<str>>(widths: [f32; 4], styles: &[S; 4]) -> [CornerOwner; 4] {
    std::array::from_fn(|corner| {
        let (incoming, outgoing) = ((corner + 3) % 4, corner);
        let visible = |side: usize| visible_border(widths[side], styles[side].as_ref());
        let dotted = |side: usize| visible(side) && styles[side].as_ref() == "dotted";
        match (dotted(incoming), dotted(outgoing)) {
            (true, true) if (widths[incoming] - widths[outgoing]).abs() < 0.01 => {
                CornerOwner::Split
            }
            (true, true) if widths[incoming] > widths[outgoing] => CornerOwner::Incoming,
            (true, true) => CornerOwner::Outgoing,
            (true, false) if visible(outgoing) => CornerOwner::Outgoing,
            (false, true) if visible(incoming) => CornerOwner::Incoming,
            _ => CornerOwner::Split,
        }
    })
}

/// The boundary between the two sides at each corner of `rect`, from its
/// outer corner inward (CSS Backgrounds 3 #corner-transitions).
///
/// At a square corner the sides meet on the line to the inner corner. At a
/// rounded corner, as in Gecko, that line continues to the nearer of the
/// padding box's midlines, so that it crosses the whole curve: the crossing
/// stays within the corner's transition region and moves monotonically with
/// the ratio of the border widths, and a zero-width side leaves the whole
/// region to the other. A side that owns the corner instead takes the whole
/// region, bounded by the other side's edge.
fn corner_splits(
    rect: CssRect,
    radii: CornerRadii,
    widths: [f32; 4],
    owners: &[CornerOwner; 4],
) -> [Vec<CssPoint>; 4] {
    let [top, right, bottom, left] = widths;
    let inner = CssRect::new(
        rect.x + left,
        rect.y + top,
        (rect.width - left - right).max(0.),
        (rect.height - top - bottom).max(0.),
    );
    let middle = CssPoint::new(inner.x + inner.width / 2., inner.y + inner.height / 2.);
    let (x0, y0, x1, y1) = (rect.x, rect.y, rect.x + rect.width, rect.y + rect.height);
    // Outer corner, inner corner, and the side widths across x and y.
    let corners = [
        (
            CssPoint::new(x0, y0),
            CssPoint::new(inner.x, inner.y),
            left,
            top,
        ),
        (
            CssPoint::new(x1, y0),
            CssPoint::new(inner.x + inner.width, inner.y),
            right,
            top,
        ),
        (
            CssPoint::new(x1, y1),
            CssPoint::new(inner.x + inner.width, inner.y + inner.height),
            right,
            bottom,
        ),
        (
            CssPoint::new(x0, y1),
            CssPoint::new(inner.x, inner.y + inner.height),
            left,
            bottom,
        ),
    ];
    std::array::from_fn(|corner| {
        let (outer, square, width_x, width_y) = corners[corner];
        let (rx, ry) = radii.corners[corner];
        let rounded = rx > 0. && ry > 0.;
        let (sx, sy) = [(1., 1.), (-1., 1.), (-1., -1.), (1., -1.)][corner];
        // The far corner of the transition region: the inner curve's center.
        let region = if rounded {
            CssPoint::new(
                outer.x + sx * rx.max(width_x),
                outer.y + sy * ry.max(width_y),
            )
        } else {
            square
        };
        let even = corner.is_multiple_of(2);
        // Corners 0 and 2 have a vertical incoming and a horizontal outgoing
        // side; corners 1 and 3 the reverse.
        let along_vertical = CssPoint::new(outer.x, region.y);
        let along_horizontal = CssPoint::new(region.x, outer.y);
        match owners[corner] {
            CornerOwner::Split if rounded => vec![outer, toward_middle(outer, square, middle)],
            CornerOwner::Split => vec![outer, square],
            CornerOwner::Outgoing if even => vec![outer, along_vertical, region],
            CornerOwner::Outgoing => vec![outer, along_horizontal, region],
            CornerOwner::Incoming if even => vec![outer, along_horizontal, region],
            CornerOwner::Incoming => vec![outer, along_vertical, region],
        }
    })
}

/// Continue the line from `outer` through `inner` until it reaches the
/// nearer of the vertical and horizontal lines through `middle`.
fn toward_middle(outer: CssPoint, inner: CssPoint, middle: CssPoint) -> CssPoint {
    let (dx, dy) = (inner.x - outer.x, inner.y - outer.y);
    match (dx == 0., dy == 0.) {
        (true, true) => middle,
        (true, false) => CssPoint::new(inner.x, middle.y),
        (false, true) => CssPoint::new(middle.x, inner.y),
        (false, false) => {
            let scale = ((middle.x - outer.x) / dx).min((middle.y - outer.y) / dy);
            CssPoint::new(outer.x + dx * scale, outer.y + dy * scale)
        }
    }
}

/// The part of the border area that `count` consecutive sides from `first`
/// paint: their edges plus their share of the corners at either end, as
/// divided by `splits`.
fn sides_clip(first: usize, count: usize, splits: &[Vec<CssPoint>; 4]) -> PaintShape {
    let corner = |offset: usize| &splits[(first + offset) % 4];
    // Along the outer edge, through the corners between the sides…
    let mut points = (0..count)
        .map(|offset| corner(offset)[0])
        .collect::<Vec<_>>();
    // …in at the last corner and back along the inner edge…
    points.extend(corner(count).iter().copied());
    for offset in (1..count).rev() {
        points.extend(corner(offset).last().copied());
    }
    // …and out at the first corner.
    points.extend(corner(0).iter().rev().take(corner(0).len() - 1));
    PaintShape::Polygon {
        points,
        evenodd: false,
    }
}

/// A box's border edges in top/right/bottom/left order.
#[derive(Clone, Copy)]
struct BorderEdges<'a> {
    /// The border box.
    rect: CssRect,
    /// Outer border radii.
    radii: CornerRadii,
    widths: [f32; 4],
    styles: [&'a str; 4],
    colors: [PaintColor; 4],
}

/// How a dotted side's run of dots ends at one corner.
#[derive(Clone, Copy)]
enum DotEnd {
    /// The corner is shared with an equally thick dotted side: both runs end
    /// with a dot on the middle of the corner's center curve.
    Shared,
    /// The side takes the whole corner, from a thinner dotted side or from a
    /// side with no border, and its radii are at least the side's width: the
    /// run follows the middle of the corner's band around its curve to the
    /// other side, ending with a dot there.
    Curve,
    /// The run ends `inset` along the side from the outer corner, with a dot
    /// there when `filled` and otherwise one gap from it.
    Edge { inset: f32, filled: bool },
}

/// CSS Backgrounds 3 #border-style: `dotted` is "a series of round dots".
/// The spacing is the UA's, and spacing "that makes the corners symmetrical"
/// is encouraged, so like Gecko each side divides its run into an even
/// number of dot-sized steps that alternate dot and gap, and two equally
/// thick dotted sides meet on one dot centered on their corner's curve. Dots
/// at most two device pixels across are squares on the pixel grid, as in
/// Gecko and Blink, since so small a circle only rasterizes as a blur.
///
/// #corner-shaping: every style follows the curve of the border, whose
/// thickness around a rounded corner is interpolated from the adjoining
/// sides. A dotted side that takes a whole rounded corner carries its dots
/// around it, each as thick as the band where it lies, so they taper to
/// the other side's width, or away where that side has no border.
fn paint_dotted_sides(builder: &mut Builder<'_>, edges: BorderEdges<'_>) {
    let BorderEdges {
        rect,
        radii,
        widths,
        styles,
        colors,
    } = edges;
    let dotted =
        |side: usize| visible_border(widths[side], styles[side]) && styles[side] == "dotted";
    if !(0..4).any(dotted) {
        return;
    }
    let owners = corner_owners(widths, &styles);
    let ratio = builder.dom.device_pixel_ratio().max(f32::EPSILON);
    // The thickness of each side's band, none where it has no border.
    let bands: [f32; 4] = std::array::from_fn(|side| {
        if visible_border(widths[side], styles[side]) {
            widths[side]
        } else {
            0.
        }
    });
    // Outer corners and the directions into the box from each.
    let outer = [
        CssPoint::new(rect.x, rect.y),
        CssPoint::new(rect.x + rect.width, rect.y),
        CssPoint::new(rect.x + rect.width, rect.y + rect.height),
        CssPoint::new(rect.x, rect.y + rect.height),
    ];
    let inward = [(1., 1.), (-1., 1.), (-1., -1.), (1., -1.)];
    // A side runs clockwise from corner `side` to corner `side + 1`.
    let direction = [(1., 0.), (0., 1.), (-1., 0.), (0., -1.)];
    for side in (0..4).filter(|&side| dotted(side)) {
        let width = widths[side];
        let horizontal = side.is_multiple_of(2);
        let ends = [side, (side + 1) % 4].map(|corner| {
            let other = if corner == side {
                (side + 3) % 4
            } else {
                corner
            };
            let (rx, ry) = radii.corners[corner];
            let along = if horizontal { rx } else { ry };
            // Whether the side owning the corner has a curve to follow; one
            // under its width is little more than a square corner.
            let curved = |owner: usize| rx.min(ry) >= widths[owner];
            let ours = match owners[corner] {
                CornerOwner::Split => true,
                CornerOwner::Incoming => corner != side,
                CornerOwner::Outgoing => corner == side,
            };
            if owners[corner] == CornerOwner::Split && dotted(other) {
                DotEnd::Shared
            } else if ours && curved(side) {
                DotEnd::Curve
            } else if ours || !visible_border(widths[other], styles[other]) {
                DotEnd::Edge {
                    inset: along.max(width / 2.),
                    filled: true,
                }
            } else {
                // One gap past the other side's part of the corner. A
                // dotted side carrying its dots around the corner ends on
                // that part's edge with a dot of this side's width.
                let gap = if dotted(other) && curved(other) {
                    width
                } else {
                    width / 2.
                };
                DotEnd::Edge {
                    inset: along.max(widths[other]) + gap,
                    filled: false,
                }
            }
        });
        // The centerline of this side from its start anchor to its end,
        // with the thickness of the band at each point.
        let (dx, dy) = direction[side];
        let mut run = Vec::new();
        for (position, corner) in [side, (side + 1) % 4].into_iter().enumerate() {
            let at_start = position == 0;
            let origin = outer[corner];
            let (sx, sy) = inward[corner];
            match ends[position] {
                DotEnd::Shared => {
                    // The quarter ellipse halfway through the border, from
                    // the vertical side (0) to the horizontal side (90°).
                    let (rx, ry) = radii.corners[corner];
                    let (ex, ey) = (rx.max(width / 2.), ry.max(width / 2.));
                    let (ax, ay) = (ex - width / 2., ey - width / 2.);
                    let center = CssPoint::new(origin.x + sx * ex, origin.y + sy * ey);
                    let point = |angle: f32| {
                        CssPoint::new(
                            center.x - sx * ax * angle.cos(),
                            center.y - sy * ay * angle.sin(),
                        )
                    };
                    let steps = if ax > 0. || ay > 0. { 8 } else { 0 };
                    // From the middle of the curve to this side's end of it,
                    // or back.
                    let far = if horizontal { FRAC_PI_2 } else { 0. };
                    let middle = FRAC_PI_2 / 2.;
                    let angles = (0..=steps).map(|step| {
                        let t = if steps == 0 {
                            0.
                        } else {
                            step as f32 / steps as f32
                        };
                        if at_start {
                            middle + (far - middle) * t
                        } else {
                            far + (middle - far) * t
                        }
                    });
                    run.extend(angles.map(|angle| (point(angle), width)));
                }
                DotEnd::Curve => {
                    // The corner's band runs from its vertical side (left or
                    // right) to its horizontal side (top or bottom), between
                    // outer and inner curves centered on the same point.
                    let vertical = if corner == 0 || corner == 3 { 3 } else { 1 };
                    let (wv, wh) = (bands[vertical], bands[if corner < 2 { 0 } else { 2 }]);
                    let (rx, ry) = radii.corners[corner];
                    let center = CssPoint::new(origin.x + sx * rx, origin.y + sy * ry);
                    // Halfway between corresponding points of the two curves,
                    // and the distance between them, from the vertical side
                    // (0) to the horizontal side (90°).
                    let point = |angle: f32| {
                        let (cos, sin) = (angle.cos(), angle.sin());
                        let middle = CssPoint::new(
                            center.x - sx * (rx - wv / 2.) * cos,
                            center.y - sy * (ry - wh / 2.) * sin,
                        );
                        (middle, (wv * cos).hypot(wh * sin))
                    };
                    // From the other side's end of the curve to this side's.
                    let far = if horizontal { 0. } else { FRAC_PI_2 };
                    let near = FRAC_PI_2 - far;
                    let steps = 16;
                    let mut curve = (0..=steps)
                        .map(|step| point(far + (near - far) * step as f32 / steps as f32))
                        .collect::<Vec<_>>();
                    if !at_start {
                        curve.reverse();
                    }
                    run.extend(curve);
                }
                DotEnd::Edge { inset, .. } => {
                    let offset = if at_start { inset } else { -inset };
                    let (across_x, across_y) = if horizontal {
                        (0., sy * width / 2.)
                    } else {
                        (sx * width / 2., 0.)
                    };
                    run.push((
                        CssPoint::new(
                            origin.x + dx * offset + across_x,
                            origin.y + dy * offset + across_y,
                        ),
                        width,
                    ));
                }
            }
        }
        let filled = ends.map(|end| match end {
            DotEnd::Shared | DotEnd::Curve => true,
            DotEnd::Edge { filled, .. } => filled,
        });
        let thin = width * ratio <= 2.0 + 1e-3;
        let mut centers = dot_centers(&run, width, filled[0], filled[1], thin);
        // A dot on a shared corner belongs to both sides. The side leaving
        // the corner draws it when their colors agree; otherwise each side
        // draws its half, divided along the line from the outer corner.
        let mut halves = Vec::new();
        for (position, corner) in [side, (side + 1) % 4].into_iter().enumerate() {
            if !matches!(ends[position], DotEnd::Shared) {
                continue;
            }
            let anchor = if position == 0 {
                run[0].0
            } else {
                run[run.len() - 1].0
            };
            let index = if position == 0 {
                0
            } else {
                centers.len().saturating_sub(1)
            };
            let Some(&(center, _)) = centers.get(index) else {
                continue;
            };
            if (center.x - anchor.x).abs() > 0.01 || (center.y - anchor.y).abs() > 0.01 {
                continue;
            }
            let other = if position == 0 {
                (side + 3) % 4
            } else {
                (side + 1) % 4
            };
            if colors[other] == colors[side] {
                if position == 1 {
                    centers.remove(index);
                }
                continue;
            }
            centers.remove(index);
            // Away from the corner along this side, and along the corner's
            // diagonal through the dot.
            let origin = outer[corner];
            let (diagonal_x, diagonal_y) = (anchor.x - origin.x, anchor.y - origin.y);
            let distance = diagonal_x.hypot(diagonal_y).max(f32::EPSILON);
            let reach = 4. * (distance + width);
            let sign = if position == 0 { 1. } else { -1. };
            halves.push((
                center,
                PaintShape::Polygon {
                    points: vec![
                        origin,
                        CssPoint::new(origin.x + dx * sign * reach, origin.y + dy * sign * reach),
                        CssPoint::new(
                            origin.x + diagonal_x / distance * reach,
                            origin.y + diagonal_y / distance * reach,
                        ),
                    ],
                    evenodd: false,
                },
            ));
        }
        let mut path = Vec::new();
        // A dot where the band has tapered under half a device pixel would
        // only be a stray speck.
        for (center, size) in centers {
            if size * ratio >= 0.5 {
                push_dot(&mut path, center, size, thin, ratio);
            }
        }
        let brush = PaintBrush::Solid(colors[side]);
        if !path.is_empty() {
            builder.commands.push(DisplayCommand::Fill {
                shape: PaintShape::Path(path),
                brush: brush.clone(),
            });
        }
        for (center, clip) in halves {
            let mut path = Vec::new();
            push_dot(&mut path, center, width, thin, ratio);
            builder.commands.push(DisplayCommand::PushClip(clip));
            builder.commands.push(DisplayCommand::Fill {
                shape: PaintShape::Path(path),
                brush: brush.clone(),
            });
            builder.commands.push(DisplayCommand::PopClip);
        }
    }
}

/// Dot centers along the polyline `run`, which is divided into an even
/// number of steps of about `width` (odd when exactly one end is unfilled)
/// that alternate dot and gap. Thin steps are never shorter than `width`, so
/// that every dot and gap keeps a whole pixel on the grid. Each point of
/// `run` carries the band's thickness there, which sizes the dots near it;
/// where the band tapers, so do the steps, down to half of `width`.
fn dot_centers(
    run: &[(CssPoint, f32)],
    width: f32,
    start_filled: bool,
    end_filled: bool,
    thin: bool,
) -> Vec<(CssPoint, f32)> {
    if run.is_empty() || width <= 0. {
        return Vec::new();
    }
    // Distances along the run, scaled so that a step of `width` covers a
    // step of the band's own thickness.
    let mut lengths = vec![0f32];
    for pair in run.windows(2) {
        let ((from, a), (to, b)) = (pair[0], pair[1]);
        let mut step = (to.x - from.x).hypot(to.y - from.y);
        let size = (a + b) / 2.;
        if size != width {
            step *= width / size.max(width / 2.);
        }
        lengths.push(lengths[lengths.len() - 1] + step);
    }
    let total = lengths[lengths.len() - 1];
    let at = |distance: f32| {
        let index = lengths
            .windows(2)
            .position(|pair| distance <= pair[1])
            .unwrap_or(lengths.len().saturating_sub(2));
        let (Some(&(from, from_size)), Some(&(to, to_size))) = (run.get(index), run.get(index + 1))
        else {
            return run[0];
        };
        let span = lengths[index + 1] - lengths[index];
        let t = if span > 0. {
            ((distance - lengths[index]) / span).clamp(0., 1.)
        } else {
            0.
        };
        (
            CssPoint::new(from.x + (to.x - from.x) * t, from.y + (to.y - from.y) * t),
            from_size + (to_size - from_size) * t,
        )
    };
    if total < width {
        // Too short for two dots: one in the middle, if neither end is a gap.
        return if start_filled && end_filled {
            vec![at(total / 2.)]
        } else {
            Vec::new()
        };
    }
    let steps = total / width;
    let mut steps = if thin { steps.floor() } else { steps.round() }.clamp(1., 65536.) as usize;
    if steps.is_multiple_of(2) != (start_filled == end_filled) {
        steps = if thin && steps > 1 {
            steps - 1
        } else {
            steps + 1
        };
    }
    let step = total / steps as f32;
    (0..=steps)
        .filter(|index| index.is_multiple_of(2) == start_filled)
        .map(|index| at(index as f32 * step))
        .collect()
}

/// One dot of `width` across: a circle, or a square on the device-pixel grid
/// when thin.
fn push_dot(path: &mut Vec<PathElement>, center: CssPoint, width: f32, thin: bool, ratio: f32) {
    let radius = width / 2.;
    let point = CssPoint::new;
    if thin {
        // The device pixels whose centers the dot covers, at least one.
        let snap = |middle: f32| {
            let start = ((middle - radius) * ratio - 0.5).ceil();
            let end = ((middle + radius) * ratio - 0.5).ceil().max(start + 1.);
            (start / ratio, end / ratio)
        };
        let ((x0, x1), (y0, y1)) = (snap(center.x), snap(center.y));
        path.extend([
            PathElement::MoveTo(point(x0, y0)),
            PathElement::LineTo(point(x1, y0)),
            PathElement::LineTo(point(x1, y1)),
            PathElement::LineTo(point(x0, y1)),
            PathElement::Close,
        ]);
        return;
    }
    let k = 0.5522848 * radius;
    let (x, y) = (center.x, center.y);
    path.extend([
        PathElement::MoveTo(point(x + radius, y)),
        PathElement::CurveTo(
            point(x + radius, y + k),
            point(x + k, y + radius),
            point(x, y + radius),
        ),
        PathElement::CurveTo(
            point(x - k, y + radius),
            point(x - radius, y + k),
            point(x - radius, y),
        ),
        PathElement::CurveTo(
            point(x - radius, y - k),
            point(x - k, y - radius),
            point(x, y - radius),
        ),
        PathElement::CurveTo(
            point(x + k, y - radius),
            point(x + radius, y - k),
            point(x + radius, y),
        ),
        PathElement::Close,
    ]);
}

fn rectangular_overflow_clip(dom: &Dom, fragment: &Frag) -> Option<Clip> {
    if dom.is_child_viewport(fragment.node) {
        return None;
    }
    let [x, y] = overflow_axes(dom, fragment.node).map(|value| {
        matches!(
            value,
            super::overflow::Overflow::Hidden | super::overflow::Overflow::Clip
        )
    });
    // CSS Containment 2 #containment-paint: the used overflow of a paint
    // containment box clips a `visible` axis.
    let used = fragment.paint.overflow.map(|axis| {
        matches!(
            axis,
            super::overflow::Overflow::Hidden | super::overflow::Overflow::Clip
        )
    });
    let (x, y) = (x || used[0], y || used[1]);
    if !x && !y {
        return None;
    }
    let clip = super::overflow::clip_edge(dom, fragment, fragment.paint.overflow);
    Some(Clip {
        x0: if x { clip.x } else { f32::NEG_INFINITY },
        x1: if x {
            clip.x + clip.width
        } else {
            f32::INFINITY
        },
        y0: if y { clip.y } else { f32::NEG_INFINITY },
        y1: if y {
            clip.y + clip.height
        } else {
            f32::INFINITY
        },
    })
}

fn rounded_overflow_clip(dom: &Dom, fragment: &Frag) -> Option<PaintShape> {
    use super::overflow::Overflow;
    let style = PaintStyle::Element(fragment.node);
    // CSS Overflow 3 §3.1: visible computes to auto opposite a scrollable
    // axis (the resolved axes). clip/visible, in contrast, explicitly has
    // no rounded clip.
    let axes = overflow_axes(dom, fragment.node);
    let contained = fragment
        .paint
        .overflow
        .iter()
        .all(|axis| *axis == Overflow::Clip);
    if !(axes.iter().all(|axis| axis.scrollable()) || axes == [Overflow::Clip; 2] || contained) {
        return None;
    }
    let border = CssRect::new(fragment.x, fragment.y, fragment.w, fragment.h);
    let radii = border_radii(dom, style, border);
    if !radii.corners.iter().any(|&(x, y)| x > 0. && y > 0.) {
        return None;
    }
    // CSS Overflow 3 #corner-clipping uses the cumulative offset
    // from each border edge, including asymmetric borders and padding.
    let clip = super::overflow::clip_edge(dom, fragment, fragment.paint.overflow);
    let [left, top, right, bottom] = [
        border.x - clip.x,
        border.y - clip.y,
        clip.x + clip.width - border.x - border.width,
        clip.y + clip.height - border.y - border.height,
    ];
    Some(rounded_shape(
        clip,
        expanded_radii(
            radii,
            border,
            [(left, top), (right, top), (right, bottom), (left, bottom)],
        ),
    ))
}

fn border_radii(dom: &Dom, style: PaintStyle, rect: CssRect) -> CornerRadii {
    let mut units = None;
    let (w, h) = dom.viewport_px();
    let names = [
        "border-top-left-radius",
        "border-top-right-radius",
        "border-bottom-right-radius",
        "border-bottom-left-radius",
    ];
    let mut corners = [(0.0, 0.0); 4];
    for (index, name) in names.into_iter().enumerate() {
        let Some(value) = style.value(dom, name) else {
            continue;
        };
        let parts = split_ws(&value);
        let Some(first) = parts.first() else {
            continue;
        };
        let units = *units.get_or_insert_with(|| Units::used(dom, style.node()));
        let radius = |text: &str, basis| Len::parse(text, units, Vp { w, h })?.resolve(Some(basis));
        let x = radius(first, rect.width).unwrap_or(0.0);
        // A single percentage is copied as a value, not as its used horizontal
        // length. The vertical percentage basis is the border-box height.
        let y = radius(parts.get(1).unwrap_or(first), rect.height).unwrap_or(0.0);
        // CSS Values 4 #calc-ieee censors NaN to zero before range clamping.
        let clamp_radius = |radius: f32| {
            if radius.is_nan() {
                0.0
            } else {
                radius.clamp(0.0, f32::MAX)
            }
        };
        corners[index] = (clamp_radius(x), clamp_radius(y));
    }
    // CSS Backgrounds §5.5: proportionally reduce overlapping radii. CSS
    // Values 4 permits calc(infinity * 1px), clamped to our finite f32 limit.
    // Sum and scale in f64: adding two valid large f32 radii can otherwise
    // overflow, produce a zero factor, and turn a round pill into a square.
    let sums = [
        (
            f64::from(corners[0].0) + f64::from(corners[1].0),
            rect.width,
        ),
        (
            f64::from(corners[3].0) + f64::from(corners[2].0),
            rect.width,
        ),
        (
            f64::from(corners[0].1) + f64::from(corners[3].1),
            rect.height,
        ),
        (
            f64::from(corners[1].1) + f64::from(corners[2].1),
            rect.height,
        ),
    ];
    let factor = sums
        .into_iter()
        .filter(|(sum, _)| *sum > 0.0)
        .map(|(sum, side)| f64::from(side) / sum)
        .fold(1.0f64, f64::min)
        .min(1.0);
    for corner in &mut corners {
        corner.0 = (f64::from(corner.0) * factor) as f32;
        corner.1 = (f64::from(corner.1) * factor) as f32;
    }
    CornerRadii { corners }
}

fn inset_radii(mut radii: CornerRadii, outer: CssRect, inner: CssRect) -> CornerRadii {
    let left = (inner.x - outer.x).max(0.);
    let top = (inner.y - outer.y).max(0.);
    let right = (outer.x + outer.width - inner.x - inner.width).max(0.);
    let bottom = (outer.y + outer.height - inner.y - inner.height).max(0.);
    for (corner, (x, y)) in
        radii
            .corners
            .iter_mut()
            .zip([(left, top), (right, top), (right, bottom), (left, bottom)])
    {
        corner.0 = (corner.0 - x).max(0.);
        corner.1 = (corner.1 - y).max(0.);
    }
    radii
}

fn rounded_shape(rect: CssRect, radii: CornerRadii) -> PaintShape {
    if radii.corners.iter().all(|&(x, y)| x == 0.0 && y == 0.0) {
        PaintShape::Rect(rect)
    } else {
        PaintShape::RoundedRect { rect, radii }
    }
}

/// CSS Images 4 #linear-gradients and CSS Color 4 #color-interpolation-method.
/// The method and direction can appear in either order, but neither component
/// may be interleaved. Preserve the selected space and polar hue path.
fn gradient_interpolation(value: &str) -> Option<(String, GradientInterpolation, bool)> {
    use color::{ColorSpaceTag as Space, HueDirection as Hue};
    let lower = value.to_ascii_lowercase();
    let tokens = split_ws(&lower);
    let Some(index) = tokens.iter().position(|token| *token == "in") else {
        return Some((value.trim().into(), GradientInterpolation::default(), false));
    };
    let space = match *tokens.get(index + 1)? {
        "srgb" => Space::Srgb,
        "srgb-linear" => Space::LinearSrgb,
        "display-p3" => Space::DisplayP3,
        "a98-rgb" => Space::A98Rgb,
        "prophoto-rgb" => Space::ProphotoRgb,
        "rec2020" => Space::Rec2020,
        "lab" => Space::Lab,
        "lch" => Space::Lch,
        "oklab" => Space::Oklab,
        "oklch" => Space::Oklch,
        "hsl" => Space::Hsl,
        "hwb" => Space::Hwb,
        "xyz" | "xyz-d65" => Space::XyzD65,
        "xyz-d50" => Space::XyzD50,
        _ => return None,
    };
    let mut end = index + 2;
    let mut hue = Hue::Shorter;
    if let Some(mode) = tokens.get(end).and_then(|token| match *token {
        "shorter" => Some(Hue::Shorter),
        "longer" => Some(Hue::Longer),
        "increasing" => Some(Hue::Increasing),
        "decreasing" => Some(Hue::Decreasing),
        _ => None,
    }) {
        if !matches!(space, Space::Lch | Space::Oklch | Space::Hsl | Space::Hwb)
            || tokens.get(end + 1) != Some(&"hue")
        {
            return None;
        }
        hue = mode;
        end += 2;
    }
    let direction = if index == 0 {
        tokens[end..].join(" ")
    } else if end == tokens.len() {
        tokens[..index].join(" ")
    } else {
        return None;
    };
    Some((direction, GradientInterpolation { space, hue }, true))
}

fn parse_gradient(value: &str, rect: CssRect, lengths: LengthBasis) -> Option<PaintBrush> {
    let lower = value.to_ascii_lowercase();
    if lower.starts_with("conic-gradient(") {
        return parse_conic_gradient(function_body(value)?, false, rect, lengths);
    } else if lower.starts_with("repeating-conic-gradient(") {
        return parse_conic_gradient(function_body(value)?, true, rect, lengths);
    }
    let (radial, repeating, body) = if lower.starts_with("linear-gradient(") {
        (false, false, function_body(value)?)
    } else if lower.starts_with("repeating-linear-gradient(") {
        (false, true, function_body(value)?)
    } else if lower.starts_with("radial-gradient(") {
        (true, false, function_body(value)?)
    } else if lower.starts_with("repeating-radial-gradient(") {
        (true, true, function_body(value)?)
    } else {
        return None;
    };
    // CSS Images 4 #color-stop-syntax: a single color stop (possibly with
    // two positions) is a complete color stop list.
    let mut parts = split_top_level(body, ',');
    if parts.is_empty() {
        return None;
    }
    let mut angle = PI;
    let (header, interpolation, explicit_interpolation) = gradient_interpolation(parts[0])?;
    let mut ending_shape = None;
    if !radial {
        if let Some(parsed) = gradient_direction(&header) {
            angle = parsed;
            parts.remove(0);
        } else if explicit_interpolation {
            if !header.is_empty() {
                return None;
            }
            parts.remove(0);
        }
    } else if explicit_interpolation
        || crate::relative_color::parse(split_ws(parts[0]).first()?).is_none()
    {
        ending_shape = Some(radial_ending_shape(&header, rect, lengths)?);
        parts.remove(0);
    }
    let (center, radius_x, radius_y) = match ending_shape {
        Some(shape) => shape,
        None if radial => radial_ending_shape("", rect, lengths)?,
        None => (CssPoint::default(), 0.0, 0.0),
    };
    // CSS Images 3 #color-stop-syntax: positions are fractions of the
    // gradient line (linear) or ray (radial).
    let dx = angle.sin();
    let dy = -angle.cos();
    let line = if radial {
        radius_x
    } else {
        rect.width * dx.abs() + rect.height * dy.abs()
    };
    let (stops, hints) = parse_stops(&parts, line, lengths)?;
    // CSS Color 4 #interpolation: without a <color-interpolation-method>,
    // stops written only in legacy sRGB syntax still interpolate in
    // gamma-encoded sRGB, for Web compatibility; any other stop selects Oklab.
    let interpolation =
        if !explicit_interpolation && stops.iter().all(|stop| legacy_srgb(&stop.color)) {
            GradientInterpolation {
                space: color::ColorSpaceTag::Srgb,
                ..interpolation
            }
        } else {
            interpolation
        };
    let mut stops = expand_color_hints(stops, &hints, interpolation);
    // CSS Images 3 #repeating-gradients: the stops repeat with the period
    // from the first to the last stop; a zero period paints their average.
    let (mut from, mut to) = (0.0, 1.0);
    if repeating {
        let (first, last) = (stops.first()?.offset, stops.last()?.offset);
        if last - first <= f32::EPSILON || !(last - first).is_finite() {
            return Some(PaintBrush::Solid(average_stop_color(&stops)));
        }
        for stop in &mut stops {
            stop.offset = (stop.offset - first) / (last - first);
        }
        (from, to) = (first, last);
    }
    if radial {
        Some(PaintBrush::RadialGradient {
            center,
            start_radius: radius_x * from,
            radius: radius_x * to,
            aspect: if radius_x > 0.0 {
                radius_y / radius_x
            } else {
                1.0
            },
            stops,
            interpolation,
            repeat: repeating,
        })
    } else {
        let center = CssPoint::new(rect.x + rect.width / 2.0, rect.y + rect.height / 2.0);
        let half = line / 2.0;
        let start = CssPoint::new(center.x - dx * half, center.y - dy * half);
        let along = |fraction: f32| {
            CssPoint::new(
                start.x + dx * line * fraction,
                start.y + dy * line * fraction,
            )
        };
        Some(PaintBrush::LinearGradient {
            start: along(from),
            end: along(to),
            stops,
            interpolation,
            repeat: repeating,
        })
    }
}

/// CSS Images 4 #conic-gradient-syntax:
/// `[ [ from <angle> ]? [ at <position> ]? ] || <color-interpolation-method>`,
/// then an `<angular-color-stop-list>`. Stop and hint positions are angles or
/// percentages of a full turn (#conic-color-stops); the center defaults to
/// the middle of the gradient box.
fn parse_conic_gradient(
    body: &str,
    repeating: bool,
    rect: CssRect,
    lengths: LengthBasis,
) -> Option<PaintBrush> {
    // CSS Images 4 #color-stop-syntax: a single color stop (possibly with
    // two positions) is a complete color stop list.
    let mut parts = split_top_level(body, ',');
    if parts.is_empty() {
        return None;
    }
    let (header, interpolation, explicit_interpolation) = gradient_interpolation(parts[0])?;
    let header = header.to_ascii_lowercase();
    let tokens = split_ws(&header);
    let (mut rotation, mut position) = (0.0, "center".to_string());
    if explicit_interpolation || matches!(tokens.first(), Some(&("from" | "at"))) {
        let mut rest = &tokens[..];
        if let ["from", turn, more @ ..] = rest {
            rotation = conic_turns(turn).filter(|_| !turn.ends_with('%'))? * 2.0 * PI;
            rest = more;
        }
        if let ["at", more @ ..] = rest {
            if more.is_empty() {
                return None;
            }
            position = more.join(" ");
            rest = &[];
        }
        if !rest.is_empty() {
            return None;
        }
        parts.remove(0);
    }
    let local = CssRect::new(0.0, 0.0, rect.width, rect.height);
    let (x, y) = background_position(&position, local, (0.0, 0.0), lengths);
    let center = CssPoint::new(rect.x + x, rect.y + y);
    let (stops, hints) = parse_stops_at(&parts, conic_turns)?;
    let interpolation =
        if !explicit_interpolation && stops.iter().all(|stop| legacy_srgb(&stop.color)) {
            GradientInterpolation {
                space: color::ColorSpaceTag::Srgb,
                ..interpolation
            }
        } else {
            interpolation
        };
    let mut stops = expand_color_hints(stops, &hints, interpolation);
    // Only 0deg to 360deg is painted. A repeating gradient repeats its first
    // to last stop (CSS Images 3 #repeating-gradients); otherwise stops
    // outside that turn still shape the colors inside it.
    let (first, last) = (stops.first()?.offset, stops.last()?.offset);
    let (from, to) = if repeating {
        if last - first <= f32::EPSILON || !(last - first).is_finite() {
            return Some(PaintBrush::Solid(average_stop_color(&stops)));
        }
        (first, last)
    } else {
        (first.min(0.0), last.max(1.0))
    };
    if !(to - from).is_finite() {
        return None;
    }
    for stop in &mut stops {
        stop.offset = (stop.offset - from) / (to - from);
    }
    Some(PaintBrush::ConicGradient {
        center,
        rotation,
        start_angle: from * 2.0 * PI,
        end_angle: to * 2.0 * PI,
        stops,
        interpolation,
        repeat: repeating,
    })
}

/// CSS Images 3 #radial-gradient-syntax: the center and horizontal and
/// vertical radii of `[<radial-shape> || <radial-size>]? [at <position>]?`
/// within `rect`, defaulting to an ellipse at the center reaching its
/// farthest corner (#radial-size).
fn radial_ending_shape(
    header: &str,
    rect: CssRect,
    lengths: LengthBasis,
) -> Option<(CssPoint, f32, f32)> {
    let lower = header.trim().to_ascii_lowercase();
    let tokens = split_ws(&lower);
    let at = tokens.iter().position(|token| *token == "at");
    let (shape_tokens, position) = match at {
        Some(index) => (&tokens[..index], Some(tokens[index + 1..].join(" "))),
        None => (&tokens[..], None),
    };
    if position.as_deref() == Some("") {
        return None;
    }
    let local = CssRect::new(0.0, 0.0, rect.width, rect.height);
    let (x, y) = background_position(
        position.as_deref().unwrap_or("center"),
        local,
        (0.0, 0.0),
        lengths,
    );
    let center = CssPoint::new(rect.x + x, rect.y + y);
    let mut shape = None;
    let mut extent = None;
    let mut sizes = Vec::new();
    for token in shape_tokens {
        match *token {
            "circle" | "ellipse" if shape.is_none() => shape = Some(*token),
            "closest-side" | "closest-corner" | "farthest-side" | "farthest-corner"
                if extent.is_none() && sizes.is_empty() =>
            {
                extent = Some(*token)
            }
            other if extent.is_none() && sizes.len() < 2 => sizes.push(other),
            _ => return None,
        }
    }
    let circle = match (shape, sizes.len()) {
        (Some("circle"), 0 | 1) | (None, 1) => true,
        (Some("ellipse") | None, 0 | 2) => false,
        _ => return None,
    };
    let (left, right) = (x, rect.width - x);
    let (top, bottom) = (y, rect.height - y);
    let closest = (left.abs().min(right.abs()), top.abs().min(bottom.abs()));
    let farthest = (left.abs().max(right.abs()), top.abs().max(bottom.abs()));
    let (radius_x, radius_y) = if let [size] = sizes.as_slice() {
        // A circle's single size is a length, never a percentage.
        if size.ends_with('%') {
            return None;
        }
        let radius = lengths.resolve(size, 0.0)?;
        (radius, radius)
    } else if let [width, height] = sizes.as_slice() {
        (
            lengths.resolve(width, rect.width)?,
            lengths.resolve(height, rect.height)?,
        )
    } else {
        let extent = extent.unwrap_or("farthest-corner");
        match (circle, extent) {
            (true, "closest-side") => (closest.0.min(closest.1), closest.0.min(closest.1)),
            (true, "farthest-side") => (farthest.0.max(farthest.1), farthest.0.max(farthest.1)),
            (true, "closest-corner") => (closest.0.hypot(closest.1), closest.0.hypot(closest.1)),
            (true, _) => (farthest.0.hypot(farthest.1), farthest.0.hypot(farthest.1)),
            (false, "closest-side") => closest,
            (false, "farthest-side") => farthest,
            (false, "closest-corner") => (closest.0 * SQRT_2, closest.1 * SQRT_2),
            (false, _) => (farthest.0 * SQRT_2, farthest.1 * SQRT_2),
        }
    };
    (radius_x >= 0.0 && radius_y >= 0.0).then_some((center, radius_x, radius_y))
}

/// The average color of a gradient's stops spaced evenly (CSS Images 3
/// #repeating-gradients' zero-length case).
fn average_stop_color(stops: &[GradientStop]) -> PaintColor {
    let colors: Vec<[f32; 4]> = stops
        .iter()
        .map(|stop| {
            let color = stop.color.to_alpha_color::<color::Srgb>().components;
            [
                color[0] * color[3],
                color[1] * color[3],
                color[2] * color[3],
                color[3],
            ]
        })
        .collect();
    let segments = colors.len().saturating_sub(1).max(1) as f32;
    let mut sum = [0.0f32; 4];
    for pair in colors.windows(2) {
        for channel in 0..4 {
            sum[channel] += (pair[0][channel] + pair[1][channel]) / 2.0;
        }
    }
    if colors.len() == 1 {
        sum = colors[0];
    }
    let alpha = sum[3] / segments;
    let unpremultiply = |channel: f32| {
        if alpha > 0.0 {
            (channel / segments / alpha * 255.0)
                .round()
                .clamp(0.0, 255.0) as u8
        } else {
            0
        }
    };
    PaintColor::Rgba(
        unpremultiply(sum[0]),
        unpremultiply(sum[1]),
        unpremultiply(sum[2]),
        (alpha * 255.0).round().clamp(0.0, 255.0) as u8,
    )
}

/// Whether `color` was written as a hex, named, `rgb()`, `hsl()` or `hwb()`
/// color: the parser marks the sRGB ones as named (`color(srgb ...)` is not).
fn legacy_srgb(color: &color::DynamicColor) -> bool {
    use color::ColorSpaceTag as Space;
    match color.cs {
        Space::Srgb => color.flags.named(),
        Space::Hsl | Space::Hwb => true,
        _ => false,
    }
}

/// Color stops and their color hints: (index of the stop a hint precedes,
/// its position).
type StopsAndHints = (Vec<GradientStop>, Vec<(usize, f32)>);

/// CSS Images 3 #color-stop-syntax and #color-stop-fixup: parse color stops
/// (with zero, one or two `<length-percentage>` positions, lengths taken
/// along the `line`) and color hints, then default the first and last
/// positions, make positions non-decreasing and space unpositioned stops
/// evenly. Hints are returned as (index of the stop they precede, position).
fn parse_stops(parts: &[&str], line: f32, lengths: LengthBasis) -> Option<StopsAndHints> {
    parse_stops_at(parts, |token: &str| {
        let px = lengths.resolve(token, line)?;
        Some(if line > 0.0 { px / line } else { 0.0 })
    })
}

/// [`parse_stops`] with `position` resolving a stop or hint position to a
/// fraction of the gradient line.
fn parse_stops_at(parts: &[&str], position: impl Fn(&str) -> Option<f32>) -> Option<StopsAndHints> {
    let mut colors: Vec<(color::DynamicColor, Option<f32>)> = Vec::new();
    let mut hints: Vec<(usize, f32)> = Vec::new();
    for part in parts {
        let tokens = split_ws(part);
        match tokens.as_slice() {
            [hint] if crate::relative_color::parse(hint).is_none() => {
                // A hint sits between two color stops, never next to another.
                if colors.is_empty() || hints.last().is_some_and(|(at, _)| *at == colors.len()) {
                    return None;
                }
                hints.push((colors.len(), position(hint)?));
            }
            [stop, positions @ ..] if positions.len() <= 2 => {
                // CSS Images 3 #color-stop-syntax: any <color>, including
                // relative colors and color-mix() (CSS Color 5).
                let stop = crate::relative_color::parse(stop)?;
                if positions.is_empty() {
                    colors.push((stop, None));
                }
                for value in positions {
                    colors.push((stop, Some(position(value)?)));
                }
            }
            _ => return None,
        }
    }
    if colors.is_empty() || hints.last().is_some_and(|(at, _)| *at == colors.len()) {
        return None;
    }
    // CSS Images 4 #color-stop-fixup places a lone stop at its position or
    // 0%; a gradient of one color is that solid color on both sides of it.
    if colors.len() == 1 {
        colors.push(colors[0]);
    }
    let last = colors.len() - 1;
    colors[0].1.get_or_insert(0.0);
    colors[last].1.get_or_insert(1.0);
    let mut floor = f32::NEG_INFINITY;
    for (_, offset) in &mut colors {
        if let Some(offset) = offset {
            *offset = offset.max(floor);
            floor = *offset;
        }
    }
    let mut index = 0;
    while index < colors.len() {
        if colors[index].1.is_some() {
            index += 1;
            continue;
        }
        let start = index - 1;
        let end = (index..colors.len())
            .find(|&next| colors[next].1.is_some())
            .unwrap_or(last);
        let (from, to) = (colors[start].1.unwrap(), colors[end].1.unwrap());
        for (step, missing) in (index..end).enumerate() {
            colors[missing].1 = Some(from + (to - from) * (step + 1) as f32 / (end - start) as f32);
        }
        index = end;
    }
    let stops = colors
        .into_iter()
        .map(|(color, offset)| GradientStop {
            offset: offset.unwrap_or(0.0),
            color,
        })
        .collect::<Vec<_>>();
    let hints = hints
        .into_iter()
        .map(|(at, hint)| {
            let (from, to) = (stops[at - 1].offset, stops[at].offset);
            (at, hint.clamp(from, to))
        })
        .collect();
    Some((stops, hints))
}

/// CSS Images 3 #coloring-gradient-line: between two stops, a color hint at
/// fraction `H` of the way makes the mix at fraction `P` equal
/// `P^(log 0.5 / log H)`. Approximate that curve with intermediate stops
/// interpolated in the gradient's own color space. The renderer clamps
/// offsets to [0, 1] and pads outside them.
fn expand_color_hints(
    stops: Vec<GradientStop>,
    hints: &[(usize, f32)],
    interpolation: GradientInterpolation,
) -> Vec<GradientStop> {
    const STEPS: usize = 16;
    let mut out = Vec::with_capacity(stops.len() + hints.len() * STEPS);
    for (index, stop) in stops.iter().enumerate() {
        if let Some(&(_, hint)) = hints.iter().find(|(at, _)| *at == index) {
            let previous = &stops[index - 1];
            let span = stop.offset - previous.offset;
            let fraction = if span > 0.0 {
                (hint - previous.offset) / span
            } else {
                0.5
            };
            if (fraction - 0.5).abs() > f32::EPSILON {
                let mix =
                    previous
                        .color
                        .interpolate(stop.color, interpolation.space, interpolation.hue);
                for step in 1..STEPS {
                    let along = step as f32 / STEPS as f32;
                    let weight = if fraction <= 0.0 {
                        1.0
                    } else if fraction >= 1.0 {
                        0.0
                    } else {
                        along.powf(0.5f32.ln() / fraction.ln())
                    };
                    out.push(GradientStop {
                        offset: previous.offset + span * along,
                        color: mix.eval(weight),
                    });
                }
            }
        }
        out.push(*stop);
    }
    out
}

fn gradient_direction(value: &str) -> Option<f32> {
    let value = value.trim().to_ascii_lowercase();
    if let Some(angle) = angle(&value) {
        return Some(angle);
    }
    Some(match value.as_str() {
        "to top" => 0.0,
        "to top right" | "to right top" => PI / 4.0,
        "to right" => FRAC_PI_2,
        "to bottom right" | "to right bottom" => PI * 3.0 / 4.0,
        "to bottom" => PI,
        "to bottom left" | "to left bottom" => PI * 5.0 / 4.0,
        "to left" => PI * 3.0 / 2.0,
        "to top left" | "to left top" => PI * 7.0 / 4.0,
        _ => return None,
    })
}

#[cfg(test)]
fn rotate(radians: f32) -> Affine2d {
    let (sin, cos) = radians.sin_cos();
    Affine2d([cos, sin, -sin, cos, 0.0, 0.0])
}

/// A conic gradient's `<angle-percentage>` as a fraction of a turn,
/// including math functions such as `calc(var(--p) * 1%)` (CSS Images 4
/// #conic-gradient-syntax). `from` takes only angles.
fn conic_turns(token: &str) -> Option<f32> {
    use crate::relative_color::{MathValue, math_value};
    if let Some(percent) = token.strip_suffix('%') {
        return percent
            .trim()
            .parse::<f32>()
            .ok()
            .map(|value| value / 100.0);
    }
    if let Some(radians) = angle(token) {
        return Some(radians / (2.0 * PI));
    }
    // Percentages are of a full turn, so a sum or comparison mixing them
    // with angles evaluates once they are written as degrees.
    let value = math_value(token).or_else(|| math_value(&percentages_as_degrees(token)))?;
    match value {
        MathValue::Percent(percent) => Some((percent / 100.0) as f32),
        MathValue::Degrees(degrees) => Some((degrees / 360.0) as f32),
        MathValue::Number(0.0) => Some(0.0),
        MathValue::Number(_) => None,
    }
}

/// `text` with each `<percentage>` token rewritten as the angle it is of a
/// full turn (`25%` becomes `90deg`).
fn percentages_as_degrees(text: &str) -> String {
    use cssparser::{Parser, ToCss, Token};
    fn rewrite<'i>(p: &mut Parser<'i>, out: &mut String) {
        while let Ok(token) = p.next_including_whitespace_and_comments() {
            match token.clone() {
                Token::Percentage { unit_value, .. } => {
                    out.push_str(&format!("{}deg", unit_value * 360.0));
                }
                Token::Function(_) | Token::ParenthesisBlock => {
                    token.to_css(out).ok();
                    let _ = p.parse_nested_block(|p| {
                        rewrite(p, out);
                        Ok::<_, cssparser::ParseError<()>>(())
                    });
                    out.push(')');
                }
                other => {
                    other.to_css(out).ok();
                }
            }
        }
    }
    let mut out = String::new();
    rewrite(&mut Parser::new(text), &mut out);
    out
}

fn angle(value: &str) -> Option<f32> {
    let value = value.trim();
    if let Some(v) = value.strip_suffix("deg") {
        v.trim().parse::<f32>().ok().map(f32::to_radians)
    } else if let Some(v) = value.strip_suffix("grad") {
        v.trim().parse::<f32>().ok().map(|v| v / 400.0 * 2.0 * PI)
    } else if let Some(v) = value.strip_suffix("rad") {
        v.trim().parse().ok()
    } else if let Some(v) = value.strip_suffix("turn") {
        v.trim().parse::<f32>().ok().map(|v| v * 2.0 * PI)
    } else if value == "0" {
        Some(0.0)
    } else {
        None
    }
}

fn resolve_image_source(base: &Url, source: &str) -> String {
    if source.starts_with("data:") || source.starts_with("blob:") {
        source.to_string()
    } else {
        base.join(source)
            .map_or_else(|_| source.to_string(), |url| url.to_string())
    }
}

fn background_color(dom: &Dom, node: NodeId) -> Option<PaintColor> {
    background_color_for_style(dom, PaintStyle::Element(node))
}

fn cursor_value(dom: &Dom, node: NodeId) -> Option<String> {
    (node != NO_NODE)
        .then(|| dom.computed_value_resolved(node, "cursor"))
        .flatten()
        .filter(|value| !value.trim().is_empty())
}

fn background_color_for_style(dom: &Dom, style: PaintStyle) -> Option<PaintColor> {
    style
        .value(dom, "background-color")
        .as_deref()
        .and_then(|value| resolve_color_for_style(dom, style, value))
}

fn text_color(dom: &Dom, node: NodeId, link: bool) -> PaintColor {
    if node != NO_NODE {
        return text_color_for_style(dom, PaintStyle::Element(node));
    }
    if link {
        PaintColor::Rgba(0, 70, 190, 255)
    } else {
        crate::render::CANVAS_TEXT
    }
}

fn text_color_for_style(dom: &Dom, style: PaintStyle) -> PaintColor {
    if let Some(color) = style
        .value(dom, "color")
        .as_deref()
        .and_then(|value| resolve_color_for_style(dom, style, value))
    {
        return color;
    }
    // HTML #phrasing-content-3 supplies hyperlink color in the UA cascade.
    // An activation target (summary, button, onclick host) is not a hyperlink
    // and must not acquire link styling from its frontend action descriptor.
    crate::render::CANVAS_TEXT
}

fn resolve_color(dom: &Dom, node: NodeId, value: &str) -> Option<PaintColor> {
    resolve_color_for_style(dom, PaintStyle::Element(node), value)
}

/// A CSS color value as `node` paints it (for `layout2::highlight`).
pub(super) fn resolve_element_color(dom: &Dom, node: NodeId, value: &str) -> Option<PaintColor> {
    resolve_color(dom, node, value)
}

fn resolve_color_for_style(dom: &Dom, style: PaintStyle, value: &str) -> Option<PaintColor> {
    if value.trim().eq_ignore_ascii_case("currentcolor") {
        return style
            .value(dom, "color")
            .filter(|color| !color.trim().eq_ignore_ascii_case("currentcolor"))
            .as_deref()
            .and_then(PaintColor::parse_css);
    }
    if let Some(color) = PaintColor::parse_css(value) {
        return Some(color);
    }
    // CSS Color 4 #resolving-other-colors / CSS Color 5 #color-mix: a
    // `currentcolor` nested in a color function (`color-mix(in srgb,
    // currentcolor 50%, transparent)`) uses the element's own `color`, which
    // computes to an absolute color.
    if value.to_ascii_lowercase().contains("currentcolor") {
        let current = style.value(dom, "color")?;
        return PaintColor::parse_css(&crate::dom::replace_css_current_color(value, &current));
    }
    None
}

fn border_color(dom: &Dom, style: PaintStyle, side: usize) -> Option<PaintColor> {
    const COLORS: [&str; 4] = [
        "border-top-color",
        "border-right-color",
        "border-bottom-color",
        "border-left-color",
    ];
    style
        .value(dom, COLORS[side])
        .as_deref()
        .and_then(|value| resolve_color_for_style(dom, style, value))
}

fn decoration_color(dom: &Dom, node: NodeId) -> Option<PaintColor> {
    let node = decoration_origin(dom, node)?;
    let value = dom.computed_value_resolved(node, "text-decoration-color");
    let value = value.as_deref().unwrap_or("currentcolor");
    if value.eq_ignore_ascii_case("currentcolor") {
        Some(text_color_for_style(dom, PaintStyle::Element(node)))
    } else {
        resolve_color(dom, node, value)
    }
}

fn decoration_style(dom: &Dom, node: NodeId) -> DecorationStyle {
    let Some(node) = decoration_origin(dom, node) else {
        return DecorationStyle::Solid;
    };
    match dom
        .computed_value_resolved(node, "text-decoration-style")
        .as_deref()
        .map(str::trim)
    {
        Some("double") => DecorationStyle::Double,
        Some("dotted") => DecorationStyle::Dotted,
        Some("dashed") => DecorationStyle::Dashed,
        Some("wavy") => DecorationStyle::Wavy,
        _ => DecorationStyle::Solid,
    }
}

/// CSS Text Decoration 4 #text-decoration-width-property and
/// #underline-offset, read from the decorating box: a length, or a
/// percentage of its 1em. `auto` and `from-font` keep the automatic geometry.
fn decoration_metric(dom: &Dom, node: NodeId, property: &str, viewport: Vp) -> Option<f32> {
    let node = decoration_origin(dom, node)?;
    let value = dom.computed_value_resolved(node, property)?;
    let value = value.trim();
    if value.eq_ignore_ascii_case("auto") || value.eq_ignore_ascii_case("from-font") {
        return None;
    }
    Len::parse(value, Units::used(dom, node), viewport)?
        .resolve(Some(dom.font_px(node)))
        .filter(|value| value.is_finite())
}

fn decoration_origin(dom: &Dom, mut node: NodeId) -> Option<NodeId> {
    // CSS Text Decoration 3 #text-decoration-color-property: a propagated
    // decoration keeps its originating element's color, including currentcolor.
    // Descendant color/style declarations alone do not establish a new line.
    // Most text is undecorated; its memoized line flags avoid an ancestry
    // walk on every glyph run during painting.
    if node == NO_NODE || dom.text_decoration(node) == (false, false) {
        return None;
    }
    while node != NO_NODE {
        if dom
            .computed_value_resolved(node, "text-decoration-line")
            .is_some_and(|line| {
                line.split_whitespace()
                    .any(|part| matches!(part, "underline" | "line-through" | "overline"))
            })
        {
            return Some(node);
        }
        node = dom.parent_composed(node)?;
    }
    None
}

/// What a border image paints: a decoded image or a gradient.
enum BorderImagePaint {
    Image(ImageHandle),
    Gradient(PaintBrush),
}

/// How a border-image region repeats along one axis
/// (CSS Backgrounds 3 #border-image-repeat).
#[derive(Clone, Copy, PartialEq)]
enum BorderImageRepeat {
    Stretch,
    Repeat,
    Round,
    Space,
}

/// The tile origins and used tile size along one axis of a border-image
/// region of `length` starting at `start`, for a scaled tile `tile`.
fn border_image_tiles(
    start: f32,
    length: f32,
    tile: f32,
    mode: BorderImageRepeat,
) -> (Vec<f32>, f32) {
    if length <= 0.0 {
        return (Vec::new(), 0.0);
    }
    if mode == BorderImageRepeat::Stretch || !tile.is_finite() || tile <= 0.0 {
        return (vec![start], length);
    }
    match mode {
        BorderImageRepeat::Round => {
            let count = (length / tile).round().max(1.0);
            let tile = length / count;
            (
                (0..count as usize)
                    .map(|i| start + i as f32 * tile)
                    .collect(),
                tile,
            )
        }
        BorderImageRepeat::Space => {
            let count = (length / tile).floor();
            if count < 1.0 {
                return (Vec::new(), tile);
            }
            let gap = (length - count * tile) / (count + 1.0);
            (
                (0..count as usize)
                    .map(|i| start + gap + i as f32 * (tile + gap))
                    .collect(),
                tile,
            )
        }
        _ => {
            // `repeat`: centered in the region, partial tiles at both ends.
            let first = start + (length - tile) / 2.0;
            let first = first - ((first - start) / tile).ceil() * tile;
            let mut origins = Vec::new();
            let mut position = first;
            while position < start + length && origins.len() < 4096 {
                origins.push(position);
                position += tile;
            }
            (origins, tile)
        }
    }
}

/// CSS Backgrounds 3 #border-images: slice the image into nine regions and
/// draw them over the border image area (the border box grown by
/// border-image-outset), corners scaled, edges and the optional `fill`
/// middle stretched or tiled per border-image-repeat. Returns whether the
/// image replaced the border styles; an image that is not available yet
/// leaves them in place.
fn paint_border_image(fragment: &Frag, style: PaintStyle, builder: &mut Builder<'_>) -> bool {
    let Some(raw_source) = style.value(builder.dom, "border-image-source") else {
        return false;
    };
    // #border-image-source takes any <image>, a gradient included.
    let gradient = is_gradient(&raw_source);
    let url = (!gradient).then(|| css_url(&raw_source)).flatten();
    if !gradient && url.is_none() {
        return false;
    }
    let lengths = LengthBasis::of(builder.dom, style.node(), builder.viewport());
    let value = |name: &str, initial: &str| {
        style
            .value(builder.dom, name)
            .unwrap_or_else(|| initial.into())
    };
    // Box-shorthand expansion of 1-4 values into top, right, bottom, left.
    fn sides<T: Copy>(values: &[T]) -> Option<[T; 4]> {
        Some(match values {
            [a] => [*a, *a, *a, *a],
            [a, b] => [*a, *b, *a, *b],
            [a, b, c] => [*a, *b, *c, *b],
            [a, b, c, d] => [*a, *b, *c, *d],
            _ => return None,
        })
    }
    let outset_value = value("border-image-outset", "0");
    let outset_tokens: Vec<&str> = outset_value.split_whitespace().collect();
    let outsets: [f32; 4] = match sides(&outset_tokens) {
        Some(tokens) => std::array::from_fn(|side| {
            let token = tokens[side];
            match token.parse::<f32>() {
                Ok(number) => number * fragment.border[side],
                Err(_) => lengths.resolve(token, 0.0).unwrap_or(0.0),
            }
            .max(0.0)
        }),
        None => [0.0; 4],
    };
    let rect = fragment.decoration_box();
    let area = CssRect::new(
        rect.x - outsets[3],
        rect.y - outsets[0],
        rect.width + outsets[1] + outsets[3],
        rect.height + outsets[0] + outsets[2],
    );
    // #border-image-slice: an image without natural dimensions, such as a
    // gradient, is sized to the border image area (its default object size).
    let (paint, iw, ih) = match url {
        Some(source) => {
            let base = builder.dom.style_resource_base(style.node(), builder.base);
            let source = resolve_image_source(&base, &source);
            if !builder.dom.image_permitted(style.node(), &source) {
                return false;
            }
            let handle = builder.image(source.clone(), style.image_owner("border-image-source"));
            let Some((iw, ih)) = builder
                .image_size(&source)
                .filter(|(w, h)| *w > 0 && *h > 0 && *w != u32::MAX)
                .map(|(w, h)| (w as f32, h as f32))
            else {
                return false;
            };
            (BorderImagePaint::Image(handle), iw, ih)
        }
        None => {
            let size = CssRect::new(0.0, 0.0, area.width, area.height);
            let Some(brush) = parse_gradient(raw_source.trim(), size, lengths) else {
                return false;
            };
            (BorderImagePaint::Gradient(brush), area.width, area.height)
        }
    };
    let slice_value = value("border-image-slice", "100%");
    let fill = slice_value
        .split_whitespace()
        .any(|token| token.eq_ignore_ascii_case("fill"));
    let slice_tokens: Vec<&str> = slice_value
        .split_whitespace()
        .filter(|token| !token.eq_ignore_ascii_case("fill"))
        .collect();
    let Some(slices) = sides(&slice_tokens) else {
        return false;
    };
    let image_size = [ih, iw, ih, iw];
    let slices: [f32; 4] = std::array::from_fn(|side| {
        let token = slices[side];
        let px = match token.strip_suffix('%') {
            Some(percent) => percent
                .parse::<f32>()
                .ok()
                .map(|p| p / 100.0 * image_size[side]),
            None => token.parse::<f32>().ok(),
        };
        px.unwrap_or(0.0).clamp(0.0, image_size[side])
    });
    let width_value = value("border-image-width", "1");
    let width_tokens: Vec<&str> = width_value.split_whitespace().collect();
    let Some(width_tokens) = sides(&width_tokens) else {
        return false;
    };
    let mut widths: [f32; 4] = std::array::from_fn(|side| {
        let token = width_tokens[side];
        let basis = if side % 2 == 0 {
            area.height
        } else {
            area.width
        };
        if token.eq_ignore_ascii_case("auto") {
            slices[side]
        } else if let Ok(number) = token.parse::<f32>() {
            number * fragment.border[side]
        } else {
            lengths.resolve(token, basis).unwrap_or(0.0)
        }
        .max(0.0)
    });
    // #border-image-width: overlapping opposite widths scale down together.
    let factor = [
        area.height / (widths[0] + widths[2]),
        area.width / (widths[1] + widths[3]),
    ]
    .into_iter()
    .filter(|f| f.is_finite())
    .fold(1.0f32, f32::min);
    if factor < 1.0 {
        for width in &mut widths {
            *width *= factor;
        }
    }
    let repeat_value = value("border-image-repeat", "stretch");
    let modes: Vec<BorderImageRepeat> = repeat_value
        .split_whitespace()
        .map(|token| match token.to_ascii_lowercase().as_str() {
            "repeat" => BorderImageRepeat::Repeat,
            "round" => BorderImageRepeat::Round,
            "space" => BorderImageRepeat::Space,
            _ => BorderImageRepeat::Stretch,
        })
        .collect();
    let horizontal = modes.first().copied().unwrap_or(BorderImageRepeat::Stretch);
    let vertical = modes.get(1).copied().unwrap_or(horizontal);
    let sampling = if matches!(
        builder
            .dom
            .computed_value_resolved(style.node(), "image-rendering")
            .as_deref(),
        Some("pixelated" | "crisp-edges" | "-moz-crisp-edges")
    ) {
        ImageSampling::Nearest
    } else {
        ImageSampling::Smooth
    };
    let [wt, wr, wb, wl] = widths;
    let [st, sr, sb, sl] = slices;
    let (x0, x1, x2) = (area.x, area.x + wl, area.x + area.width - wr);
    let (y0, y1, y2) = (area.y, area.y + wt, area.y + area.height - wb);
    let (u1, u2) = (sl, iw - sr);
    let (v1, v2) = (st, ih - sb);
    let node = style.node();
    let ratio = builder.dom.device_pixel_ratio().max(f32::EPSILON);
    let legend_clip = push_legend_clip(builder, fragment, area);
    let draw = |builder: &mut Builder<'_>,
                source: CssRect,
                region: CssRect,
                tile: (f32, f32),
                modes: (BorderImageRepeat, BorderImageRepeat)| {
        if source.width <= 0.0
            || source.height <= 0.0
            || region.width <= 0.0
            || region.height <= 0.0
        {
            return;
        }
        let (xs, tile_w) = border_image_tiles(region.x, region.width, tile.0, modes.0);
        let (ys, tile_h) = border_image_tiles(region.y, region.height, tile.1, modes.1);
        let clipped = modes.0 == BorderImageRepeat::Repeat || modes.1 == BorderImageRepeat::Repeat;
        if clipped {
            builder
                .commands
                .push(DisplayCommand::PushClip(PaintShape::Rect(region)));
        }
        // Adjoining `round` and `repeat` tiles meet on device pixels, as in
        // Gecko and Blink: two antialiased edges sharing a fractional pixel
        // would let the background show through as a seam, though the tiles
        // exactly fill the region. The region's own edges stay put.
        let edges = |origin: f32, size: f32, mode: BorderImageRepeat, from: f32, to: f32| {
            if !matches!(mode, BorderImageRepeat::Round | BorderImageRepeat::Repeat) {
                return (origin, size);
            }
            let snap = |value: f32| {
                if (value - from).abs() < 1e-3 || (value - to).abs() < 1e-3 {
                    value
                } else {
                    (value * ratio).round() / ratio
                }
            };
            let start = snap(origin);
            (start, snap(origin + size) - start)
        };
        let (right, bottom) = (region.x + region.width, region.y + region.height);
        for &y in &ys {
            let (top, height) = edges(y, tile_h, modes.1, region.y, bottom);
            for &x in &xs {
                let (left, width) = edges(x, tile_w, modes.0, region.x, right);
                let tile = CssRect::new(left, top, width, height);
                match &paint {
                    BorderImagePaint::Image(handle) => {
                        builder.commands.push(DisplayCommand::Image {
                            rect: tile,
                            handle: *handle,
                            source_rect: Some(source),
                            fit: ImageFit::Fill,
                            sampling,
                            clip: None,
                            node,
                            link: None,
                        });
                    }
                    // The slice of the gradient, mapped onto the tile.
                    BorderImagePaint::Gradient(brush) => {
                        // `then` post-multiplies: the right-most applies first.
                        let transform = Affine2d::translate(tile.x, tile.y)
                            .then(Affine2d::scale(
                                tile.width / source.width,
                                tile.height / source.height,
                            ))
                            .then(Affine2d::translate(-source.x, -source.y));
                        builder
                            .commands
                            .push(DisplayCommand::PushClip(PaintShape::Rect(tile)));
                        builder
                            .commands
                            .push(DisplayCommand::PushTransform(transform));
                        builder.commands.push(DisplayCommand::Fill {
                            shape: PaintShape::Rect(source),
                            brush: brush.clone(),
                        });
                        builder.commands.push(DisplayCommand::PopTransform);
                        builder.commands.push(DisplayCommand::PopClip);
                    }
                }
            }
        }
        if clipped {
            builder.commands.push(DisplayCommand::PopClip);
        }
    };
    let stretch = (BorderImageRepeat::Stretch, BorderImageRepeat::Stretch);
    // Corners.
    draw(
        builder,
        CssRect::new(0.0, 0.0, sl, st),
        CssRect::new(x0, y0, wl, wt),
        (wl, wt),
        stretch,
    );
    draw(
        builder,
        CssRect::new(u2, 0.0, sr, st),
        CssRect::new(x2, y0, wr, wt),
        (wr, wt),
        stretch,
    );
    draw(
        builder,
        CssRect::new(u2, v2, sr, sb),
        CssRect::new(x2, y2, wr, wb),
        (wr, wb),
        stretch,
    );
    draw(
        builder,
        CssRect::new(0.0, v2, sl, sb),
        CssRect::new(x0, y2, wl, wb),
        (wl, wb),
        stretch,
    );
    // Edges: scaled to the edge thickness, then tiled along the edge.
    let (mid_w, mid_h) = (u2 - u1, v2 - v1);
    let scaled = |thickness: f32, slice: f32, length: f32| {
        if slice > 0.0 {
            length * thickness / slice
        } else {
            0.0
        }
    };
    draw(
        builder,
        CssRect::new(u1, 0.0, mid_w, st),
        CssRect::new(x1, y0, x2 - x1, wt),
        (scaled(wt, st, mid_w), wt),
        (horizontal, BorderImageRepeat::Stretch),
    );
    draw(
        builder,
        CssRect::new(u1, v2, mid_w, sb),
        CssRect::new(x1, y2, x2 - x1, wb),
        (scaled(wb, sb, mid_w), wb),
        (horizontal, BorderImageRepeat::Stretch),
    );
    draw(
        builder,
        CssRect::new(0.0, v1, sl, mid_h),
        CssRect::new(x0, y1, wl, y2 - y1),
        (wl, scaled(wl, sl, mid_h)),
        (BorderImageRepeat::Stretch, vertical),
    );
    draw(
        builder,
        CssRect::new(u2, v1, sr, mid_h),
        CssRect::new(x2, y1, wr, y2 - y1),
        (wr, scaled(wr, sr, mid_h)),
        (BorderImageRepeat::Stretch, vertical),
    );
    if fill {
        // The middle scales like the top (else bottom) and left (else right)
        // edges.
        let across = if st > 0.0 {
            wt / st
        } else if sb > 0.0 {
            wb / sb
        } else {
            1.0
        };
        let down = if sl > 0.0 {
            wl / sl
        } else if sr > 0.0 {
            wr / sr
        } else {
            1.0
        };
        draw(
            builder,
            CssRect::new(u1, v1, mid_w, mid_h),
            CssRect::new(x1, y1, x2 - x1, y2 - y1),
            (mid_w * across, mid_h * down),
            (horizontal, vertical),
        );
    }
    if legend_clip {
        builder.commands.push(DisplayCommand::PopClip);
    }
    true
}

/// CSS Compositing 1 #isolation-blending: an element's background layers
/// blend only with each other and its background color, never with the
/// content behind the element, so blended backgrounds paint as an isolated
/// group. Returns whether the group was opened.
fn begin_background_isolation(builder: &mut Builder<'_>, style: PaintStyle) -> bool {
    let blended = background_blends(builder.dom, style);
    if blended {
        builder.commands.push(isolated_group());
    }
    blended
}

/// Whether any of the style's background layers uses a non-normal
/// `background-blend-mode`.
fn background_blends(dom: &Dom, style: PaintStyle) -> bool {
    style
        .value(dom, "background-blend-mode")
        .is_some_and(|modes| {
            split_top_level(&modes, ',')
                .iter()
                .any(|mode| blend_mode(mode) != BlendMode::Normal)
        })
}

/// Open a CSS Compositing 1 #isolatedgroups group: normal blending, full
/// opacity, and a transparent black initial backdrop.
fn isolated_group() -> DisplayCommand {
    DisplayCommand::PushLayer(CompositingLayer::new(
        1.0,
        BlendMode::Normal,
        std::sync::Arc::from([]),
    ))
}

/// `top` composited over an opaque `bottom` (CSS Compositing 1 #simplealphacompositing).
fn source_over(top: PaintColor, bottom: PaintColor) -> PaintColor {
    match (top, bottom) {
        (PaintColor::Rgba(r, g, b, a), PaintColor::Rgba(br, bg, bb, _)) => {
            let alpha = f32::from(a) / 255.0;
            let mix = |top: u8, bottom: u8| {
                (f32::from(top) * alpha + f32::from(bottom) * (1.0 - alpha)).round() as u8
            };
            PaintColor::Rgba(mix(r, br), mix(g, bg), mix(b, bb), 255)
        }
        (top, _) => top,
    }
}

fn is_opaque(color: PaintColor) -> bool {
    !matches!(color, PaintColor::Rgba(_, _, _, alpha) if alpha < 255)
}

/// Whether a background layer that draws an image is `fixed`.
fn has_fixed_background_layer(dom: &Dom, style: PaintStyle) -> bool {
    let Some(images) = style.value(dom, "background-image") else {
        return false;
    };
    let attachments = style
        .value(dom, "background-attachment")
        .unwrap_or_else(|| "scroll".into());
    let attachments = split_top_level(&attachments, ',');
    split_top_level(&images, ',')
        .iter()
        .enumerate()
        .any(|(index, layer)| {
            let layer = layer.trim();
            !layer.is_empty()
                && !layer.eq_ignore_ascii_case("none")
                && layer_value(&attachments, index, "scroll")
                    .trim()
                    .eq_ignore_ascii_case("fixed")
        })
}

/// Paint a blended root canvas background, which is not over an opaque
/// background color, as an isolated group (CSS Compositing 1
/// #background-blend-mode). The caller paints only the canvas surface below.
///
/// Fixed canvas layers live in the viewport-pinned underlay, which paints
/// below the scrolling document, so the group cannot span both. The color
/// and fixed layers then form the group in the underlay, and scrolling layers
/// keep blending with that group's result. This is exact wherever the
/// underlay is opaque; a second isolated group would instead never let the
/// scrolling layers blend with the fixed ones.
fn paint_isolated_canvas_background(
    root: &Frag,
    style: PaintStyle,
    canvas: CssRect,
    color: Option<PaintColor>,
    builder: &mut Builder<'_>,
) {
    let fixed = has_fixed_background_layer(builder.dom, style);
    let fixed_start = builder.fixed_under.len();
    if !fixed {
        builder.commands.push(isolated_group());
        if let Some(color) = color {
            builder.commands.push(DisplayCommand::Fill {
                shape: PaintShape::Rect(canvas),
                brush: PaintBrush::Solid(color),
            });
        }
    }
    paint_background_images_for_style(
        root,
        style,
        PaintShape::Rect(canvas),
        builder,
        Some(canvas),
        None,
    );
    if !fixed {
        builder.commands.push(DisplayCommand::PopLayer);
        return;
    }
    let mut group = vec![isolated_group()];
    if let Some(color) = color {
        group.push(DisplayCommand::Fill {
            shape: PaintShape::Rect(CssRect::new(
                0.0,
                0.0,
                builder.viewport_w,
                builder.viewport_h,
            )),
            brush: PaintBrush::Solid(color),
        });
    }
    group.extend(builder.fixed_under.drain(fixed_start..));
    group.push(DisplayCommand::PopLayer);
    builder.fixed_under.extend(group);
}

/// CSS Compositing 1 #ltblendmodegt.
fn blend_mode(value: &str) -> BlendMode {
    match value.trim().to_ascii_lowercase().as_str() {
        "multiply" => BlendMode::Multiply,
        "screen" => BlendMode::Screen,
        "overlay" => BlendMode::Overlay,
        "darken" => BlendMode::Darken,
        "lighten" => BlendMode::Lighten,
        "color-dodge" => BlendMode::ColorDodge,
        "color-burn" => BlendMode::ColorBurn,
        "hard-light" => BlendMode::HardLight,
        "soft-light" => BlendMode::SoftLight,
        "difference" => BlendMode::Difference,
        "exclusion" => BlendMode::Exclusion,
        "hue" => BlendMode::Hue,
        "saturation" => BlendMode::Saturation,
        "color" => BlendMode::Color,
        "luminosity" => BlendMode::Luminosity,
        "plus-lighter" => BlendMode::PlusLighter,
        _ => BlendMode::Normal,
    }
}

/// Return a finite rectangle covering all paintable fragment borders. The
/// fragment clip is applied while finding the extent, so intentionally huge
/// overflow-hidden probes do not turn an unbounded display-list clip into a
/// huge raster path. The viewport compositor still supplies the final screen
/// clip; this extent only replaces CSS's conceptual unbounded axis.
fn paint_extent(root: &Frag, fixed: &[Frag], top_layer: &[TopFrag], flow_bottom: f32) -> CssRect {
    let mut bounds = (
        0.0_f32,
        0.0_f32,
        1.0_f32,
        flow_bottom.max(root.max_bottom()).max(1.0),
    );

    fn visit(fragment: &Frag, bounds: &mut (f32, f32, f32, f32)) {
        let (mut x0, mut y0, mut x1, mut y1) = (
            fragment.x,
            fragment.y,
            fragment.x + fragment.w,
            fragment.y + fragment.h,
        );
        if let Some(clip) = fragment.clip {
            if clip.x0.is_finite() {
                x0 = x0.max(clip.x0);
            }
            if clip.y0.is_finite() {
                y0 = y0.max(clip.y0);
            }
            if clip.x1.is_finite() {
                x1 = x1.min(clip.x1);
            }
            if clip.y1.is_finite() {
                y1 = y1.min(clip.y1);
            }
        }
        if x0.is_finite()
            && y0.is_finite()
            && x1.is_finite()
            && y1.is_finite()
            && x1 > x0
            && y1 > y0
        {
            bounds.0 = bounds.0.min(x0);
            bounds.1 = bounds.1.min(y0);
            bounds.2 = bounds.2.max(x1);
            bounds.3 = bounds.3.max(y1);
        }
        for child in &fragment.children {
            visit(child, bounds);
        }
    }

    visit(root, &mut bounds);
    for fragment in fixed {
        visit(fragment, &mut bounds);
    }
    for top in top_layer {
        visit(&top.fragment, &mut bounds);
    }
    CssRect::new(
        bounds.0,
        bounds.1,
        (bounds.2 - bounds.0).max(1.0),
        (bounds.3 - bounds.1).max(1.0),
    )
}

fn function_body(value: &str) -> Option<&str> {
    let open = value.find('(')?;
    let close = value.rfind(')')?;
    (close > open).then_some(&value[open + 1..close])
}

/// The URL of a value that is exactly one `<url>`, with CSS escapes resolved
/// (see [`crate::dom::css_url_prefix`]).
fn css_url(value: &str) -> Option<String> {
    crate::dom::css_url_prefix(value).and_then(|(url, rest)| rest.trim().is_empty().then_some(url))
}

/// Split a computed list on top-level `separator`s. Separators and
/// parentheses inside CSS strings (a quoted SVG data URL) are not structural.
fn split_top_level(value: &str, separator: char) -> Vec<&str> {
    crate::dom::split_top_level(value, separator)
}

fn split_ws(value: &str) -> Vec<&str> {
    let mut result = Vec::new();
    let mut depth = 0i32;
    let mut start = None;
    for (index, ch) in value.char_indices() {
        let boundary = depth == 0 && ch.is_whitespace();
        match ch {
            '(' => depth += 1,
            ')' => depth -= 1,
            _ => {}
        }
        if boundary {
            if let Some(begin) = start.take() {
                result.push(&value[begin..index]);
            }
        } else if start.is_none() {
            start = Some(index);
        }
    }
    if let Some(begin) = start {
        result.push(&value[begin..]);
    }
    result
}

/// What a paint-time CSS length resolves against: the element's font units
/// and the viewport (CSS Values 4 #relative-lengths). Computed values keep
/// their authored units, so `em`, `rem`, `vw` or `calc()` must not be read
/// as if every length were `px`.
#[derive(Clone, Copy)]
pub(super) struct LengthBasis {
    units: Units,
    viewport: Vp,
}

impl LengthBasis {
    pub(super) fn of(dom: &Dom, node: NodeId, viewport: Vp) -> Self {
        Self {
            units: if node == NO_NODE {
                Units::default()
            } else {
                Units::used(dom, node)
            },
            viewport,
        }
    }

    #[cfg(test)]
    fn fixed() -> Self {
        Self {
            units: Units::default(),
            viewport: Vp { w: 800.0, h: 600.0 },
        }
    }

    /// A `<length-percentage>`, its percentages taken of `basis`.
    fn resolve(self, value: &str, basis: f32) -> Option<f32> {
        Len::parse(value.trim(), self.units, self.viewport)?.resolve(Some(basis))
    }
}

impl PaintColor {
    pub fn parse_css(value: &str) -> Option<Self> {
        let value = value.trim();
        if let Some(resolved) = crate::relative_color::resolve(value) {
            return Self::parse_css(&resolved?);
        }
        if value.eq_ignore_ascii_case("transparent") {
            return Some(Self::Rgba(0, 0, 0, 0));
        }
        // Added by CSS Color 4 after the CSS3/SVG named-color table used by
        // svgtypes.
        if value.eq_ignore_ascii_case("rebeccapurple") {
            return Some(Self::Rgba(102, 51, 153, 255));
        }
        if let Ok(color) = svgtypes::Color::from_str(value) {
            return Some(Self::Rgba(color.red, color.green, color.blue, color.alpha));
        }
        // CSS Color 4 #css-system-colors (and #deprecated-system-colors): a
        // <color> whose value is the UA's own. Computed values carry the
        // element's color scheme's (or the terminal's) color; without an
        // element this is the light scheme's.
        if let Some(system) = crate::dom::color_scheme::system_color(
            value,
            crate::dom::color_scheme::ColorScheme::Light,
        ) {
            return Self::parse_css(system);
        }
        parse_modern_rgb(value)
            .or_else(|| parse_hsl(value))
            .or_else(|| parse_perceptual_or_p3(value))
    }

    pub fn is_transparent(self) -> bool {
        matches!(self, Self::Rgba(_, _, _, 0))
    }
}

/// CSS Color 4 #color-function (every predefined space), #the-hwb-notation,
/// #specifying-lab-lch and #specifying-oklab-oklch, using the local 2026-09-06
/// CSSWG snapshot (81c27f686901). Display P3 uses D65; Lab uses D50, so the
/// conversion includes Bradford white-point adaptation. Keep source components
/// unclipped until actual-value conversion to our sRGB paint surface.
fn parse_perceptual_or_p3(value: &str) -> Option<PaintColor> {
    use color::ColorSpaceTag::{Hwb, Lab, Lch, Oklab, Oklch};
    let origin = color::parse_color(value).ok()?;
    let function = value.get(..value.find('(')?)?.trim().to_ascii_lowercase();
    // The modern rgb() and hsl() syntax, which (unlike the legacy comma
    // syntax) accepts `none` for a missing component (CSS Color 4
    // #rgb-functions, #the-hsl-notation, #missing): the forms the plain
    // parsers above leave to this one.
    let modern = !function_body(value).is_some_and(|body| body.contains(','));
    let supported = match function.as_str() {
        "color" => true,
        "hwb" => origin.cs == Hwb,
        "rgb" | "rgba" => modern && origin.cs == color::ColorSpaceTag::Srgb,
        "hsl" | "hsla" => modern && origin.cs == color::ColorSpaceTag::Hsl,
        _ => matches!(origin.cs, Lab | Lch | Oklab | Oklch),
    };
    if !supported
        || !origin
            .components
            .iter()
            .all(|component| component.is_finite())
    {
        return None;
    }
    let alpha = origin.components[3];
    // Perceptual lightness endpoints display as black/white regardless of
    // chroma. Lab/LCH use [0,100], Oklab/OkLCh [0,1] (CSS Color 4 §9).
    let lightness_max = match origin.cs {
        Lab | Lch => Some(100.0),
        Oklab | Oklch => Some(1.0),
        _ => None,
    };
    let rgba = if lightness_max.is_some() && origin.components[0] <= 0.0 {
        [0.0, 0.0, 0.0, alpha]
    } else if lightness_max.is_some_and(|max| origin.components[0] >= max) {
        [1.0, 1.0, 1.0, alpha]
    } else {
        gamut_map_to_srgb(origin)?
    };
    let [r, g, b, a] = rgba.map(|v| (v.clamp(0.0, 1.0) * 255.0).round() as u8);
    Some(PaintColor::Rgba(r, g, b, a))
}

/// CSS Color 4 #pseudo-binsearch: binary search with local MINDE. A simple
/// RGB channel clamp would distort out-of-gamut colors; reduce OkLCh chroma
/// while keeping lightness/hue, allowing a just-noticeable clipping delta.
fn gamut_map_to_srgb(origin: color::DynamicColor) -> Option<[f32; 4]> {
    use color::{ColorSpaceTag, DynamicColor};
    let in_gamut = |rgb: DynamicColor| rgb.components[..3].iter().all(|v| (0.0..=1.0).contains(v));
    let delta = |one: DynamicColor, two: DynamicColor| {
        let one = one.convert(ColorSpaceTag::Oklab).components;
        let two = two.convert(ColorSpaceTag::Oklab).components;
        ((one[0] - two[0]).powi(2) + (one[1] - two[1]).powi(2) + (one[2] - two[2]).powi(2)).sqrt()
    };
    let rgb = origin.convert(ColorSpaceTag::Srgb);
    if in_gamut(rgb) {
        return Some(rgb.components);
    }
    // Clear missing-component flags after resolving `none` to zero; those
    // flags are for interpolation, not the actual-value gamut search.
    let mut current = DynamicColor::from_alpha_color(origin.to_alpha_color::<color::Oklch>());
    if !current.components.iter().all(|v| v.is_finite()) {
        return None;
    }
    let [lightness, chroma, _, alpha] = current.components;
    if lightness >= 1.0 {
        return Some([1.0, 1.0, 1.0, alpha]);
    }
    if lightness <= 0.0 {
        return Some([0.0, 0.0, 0.0, alpha]);
    }
    const JND: f32 = 0.02;
    const EPSILON: f32 = 0.0001;
    let mut clipped = rgb.clip();
    if delta(clipped, current) < JND {
        return Some(clipped.components);
    }
    let (mut min, mut max) = (0.0, chroma);
    let mut min_in_gamut = true;
    while max - min > EPSILON {
        let chroma = min + (max - min) / 2.0;
        // Extremely large finite coordinates can exhaust f32 precision.
        if chroma <= min || chroma >= max {
            break;
        }
        current.components[1] = chroma;
        let rgb = current.convert(ColorSpaceTag::Srgb);
        if min_in_gamut && in_gamut(rgb) {
            min = chroma;
            continue;
        }
        clipped = rgb.clip();
        let error = delta(clipped, current);
        if error < JND {
            if JND - error < EPSILON {
                return Some(clipped.components);
            }
            min_in_gamut = false;
            min = chroma;
        } else {
            max = chroma;
        }
    }
    Some(clipped.components)
}

fn parse_modern_rgb(value: &str) -> Option<PaintColor> {
    let body = function_body(value)?;
    let name = value[..value.find('(')?].trim().to_ascii_lowercase();
    if !matches!(name.as_str(), "rgb" | "rgba") || body.contains(',') {
        return None;
    }
    let (rgb, alpha) = body
        .split_once('/')
        .map_or((body, None), |(rgb, a)| (rgb, Some(a)));
    let components = split_ws(rgb);
    if components.len() != 3 {
        return None;
    }
    let channel = |value: &str| {
        value
            .strip_suffix('%')
            .and_then(|v| v.trim().parse::<f32>().ok())
            .map(|v| v * 2.55)
            .or_else(|| value.parse::<f32>().ok())
            .map(|v| v.clamp(0.0, 255.0).round() as u8)
    };
    Some(PaintColor::Rgba(
        channel(components[0])?,
        channel(components[1])?,
        channel(components[2])?,
        alpha.and_then(alpha_byte).unwrap_or(255),
    ))
}

fn parse_hsl(value: &str) -> Option<PaintColor> {
    let body = function_body(value)?;
    let name = value[..value.find('(')?].trim().to_ascii_lowercase();
    if !matches!(name.as_str(), "hsl" | "hsla") || body.contains(',') {
        return None;
    }
    let (hsl, alpha) = body
        .split_once('/')
        .map_or((body, None), |(hsl, a)| (hsl, Some(a)));
    let parts = split_ws(hsl);
    if parts.len() != 3 {
        return None;
    }
    let h = parts[0]
        .trim_end_matches("deg")
        .parse::<f32>()
        .ok()?
        .rem_euclid(360.0)
        / 360.0;
    let s = parts[1]
        .strip_suffix('%')?
        .parse::<f32>()
        .ok()?
        .clamp(0.0, 100.0)
        / 100.0;
    let l = parts[2]
        .strip_suffix('%')?
        .parse::<f32>()
        .ok()?
        .clamp(0.0, 100.0)
        / 100.0;
    let q = if l < 0.5 {
        l * (1.0 + s)
    } else {
        l + s - l * s
    };
    let p = 2.0 * l - q;
    let hue = |mut t: f32| {
        t = t.rem_euclid(1.0);
        if t < 1.0 / 6.0 {
            p + (q - p) * 6.0 * t
        } else if t < 0.5 {
            q
        } else if t < 2.0 / 3.0 {
            p + (q - p) * (2.0 / 3.0 - t) * 6.0
        } else {
            p
        }
    };
    Some(PaintColor::Rgba(
        (hue(h + 1.0 / 3.0) * 255.0).round() as u8,
        (hue(h) * 255.0).round() as u8,
        (hue(h - 1.0 / 3.0) * 255.0).round() as u8,
        alpha.and_then(alpha_byte).unwrap_or(255),
    ))
}

fn alpha_byte(value: &str) -> Option<u8> {
    value
        .trim()
        .strip_suffix('%')
        .and_then(|v| v.trim().parse::<f32>().ok())
        .map(|v| v / 100.0)
        .or_else(|| value.trim().parse::<f32>().ok())
        .map(|v| (v.clamp(0.0, 1.0) * 255.0).round() as u8)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn floated_navigation_background_stays_behind_its_contents() {
        let (_, layout) = render_fixture(
            r#"<!doctype html><style>
            body{margin:0} nav{position:relative;min-height:76px;transform:translate3d(0,0,0);background:#123456}
            .container:before,.container:after{display:table;content:' '}
            .container:after{clear:both}.left{float:left;height:76px;width:300px}
            .right{float:right;height:76px;width:100px}
            </style><nav><div class=container><div class=left>Menu</div><div class=right>Play</div></div></nav>"#,
        );
        let rect = layout
            .paint
            .primitives
            .iter()
            .find_map(|command| match command {
                DisplayCommand::Fill {
                    shape: PaintShape::Rect(rect),
                    brush: PaintBrush::Solid(PaintColor::Rgba(18, 52, 86, 255)),
                } => Some(rect),
                _ => None,
            })
            .expect("navigation background");
        assert_eq!((rect.y, rect.height), (0., 76.));
    }

    #[test]
    fn flex_before_background_paints_below_positioned_items() {
        for display in ["flex", "grid"] {
            for (pseudo, order, expected) in [
                ("before", 0, [0, 255, 0]),
                ("after", 0, [0, 0, 0]),
                ("before", -1, [0, 0, 0]),
                ("after", 1, [0, 255, 0]),
            ] {
                let (_, layout) = render_fixture(&format!(
                    r#"<!doctype html><style>
                body{{margin:0;background:white}}.bar{{position:fixed;bottom:0;left:0;width:100%;z-index:20}}
                .items{{display:{display}}}.items::{pseudo}{{content:'';position:absolute;bottom:0;left:0;right:0;height:29px;background:black}}
                .item{{position:relative;width:100px;height:58px;background:lime;transform:translateY(0);order:{order}}}
                </style><div class=bar><div class=items><div class=item></div></div></div>"#
                ));
                let pixels =
                    crate::render::headless::render_paint(&layout.paint, CssSize::new(800., 600.))
                        .unwrap()
                        .pixels;
                assert_eq!(
                    &pixels[(590 * 800 + 50) * 4..(590 * 800 + 50) * 4 + 3],
                    expected,
                    "{display} ::{pseudo} order:{order}"
                );
            }
        }
    }

    #[test]
    fn generated_flex_item_keeps_order_basis_and_alignment() {
        // CSS Pseudo 4 #generated-content and Flexbox #flex-items: an
        // in-flow ::after is a fully styleable flex item.
        let pixel = render_pixels(
            r#"<!doctype html><style>
            body{margin:0;background:white}
            .items{display:flex;align-items:flex-start;gap:4px;width:100px;height:24px}
            .items::after{
                content:"";order:-1;flex:0 0 24px;align-self:flex-end;
                width:8px;height:8px;background:red
            }
            .items span{flex:none;width:10px;height:10px;background:lime}
            </style><div class=items><span></span></div>"#,
        );
        assert_eq!(pixel(20, 20), [255, 0, 0], "pseudo occupies its flex basis");
        assert_eq!(pixel(20, 4), [255, 255, 255], "pseudo aligns to flex-end");
        assert_eq!(pixel(32, 4), [0, 255, 0], "pseudo precedes the DOM child");
    }

    #[test]
    fn generated_item_order_interleaves_with_positioned_pseudo() {
        // CSS Display 3 #order-property: the in-flow pseudo has order -1,
        // and its out-of-flow sibling acts as order 0 for painting.
        for display in ["flex", "grid"] {
            let html = format!(
                r#"<!doctype html><style>
                body{{margin:0;background:white}}
                .items{{
                    display:{display};position:relative;width:100px;height:48px;
                    grid-auto-flow:column;grid-auto-columns:30px;grid-auto-rows:20px
                }}
                .items::before{{
                    content:"";position:absolute;top:0;left:0;order:-2;
                    width:30px;height:20px;background:blue;transform:translateY(0)
                }}
                .items::after{{
                    content:"";position:relative;order:-1;
                    width:30px;height:20px;background:red;transform:translateY(0)
                }}
                .items span{{width:20px;height:20px;background:lime}}
                </style><div class=items><span></span></div>"#
            );
            let pixel = render_pixels(&html);
            assert_eq!(pixel(10, 10), [0, 0, 255], "{display} painting order");
            assert_eq!(pixel(35, 10), [0, 255, 0], "{display} item order");
        }
    }

    /// The pixels of a fixture rendered at 800x600, as RGB triples.
    fn render_pixels(html: &str) -> impl Fn(usize, usize) -> [u8; 3] {
        let (_, layout) = render_fixture(html);
        let pixels = crate::render::headless::render_paint(&layout.paint, CssSize::new(800., 600.))
            .unwrap()
            .pixels;
        move |x, y| {
            let at = (y * 800 + x) * 4;
            [pixels[at], pixels[at + 1], pixels[at + 2]]
        }
    }

    #[test]
    fn fieldset_paints_a_static_opening_and_centers_the_start_border() {
        let pixel = render_pixels(
            r#"<!doctype html><style>
            html,body {margin:0; background:white}
            fieldset,legend {margin:0; padding:0}
            fieldset {width:100px; height:70px; border:0; border-top:10px solid red; background:lime}
            legend {width:40px; height:20px; position:relative; left:30px; transform:translateX(5px)}
            </style><fieldset><legend></legend></fieldset>"#,
        );
        assert_eq!(pixel(50, 2), [255; 3]);
        assert_eq!(pixel(20, 8), [0, 255, 0]);
        assert_eq!(pixel(50, 8), [255, 0, 0]);
        assert_eq!(pixel(50, 17), [0, 255, 0]);
    }

    #[test]
    fn fieldset_clips_side_borders_and_images_in_the_legend_gap() {
        let pixel = render_pixels(
            r#"<!doctype html><style>
            html,body {margin:0; background:white}
            fieldset,legend {margin:0; padding:0}
            fieldset {width:100px; height:70px; border:0; border-left:20px solid red}
            legend {width:20px; height:20px; margin-left:-20px; transform:rotate(45deg)}
            </style><fieldset><legend></legend></fieldset>"#,
        );
        assert_eq!(pixel(10, 15), [255; 3]);
        assert_eq!(pixel(10, 25), [255, 0, 0]);
        let pixel = render_pixels(
            r#"<!doctype html><style>
            html,body {margin:0; background:white}
            fieldset,legend {margin:0; padding:0}
            fieldset {width:100px; height:80px; border:10px solid black;
              border-image:linear-gradient(red,red) 10}
            legend {width:40px; height:5px}
            </style><fieldset><legend></legend></fieldset>"#,
        );
        assert_eq!(pixel(16, 2), [255; 3]);
        assert_eq!(pixel(60, 2), [255, 0, 0]);
    }

    fn render_form_fixture(html: &str) -> (Dom, crate::layout2::GraphicalLayout) {
        let dom = Dom::parse_document(html);
        let base = Url::parse("https://example.test/").unwrap();
        let (forms, controls) = crate::http::extract_forms_arena(&dom, &base, None);
        let layout = crate::layout2::lay_out_graphical(
            &dom,
            &base,
            crate::layout2::Viewport::new(800., 600.),
            &forms,
            &controls,
            &Default::default(),
        );
        (dom, layout)
    }

    /// Like `render_pixels`, with the document's form controls extracted.
    fn render_form_pixels(html: &str) -> impl Fn(usize, usize) -> [u8; 3] {
        let (_, layout) = render_form_fixture(html);
        let pixels = crate::render::headless::render_paint(&layout.paint, CssSize::new(800., 600.))
            .unwrap()
            .pixels;
        move |x, y| {
            let at = (y * 800 + x) * 4;
            [pixels[at], pixels[at + 1], pixels[at + 2]]
        }
    }

    /// The runs of pixels matching `ink` along a row or column, as
    /// half-open ranges.
    fn ink_runs(points: impl Iterator<Item = (usize, bool)>) -> Vec<(usize, usize)> {
        let mut runs: Vec<(usize, usize)> = Vec::new();
        let mut open = None;
        for (position, inked) in points {
            match (inked, open) {
                (true, None) => open = Some(position),
                (false, Some(start)) => {
                    runs.push((start, position));
                    open = None;
                }
                _ => {}
            }
        }
        if let Some(start) = open {
            runs.push((start, usize::MAX));
        }
        runs
    }

    #[test]
    fn automatic_outline_paints_a_rounded_band_at_the_ua_width() {
        // CSS UI 4 #outline-style: outline-width is ignored for an automatic
        // outline. #outline-props still makes the outline follow border-radius.
        let pixel = render_form_pixels(
            r#"<!doctype html><body style="margin:0;padding:24px;background:white">
               <select style="display:block;width:100px;height:36px;margin:0;
                              appearance:none;border:0;border-radius:8px;
                              outline:auto;outline-color:#ff5500;outline-width:0">
                 <option>Choice</option>
               </select></body>"#,
        );
        assert_eq!(pixel(74, 23), [255, 85, 0]);
        assert_eq!(pixel(74, 21), [255, 255, 255]);
        assert_eq!(pixel(24, 23), [255, 255, 255]);
    }

    #[test]
    fn a_focused_select_paints_the_authored_rounded_border_and_shadow() {
        // Selectors 4 #the-focus-pseudo and CSS Backgrounds 3 #shadow-shape:
        // a rounded select's author focus ring and glow follow its border box.
        // HTML's UA focus-visible outline is suppressed by outline:none.
        let mut dom = Dom::parse_document(
            r#"<!doctype html><style>
               body { margin:0; padding:30px; background:#081018 }
               select { appearance:none; width:140px; height:38px;
                        border:1px solid #374553; border-radius:9px;
                        background:#0b1520; color:white; outline:none }
               select:focus { border-color:#00f0ff;
                              box-shadow:0 0 0 1px #00f0ff, 0 0 18px rgba(0,240,255,.25) }
               </style><select id=target><option>Banana</option></select>"#,
        );
        let target = dom.get_by_id("target").unwrap();
        let base = Url::parse("https://example.test/").unwrap();
        let viewport = crate::layout2::Viewport::new(240., 140.);
        let paint = |dom: &Dom| {
            let (forms, controls) = crate::http::extract_forms_arena(dom, &base, None);
            crate::layout2::lay_out_graphical(
                dom,
                &base,
                viewport,
                &forms,
                &controls,
                &Default::default(),
            )
        };
        let idle = paint(&dom);
        dom.set_focused_area(dom.document(), Some(target));
        let focused = paint(&dom);
        let bounds = focused.boxes.get(&target).expect("select border box");
        assert_eq!(idle.boxes.get(&target), Some(bounds));
        assert_eq!(
            focused
                .paint
                .primitives
                .iter()
                .filter(|command| matches!(
                    command,
                    DisplayCommand::Shadow {
                        shape: PaintShape::RoundedRect { .. },
                        ..
                    }
                ))
                .count(),
            2
        );
        let raster = |layout: &crate::layout2::GraphicalLayout| {
            crate::render::headless::render_paint(&layout.paint, CssSize::new(240., 140.))
                .unwrap()
                .pixels
        };
        let (idle, focused) = (raster(&idle), raster(&focused));
        let x = bounds.left.round() as usize;
        let y = bounds.top.round() as usize;
        let middle = x + bounds.width.round() as usize / 2;
        let green = |pixels: &[u8], x, y| pixels[(y * 240 + x) * 4 + 1];
        assert!(green(&focused, middle, y) > 220, "cyan border");
        assert!(green(&focused, x, y) < 110, "rounded corner");
        assert!(
            green(&focused, middle, y - 5) > green(&idle, middle, y - 5) + 8,
            "blurred focus glow outside the border box"
        );
    }

    #[test]
    fn checkbox_and_radio_widgets_fill_their_content_box() {
        // HTML Rendering #the-input-element-as-a-checkbox-and-radio-button-widgets
        // and CSS UI 4 #widget-accent / #appearance-switching: authored
        // width and height size the widget (beyond the line height that
        // clips a text label), a checked widget paints its accent color, and
        // `appearance: none` leaves only the CSS box.
        let pixel = render_form_pixels(
            r#"<!doctype html><body style="margin:0;background:white">
            <div style="padding:10px"><input type=checkbox
            style="margin:0 22px 0 0;width:28px;height:28px;vertical-align:top"><input type=checkbox checked
            style="margin:0 22px 0 0;width:28px;height:28px;vertical-align:top;accent-color:#00a000"><input
            type=radio checked style="margin:0 22px 0 0;width:28px;height:28px;vertical-align:top"><input
            type=checkbox style="margin:0;width:28px;height:28px;vertical-align:top;appearance:none"></div>"#,
        );
        let white = |x, y| pixel(x, y).iter().all(|&c| c > 240);
        let gray = |x, y| {
            let [r, g, b] = pixel(x, y);
            r < 200 && r.abs_diff(g) < 12 && g.abs_diff(b) < 12
        };
        // The unchecked box's 2px (28 / 13) edge sits on its content box.
        let edges = ink_runs((0..50).map(|x| (x, gray(x, 24))));
        assert_eq!(edges.len(), 2, "{edges:?}");
        assert!(
            edges[0].0.abs_diff(10) <= 1 && edges[1].1.abs_diff(38) <= 1,
            "{edges:?}"
        );
        assert!(
            white(24, 24) && white(24, 13),
            "an unchecked box is field-colored"
        );
        // The checked box fills with its accent and draws a contrasting mark.
        let [r, g, b] = pixel(64, 14);
        assert!(g > 120 && r < 60 && b < 60, "accent fill {:?}", [r, g, b]);
        assert!((60..88).any(|x| white(x, 27)), "white check mark");
        // The checked radio: accent ring, field gap, accent dot.
        let blue = |x, y| {
            let [r, g, b] = pixel(x, y);
            b > 150 && r < 60 && g < 160
        };
        assert!(
            blue(124, 24) && white(114, 24) && blue(111, 24),
            "radio ring and dot"
        );
        assert!(white(124, 11) || blue(124, 11), "the radio is round");
        assert!(white(111, 11), "outside the radio's circle");
        // appearance: none paints nothing for the widget.
        assert!((160..188).all(|x| white(x, 24)), "no native widget");
    }

    #[test]
    fn checkbox_switch_paints_thumb_at_inline_end_with_author_size_and_accent() {
        let pixel = render_form_pixels(
            r#"<!doctype html><style>
            input{position:absolute;margin:0;padding:0;border:none;left:10px;top:10px;
            width:60px;height:24px;accent-color:#0044aa}
            .v{width:24px;height:60px;writing-mode:vertical-rl}
            </style><body style="margin:0;background:white">
            <input type=checkbox switch checked>
            <input type=checkbox switch checked dir=rtl style="top:50px">
            <input type=checkbox switch checked class=v style="left:100px">
            <input type=checkbox switch checked class=v dir=rtl style="left:150px">
            <input type=checkbox switch checked class=v style="left:200px;writing-mode:sideways-lr">
            <input type=checkbox switch checked style="left:260px;appearance:none">
            <input type=checkbox data-trust-indeterminate style="left:350px;width:24px">
            <input type=checkbox switch data-trust-indeterminate style="left:400px">"#,
        );
        let light = |x, y| pixel(x, y).iter().all(|&c| c > 230);
        for (thumb, end) in [
            ((58, 22), (22, 22)),
            ((22, 62), (58, 62)),
            ((112, 58), (112, 22)),
            ((162, 22), (162, 58)),
            ((212, 22), (212, 58)),
        ] {
            assert!(light(thumb.0, thumb.1), "thumb {thumb:?}");
            let [r, g, b] = pixel(end.0, end.1);
            assert!(b > 145 && r < 20 && g < 90, "track {end:?}: {r},{g},{b}");
        }
        assert!((260..320).all(|x| light(x, 22)), "appearance none");
        assert!(light(362, 22) && !light(362, 16), "mixed check mark");
        assert!(
            light(412, 22) && !light(448, 22),
            "off regardless of mixed state"
        );
    }

    #[test]
    fn checkbox_switch_natural_sizes_follow_inline_axis_and_keep_form_semantics() {
        let (dom, layout) = render_form_fixture(
            "<!doctype html><form><input type=checkbox switch name=off id=x style='font-size:18px'>
             <input type=checkbox switch checked name=on id=y style='font-size:18px;writing-mode:vertical-lr'></form>",
        );
        for (id, size) in [("x", (36., 18.)), ("y", (18., 36.))] {
            let rect = layout.boxes[&dom.get_by_id(id).unwrap()];
            assert_eq!((rect.width, rect.height), size, "{id}");
        }
        let (forms, _) = crate::http::extract_forms_arena(
            &dom,
            &Url::parse("https://example.test/").unwrap(),
            None,
        );
        let form = &forms[0];
        assert_eq!(form.encode(None), "on=on");
        assert_eq!(form.fields[0].row_label(), "[off] off");
        assert_eq!(form.fields[1].row_label(), "[on ] on");
    }

    #[test]
    fn gauge_boxes_honor_em_axes_sizing_and_fallback_suppression() {
        for display in ["block", "flex", "grid"] {
            let (dom, layout) = render_fixture(&format!(
                "<!doctype html><style>
                 progress,meter{{font-size:20px}} #v{{writing-mode:vertical-rl}}
                 #s{{width:50%;max-width:130px;min-height:30px;padding:4px;box-sizing:border-box}}
                </style><div style='display:{display};width:600px'>
                <progress id=p>NOFALLBACK</progress><meter id=m></meter>
                <progress id=v></progress><meter id=s></meter></div>"
            ));
            for (id, expected) in [
                ("p", (200., 20.)),
                ("m", (100., 20.)),
                ("v", (20., 200.)),
                ("s", (130., 30.)),
            ] {
                let rect = layout.boxes[&dom.get_by_id(id).unwrap()];
                assert_eq!((rect.width, rect.height), expected, "{display} #{id}");
            }
            assert!(!layout.paint.primitives.iter().any(|c| matches!(c, DisplayCommand::RangeControl{..}) || matches!(c, DisplayCommand::GlyphRun{shaped,..} if shaped.text.contains("NOFALLBACK"))));
        }
    }

    #[test]
    fn native_gauge_paints_fill_from_inline_start_with_css_and_thresholds() {
        let pixel = render_pixels(
            r#"<!doctype html><body style="margin:0;background:white"><style>
        progress,meter{display:block;width:100px;height:20px;accent-color:#00f}
        .v{writing-mode:vertical-rl;width:20px;height:100px}
        </style><progress value=.25></progress><progress dir=rtl value=.25></progress>
        <progress></progress><progress value=invalid></progress>
        <progress style="appearance:none"></progress>
        <progress style="background:lime" value=1></progress>
        <meter value=.75></meter>
        <meter value=.75 low=.25 high=.5 optimum=.5></meter>
        <meter value=.75 low=.25 high=.5 optimum=0></meter>
        <progress dir=rtl value=.25 class=v></progress>"#,
        );
        let blue = [0, 0, 255];
        assert_eq!(pixel(10, 10), blue);
        assert_ne!(pixel(40, 10), blue);
        assert_eq!(pixel(90, 30), blue);
        assert_ne!(pixel(60, 30), blue);
        assert_eq!(pixel(20, 50), blue);
        assert_ne!(pixel(35, 50), blue);
        assert_ne!(pixel(20, 70), blue);
        assert_eq!(pixel(30, 90), [255; 3]);
        assert_eq!(pixel(30, 110), [0, 255, 0]);
        let colors = [130, 150, 170].map(|y| pixel(20, y));
        assert_eq!(colors, [[22, 148, 81], [210, 133, 0], [204, 54, 40]]);
        assert_ne!(pixel(10, 200), blue);
        assert_eq!(pixel(10, 270), blue);
    }

    #[test]
    fn dotted_borders_paint_a_dot_every_two_widths() {
        // CSS Backgrounds 3 #border-style: dotted is "a series of round
        // dots". Each dot used to be a zero-length dash with round caps,
        // which the stroker drops, so only a few stray dots survived.
        let pixel = render_pixels(
            r#"<!doctype html><body style="margin:0;background:white">
            <div style="margin:10px;width:300px;height:20px;border-bottom:4px dotted #00f"></div>
            <div style="margin:10px;width:300px;height:20px;border-bottom:2px dotted #00f"></div>
            <div style="margin:10px;width:100px;height:40px;border:1px dotted #00f"></div>"#,
        );
        let blue = |x: usize, y: usize| {
            let [r, _, b] = pixel(x, y);
            b > 200 && r < 160
        };
        // 4px round dots from x = 12 to 308, 8px apart.
        let dots = ink_runs((0..330).map(|x| (x, blue(x, 32))));
        assert_eq!(dots.len(), 38, "{dots:?}");
        for (index, (start, end)) in dots.iter().enumerate() {
            let center = (start + end) as f32 / 2.;
            assert!((center - (12. + 8. * index as f32)).abs() <= 1., "{dots:?}");
        }
        // 2px dots are whole-pixel squares with whole-pixel gaps.
        let dots = ink_runs((0..330).map(|x| (x, blue(x, 65))));
        assert!((74..=76).contains(&dots.len()), "{dots:?}");
        assert_eq!((dots[0].0, dots[dots.len() - 1].1), (10, 310));
        for pair in dots.windows(2) {
            assert_eq!(pair[0].1 - pair[0].0, 2, "{dots:?}");
            assert!((2..=3).contains(&(pair[1].0 - pair[0].1)), "{dots:?}");
        }
        // A 1px box alternates pixels along every side, a dot in each corner.
        let top = ink_runs((0..130).map(|x| (x, blue(x, 76))));
        let left = ink_runs((70..130).map(|y| (y, blue(10, y))));
        assert_eq!((top[0].0, top[top.len() - 1].1), (10, 112), "{top:?}");
        assert_eq!((left[0].0, left[left.len() - 1].1), (76, 118), "{left:?}");
        for runs in [&top, &left] {
            for pair in runs.windows(2) {
                assert_eq!(pair[0].1 - pair[0].0, 1, "{runs:?}");
                assert!((1..=2).contains(&(pair[1].0 - pair[0].1)), "{runs:?}");
            }
        }
    }

    #[test]
    fn dotted_outlines_and_mixed_corners_keep_their_dots() {
        // CSS UI 4 #outline-style: outline styles mean what border styles
        // do. Where a dotted side meets another style, the other side takes
        // the whole corner, as in Gecko, instead of leaving half of it bare.
        let pixel = render_pixels(
            r#"<!doctype html><body style="margin:0;background:white">
            <div style="position:absolute;left:20px;top:20px;width:200px;height:40px;
                outline:3px dotted #00f"></div>
            <div style="position:absolute;left:20px;top:100px;width:200px;height:40px;
                border:6px solid #f00;border-left:6px dotted #00f"></div>"#,
        );
        let blue = |x: usize, y: usize| {
            let [r, _, b] = pixel(x, y);
            b > 200 && r < 160
        };
        // The outline's top edge spans x = 17..223 at y = 17..20.
        let dots = ink_runs((0..240).map(|x| (x, blue(x, 18))));
        assert!((33..=35).contains(&dots.len()), "{dots:?}");
        for pair in dots.windows(2) {
            assert!(pair[1].0 - pair[0].0 <= 7, "{dots:?}");
        }
        // The top-left corner square (20..26, 100..106) is all red.
        for (x, y) in [(21, 101), (24, 104), (21, 105), (25, 101)] {
            assert_eq!(pixel(x, y), [255, 0, 0], "({x}, {y})");
        }
        // The dotted left side starts one gap below the corner square.
        let dots = ink_runs((100..160).map(|y| (y, blue(23, y))));
        assert!(dots.len() >= 3, "{dots:?}");
        assert!((112..=114).contains(&dots[0].0), "{dots:?}");
    }

    #[test]
    fn dotted_sides_carry_their_dots_around_rounded_corners() {
        // CSS Backgrounds 3 #corner-shaping: every style follows the curve
        // of the border. A dotted side taking a whole rounded corner, from a
        // thinner dotted side or from a side with no border, stopped where
        // the curve begins and the other side began after it, so the curve
        // was bare.
        let pixel = render_pixels(
            r#"<!doctype html><body style="margin:0;background:white">
            <div style="position:absolute;left:20px;top:20px;width:200px;height:120px;
                box-sizing:border-box;border:6px dotted #00f;border-top-width:3px;
                border-radius:40px"></div>
            <div style="position:absolute;left:300px;top:20px;width:200px;height:60px;
                box-sizing:border-box;border-bottom:4px dotted #00f;
                border-radius:12px"></div>"#,
        );
        let blue = |x: usize, y: usize| {
            let [r, _, b] = pixel(x, y);
            b > 200 && r < 160
        };
        let inked = |xs: std::ops::Range<usize>, ys: std::ops::Range<usize>| {
            xs.flat_map(|x| ys.clone().map(move |y| (x, y)))
                .filter(|&(x, y)| blue(x, y))
                .count()
        };
        // Both top corners, short of the left/right sides' straight runs
        // (from y = 60) and the top's (from x = 60 and to x = 180).
        let left = inked(20..57, 20..57);
        let right = inked(183..220, 20..57);
        assert!(left > 40 && right > 40, "{left} {right}");
        // Around the bottom side's curves, before its straight run.
        let left = inked(300..309, 66..80);
        let right = inked(491..500, 66..80);
        assert!(left > 4 && right > 4, "{left} {right}");
        // The dots stay within the band, off the padding box.
        assert_eq!(inked(42..56, 42..56), 0);
    }

    #[test]
    fn unequal_sides_follow_their_rounded_corners() {
        // CSS Backgrounds 3 #corner-shaping: every style follows the curve,
        // and #corner-transitions: a zero-width side leaves the whole corner
        // to the other. The sides used to be clipped one border width deep
        // into each corner, dropping the curve when the sides differed.
        let pixel = render_pixels(
            r#"<!doctype html><body style="margin:0;background:white">
            <div style="position:absolute;left:20px;top:20px;width:300px;height:60px;
                border-radius:0 50px 0 0;border:4px solid #000;border-bottom:none"></div>
            <div style="position:absolute;left:20px;top:120px;width:140px;height:80px;
                border-radius:30px;border:8px solid #000;border-bottom:none"></div>
            <div style="position:absolute;left:420px;top:20px;width:140px;height:80px;
                border-radius:40px;border:8px dashed #00f"></div>"#,
        );
        // Around the 50px corner, in the middle of the 4px ring.
        for (x, y) in [(314, 38), (308, 34)] {
            assert!(pixel(x, y)[0] < 60, "({x}, {y}) {:?}", pixel(x, y));
        }
        // Where the left side thins into the missing bottom side.
        assert!(pixel(41, 206)[0] < 100, "{:?}", pixel(41, 206));
        // A dashed side keeps to its curve: nothing in the cut-off corner
        // (420..432, 20..32), and dashes along the arc.
        for (x, y) in [(421, 21), (425, 25), (424, 22)] {
            assert_eq!(pixel(x, y), [255, 255, 255], "({x}, {y})");
        }
        let arc = (0..=90)
            .filter(|degrees| {
                let angle = (*degrees as f32).to_radians();
                let [r, _, b] = pixel(
                    (460. - 36. * angle.cos()) as usize,
                    (60. - 36. * angle.sin()) as usize,
                );
                b > 200 && r < 100
            })
            .count();
        assert!(arc > 30, "{arc}");
    }

    #[test]
    fn square_corners_stay_square_and_round_ones_keep_their_radii() {
        // CSS Backgrounds 3 #corner-shaping: a zero radius is a square
        // corner, and the padding edge's radius is the outer radius less the
        // border width. Uniform borders and outlines were stroked with round
        // joins (notching square corners), outlines grew a zero radius, and
        // a rounded border's stroke used the outer radius on its center line.
        let pixel = render_pixels(
            r#"<!doctype html><body style="margin:0;background:white">
            <div style="position:absolute;left:40px;top:40px;width:100px;height:60px;
                background:red;border:16px solid #00f"></div>
            <div style="position:absolute;left:240px;top:40px;width:100px;height:60px;
                background:red;outline:16px solid #00f"></div>
            <div style="position:absolute;left:20px;top:200px;width:100px;height:60px;
                background:red;border:10px solid #00f;border-radius:30px"></div>
            <div style="position:absolute;left:240px;top:200px;width:100px;height:60px;
                background:red;border-radius:20px;outline:6px solid #00f;outline-offset:4px"></div>"#,
        );
        for (x, y) in [(40, 40), (41, 41), (171, 40), (171, 131), (40, 131)] {
            assert_eq!(pixel(x, y), [0, 0, 255], "border ({x}, {y})");
        }
        for (x, y) in [(224, 24), (226, 26), (355, 24), (355, 115), (224, 115)] {
            assert_eq!(pixel(x, y), [0, 0, 255], "outline ({x}, {y})");
        }
        // The 30px corner's outer curve and its 20px padding curve, both
        // centered on (50, 230).
        assert_eq!(pixel(29, 209), [0, 0, 255]);
        assert_eq!(pixel(37, 217), [255, 0, 0]);
        // The outline's outer radius is 20 + 10 and its inner one 24, both
        // centered on (260, 220).
        assert_eq!(pixel(233, 193), [255, 255, 255]);
        assert_eq!(pixel(240, 200), [0, 0, 255]);
        assert_eq!(pixel(244, 204), [255, 255, 255]);
        assert_eq!(pixel(232, 220), [0, 0, 255]);
        assert_eq!(pixel(260, 191), [0, 0, 255]);
    }

    #[test]
    fn uniform_dashed_borders_keep_radii_under_half_their_width() {
        // CSS Backgrounds 3 #corner-shaping: every style follows the curve
        // of the border. With a radius of at most half the width the dash
        // stroke's center line has a square corner, whose mitered join
        // painted the rounded-off outer corner.
        let pixel = render_pixels(
            r#"<!doctype html><body style="margin:0;background:white">
            <div style="position:absolute;left:40px;top:40px;width:80px;height:50px;
                border:12px dashed #00f;border-radius:4px"></div>
            <div style="position:absolute;left:240px;top:40px;width:80px;height:50px;
                border:12px dashed #00f;border-radius:6px"></div>"#,
        );
        for left in [40, 240] {
            let (right, bottom) = (left + 103, 113);
            for (x, y) in [(left, 40), (right, 40), (right, bottom), (left, bottom)] {
                assert_eq!(pixel(x, y), [255, 255, 255], "({x}, {y})");
            }
            // The dash over the top-left corner still fills the ring up to
            // its curve.
            for (x, y) in [(left + 3, 41), (left + 1, 44), (left + 11, 51)] {
                assert_eq!(pixel(x, y), [0, 0, 255], "({x}, {y})");
            }
        }
    }

    #[test]
    fn outlines_draw_double_and_3d_styles_like_borders() {
        // CSS UI 4 #outline-style: <outline-line-style> takes the border
        // styles "with the same meaning". These used to be one solid stroke.
        let pixel = render_pixels(
            r#"<!doctype html><body style="margin:0;background:white">
            <div style="position:absolute;left:40px;top:40px;width:100px;height:60px;
                outline:8px ridge #50579c"></div>
            <div style="position:absolute;left:200px;top:40px;width:100px;height:60px;
                outline:8px groove #50579c"></div>
            <div style="position:absolute;left:360px;top:40px;width:100px;height:60px;
                outline:9px double #50579c"></div>
            <div style="position:absolute;left:520px;top:40px;width:100px;height:60px;
                outline:8px inset #50579c"></div>"#,
        );
        let (light, dark) = ([80, 87, 156], [53, 58, 104]);
        // Ridge: light outside and dark inside on the top and left, the
        // reverse on the bottom and right; groove the opposite.
        assert_eq!((pixel(33, 70), pixel(38, 70)), (light, dark));
        assert_eq!((pixel(70, 33), pixel(70, 38)), (light, dark));
        assert_eq!((pixel(141, 70), pixel(146, 70)), (light, dark));
        assert_eq!((pixel(70, 101), pixel(70, 106)), (light, dark));
        assert_eq!((pixel(193, 70), pixel(198, 70)), (dark, light));
        assert_eq!((pixel(301, 70), pixel(306, 70)), (dark, light));
        // Double: two 3px lines with a 3px gap between.
        assert_eq!(pixel(352, 70), light);
        assert_eq!(pixel(355, 70), [255, 255, 255]);
        assert_eq!(pixel(358, 70), light);
        // Inset: dark top and left, light bottom and right.
        assert_eq!((pixel(515, 70), pixel(624, 70)), (dark, light));
        assert_eq!((pixel(570, 35), pixel(570, 104)), (dark, light));
    }

    #[test]
    fn alike_sides_meet_without_a_seam_at_their_corner() {
        // Each side was clipped to its own half of a corner, so two
        // antialiased clips met on the diagonal and let the white
        // background show through between sides of one color.
        let pixel = render_pixels(
            r#"<!doctype html><body style="margin:0;background:black">
            <div style="position:absolute;left:20px;top:20px;width:60px;height:30px;
                background:white;border:7px outset #86866d"></div>
            <div style="position:absolute;left:140px;top:20px;width:60px;height:30px;
                background:white;border:solid #86866d;border-width:7px 5px 9px 6px"></div>
            <div style="position:absolute;left:260px;top:20px;width:60px;height:30px;
                background:white;border:9px double #86866d"></div>"#,
        );
        for offset in 0..7 {
            // The outset's light top and left, then its dark bottom and right.
            assert_eq!(pixel(20 + offset, 20 + offset), [134, 134, 109], "{offset}");
            assert_eq!(pixel(92 - offset, 63 - offset), [89, 89, 72], "{offset}");
        }
        for (x, y) in [
            (140, 20),
            (143, 23),
            (145, 24),
            (210, 21),
            (209, 64),
            (142, 64),
        ] {
            assert_eq!(pixel(x, y), [134, 134, 109], "({x}, {y})");
        }
        for offset in [0, 1, 7, 8] {
            assert_eq!(
                pixel(260 + offset, 20 + offset),
                [134, 134, 109],
                "{offset}"
            );
        }
    }

    #[test]
    fn collapsed_borders_paint_each_edge_once() {
        // CSS 2.2 §17.6.2: `table, td { border: 2px solid }` collapses to one
        // 2px border per grid edge, centered on the grid line. The table and
        // cell boxes paint no borders of their own (CSS Tables 3
        // #drawing-collapsed-borders-1/-2), so the resolved edges cover the
        // ring exactly once: the table's 1px half border plus the cell's.
        let (_, layout) = render_fixture(
            r#"<!doctype html><body style="margin:0;background:white">
            <table style="position:absolute;left:10px;top:10px;border-collapse:collapse;border:2px solid rgb(1,2,3)">
            <tr><td style="padding:0;width:20px;height:20px;border:2px solid rgb(1,2,3)"></td></tr></table>"#,
        );
        let edges: Vec<CssRect> = layout
            .paint
            .primitives
            .iter()
            .filter_map(|command| match command {
                DisplayCommand::Fill {
                    shape: PaintShape::Rect(rect),
                    brush: PaintBrush::Solid(PaintColor::Rgba(1, 2, 3, 255)),
                } => Some(*rect),
                _ => None,
            })
            .collect();
        assert_eq!(edges.len(), 4, "{edges:?}");
        assert!(
            edges.iter().all(|rect| rect.width.min(rect.height) == 2.),
            "{edges:?}"
        );
        let area: f32 = edges.iter().map(|rect| rect.width * rect.height).sum();
        assert_eq!(area, 24. * 24. - 20. * 20., "{edges:?}");
        assert_eq!(
            layout
                .paint
                .primitives
                .iter()
                .filter(|command| matches!(command, DisplayCommand::Fill { .. }))
                .count(),
            4
        );
    }

    #[test]
    fn collapsed_borders_draw_shared_rules_over_cell_backgrounds() {
        // CSS 2.2 §17.6.2: adjacent cells share one 1px rule, painted after
        // every cell background (Appendix E: "all table borders"); a
        // positioned cell, painted later, has the rules repainted over it.
        let pixel = render_pixels(
            r#"<!doctype html><body style="margin:0;background:white">
            <style>td{border:1px solid black;padding:0;width:20px;height:20px;background:yellow}</style>
            <table style="position:absolute;left:10px;top:10px;border-collapse:collapse;border:1px solid black">
            <tr><td></td><td></td></tr>
            <tr><td style="position:relative"></td><td style="position:relative"></td></tr></table>"#,
        );
        let dark = |[r, g, b]: [u8; 3]| r < 100 && g < 100 && b < 100;
        let rules = vec![(10, 11), (31, 32), (52, 53)];
        for y in [20, 42] {
            assert_eq!(
                ink_runs((0..70).map(|x| (x, dark(pixel(x, y))))),
                rules,
                "row {y}"
            );
        }
        for x in [20, 42] {
            assert_eq!(
                ink_runs((0..70).map(|y| (y, dark(pixel(x, y))))),
                rules,
                "column {x}"
            );
        }
        assert_eq!(pixel(20, 20), [255, 255, 0]);
        assert_eq!(pixel(42, 42), [255, 255, 0]);
    }

    #[test]
    fn collapsed_border_conflicts_pick_the_most_eye_catching_border() {
        // CSS 2.2 §17.6.2.1: `hidden` suppresses an edge (rule 1), wider
        // beats narrower and double beats solid (rule 3), and at equal
        // width and style a cell beats its row, which beats the table
        // (rule 4). The table's blue border loses everywhere.
        let pixel = render_pixels(
            r#"<!doctype html><body style="margin:0;background:white">
            <style>td{padding:0;width:20px;height:20px}</style>
            <table style="position:absolute;left:100px;top:10px;border-collapse:collapse;border:4px solid blue">
            <tr style="border:4px solid lime"><td style="border:4px solid red"></td>
            <td style="border-top:hidden;border-right:6px double red"></td></tr></table>"#,
        );
        let (red, lime, white) = ([255, 0, 0], [0, 255, 0], [255, 255, 255]);
        // The first cell's red border wins its four edges over row and table.
        for (x, y) in [(101, 24), (112, 11), (126, 24), (112, 37)] {
            assert_eq!(pixel(x, y), red, "({x}, {y})");
        }
        // Above the second cell, `hidden` leaves the table's border space bare.
        assert_eq!(pixel(138, 11), white);
        // Below it the row's border beats the table's.
        assert_eq!(pixel(138, 37), lime);
        // At the table's right edge the 6px double beats the 4px solids.
        assert_eq!(pixel(148, 24), red);
        assert_eq!(pixel(150, 24), white);
        assert_eq!(pixel(153, 24), red);
        for y in 0..50 {
            for x in 90..170 {
                assert_ne!(pixel(x, y), [0, 0, 255], "({x}, {y})");
            }
        }
    }

    #[test]
    fn sparse_borders_keep_physical_sides_and_current_color() {
        let pixel = render_pixels(
            r#"<!doctype html><style>body{margin:0;background:white}
            div{width:40px;height:20px;color:blue;border:0 solid red;
                border-bottom:4px solid;border-left:6px solid lime}
            div::before{content:"";display:block;width:24px;height:6px;
                border-top:3px solid red;border-right:4px solid}
            </style><div></div>"#,
        );
        assert_eq!(pixel(2, 10), [0, 255, 0]);
        assert_eq!(pixel(20, 22), [0, 0, 255]);
        assert_eq!(pixel(20, 1), [255, 0, 0]);
        assert_eq!(pixel(32, 5), [0, 0, 255]);
        assert_eq!(pixel(44, 12), [255, 255, 255]);
        assert_eq!(pixel(40, 1), [255, 255, 255]);
    }

    #[test]
    fn transparent_border_sides_form_a_triangle() {
        let (_, layout) = render_fixture(
            r#"<!doctype html><body style="margin:0;background:white">
            <div style="width:0;height:0;border:20px solid transparent;border-top-color:red"></div></body>"#,
        );
        let pixels = crate::render::headless::render_paint(&layout.paint, CssSize::new(800., 600.))
            .unwrap()
            .pixels;
        let at = |x: usize, y: usize| &pixels[(y * 800 + x) * 4..(y * 800 + x) * 4 + 3];
        assert_eq!(at(20, 5), [255, 0, 0]);
        assert_eq!(at(2, 15), [255, 255, 255]);
        assert_eq!(at(20, 25), [255, 255, 255]);
    }

    #[test]
    fn background_clip_preserves_rounded_padding_and_content_edges() {
        // CSS Backgrounds 3 §3.11/§5.2: a clipped background follows the
        // inner corner after subtracting border and padding insets.
        let border = CssRect::new(0.0, 0.0, 120.0, 40.0);
        let outer = PaintShape::RoundedRect {
            rect: border,
            radii: CornerRadii {
                corners: [(20.0, 20.0); 4],
            },
        };
        for (clip, expected) in [
            (CssRect::new(1.0, 1.0, 118.0, 38.0), 19.0),
            (CssRect::new(6.0, 6.0, 108.0, 28.0), 14.0),
        ] {
            let PaintShape::RoundedRect { radii, .. } = background_clip_shape(clip, &outer, border)
            else {
                panic!("clipped rounded background became rectangular");
            };
            assert_eq!(radii.corners, [(expected, expected); 4]);
        }
    }

    fn render_fixture(html: &str) -> (Dom, crate::layout2::GraphicalLayout) {
        render_fixture_with_images(html, &Default::default())
    }

    fn render_fixture_with_images(
        html: &str,
        images: &crate::layout2::ImageSizes,
    ) -> (Dom, crate::layout2::GraphicalLayout) {
        let mut dom = Dom::parse_document(html);
        dom.set_render_clickables(Default::default(), true);
        let layout = crate::layout2::lay_out_graphical(
            &dom,
            &Url::parse("https://example.test/").unwrap(),
            crate::layout2::Viewport::new(800., 600.),
            &[],
            &Default::default(),
            images,
        );
        (dom, layout)
    }

    #[test]
    fn overflow_clip_margin_uses_the_visual_box_and_respects_scrollports() {
        let html = r#"<!doctype html><style>
        body{margin:0;background:white}
        div {width:40px;height:20px;overflow:clip; margin:20px; padding:5px;border:5px solid transparent}
        p {position:relative;z-index:1;margin:-20px;width:80px;height:80px;background:red}
        #a {overflow-clip-margin:10px}
        #b {overflow-clip-margin: content-box -3px}
        #c {overflow:hidden;overflow-clip-margin:10px border-box}
        #d {overflow:hidden;overflow-clip-margin:content-box}
        </style>
        <div id=a><p></p></div><div id=b><p></p></div><div id=c><p></p></div><div id=d><p></p></div>"#;
        let pixel = render_pixels(html);
        let red = [255, 0, 0];
        let white = [255, 255, 255];
        assert_eq!(pixel(14, 36), white);
        assert_eq!(pixel(15, 36), red);
        assert_eq!(pixel(84, 36), red);
        assert_eq!(pixel(85, 36), white);
        assert_eq!(pixel(32, 100), white);
        assert_eq!(pixel(33, 100), red);
        assert_eq!(pixel(66, 100), red);
        assert_eq!(pixel(67, 100), white);
        assert_eq!(pixel(24, 160), white);
        assert_eq!(pixel(25, 160), red);
        assert_eq!(pixel(74, 160), red);
        assert_eq!(pixel(75, 160), white);
        assert_eq!(pixel(29, 220), white);
        assert_eq!(pixel(30, 220), red);
        assert_eq!(pixel(69, 220), red);
        assert_eq!(pixel(70, 220), white);
    }

    #[test]
    fn a_family_without_an_italic_face_is_slanted() {
        // CSS Fonts 4 #font-synthesis-style: with `font-synthesis-style:
        // auto`, italic text in a family that has only an upright face is
        // drawn obliquely. The stem of an "l" leans right toward its top.
        let bytes = std::fs::read(concat!(
            env!("CARGO_MANIFEST_DIR"),
            "/assets/fonts/dejavu/DejaVuSerif.ttf"
        ))
        .unwrap();
        let url: String = bytes.iter().map(|byte| format!("%{byte:02X}")).collect();
        let lean = |style: &str| {
            let (_, layout) = render_fixture(&format!(
                "<style>@font-face{{font-family:Web;src:url(data:font/ttf,{url})}} \
                 body{{margin:0;background:white}} p{{margin:0;font:100px/1 Web;{style}}}</style><p>l</p>"
            ));
            let frame =
                crate::render::headless::render_paint(&layout.paint, CssSize::new(800., 600.))
                    .unwrap();
            let centroid = |rows: std::ops::Range<usize>| {
                let (mut sum, mut count) = (0.0, 0.0);
                for (i, p) in frame.pixels.as_chunks::<4>().0.iter().enumerate() {
                    if p[0] < 100 && rows.contains(&(i / 800)) {
                        sum += (i % 800) as f32;
                        count += 1.0;
                    }
                }
                assert!(count > 0.0, "{style}: no ink in {rows:?}");
                sum / count
            };
            centroid(20..40) - centroid(70..85)
        };
        assert!(lean("").abs() < 2.0, "upright: {}", lean(""));
        assert!(
            lean("font-style:italic") > 8.0,
            "italic: {}",
            lean("font-style:italic")
        );
    }

    #[test]
    fn an_authored_border_color_or_width_restyles_a_buttons_native_edge() {
        // As Gecko and Blink apply CSS UI 4 #appearance-switching: an
        // authored border color or width restyles the UA border, so a
        // transparent border color leaves an image button borderless.
        let ink = |style: &str| {
            let (_, layout) = render_fixture(&format!(
                "<style>body{{margin:0;background:white}}</style>\
                 <button style='width:60px;height:40px;background-color:transparent;{style}'></button>"
            ));
            let frame =
                crate::render::headless::render_paint(&layout.paint, CssSize::new(800., 600.))
                    .unwrap();
            frame
                .pixels
                .as_chunks::<4>()
                .0
                .iter()
                .filter(|p| p[0] < 200)
                .count()
        };
        assert!(ink("") > 50, "the native edge");
        assert_eq!(ink("border-color:transparent"), 0);
        assert_eq!(ink("border-width:0"), 0);
        assert!(ink("border-color:blue") > 50, "a recolored edge");
    }

    #[test]
    fn an_authored_initial_or_unset_background_devolves_a_native_button() {
        // CSS UI 4 #appearance-disabling-properties: any author-origin
        // cascaded value, `initial` and `unset` included, replaces the
        // native surface with the CSS background (here transparent). Only a
        // `revert` rolled back to the UA origin keeps the native surface.
        let center = |style: &str| {
            let (_, layout) = render_fixture(&format!(
                "<style>body{{margin:0;background:rgb(200,208,224)}}</style>\
                 <button style='width:60px;height:30px;border:none;{style}'></button>"
            ));
            let frame =
                crate::render::headless::render_paint(&layout.paint, CssSize::new(800., 600.))
                    .unwrap();
            let at = (15 * 800 + 30) * 4;
            <[u8; 3]>::try_from(&frame.pixels[at..at + 3]).unwrap()
        };
        let page = [200, 208, 224];
        for style in [
            "background-color:unset",
            "background-color:initial",
            "background:unset",
            "background-color:transparent",
        ] {
            assert_eq!(center(style), page, "{style}");
        }
        assert_ne!(center(""), page, "the native surface");
        assert_ne!(center("background-color:revert"), page, "revert");
        // `border: unset` computes to no border, so no native edge either.
        let (_, layout) = render_fixture(
            "<style>body{margin:0;background:white}</style>\
             <button style='width:60px;height:30px;background-color:unset;border:unset'></button>",
        );
        let frame =
            crate::render::headless::render_paint(&layout.paint, CssSize::new(800., 600.)).unwrap();
        assert!(
            frame.pixels.as_chunks::<4>().0.iter().all(|p| p[0] > 200),
            "no native edge"
        );
    }

    #[test]
    fn outer_shadows_are_not_drawn_inside_the_box() {
        // CSS Backgrounds 3 #shadow-shape: an outer box-shadow is clipped
        // inside the border box, so a transparent box shows what is behind it.
        let (_, layout) = render_fixture(
            "<style>body{margin:0;background:white} div{margin:20px;width:100px;height:50px;\
             border-radius:8px;box-shadow:6px 6px 4px 10px rgb(255,0,0)}</style><div></div>",
        );
        let frame =
            crate::render::headless::render_paint(&layout.paint, CssSize::new(800., 600.)).unwrap();
        let pixel = |x: usize, y: usize| &frame.pixels[(y * 800 + x) * 4..(y * 800 + x) * 4 + 3];
        assert_eq!(pixel(70, 45), [255, 255, 255], "inside the box");
        assert_eq!(pixel(125, 45)[..2], [255, 0], "the shadow outside it");
    }

    #[test]
    fn the_first_box_shadow_is_on_top() {
        // CSS Backgrounds 3 #shadow-layers: shadows are applied front to
        // back, the first on top, for outer and inner shadows alike.
        let (_, layout) = render_fixture(
            "<style>body{margin:0;background:white} div{width:100px;height:100px;margin-bottom:20px}\
             </style><div style='box-shadow:5px 5px 0 red,10px 10px 0 blue'></div>\
             <div style='box-shadow:inset 0 10px 0 red,inset 0 20px 0 blue'></div>",
        );
        let frame =
            crate::render::headless::render_paint(&layout.paint, CssSize::new(800., 600.)).unwrap();
        let pixel = |x: usize, y: usize| frame.pixels[(y * 800 + x) * 4..][..3].to_vec();
        assert_eq!(pixel(102, 50), [255, 0, 0], "outer overlap");
        assert_eq!(pixel(108, 50), [0, 0, 255]);
        assert_eq!(pixel(50, 125), [255, 0, 0], "inner overlap");
        assert_eq!(pixel(50, 135), [0, 0, 255]);
    }

    #[test]
    fn box_shadows_default_to_the_current_color() {
        // CSS Backgrounds 3 #shadow-color: if the color is absent, it
        // defaults to currentColor, as does the currentcolor keyword.
        let (_, layout) = render_fixture(
            "<style>body{margin:0;background:white} div{width:50px;height:50px;margin-bottom:20px}\
             </style><div style='color:red;box-shadow:10px 0 0'></div>\
             <div style='color:blue;box-shadow:inset 0 10px 0 currentcolor'></div>",
        );
        let frame =
            crate::render::headless::render_paint(&layout.paint, CssSize::new(800., 600.)).unwrap();
        let pixel = |x: usize, y: usize| frame.pixels[(y * 800 + x) * 4..][..3].to_vec();
        assert_eq!(pixel(55, 25), [255, 0, 0]);
        assert_eq!(pixel(25, 75), [0, 0, 255]);
    }

    #[test]
    fn a_wrapped_inline_box_casts_no_shadow_from_its_cut_edges() {
        // CSS Backgrounds 3 #box-decoration-break `slice`: the shadow is that
        // of the unbroken box, so the first line's fragment, which the box
        // continues past, casts none from its end edge.
        let (_, layout) = render_fixture(
            "<style>body{margin:0;background:white} p{margin:0;width:200px;font:20px/30px monospace}\
             span{box-shadow:6px 0 0 rgb(255,0,0)}</style><p><span>aaaa bbbb cccc dddd eeee</span></p>",
        );
        let frame =
            crate::render::headless::render_paint(&layout.paint, CssSize::new(800., 600.)).unwrap();
        let red = |rows: std::ops::Range<usize>| {
            frame
                .pixels
                .as_chunks::<4>()
                .0
                .iter()
                .enumerate()
                .filter(|(i, p)| rows.contains(&(i / 800)) && p[..3] == [255, 0, 0])
                .count()
        };
        assert_eq!(
            red(0..30),
            0,
            "the first fragment continues on the next line"
        );
        assert!(red(30..60) > 50, "the last fragment ends the box");
    }

    #[test]
    fn inner_shadows_paint_inside_the_padding_box_above_the_background() {
        // CSS Backgrounds 3 #shadow-shape: an inner shadow is cast as if
        // everything outside the padding edge were opaque, is drawn inside
        // the padding edge only, and a spread contracts its perimeter.
        // #shadow-layers draws it immediately above the background, below
        // the borders. Expected pixels were measured in Gecko and Blink.
        let (_, layout) = render_fixture(
            "<style>body{margin:0;background:white} div{width:100px;height:100px;margin-bottom:10px}\
             .s{background:#c7b6ce;box-shadow:inset 0 10px 0 0 #b99077}</style>\
             <div class=s></div><div class=s style='border-radius:20px'></div>\
             <div style='box-shadow:inset 0 0 0 10px #000'></div>\
             <div style='width:80px;height:80px;border:10px solid #0f0;box-shadow:inset 0 0 0 10px #000'></div>\
             <div style='box-shadow:inset 0 10px 10px #000'></div>",
        );
        let frame =
            crate::render::headless::render_paint(&layout.paint, CssSize::new(800., 600.)).unwrap();
        let pixel = |x: usize, y: usize| frame.pixels[(y * 800 + x) * 4..][..3].to_vec();
        for top in [0, 110] {
            assert_eq!(
                pixel(50, top + 5),
                [185, 144, 119],
                "shadow over the background"
            );
            assert_eq!(pixel(50, top + 15), [199, 182, 206], "background below it");
        }
        assert_eq!(pixel(5, 270), [0, 0, 0], "spread inside the padding edge");
        assert_eq!(pixel(50, 225), [0, 0, 0]);
        assert_eq!(pixel(50, 270), [255, 255, 255]);
        assert_eq!(pixel(5, 380), [0, 255, 0], "the border stays on top");
        assert_eq!(pixel(15, 380), [0, 0, 0]);
        assert_eq!(pixel(25, 380), [255, 255, 255]);
        // Gecko and Blink: about 7, then 138 on the shifted edge, then white.
        let blurred = [441, 450, 470].map(|y| pixel(50, y)[0]);
        assert!(
            blurred[0] < 40 && (100..170).contains(&blurred[1]) && blurred[2] > 250,
            "a blurred shadow fades out below the top edge: {blurred:?}"
        );
    }

    #[test]
    fn generated_inline_boxes_paint_their_backgrounds_and_borders() {
        // CSS Pseudo 4 #treelike: ::before/::after and ::first-letter boxes
        // are styleable inline boxes. A badge's white text is unreadable
        // without its background.
        let count = |rule: &str, rgb: [u8; 3]| {
            let (_, layout) = render_fixture(&format!(
                "<style>body{{margin:0;background:white;font:20px sans-serif}} {rule}</style>\
                 <p class=a>Headline text</p>"
            ));
            let frame =
                crate::render::headless::render_paint(&layout.paint, CssSize::new(800., 600.))
                    .unwrap();
            frame
                .pixels
                .as_chunks::<4>()
                .0
                .iter()
                .filter(|p| p[..3] == rgb)
                .count()
        };
        let red = [255, 0, 0];
        assert!(
            count(
                ".a::before{content:'NEW';background:red;color:white;padding:0 4px}",
                red
            ) > 300
        );
        assert!(count(".a::after{content:'tag';border:3px solid red}", red) > 100);
        assert!(count(".a::first-letter{background:red}", red) > 100);
        assert_eq!(
            count(
                ".a::before{content:'NEW';background:red;visibility:hidden}",
                red
            ),
            0
        );
    }

    #[test]
    fn inline_element_and_first_letter_opacity_cover_background_and_glyphs_together() {
        // CSS Pseudo 4 #first-letter-styling, CSS Color 4 #transparency.
        for (markup, selector) in [("<span>XX</span>", "span"), ("X", "p::first-letter")] {
            let source = format!(
                r#"<!doctype html><style>
                body {{margin:0;background:white}}
                p {{font:32px/48px monospace;margin:0}}
                {selector} {{background:red;color:black;opacity:0.5}}
                </style><p>{markup}</p>"#
            );
            let pixel = render_pixels(&source);
            let mut ink = false;
            let mut bg = false;
            for y in 0..48 {
                for x in 0..16 {
                    let [r, g, b] = pixel(x, y);
                    assert!(
                        g >= 125 && b >= 125,
                        "{selector} composited twice at {x},{y}"
                    );
                    bg |= r == 255 && g < 132;
                    ink |= r < 132 && g < 132;
                }
            }
            assert!(ink && bg, "missing {selector} ink={ink}, background={bg}");
        }
    }

    #[test]
    fn generated_inline_opacity_composites_one_group_across_lines() {
        // CSS Color 4 #transparency and CSS 2 Appendix E: this in-flow
        // pseudo-element paints over the earlier positioned backdrop at
        // stack level 0. Its red background and black glyphs composite
        // together, including where the two line fragments overlap.
        let (_, layout) = render_fixture(
            r#"<!doctype html><style>
                body { margin: 0; background: white }
                #backdrop { position: absolute; inset: 0; background: lime }
                p { margin: 32px 0 0; width: 70px; font: 36px/20px monospace }
                p::before { content: 'XX XX'; color: black; background: red; opacity: 50% }
                p::first-letter { background: blue }
            </style><div id=backdrop></div><p></p>"#,
        );
        let commands = &layout.paint.primitives;
        let groups: Vec<_> = commands
            .iter()
            .enumerate()
            .filter(|(_, command)| {
                matches!(command, DisplayCommand::PushLayer(layer) if layer.opacity == 0.5)
            })
            .map(|(index, _)| index)
            .collect();
        let [group] = groups.as_slice() else {
            panic!("expected one opacity group, got {groups:?}");
        };
        let mut lines: Vec<_> = commands[*group + 1..]
            .iter()
            .take_while(|command| !matches!(command, DisplayCommand::PopLayer))
            .filter_map(|command| match command {
                DisplayCommand::GlyphRun { origin, .. } => Some(origin.y),
                _ => None,
            })
            .collect();
        lines.dedup();
        assert_eq!(lines.len(), 2);
        let frame =
            crate::render::headless::render_paint(&layout.paint, CssSize::new(800., 600.)).unwrap();
        let pixels = frame.pixels.as_chunks::<4>().0;
        let count = |red: std::ops::RangeInclusive<u8>| {
            pixels
                .iter()
                .filter(|[r, g, b, _]| red.contains(r) && (126..=129).contains(g) && *b == 0)
                .count()
        };
        assert!(count(126..=129) > 50, "red background over green");
        assert!(
            count(0..=1) > 20,
            "black glyphs cover the red before compositing"
        );
        assert!(
            pixels
                .iter()
                .any(|[r, g, b, _]| *r == 0 && (126..=129).contains(g) && (126..=129).contains(b)),
            "the first-letter background shares its generated parent's opacity"
        );
    }

    #[test]
    fn generated_inline_opacity_follows_tree_order_around_positioned_inlines() {
        // CSS 2 Appendix E #stacking-defs: ::before, the positioned
        // inline-block, then ::after. All three occupy stack level zero
        // and their inline boxes can overlap.
        let (_, layout) = render_fixture(
            r#"<!doctype html><style>
                p { font: 24px/40px monospace }
                p::before { content: ''; opacity: .5; background: red; padding: 0 20px }
                span { display: inline-block; position: relative; z-index: 0;
                       width: 48px; height: 40px; margin-left: -40px; background: lime }
                p::after { content: 'X'; opacity: .5; background: blue;
                           position: relative; left: -48px; padding: 0 20px }
            </style><p><span></span></p>"#,
        );
        let expected = [
            PaintColor::Rgba(255, 0, 0, 255),
            PaintColor::Rgba(0, 255, 0, 255),
            PaintColor::Rgba(0, 0, 255, 255),
        ];
        let backgrounds: Vec<_> = layout
            .paint
            .primitives
            .iter()
            .filter_map(|command| match command {
                DisplayCommand::FillRect { color, .. }
                | DisplayCommand::Fill {
                    brush: PaintBrush::Solid(color),
                    ..
                } if expected.contains(color) => Some(*color),
                _ => None,
            })
            .collect();
        assert_eq!(backgrounds, expected);
    }

    #[test]
    fn first_letter_styles_its_text_inline_or_as_a_drop_cap() {
        // CSS Pseudo 4 #first-letter-pseudo: ::first-letter wraps the first
        // letter (with adjacent punctuation, `O’`) of the first formatted
        // line, inside any inline element, and floats when it floats.
        let ink = |html: &str| {
            let (dom, layout) = render_fixture(html);
            let frame =
                crate::render::headless::render_paint(&layout.paint, CssSize::new(800., 600.))
                    .unwrap();
            let mut red = (0, f32::MAX, 0.0f32, 0.0f32);
            let mut blue_left_below = f32::MAX;
            for (i, p) in frame.pixels.as_chunks::<4>().0.iter().enumerate() {
                let (x, y) = ((i % 800) as f32, (i / 800) as f32);
                if p[0] > 200 && p[1] < 80 && p[2] < 80 {
                    red = (red.0 + 1, red.1.min(y), red.2.max(y), red.3.max(x));
                }
                if p[2] > 200 && p[0] < 80 && p[1] < 80 && y > 40.0 {
                    blue_left_below = blue_left_below.min(x);
                }
            }
            let p = layout
                .boxes
                .get(&dom.get_by_id("p").unwrap())
                .unwrap()
                .height;
            (red, blue_left_below, p)
        };
        let page = |rule: &str, text: &str| {
            format!(
                "<style>body{{margin:0;background:white}} p{{margin:0;font:16px/20px sans-serif;color:blue;width:300px}} {rule}</style>\
                 <p id=p><i>{text}</i></p>"
            )
        };
        let text = "O’er the strange woods and over the sea, over spirits on the wing";
        let (plain, _, plain_height) = ink(&page("", text));
        assert_eq!(plain.0, 0);
        let (inline, _, inline_height) = ink(&page(
            "p::first-letter{color:red;font-size:48px;line-height:48px}",
            text,
        ));
        assert!(inline.0 > 200, "the initial is red: {inline:?}");
        assert!(inline.2 - inline.1 > 25.0, "and large: {inline:?}");
        assert!(
            inline_height > plain_height + 20.0,
            "its line grows: {inline_height}"
        );
        let (cap, blue_left, cap_height) = ink(&page(
            "p:first-letter{color:red;float:left;font-size:48px;line-height:48px}",
            text,
        ));
        assert!(cap.0 > 200, "{cap:?}");
        assert!(
            blue_left > cap.3,
            "lines beside the floated cap start after it: {blue_left} vs {cap:?}"
        );
        assert!(cap_height < inline_height, "a float does not grow the line");
        let (spaced, spaced_left, _) = ink(&page(
            "p::first-letter{color:red;float:left;font-size:48px;line-height:48px;margin-right:1em}",
            text,
        ));
        assert!(
            spaced_left - spaced.3 > 40.0,
            "its em margin uses the letter's own font size: {spaced_left} vs {spaced:?}"
        );
        let (nested, _, _) = ink(&page(
            ":first-letter{color:red;float:left;font-size:48px;line-height:48px}",
            text,
        ));
        assert_eq!(
            nested.3, cap.3,
            "the html, body and p pseudo-elements share one first letter"
        );
        let (none, _, _) = ink(&page(
            "p::first-letter{color:red}",
            "<img width=1 height=1>Text",
        ));
        assert_eq!(none.0, 0, "an image precedes any first letter");
        let (listed, _, _) = ink(
            "<style>body{margin:0;background:white} h1{margin:0;font:40px sans-serif;color:blue} \
             h1, p::first-letter{color:red}</style><h1>Title</h1><p id=p>x</p>",
        );
        assert!(listed.0 > 400, "the selector list stays valid: {listed:?}");
    }

    #[test]
    fn text_stroke_paints_transparent_glyphs_without_changing_layout() {
        let render = |style: &str| {
            render_fixture(&format!(
                "<body style='margin:0;background:white'><div id=x style='font:60px monospace;color:transparent;{style}'>Outline</div></body>"
            ))
        };
        let (plain_dom, plain) = render("");
        let (dom, stroked) = render("-webkit-text-stroke:2px red");
        let a = plain.boxes.get(&plain_dom.get_by_id("x").unwrap()).unwrap();
        let b = stroked.boxes.get(&dom.get_by_id("x").unwrap()).unwrap();
        assert_eq!((a.width, a.height), (b.width, b.height));
        let frame = crate::render::headless::render_paint(&stroked.paint, CssSize::new(800., 600.))
            .unwrap();
        let red = frame
            .pixels
            .as_chunks::<4>()
            .0
            .iter()
            .filter(|p| p[0] > 200 && p[1] < 100 && p[2] < 100)
            .count();
        assert!(red > 200, "outline must produce visible red ink: {red}");
        let fill_frame = crate::render::headless::render_paint(
            &render("-webkit-text-fill-color:red").1.paint,
            CssSize::new(800., 600.),
        )
        .unwrap();
        let filled = fill_frame
            .pixels
            .as_chunks::<4>()
            .0
            .iter()
            .filter(|p| p[0] > 200 && p[1] < 100 && p[2] < 100)
            .count();
        assert!(
            filled > red,
            "outlined letters must retain hollow interiors: filled={filled}, stroke={red}"
        );
    }

    #[test]
    fn vertical_text_sizes_columns_before_authored_rotation() {
        for mode in ["vertical-rl", "vertical-lr"] {
            let (dom, layout) = render_fixture(&format!(
                "<style>body{{margin:0}}#label{{position:absolute;left:40px;top:30px;font:20px/1 monospace;writing-mode:{mode};transform:rotate(180deg)}}#label span{{color:red}}</style><div id=label><span id=text>ENTRY / POINT</span></div>"
            ));
            let label = layout.boxes.get(&dom.get_by_id("label").unwrap()).unwrap();
            let text = layout.boxes.get(&dom.get_by_id("text").unwrap()).unwrap();
            assert!((label.width - 20.).abs() < 0.1, "{label:?}");
            assert!(label.height > 120. && label.height < 200., "{label:?}");
            assert!(
                text.width < 30. && text.height > 120.,
                "inline geometry must be vertical: {text:?}"
            );
            let frame =
                crate::render::headless::render_paint(&layout.paint, CssSize::new(800., 600.))
                    .unwrap();
            let mut ink = Vec::new();
            for (index, pixel) in frame.pixels.as_chunks::<4>().0.iter().enumerate() {
                if pixel[0] > 160 && pixel[1] < 100 && pixel[2] < 100 {
                    ink.push(((index % 800) as u32, (index / 800) as u32));
                }
            }
            assert!(ink.len() > 100);
            assert!(
                ink.iter().all(|&(x, y)| (39..=61).contains(&x)
                    && y >= 29
                    && (y as f64) < 31. + label.height),
                "paint must stay inside the rotated vertical label"
            );
        }
    }

    #[test]
    fn vertical_text_wraps_into_columns_and_pseudo_inherits_font() {
        for mode in ["vertical-rl", "vertical-lr"] {
            let (dom, layout) = render_fixture(&format!(
                "<style>body{{margin:0}}#label{{font:20px/1 monospace;writing-mode:{mode};height:72px}}#host{{position:relative;margin-left:80px;font-size:20px}}#host::before{{content:'ENTRY / POINT';position:absolute;left:-30px;top:0;font:.5em/1 monospace;writing-mode:vertical-rl;transform:rotate(180deg)}}</style><div id=label><span id=first>ABCD</span><br><span id=second>EFGH</span></div><div id=host>Heading</div><div id=after>Following</div>"
            ));
            let get = |id| layout.boxes.get(&dom.get_by_id(id).unwrap()).unwrap();
            let first = get("first");
            let second = get("second");
            assert!((get("label").width - 40.).abs() < 0.1, "{:?}", get("label"));
            assert!((get("label").height - 72.).abs() < 0.1);
            assert_eq!(first.left > second.left, mode == "vertical-rl");
            assert!(get("after").top >= 90.);
            let generated = layout
                .paint
                .primitives
                .iter()
                .find_map(|command| match command {
                    DisplayCommand::GlyphRun { shaped, .. } if shaped.text.contains("ENTRY") => {
                        Some(shaped)
                    }
                    _ => None,
                })
                .unwrap();
            assert_eq!(generated.runs[0].font_size, 10.);
        }
    }

    #[test]
    fn canvas_background_source_is_recomputed_after_root_style_changes() {
        let mut dom = Dom::parse_document(
            r#"<html style="background:transparent"><body style="margin:8px;background:#123456"><div style="height:20px"></div></body></html>"#,
        );
        let root = dom.document_element().unwrap();
        let body_color = PaintColor::Rgba(18, 52, 86, 255);
        let root_color = PaintColor::Rgba(101, 67, 33, 255);
        for (style, expected_canvas, body_fills) in [
            ("background:transparent", body_color, 0),
            ("background:#654321", root_color, 1),
            ("background:transparent", body_color, 0),
        ] {
            dom.set_attr(root, "style", style);
            let layout = crate::layout2::lay_out_graphical(
                &dom,
                &Url::parse("https://example.test/").unwrap(),
                crate::layout2::Viewport::new(800., 600.),
                &[],
                &Default::default(),
                &Default::default(),
            );
            assert_eq!(layout.paint.background, Some(expected_canvas));
            assert_eq!(
                layout
                    .paint
                    .primitives
                    .iter()
                    .filter(|command| matches!(
                        command,
                        DisplayCommand::Fill { brush: PaintBrush::Solid(color), .. }
                            if *color == body_color
                    ))
                    .count(),
                body_fills,
                "a propagated body background must not paint twice: {style}"
            );
        }
    }

    #[test]
    fn empty_background_layers_preserve_image_indices_and_color_clip() {
        // CSS Backgrounds 3 #background-image / #background-color: `none`
        // still occupies its index, including the bottom layer's color clip.
        // A gradient covering its content-box clip is one fill; over the
        // border box, its padding-box tile repeats into the border area.
        let border_tiles: Vec<_> = [-56., 4., 64.]
            .into_iter()
            .flat_map(|y| [-96., 4., 104.].map(|x| CssRect::new(x, y, 100., 60.)))
            .collect();
        for (images, gradient_rects_expected) in [
            ("none, none", Vec::new()),
            (
                "none, linear-gradient(red, blue)",
                vec![CssRect::new(14., 14., 80., 40.)],
            ),
            ("linear-gradient(red, blue), none", border_tiles),
        ] {
            let (_, layout) = render_fixture(&format!(
                r#"<body style="margin:0"><div style="width:80px;height:40px;padding:10px;border:4px solid black;background-color:#123456;background-image:{images};background-clip:border-box,content-box"></div>"#
            ));
            let color_rect = layout
                .paint
                .primitives
                .iter()
                .find_map(|command| match command {
                    DisplayCommand::Fill {
                        shape: PaintShape::Rect(rect),
                        brush: PaintBrush::Solid(PaintColor::Rgba(18, 52, 86, 255)),
                    } => Some(*rect),
                    _ => None,
                });
            assert_eq!(
                color_rect,
                Some(CssRect::new(14., 14., 80., 40.)),
                "{images}"
            );
            let gradient_rects: Vec<_> = layout
                .paint
                .primitives
                .iter()
                .filter_map(|command| match command {
                    DisplayCommand::Fill {
                        shape: PaintShape::Rect(rect),
                        brush: PaintBrush::LinearGradient { .. },
                    } => Some(*rect),
                    _ => None,
                })
                .collect();
            assert_eq!(gradient_rects, gradient_rects_expected, "{images}");
        }
    }

    #[test]
    fn background_keyword_axes_position_oversized_images_and_sprites() {
        // CSS Backgrounds 3 #background-position: keyword pairs can be
        // reordered, and percentages use the area minus the image size.
        for (width, height, image) in [
            (960., 620., (1920, 620)),
            (1920., 620., (1920, 620)),
            (10., 38., (8, 76)),
        ] {
            for (position, fraction) in [
                ("top center", (0.5, 0.)),
                ("center top", (0.5, 0.)),
                ("bottom right", (1., 1.)),
                ("right bottom", (1., 1.)),
                ("center left", (0., 0.5)),
                ("left center", (0., 0.5)),
                ("BOTTOM LEFT", (0., 1.)),
                ("center", (0.5, 0.5)),
                ("top", (0.5, 0.)),
                ("25% 75%", (0.25, 0.75)),
            ] {
                let dom = Dom::parse_document(&format!(
                    "<body style='margin:0'><div id=bg style='margin-left:13px;margin-top:17px;width:{width}px;height:{height}px;background:url(tile.png) {position} no-repeat'></div>"
                ));
                let layout = crate::layout2::lay_out_graphical(
                    &dom,
                    &Url::parse("https://example.test/").unwrap(),
                    crate::layout2::Viewport::new(width + 30., height + 30.),
                    &[],
                    &Default::default(),
                    &[("https://example.test/tile.png".into(), image)].into(),
                );
                let node = dom.get_by_id("bg").unwrap();
                let rect = layout
                    .paint
                    .primitives
                    .iter()
                    .find_map(|p| match p {
                        DisplayCommand::Image { node: n, rect, .. } if *n == node => Some(*rect),
                        _ => None,
                    })
                    .expect("background tile");
                assert_eq!(
                    rect,
                    CssRect::new(
                        13. + (width - image.0 as f32) * fraction.0,
                        17. + (height - image.1 as f32) * fraction.1,
                        image.0 as f32,
                        image.1 as f32,
                    ),
                    "{position}, area {width}x{height}"
                );
            }
        }
    }

    #[test]
    fn natural_size_images_paint_on_device_pixels() {
        // CSS leaves pixel snapping undefined (css-images-3
        // #the-image-rendering covers only scaling); Gecko and Blink round
        // replaced content to device pixels. One-pixel stripes at a half-pixel
        // offset, set directly or centered in an odd-width flex column, stay
        // crisp at x=11 and x=5 instead of being resampled to gray.
        let stripes = image::RgbaImage::from_fn(8, 8, |x, _| {
            image::Rgba(if x % 2 == 0 {
                [0, 0, 0, 255]
            } else {
                [255, 255, 255, 255]
            })
        });
        let mut png = Vec::new();
        image::DynamicImage::ImageRgba8(stripes)
            .write_to(&mut std::io::Cursor::new(&mut png), image::ImageFormat::Png)
            .unwrap();
        let url: String = png.iter().map(|byte| format!("%{byte:02X}")).collect();
        let frame = crate::render::headless::render_html(
            &format!(
                "<!doctype html><style>body{{margin:0;background:#fff}} img{{display:block}}</style>\
                 <div style='margin:10.5px 0 0 10.5px'><img src='data:image/png,{url}'></div>\
                 <div style='display:flex;flex-direction:column;align-items:center;width:17px;\
                 margin-top:10px'><img src='data:image/png,{url}'></div>"
            ),
            &Url::parse("https://example.test/").unwrap(),
            CssSize::new(100., 100.),
        )
        .unwrap();
        let row = |y: usize, x: std::ops::Range<usize>| {
            x.map(|x| frame.pixels[(y * 100 + x) * 4])
                .collect::<Vec<_>>()
        };
        let crisp = [255, 0, 255, 0, 255, 0, 255, 0, 255, 255];
        assert_eq!(row(14, 10..20), crisp, "offset by 10.5px");
        assert_eq!(row(10, 10..20), [255; 10], "rows also snap");
        assert_eq!(row(32, 4..14), crisp, "centered in a 17px column");
    }

    #[test]
    fn zero_font_size_keeps_line_height_around_middle_aligned_inline_blocks() {
        let (dom, layout) = render_fixture(
            "<!doctype html><style>body{margin:0} #bar{font-size:0;line-height:34px;background:#a47618} #dot{display:inline-block;width:18px;height:18px;vertical-align:middle;background:#56390a}</style><div id=bar><span id=dot></span></div><div id=after>Next</div>",
        );
        let get = |id| layout.boxes.get(&dom.get_by_id(id).unwrap()).unwrap();
        assert_eq!(get("bar").height, 34.);
        assert_eq!(get("dot").top, 8.);
        assert_eq!(get("dot").height, 18.);
        assert_eq!(get("after").top, 34.);
        let frame =
            crate::render::headless::render_paint(&layout.paint, CssSize::new(800., 600.)).unwrap();
        let pixel = |x: usize, y: usize| &frame.pixels[(y * 800 + x) * 4..(y * 800 + x) * 4 + 3];
        for y in [0, 7, 26, 33] {
            assert_eq!(pixel(9, y), [164, 118, 24]);
        }
        assert_eq!(pixel(9, 16), [86, 57, 10]);
    }

    #[test]
    fn ratio_only_svg_background_auto_uses_the_positioning_area() {
        // CSS Backgrounds 3 #background-size: with neither natural dimension,
        // auto/auto uses contain. A decoder's fallback raster is not a natural
        // dimension. One definite axis still resolves the other by the ratio.
        let external = "https://example.test/ratio-only-background.svg";
        crate::img::record_svg_intrinsic_metadata(
            external,
            br#"<svg xmlns="http://www.w3.org/2000/svg" viewBox="0 0 80 40"/>"#,
        );
        assert_eq!(
            background_size(
                "20px auto",
                (300., 150.),
                CssRect::default(),
                Some(2.),
                LengthBasis::fixed()
            ),
            (20., 10.)
        );
        assert_eq!(
            background_size(
                "auto",
                (18., 9.),
                CssRect::new(0., 0., 80., 60.),
                None,
                LengthBasis::fixed()
            ),
            (18., 9.)
        );
        for source in [
            external,
            "data:image/svg+xml,%3Csvg%20xmlns='http://www.w3.org/2000/svg'%20viewBox='0%200%2080%2040'/%3E",
        ] {
            for (size, expected) in [
                ("auto", (80., 40.)),
                ("contain", (80., 40.)),
                ("cover", (120., 60.)),
                ("20px auto", (20., 10.)),
                ("auto 30px", (60., 30.)),
                ("50% auto", (40., 20.)),
                ("16px 36px", (16., 36.)),
            ] {
                // The decoder's fallback raster is loaded but not natural.
                let decoded = [(source.to_string(), (300, 150))].into_iter().collect();
                let (dom, layout) = render_fixture_with_images(
                    &format!(
                        r#"<div id=tile style="width:80px;height:60px;background-image:url(&quot;{source}&quot;);background-repeat:no-repeat;background-size:{size}"></div>"#
                    ),
                    &decoded,
                );
                let node = dom.get_by_id("tile").unwrap();
                let rect = layout
                    .paint
                    .primitives
                    .iter()
                    .find_map(|command| match command {
                        DisplayCommand::Image { node: n, rect, .. } if *n == node => Some(*rect),
                        _ => None,
                    })
                    .expect("background image tile");
                assert_eq!((rect.width, rect.height), expected, "{source}: {size}");
            }
        }
    }

    #[test]
    fn border_images_slice_into_regions_and_tile_their_edges() {
        // CSS Backgrounds 3 #border-images: a 30px image sliced at 10 draws
        // four corners and four edges into a 10px border (no middle without
        // `fill`); `round` fits whole 10px tiles along the 100px edges. An
        // image that is not available leaves the border styles in place.
        let html = r#"<body style="margin:0"><div id=b style="width:100px;height:40px;border:10px solid red;border-image:url(https://example.test/b.png) 10 round"></div></body>"#;
        let images = [("https://example.test/b.png".to_string(), (30, 30))]
            .into_iter()
            .collect();
        let (_, layout) = render_fixture_with_images(html, &images);
        let crops: Vec<(CssRect, CssRect)> = layout
            .paint
            .primitives
            .iter()
            .filter_map(|command| match command {
                DisplayCommand::Image {
                    rect,
                    source_rect: Some(source),
                    fit: ImageFit::Fill,
                    ..
                } => Some((*rect, *source)),
                _ => None,
            })
            .collect();
        let corners = crops
            .iter()
            .filter(|(rect, _)| rect.width == 10.0 && rect.height == 10.0);
        // Corners and 10px round tiles share the 10x10 size: 4 + 10 + 10 + 4 + 4.
        assert_eq!(corners.count(), 32, "{crops:?}");
        assert!(
            crops
                .iter()
                .all(|(_, source)| source.width == 10.0 && source.height == 10.0)
        );
        let red_border = |commands: &[DisplayCommand]| {
            commands.iter().any(|command| {
                matches!(
                    command,
                    DisplayCommand::Fill { brush: PaintBrush::Solid(color), .. }
                        | DisplayCommand::Stroke { brush: PaintBrush::Solid(color), .. }
                        if *color == PaintColor::Rgba(255, 0, 0, 255)
                )
            })
        };
        assert!(!red_border(&layout.paint.primitives));
        let (_, pending) = render_fixture_with_images(html, &Default::default());
        assert!(red_border(&pending.paint.primitives));
    }

    #[test]
    fn an_out_of_range_z_index_clamps_instead_of_dropping() {
        // CSS Values 4 #numeric-ranges: `z-index: 5000000000` is the largest
        // supported z-index, so the box paints above a later z-index:10 box.
        let html = r#"<body style="margin:0">
            <div style="position:absolute;width:50px;height:50px;background:#ff0000;z-index:5000000000"></div>
            <div style="position:absolute;width:50px;height:50px;background:#0000ff;z-index:10"></div></body>"#;
        let (_, layout) = render_fixture_with_images(html, &Default::default());
        let fill = |color: PaintColor| {
            layout.paint.primitives.iter().position(|command| {
                matches!(command, DisplayCommand::Fill { brush: PaintBrush::Solid(c), .. } if *c == color)
            })
        };
        let red = fill(PaintColor::Rgba(255, 0, 0, 255)).expect("red");
        let blue = fill(PaintColor::Rgba(0, 0, 255, 255)).expect("blue");
        assert!(red > blue, "red {red} must paint after blue {blue}");
    }

    #[test]
    fn background_position_longhands_place_each_axis() {
        // CSS Backgrounds 4 #background-position-longhands. An axis may
        // override or reset the corresponding part of the shorthand.
        let images = [("https://example.test/i.png".to_string(), (20, 30))]
            .into_iter()
            .collect();
        for (declaration, expected) in [
            ("background-position-y: bottom", (170.0, 70.0)),
            ("background-position-x: initial", (0.0, 0.0)),
        ] {
            let html = format!(
                r#"<body style="margin:0"><div style="width:200px;height:100px;background:url(https://example.test/i.png) no-repeat;background-position:right 10px top;{declaration}"></div></body>"#,
            );
            let (_, layout) = render_fixture_with_images(&html, &images);
            let rect = layout
                .paint
                .primitives
                .iter()
                .find_map(|command| match command {
                    DisplayCommand::Image { rect, .. } => Some(*rect),
                    _ => None,
                })
                .expect("background image");
            assert_eq!((rect.x, rect.y), expected, "{rect:?}");
        }
    }

    #[test]
    fn background_position_axes_repeat_independently_across_image_layers() {
        // CSS Backgrounds 4 #layering: each list repeats at its own length.
        let html = r#"<body style="margin:0"><div style="width:200px;height:100px;
            background-image:url(https://example.test/i.png), url(https://example.test/i.png),
                url(https://example.test/i.png), url(https://example.test/i.png),
                url(https://example.test/i.png), url(https://example.test/i.png);
            background-repeat:no-repeat;
            background-position-x:left, right;
            background-position-y:10px, 20px, 30px"></div></body>"#;
        let images = [("https://example.test/i.png".to_string(), (20, 30))]
            .into_iter()
            .collect();
        let (_, layout) = render_fixture_with_images(html, &images);
        let positions: Vec<_> = layout
            .paint
            .primitives
            .iter()
            .filter_map(|command| match command {
                DisplayCommand::Image { rect, .. } => Some((rect.x, rect.y)),
                _ => None,
            })
            .collect();
        assert_eq!(
            positions,
            [
                (180., 30.),
                (0., 20.),
                (180., 10.),
                (0., 30.),
                (180., 20.),
                (0., 10.),
            ]
        );
    }

    #[test]
    fn logical_background_positions_place_the_layers_from_the_mapped_edges() {
        let images = [("https://example.test/i.png".to_string(), (20, 30))]
            .into_iter()
            .collect();
        for (mode, direction, expected) in [
            ("horizontal-tb", "rtl", [(0., 70.), (170., 3.5)]),
            ("vertical-rl", "rtl", [(0., 0.), (170., 66.5)]),
            ("sideways-lr", "ltr", [(180., 0.), (10., 66.5)]),
        ] {
            let html = format!(
                r#"<body style="margin:0"><div style="width:200px;height:100px;
                    writing-mode:{mode};direction:{direction};
                    background-image:url(https://example.test/i.png),url(https://example.test/i.png);
                    background-repeat:no-repeat;
                    background-position-x:x-start 10px, x-end;
                    background-position-y:y-start 5%, y-end"></div></body>"#,
            );
            let (_, layout) = render_fixture_with_images(&html, &images);
            let positions: Vec<_> = layout
                .paint
                .primitives
                .iter()
                .filter_map(|command| match command {
                    DisplayCommand::Image { rect, .. } => Some((rect.x, rect.y)),
                    _ => None,
                })
                .collect();
            assert_eq!(positions, expected, "{mode} / {direction}");
        }
    }

    #[test]
    fn select_background_math_positions_both_gradient_tiles_against_the_padding_box() {
        // CSS Backgrounds 3 #background-position: percentage is relative to
        // the size of the positioning area minus the background image size.
        // Subtract the border to get the 118×35px padding box.
        let pixel = render_form_pixels(
            r#"<!doctype html><style>
                body { margin:0 }
                select {
                    appearance:none; vertical-align:top; box-sizing:border-box;
                    width:120px; height:37px; padding:0; border:1px solid #444;
                    color:white; background:#030710; --indicator:cyan;
                    background-image:linear-gradient(45deg, transparent 50%, var(--indicator) 50%),
                        linear-gradient(135deg, var(--indicator) 50%, transparent 50%);
                    background-position:calc(100% - 18px) center, calc(100% - 13px) center;
                    background-size:5px 5px; background-repeat:no-repeat;
                }
            </style><select><option>Choice</option></select>"#,
        );
        let mut tiles = [false; 2];
        for y in 0..37 {
            for x in 0..120 {
                let [r, g, b] = pixel(x, y);
                if r < 32 && g > 96 && b > 96 {
                    assert!((96..106).contains(&x) && (16..21).contains(&y), "{x}, {y}");
                    tiles[usize::from(x >= 101)] = true;
                }
            }
        }
        assert_eq!(tiles, [true, true]);
    }

    #[test]
    fn input_picker_swatch_and_suggested_range_positions() {
        for display in ["inline-block", "block"] {
            let html = format!(
                r#"<!doctype html><body style="margin:0">
                <input type=color value=#1264ee style="display:{display};width:150px;height:45px;padding:0;vertical-align:top">"#
            );
            let pixel = render_form_pixels(&html);
            assert_eq!(pixel(64, 16), [18, 100, 238], "{display}");
        }
        for (style, vertical) in [
            ("", false),
            ("direction:rtl", false),
            ("writing-mode:vertical-rl", true),
        ] {
            let (_, layout) = render_form_fixture(&format!(
                r#"<!doctype html><body style="margin:0">
                <input list=l type=range min=0 max=100 step=any style="width:100px;height:100px;{style}">
                <datalist id=l><option>-2<option>0<option>0.000001<option disabled>40<option>50<option>100<option>200</datalist>"#
            ));
            let commands = &layout.paint.primitives;
            let (min, max) = commands
                .iter()
                .find_map(|cmd| {
                    if let DisplayCommand::RangeControl {
                        minimum, maximum, ..
                    } = cmd
                    {
                        Some((*minimum, *maximum))
                    } else {
                        None
                    }
                })
                .unwrap();
            let ticks = commands
                .iter()
                .filter_map(|cmd| match cmd {
                    DisplayCommand::FillRect { rect, .. }
                        if vertical && rect.width == 4. && rect.height == 1. =>
                    {
                        Some(rect.y + 0.5)
                    }
                    DisplayCommand::FillRect { rect, .. }
                        if !vertical && rect.height == 4. && rect.width == 1. =>
                    {
                        Some(rect.x + 0.5)
                    }
                    _ => None,
                })
                .collect::<Vec<_>>();
            let (lo, hi) = if vertical {
                (min.y, max.y)
            } else {
                (min.x, max.x)
            };
            assert_eq!(ticks.len(), 3, "{style}: {ticks:?}");
            for (actual, expected) in ticks.into_iter().zip([lo, (lo + hi) * 0.5, hi]) {
                assert!(
                    (actual - expected).abs() < 0.00001,
                    "{style}: {actual} vs {expected}"
                );
            }
        }
    }

    #[test]
    fn select_indicator_has_its_own_area_and_respects_appearance() {
        for (css, attrs, tip) in [
            ("display:inline-block", "", Some(110.0)),
            (
                "display:block;direction:rtl;appearance:menulist-button",
                "",
                Some(10.0),
            ),
            ("display:block;appearance:none", "", None),
            ("-webkit-appearance:none", "", None),
            ("-webkit-appearance:none;appearance:auto", "", Some(110.0)),
            ("display:block", "size=3", None),
        ] {
            let (dom, layout) = render_form_fixture(&format!(
                r#"<!doctype html><body style="margin:0"><select id=control {attrs}
                style="vertical-align:top;box-sizing:border-box;width:120px;height:37px;
                padding:0;border:1px solid black;color:red;{css}"><option selected>Choice</option></select>"#
            ));
            let node = dom.get_by_id("control").unwrap();
            let mut indicators = layout.paint.primitives.iter().filter_map(|command| {
                let DisplayCommand::Stroke {
                    shape: PaintShape::Path(path),
                    brush: PaintBrush::Solid(PaintColor::Rgba(255, 0, 0, 255)),
                    ..
                } = command
                else {
                    return None;
                };
                let [
                    PathElement::MoveTo(left),
                    PathElement::LineTo(tip),
                    PathElement::LineTo(right),
                ] = path.as_slice()
                else {
                    return None;
                };
                assert!(tip.y > left.y && tip.y > right.y);
                Some(tip.x)
            });
            assert_eq!(indicators.next(), tip, "{css} {attrs}");
            assert_eq!(indicators.next(), None, "{css} {attrs}");
            let (label, clip) = layout
                .paint
                .primitives
                .iter()
                .find_map(|command| match command {
                    DisplayCommand::GlyphRun {
                        shaped,
                        node: painted,
                        clip: Some(clip),
                        ..
                    } if *painted == node => Some((&shaped.text, clip)),
                    _ => None,
                })
                .expect("selected label");
            assert_eq!(label, "Choice", "{css} {attrs}");
            assert_eq!(
                clip.x,
                if tip == Some(10.0) { 19.0 } else { 1.0 },
                "{css} {attrs}"
            );
            assert_eq!(
                clip.width,
                if tip.is_some() { 100.0 } else { 118.0 },
                "{css} {attrs}"
            );
        }
    }

    #[test]
    fn gradient_border_images_slice_the_border_image_area() {
        // CSS Backgrounds 3 #border-image-source takes any <image>, and
        // #border-image-slice sizes one without natural dimensions (a
        // gradient) to the border image area. Each region paints its slice
        // of the gradient, mapped onto it, in place of the border style.
        let html = r#"<body style="margin:0"><div style="width:100px;height:40px;border:10px solid red;border-image:linear-gradient(blue, green) 10"></div></body>"#;
        let (_, layout) = render_fixture_with_images(html, &Default::default());
        let commands = &layout.paint.primitives;
        let gradients: Vec<CssRect> = commands
            .windows(3)
            .filter_map(|window| match window {
                [
                    DisplayCommand::PushTransform(_),
                    DisplayCommand::Fill {
                        shape: PaintShape::Rect(source),
                        brush: PaintBrush::LinearGradient { .. },
                    },
                    DisplayCommand::PopTransform,
                ] => Some(*source),
                _ => None,
            })
            .collect();
        // Four corners and four stretched edges of the 120x60 gradient.
        assert_eq!(gradients.len(), 8, "{gradients:?}");
        assert!(gradients.contains(&CssRect::new(0.0, 0.0, 10.0, 10.0)));
        assert!(gradients.contains(&CssRect::new(10.0, 0.0, 100.0, 10.0)));
        assert!(gradients.contains(&CssRect::new(110.0, 50.0, 10.0, 10.0)));
        assert!(!commands.iter().any(|command| matches!(
            command,
            DisplayCommand::Fill { brush: PaintBrush::Solid(color), .. }
                | DisplayCommand::Stroke { brush: PaintBrush::Solid(color), .. }
                if *color == PaintColor::Rgba(255, 0, 0, 255)
        )));
    }

    #[test]
    fn round_border_image_tiles_meet_on_whole_pixels() {
        // CSS Backgrounds 3 #border-image-repeat: `round` rescales the tiles
        // to fill the edge exactly, here three 33.33px tiles along a 100px
        // edge. Each tile was drawn at its fractional position, so two
        // antialiased edges shared a pixel and the page showed through.
        let html = r#"<body style="margin:0"><div style="margin:20px;width:100px;height:30px;
            border:15px solid transparent;border-image:url(https://example.test/c.png) 15 round">
            </div></body>"#;
        let images = [("https://example.test/c.png".to_string(), (69, 69))]
            .into_iter()
            .collect();
        let (_, layout) = render_fixture_with_images(html, &images);
        let mut tiles: Vec<CssRect> = layout
            .paint
            .primitives
            .iter()
            .filter_map(|command| match command {
                DisplayCommand::Image { rect, .. }
                    if rect.y == 20.0 && rect.x >= 35.0 && rect.x < 135.0 =>
                {
                    Some(*rect)
                }
                _ => None,
            })
            .collect();
        tiles.sort_by(|a, b| a.x.total_cmp(&b.x));
        assert_eq!(tiles.len(), 3, "{tiles:?}");
        let mut edge = 35.0;
        for tile in &tiles {
            assert_eq!(tile.x, edge, "{tiles:?}");
            edge = tile.x + tile.width;
            assert_eq!(edge, edge.round(), "{tiles:?}");
        }
        assert_eq!(edge, 135.0);
    }

    #[test]
    fn stretched_images_paint_with_fill_unless_their_size_is_unknown() {
        // css-images-3 §5.5: the initial object-fit, fill, stretches the
        // image over a box whose ratio differs; layout already resolved it.
        // An image still loading keeps its ratio inside the provisional box.
        let html = r#"<body style="margin:0"><img src="https://example.test/r.png" width=200 height=10></body>"#;
        for (known, expected) in [(true, ImageFit::Fill), (false, ImageFit::Contain)] {
            let images = if known {
                [("https://example.test/r.png".to_string(), (40, 20))]
                    .into_iter()
                    .collect()
            } else {
                Default::default()
            };
            let (_, layout) = render_fixture_with_images(html, &images);
            let fit = layout
                .paint
                .primitives
                .iter()
                .find_map(|command| match command {
                    DisplayCommand::Image { fit, .. } => Some(*fit),
                    _ => None,
                });
            assert_eq!(fit, Some(expected), "known={known}");
        }
    }

    #[test]
    fn canvases_stretch_their_bitmap_over_the_box() {
        // HTML #the-canvas-element: the natural dimensions are the bitmap's,
        // and the initial object-fit, fill, stretches it like an image's
        // (css-images-3 §5.5); a canvas has no image source to wait for.
        for display in ["inline", "block"] {
            let mut dom = Dom::parse_document(&format!(
                r#"<body style="margin:0"><canvas id=c width=100 height=100 style="display:{display};width:200px;height:100px"></canvas></body>"#
            ));
            let canvas = dom.get_by_id("c").unwrap();
            dom.canvases
                .borrow_mut()
                .insert(canvas, crate::canvas::Canvas::new(100, 100, true).unwrap());
            dom.set_render_clickables(Default::default(), true);
            let layout = crate::layout2::lay_out_graphical(
                &dom,
                &Url::parse("https://example.test/").unwrap(),
                crate::layout2::Viewport::new(800., 600.),
                &[],
                &Default::default(),
                &Default::default(),
            );
            let image = layout
                .paint
                .primitives
                .iter()
                .find_map(|command| match command {
                    DisplayCommand::Image { fit, rect, .. } => {
                        Some((*fit, rect.width, rect.height))
                    }
                    _ => None,
                });
            assert_eq!(image, Some((ImageFit::Fill, 200.0, 100.0)), "{display}");
        }
    }

    #[test]
    fn inline_boxes_paint_sliced_backgrounds_and_borders_per_line() {
        // CSS 2.2 Appendix E / CSS Backgrounds 3 #box-decoration-break: a
        // wrapped span paints one background per line over its content area
        // (not the 24px line height); its start border appears only on the
        // first fragment. An undecorated span paints nothing of its own.
        let (dom, layout) = render_fixture(
            r#"<body style="margin:0;font:16px/24px sans-serif;width:200px"><p style="margin:0">a <span id=s style="background:#ff0000;padding:0 5px;border-left:3px solid #0000ff">long text that wraps across lines</span> b <span>plain</span></p>"#,
        );
        let span = dom.get_by_id("s").unwrap();
        let fills = |color: PaintColor| {
            layout
                .paint
                .primitives
                .iter()
                .filter_map(|command| match command {
                    DisplayCommand::Fill {
                        shape: PaintShape::Rect(rect),
                        brush: PaintBrush::Solid(fill),
                    } if *fill == color => Some(*rect),
                    _ => None,
                })
                .collect::<Vec<_>>()
        };
        let red = fills(PaintColor::Rgba(255, 0, 0, 255));
        assert_eq!(red.len(), 2, "{red:?}");
        assert!(
            red.iter()
                .all(|rect| rect.height > 14.0 && rect.height < 24.0),
            "{red:?}"
        );
        assert!(red[0].x > 10.0, "{red:?}");
        assert!(
            red[1].x.abs() < 0.01,
            "continuation starts at the line edge: {red:?}"
        );
        assert!(red[1].y > red[0].y + 20.0, "{red:?}");
        let blue = layout
            .paint
            .primitives
            .iter()
            .filter(|command| {
                matches!(command, DisplayCommand::Fill { brush: PaintBrush::Solid(color), .. }
                    if *color == PaintColor::Rgba(0, 0, 255, 255))
            })
            .count();
        assert_eq!(blue, 1, "start border on the first fragment only");
        assert!(layout.boxes.contains_key(&span));
    }

    #[test]
    fn empty_inline_boxes_paint_their_measured_backgrounds_and_borders() {
        // CSS 2 #inline-non-replaced / §10.8 / Appendix E #each-box:
        // an empty inline's padding and borders paint around its own font
        // content area, independently of the line height. CSS 2 §9.4.3 moves
        // the decorations and CSSOM View geometry together.
        let purple = PaintColor::Rgba(223, 168, 250, 255);
        let mut content_top = None;
        for (extra, border, dx, dy) in [
            ("", 0.0, 0.0, 0.0),
            ("border:2px solid #2174c9", 2.0, 0.0, 0.0),
            (
                "border:2px solid #2174c9;position:relative;left:17px;top:6px",
                2.0,
                17.0,
                6.0,
            ),
        ] {
            let (dom, layout) = render_fixture(&format!(
                r#"<!doctype html><body style="margin:20px;background:white;font:20px/40px serif"><div id=parent><span id=empty style="padding-left:10px;background:#dfa8fa;{extra}"></span></div></body>"#,
            ));
            let measured = layout.boxes[&dom.get_by_id("empty").unwrap()];
            assert_eq!(measured.left, 20.0 + dx, "{extra}: {measured:?}");
            assert_eq!(measured.width, 10.0 + 2.0 * border);
            assert!(measured.height > 2.0 * border, "{extra}: {measured:?}");
            assert_eq!(layout.boxes[&dom.get_by_id("parent").unwrap()].height, 40.0);
            let top = measured.top + border - dy;
            let initial_top = *content_top.get_or_insert(top);
            assert!((top - initial_top).abs() < 0.01, "{extra}: {measured:?}");
            let fills: Vec<_> = layout
                .paint
                .primitives
                .iter()
                .filter_map(|command| match command {
                    DisplayCommand::Fill {
                        shape: PaintShape::Rect(rect),
                        brush: PaintBrush::Solid(color),
                    } if *color == purple => Some(*rect),
                    _ => None,
                })
                .collect();
            assert_eq!(fills.len(), 1, "{extra}: {fills:?}");
            let fill = fills[0];
            for (painted, expected) in [
                (fill.x, measured.left),
                (fill.y, measured.top),
                (fill.width, measured.width),
                (fill.height, measured.height),
            ] {
                assert!(
                    (f64::from(painted) - expected).abs() < 0.01,
                    "{extra}: {fill:?} {measured:?}"
                );
            }
            let frame =
                crate::render::headless::render_paint(&layout.paint, CssSize::new(800., 600.))
                    .unwrap();
            let pixel = |x: usize, y: usize| frame.pixels[(y * 800 + x) * 4..][..3].to_vec();
            let middle_y = (measured.top + measured.height / 2.0).floor() as usize;
            let inside_x = (measured.left + border + 3.0) as usize;
            assert_eq!(pixel(inside_x, middle_y), [223, 168, 250], "{extra}");
            assert_eq!(pixel(measured.left as usize - 1, middle_y), [255; 3]);
            if border > 0.0 {
                for (x, y) in [
                    (measured.left as usize, middle_y),
                    ((measured.left + measured.width - 1.0) as usize, middle_y),
                    (inside_x, measured.top.ceil() as usize),
                    (
                        inside_x,
                        (measured.top + measured.height).floor() as usize - 1,
                    ),
                ] {
                    assert_eq!(pixel(x, y), [33, 116, 201], "{extra}: ({x}, {y})");
                }
            }
        }
    }

    #[test]
    fn empty_inline_boxes_with_hidden_visibility_keep_geometry_without_paint() {
        // CSS 2 #visibility: a hidden box still affects layout but paints
        // neither its background nor its borders, including at a relative
        // positioning offset.
        let (dom, layout) = render_fixture(
            r#"<!doctype html><body style="margin:20px;background:white;font:20px/40px serif"><div id=parent><span id=empty style="padding-left:10px;border:2px solid #2174c9;background:#dfa8fa;position:relative;left:17px;top:6px;visibility:hidden"></span></div></body>"#,
        );
        let measured = layout.boxes[&dom.get_by_id("empty").unwrap()];
        assert_eq!((measured.left, measured.width), (37.0, 14.0));
        assert!(measured.height > 4.0);
        assert_eq!(layout.boxes[&dom.get_by_id("parent").unwrap()].height, 40.0);
        for command in &layout.paint.primitives {
            if let DisplayCommand::Fill {
                brush: PaintBrush::Solid(color),
                ..
            }
            | DisplayCommand::Stroke {
                brush: PaintBrush::Solid(color),
                ..
            } = command
            {
                assert!(
                    !matches!(
                        color,
                        PaintColor::Rgba(223, 168, 250, 255) | PaintColor::Rgba(33, 116, 201, 255)
                    ),
                    "hidden inline decoration: {command:?}"
                );
            }
        }
        let frame =
            crate::render::headless::render_paint(&layout.paint, CssSize::new(800., 600.)).unwrap();
        let x = measured.left as usize;
        let y = (measured.top + measured.height / 2.0) as usize;
        assert_eq!(&frame.pixels[(y * 800 + x) * 4..][..3], &[255; 3]);
    }

    #[test]
    fn an_inline_box_paints_its_own_fonts_content_area() {
        // CSS 2 #inline-non-replaced / #inline-box-height: neither a
        // descendant's larger font nor an image stretches an inline box's
        // background; it paints the border area CSSOM View reports.
        let (dom, layout) = render_fixture(
            r#"<body style="margin:0;font:16px/60px sans-serif"><p style="margin:0">x<a id=m style="font-size:10px;background:#ff0000">y<span style="font-size:32px">Z</span></a></p><p style="margin:0"><a id=l style="background:#0000ff"><img src="i.png" width=88 height=80></a></p>"#,
        );
        for (id, color) in [
            ("m", PaintColor::Rgba(255, 0, 0, 255)),
            ("l", PaintColor::Rgba(0, 0, 255, 255)),
        ] {
            let painted = layout
                .paint
                .primitives
                .iter()
                .filter_map(|command| match command {
                    DisplayCommand::Fill {
                        shape: PaintShape::Rect(rect),
                        brush: PaintBrush::Solid(fill),
                    } if *fill == color => Some(*rect),
                    _ => None,
                })
                .collect::<Vec<_>>();
            let measured = layout.boxes[&dom.get_by_id(id).unwrap()];
            assert_eq!(painted.len(), 1, "#{id}: {painted:?}");
            assert!(
                (f64::from(painted[0].y) - measured.top).abs() < 0.01
                    && (f64::from(painted[0].height) - measured.height).abs() < 0.01,
                "#{id}: {painted:?} {measured:?}"
            );
            assert!(measured.height < 24.0, "#{id}: {measured:?}");
        }
    }

    #[test]
    fn a_single_color_stop_paints_its_solid_color() {
        // CSS Images 4 #color-stop-syntax: a color stop list may have one
        // stop, and `<color> 0 0` is one stop with two positions. Mask
        // compositing idioms paint `linear-gradient(#000 0 0)` layers.
        let pixel = render_pixels(
            r#"<!doctype html><body style="margin:0;background:white"><style>
            div{position:absolute;top:0;width:40px;height:40px}</style>
            <div style="left:0;background:linear-gradient(#00f 0 0)"></div>
            <div style="left:50px;background:radial-gradient(red)"></div>
            <div style="left:100px;background:conic-gradient(from 90deg,#0f0)"></div>
            <div style="left:150px;background:repeating-linear-gradient(to right,#00f 5px)"></div>"#,
        );
        for (x, color) in [
            (20, [0, 0, 255]),
            (70, [255, 0, 0]),
            (120, [0, 255, 0]),
            (170, [0, 0, 255]),
        ] {
            assert_eq!(pixel(x, 2), color, "x={x}");
            assert_eq!(pixel(x - 18, 38), color, "x={x}");
        }
    }

    #[test]
    fn gradient_color_stops_follow_the_fixup_rules() {
        // CSS Images 3 #color-stop-syntax / #color-stop-fixup: lengths are
        // fractions of the 100px gradient line, positions never decrease,
        // unpositioned stops are spaced evenly, a stop may carry two
        // positions, and a color hint adds a curved transition.
        let offsets = |value: &str| {
            let Some(PaintBrush::LinearGradient { stops, .. }) = parse_gradient(
                value,
                CssRect::new(0.0, 0.0, 100.0, 40.0),
                LengthBasis::fixed(),
            ) else {
                panic!("{value}")
            };
            stops
                .iter()
                .map(|stop| (stop.offset * 100.0).round())
                .collect::<Vec<_>>()
        };
        assert_eq!(
            offsets("linear-gradient(90deg,red 1px,blue 1px)"),
            [1.0, 1.0]
        );
        assert_eq!(
            offsets("linear-gradient(90deg,red 40%,blue 10%)"),
            [40.0, 40.0]
        );
        assert_eq!(
            offsets("linear-gradient(90deg,red,lime,blue 50px,white,black)"),
            [0.0, 25.0, 50.0, 75.0, 100.0]
        );
        assert_eq!(
            offsets("linear-gradient(90deg,red 20px 40px,blue)"),
            [20.0, 40.0, 100.0]
        );
        let hinted = offsets("linear-gradient(90deg,black,20%,white)");
        assert_eq!(hinted.len(), 17);
        assert_eq!((hinted[0], hinted[16]), (0.0, 100.0));
        // A midpoint hint is the ordinary linear transition.
        assert_eq!(
            offsets("linear-gradient(90deg,black,50%,white)"),
            [0.0, 100.0]
        );
        for invalid in [
            "linear-gradient(red,10%)",
            "linear-gradient(10%,red,blue)",
            "linear-gradient(red,10%,20%,blue)",
            "linear-gradient(red 1px 2px 3px,blue)",
        ] {
            assert!(
                parse_gradient(
                    invalid,
                    CssRect::new(0.0, 0.0, 10.0, 10.0),
                    LengthBasis::fixed()
                )
                .is_none(),
                "{invalid}"
            );
        }
    }

    #[test]
    fn gradient_color_stops_accept_color_mix() {
        // CSS Images 3 #color-stop-syntax takes any <color>, including CSS
        // Color 5 color-mix() (blog.google's article hero background).
        let Some(PaintBrush::LinearGradient { stops, .. }) = parse_gradient(
            "linear-gradient(0deg,color-mix(in sRGB,#fff 40%,transparent) 0%,\
             color-mix(in srgb,#bbe2ff 40%,transparent) 100%)",
            CssRect::new(0.0, 0.0, 100.0, 40.0),
            LengthBasis::fixed(),
        ) else {
            panic!("color-mix() stops parse");
        };
        let rgba = |stop: &GradientStop| {
            stop.color
                .to_alpha_color::<color::Srgb>()
                .to_rgba8()
                .to_u8_array()
        };
        assert_eq!(rgba(&stops[0]), [255, 255, 255, 102]);
        assert_eq!(rgba(&stops[stops.len() - 1]), [187, 226, 255, 102]);
    }

    #[test]
    fn unloaded_background_images_draw_nothing_but_are_requested() {
        // CSS Backgrounds 3 #background-image: an image that is still loading
        // or failed to download counts as a layer but draws nothing; the
        // background color below it still paints.
        let html = r#"<div id=tile style="width:80px;height:60px;background:#151515 url(tile.png)"></div>"#;
        let source = "https://example.test/tile.png";
        for (sizes, painted) in [
            (Default::default(), false),
            (
                [(source.to_string(), (u32::MAX, u32::MAX))]
                    .into_iter()
                    .collect(),
                false,
            ),
            ([(source.to_string(), (20, 10))].into_iter().collect(), true),
        ] {
            let (dom, layout) = render_fixture_with_images(html, &sizes);
            let node = dom.get_by_id("tile").unwrap();
            let image = layout.paint.primitives.iter().any(
                |command| matches!(command, DisplayCommand::Image { node: n, .. } if *n == node),
            );
            assert_eq!(image, painted, "{sizes:?}");
            assert!(layout.paint.primitives.iter().any(|command| matches!(
                command,
                DisplayCommand::Fill { brush: PaintBrush::Solid(color), .. }
                    if *color == PaintColor::Rgba(0x15, 0x15, 0x15, 255)
            )));
            assert_eq!(
                layout
                    .paint
                    .image_requests
                    .iter()
                    .map(|request| request.source.as_str())
                    .collect::<Vec<_>>(),
                [source]
            );
        }
    }

    #[test]
    fn image_set_backgrounds_select_type_then_density_for_canvas_and_pseudo_boxes() {
        // CSS Images 4 #image-set-notation: unsupported types are discarded
        // before deduplicating densities. The selected resolution determines
        // a raster's natural CSS size. Backgrounds 3 #body-background
        // propagates the body set to the canvas.
        let mut dom = Dom::parse_document(
            r#"<!doctype html><style>
                body {
                    margin: 0;
                    min-height: 600px;
                    background: image-set(url(unsupported.jxl) type("image/jxl"),
                        "backdrop.avif" type("IMAGE/AVIF"), url(backdrop.webp) 96dpi)
                        no-repeat center / cover;
                }
                #panel::before {
                    content: "";
                    display: block;
                    width: 120px;
                    height: 80px;
                    background: -webkit-image-set(url(chrome.png) type("image/png") calc(96dpi + 1x),
                        url(chrome-dense.png) 3dppx) no-repeat;
                }
            </style><div id="panel"></div>"#,
        );
        let base = Url::parse("https://example.test/").unwrap();
        let images = [
            ("backdrop.avif", (800, 600)),
            ("chrome.png", (100, 60)),
            ("chrome-dense.png", (120, 90)),
        ]
        .into_iter()
        .map(|(name, size)| (base.join(name).unwrap().to_string(), size))
        .collect();
        for (ratio, file, width, height) in [
            (1., "chrome.png", 50., 30.),
            (2.5, "chrome-dense.png", 40., 30.),
            (4., "chrome-dense.png", 40., 30.),
        ] {
            dom.set_device_pixel_ratio(ratio);
            let layout = crate::layout2::lay_out_graphical(
                &dom,
                &base,
                crate::layout2::Viewport::new(800., 600.),
                &[],
                &Default::default(),
                &images,
            );
            let backdrop = base.join("backdrop.avif").unwrap();
            let chrome = base.join(file).unwrap();
            let backdrop_tile = ImageHandle::for_source(backdrop.as_str());
            let chrome_tile = ImageHandle::for_source(chrome.as_str());
            let tiles: Vec<_> = layout
                .paint
                .primitives
                .iter()
                .filter_map(|command| match command {
                    DisplayCommand::Image { rect, handle, .. } => Some((*handle, *rect)),
                    _ => None,
                })
                .collect();
            assert_eq!(
                tiles,
                [
                    (backdrop_tile, CssRect::new(0., 0., 800., 600.)),
                    (chrome_tile, CssRect::new(0., 0., width, height)),
                ]
            );
            let sources: Vec<_> = layout
                .paint
                .image_requests
                .iter()
                .map(|request| request.source.as_str())
                .collect();
            assert_eq!(sources, [backdrop.as_str(), chrome.as_str()]);
        }
    }

    #[test]
    fn image_set_background_distinguishes_invalid_declarations_from_unusable_candidates() {
        // An unsupported MIME type leaves a syntactically valid image-set
        // with no visible layer. A negative literal is outside the CSS
        // Values 4 #resolution range and the preceding declaration survives.
        let (_, layout) = render_fixture(
            r#"<!doctype html><style>
                div { width: 50px; height: 50px; background-image: url(fallback.png); }
                #invalid { background-image: image-set(url(negative.png) -1x); }
                #unsupported { background-image: image-set(url(unsupported.png) type("image/unknown")); }
                #gradient { background-image: image-set(linear-gradient(red, blue)); }
            </style><div id="invalid"></div><div id="unsupported"></div><div id="gradient"></div>"#,
        );
        let sources: Vec<_> = layout
            .paint
            .image_requests
            .iter()
            .map(|request| request.source.as_str())
            .collect();
        assert_eq!(sources, ["https://example.test/fallback.png"]);
        assert!(layout.paint.primitives.iter().any(|command| matches!(
            command,
            DisplayCommand::Fill {
                brush: PaintBrush::LinearGradient { .. },
                ..
            }
        )));
    }

    /// A 4x4 alpha mask: opaque top-left and bottom-right quadrants.
    const QUAD_MASK: &str = "data:image/png;base64,iVBORw0KGgoAAAANSUhEUgAAAAQAAAAECAYAAACp8Z5+AAAAHUlEQVR42mNgYGD4D8UMDAwMDEwMaIARif0fqwoAklwDA/dBqfEAAAAASUVORK5CYII=";

    #[test]
    fn mask_layers_multiply_the_whole_stacking_context() {
        // CSS Masking 1 #the-mask-image-rendering-model: the element and its
        // descendants are masked as one group; #MaskValues: uncovered areas
        // (here the overflowing child below the border box) are transparent.
        let html = format!(
            r#"<!doctype html><body style="margin:0;background:white"><style>
            div{{position:absolute;width:100px;height:50px;background:red}}
            .kid{{display:block;position:relative;left:20px;top:30px;width:20px;height:50px;background:blue}}
            </style>
            <div style="left:0;top:0;mask-image:linear-gradient(to right,#000 50%,transparent 50%)"><span class=kid></span></div>
            <div style="left:150px;top:0;padding:10px;border:10px solid #0c0;width:60px;height:30px;
              mask:linear-gradient(#000,#000) content-box,linear-gradient(#000,#000);
              -webkit-mask-composite:xor;mask-composite:exclude"></div>
            <div style="left:300px;top:0;mask-image:linear-gradient(to right,white 50%,black 50%);mask-mode:luminance"></div>
            <div style="left:450px;top:0;width:80px;height:80px;-webkit-mask:url({QUAD_MASK}) 0 0/40px 40px no-repeat"></div>
            <div style="left:0;top:100px;opacity:.5;mask-image:linear-gradient(#000,#000),linear-gradient(to right,#000 50%,transparent 50%);mask-composite:intersect"></div>"#
        );
        let images = [(QUAD_MASK.to_string(), (4, 4))].into_iter().collect();
        let (_, layout) = render_fixture_with_images(&html, &images);
        let pixels = crate::render::headless::render_paint(&layout.paint, CssSize::new(800., 600.))
            .unwrap()
            .pixels;
        let pixel = |x: usize, y: usize| {
            let at = (y * 800 + x) * 4;
            [pixels[at], pixels[at + 1], pixels[at + 2]]
        };
        let (red, blue, green, white) = ([255, 0, 0], [0, 0, 255], [0, 204, 0], [255; 3]);
        assert_eq!(pixel(25, 25), red);
        assert_eq!(pixel(75, 25), white);
        assert_eq!(pixel(30, 45), blue);
        assert_eq!(pixel(30, 70), white, "overflow outside mask-clip");
        // exclude keeps the border and padding but not the content box.
        assert_eq!(pixel(155, 25), green);
        assert_eq!(pixel(165, 25), red);
        assert_eq!(pixel(200, 25), white);
        // A luminance mask takes white as opaque and black as transparent.
        assert_eq!(pixel(325, 25), red);
        assert_eq!(pixel(375, 25), white);
        // A sized, unrepeated url() mask keeps its opaque quadrants only.
        assert_eq!(pixel(460, 10), red);
        assert_eq!(pixel(480, 10), white);
        assert_eq!(pixel(460, 30), white);
        assert_eq!(pixel(480, 30), red);
        assert_eq!(pixel(500, 60), white);
        // Opacity applies after the intersected mask.
        let faded = pixel(25, 125);
        assert!(
            faded[0] == 255 && (120..=135).contains(&faded[1]),
            "{faded:?}"
        );
        assert_eq!(pixel(75, 125), white);
    }

    #[test]
    fn mask_images_are_requested_and_hide_content_until_loaded() {
        // CSS Masking 1 #the-mask-image: a mask image that has not loaded
        // (or failed to) is a transparent black layer. Masking does not
        // clip hit testing, so the group bound is a layer clip, not PushClip.
        let html = r#"<div id=m style="width:80px;height:60px;background:red;-webkit-mask-image:url(dots.png)">x</div>"#;
        // #priv-sec: a mask image is a CORS request in Anonymous mode.
        let source = crate::img::cors_image_source(
            "https://example.test/dots.png",
            crate::http::CredentialsMode::SameOrigin,
        );
        let source = source.as_str();
        for (sizes, loaded) in [
            (Default::default(), false),
            ([(source.to_string(), (20, 10))].into_iter().collect(), true),
        ] {
            let (dom, layout) = render_fixture_with_images(html, &sizes);
            let node = dom.get_by_id("m").unwrap();
            assert_eq!(
                layout
                    .paint
                    .image_requests
                    .iter()
                    .map(|request| request.source.as_str())
                    .collect::<Vec<_>>(),
                [source]
            );
            let commands = &layout.paint.primitives;
            let outer = commands
                .iter()
                .position(|command| {
                    matches!(command, DisplayCommand::PushLayer(layer) if layer.clip.is_some())
                })
                .expect("masked group");
            let DisplayCommand::PushLayer(layer) = &commands[outer] else {
                unreachable!()
            };
            let clip = layer.clip.unwrap();
            let mask = commands
                .iter()
                .position(|command| {
                    matches!(command, DisplayCommand::PushLayer(layer)
                        if layer.compose == CompositeOperator::DestinationIn)
                })
                .expect("mask group");
            assert!(outer < mask);
            assert!(
                commands[outer..mask]
                    .iter()
                    .any(|command| matches!(command, DisplayCommand::HitRegion(_)))
            );
            assert!(
                !commands[outer..mask]
                    .iter()
                    .any(|command| matches!(command, DisplayCommand::PushClip(PaintShape::Rect(rect)) if *rect == clip))
            );
            let tile = commands[mask..].iter().find_map(|command| match command {
                DisplayCommand::Image { node: n, rect, .. } if *n == node => Some(*rect),
                _ => None,
            });
            if loaded {
                assert_eq!(clip.width, 80.);
                assert_eq!(tile.map(|rect| (rect.width, rect.height)), Some((20., 10.)));
            } else {
                assert_eq!(clip.width * clip.height, 0.);
                assert_eq!(tile, None);
            }
        }
    }

    #[test]
    fn frame_style_urls_resolve_against_the_frame_document() {
        // CSS Values 4 #relative-urls and #style-resource-base-url: a url()
        // from a frame's <style> sheet or style attribute resolves against
        // the frame Document's base URL, not the embedding page's.
        let mut dom = Dom::parse_document(
            r#"<body style="margin:0"><iframe id=f style="width:300px;height:200px;border:0"></iframe>"#,
        );
        let frame = dom.get_by_id("f").unwrap();
        dom.install_frame_document(
            frame,
            r#"<style>#s { background-image: url(b.png) } #g::before { content: url(gen.png) }</style>
               <body style="margin:0">
               <div id=s style="width:20px;height:20px"></div>
               <div style="width:20px;height:20px;background-image:url('r.png')"></div>
               <div style="width:20px;height:20px;border:4px solid;border-image:url(e.png) 1"></div>
               <ul style="list-style-image:url(m.png)"><li>item</li></ul>
               <div id=g></div></body>"#,
            "https://frame.test/dir/page.html",
        )
        .unwrap();
        let page = Url::parse("https://page.test/").unwrap();
        // The static snapshot that re-renders a script-free page for a new
        // environment flattens the frame and keeps only baked declarations.
        let snapshot = Dom::parse_document(&dom.serialize(crate::dom::DOCUMENT));
        for dom in [&dom, &snapshot] {
            let layout = crate::layout2::lay_out_graphical(
                dom,
                &page,
                crate::layout2::Viewport::new(400., 300.),
                &[],
                &Default::default(),
                &Default::default(),
            );
            let painted: Vec<_> = layout
                .paint
                .image_requests
                .iter()
                .map(|request| request.source.as_str())
                .collect();
            let collected = crate::http::collect_image_urls(
                dom,
                &page,
                crate::layout2::Viewport::new(400., 300.),
                1.0,
            )
            .all;
            // Paint requests images as it draws them (a generated image only
            // once it has natural dimensions); discovery fetches CSS images
            // other than border images ahead of paint.
            for image in ["b.png", "r.png", "e.png", "m.png"] {
                let expected = format!("https://frame.test/dir/{image}");
                assert!(
                    painted.contains(&expected.as_str()),
                    "{expected} in {painted:?}"
                );
            }
            for image in ["b.png", "r.png", "m.png", "gen.png"] {
                let expected = format!("https://frame.test/dir/{image}");
                assert!(collected.contains(&expected), "{expected} in {collected:?}");
            }
            assert!(
                !painted
                    .iter()
                    .any(|source| source.starts_with("https://page.test/")),
                "{painted:?}"
            );
        }
    }

    #[test]
    fn iframe_scrolling_reveals_offscreen_text_and_links() {
        // HTML #the-page and CSS Overflow 3 #scrolling: the child canvas
        // moves through the iframe's stationary content-box viewport.
        for overflow in ["", "overflow:auto", "overflow:scroll"] {
            let mut dom = Dom::parse_document(&format!(
                r#"<body style="margin:0;background:white"><iframe id=f
                    style="position:absolute;left:20px;top:20px;width:160px;height:80px;
                    border:3px solid blue;padding:7px;{overflow}"></iframe>"#
            ));
            let frame = dom.get_by_id("f").unwrap();
            dom.install_frame_document(
                frame,
                r#"<body style="margin:0;background:white;font:24px/32px monospace">
                    <div style="height:160px">start</div>
                    <div style="height:40px;background:lime"><a id=tail href="/end"
                        style="color:black">END OF POST</a></div></body>"#,
                "https://frame.test/",
            )
            .unwrap();
            let tail = dom.get_by_id("tail").unwrap();
            let mut layout = crate::layout2::lay_out_graphical(
                &dom,
                &Url::parse("https://page.test/").unwrap(),
                crate::layout2::Viewport::new(320., 240.),
                &[],
                &Default::default(),
                &Default::default(),
            );
            let viewport = CssSize::new(320., 240.);
            let port = layout
                .paint
                .scroll_containers
                .iter()
                .find(|s| s.node == frame)
                .unwrap()
                .viewport;
            assert_eq!(port, CssRect::new(30., 30., 160., 80.));
            let offset = 120.;
            for scrolled in [false, true] {
                layout
                    .paint
                    .scroll_containers
                    .iter_mut()
                    .find(|s| s.node == frame)
                    .unwrap()
                    .offset
                    .y = if scrolled { offset } else { 0. };
                let pixels = crate::render::headless::render_paint(&layout.paint, viewport)
                    .unwrap()
                    .pixels;
                let at = |x: usize, y: usize| &pixels[(y * 320 + x) * 4..(y * 320 + x) * 4 + 3];
                let has_text = (72..101).any(|y| {
                    (31..185).any(|x| {
                        let rgb = at(x, y);
                        rgb.iter().all(|channel| *channel < 100)
                    })
                });
                assert_eq!(
                    has_text, scrolled,
                    "{overflow}: lower text, scrolled={scrolled}"
                );
                assert_eq!(
                    at(188, 105),
                    if scrolled {
                        [0, 255, 0]
                    } else {
                        [255, 255, 255]
                    }
                );
                assert_eq!(
                    at(195, 100),
                    [255, 255, 255],
                    "content must stay inside the frame padding"
                );
                assert_eq!(
                    at(100, 125),
                    [255, 255, 255],
                    "content must stay above the frame bottom"
                );
                let hits = crate::render::page_element_hits_at(
                    &layout.paint,
                    viewport,
                    CssPoint::default(),
                    CssPoint::new(40., 80.),
                );
                assert_eq!(
                    hits.iter().any(|hit| hit.node == tail),
                    scrolled,
                    "the newly visible link must be clickable"
                );
            }
        }
    }

    #[test]
    fn repeated_background_tiles_meet_without_seams() {
        // Tiles 10.5px tall: their shared edges fall mid-pixel unless
        // snapped, and the black background showed through each seam.
        let dom = Dom::parse_document(
            "<body style='margin:0'><div style='width:40px;height:60px;background:black \
             linear-gradient(lime,lime) 0 0/10.5px 10.5px'></div>",
        );
        let layout = crate::layout2::lay_out_graphical(
            &dom,
            &Url::parse("https://page.test/").unwrap(),
            crate::layout2::Viewport::new(60., 60.),
            &[],
            &Default::default(),
            &Default::default(),
        );
        let pixels = crate::render::headless::render_paint(&layout.paint, CssSize::new(60., 60.))
            .unwrap()
            .pixels;
        for y in 0..60 {
            for x in 0..40 {
                let pixel = &pixels[(y * 60 + x) * 4..][..3];
                assert_eq!(pixel, [0, 255, 0], "({x}, {y})");
            }
        }
    }

    #[test]
    fn zero_and_unbounded_background_tilings_paint_nothing() {
        // CSS Backgrounds 3 #background-size: a size resolving to zero is not
        // displayed (daisyUI's `calc(var(--noise,0)*100%)` noise layer). A tile
        // too small to repeat within the tile budget paints nothing either,
        // instead of millions of commands; ordinary tilings are unaffected.
        let render = |layer: &str| {
            let dom = Dom::parse_document(&format!(
                "<body style='margin:0'><div style='width:400px;height:200px;\
                 background:black {layer}'></div>"
            ));
            let layout = crate::layout2::lay_out_graphical(
                &dom,
                &Url::parse("https://page.test/").unwrap(),
                crate::layout2::Viewport::new(400., 200.),
                &[],
                &Default::default(),
                &Default::default(),
            );
            let primitives = layout.paint.primitives.len();
            let pixels =
                crate::render::headless::render_paint(&layout.paint, CssSize::new(400., 200.))
                    .unwrap()
                    .pixels;
            (primitives, pixels[(100 * 400 + 200) * 4..][..3].to_vec())
        };
        let (baseline, _) = render("");
        for layer in [
            "linear-gradient(lime,lime) 0 0/0% auto",
            "linear-gradient(lime,lime) 0 0/calc(0 * 100%)",
            "linear-gradient(lime,lime) 0 0/10px 0px",
            "repeating-linear-gradient(to right,lime 0%,lime 50%) 0 0/0% auto",
            "linear-gradient(lime,lime) 0 0/0.05px 0.05px",
            "linear-gradient(lime,lime) 0 0/0.05px 0.05px space",
        ] {
            let (primitives, pixel) = render(layer);
            assert_eq!(pixel, [0, 0, 0], "{layer}");
            assert!(
                primitives <= baseline + 8,
                "{layer}: {primitives} primitives"
            );
        }
        let (primitives, pixel) = render("linear-gradient(lime,lime) 0 0/10px 10px");
        assert_eq!(pixel, [0, 255, 0]);
        assert!(
            primitives > baseline + 800,
            "each tile is a primitive: {primitives}"
        );
    }

    #[test]
    fn the_color_scheme_sets_the_canvas_frames_and_control_surfaces() {
        // CSS Color Adjust 1 #color-scheme-effect: a dark root paints a dark
        // Canvas; an iframe whose document's scheme differs gets an opaque
        // canvas; controls take Field. Light text alone changes nothing.
        let pixels = |html: &str, frame: Option<&str>| {
            let mut dom = Dom::parse_document(html);
            if let Some(markup) = frame {
                let id = dom.get_by_id("f").unwrap();
                dom.install_frame_document(id, markup, "https://frame.test/")
                    .unwrap();
            }
            let layout = crate::layout2::lay_out_graphical(
                &dom,
                &Url::parse("https://page.test/").unwrap(),
                crate::layout2::Viewport::new(200., 120.),
                &[],
                &Default::default(),
                &Default::default(),
            );
            crate::render::headless::render_paint(&layout.paint, CssSize::new(200., 120.))
                .unwrap()
                .pixels
        };
        let at = |pixels: &[u8], x: usize, y: usize| pixels[(y * 200 + x) * 4..][..3].to_vec();
        let dark = pixels(
            "<meta name=color-scheme content=dark><body style=margin:0><textarea              style='width:80px;height:40px;margin:50px 0 0 50px'></textarea>",
            None,
        );
        assert_eq!(at(&dark, 10, 10), [28, 27, 34], "dark Canvas");
        assert_eq!(at(&dark, 90, 70), [43, 42, 51], "dark Field");
        let light_text = pixels(
            "<body style='margin:0;color:#eee'><textarea              style='width:80px;height:40px;margin:50px 0 0 50px'></textarea>",
            None,
        );
        assert_eq!(at(&light_text, 10, 10), [255, 255, 255]);
        assert_eq!(at(&light_text, 90, 70), [255, 255, 255], "light Field");
        let framed = pixels(
            "<body style='margin:0;background:#fc0'><iframe id=f              style='border:0;width:100px;height:100px'></iframe>",
            Some("<meta name=color-scheme content=dark><body>"),
        );
        assert_eq!(at(&framed, 50, 50), [28, 27, 34], "opaque dark canvas");
        assert_eq!(at(&framed, 150, 50), [255, 204, 0]);
        let same = pixels(
            "<body style='margin:0;background:#fc0'><iframe id=f              style='border:0;width:100px;height:100px'></iframe>",
            Some("<body>"),
        );
        assert_eq!(at(&same, 50, 50), [255, 204, 0], "transparent canvas");
    }

    #[test]
    fn a_fixed_frame_canvas_background_uses_the_frame_viewport() {
        // CSS Backgrounds 3 #background-attachment: `fixed` is relative to
        // the viewport of the element's document, here the iframe's, and the
        // frame's canvas paints only within it.
        let mut dom = Dom::parse_document(
            r#"<body style="margin:0"><iframe id=f style="position:absolute;left:30px;top:0;
                width:100px;height:100px;border:0"></iframe></body>"#,
        );
        let frame = dom.get_by_id("f").unwrap();
        dom.install_frame_document(
            frame,
            r#"<body style="margin:0;background:black linear-gradient(to right,red 50%,lime 50%)
                0 0/20px 20px fixed"><div style="height:300px"></div></body>"#,
            "https://frame.test/",
        )
        .unwrap();
        let layout = crate::layout2::lay_out_graphical(
            &dom,
            &Url::parse("https://page.test/").unwrap(),
            crate::layout2::Viewport::new(200., 120.),
            &[],
            &Default::default(),
            &Default::default(),
        );
        let pixels = crate::render::headless::render_paint(&layout.paint, CssSize::new(200., 120.))
            .unwrap()
            .pixels;
        let at = |x: usize, y: usize| &pixels[(y * 200 + x) * 4..(y * 200 + x) * 4 + 3];
        assert_eq!(at(35, 50), [255, 0, 0], "tiles start at the frame's edge");
        assert_eq!(at(45, 50), [0, 255, 0]);
        assert_eq!(at(170, 50), [255, 255, 255], "nothing outside the frame");
        assert_eq!(at(10, 50), [255, 255, 255]);
    }

    #[test]
    fn a_translucent_root_background_covers_the_opaque_canvas() {
        // CSS Color Adjust 1 #color-scheme-effect: the canvas surface is the
        // opaque Canvas color, and the root's propagated background is
        // drawn over it (Blink: rgb(167,139,131) for #73473aa1 over white).
        let dom = Dom::parse_document(
            "<!doctype html><body style='margin:0;background-color:#73473aa1'></body>",
        );
        let layout = crate::layout2::lay_out_graphical(
            &dom,
            &Url::parse("https://page.test/").unwrap(),
            crate::layout2::Viewport::new(40., 30.),
            &[],
            &Default::default(),
            &Default::default(),
        );
        assert_eq!(
            layout.paint.background,
            Some(PaintColor::Rgba(167, 139, 131, 255))
        );
    }

    #[test]
    fn blended_canvas_backgrounds_are_isolated_from_the_canvas_surface() {
        // CSS Compositing 1 #background-blend-mode and #isolatedgroups: the
        // canvas background's layers blend inside an isolated group whose
        // initial backdrop is transparent black, not with the white canvas
        // surface (CSS Backgrounds 3 §2.11.1) or an embedding document.
        // Overlay of 50% black over rgb(51,102,153) gives rgb(25,51,102) in
        // Gecko and Blink; blending with white would leave white.
        const LAYERS: &str = "background-image:linear-gradient(rgba(0,0,0,.5),rgba(0,0,0,.5)),\
            linear-gradient(rgb(51,102,153),rgb(51,102,153));background-blend-mode:overlay";
        let pixels = |html: &str, frame: Option<&str>| {
            let mut dom = Dom::parse_document(html);
            if let Some(markup) = frame {
                let id = dom.get_by_id("f").unwrap();
                dom.install_frame_document(id, markup, "https://frame.test/")
                    .unwrap();
            }
            let layout = crate::layout2::lay_out_graphical(
                &dom,
                &Url::parse("https://page.test/").unwrap(),
                crate::layout2::Viewport::new(200., 120.),
                &[],
                &Default::default(),
                &Default::default(),
            );
            crate::render::headless::render_paint(&layout.paint, CssSize::new(200., 120.))
                .unwrap()
                .pixels
        };
        let at = |pixels: &[u8], x: usize, y: usize| pixels[(y * 200 + x) * 4..][..3].to_vec();
        let close = |actual: Vec<u8>, expected: [u8; 3], what: &str| {
            assert!(
                actual.iter().zip(expected).all(|(a, e)| a.abs_diff(e) <= 1),
                "{what}: {actual:?}"
            );
        };
        for (html, what) in [
            (
                format!("<!doctype html><body style='height:20px;{LAYERS}'>"),
                "propagated body",
            ),
            (
                format!("<!doctype html><html style='{LAYERS}'><body style='height:20px'>"),
                "root",
            ),
            (
                format!(
                    "<!doctype html><body style='height:20px;{LAYERS};background-attachment:fixed'>"
                ),
                "fixed layers",
            ),
        ] {
            let page = pixels(&html, None);
            close(at(&page, 50, 10), [25, 51, 102], what);
            close(at(&page, 50, 100), [25, 51, 102], what);
        }
        // A translucent color is the group's bottom layer and is painted once.
        let translucent = pixels(
            "<!doctype html><body style='background:rgba(0,0,255,.5) \
             linear-gradient(red,red);background-blend-mode:multiply'>",
            None,
        );
        close(at(&translucent, 50, 50), [128, 0, 0], "translucent color");
        // A fixed bottom layer over a translucent color: the scrolling top
        // layer still blends with it (Chromium gives rgb(12,141,38)).
        let mixed = pixels(
            &format!(
                "<!doctype html><body style='height:20px;background-color:rgba(0,255,0,.5);\
                 {LAYERS};background-attachment:scroll,fixed'>"
            ),
            None,
        );
        close(
            at(&mixed, 50, 50),
            [13, 140, 38],
            "fixed and scrolling layers",
        );
        let framed = pixels(
            "<body style='margin:0;background:white'><iframe id=f \
             style='border:0;width:100px;height:100px'></iframe>",
            Some(&format!("<body style='{LAYERS}'>")),
        );
        close(at(&framed, 50, 50), [25, 51, 102], "iframe canvas");
        close(at(&framed, 150, 50), [255, 255, 255], "outside the frame");
    }

    #[test]
    fn iframe_scrolling_preserves_ancestor_and_descendant_clips() {
        // CSS Overflow 3 #scrolling and CSS2 #overflow: the outer clip stays
        // stationary; a clipped block within the child canvas moves with it.
        for overflow in ["hidden", "clip", "clip visible"] {
            let mut dom = Dom::parse_document(
                r#"<body style="margin:0;background:white"><div style="position:absolute;
                    left:20px;top:20px;width:140px;height:80px;overflow:hidden">
                    <iframe id=f style="width:160px;height:80px;border:0"></iframe>
                    </div></body>"#,
            );
            let frame = dom.get_by_id("f").unwrap();
            dom.install_frame_document(
                frame,
                &format!(
                    r#"<body style="margin:0;background:white">
                    <div style="height:160px"></div>
                    <div style="width:100px;height:20px;overflow:{overflow}">
                        <div style="width:200px;height:60px;background:lime;
                            transform:translateY(0)"></div></div>
                    <div style="height:100px"></div></body>"#
                ),
                "https://frame.test/",
            )
            .unwrap();
            let mut layout = crate::layout2::lay_out_graphical(
                &dom,
                &Url::parse("https://page.test/").unwrap(),
                crate::layout2::Viewport::new(320., 240.),
                &[],
                &Default::default(),
                &Default::default(),
            );
            layout
                .paint
                .scroll_containers
                .iter_mut()
                .find(|s| s.node == frame)
                .unwrap()
                .offset
                .y = 140.;
            let pixels =
                crate::render::headless::render_paint(&layout.paint, CssSize::new(320., 240.))
                    .unwrap()
                    .pixels;
            let at = |x: usize, y: usize| &pixels[(y * 320 + x) * 4..(y * 320 + x) * 4 + 3];
            assert_eq!(
                at(40, 45),
                [0, 255, 0],
                "{overflow}: scrolled block must paint"
            );
            assert_eq!(
                at(130, 45),
                [255, 255, 255],
                "{overflow}: descendant width clip"
            );
            assert_eq!(
                at(40, 70),
                if overflow == "clip visible" {
                    [0, 255, 0]
                } else {
                    [255, 255, 255]
                },
                "{overflow}: descendant height clip"
            );
            assert_eq!(
                at(165, 45),
                [255, 255, 255],
                "{overflow}: outer clip must remain stationary"
            );
        }
    }

    #[test]
    fn fixed_canvas_backgrounds_cover_the_viewport_and_stay_pinned() {
        // CSS Backgrounds 3 #background-attachment: a fixed layer is
        // positioned against the viewport, not the 2000px-tall root box, and
        // the canvas paints it in the viewport-pinned underlay.
        let (_, layout) = render_fixture(
            "<style>body{margin:0;background:linear-gradient(red 50%,blue 50%) fixed}\
             div{height:2000px}</style><div></div>",
        );
        assert!(!layout.paint.fixed_under_primitives.is_empty());
        assert!(!layout.paint.primitives.iter().any(|command| matches!(
            command,
            DisplayCommand::Fill {
                brush: PaintBrush::LinearGradient { .. },
                ..
            }
        )));
        let frame =
            crate::render::headless::render_paint(&layout.paint, CssSize::new(800., 600.)).unwrap();
        let at = |y: usize| {
            let i = (y * 800 + 400) * 4;
            [frame.pixels[i], frame.pixels[i + 1], frame.pixels[i + 2]]
        };
        assert_eq!(at(290), [255, 0, 0]);
        assert_eq!(at(310), [0, 0, 255]);
    }

    #[test]
    fn background_and_shadow_lengths_resolve_relative_units_and_edge_offsets() {
        // Computed values keep authored units: `em`, `vw` and calc() lengths
        // and the four-value <bg-position> must resolve at paint time.
        let (_, layout) = render_fixture(
            "<style>body{margin:0;font-size:10px}div{width:200px;height:100px;\
             background:#ddd linear-gradient(red,red) no-repeat}\
             #a{background-size:5em 3em}\
             #b{background-size:2em 2.5vw;background-position:right 1em bottom 2em}\
             #c{background-size:0 0;box-shadow:1em 1em 0 blue}</style>\
             <div id=a></div><div id=b></div><div id=c></div>",
        );
        let frame =
            crate::render::headless::render_paint(&layout.paint, CssSize::new(800., 600.)).unwrap();
        let at = |x: usize, y: usize| {
            let i = (y * 800 + x) * 4;
            [frame.pixels[i], frame.pixels[i + 1], frame.pixels[i + 2]]
        };
        let (red, grey, blue) = ([255, 0, 0], [221, 221, 221], [0, 0, 255]);
        assert_eq!(at(45, 25), red, "5em x 3em tile");
        assert_eq!(at(55, 25), grey);
        assert_eq!(at(45, 35), grey);
        // A 20px tile (2em; 2.5vw of the 800px viewport), 10px from the
        // right and 20px from the bottom of the second box (y = 100..200).
        assert_eq!(at(180, 170), red, "edge-offset tile");
        assert_eq!(at(165, 170), grey);
        assert_eq!(at(180, 182), grey);
        assert_eq!(at(205, 295), blue, "1em shadow offset");
    }

    #[test]
    fn gradient_backgrounds_are_sized_positioned_and_tiled_like_images() {
        // CSS Backgrounds 3 §§2.4-2.6 and #background-size: a gradient has no
        // natural size, so `auto` is the positioning (padding) box; the tile is
        // then positioned, repeated into the border area, and clipped.
        let (_, layout) = render_fixture(
            "<style>body{margin:0}div{width:100px;height:40px}\
             #stripes{background:linear-gradient(red 50%,blue 50%) 0 0/100% 10px}\
             #border{border:10px solid transparent;background:linear-gradient(90deg,red 50%,blue 50%)}\
             #single{background:linear-gradient(red,red) 50% 50%/20px 20px no-repeat,lime}</style>\
             <div id=stripes></div><div id=border></div><div id=single></div>",
        );
        let frame =
            crate::render::headless::render_paint(&layout.paint, CssSize::new(800., 600.)).unwrap();
        let at = |x: usize, y: usize| {
            let i = (y * 800 + x) * 4;
            [frame.pixels[i], frame.pixels[i + 1], frame.pixels[i + 2]]
        };
        for (y, expected) in [
            (2, [255, 0, 0]),
            (7, [0, 0, 255]),
            (12, [255, 0, 0]),
            (37, [0, 0, 255]),
        ] {
            assert_eq!(at(50, y), expected, "stripes at y={y}");
        }
        // The border-box div starts at y=40; its padding box spans x=10..110.
        assert_eq!(
            at(15, 60),
            [255, 0, 0],
            "first tile starts at the padding edge"
        );
        assert_eq!(at(105, 60), [0, 0, 255]);
        assert_eq!(
            at(5, 60),
            [0, 0, 255],
            "the tile repeats into the left border"
        );
        assert_eq!(at(115, 60), [255, 0, 0], "and into the right border");
        // A positioned no-repeat tile over the background color.
        assert_eq!(at(50, 120), [255, 0, 0]);
        assert_eq!(at(10, 120), [0, 255, 0]);
    }

    #[test]
    fn radial_gradients_take_their_shape_size_and_position() {
        // CSS Images 3 #radial-gradient-syntax, in a 150x100 box.
        let rect = CssRect::new(0., 0., 150., 100.);
        let radial = |value: &str| match parse_gradient(value, rect, LengthBasis::fixed()) {
            Some(PaintBrush::RadialGradient {
                center,
                start_radius,
                radius,
                aspect,
                ..
            }) => (center.x, center.y, start_radius, radius, aspect),
            other => panic!("{value}: {other:?}"),
        };
        type Radial = (f32, f32, f32, f32, f32);
        let close = |(a, b): (Radial, Radial)| {
            let (a, b) = ([a.0, a.1, a.2, a.3, a.4], [b.0, b.1, b.2, b.3, b.4]);
            assert!(
                a.iter().zip(b).all(|(x, y)| (x - y).abs() < 1.0e-3),
                "{a:?} != {b:?}"
            );
        };
        let sqrt2 = std::f32::consts::SQRT_2;
        // Default: an ellipse at the center reaching the farthest corner.
        close((
            radial("radial-gradient(red,blue)"),
            (75., 50., 0., 75. * sqrt2, 50. / 75.),
        ));
        close((
            radial("radial-gradient(circle at top left,red,blue)"),
            (0., 0., 0., 150f32.hypot(100.), 1.),
        ));
        close((
            radial("radial-gradient(ellipse closest-side,red,blue)"),
            (75., 50., 0., 75., 50. / 75.),
        ));
        close((
            radial("radial-gradient(circle closest-side at 30% 40%,red,blue)"),
            (45., 40., 0., 40., 1.),
        ));
        close((
            radial("radial-gradient(40px 20px at 75px 50px,red,blue)"),
            (75., 50., 0., 40., 0.5),
        ));
        assert!(
            parse_gradient(
                "radial-gradient(circle 10%,red,blue)",
                rect,
                LengthBasis::fixed()
            )
            .is_none()
        );
        // CSS Images 3 #repeating-gradients: the stops' span is the period.
        close((
            radial("repeating-radial-gradient(circle at 0 0,blue 5px,white 10px,blue 15px)"),
            (0., 0., 5., 15., 1.),
        ));
        let Some(PaintBrush::LinearGradient {
            start, end, repeat, ..
        }) = parse_gradient(
            "repeating-linear-gradient(0deg,black 0 2px,yellow 2px 4px)",
            rect,
            LengthBasis::fixed(),
        )
        else {
            panic!()
        };
        assert!(repeat);
        assert_eq!((start.y - end.y, start.x, end.x), (4., 75., 75.));
        // A zero period paints the stops' average color.
        assert_eq!(
            parse_gradient(
                "repeating-linear-gradient(red 5px,blue 5px)",
                rect,
                LengthBasis::fixed()
            ),
            Some(PaintBrush::Solid(PaintColor::Rgba(128, 0, 128, 255)))
        );
    }

    #[test]
    fn gradient_interpolation_syntax_preserves_color_space_hue_and_alpha() {
        use color::{ColorSpaceTag as Space, HueDirection as Hue};
        let rect = CssRect::new(0., 0., 100., 100.);
        for header in ["to bottom in oklab", "in oklab to bottom", "in oklab"] {
            let brush = parse_gradient(&format!("linear-gradient({header},rgba(22,22,22,.9) 0%,rgba(22,22,22,.5) 40%,transparent 97%)"),rect,LengthBasis::fixed()).unwrap();
            let PaintBrush::LinearGradient {
                interpolation,
                start,
                end,
                stops,
                ..
            } = brush
            else {
                panic!()
            };
            assert_eq!(interpolation.space, Space::Oklab);
            assert!(end.y > start.y);
            assert_eq!(stops.len(), 3);
            assert_eq!(
                stops[0].color,
                color::parse_color("rgba(22,22,22,.9)").unwrap()
            );
        }
        let PaintBrush::LinearGradient {
            interpolation,
            stops,
            ..
        } = parse_gradient(
            "linear-gradient(in oklch longer hue to right,oklch(.6 .4 20),oklch(.7 none 310 / .5))",
            rect,
            LengthBasis::fixed(),
        )
        .unwrap()
        else {
            panic!()
        };
        assert_eq!(interpolation.space, Space::Oklch);
        assert_eq!(interpolation.hue, Hue::Longer);
        assert_eq!(
            stops[1].color,
            color::parse_color("oklch(.7 none 310 / .5)").unwrap()
        );
        for invalid in [
            "in unknown",
            "in oklab longer hue",
            "to in oklab bottom",
            "in oklch hue",
            "in oklch longer",
        ] {
            assert!(
                parse_gradient(
                    &format!("linear-gradient({invalid},red,blue)"),
                    rect,
                    LengthBasis::fixed()
                )
                .is_none(),
                "{invalid}"
            );
        }
        // CSS Color 4 #interpolation: legacy sRGB stops default to sRGB.
        for (method, stops, expected) in [
            ("in srgb", "black,white", 128u8),
            ("in srgb-linear", "black,white", 188),
            ("in oklab", "black,white", 99),
            ("", "black,white", 128),
            ("", "#000,rgb(255 255 255)", 128),
            ("", "hsl(0 0% 0%),hwb(0 100% 0%)", 128),
            ("", "black,color(srgb 1 1 1)", 99),
            ("", "oklab(0 0 0),oklab(1 0 0)", 99),
        ] {
            let (_, layout) = render_fixture(&format!(
                "<style>body{{margin:0}}div{{width:100px;height:20px;background-image:linear-gradient(to right {method},{stops})}}</style><div></div>"
            ));
            let frame =
                crate::render::headless::render_paint(&layout.paint, CssSize::new(800., 600.))
                    .unwrap();
            let actual = frame.pixels[(10 * 800 + 50) * 4];
            assert!(
                actual.abs_diff(expected) <= 3,
                "{method} {stops}: {actual} != {expected}"
            );
        }
    }

    #[test]
    fn generated_list_markers_follow_their_scrollport() {
        let (dom, layout) = render_fixture(
            r#"<style>body{margin:0} #panel{height:40px;overflow:auto} li{height:30px}</style><ol id=panel><li>one</li><li>two</li><li>three</li></ol>"#,
        );
        let panel = dom.get_by_id("panel").unwrap();
        let mut scrolls = Vec::new();
        let mut markers = 0;
        for command in &layout.paint.primitives {
            match command {
                DisplayCommand::BeginScroll(node) => scrolls.push(*node),
                DisplayCommand::EndScroll => {
                    scrolls.pop();
                }
                DisplayCommand::GlyphRun { shaped, node, .. }
                    if *node == NO_NODE && matches!(shaped.text.trim(), "1." | "2." | "3.") =>
                {
                    markers += 1;
                    assert!(
                        scrolls.contains(&panel),
                        "marker must move and clip with its list item"
                    );
                }
                _ => {}
            }
        }
        assert_eq!(markers, 3);
    }

    #[test]
    fn text_clipped_background_paints_glyphs_not_a_rectangle() {
        for background in [
            "background:linear-gradient(red,blue)",
            "background-color:red",
        ] {
            let (_, layout) = render_fixture(&format!(
                r#"<style>body{{margin:0;background:white}} #text{{font:32px sans-serif;width:200px;height:80px;{background};background-clip:text;color:transparent}}</style><div id=text>Thinking <span>test</span></div>"#
            ));
            assert!(layout.paint.primitives.iter().any(|p| matches!(p,DisplayCommand::Fill{shape:PaintShape::Path(path),..} if !path.is_empty())));
            let frame =
                crate::render::headless::render_paint(&layout.paint, CssSize::new(800., 600.))
                    .unwrap();
            let pixels = &frame.pixels;
            let at = |x: usize, y: usize| &pixels[(y * 800 + x) * 4..(y * 800 + x) * 4 + 3];
            assert_eq!(
                at(190, 70),
                [255, 255, 255],
                "background outside glyphs must stay white"
            );
            assert!(
                (0..40).any(|y| (0..190).any(|x| at(x, y) != [255, 255, 255])),
                "glyph background must remain visible with transparent text"
            );
        }
    }

    #[test]
    fn border_area_background_follows_the_border_strokes() {
        // CSS Backgrounds 4 #valdef-background-clip-border-area: an opaque
        // copy of the border geometry is the clip, including the gaps in
        // patterned borders and the inner and outer corner curves.
        let frame = |styles: &str, color: &str, background: &str| {
            let (_, layout) = render_fixture(&format!(
                "<style>body{{margin:0;background:white}} div{{width:120px;height:84px;\
                 border:12px solid {color};border-radius:24px;border-style:{styles};{background}}}\
                 </style><div></div>"
            ));
            crate::render::headless::render_paint(&layout.paint, CssSize::new(160., 120.))
                .unwrap()
                .pixels
        };
        for styles in [
            "solid",
            "double",
            "dotted",
            "dashed",
            "double none dotted dashed",
        ] {
            let reference = frame(styles, "red", "");
            assert!(reference.as_chunks::<4>().0.contains(&[255, 0, 0, 255]));
            for background in [
                "background-color:red;background-clip:border-area",
                "background-image:linear-gradient(red,red);background-clip:border-area",
            ] {
                let actual = frame(styles, "transparent", background);
                assert!(
                    actual
                        .iter()
                        .zip(&reference)
                        .all(|(a, b)| a.abs_diff(*b) <= 1),
                    "{styles}: {background}",
                );
            }
        }
        let fractional = frame(
            "solid",
            "transparent",
            "background-color:red;background-clip:border-area;margin:12.5px",
        );
        assert_eq!(fractional, frame("solid", "red", "margin:12.5px"));
    }

    #[test]
    fn border_area_text_background_composites_the_union_once() {
        let (_, layout) = render_fixture(
            r#"<style>
                body {margin:0;background:white}
                div {width:120px;height:72px;border:12px solid transparent;
                     font:48px/60px monospace;color:transparent}
                #union {background:rgb(255 0 0 / 50%) border-area text}
                #union span {margin-left:-10px}
                #layers {background:linear-gradient(red,red) border-area, cyan;
                         background-blend-mode:multiply}
                #none {border:none;background:red border-area}
                </style>
                <div id=union><span>HH</span></div>
                <div id=layers></div>
                <div id=none></div>"#,
        );
        let frame =
            crate::render::headless::render_paint(&layout.paint, CssSize::new(160., 280.)).unwrap();
        let pixel = |x: usize, y: usize| &frame.pixels[(y * 160 + x) * 4..][..3];
        let pink = pixel(8, 4);
        assert_eq!(pink, [255, 127, 127]);
        assert!(
            (0..96).all(|y| pixel(8, y) == pink),
            "text overlaps the border"
        );
        assert!((12..68).any(|y| (20..65).any(|x| pixel(x, y) == pink)));
        assert_eq!(pixel(110, 40), [255, 255, 255]);
        assert_eq!(
            pixel(4, 144),
            [0, 0, 0],
            "the border layer blends with cyan"
        );
        assert_eq!(pixel(28, 144), [0, 255, 255], "the lower layer is unmasked");
        assert_eq!(
            pixel(28, 220),
            [255, 255, 255],
            "no strokes means no background"
        );
    }

    #[test]
    fn border_area_background_paints_beneath_border_image_and_ignores_canvas_clip() {
        let (_, layout) = render_fixture(
            r#"<style>
                body {margin:0;background:#def border-area}
                div {width:100px;height:50px;border:12px solid transparent;
                     background:red border-area;
                     border-image:linear-gradient(90deg, blue 40%, transparent 40%) 1}
                </style><div></div>"#,
        );
        let frame =
            crate::render::headless::render_paint(&layout.paint, CssSize::new(160., 100.)).unwrap();
        let pixel = |x: usize, y: usize| &frame.pixels[(y * 160 + x) * 4..][..3];
        assert_eq!(
            pixel(30, 6),
            [0, 0, 255],
            "the border image paints above its background"
        );
        assert_eq!(
            pixel(90, 6),
            [255, 0, 0],
            "the background shows through the border image"
        );
        assert_eq!(
            pixel(62, 28),
            [221, 238, 255],
            "the area inside the border is clear"
        );
        assert_eq!(
            pixel(150, 90),
            [221, 238, 255],
            "the propagated background fills the canvas"
        );
    }

    #[test]
    fn conic_gradient_positions_take_math_functions() {
        // CSS Images 4 #conic-gradient-syntax: stop positions and `from` are
        // <angle-percentage>/<angle> values, math functions included; a
        // percentage there is of a full turn. Expected pixels from Blink.
        let (_, layout) = render_fixture(
            "<style>body{margin:0;background:white} div{width:100px;height:100px}</style>\
             <div style='--p:30;background:conic-gradient(red calc(var(--p)*1%), #ddd 0)'></div>\
             <div style='background:conic-gradient(from calc(45deg + 45deg), red 25%, blue 0)'></div>\
             <div style='background:conic-gradient(red min(25%, 90deg), blue 0)'></div>",
        );
        let frame =
            crate::render::headless::render_paint(&layout.paint, CssSize::new(800., 600.)).unwrap();
        let pixel = |x: usize, y: usize| frame.pixels[(y * 800 + x) * 4..][..3].to_vec();
        for (x, y, expected) in [
            (70, 30, [255, 0, 0]),
            (30, 70, [221, 221, 221]),
            (70, 130, [0, 0, 255]),
            (80, 180, [255, 0, 0]),
            (70, 230, [255, 0, 0]),
            (30, 270, [0, 0, 255]),
        ] {
            assert_eq!(pixel(x, y), expected, "({x}, {y})");
        }
    }

    #[test]
    fn conic_gradients_sweep_clockwise_from_the_top() {
        // CSS Images 4 #conic-gradients: stops run clockwise around the
        // center from 0deg, which points up, after turning by `from`; `at`
        // moves the center, and a repeating gradient tiles its first to last
        // stop around the turn. Expected pixels were measured in Blink.
        let (_, layout) = render_fixture(
            "<style>body{margin:0;background:white} div{width:100px;height:100px}</style>\
             <div style='background:conic-gradient(red 25%, lime 0 50%, blue 0 75%, yellow 0)'></div>\
             <div style='background:conic-gradient(from 90deg, red 25%, lime 0)'></div>\
             <div style='background:conic-gradient(at 25% 25%, red 25%, lime 0)'></div>\
             <div style='background:repeating-conic-gradient(from 45deg, #421d2c 0% 25%, \
             #2d1b1b 0% 50%) 0 0/50px 50px'></div>\
             <div style='background:conic-gradient(red, blue)'></div>",
        );
        let frame =
            crate::render::headless::render_paint(&layout.paint, CssSize::new(800., 600.)).unwrap();
        let pixel = |x: usize, y: usize| frame.pixels[(y * 800 + x) * 4..][..3].to_vec();
        let (red, lime, blue) = ([255, 0, 0], [0, 255, 0], [0, 0, 255]);
        for (x, y, expected) in [
            (75, 25, red),
            (75, 75, lime),
            (25, 75, blue),
            (25, 25, [255, 255, 0]),
            (75, 175, red),
            (75, 125, lime),
            (25, 175, lime),
            (75, 210, red),
            (75, 275, lime),
            (10, 210, lime),
            (45, 325, [66, 29, 44]),
            (5, 325, [66, 29, 44]),
            (95, 325, [66, 29, 44]),
            (25, 305, [45, 27, 27]),
            (25, 345, [45, 27, 27]),
            (75, 305, [45, 27, 27]),
        ] {
            assert_eq!(pixel(x, y), expected, "({x}, {y})");
        }
        // Halfway round, straight down, sRGB interpolation is mid purple.
        let down = pixel(50, 495);
        assert!(
            down.iter()
                .zip([128, 0, 128])
                .all(|(a, e)| a.abs_diff(e) <= 3),
            "{down:?}"
        );
    }

    #[test]
    fn text_clipped_inline_backgrounds_paint_their_glyphs() {
        // CSS Backgrounds 4 #valdef-background-clip-text: the background is
        // clipped to the text of the element and its in-flow descendants,
        // inline boxes included. Gecko and Blink fill an inline logo's
        // glyphs with its background; following text is not in the mask.
        for background in ["background:red", "background:linear-gradient(red,red)"] {
            let (_, layout) = render_fixture(&format!(
                "<style>body{{margin:0;background:white}} p{{margin:0;font:40px/50px monospace}}\
                 #t{{{background};background-clip:text;color:transparent}} i{{color:transparent}}\
                 </style><p><span id=t>HH<b>HH</b></span><i>HHHH</i></p>"
            ));
            let frame =
                crate::render::headless::render_paint(&layout.paint, CssSize::new(800., 600.))
                    .unwrap();
            let red = |columns: std::ops::Range<usize>| {
                (0..50)
                    .flat_map(|y| columns.clone().map(move |x| (x, y)))
                    .filter(|&(x, y)| {
                        let pixel = &frame.pixels[(y * 800 + x) * 4..][..3];
                        pixel[0] > 200 && pixel[1] < 60 && pixel[2] < 60
                    })
                    .count()
            };
            let own = red(0..48);
            assert!(own > 100, "{background}: the box's own glyphs ({own})");
            assert!(
                own < 48 * 50 / 2,
                "{background}: glyphs, not a rectangle ({own})"
            );
            assert!(red(48..96) > 100, "{background}: a descendant's glyphs");
            assert_eq!(red(100..200), 0, "{background}: text after the box");
        }
    }

    #[test]
    fn nested_scroll_overflow_does_not_inflate_the_page_or_parent_panel() {
        let (dom, layout) = render_fixture(
            r#"<style>body{margin:0} #outer{height:200px;overflow:auto} #inner{height:100px;overflow:auto;overscroll-behavior:contain} #tall{height:2000px} #after{height:400px}</style><div id=outer><div id=inner><div id=tall></div></div><div id=after></div></div>"#,
        );
        assert_eq!(layout.paint.height, 600.);
        let get = |id| {
            layout
                .paint
                .scroll_containers
                .iter()
                .find(|c| c.node == dom.get_by_id(id).unwrap())
                .unwrap()
        };
        assert_eq!(get("inner").content.height, 2000.);
        assert_eq!(get("outer").content.height, 500.);
        assert_eq!(get("inner").ancestors, vec![get("outer").node]);
        assert_eq!(get("inner").contain_overscroll, [true, true]);
        let (_, _, scrolling) = crate::layout2::measure_boxes_css(
            &dom,
            &Url::parse("https://example.test/").unwrap(),
            crate::layout2::Viewport::new(800., 600.),
            &[],
            &Default::default(),
            &Default::default(),
        );
        assert_eq!(scrolling[&get("inner").node].height, 2000.);
        assert_eq!(scrolling[&get("outer").node].height, 500.);
    }

    #[test]
    fn positioned_overflow_bypasses_intervening_scrollports() {
        for (position, inner_height, document_height) in
            [("static", 100., 1100.), ("relative", 1100., 600.)]
        {
            let (dom, layout) = render_fixture(&format!(
                r#"<style>
                body{{margin:0}} #panel{{height:100px;overflow:auto;position:{position}}}
                #abs{{position:absolute;top:1000px;height:100px;width:10px}}
                </style><div id=panel><div id=abs></div></div>"#
            ));
            let panel = dom.get_by_id("panel").unwrap();
            assert_eq!(
                layout
                    .paint
                    .scroll_containers
                    .iter()
                    .find(|c| c.node == panel)
                    .unwrap()
                    .content
                    .height,
                inner_height
            );
            assert_eq!(layout.paint.height, document_height);
        }
        let (dom, layout) = render_fixture(
            r#"<style>body{margin:0} #panel{height:100px;overflow:auto;border:10px solid;padding:5px} #child{height:200px}</style><div id=panel><div id=child></div></div>"#,
        );
        let panel = dom.get_by_id("panel").unwrap();
        let container = layout
            .paint
            .scroll_containers
            .iter()
            .find(|c| c.node == panel)
            .unwrap();
        assert_eq!(container.viewport.height, 110.);
        assert_eq!(container.content.height, 210.);
    }

    #[test]
    fn viewport_overflow_propagation_preserves_programmatic_area() {
        for (root, body, expected) in [
            ("overflow:hidden", "", [true, true]),
            ("", "overflow:hidden", [true, true]),
            ("overflow-x:hidden", "", [true, false]),
            ("overflow:auto", "overflow:hidden", [false, false]),
            ("contain:layout", "overflow:hidden", [false, false]),
        ] {
            let (dom, layout) = render_fixture(&format!(
                "<html style='{root}'><body style='margin:0;{body}'><div style='height:1200px;width:1600px'></div></body></html>"
            ));
            assert_eq!(viewport_overflow_disabled(&dom), expected, "{root}; {body}");
            let user = layout.paint.user_scroll_size.unwrap();
            if expected[0] {
                assert_eq!(user.width, 800.);
            }
            if expected[1] {
                assert_eq!(user.height, 600.);
                assert_eq!(layout.paint.height, 1200.);
            }
        }
    }

    #[test]
    fn locked_viewport_identifies_the_visible_main_content_scrollport() {
        for (overflow, visibility, principal) in [
            ("hidden", "visible", true),
            ("hidden", "hidden", false),
            ("auto", "visible", false),
        ] {
            let (dom, layout) = render_fixture(&format!(
                r#"<!doctype html><style>
                   html{{overflow:{overflow}}} body{{margin:0}}
                   #sidebar,.panel{{height:80px;overflow:auto}}
                   #reading{{height:400px;overflow:auto;visibility:{visibility}}}
                   #nested{{height:100px;overflow:auto;visibility:visible}}
                   </style>
                   <aside id=sidebar><div style='height:300px'></div></aside>
                   <div id=first class=panel><div style='height:300px'></div></div>
                   <div id=second class=panel><div style='height:300px'></div></div>
                   <main><div id=reading>
                     <div id=nested><div style='height:300px'></div></div>
                     <div style='height:900px'></div>
                   </div></main>
                   <div style='height:900px'></div>"#
            ));
            let get = |id| {
                let node = dom.get_by_id(id).unwrap();
                layout
                    .paint
                    .scroll_containers
                    .iter()
                    .find(|container| container.node == node)
                    .unwrap()
            };
            assert_eq!(
                get("reading").principal,
                principal,
                "{overflow}; {visibility}"
            );
            assert!(!get("sidebar").principal);
            assert!(!get("nested").principal);
            assert!(!get("first").principal);
            assert!(!get("second").principal);
            if overflow == "hidden" {
                assert_eq!(layout.paint.user_scroll_size.unwrap().height, 600.0);
                assert!(layout.paint.height > 600.0);
            }
        }
        let (dom, layout) = render_fixture(
            r#"<!doctype html><style>body{overflow:hidden}</style>
               <div><div id=reading style='height:400px;overflow:auto'>
                 <div style='height:900px'></div>
               </div></div>"#,
        );
        let reading = dom.get_by_id("reading").unwrap();
        assert!(
            layout
                .paint
                .scroll_containers
                .iter()
                .any(|container| { container.node == reading && container.principal })
        );
    }

    #[test]
    fn css_color4_display_p3_and_lab_convert_to_srgb() {
        for (source, expected) in [
            ("color(display-p3 .067 .067 .063)", [17, 17, 16, 255]),
            ("COLOR(DISPLAY-P3 50% 50% 50% / 25%)", [128, 128, 128, 64]),
            ("color(display-p3 none 0 0 / none)", [0, 0, 0, 0]),
            ("lab(100% 0 0 / .15)", [255, 255, 255, 38]),
            ("lab(50% 0 0)", [119, 119, 119, 255]),
            // CSS Color 4 #ex-lab-samples, including D50 -> D65 adaptation.
            ("lab(29.2345% 39.3825 20.0664)", [125, 35, 41, 255]),
            ("lab(29.69% 44.888% -29.04%)", [128, 0, 128, 255]),
            ("lab(-10% 40 40 / 120%)", [0, 0, 0, 255]),
            ("lab(110% 40 40 / -1)", [255, 255, 255, 0]),
        ] {
            let Some(PaintColor::Rgba(r, g, b, a)) = PaintColor::parse_css(source) else {
                panic!("failed to parse {source}");
            };
            for (actual, expected) in [r, g, b, a].into_iter().zip(expected) {
                assert!(
                    actual.abs_diff(expected) <= 1,
                    "{source}: {:?}",
                    [r, g, b, a]
                );
            }
        }
        for invalid in [
            "color(display-p3 0, 0, 0)",
            "color(display-p3 0 0)",
            "color(display-p3 0 0 0 / bad)",
            "color(unknown-space 0 0 0)",
            "lab(0%, 0, 0)",
            "lab(50 0 0) trailing",
        ] {
            assert_eq!(PaintColor::parse_css(invalid), None, "{invalid}");
        }
    }

    #[test]
    fn css_color4_oklab_oklch_and_lch_convert_to_srgb() {
        // CSS Color 4 §9 examples, neutral colors, endpoint clamping and
        // missing components. Alpha does not participate in gamut mapping.
        for (source, expected) in [
            ("oklch(50% 0 0)", [99, 99, 99, 255]),
            ("oklab(.5 0 0 / 50%)", [99, 99, 99, 128]),
            ("oklch(40.101% 0.12332 21.555)", [125, 35, 41, 255]),
            ("oklab(40.101% 0.1147 0.0453)", [125, 35, 41, 255]),
            ("lch(29.2345% 44.2 27)", [125, 35, 41, 255]),
            ("OKLCH(50% -1 180deg / 25%)", [99, 99, 99, 64]),
            ("oklch(50% none none)", [99, 99, 99, 255]),
            ("oklch(110% .4 40 / .5)", [255, 255, 255, 128]),
            ("oklab(-1 .3 .4)", [0, 0, 0, 255]),
            ("lch(100% 200 30 / none)", [255, 255, 255, 0]),
        ] {
            let Some(PaintColor::Rgba(r, g, b, a)) = PaintColor::parse_css(source) else {
                panic!("failed to parse {source}");
            };
            for (actual, expected) in [r, g, b, a].into_iter().zip(expected) {
                assert!(
                    actual.abs_diff(expected) <= 1,
                    "{source}: {:?}",
                    [r, g, b, a]
                );
            }
        }
        for invalid in [
            "oklch(50%, 0, 0)",
            "oklab(50% 0)",
            "lch(50% 0 bad)",
            "oklch(50% 0 0 / bad)",
            "oklab(.5 0 0) trailing",
        ] {
            assert_eq!(PaintColor::parse_css(invalid), None, "{invalid}");
        }
    }

    #[test]
    fn block_button_auto_width_is_fit_content_and_explicit_width_is_preserved() {
        let mut dom = Dom::parse_document(
            r#"<style>
            body{margin:0} button{display:block;padding:2px;border:0}
            button > div{display:flex;width:100%;gap:8px;align-items:center}
            svg{display:block;width:16px;height:16px;vertical-align:middle}
            #wide{width:300px}
            </style><button id=auto><div><svg viewBox='0 0 16 16'></svg><span>Thinking...</span></div></button>
            <button id=wide>Explicit</button>"#,
        );
        dom.set_render_clickables(Default::default(), true);
        let layout = crate::layout2::lay_out_graphical(
            &dom,
            &Url::parse("https://example.test/").unwrap(),
            crate::layout2::Viewport::new(800., 600.),
            &[],
            &Default::default(),
            &Default::default(),
        );
        // Fit-content around the 13.333px UA button text, not the 800px band.
        let width = layout.boxes[&dom.get_by_id("auto").unwrap()].width;
        assert!(
            width > 60. && width < 180.,
            "automatic button width: {width}"
        );
        assert_eq!(layout.boxes[&dom.get_by_id("wide").unwrap()].width, 300.);
    }

    #[test]
    fn block_svg_pixels_stay_in_the_content_box_despite_vertical_align() {
        let mut dom = Dom::parse_document(
            r#"<style>
            body{margin:0} button{display:block;width:32px;height:32px;padding:6px;border:0;box-sizing:border-box}
            svg{display:block;width:20px;height:20px;vertical-align:middle}
            </style><button><svg id=icon viewBox='0 0 20 20'><path d='M0 0H20V20H0Z'/></svg></button>"#,
        );
        dom.set_render_clickables(Default::default(), true);
        let layout = crate::layout2::lay_out_graphical(
            &dom,
            &Url::parse("https://example.test/").unwrap(),
            crate::layout2::Viewport::new(800., 600.),
            &[],
            &Default::default(),
            &Default::default(),
        );
        let node = dom.get_by_id("icon").unwrap();
        let image = layout
            .paint
            .primitives
            .iter()
            .find_map(|p| match p {
                DisplayCommand::Image { node: n, rect, .. } if *n == node => Some(*rect),
                _ => None,
            })
            .unwrap();
        assert_eq!(image, CssRect::new(6., 6., 20., 20.));
        assert_eq!(layout.boxes[&node].top, 6.);
    }

    #[test]
    fn inline_middle_aligns_image_center_above_the_baseline() {
        let dom = Dom::parse_document(
            r#"<style>body{margin:0;font:20px sans-serif} img{width:16px;height:16px;vertical-align:middle}</style>
            <div>Text<img id=icon src='data:image/svg+xml,%3Csvg%20viewBox=%220%200%2016%2016%22/%3E'></div>"#,
        );
        let layout = crate::layout2::lay_out_graphical(
            &dom,
            &Url::parse("https://example.test/").unwrap(),
            crate::layout2::Viewport::new(800., 600.),
            &[],
            &Default::default(),
            &Default::default(),
        );
        let node = dom.get_by_id("icon").unwrap();
        let rect = layout.boxes[&node];
        let baseline = layout.paint.lines[0].baseline;
        let half_x = crate::text::x_height(&crate::text::TextStyle {
            size: 20.,
            ..Default::default()
        }) / 2.;
        assert!(((rect.top + rect.height / 2.) as f32 - (baseline - half_x)).abs() < 0.01);
    }

    #[test]
    fn perceptual_palette_colors_reach_inherited_text_and_controls() {
        let dom = Dom::parse_document(
            r#"<html class=dark><style>
            @layer theme { :root { --light: oklch(94% 0 0); --surface: oklch(20% 0 0); } }
            @layer base { a,button { color: inherit } }
            @layer utilities { .dark .surface { color:var(--light); background-color:var(--surface) } }
            @supports (color:oklch(50% 0 0)) { #supported { color:oklab(.5 0 0) } }
            </style><body><div class=surface><p id=text>Readable</p><a id=link href=#>Link</a>
            <button id=button>Submit</button><span id=supported>Supported</span></div></body></html>"#,
        );
        let layout = crate::layout2::lay_out_graphical(
            &dom,
            &Url::parse("https://colors.example/").unwrap(),
            crate::layout2::Viewport::new(800., 600.),
            &[],
            &crate::layout2::ControlMap::new(),
            &ImageSizes::new(),
        );
        for id in ["text", "link", "button", "supported"] {
            let node = dom.get_by_id(id).unwrap();
            let expected = PaintColor::parse_css(if id == "supported" {
                "oklab(.5 0 0)"
            } else {
                "oklch(94% 0 0)"
            })
            .unwrap();
            assert!(layout.paint.primitives.iter().any(|command| matches!(command,
                DisplayCommand::GlyphRun { node: painted, color, .. } if *painted == node && *color == expected)), "missing authored color on {id}");
        }
    }

    #[test]
    fn css_color4_out_of_gamut_colors_reduce_chroma() {
        // A saturated P3 primary is outside sRGB. Local MINDE retains its
        // perceived lightness by adding green/blue, rather than clamping to
        // the darker sRGB red primary. Alpha is independent of the mapping.
        let Some(PaintColor::Rgba(r, g, b, a)) =
            PaintColor::parse_css("color(display-p3 1 0 0 / .5)")
        else {
            panic!("P3 red must be paintable");
        };
        assert_eq!((r, a), (255, 128));
        assert!((10..=20).contains(&g), "green: {g}");
        assert!((5..=15).contains(&b), "blue: {b}");
    }

    #[test]
    fn modern_css_colors_and_alpha_are_retained() {
        assert_eq!(
            PaintColor::parse_css("rgb(100% 0% 0% / 25%)"),
            Some(PaintColor::Rgba(255, 0, 0, 64))
        );
        assert_eq!(
            PaintColor::parse_css("rebeccapurple"),
            Some(PaintColor::Rgba(102, 51, 153, 255))
        );
    }

    #[test]
    fn missing_components_and_system_colors_paint() {
        // CSS Color 4 #missing: `none` is zero when painted, and valid only in
        // the modern syntax. #css-system-colors: a system color paints as the
        // UA's color (here the light scheme's; no terminal cell font).
        assert_eq!(
            PaintColor::parse_css("rgb(none 128 0)"),
            Some(PaintColor::Rgba(0, 128, 0, 255))
        );
        assert_eq!(
            PaintColor::parse_css("hsl(none 100% 50% / none)"),
            Some(PaintColor::Rgba(255, 0, 0, 0))
        );
        assert_eq!(PaintColor::parse_css("rgba(none, 0, 0)"), None);
        assert_eq!(PaintColor::parse_css("hsl(none, 100%, 50%)"), None);
        assert_eq!(
            PaintColor::parse_css("LinkText"),
            Some(PaintColor::Rgba(0, 0, 238, 255))
        );
        assert_eq!(
            PaintColor::parse_css("ThreeDDarkShadow"),
            Some(PaintColor::Rgba(118, 118, 118, 255))
        );
    }

    #[test]
    fn css_transform_list_post_multiplies() {
        let rotate = rotate(FRAC_PI_2);
        let matrix = Affine2d::translate(10.0, 0.0).then(rotate);
        assert!((matrix.0[4] - 10.0).abs() < 0.001);
        assert!((matrix.0[1] - 1.0).abs() < 0.001);
    }
}
