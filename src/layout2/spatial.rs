//! Retained scroll/clip ancestry for one completed layout.
//!
//! CSS Overflow 3 #scrolling and CSS Position 3 #def-cb follow containing
//! blocks, not DOM parents. This tree is immutable; only scroll positions are
//! sampled from the DOM. Geometry, graphical clipping and hit testing share
//! its ancestry. Scrolling never invalidates layout, shaping or this index.
//! CSSWG local snapshot 81c27f686901 (2026-09-06).

use super::flow::{Frag, FragKind, TopFrag};
use super::overflow::{Overflow, textarea_overflow, viewport_overflow_source_for};
use super::style::Pos;
use super::{Dom, NO_NODE, NodeId};
use crate::core::CssPoint;
use crate::render::{Affine2d, CssRect};
use rustc_hash::FxHashMap;

type Chain = Option<usize>;

#[derive(Clone, Copy, Debug)]
struct Space {
    chain: Chain,
    sticky: Chain,
    viewport_fixed: bool,
    containing_block: NodeId,
}

impl Default for Space {
    fn default() -> Self {
        Self {
            chain: None,
            sticky: None,
            viewport_fixed: false,
            containing_block: NO_NODE,
        }
    }
}

#[derive(Clone, Copy, Debug, Default)]
struct NodeSpaces {
    border: Space,
    content: Space,
}

#[derive(Clone, Copy)]
struct Context {
    normal: Space,
    absolute: Space,
    fixed: Space,
    transform: Affine2d,
    root: NodeId,
    viewport_source: Option<NodeId>,
    track_content_visibility: bool,
    viewport: super::value::Vp,
}

#[derive(Clone, Debug)]
pub(super) struct ScrollLink {
    parent: Chain,
    pub node: NodeId,
    pub axes: [bool; 2],
    /// CSSOM View changes coordinate systems at a nested Document, whereas
    /// paint keeps the embedding scrollport and all its ancestors.
    viewport: bool,
    pub size: [f32; 2],
    /// Inline overflow of the editor's single shaped line. Absent on
    /// other boxes. Its padding and the field surface stay stationary.
    pub input_range: Option<f32>,
    /// A select menu has an independent scrollport. Whether its
    /// containing block is the viewport is independent of its button.
    picker_fixed: Option<bool>,
    clip_origin: CssPoint,
    /// Ancestor clipping is independent of the scrollport's size
    /// and of the padding area used as an explicit observer root.
    clip: CssRect,
    clip_axes: [bool; 2],
    transform: Affine2d,
}

impl ScrollLink {
    pub(super) fn scroll_key(&self) -> NodeId {
        if self.picker_fixed.is_some() {
            crate::render::picker_scroll_key(self.node)
        } else {
            self.node
        }
    }

    pub(super) fn picker_clip(&self) -> Option<CssRect> {
        self.picker_fixed.map(|_| self.clip)
    }

    pub(super) fn input_area(&self) -> Option<(CssRect, crate::core::CssSize)> {
        let extra = self.input_range?;
        let [width, height] = self.size;
        let viewport = CssRect::new(self.clip_origin.x, self.clip_origin.y, width, height);
        let content = crate::core::CssSize::new(
            width + if self.axes[0] { extra } else { 0. },
            height + if self.axes[1] { extra } else { 0. },
        );
        Some((viewport, content))
    }

    /// A textarea's inline content and a nested viewport have their own
    /// clip. For ordinary scroll containers keep the precise paint clip.
    pub(super) fn viewport_clip(&self) -> Option<CssRect> {
        (!self.viewport && self.clip_axes == [true, true]).then_some(self.clip)
    }
}

#[derive(Clone, Copy)]
struct Scrollport {
    bounds: CssRect,
    clip: CssRect,
    overflow: [Overflow; 2],
    viewport: bool,
}

/// Keep the target polygon in viewport coordinates while applying rotated or
/// skewed scrollport clips. Bounding the rectangle in every local space
/// expands it each time the result is mapped back.
struct IntersectionPolygon {
    points: Vec<CssPoint>,
    scratch: Vec<CssPoint>,
}

impl IntersectionPolygon {
    fn new(rect: CssRect) -> Self {
        let right = rect.x + rect.width;
        let bottom = rect.y + rect.height;
        Self {
            points: vec![
                CssPoint::new(rect.x, rect.y),
                CssPoint::new(right, rect.y),
                CssPoint::new(right, bottom),
                CssPoint::new(rect.x, bottom),
            ],
            scratch: Vec::new(),
        }
    }

    fn clip(&mut self, distance: impl Fn(CssPoint) -> f32) {
        let Some(&last) = self.points.last() else {
            return;
        };
        let mut previous = last;
        let mut old_distance = distance(previous);
        self.scratch.clear();
        for &point in &self.points {
            let new_distance = distance(point);
            if (old_distance < 0.) != (new_distance < 0.) {
                let weight = (old_distance / (old_distance - new_distance)).clamp(0., 1.);
                self.scratch.push(CssPoint::new(
                    previous.x + (point.x - previous.x) * weight,
                    previous.y + (point.y - previous.y) * weight,
                ));
            }
            // Edge contact is a zero-area intersection, not an empty polygon.
            if new_distance >= 0. {
                self.scratch.push(point);
            }
            previous = point;
            old_distance = new_distance;
        }
        std::mem::swap(&mut self.points, &mut self.scratch);
    }

    fn bounds(&self) -> Option<CssRect> {
        let first = *self.points.first()?;
        let mut edges = [first.x, first.y, first.x, first.y];
        for point in &self.points[1..] {
            edges[0] = edges[0].min(point.x);
            edges[1] = edges[1].min(point.y);
            edges[2] = edges[2].max(point.x);
            edges[3] = edges[3].max(point.y);
        }
        Some(CssRect::new(
            edges[0],
            edges[1],
            edges[2] - edges[0],
            edges[3] - edges[1],
        ))
    }
}

pub(super) fn overlap(left: CssRect, right: CssRect) -> Option<CssRect> {
    let x = left.x.max(right.x);
    let y = left.y.max(right.y);
    let width = (left.x + left.width).min(right.x + right.width) - x;
    let height = (left.y + left.height).min(right.y + right.height) - y;
    (width >= 0. && height >= 0.).then(|| CssRect::new(x, y, width, height))
}

impl Scrollport {
    fn empty(viewport: bool) -> Self {
        Self {
            bounds: CssRect::default(),
            clip: CssRect::default(),
            overflow: [Overflow::Visible; 2],
            viewport,
        }
    }
}

#[derive(Clone, Debug, Default)]
pub(super) struct ScrollTree {
    links: Vec<ScrollLink>,
    stickies: Vec<StickyLink>,
    nodes: FxHashMap<NodeId, NodeSpaces>,
    auto_clip_edges: Vec<(NodeId, CssRect)>,
    shape_clips: FxHashMap<NodeId, (crate::render::PaintShape, Affine2d)>,
}

#[derive(Clone, Debug)]
struct StickyLink {
    parent: Chain,
    geometry: super::sticky::Geometry,
    basis: [f32; 4],
}

impl ScrollTree {
    pub fn new(
        dom: &Dom,
        root: &Frag,
        fixed: &[Frag],
        top_layer: &[TopFrag],
        vp: super::value::Vp,
    ) -> Self {
        let mut tree = Self::default();
        let mut constraints = FxHashMap::default();
        for root in std::iter::once(root)
            .chain(fixed)
            .chain(top_layer.iter().map(|top| &top.fragment))
        {
            constraints.extend(
                super::sticky::collect(dom, root, vp, None)
                    .into_iter()
                    .map(|geometry| (geometry.constraint.node, geometry)),
            );
        }
        let document_root = dom.document_element().unwrap_or(NO_NODE);
        let context = Context {
            normal: Space::default(),
            absolute: Space::default(),
            fixed: Space {
                viewport_fixed: true,
                ..Space::default()
            },
            transform: Affine2d::IDENTITY,
            root: document_root,
            viewport_source: viewport_overflow_source_for(dom, document_root),
            track_content_visibility: dom.may_have_auto_content_visibility(),
            viewport: vp,
        };
        tree.walk(dom, root, context, &constraints);
        for fragment in fixed {
            tree.walk(
                dom,
                fragment,
                Context {
                    normal: context.fixed,
                    absolute: context.fixed,
                    ..context
                },
                &constraints,
            );
        }
        for top in top_layer {
            let space = Space {
                viewport_fixed: top.fixed,
                ..Space::default()
            };
            tree.walk(
                dom,
                &top.fragment,
                Context {
                    normal: space,
                    absolute: space,
                    fixed: space,
                    ..context
                },
                &constraints,
            );
        }
        tree
    }

    fn link(&mut self, space: Space, node: NodeId, port: Scrollport, transform: Affine2d) -> Space {
        let id = self.links.len();
        self.links.push(ScrollLink {
            parent: space.chain,
            node,
            axes: port.overflow.map(Overflow::scrollable),
            viewport: port.viewport,
            size: [port.bounds.width, port.bounds.height],
            input_range: None,
            picker_fixed: None,
            clip_origin: CssPoint::new(port.bounds.x, port.bounds.y),
            clip: port.clip,
            clip_axes: port.overflow.map(|value| value != Overflow::Visible),
            transform,
        });
        Space {
            chain: Some(id),
            ..space
        }
    }

    fn walk(
        &mut self,
        dom: &Dom,
        fragment: &Frag,
        context: Context,
        constraints: &FxHashMap<NodeId, super::sticky::Geometry>,
    ) {
        if matches!(fragment.kind, FragKind::Fixed(_) | FragKind::Oof(..)) {
            return;
        }
        let mut border = match fragment.paint.position {
            // CSS Position 3 #absolute-cb: a positioned inline box of the
            // parent's formatting context contains it; that box scrolls and
            // clips with the parent's in-flow content.
            Pos::Absolute if fragment.flow.inline_cb => context.normal,
            Pos::Absolute => context.absolute,
            Pos::Fixed => context.fixed,
            _ => context.normal,
        };
        if let Some(geometry) = constraints.get(&fragment.node) {
            let id = self.stickies.len();
            self.stickies.push(StickyLink {
                parent: border.sticky,
                geometry: geometry.clone(),
                basis: context.transform.0[..4].try_into().unwrap(),
            });
            border.sticky = Some(id);
        }
        let transform = context.transform.then(super::transform::matrix(fragment));
        let mut content = border;
        let is_box = matches!(fragment.kind, FragKind::Block | FragKind::TableCell(_));
        let viewport = fragment.paint.child_viewport;
        let overflow = if is_box && dom.tag_name(fragment.node) == Some("textarea") {
            textarea_overflow(dom, fragment.node)
        } else if is_box && let Some(axis) = super::overflow::input_axis(dom, fragment.node) {
            super::overflow::input_overflow(axis)
        } else {
            fragment.paint.overflow
        };
        if is_box
            && fragment.node != NO_NODE
            && (viewport
                || (fragment.node != context.root
                    && Some(fragment.node) != context.viewport_source
                    && overflow != [Overflow::Visible; 2]))
        {
            let bounds = if viewport {
                fragment.content_box()
            } else {
                fragment.scroll_padding_box()
            };
            content = self.link(
                border,
                fragment.node,
                Scrollport {
                    bounds,
                    clip: if viewport {
                        bounds
                    } else {
                        super::overflow::clip_edge(dom, fragment, overflow)
                    },
                    overflow: if viewport {
                        [Overflow::Auto; 2]
                    } else {
                        overflow
                    },
                    viewport,
                },
                transform,
            );
        }
        if let Some(node) = fragment.select_popup()
            && overflow != [Overflow::Visible; 2]
        {
            let bounds = fragment.scroll_padding_box();
            content = self.link(
                border,
                node,
                Scrollport {
                    bounds,
                    clip: bounds,
                    overflow,
                    viewport: false,
                },
                transform,
            );
            if let Some(index) = content.chain {
                self.links[index].picker_fixed = Some(border.viewport_fixed);
            }
        }
        if is_box && fragment.node == NO_NODE && fragment.paint.split_inline != NO_NODE {
            self.nodes
                .entry(fragment.paint.split_inline)
                .or_insert(NodeSpaces { border, content });
        }
        if is_box && fragment.node != NO_NODE {
            self.nodes
                .insert(fragment.node, NodeSpaces { border, content });
            if fragment.paint.has_clip_path
                && let Some(value) = dom.computed_value_resolved(fragment.node, "clip-path")
                && let Some(shape) = super::clip_path::ClipPath::for_fragment(
                    dom,
                    fragment.node,
                    &value,
                    fragment,
                    context.viewport,
                    dom.doc_url(),
                )
            {
                self.shape_clips.insert(fragment.node, (shape, transform));
            }
            if context.track_content_visibility && dom.auto_content_visibility(fragment.node) {
                // CSS Containment 2 #relevant-to-the-user uses the
                // paint containment box's overflow clip edge.
                let edge = super::overflow::clip_edge(dom, fragment, overflow);
                self.auto_clip_edges
                    .push((fragment.node, super::transform::bounds(transform, edge)));
            }
        }
        if let FragKind::Line(line) = &fragment.kind {
            // Non-replaced inline wrappers have no scrollports of their own.
            // Record their placement at their pieces, crossing slots and
            // shadow roots through flat-tree ancestry. A replaced textarea
            // can scroll the value drawn inside its own inline box.
            for piece in line.laid_pieces() {
                let mut node = (piece.item.node != NO_NODE).then_some(piece.item.node);
                if context.track_content_visibility
                    && let Some(id) = node
                    && let Some(padding_box) =
                        super::measure::replaced_padding_box(fragment, line, piece)
                    && dom.auto_content_visibility(id)
                {
                    self.auto_clip_edges
                        .push((id, super::transform::bounds(transform, padding_box)));
                }
                // Reuse the shaped value, including the masking run for
                // passwords. The hint is not editable scrolling content.
                // A blockified input already has a link on its outer box.
                if let Some(id) = node
                    && matches!(piece.item.kind, super::ItemKind::Form)
                    && let Some(axis) = super::overflow::input_axis(dom, id)
                {
                    if !self.nodes.contains_key(&id)
                        && let Some(bounds) =
                            super::measure::replaced_padding_box(fragment, line, piece)
                    {
                        let content = self.link(
                            border,
                            id,
                            Scrollport {
                                bounds,
                                clip: bounds,
                                overflow: super::overflow::input_overflow(axis),
                                viewport: false,
                            },
                            transform,
                        );
                        self.nodes.insert(id, NodeSpaces { border, content });
                        node = dom.parent_flat(id);
                    }
                    if let Some(link) = self
                        .nodes
                        .get(&id)
                        .and_then(|spaces| spaces.content.chain)
                        .and_then(|i| self.links.get_mut(i))
                        .filter(|link| link.node == id)
                    {
                        link.input_range = Some(match &piece.shaped {
                            Some(label)
                                if piece.item.pseudo.is_none() && !label.text.is_empty() =>
                            {
                                let indent = super::graphics::control_indent(
                                    dom,
                                    id,
                                    piece,
                                    context.viewport,
                                );
                                (label.advance + indent - piece.paint_width).max(0.)
                            }
                            _ => 0.,
                        });
                    }
                }
                if let Some(id) = node
                    && piece.replaced_box.is_some()
                    && !line.sideways
                    && dom.tag_name(id) == Some("textarea")
                    && !self.nodes.contains_key(&id)
                {
                    let content = self.link(
                        border,
                        id,
                        Scrollport {
                            overflow: textarea_overflow(dom, id),
                            ..Scrollport::empty(false)
                        },
                        transform,
                    );
                    self.nodes.insert(id, NodeSpaces { border, content });
                    node = dom.parent_flat(id);
                }
                while let Some(id) = node {
                    if self.nodes.contains_key(&id) {
                        break;
                    }
                    self.nodes.insert(
                        id,
                        NodeSpaces {
                            border,
                            content: border,
                        },
                    );
                    node = dom.parent_flat(id);
                }
            }
        }
        let containing = Space {
            containing_block: if is_box && fragment.node != NO_NODE {
                fragment.node
            } else {
                content.containing_block
            },
            ..content
        };
        let mut child = Context {
            normal: containing,
            absolute: if fragment.paint.cb_abs {
                containing
            } else {
                context.absolute
            },
            fixed: if fragment.paint.cb_fixed {
                containing
            } else {
                context.fixed
            },
            transform,
            ..context
        };
        if viewport {
            // A child viewport's fixed boxes keep its clip, but not the
            // scrolling translation of its document canvas.
            let fixed_clip = self.link(border, fragment.node, Scrollport::empty(true), transform);
            child.fixed = Space {
                viewport_fixed: true,
                containing_block: NO_NODE,
                ..fixed_clip
            };
            child.normal.viewport_fixed = false;
            child.normal.sticky = None;
            child.normal.containing_block = NO_NODE;
            child.fixed.sticky = None;
            child.absolute = child.normal;
            child.transform = Affine2d::IDENTITY;
            child.root = fragment.children.first().map_or(NO_NODE, |f| f.node);
            child.viewport_source = viewport_overflow_source_for(dom, child.root);
        }
        if fragment.paint.legend_gap.is_some()
            && let Some(legend) = fragment.children.first()
        {
            let outer = Space {
                containing_block: fragment.node,
                ..border
            };
            let mut legend_context = Context {
                normal: outer,
                ..child
            };
            if fragment.paint.cb_abs {
                legend_context.absolute = outer;
            }
            if fragment.paint.cb_fixed {
                legend_context.fixed = outer;
            }
            self.walk(dom, legend, legend_context, constraints);
        }
        for fragment in fragment.scroll_children() {
            self.walk(dom, fragment, child, constraints);
        }
        // CSS Inline 3 #invisible-line-boxes. A phantom anchor has no
        // piece to visit above, but its position moves with the content
        // of the containing block. Real fragments keep precedence.
        if let Some(anchors) = &fragment.paint.phantom_anchors {
            for &(node, _) in anchors.iter() {
                self.nodes.entry(node).or_insert(NodeSpaces {
                    border: child.normal,
                    content: child.normal,
                });
            }
        }
    }

    pub fn has_space(&self, node: NodeId) -> bool {
        self.nodes.contains_key(&node)
    }

    pub fn chain(&self, node: NodeId, content: bool) -> impl Iterator<Item = &ScrollLink> {
        let mut next = self.nodes.get(&node).and_then(|spaces| {
            if content {
                spaces.content.chain
            } else {
                spaces.border.chain
            }
        });
        std::iter::from_fn(move || {
            let link = self.links.get(next?)?;
            next = link.parent;
            Some(link)
        })
    }

    pub fn viewport_fixed(&self, node: NodeId) -> bool {
        self.nodes
            .get(&node)
            .is_some_and(|spaces| spaces.border.viewport_fixed)
    }

    pub fn axes(&self, node: NodeId) -> [bool; 2] {
        self.scrollport(node).map_or([false; 2], |link| link.axes)
    }

    pub fn scrollport(&self, node: NodeId) -> Option<&ScrollLink> {
        self.chain(node, true)
            .next()
            .filter(|link| link.node == node)
    }

    /// Intersection Observer §3.2.8 uses the containing block chain to
    /// validate an explicit element root, including positioned descendants.
    pub(super) fn is_contained_by(&self, mut target: NodeId, root: NodeId) -> bool {
        for _ in 0..self.nodes.len() {
            let Some(space) = self.nodes.get(&target) else {
                return false;
            };
            let container = space.border.containing_block;
            if container == root && container != target {
                return true;
            }
            if container == target || container == NO_NODE {
                return false;
            }
            target = container;
        }
        false
    }

    fn clip_to_viewport(
        &self,
        dom: &Dom,
        link: &ScrollLink,
        scroll: CssPoint,
        origin: CssPoint,
    ) -> Affine2d {
        let (placement, fixed) = if let Some(fixed) = link.picker_fixed {
            (CssPoint::default(), fixed)
        } else {
            (
                self.offset_at(dom, link.node, scroll),
                self.viewport_fixed(link.node),
            )
        };
        let scroll = if fixed { CssPoint::default() } else { scroll };
        Affine2d::translate(
            placement.x - origin.x - scroll.x,
            placement.y - origin.y - scroll.y,
        )
        .then(link.transform)
    }

    pub(super) fn observer_root_padding(
        &self,
        dom: &Dom,
        root: NodeId,
        scroll: CssPoint,
        origin: CssPoint,
    ) -> Option<CssRect> {
        let link = self.scrollport(root).filter(|link| !link.viewport)?;
        Some(super::transform::bounds(
            self.clip_to_viewport(dom, link, scroll, origin),
            CssRect::new(
                link.clip_origin.x,
                link.clip_origin.y,
                link.size[0],
                link.size[1],
            ),
        ))
    }

    /// Intersection Observer §3.2.7 (#calculate-intersection-rect-algo):
    /// map into each containing block's space before applying its clip. A
    /// scrollport's own scrolling translates its contents, never its clip.
    /// A nested Document's viewport is applied by its local observer root.
    pub(super) fn clip_observer_target(
        &self,
        dom: &Dom,
        target: NodeId,
        root: Option<NodeId>,
        mut rect: CssRect,
        view: ObserverViewport,
    ) -> Option<CssRect> {
        let ObserverViewport {
            scroll,
            origin,
            margin,
        } = view;
        let target_bounds = rect;
        let mut polygon = None;
        for link in self.chain(target, false) {
            if link.viewport
                || root
                    .is_some_and(|root| link.node == root || !self.is_contained_by(link.node, root))
            {
                break;
            }
            // CSS Overflow 3: hidden, auto and scroll establish scroll
            // containers. Pure clip and paint containment do not.
            let clip = match margin {
                Some(margin) if link.axes[0] || link.axes[1] => {
                    margin.expand(link.clip, dom.effective_zoom(link.node))?
                }
                _ => link.clip,
            };
            let transform = self.clip_to_viewport(dom, link, scroll, origin);
            let [_, b, c, _, _, _] = transform.0;
            if polygon.is_none() && b == 0. && c == 0. {
                let port = super::transform::bounds(transform, clip);
                let [clip_x, clip_y] = link.clip_axes;
                rect = overlap(
                    rect,
                    CssRect::new(
                        if clip_x { port.x } else { rect.x },
                        if clip_y { port.y } else { rect.y },
                        if clip_x { port.width } else { rect.width },
                        if clip_y { port.height } else { rect.height },
                    ),
                )?;
                continue;
            }
            let inverse = transform.inverse()?;
            let polygon = polygon.get_or_insert_with(|| IntersectionPolygon::new(rect));
            if link.clip_axes[0] {
                let left = clip.x;
                let right = left + clip.width;
                polygon.clip(|point| inverse.map_point(point).x - left);
                polygon.clip(|point| right - inverse.map_point(point).x);
            }
            if link.clip_axes[1] {
                let top = clip.y;
                let bottom = top + clip.height;
                polygon.clip(|point| inverse.map_point(point).y - top);
                polygon.clip(|point| bottom - inverse.map_point(point).y);
            }
        }
        if let Some(polygon) = polygon {
            rect = overlap(polygon.bounds()?, target_bounds)?;
        }
        if !self.shape_clips.is_empty() {
            // Intersection Observer #calculate-intersection-rect-algo
            // applies each containing block's clip-path independently
            // of overflow. A scroll margin cannot expand that path.
            let mut cursor = target;
            for _ in 0..self.nodes.len() {
                let Some(space) = self.nodes.get(&cursor) else {
                    break;
                };
                let ancestor = space.border.containing_block;
                if ancestor == cursor || ancestor == NO_NODE || root == Some(ancestor) {
                    break;
                }
                cursor = ancestor;
                let Some((shape, transform)) = self.shape_clips.get(&ancestor) else {
                    continue;
                };
                let placement = self.offset_at(dom, ancestor, scroll);
                let window = if self.viewport_fixed(ancestor) {
                    CssPoint::default()
                } else {
                    scroll
                };
                let matrix = Affine2d::translate(
                    placement.x - origin.x - window.x,
                    placement.y - origin.y - window.y,
                )
                .then(*transform);
                rect = crate::render::observer_clip_bounds(shape, matrix, rect)?;
            }
        }
        Some(rect)
    }

    #[cfg(test)]
    pub fn offset(&self, dom: &Dom, node: NodeId) -> CssPoint {
        self.offset_at(dom, node, CssPoint::default())
    }

    pub fn offset_at(&self, dom: &Dom, node: NodeId, viewport_scroll: CssPoint) -> CssPoint {
        self.offset_for_space(dom, node, viewport_scroll, false)
    }

    pub(super) fn content_offset_at(
        &self,
        dom: &Dom,
        node: NodeId,
        viewport_scroll: CssPoint,
    ) -> CssPoint {
        self.offset_for_space(dom, node, viewport_scroll, true)
    }

    fn offset_for_space(
        &self,
        dom: &Dom,
        node: NodeId,
        viewport_scroll: CssPoint,
        content: bool,
    ) -> CssPoint {
        let mut delta = CssPoint::default();
        for link in self.chain(node, content) {
            if link.viewport {
                break;
            }
            let (x, y) = if link.picker_fixed.is_some() {
                let p = dom.select_popup_offset(link.node).unwrap_or_default();
                (p.x, p.y)
            } else {
                (
                    if link.axes[0] {
                        dom.scroll_metric(link.node, 1).unwrap_or(0.) as f32
                    } else {
                        0.
                    },
                    if link.axes[1] {
                        dom.scroll_metric(link.node, 0).unwrap_or(0.) as f32
                    } else {
                        0.
                    },
                )
            };
            let [a, b, c, d, _, _] = link.transform.0;
            // Translations are vectors, not points. No matrix inversion is
            // needed, including singular transforms and negative scales.
            delta.x -= a * x + c * y;
            delta.y -= b * x + d * y;
        }
        let sticky = self.sticky_offset(dom, node, viewport_scroll, true);
        CssPoint::new(delta.x + sticky.x, delta.y + sticky.y)
    }

    pub fn sticky_offset(
        &self,
        dom: &Dom,
        node: NodeId,
        viewport_scroll: CssPoint,
        visual: bool,
    ) -> CssPoint {
        let viewport_scroll = if self.viewport_fixed(node) {
            CssPoint::default()
        } else {
            viewport_scroll
        };
        let mut next = self
            .nodes
            .get(&node)
            .and_then(|spaces| spaces.border.sticky);
        let mut delta = CssPoint::default();
        let mut chain = Vec::new();
        while let Some(link) = next.and_then(|id| self.stickies.get(id)) {
            chain.push(link);
            next = link.parent;
        }
        let mut parent = CssPoint::default();
        for link in chain.into_iter().rev() {
            let sample = |container: Option<usize>| {
                container.map_or(viewport_scroll, |container| {
                    CssPoint::new(
                        dom.scroll_metric(container, 1).unwrap_or(0.) as f32,
                        dom.scroll_metric(container, 0).unwrap_or(0.) as f32,
                    )
                })
            };
            let scroll = CssPoint::new(
                sample(link.geometry.constraint.horizontal_container).x,
                sample(link.geometry.constraint.container).y,
            );
            let offset =
                link.geometry
                    .constraint
                    .offset_with_parent(scroll, link.geometry.viewport, parent);
            parent.x += offset.x;
            parent.y += offset.y;
            if visual {
                let [a, b, c, d] = link.basis;
                delta.x += a * offset.x + c * offset.y;
                delta.y += b * offset.x + d * offset.y;
            } else {
                delta.x += offset.x;
                delta.y += offset.y;
            }
        }
        delta
    }

    pub fn retained_bytes(&self) -> usize {
        self.links.capacity() * std::mem::size_of::<ScrollLink>()
            + self.stickies.capacity() * std::mem::size_of::<StickyLink>()
            + self.nodes.capacity() * std::mem::size_of::<(NodeId, NodeSpaces)>()
            + self.auto_clip_edges.capacity() * std::mem::size_of::<(NodeId, CssRect)>()
            + self.shape_clips.capacity()
                * std::mem::size_of::<(NodeId, (crate::render::PaintShape, Affine2d))>()
            + self
                .shape_clips
                .values()
                .map(|(shape, _)| shape.retained_bytes())
                .sum::<usize>()
    }
}

/// Intersection Observer #apply-scroll-margin-to-a-scrollport.
/// Dilate before mapping through the current transformation matrix.
/// Both axes use the undilated width as the percentage basis.
#[derive(Copy, Clone, Default)]
pub(crate) struct ObserverMargin {
    pub sides: [f64; 4],
    pub percentages: u8,
}
impl ObserverMargin {
    fn expand(self, rect: CssRect, zoom: f64) -> Option<CssRect> {
        let delta = |side: usize| {
            if self.percentages & (1 << side) != 0 {
                self.sides[side] * f64::from(rect.width) / 100.
            } else {
                self.sides[side] * zoom
            }
        };
        let [top, right, bottom, left] = [0, 1, 2, 3].map(delta);
        let width = f64::from(rect.width) + left + right;
        let height = f64::from(rect.height) + top + bottom;
        let coord = |n: f64| n.clamp(-1e30, 1e30) as f32;
        (width >= 0. && height >= 0.).then(|| {
            CssRect::new(
                coord(f64::from(rect.x) - left),
                coord(f64::from(rect.y) - top),
                coord(width),
                coord(height),
            )
        })
    }
}

#[derive(Copy, Clone)]
pub(crate) struct ObserverViewport {
    pub scroll: CssPoint,
    pub origin: CssPoint,
    pub margin: Option<ObserverMargin>,
}

pub(crate) struct ObserverClips {
    pub(crate) intersection: Option<CssRect>,
    pub(crate) root_padding: Option<CssRect>,
    pub(crate) root_scrolls: bool,
    pub(crate) contained: bool,
}

impl super::LayoutFragments {
    /// CSS Containment 2 #proximity-to-the-viewport. Measure the paint
    /// containment box's padding edge in its document viewport, using the
    /// same sticky/fixed placement and transformed clips as observers.
    pub(crate) fn auto_content_visibility_samples(
        &self,
        dom: &Dom,
        document: NodeId,
        scroll: CssPoint,
        origin: CssPoint,
        viewport: CssRect,
    ) -> FxHashMap<NodeId, bool> {
        let tree = self.scroll_tree(dom);
        let mut samples = FxHashMap::default();
        for &(node, edge) in &tree.auto_clip_edges {
            if dom.owner_document(node) != Some(document) {
                continue;
            }
            let placement = tree.offset_at(dom, node, scroll);
            let offset = if tree.viewport_fixed(node) {
                CssPoint::default()
            } else {
                scroll
            };
            let rect = CssRect::new(
                edge.x + placement.x - origin.x - offset.x,
                edge.y + placement.y - origin.y - offset.y,
                edge.width,
                edge.height,
            );
            let near = !dom.inside_skipped_contents(node)
                && tree
                    .clip_observer_target(
                        dom,
                        node,
                        None,
                        rect,
                        ObserverViewport {
                            scroll,
                            origin,
                            margin: None,
                        },
                    )
                    .and_then(|clip| overlap(viewport, clip))
                    .is_some();
            *samples.entry(node).or_default() |= near;
        }
        samples
    }

    /// Intersection Observer #calculate-intersection-rect-algo. The
    /// implicit root is the top-level viewport. Map its visible region
    /// down the embedding chain, clipping each document to its own
    /// viewport, so all targets in it share one projection per observer.
    /// Coordinates stay in the shared physical layout until the last step.
    pub(crate) fn observer_frame_clip(
        &self,
        dom: &Dom,
        document: NodeId,
        mut bounds: CssRect,
        margin: Option<ObserverMargin>,
        scrolls: impl ExactSizeIterator<Item = CssPoint>,
    ) -> Option<CssRect> {
        let tree = self.scroll_tree(dom);
        let mut ancestors = Vec::with_capacity(scrolls.len());
        let mut owner = dom.frame_owner(document);
        for scroll in scrolls {
            let frame = owner?;
            if dom.inside_skipped_contents(frame) {
                return None;
            }
            let link = tree.scrollport(frame).filter(|link| link.viewport)?;
            let zoom = dom.document_zoom(frame) as f32;
            ancestors.push((link, CssPoint::new(scroll.x * zoom, scroll.y * zoom)));
            owner = dom.frame_owner(frame);
        }
        if owner.is_some() || ancestors.is_empty() {
            return None;
        }
        let mut origin = CssPoint::default();
        for (link, scroll) in ancestors.into_iter().rev() {
            let view = ObserverViewport {
                origin,
                scroll,
                margin,
            };
            let visible = tree.clip_observer_target(dom, link.node, None, bounds, view)?;
            let into_parent = tree
                .clip_to_viewport(dom, link, scroll, origin)
                .then(Affine2d::translate(link.clip_origin.x, link.clip_origin.y));
            let local = super::transform::bounds(into_parent.inverse()?, visible);
            let port = CssRect::new(0., 0., link.size[0], link.size[1]);
            let port = match margin {
                Some(m) => m.expand(port, dom.effective_zoom(link.node))?,
                None => port,
            };
            bounds = overlap(local, port)?;
            origin = link.clip_origin;
        }
        Some(bounds)
    }

    pub(crate) fn observer_clips(
        &self,
        dom: &Dom,
        target: NodeId,
        root: Option<NodeId>,
        target_rect: Option<CssRect>,
        view: ObserverViewport,
    ) -> ObserverClips {
        let tree = self.scroll_tree(dom);
        let outer = dom.svg_outermost(target).filter(|&node| node != target);
        let layout = outer.unwrap_or(target);
        let svg_root = root.filter(|&r| outer.is_some() && dom.svg_outermost(r) == outer);
        let contained = if let Some(r) = svg_root {
            let mut parent = dom.node(target).parent;
            while parent.is_some() && parent != Some(r) && parent != outer {
                parent = parent.and_then(|p| dom.node(p).parent);
            }
            parent == Some(r)
        } else {
            root.is_none_or(|root| tree.is_contained_by(layout, root))
        };
        ObserverClips {
            intersection: target_rect.filter(|_| contained).and_then(|rect| {
                if svg_root.is_some() {
                    Some(rect)
                } else {
                    tree.clip_observer_target(dom, layout, root, rect, view)
                }
            }),
            root_padding: root
                .and_then(|root| tree.observer_root_padding(dom, root, view.scroll, view.origin)),
            root_scrolls: root
                .and_then(|r| tree.scrollport(r))
                .is_some_and(|link| !link.viewport && (link.axes[0] || link.axes[1])),
            contained,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::core::CssSize;

    #[test]
    fn retained_scroll_spaces_agree_with_paint_and_hit_testing() {
        for overflow in ["auto", "hidden"] {
            for transform in [
                "translate(20px,30px) scale(2)",
                "translate(200px,30px) rotate(90deg)",
            ] {
                let mut dom = Dom::parse_document(&format!(
                    r#"<!doctype html><style>html,body{{margin:0}}
                    #sc{{position:relative;width:100px;height:80px;overflow:{overflow};
                    transform:{transform};transform-origin:0 0}}
                    #target{{position:absolute;left:70px;top:60px;width:20px;height:10px;background:red}}
                    </style><div id=sc><div id=target></div><div style='width:400px;height:500px'></div></div>"#
                ));
                let base = url::Url::parse("https://scroll.test/").unwrap();
                let viewport = super::super::Viewport::new(400., 300.);
                let images = Default::default();
                let measured = super::super::measure_retained_layout(
                    &dom,
                    &base,
                    viewport,
                    &[],
                    &Default::default(),
                    &images,
                );
                let fragments = measured.fragments.unwrap();
                let target = dom.get_by_id("target").unwrap();
                let sc = dom.get_by_id("sc").unwrap();
                let tree = fragments.scroll_tree(&dom) as *const ScrollTree;
                let passes = super::super::layout_pass_count();
                for (x, y) in [(35., 50.), (0., 0.), (10.5, 5.25)] {
                    dom.set_scroll_pos(sc, y, x, false);
                    let (delta, fixed) = fragments.scroll_placement(&dom, target);
                    assert!(!fixed);
                    let r = fragments.single_border_box(target).unwrap();
                    let x = r.left as f32 + delta.x;
                    let y = r.top as f32 + delta.y;
                    let center = CssPoint::new(x + r.width as f32 / 2., y + r.height as f32 / 2.);
                    let paint =
                        super::super::paint_retained_hit_test(&dom, &base, &images, &fragments);
                    assert!(
                        crate::render::page_element_hits_at(
                            &paint,
                            CssSize::new(400., 300.),
                            CssPoint::default(),
                            center
                        )
                        .iter()
                        .any(|hit| hit.node == target),
                        "hit {overflow} {transform} {center:?}"
                    );
                    let raster =
                        crate::render::headless::render_paint(&paint, CssSize::new(400., 300.))
                            .unwrap();
                    let at = (center.y as usize * 400 + center.x as usize) * 4;
                    assert_eq!(
                        &raster.pixels[at..at + 3],
                        &[255, 0, 0],
                        "paint {overflow} {transform} {center:?}"
                    );
                    assert_eq!(fragments.scroll_tree(&dom) as *const ScrollTree, tree);
                    assert_eq!(super::super::layout_pass_count(), passes);
                }
            }
        }
    }

    #[test]
    fn typed_overflow_preserves_single_axis_clip_and_programmatic_hidden() {
        let axes = |x: &str, y: &str| {
            Overflow::axes(|property| match property {
                "overflow-x" => Some(x.into()),
                "overflow-y" => Some(y.into()),
                _ => None,
            })
        };
        assert_eq!(axes("clip", "scroll"), [Overflow::Clip, Overflow::Scroll]);
        assert_eq!(
            axes("visible", "hidden"),
            [Overflow::Auto, Overflow::Hidden]
        );
        assert_eq!(
            axes("hidden", "visible"),
            [Overflow::Hidden, Overflow::Auto]
        );
        assert!(Overflow::Hidden.scrollable());
        assert!(!Overflow::Hidden.user_scrollable());
        assert!(!Overflow::Clip.scrollable());
    }
}
