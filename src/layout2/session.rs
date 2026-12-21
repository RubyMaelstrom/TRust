//! One style/layout transaction, shared by CSSOM, observers and painting.
//!
//! CSS Conditional 5 §5.4 requires query changes to participate in the style
//! change event. The final, settled pass is the result, not a disposable
//! preflight followed by another layout. Callers may consume borrowed fragments
//! immediately or retain an immutable tree for later consumers of that result.

use super::*;
use std::sync::{Arc, OnceLock};
use std::time::{Duration, Instant};

#[derive(Clone, Copy, Debug, Default)]
pub(crate) struct LayoutWork {
    pub passes: usize,
    pub query_updates: usize,
    pub tree: Duration,
    pub flow: Duration,
    pub item_hits: usize,
    pub intrinsic_hits: usize,
    pub tree_hits: usize,
    pub tree_builds: usize,
}

pub(super) struct FragmentLayout {
    pub root: flow::Frag,
    pub fixed: Vec<flow::Frag>,
    pub top_layer: Vec<flow::TopFrag>,
    pub flow_bottom: f32,
    pub anchors: Vec<(NodeId, f32)>,
    pub tracks: flow::GridTrackMap,
    pub work: LayoutWork,
}

/// Completed, owned CSS-pixel fragments. There is no mutable DOM or borrowed
/// box-tree data here. The actor and frontend can share this allocation; a
/// terminal adapter mutates only its private working copy when windowing it.
#[derive(Debug)]
pub(crate) struct LayoutFragments {
    pub(super) root: flow::Frag,
    pub(super) fixed: Vec<flow::Frag>,
    pub(super) top_layer: Vec<flow::TopFrag>,
    pub(super) flow_bottom: f32,
    pub(super) viewport: Viewport,
    pub(super) anchors: Vec<(NodeId, f32)>,
    single_boxes: OnceLock<measure::SingleBoxIndex>,
    svg_viewports: OnceLock<measure::SvgViewports>,
    image_widths: OnceLock<rustc_hash::FxHashMap<NodeId, f32>>,
    image_sizes: OnceLock<measure::ImageSizes>,
    resize_sizes: OnceLock<rustc_hash::FxHashMap<NodeId, [f32; 6]>>,
    client_rects: OnceLock<measure::ClientRects>,
    range_text: OnceLock<range_text::Index>,
    layout_boxes: OnceLock<HashMap<NodeId, PxRect>>,
    client_metrics: OnceLock<rustc_hash::FxHashMap<NodeId, [f32; 4]>>,
    used_bases: OnceLock<rustc_hash::FxHashMap<NodeId, super::UsedBasis>>,
    scroll_tree: OnceLock<spatial::ScrollTree>,
    scroll_areas: OnceLock<overflow::ScrollAreas>,
}

impl LayoutFragments {
    /// The canonical measurement transaction transfers its finished output
    /// directly to shared ownership. CSSOM and paint consume the same tree;
    /// retaining a result does not recursively copy it.
    pub(super) fn from_owned(
        root: flow::Frag,
        fixed: Vec<flow::Frag>,
        top_layer: Vec<flow::TopFrag>,
        flow_bottom: f32,
        viewport: Viewport,
        anchors: Vec<(NodeId, f32)>,
    ) -> Option<Arc<Self>> {
        (flow::positioned_complete(&root)
            && fixed.iter().all(flow::positioned_complete)
            && top_layer
                .iter()
                .all(|top| flow::positioned_complete(&top.fragment)))
        .then(|| {
            Arc::new(Self {
                root,
                fixed,
                top_layer,
                flow_bottom,
                viewport,
                anchors,
                single_boxes: OnceLock::new(),
                svg_viewports: OnceLock::new(),
                image_widths: OnceLock::new(),
                image_sizes: OnceLock::new(),
                resize_sizes: OnceLock::new(),
                client_rects: OnceLock::new(),
                range_text: OnceLock::new(),
                layout_boxes: OnceLock::new(),
                client_metrics: OnceLock::new(),
                used_bases: OnceLock::new(),
                scroll_tree: OnceLock::new(),
                scroll_areas: OnceLock::new(),
            })
        })
    }

    pub(crate) fn svg_viewport_matrix(
        &self,
        dom: &Dom,
        node: NodeId,
        root: NodeId,
        screen: bool,
    ) -> Option<[f64; 6]> {
        self.svg_viewports
            .get_or_init(|| measure::SvgViewports::new(dom, self))
            .matrix(self, dom, node, root, screen)
    }

    pub(crate) fn svg_client_box(&self, dom: &Dom, node: NodeId, root: NodeId) -> Option<PxRect> {
        self.svg_viewports
            .get_or_init(|| measure::SvgViewports::new(dom, self))
            .client_box(self, dom, node, root)
    }

    pub(crate) fn svg_observer_clip(
        &self,
        dom: &Dom,
        node: NodeId,
        root: NodeId,
        until: Option<NodeId>,
        rect: crate::render::CssRect,
    ) -> Option<crate::render::CssRect> {
        self.svg_viewports
            .get_or_init(|| measure::SvgViewports::new(dom, self))
            .observer_clip(self, dom, node, root, until, rect)
    }

    pub(crate) fn single_border_box(&self, node: NodeId) -> Option<PxRect> {
        self.single_boxes
            .get_or_init(|| measure::SingleBoxIndex::new(&self.root, &self.fixed, &self.top_layer))
            .get(node)
    }

    /// Only multiple border boxes need a separate projection. A known
    /// unfragmented block need not build either index to answer this read.
    pub(crate) fn client_fragments(&self, node: NodeId) -> Option<&[crate::render::CssRect]> {
        if self
            .single_boxes
            .get()
            .is_some_and(|boxes| boxes.get(node).is_some())
        {
            return None;
        }
        self.client_geometry()
            .multiple
            .get(&node)
            .map(Vec::as_slice)
    }

    fn client_geometry(&self) -> &measure::ClientRects {
        self.client_rects
            .get_or_init(|| measure::client_rects(&self.root, &self.fixed, &self.top_layer))
    }

    /// HTML #scroll-to-the-fragment-identifier. The zero-height flow
    /// position of a phantom inline is independent of its absent ink.
    pub(crate) fn phantom_anchor(&self, id: NodeId) -> Option<PxRect> {
        let point = self.client_geometry().anchors.get(&id)?;
        Some(PxRect {
            left: f64::from(point.x),
            top: f64::from(point.y),
            width: 0.,
            height: 0.,
            css_width: None,
            css_height: None,
        })
    }

    fn text_displacement(
        &self,
        dom: &Dom,
        owner: Option<NodeId>,
        viewport_scroll: crate::core::CssPoint,
        frame_origin: crate::core::CssPoint,
    ) -> crate::core::CssPoint {
        let (offset, pinned) = owner.map_or((crate::core::CssPoint::default(), false), |owner| {
            let tree = self.scroll_tree(dom);
            (
                tree.content_offset_at(dom, owner, viewport_scroll),
                tree.viewport_fixed(owner),
            )
        });
        let scroll = if pinned {
            crate::core::CssPoint::default()
        } else {
            viewport_scroll
        };
        crate::core::CssPoint::new(
            offset.x - frame_origin.x - scroll.x,
            offset.y - frame_origin.y - scroll.y,
        )
    }

    /// Reuse the exact line fragments, owner placement and source spans
    /// that Range.getClientRects uses for text boundaries.
    pub(crate) fn caret_location(
        &self,
        dom: &Dom,
        target: NodeId,
        point: crate::core::CssPoint,
        offset: Option<u32>,
        viewport_scroll: crate::core::CssPoint,
        frame_origin: crate::core::CssPoint,
    ) -> Option<(crate::core::TextPoint, crate::render::CssRect)> {
        self.range_text
            .get_or_init(|| range_text::Index::new(&self.root, &self.fixed, &self.top_layer))
            .caret(
                dom,
                target,
                point,
                offset,
                Vp {
                    w: self.viewport.width,
                    h: self.viewport.height,
                },
                |owner| self.text_displacement(dom, owner, viewport_scroll, frame_origin),
            )
    }

    pub(crate) fn text_range_rects(
        &self,
        dom: &Dom,
        node: NodeId,
        data: &str,
        units: std::ops::Range<u32>,
        viewport_scroll: crate::core::CssPoint,
        frame_origin: crate::core::CssPoint,
    ) -> Vec<crate::render::CssRect> {
        self.range_text
            .get_or_init(|| range_text::Index::new(&self.root, &self.fixed, &self.top_layer))
            .rects(node, data, units, |owner| {
                self.text_displacement(dom, owner, viewport_scroll, frame_origin)
            })
    }

    /// Whether the complete projection can give `node` a border box
    /// (`SingleBoxIndex::may_have_box`).
    pub(crate) fn may_have_box(&self, dom: &crate::dom::Dom, node: NodeId) -> bool {
        self.single_boxes
            .get_or_init(|| measure::SingleBoxIndex::new(&self.root, &self.fixed, &self.top_layer))
            .may_have_box(dom, node)
    }

    /// The viewport of the child Document `frame` contains, as the complete
    /// projection's `frame_viewports` records it.
    pub(crate) fn frame_viewport(
        &self,
        dom: &Dom,
        frame: NodeId,
    ) -> Option<crate::render::CssRect> {
        measure::frame_viewport(dom, &self.root, &self.fixed, &self.top_layer, frame)
    }

    /// CSSOM View offset* ignores transforms on both the element and its
    /// ancestors. This projection shares the snapshot index; only fragmented
    /// and inline boxes require the complete composed projection.
    pub(crate) fn layout_border_box(&self, dom: &Dom, node: NodeId) -> Option<PxRect> {
        self.single_boxes
            .get_or_init(|| measure::SingleBoxIndex::new(&self.root, &self.fixed, &self.top_layer))
            .get_layout(node)
            .or_else(|| {
                self.layout_boxes
                    .get_or_init(|| {
                        measure::layout_boxes(dom, &self.root, &self.fixed, &self.top_layer)
                    })
                    .get(&node)
                    .copied()
            })
    }

    pub(crate) fn client_metrics(&self, node: NodeId) -> Option<[f32; 4]> {
        self.client_metrics
            .get_or_init(|| measure::client_metrics(&self.root, &self.fixed, &self.top_layer))
            .get(&node)
            .copied()
    }

    /// SVG 2 #Placement and #SizingSVGInCSS. The outer SVG is one
    /// replaced fragment. An SVG child laid out directly inside a
    /// foreignObject uses the positioning rectangle as a CSS containing
    /// block, independently of the bounding box of the graphics it draws.
    pub(crate) fn embedded_svg_box(
        &self,
        dom: &Dom,
        id: NodeId,
        container: NodeId,
        outer: (f64, f64),
    ) -> Option<[f32; 6]> {
        self.resize_observer_box(dom.svg_outermost(id)?)?;
        if matches!(
            style::display_of(dom, id),
            style::Disp::None | style::Disp::Contents
        ) {
            return None;
        }
        let mut cursor = Some(container);
        while let Some(current) = cursor {
            if style::display_of(dom, current) == style::Disp::None {
                return None;
            }
            cursor = dom
                .parent_flat(current)
                .filter(|&p| dom.namespace_uri(p) == Some("http://www.w3.org/2000/svg"));
        }
        let vp = Vp {
            w: self.viewport.width,
            h: self.viewport.height,
        };
        let [vw, vh] = dom.svg_length_context(container, outer);
        let units = Units::used(dom, container);
        let axis = |name: &str, basis: f64| {
            let value = dom.computed_value_resolved(container, name)?;
            // Stay in SVG user units for percentages. Rounding a
            // normalized fraction before multiplying by the viewBox
            // dimension can shift the inner CSS viewport by an ulp.
            let base = basis * f64::from(units.zoom);
            if let Some(percent) = value
                .strip_suffix('%')
                .and_then(|v| v.parse::<f64>().ok())
                .filter(|v| v.is_finite())
            {
                return Some((base * percent / 100.) as f32);
            }
            Len::parse(&value, units, vp)?.resolve(Some(base as f32))
        };
        let width = axis("width", vw)?;
        let height = axis("height", vh)?;
        if width <= 0. || height <= 0. {
            return None;
        }
        let size = replaced::size(
            dom,
            id,
            replaced::ImageInput {
                density: 1.,
                dimension_source: id,
                natural: None,
                url: None,
            },
            Some(width),
            Some(height),
            vp,
        )?;
        let style = style::BoxStyle::of(dom, id, vp);
        let padding = style
            .padding
            .map(|side| side.resolve(Some(width)).unwrap_or(0.).max(0.));
        let edge = |index: usize| padding[index] + style.border[index];
        Some([
            size.box_w,
            size.box_h,
            size.box_w + edge(1) + edge(3),
            size.box_h + edge(0) + edge(2),
            padding[3],
            padding[0],
        ])
    }

    /// SVG 2 #Placement. Inside foreignObject the embedded SVG has a
    /// CSS box, including border and padding. Its transform-origin uses
    /// the border or the content box (CSS Transforms 1 #transform-box).
    pub(super) fn embedded_svg_placement(
        &self,
        dom: &Dom,
        id: NodeId,
        container: NodeId,
        outer: (f64, f64),
    ) -> Option<(crate::render::Affine2d, (f64, f64))> {
        use crate::render::{Affine2d, CssRect};
        let [w, h, bw, bh, left, top] = self.embedded_svg_box(dom, id, container, outer)?;
        let vp = Vp {
            w: self.viewport.width,
            h: self.viewport.height,
        };
        let style = style::BoxStyle::of(dom, id, vp);
        let x = left + style.border[3];
        let y = top + style.border[0];
        let transform = style.transform.as_ref().map_or(Affine2d::IDENTITY, |t| {
            t.matrix_for_boxes(CssRect::new(0., 0., bw, bh), CssRect::new(x, y, w, h))
        });
        let zoom = dom.effective_zoom(id);
        let parent = dom.effective_zoom(container) as f32;
        let placement = Affine2d::scale(1. / parent, 1. / parent)
            .then(transform)
            .then(Affine2d::translate(x, y))
            .then(Affine2d::scale(zoom as f32, zoom as f32));
        Some((placement, (f64::from(w) / zoom, f64::from(h) / zoom)))
    }

    /// Resize Observer 1 #calculate-box-size and #content-rect.
    /// First principal fragment, physical axes, before transforms:
    /// content width/height, border width/height, left/top padding.
    /// A non-replaced inline deliberately has no measurement here.
    pub(crate) fn resize_observer_box(&self, id: NodeId) -> Option<[f32; 6]> {
        self.resize_sizes
            .get_or_init(|| {
                let mut sizes = rustc_hash::FxHashMap::default();
                self.visit_fragments(|f| {
                    if f.node != NO_NODE
                        && matches!(f.kind, flow::FragKind::Block | flow::FragKind::TableCell(_))
                        && let Some([width, height]) = f.content_size
                    {
                        let [x, y] = f.content_offset;
                        sizes.entry(f.node).or_insert([
                            width,
                            height,
                            f.w,
                            f.h,
                            (x - f.border[3]).max(0.),
                            (y - f.border[0]).max(0.),
                        ]);
                    }
                    if let flow::FragKind::Line(line) = &f.kind {
                        for piece in line.laid_pieces() {
                            let Some(replaced) = piece.replaced_box else {
                                continue;
                            };
                            if piece.item.node == NO_NODE {
                                continue;
                            }
                            let [width, height] = replaced.content_size(piece, line.sideways);
                            let [bw, bh] = replaced.border_size(piece, line.sideways);
                            let padding = replaced.padding();
                            sizes
                                .entry(piece.item.node)
                                .or_insert([width, height, bw, bh, padding[3], padding[0]]);
                        }
                    }
                });
                sizes
            })
            .get(&id)
            .copied()
    }

    /// HTML #determine-dimensions. A gallery can read width and height
    /// repeatedly without walking the entire layout for each getter.
    pub(crate) fn image_content_size(&self, dom: &Dom, node: NodeId) -> Option<[f32; 2]> {
        self.image_sizes
            .get_or_init(|| {
                let mut sizes = measure::ImageSizes::default();
                self.visit_fragments(|frag| sizes.record(dom, frag));
                sizes
            })
            .get(node)
    }

    /// HTML #parsing-a-sizes-attribute uses the CSS Images 3 concrete
    /// object width after object-fit, before transforms and clipping.
    /// Build at most once per retained layout, even for large galleries.
    pub(crate) fn image_object_width(&self, dom: &Dom, node: NodeId) -> Option<f32> {
        self.image_widths
            .get_or_init(|| {
                let mut widths = rustc_hash::FxHashMap::default();
                self.visit_fragments(|frag| {
                    // Block images use a synthetic line and keep their box
                    // edges on the block. Only atomic inline pieces have a
                    // replaced_box, but both carry the fitted paint width.
                    if let flow::FragKind::Line(line) = &frag.kind {
                        for piece in line.laid_pieces() {
                            if matches!(piece.item.kind, super::ItemKind::Image) {
                                widths.insert(piece.item.node, piece.paint_width);
                            }
                        }
                    }
                });
                widths
            })
            .get(&node)
            .copied()
            .map(|width| width / dom.effective_zoom(node) as f32)
    }

    /// The untransformed content sizes of principal box fragments. Atomic
    /// inline replaced boxes are represented by the line's laid pieces.
    pub(crate) fn for_each_content_size(&self, mut visit: impl FnMut(NodeId, [f32; 2])) {
        self.visit_fragments(|frag| {
            if let Some(size) = frag.content_size {
                visit(frag.node, size);
            }
            if let flow::FragKind::Line(line) = &frag.kind {
                for piece in line.laid_pieces() {
                    let Some(replaced) = piece.replaced_box else {
                        continue;
                    };
                    let size = replaced.content_size(piece, line.sideways);
                    visit(piece.item.node, size);
                }
            }
        });
    }

    fn visit_fragments(&self, mut visit: impl FnMut(&flow::Frag)) {
        for root in std::iter::once(&self.root)
            .chain(&self.fixed)
            .chain(self.top_layer.iter().map(|top| &top.fragment))
        {
            let mut pending = vec![std::slice::from_ref(root).iter()];
            while let Some(children) = pending.last_mut() {
                let Some(frag) = children.next() else {
                    pending.pop();
                    continue;
                };
                visit(frag);
                if !frag.children.is_empty() {
                    pending.push(frag.children.iter());
                }
            }
        }
    }

    /// The bases of an element box's used margins, padding and insets
    /// (CSSOM #resolved-values), from its first box fragment. `None` when
    /// the element generates no box.
    pub(crate) fn used_basis(&self, node: NodeId) -> Option<super::UsedBasis> {
        self.used_bases
            .get_or_init(|| measure::used_bases(&self.root, &self.fixed, &self.top_layer))
            .get(&node)
            .copied()
    }

    /// The viewport (initial containing block) this layout was laid in.
    pub(crate) fn viewport(&self) -> Viewport {
        self.viewport
    }

    pub(super) fn scroll_tree(&self, dom: &Dom) -> &spatial::ScrollTree {
        self.scroll_tree.get_or_init(|| {
            spatial::ScrollTree::new(
                dom,
                &self.root,
                &self.fixed,
                &self.top_layer,
                Vp {
                    w: self.viewport.width,
                    h: self.viewport.height,
                },
            )
        })
    }

    pub(super) fn scroll_areas(&self, dom: &Dom) -> &overflow::ScrollAreas {
        self.scroll_areas.get_or_init(|| {
            overflow::ScrollAreas::for_layout(dom, &self.root, &self.fixed, &self.top_layer)
        })
    }

    /// CSSOM can share the exact retained area of an ordinary scrolling box
    /// with graphical paint. Other box kinds use its complete projection.
    pub(crate) fn element_scrolling_area(&self, dom: &Dom, node: NodeId) -> Option<PxRect> {
        let port = self
            .scroll_tree(dom)
            .scrollport(node)
            .filter(|port| port.axes[0] || port.axes[1])?;
        if let Some((viewport, content)) = port.input_area() {
            let [x_reverse, y_reverse] = super::scroll_reverse(dom, node);
            return Some(PxRect {
                left: f64::from(
                    viewport.x
                        - if x_reverse {
                            content.width - viewport.width
                        } else {
                            0.
                        },
                ),
                top: f64::from(
                    viewport.y
                        - if y_reverse {
                            content.height - viewport.height
                        } else {
                            0.
                        },
                ),
                width: f64::from(content.width),
                height: f64::from(content.height),
                css_width: None,
                css_height: None,
            });
        }
        self.scroll_areas(dom).nodes.get(&node).copied()
    }

    /// The select popover occupies its own scrollport and has no
    /// public element of its own. Route pointer feedback and keyboard
    /// reveals through its measured extent, not the button's dimensions.
    pub(crate) fn select_popup_scroll(
        &self,
        dom: &Dom,
        select: NodeId,
        mut position: crate::core::CssPoint,
        reveal: Option<NodeId>,
    ) -> Option<crate::core::CssPoint> {
        let area = self
            .scroll_areas(dom)
            .pickers
            .iter()
            .find(|area| area.node == select)?;
        if let Some(option) = reveal {
            if dom.option_nearest_select(option) != Some(select) {
                return None;
            }
            let bounds = self.layout_border_box(dom, option)?;
            let port = area.viewport;
            // CSSOM View #determine-the-scroll-into-view-position,
            // nearest on both axes. A target spanning both edges stays.
            let nearest = |offset: f32, start: f32, size: f32, extent: f32| {
                let end = start + size;
                let far = offset + extent;
                if start < offset && end > far {
                    offset
                } else if start < offset {
                    if size <= extent { start } else { end - extent }
                } else if end > far {
                    if size <= extent { end - extent } else { start }
                } else {
                    offset
                }
            };
            position.x = nearest(
                position.x,
                bounds.left as f32 - port.x,
                bounds.width as f32,
                port.width,
            );
            position.y = nearest(
                position.y,
                bounds.top as f32 - port.y,
                bounds.height as f32,
                port.height,
            );
        }
        Some(area.clamp(position))
    }

    /// Reconcile an ordinary scrolling box with its current layout range.
    /// Textarea offsets use the control's own laid-out value.
    pub(crate) fn clamp_element_scroll(
        &self,
        dom: &Dom,
        node: NodeId,
        top: f64,
        left: f64,
    ) -> Option<(f64, f64)> {
        let tree = self.scroll_tree(dom);
        let port = tree
            .scrollport(node)
            .filter(|port| port.axes[0] || port.axes[1])?;
        let reverse = super::scroll_reverse(dom, node);
        if let Some(extra) = port.input_range {
            let clamp = |axis: usize, value| {
                if port.axes[axis] {
                    super::clamp_scroll_axis(value, f64::from(extra), reverse[axis])
                } else {
                    0.
                }
            };
            return Some((clamp(1, top), clamp(0, left)));
        }
        let area = self.scroll_areas(dom).nodes.get(&node)?;
        let clamp = |axis: usize, value, extent| {
            if port.axes[axis] {
                super::clamp_scroll_axis(value, extent - f64::from(port.size[axis]), reverse[axis])
            } else {
                0.
            }
        };
        Some((clamp(1, top, area.height), clamp(0, left, area.width)))
    }

    #[cfg(test)]
    pub(crate) fn scroll_placement(
        &self,
        dom: &Dom,
        node: NodeId,
    ) -> (crate::core::CssPoint, bool) {
        let tree = self.scroll_tree(dom);
        (tree.offset(dom, node), tree.viewport_fixed(node))
    }

    pub(crate) fn scroll_placement_at(
        &self,
        dom: &Dom,
        node: NodeId,
        viewport_scroll: crate::core::CssPoint,
    ) -> (crate::core::CssPoint, bool) {
        let tree = self.scroll_tree(dom);
        (
            tree.offset_at(dom, node, viewport_scroll),
            tree.viewport_fixed(node),
        )
    }

    pub(crate) fn sticky_layout_placement(
        &self,
        dom: &Dom,
        node: NodeId,
        viewport_scroll: crate::core::CssPoint,
    ) -> crate::core::CssPoint {
        self.scroll_tree(dom)
            .sticky_offset(dom, node, viewport_scroll, false)
    }

    pub(crate) fn scroll_axes(&self, dom: &Dom, node: NodeId) -> [bool; 2] {
        self.scroll_tree(dom).axes(node)
    }

    pub(crate) fn textarea_scroll(&self, node: NodeId) -> crate::core::CssPoint {
        control_content(&self.root, node)
            .or_else(|| self.fixed.iter().find_map(|f| control_content(f, node)))
            .or_else(|| {
                self.top_layer
                    .iter()
                    .find_map(|f| control_content(&f.fragment, node))
            })
            .map_or(crate::core::CssPoint::default(), |(_, scroll)| scroll)
    }

    #[allow(clippy::type_complexity)]
    pub(crate) fn measure_boxes(
        &self,
        dom: &Dom,
    ) -> (
        HashMap<NodeId, PxRect>,
        HashMap<NodeId, PxRect>,
        HashMap<NodeId, crate::render::CssRect>,
    ) {
        measure::boxes(dom, &self.root, &self.fixed, &self.top_layer)
    }

    /// `measure_boxes` without the scrolling areas (`measure::border_boxes`).
    #[allow(clippy::type_complexity)]
    pub(crate) fn measure_border_boxes(
        &self,
        dom: &Dom,
    ) -> (
        HashMap<NodeId, PxRect>,
        HashMap<NodeId, crate::render::CssRect>,
    ) {
        measure::border_boxes(dom, &self.root, &self.fixed, &self.top_layer)
    }

    pub(super) fn retain(
        root: &flow::Frag,
        fixed: &[flow::Frag],
        top_layer: &[flow::TopFrag],
        flow_bottom: f32,
        viewport: Viewport,
        anchors: &[(NodeId, f32)],
    ) -> Option<Arc<Self>> {
        Some(Arc::new(Self {
            root: flow::retain_for_paint(root)?,
            fixed: fixed
                .iter()
                .map(flow::retain_for_paint)
                .collect::<Option<_>>()?,
            top_layer: top_layer
                .iter()
                .map(|top| {
                    Some(flow::TopFrag {
                        fragment: flow::retain_for_paint(&top.fragment)?,
                        fixed: top.fixed,
                        order: top.order,
                    })
                })
                .collect::<Option<_>>()?,
            flow_bottom,
            viewport,
            anchors: anchors.to_vec(),
            single_boxes: OnceLock::new(),
            svg_viewports: OnceLock::new(),
            image_widths: OnceLock::new(),
            image_sizes: OnceLock::new(),
            resize_sizes: OnceLock::new(),
            client_rects: OnceLock::new(),
            range_text: OnceLock::new(),
            layout_boxes: OnceLock::new(),
            client_metrics: OnceLock::new(),
            used_bases: OnceLock::new(),
            scroll_tree: OnceLock::new(),
            scroll_areas: OnceLock::new(),
        }))
    }

    /// Requested-storage lower bound for the host memory inventory. Shaping
    /// and link internals are opaque here, and reported as such by the caller.
    pub(crate) fn retained_bytes(&self) -> usize {
        fn fragment(frag: &flow::Frag, contexts: &mut rustc_hash::FxHashSet<usize>) -> usize {
            let mut bytes = frag.children.capacity() * std::mem::size_of::<flow::Frag>();
            match &frag.kind {
                flow::FragKind::Line(line) => {
                    bytes +=
                        std::mem::size_of::<flow::LineFrag>() + 2 * std::mem::size_of::<usize>();
                    let laid = line
                        .laid
                        .iter()
                        .flat_map(|laid| laid.pieces.iter().chain(&laid.atom_boxes));
                    bytes += (line.pieces.capacity() + line.atom_boxes.capacity())
                        * std::mem::size_of::<inline::Piece>();
                    bytes += line.laid.as_ref().map_or(0, |laid| {
                        std::mem::size_of::<flow::LaidLine>()
                            + (laid.pieces.capacity() + laid.atom_boxes.capacity())
                                * std::mem::size_of::<inline::Piece>()
                    });
                    for piece in line.pieces.iter().chain(&line.atom_boxes).chain(laid) {
                        bytes += piece.item.text.capacity() + piece.shaping_bytes(contexts);
                        for value in [
                            &piece.item.terminal_text,
                            &piece.item.graphical_image,
                            &piece.item.image,
                        ] {
                            bytes += value.as_ref().map_or(0, String::capacity);
                        }
                    }
                }
                flow::FragKind::TableCell(layers) => {
                    bytes += std::mem::size_of_val(layers.as_ref());
                }
                _ => {}
            }
            if let Some(points) = &frag.paint.phantom_anchors {
                bytes += points.capacity() * std::mem::size_of::<(NodeId, [f32; 2])>();
            }
            if let Some(collapsed) = &frag.paint.collapsed_borders {
                bytes += collapsed.retained_bytes();
            }
            bytes
                + frag
                    .children
                    .iter()
                    .map(|frag| fragment(frag, contexts))
                    .sum::<usize>()
        }
        let mut contexts = rustc_hash::FxHashSet::default();
        std::mem::size_of::<Self>()
            + self.client_rects.get().map_or(0, |rects| {
                rects.multiple.capacity()
                    * std::mem::size_of::<(NodeId, Vec<crate::render::CssRect>)>()
                    + rects
                        .multiple
                        .values()
                        .map(|v| v.capacity() * std::mem::size_of::<crate::render::CssRect>())
                        .sum::<usize>()
                    + rects.anchors.capacity()
                        * std::mem::size_of::<(NodeId, crate::core::CssPoint)>()
            })
            + self
                .scroll_tree
                .get()
                .map_or(0, spatial::ScrollTree::retained_bytes)
            + self.scroll_areas.get().map_or(0, |areas| {
                areas.nodes.capacity() * std::mem::size_of::<(NodeId, PxRect)>()
            })
            + self.client_metrics.get().map_or(0, |metrics| {
                metrics.capacity() * std::mem::size_of::<(NodeId, [f32; 4])>()
            })
            + self.used_bases.get().map_or(0, |bases| {
                bases.capacity() * std::mem::size_of::<(NodeId, super::UsedBasis)>()
            })
            + self.layout_boxes.get().map_or(0, |boxes| {
                boxes.capacity() * std::mem::size_of::<(NodeId, PxRect)>()
            })
            + self
                .image_sizes
                .get()
                .map_or(0, measure::ImageSizes::retained_bytes)
            + self.resize_sizes.get().map_or(0, |sizes| {
                sizes.capacity() * std::mem::size_of::<(NodeId, [f32; 6])>()
            })
            + self.image_widths.get().map_or(0, |widths| {
                widths.capacity() * std::mem::size_of::<(NodeId, f32)>()
            })
            + self
                .svg_viewports
                .get()
                .map_or(0, measure::SvgViewports::retained_bytes)
            + self
                .single_boxes
                .get()
                .map_or(0, measure::SingleBoxIndex::retained_bytes)
            + self
                .range_text
                .get()
                .map_or(0, range_text::Index::retained_bytes)
            + self.fixed.capacity() * std::mem::size_of::<flow::Frag>()
            + self.top_layer.capacity() * std::mem::size_of::<flow::TopFrag>()
            + self.anchors.capacity() * std::mem::size_of::<(NodeId, f32)>()
            + fragment(&self.root, &mut contexts)
            + self
                .fixed
                .iter()
                .map(|frag| fragment(frag, &mut contexts))
                .sum::<usize>()
            + self
                .top_layer
                .iter()
                .map(|top| fragment(&top.fragment, &mut contexts))
                .sum::<usize>()
    }
}

#[cfg(test)]
thread_local! {
    static PASSES: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
}

#[cfg(test)]
pub(crate) fn layout_pass_count() -> usize {
    PASSES.with(std::cell::Cell::get)
}

/// Settle style and layout once. Deferred positioned children retain their
/// immutable input boxes until the containing-block pass resolves them.
pub(super) fn with_layout<R>(
    dom: &Dom,
    base: &Url,
    viewport: Viewport,
    forms: &[Form],
    controls: &ControlMap,
    images: &ImageSizes,
    finish: impl FnOnce(Option<FragmentLayout>) -> R,
) -> R {
    let _profile = diagnostics::Session::start();
    let vp = Vp {
        w: viewport.width,
        h: viewport.height,
    };
    let reuse = dom
        .layout_cache
        .borrow_mut()
        .prepare(dom, base, vp, forms, controls, images);
    let mut work = LayoutWork::default();
    for pass in 0..=64 {
        let started = Instant::now();
        let Some(root) = tree::build_document(dom, base, controls, forms, vp, reuse) else {
            return finish(None);
        };
        work.tree += started.elapsed();
        {
            let mut cache = dom.box_tree_cache.borrow_mut();
            work.tree_hits += std::mem::take(&mut cache.hits);
            work.tree_builds += std::mem::take(&mut cache.builds);
        }
        let flow = Flow {
            dom,
            base,
            forms,
            images,
            vp,
            reuse,
            imemo: Default::default(),
            grid_tracks: Default::default(),
            subgrid_rows: Default::default(),
            subgrid_columns: Default::default(),
            marker_line: Default::default(),
        };
        let started = Instant::now();
        let (frag, flow_bottom, anchors, fixed, top_layer) = flow.layout(&root);
        work.flow += started.elapsed();
        {
            let mut cache = dom.layout_cache.borrow_mut();
            work.item_hits += std::mem::take(&mut cache.item_hits);
            work.intrinsic_hits += std::mem::take(&mut cache.intrinsic_hits);
        }
        work.passes += 1;
        #[cfg(test)]
        PASSES.with(|count| count.set(count.get() + 1));
        if dom.style_depends_on_layout() && pass < 64 {
            if settle_container_sizes(dom, &frag, &fixed, &top_layer) {
                work.query_updates += 1;
                continue;
            }
        } else if pass == 64 && std::env::var_os("TRUST_LAYOUT_TRACE").is_some() {
            // Preserve the previous bounded fallback: 64 query updates, then
            // one final layout with the last available query environment.
            eprintln!("layout: container queries did not settle within 64 passes");
        }
        return finish(Some(FragmentLayout {
            root: frag,
            fixed,
            top_layer,
            flow_bottom,
            anchors,
            tracks: flow.grid_tracks.into_inner(),
            work,
        }));
    }
    unreachable!("the final layout pass always returns")
}

/// Publish the used content sizes of query containers in a complete layout.
pub(super) fn settle_container_sizes(
    dom: &Dom,
    root: &flow::Frag,
    fixed: &[flow::Frag],
    top_layer: &[flow::TopFrag],
) -> bool {
    let mut sizes = rustc_hash::FxHashMap::default();
    for fragment in std::iter::once(root)
        .chain(fixed)
        .chain(top_layer.iter().map(|top| &top.fragment))
    {
        collect_container_sizes(dom, fragment, &mut sizes);
    }
    dom.update_container_sizes(sizes)
}

fn collect_container_sizes(
    dom: &Dom,
    frag: &flow::Frag,
    sizes: &mut rustc_hash::FxHashMap<NodeId, [f32; 2]>,
) {
    if let Some(mut size) = frag.content_size {
        let kind = dom.size_container_kind(frag.node);
        if frag.paint.child_viewport || kind != 0 {
            let zoom = dom.effective_zoom(frag.node) as f32;
            size = size.map(|length| length / zoom);
        }
        if frag.paint.child_viewport
            && let Some(document) = dom.frame_document(frag.node)
        {
            // Keep both physical axes separate from the embedding element's
            // own query-container size and any inline-only containment.
            sizes.insert(document, size);
        }
        if kind != 0 {
            if kind == 1 {
                size[1] = 0.0;
            }
            sizes.insert(frag.node, size);
        }
    }
    for child in &frag.children {
        collect_container_sizes(dom, child, sizes);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn retained_rectangle_index_is_lazy_linear_and_snapshot_owned() {
        let mut html = String::from("<style>body{margin:0}div{width:12px;height:1px}</style>");
        for n in 0..1024 {
            html.push_str(&format!("<div id='n{n}'></div>"));
        }
        let mut dom = Dom::parse_document(&html);
        let base = Url::parse("https://example.com/").unwrap();
        let viewport = Viewport::new(640., 480.);
        let controls = HashMap::new();
        let images = HashMap::new();
        let nodes: Vec<_> = (0..1024)
            .map(|n| dom.get_by_id(&format!("n{n}")).unwrap())
            .collect();
        let measured = measure_retained_layout_for_box(
            &dom,
            &base,
            viewport,
            &[],
            &controls,
            &images,
            Some(nodes[0]),
        );
        assert!(!measured.complete_geometry);
        let fragments = measured.fragments.unwrap();
        assert!(
            fragments.single_boxes.get().is_none(),
            "one rectangle must not eagerly allocate the index"
        );
        let bytes_before = fragments.retained_bytes();
        for _ in 0..3 {
            for (n, &node) in nodes.iter().enumerate() {
                let rect = fragments.single_border_box(node).unwrap();
                assert_eq!(
                    (rect.left, rect.top, rect.width, rect.height),
                    (0., n as f64, 12., 1.)
                );
            }
        }
        let index = fragments.single_boxes.get().unwrap();
        assert_eq!(
            index.visited, 1026,
            "three sweeps must visit each actual fragment only once"
        );
        assert_eq!(
            fragments.retained_bytes() - bytes_before,
            index.retained_bytes()
        );
        let full = fragments.measure_boxes(&dom).0;
        for &node in &nodes {
            assert_eq!(fragments.single_border_box(node), full.get(&node).copied());
        }

        // Old products are immutable even if a consumer still owns them after
        // a new style/layout transaction. The new result starts with no index.
        dom.set_attr(nodes[1], "style", "width:37px;height:5px");
        let changed = measure_retained_layout_for_box(
            &dom,
            &base,
            viewport,
            &[],
            &controls,
            &images,
            Some(nodes[1]),
        );
        assert_eq!(changed.boxes[&nodes[1]].width, 37.);
        let replacement = changed.fragments.unwrap();
        assert!(replacement.single_boxes.get().is_none());
        assert_eq!(replacement.single_border_box(nodes[2]).unwrap().top, 6.);
        assert_eq!(fragments.single_border_box(nodes[2]).unwrap().top, 2.);
        assert_eq!(fragments.single_border_box(nodes[1]).unwrap().width, 12.);
        assert!(!std::ptr::eq(
            index,
            replacement.single_boxes.get().unwrap()
        ));
        let lifetime = Arc::downgrade(&fragments);
        drop(fragments);
        assert!(
            lifetime.upgrade().is_none(),
            "index lifetime must not retain an obsolete layout"
        );
    }

    #[test]
    fn retained_layout_consumes_the_settled_container_query_pass() {
        let html = r#"<style>
            body { margin:0 }
            #container { container-type:inline-size; width:300px }
            #child { width:50px; height:20px }
            @container (width > 200px) { #child { width:120px } }
        </style><div id="container"><div id="child"></div></div>"#;
        let dom = Dom::parse_document(html);
        let base = Url::parse("https://example.com/").unwrap();
        let viewport = Viewport::new(640., 480.);
        let controls = HashMap::new();
        let images = HashMap::new();
        let first = measure_retained_layout(&dom, &base, viewport, &[], &controls, &images);
        assert_eq!(
            first.work.passes, 2,
            "initial query environment plus settled result"
        );
        assert_eq!(first.work.query_updates, 1);
        assert_eq!(first.boxes[&dom.get_by_id("child").unwrap()].width, 120.);
        let _inputs = crate::layout2::stable_global_layout_inputs();
        let warm = measure_retained_layout(&dom, &base, viewport, &[], &controls, &images);
        assert_eq!(
            warm.work.passes, 1,
            "stable queries must not add a disposable preflight"
        );
        assert_eq!(first.boxes, warm.boxes);
        let before_paint = layout_pass_count();
        let retained = paint_retained_layout(
            &dom,
            &base,
            &controls,
            &images,
            first.fragments.unwrap(),
            first.boxes,
            first.tracks,
            true,
        );
        assert_eq!(
            layout_pass_count(),
            before_paint,
            "painting must consume existing fragments"
        );
        let cold_dom = Dom::parse_document(html);
        let cold = lay_out_graphical(&cold_dom, &base, viewport, &[], &controls, &images);
        assert!(
            retained.presentation_eq(&cold),
            "retained paint must match a cold full transaction"
        );
    }

    #[test]
    fn retained_layout_nested_queries_and_mutations_match_cold_recomputation() {
        let html = r#"<style>
            body { margin:0 }
            #outer { container-type:inline-size; width:480px }
            #inner { container-type:inline-size; width:100px; height:65px; overflow:auto }
            #grid { display:grid; grid-template-columns:1fr 2fr; width:100%; height:120px }
            #fixed { position:fixed; right:3px; bottom:7px; width:11px; height:13px }
            @container (width > 300px) { #inner { width:350px } }
            @container (width > 200px) { #grid { height:210px } }
        </style><div id="outer"><div id="inner"><div id="grid"><span>alpha</span><span>beta</span></div></div></div><div id="fixed"></div>"#;
        let mut dom = Dom::parse_document(html);
        let base = Url::parse("https://example.com/").unwrap();
        let viewport = Viewport::new(640., 480.);
        let controls = HashMap::new();
        let images = HashMap::new();
        let _inputs = crate::layout2::stable_global_layout_inputs();
        for width in [480, 220, 600, 220, 480] {
            let style = format!("width:{width}px");
            dom.set_attr(dom.get_by_id("outer").unwrap(), "style", &style);
            let measured = measure_retained_layout(&dom, &base, viewport, &[], &controls, &images);
            let inner = dom.get_by_id("inner").unwrap();
            assert_eq!(
                measured.boxes[&inner].width,
                if width > 300 { 350. } else { 100. }
            );
            let retained = paint_retained_layout(
                &dom,
                &base,
                &controls,
                &images,
                measured.fragments.unwrap(),
                measured.boxes.clone(),
                measured.tracks.clone(),
                true,
            );
            let mut cold_dom = Dom::parse_document(html);
            cold_dom.set_attr(cold_dom.get_by_id("outer").unwrap(), "style", &style);
            let cold = lay_out_graphical(&cold_dom, &base, viewport, &[], &controls, &images);
            assert!(
                retained.presentation_eq(&cold),
                "presentation changed after width {width}"
            );
            let (boxes, tracks, scrolling) =
                measure_boxes_css(&cold_dom, &base, viewport, &[], &controls, &images);
            assert_eq!(measured.boxes, boxes);
            assert_eq!(measured.tracks, tracks);
            assert_eq!(
                measured.scrolling_areas, scrolling,
                "overflow must come from the settled pass"
            );
            let terminal_viewport = TerminalViewport::new(80, 30, 8.0, 16.0);
            let retained_terminal = adapt_terminal(&retained, terminal_viewport, &HashMap::new());
            let cold_terminal = adapt_terminal(&cold, terminal_viewport, &HashMap::new());
            assert_eq!(
                retained_terminal.rows, cold_terminal.rows,
                "terminal must consume the same fragments"
            );
        }
    }
}
