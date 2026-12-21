//! JS geometry from fragments (layout2 architecture, P7).
//!
//! `getBoundingClientRect`, `offset*`/`client*`, and the observer machinery
//! read a `NodeId → PxRect` border-box map in CSS px. `scrollHeight` and
//! `scrollWidth` read a separate scrolling-area map, because CSSOM View gives
//! those APIs different geometry. The old engine reconstructed both
//! from *painted cells* plus a stack of heuristics (`element_tops` for empty
//! sentinels, `declared_boxes` floors, `clip_heights` caps). layout2 has REAL
//! stored geometry, so the map falls out of the fragment tree directly — the
//! design goal that "JS geometry reads the fragment tree, *more* accurate
//! than today".
//!
//! A composed-tree ancestor union supplies each scrolling area's content extent
//! and aggregates inline ancestors, empty containers, and shadow hosts, exactly
//! as the old engine's cell union did—but without replacing the border box that
//! `getBoundingClientRect()` must report.

use rustc_hash::{FxHashMap, FxHashSet};
use std::collections::HashMap;

use crate::dom::{Dom, NodeId};
use crate::layout2::{NO_NODE, PxRect};

use super::flow::{Frag, FragKind, LineFrag, TopFrag};
use crate::render::{Affine2d, CssRect};

fn border_rect(frag: &Frag, transform: Affine2d) -> PxRect {
    let rect = super::transform::bounds(transform, CssRect::new(frag.x, frag.y, frag.w, frag.h));
    PxRect {
        left: f64::from(rect.x),
        top: f64::from(rect.y),
        // Keep the same edge arithmetic as the complete measurement path.
        width: f64::from((rect.x + rect.width) - rect.x),
        height: f64::from((rect.y + rect.height) - rect.y),
        css_width: frag.css_size.map(|size| f64::from(size[0])),
        css_height: frag.css_size.map(|size| f64::from(size[1])),
    }
}

/// CSS transforms act on document-relative layout coordinates. Keep
/// the element's own transform separate for local viewport queries.
#[derive(Clone, Copy, Debug)]
struct SvgViewport {
    content: CssRect,
    parent: Affine2d,
    local: Affine2d,
}

/// The initial SVG viewport and its enclosing CSS transform. The fragment
/// tree stores one replaced box for a whole inline SVG. Index those boxes
/// on the first geometry query for a descendant, once per retained layout.
#[derive(Debug, Default)]
pub(super) struct SvgViewports(FxHashMap<NodeId, SvgViewport>);

impl SvgViewports {
    pub(super) fn new(dom: &Dom, layout: &super::LayoutFragments) -> Self {
        let mut result = Self::default();
        let is_svg = |id| {
            id != NO_NODE
                && dom.tag_name(id) == Some("svg")
                && dom.namespace_uri(id) == Some("http://www.w3.org/2000/svg")
        };
        for root in std::iter::once(&layout.root)
            .chain(&layout.fixed)
            .chain(layout.top_layer.iter().map(|top| &top.fragment))
        {
            let mut pending = vec![(std::slice::from_ref(root).iter(), Affine2d::IDENTITY)];
            while let Some((children, parent)) = pending.last_mut() {
                let Some(f) = children.next() else {
                    pending.pop();
                    continue;
                };
                if f.flow.hidden {
                    continue;
                }
                let local = super::transform::matrix(f);
                let transform = parent.then(local);
                if let FragKind::Line(line) = &f.kind {
                    for p in line.laid_pieces() {
                        if p.replaced_box.is_some() && is_svg(p.item.node) {
                            let viewport = CssRect::new(
                                f.x + p.x + p.paint_x,
                                f.y + p.y + p.paint_y,
                                p.paint_width,
                                p.paint_height,
                            );
                            result.0.entry(p.item.node).or_insert(SvgViewport {
                                content: viewport,
                                parent: transform,
                                local: Affine2d::IDENTITY,
                            });
                        }
                    }
                } else if is_svg(f.node) && matches!(f.kind, FragKind::Block) {
                    result.0.insert(
                        f.node,
                        SvgViewport {
                            content: f.content_box(),
                            parent: *parent,
                            local,
                        },
                    );
                }
                if !f.children.is_empty() {
                    pending.push((f.children.iter(), transform));
                }
            }
        }
        result
    }

    pub(super) fn retained_bytes(&self) -> usize {
        self.0.capacity() * std::mem::size_of::<(NodeId, SvgViewport)>()
    }

    /// SVG 2 #__svg__SVGGraphicsElement__getScreenCTM and CSS
    /// Transforms 1 #transformation-matrix-computation. The viewport
    /// position is transformed along with its axes. A bounding rectangle
    /// alone loses the orientation and is not a coordinate frame.
    pub(super) fn matrix(
        &self,
        layout: &super::LayoutFragments,
        dom: &Dom,
        node: NodeId,
        root: NodeId,
        screen: bool,
    ) -> Option<[f64; 6]> {
        use vello_cpu::kurbo::Affine;
        let &SvgViewport {
            content,
            parent,
            local,
        } = self.0.get(&root)?;
        let zoom = dom.effective_zoom(root);
        let outer = (
            f64::from(content.width) / zoom,
            f64::from(content.height) / zoom,
        );
        let affine = |m: Affine2d| Affine::new(m.0.map(f64::from));
        dom.svg_ctm_with_boxes(node, screen, outer, |id| {
            if id == root {
                let origin = (f64::from(content.x), f64::from(content.y));
                let local = affine(local) * Affine::translate(origin);
                let placement = if screen {
                    affine(parent) * local * Affine::scale(zoom)
                } else {
                    Affine::scale(1. / zoom)
                        * Affine::translate((-origin.0, -origin.1))
                        * local
                        * Affine::scale(zoom)
                };
                return Some((placement, outer));
            }
            let container = dom.svg_foreign_container(id)?;
            let (placement, size) = layout.embedded_svg_placement(dom, id, container, outer)?;
            let origin = dom.svg_foreign_origin(container, outer);
            Some((Affine::translate(origin) * affine(placement), size))
        })
    }

    /// CSSOM View #dom-element-getclientrects, SVG 2 #BoundingBoxes.
    /// The SVG matrix maps to the outermost viewport. Apply its origin
    /// and the CSS transforms of its ancestors before taking the bounds.
    pub(super) fn client_box(
        &self,
        layout: &super::LayoutFragments,
        dom: &Dom,
        node: NodeId,
        root: NodeId,
    ) -> Option<PxRect> {
        self.geometry(layout, dom, node, root, false)
    }

    fn geometry(
        &self,
        layout: &super::LayoutFragments,
        dom: &Dom,
        node: NodeId,
        root: NodeId,
        clipped: bool,
    ) -> Option<PxRect> {
        let viewport = self.0.get(&root)?.content;
        let mut current = node;
        while current != root {
            if matches!(
                dom.tag_name(current),
                Some(
                    "defs"
                        | "symbol"
                        | "clipPath"
                        | "mask"
                        | "marker"
                        | "pattern"
                        | "filter"
                        | "title"
                        | "desc"
                        | "metadata"
                        | "script"
                        | "style"
                )
            ) || dom.computed_value(current, "display").as_deref() == Some("none")
            {
                return None;
            }
            current = dom.node(current).parent?;
        }
        let zoom = dom.effective_zoom(root);
        let outer = (
            f64::from(viewport.width) / zoom,
            f64::from(viewport.height) / zoom,
        );
        let matrix = self.matrix(layout, dom, node, root, true)?;
        let rect = dom.svg_bbox(
            node,
            crate::dom::svg_geometry::BoundingBoxOptions {
                clipped,
                ..crate::dom::svg_geometry::BoundingBoxOptions::OBJECT
            },
            outer,
        );
        let [x, y, w, h] = rect.map(|v| v as f32);
        let m = Affine2d(matrix.map(|v| v as f32));
        let area = super::transform::bounds(m, CssRect::new(x, y, w, h));
        Some(PxRect {
            left: area.x.into(),
            top: area.y.into(),
            width: area.width.into(),
            height: area.height.into(),
            css_width: None,
            css_height: None,
        })
    }

    /// Intersection Observer #calculate-intersection-rect-algo, SVG 2
    /// #OverflowAndClipProperties. A clip-path on a graphics container
    /// restricts the visible area, never the observed object's client rect.
    pub(super) fn observer_clip(
        &self,
        layout: &super::LayoutFragments,
        dom: &Dom,
        node: NodeId,
        root: NodeId,
        until: Option<NodeId>,
        mut area: CssRect,
    ) -> Option<CssRect> {
        let mut current = dom.node(node).parent?;
        while current != root && Some(current) != until {
            if dom.attr(current, "clip-path").is_some() || dom.author_declares(current, "clip-path")
            {
                let clip = self.geometry(layout, dom, current, root, true)?;
                area = super::spatial::overlap(
                    area,
                    CssRect::new(
                        clip.left as f32,
                        clip.top as f32,
                        clip.width as f32,
                        clip.height as f32,
                    ),
                )?;
            }
            current = dom.node(current).parent?;
        }
        if Some(current) == until {
            return Some(area);
        }
        // SVG 2 #UAStyleSheet gives non-document SVG viewports an
        // overflow:hidden default. Authored overflow may expose more ink.
        let clip_axis = |axis: &str| {
            let value = if dom.author_declares(root, axis) || dom.author_declares(root, "overflow")
            {
                dom.computed_value_resolved(root, axis)
            } else {
                dom.attr(root, "overflow").map(str::to_owned)
            };
            match value.as_deref() {
                Some("visible" | "auto") => false,
                Some("hidden" | "scroll" | "clip") => true,
                _ => !dom.is_document_element(root),
            }
        };
        let (clip_x, clip_y) = (clip_axis("overflow-x"), clip_axis("overflow-y"));
        if clip_x || clip_y {
            let &SvgViewport {
                content,
                parent,
                local,
            } = self.0.get(&root)?;
            let port = super::transform::bounds(parent.then(local), content);
            area = super::spatial::overlap(
                area,
                CssRect::new(
                    if clip_x { port.x } else { area.x },
                    if clip_y { port.y } else { area.y },
                    if clip_x { port.width } else { area.width },
                    if clip_y { port.height } else { area.height },
                ),
            )?;
        }
        Some(area)
    }
}

/// Rectangle-only projection for an immutable layout result. CSSOM View
/// #dom-element-getboundingclientrect permits the single-border-box case to
/// avoid a composed-tree/scrolling-area projection, but not to substitute one
/// fragment for several. `None` marks a node needing complete measurement.
///
/// Build once on the second distinct rectangle query, not once per element:
/// N geometry reads after one layout must not perform N fragment-tree walks.
/// The owner is the completed layout, never the mutable DOM or a global epoch.
#[derive(Debug, Default)]
pub(super) struct SingleBoxIndex {
    boxes: rustc_hash::FxHashMap<NodeId, Option<PxRect>>,
    /// Most pages have few transformed boxes. Only those boxes need a second
    /// rectangle; don't double retained geometry for every ordinary element.
    untransformed: rustc_hash::FxHashMap<NodeId, PxRect>,
    /// Every node a fragment, line piece or inline box names: a superset of
    /// the nodes the complete projection attributes geometry to (`walk`).
    owners: rustc_hash::FxHashSet<NodeId>,
    #[cfg(test)]
    pub(super) visited: usize,
}

impl SingleBoxIndex {
    pub(super) fn new(root: &Frag, fixed: &[Frag], top_layer: &[TopFrag]) -> Self {
        let mut index = Self::default();
        for root in std::iter::once(root)
            .chain(fixed)
            .chain(top_layer.iter().map(|top| &top.fragment))
        {
            // Iterators bound the temporary traversal stack by depth, not by
            // sibling count. No fragment or inline shaping payload is copied.
            let mut pending = vec![(std::slice::from_ref(root).iter(), Affine2d::IDENTITY)];
            while let Some((children, parent)) = pending.last_mut() {
                let Some(frag) = children.next() else {
                    pending.pop();
                    continue;
                };
                let transform = parent.then(super::transform::matrix(frag));
                #[cfg(test)]
                {
                    index.visited += 1;
                }
                if frag.node != NO_NODE {
                    index.owners.insert(frag.node);
                }
                if let FragKind::Line(line) = &frag.kind {
                    index.note_line(line);
                }
                if frag.node != NO_NODE
                    && matches!(frag.kind, FragKind::Block | FragKind::TableCell(_))
                {
                    index
                        .boxes
                        .entry(frag.node)
                        .and_modify(|rect| *rect = None)
                        .or_insert_with(|| {
                            matches!(frag.kind, FragKind::Block)
                                .then(|| border_rect(frag, transform))
                        });
                    if !transform.is_identity() {
                        index
                            .untransformed
                            .insert(frag.node, border_rect(frag, Affine2d::IDENTITY));
                    }
                }
                if !frag.children.is_empty() {
                    pending.push((
                        frag.children.iter(),
                        if frag.paint.child_viewport {
                            Affine2d::IDENTITY
                        } else {
                            transform
                        },
                    ));
                }
            }
        }
        index
    }

    /// The nodes a line's pieces and inline boxes name, laid and painted.
    fn note_line(&mut self, line: &LineFrag) {
        let laid = line.laid.as_deref();
        let pieces = line.pieces.iter().chain(&line.atom_boxes).chain(
            laid.into_iter()
                .flat_map(|laid| laid.pieces.iter().chain(&laid.atom_boxes)),
        );
        for piece in pieces {
            self.owners.insert(piece.item.node);
            if let Some(boxes) = &piece.boxes {
                self.owners
                    .extend(boxes.chain.iter().map(|entry| entry.key.0));
            }
        }
        self.owners
            .extend(line.empty_boxes.iter().map(|empty| empty.entry.key.0));
    }

    pub(super) fn get(&self, node: NodeId) -> Option<PxRect> {
        self.boxes.get(&node).copied().flatten()
    }

    /// Whether the complete projection can give `node` a border box. It
    /// unions the geometry of each element's shadow-including inclusive
    /// descendants (`composed_union`), so an element none of whose
    /// descendants owns geometry (one in a `display: none` subtree, say) has
    /// no box (CSSOM View #dom-element-getboundingclientrect), and a read of
    /// it needs no projection.
    pub(super) fn may_have_box(&self, dom: &Dom, node: NodeId) -> bool {
        self.owners.contains(&node)
            || dom
                .composed_descendants(node)
                .iter()
                .any(|descendant| self.owners.contains(descendant))
    }

    pub(super) fn get_layout(&self, node: NodeId) -> Option<PxRect> {
        let visual = self.get(node)?;
        Some(self.untransformed.get(&node).copied().unwrap_or(visual))
    }

    pub(super) fn retained_bytes(&self) -> usize {
        // Requested-storage lower bound, matching the host inventory contract.
        self.boxes.capacity() * std::mem::size_of::<(NodeId, Option<PxRect>)>()
            + self.untransformed.capacity() * std::mem::size_of::<(NodeId, PxRect)>()
            + self.owners.capacity() * std::mem::size_of::<NodeId>()
    }
}

/// CSSOM View #dom-element-getboundingclientrect: a single generated border
/// box already is its element's bounding box. This projection needs neither
/// composed ancestor unions nor unrelated scrolling areas. Multiple boxes,
/// inline content, and table cells keep the complete measurement path.
pub(super) fn single_border_box(
    root: &Frag,
    fixed: &[Frag],
    top_layer: &[TopFrag],
    node: NodeId,
) -> Option<PxRect> {
    fn visit(
        frag: &Frag,
        node: NodeId,
        found: &mut Option<PxRect>,
        parent: Affine2d,
    ) -> Option<()> {
        let transform = parent.then(super::transform::matrix(frag));
        if frag.node == node && matches!(frag.kind, FragKind::Block | FragKind::TableCell(_)) {
            if found.is_some() || !matches!(frag.kind, FragKind::Block) {
                return None;
            }
            *found = Some(border_rect(frag, transform));
        }
        for child in &frag.children {
            visit(
                child,
                node,
                found,
                if frag.paint.child_viewport {
                    Affine2d::IDENTITY
                } else {
                    transform
                },
            )?;
        }
        Some(())
    }
    let mut found = None;
    visit(root, node, &mut found, Affine2d::IDENTITY)?;
    for frag in fixed {
        visit(frag, node, &mut found, Affine2d::IDENTITY)?;
    }
    for top in top_layer {
        visit(&top.fragment, node, &mut found, Affine2d::IDENTITY)?;
    }
    found
}

/// HTML Rendering #the-page: a child Document's viewport is its container's
/// content box. This is the `frame_viewports` entry `project` records for
/// `frame`: its last block fragment in the in-flow tree, then the fixed and
/// top layers, which take precedence. A rectangle request for a node inside
/// that Document needs only this origin, not the complete projection.
pub(super) fn frame_viewport(
    dom: &Dom,
    root: &Frag,
    fixed: &[Frag],
    top_layer: &[TopFrag],
    frame: NodeId,
) -> Option<CssRect> {
    if !dom.is_child_viewport(frame) {
        return None;
    }
    fn visit(f: &Frag, frame: NodeId, found: &mut Option<CssRect>) {
        if f.node == frame && matches!(f.kind, FragKind::Block | FragKind::TableCell(_)) {
            *found = Some(f.content_box());
        }
        for child in &f.children {
            visit(child, frame, found);
        }
    }
    let mut found = None;
    for root in std::iter::once(root)
        .chain(fixed)
        .chain(top_layer.iter().map(|top| &top.fragment))
    {
        visit(root, frame, &mut found);
    }
    found
}

/// Canonical fragment rectangle in CSS pixels. CSSOM View geometry is read
/// before any terminal adaptation or device-pixel presentation.
#[derive(Copy, Clone, Debug)]
struct Rect {
    x0: f32,
    y0: f32,
    x1: f32,
    y1: f32,
}

impl Rect {
    fn transformed(self, transform: Affine2d) -> Self {
        let r = super::transform::bounds(
            transform,
            CssRect::new(self.x0, self.y0, self.x1 - self.x0, self.y1 - self.y0),
        );
        Self {
            x0: r.x,
            y0: r.y,
            x1: r.x + r.width,
            y1: r.y + r.height,
        }
    }
    /// Grows `self` by edge widths (top, right, bottom, left); negative
    /// widths shrink it.
    fn outset(self, [top, right, bottom, left]: [f32; 4]) -> Rect {
        Rect {
            x0: self.x0 - left,
            y0: self.y0 - top,
            x1: self.x1 + right,
            y1: self.y1 + bottom,
        }
    }

    fn union(a: Rect, b: Rect) -> Rect {
        Rect {
            x0: a.x0.min(b.x0),
            y0: a.y0.min(b.y0),
            x1: a.x1.max(b.x1),
            y1: a.y1.max(b.y1),
        }
    }
}

/// HTML #determine-dimensions and #input-img-dimensions. Content sizes
/// precede transforms, border-box sizing and object-fit. In particular a
/// failed image can have an inline text box even though its CSS width is
/// auto and its CSSOM View clientWidth is zero.
#[derive(Debug, Default)]
pub(super) struct ImageSizes {
    boxes: FxHashMap<NodeId, [f32; 2]>,
    text: FxHashMap<NodeId, Rect>,
}
impl ImageSizes {
    pub(super) fn retained_bytes(&self) -> usize {
        self.boxes.capacity() * std::mem::size_of::<(NodeId, [f32; 2])>()
            + self.text.capacity() * std::mem::size_of::<(NodeId, Rect)>()
    }

    pub(super) fn get(&self, node: NodeId) -> Option<[f32; 2]> {
        self.boxes.get(&node).copied().or_else(|| {
            let r = self.text.get(&node)?;
            Some([(r.x1 - r.x0).max(0.), (r.y1 - r.y0).max(0.)])
        })
    }

    pub(super) fn record(&mut self, dom: &Dom, f: &Frag) {
        let image = |node| node != NO_NODE && matches!(dom.tag_name(node), Some("img" | "input"));
        if let Some(size) = f.content_size
            && image(f.node)
        {
            self.boxes.insert(f.node, size);
        }
        let FragKind::Line(line) = &f.kind else {
            return;
        };
        let mut alt = false;
        for piece in line.laid_pieces() {
            if let Some(replaced) = piece.replaced_box {
                if image(piece.item.node) {
                    self.boxes
                        .insert(piece.item.node, replaced.content_size(piece, line.sideways));
                }
            } else if piece.item.kind == super::ItemKind::Image && !piece.item.text.is_empty() {
                alt = true;
            }
        }
        if !alt {
            return;
        }
        // CSS 2 #inline-width and #inline-non-replaced. Union content
        // fragments, trimming only the two actual decoration edges.
        for run in
            super::inline::line_box_fragments(line.laid_pieces().iter(), &line.empty_boxes, |e| {
                e.key.1.is_none() && image(e.key.0)
            })
        {
            let rect = inline_fragment_rect(f, line, &run, false);
            add(&mut self.text, run.entry.key.0, rect);
        }
    }
}

/// A line piece's box in physical coordinates.
fn piece_rect(f: &Frag, line: &LineFrag, p: &super::inline::Piece) -> Rect {
    if line.sideways {
        Rect {
            x0: f.x + f.w - p.y - p.box_height,
            y0: f.y + p.x,
            x1: f.x + f.w - p.y,
            y1: f.y + p.x + p.box_width,
        }
    } else {
        Rect {
            x0: f.x + p.x,
            y0: f.y + p.y,
            x1: f.x + p.x + p.box_width,
            y1: f.y + p.y + p.box_height,
        }
    }
}

pub(super) fn replaced_padding_box(
    fragment: &Frag,
    line: &LineFrag,
    piece: &super::inline::Piece,
) -> Option<CssRect> {
    let replaced = piece.replaced_box?;
    let padding = piece_rect(fragment, line, piece).outset(replaced.outsets().1);
    Some(CssRect::new(
        padding.x0,
        padding.y0,
        (padding.x1 - padding.x0).max(0.),
        (padding.y1 - padding.y0).max(0.),
    ))
}

/// Fold a rectangle into a `NodeId → Rect` map (union on collision — an
/// element that generates several fragments reports their bounding box).
fn add(map: &mut FxHashMap<NodeId, Rect>, node: NodeId, r: Rect) {
    map.entry(node)
        .and_modify(|c| *c = Rect::union(*c, r))
        .or_insert(r);
}

/// One box's own boxes: `own` = every directly-attributed box (block/replaced
/// border boxes + inline pieces, the union base); `block` = only the border
/// box a BLOCK-level fragment generates (the spec `getBoundingClientRect` for
/// a non-scroll block, used to re-cap the composed union); `inline` = the
/// bounding box of a non-replaced inline box's line fragments. `nodes`
/// collects every element id touched (fixed-subtree membership).
#[derive(Default)]
struct Own {
    own: FxHashMap<NodeId, Rect>,
    block: FxHashMap<NodeId, Rect>,
    inline: FxHashMap<NodeId, Rect>,
    css_size: FxHashMap<NodeId, [f32; 2]>,
    nodes: FxHashSet<NodeId>,
    frame_viewports: HashMap<NodeId, crate::render::CssRect>,
}

/// Walk a fragment tree, attributing border boxes and inline piece boxes.
fn walk(dom: &Dom, f: &Frag, o: &mut Own, parent: Affine2d, visual: bool) {
    let transform = if visual {
        parent.then(super::transform::matrix(f))
    } else {
        Affine2d::IDENTITY
    };
    if f.node != NO_NODE {
        o.nodes.insert(f.node);
        if matches!(f.kind, FragKind::Block | FragKind::TableCell(_)) {
            let r = Rect {
                x0: f.x,
                y0: f.y,
                x1: f.x + f.w,
                y1: f.y + f.h,
            };
            add(&mut o.block, f.node, r.transformed(transform));
            add(&mut o.own, f.node, r.transformed(transform));
            if let Some(size) = f.css_size {
                o.css_size.insert(f.node, size);
            }
            if dom.is_child_viewport(f.node) {
                // HTML Rendering #the-page: each child Document fits the
                // embedding element's content box, not its border/padding box.
                o.frame_viewports.insert(f.node, f.content_box());
            }
        }
    }
    if let FragKind::Line(line) = &f.kind {
        for p in line.laid_pieces() {
            if p.item.node == NO_NODE {
                continue;
            }
            // A replaced element's piece is its content box: CSSOM View
            // reports its border box (#dom-element-getboundingclientrect).
            let r = piece_rect(f, line, p);
            let r = p.replaced_box.map_or(r, |replaced| {
                // CSSOM #resolved-values: width and height apply to
                // replaced inlines. Keep the untransformed used sizes
                // separate from the visual border-box rectangle.
                o.css_size
                    .insert(p.item.node, replaced.css_size(p, line.sideways));
                r.outset(replaced.outsets().0)
            });
            o.nodes.insert(p.item.node);
            add(&mut o.own, p.item.node, r.transformed(transform));
        }
        for (node, r) in inline_box_fragments(f, line) {
            let r = r.transformed(transform);
            o.nodes.insert(node);
            add(&mut o.inline, node, r);
            add(&mut o.own, node, r);
        }
    }
    for c in &f.children {
        // Each nested Document has its own viewport. It does not inherit the
        // embedding element's transforms in its CSSOM coordinate space.
        let parent = if f.paint.child_viewport {
            Affine2d::IDENTITY
        } else {
            transform
        };
        walk(dom, c, o, parent, visual);
    }
}

/// CSSOM View #dom-element-getclientrects: each line fragment of an element's
/// non-replaced inline box is its border area. That is the box's content area
/// (CSS 2 #inline-non-replaced: from its own font's ascent to its descent,
/// never the line height nor a descendant's font or atomic inline) with its
/// vertical padding and border, spanning the box's pieces on the line plus
/// its start and end edges where the box begins and ends (CSS Backgrounds 3
/// #box-decoration-break `slice`). Decorated boxes paint the same geometry.
fn inline_box_fragments(f: &Frag, line: &LineFrag) -> Vec<(NodeId, Rect)> {
    // CSS 2 §10.8: an empty inline box has a fragment too. A relatively
    // positioned box is measured at its offset (CSS 2 §9.4.3).
    super::inline::line_box_fragments(
        line.laid_pieces().iter().chain(line.laid_atom_boxes()),
        &line.empty_boxes,
        |entry| entry.key.1.is_none(),
    )
    .into_iter()
    .map(|run| {
        let rect = inline_fragment_rect(f, line, &run, true);
        (run.entry.key.0, rect)
    })
    .collect()
}

/// CSS 2 #inline-non-replaced. CSSOM View reads the decorated fragment,
/// HTML dimension getters read its content in the same coordinate system.
pub(super) fn inline_hit_rect(
    f: &Frag,
    line: &LineFrag,
    run: &super::inline::BoxFragment,
) -> CssRect {
    let r = inline_fragment_rect(f, line, run, true);
    CssRect::new(r.x0, r.y0, (r.x1 - r.x0).max(0.), (r.y1 - r.y0).max(0.))
}

fn inline_fragment_rect(
    f: &Frag,
    line: &LineFrag,
    run: &super::inline::BoxFragment,
    border_box: bool,
) -> Rect {
    let (top, bottom) = run.entry.content_area(
        0.,
        if line.sideways { f.w } else { line.height },
        line.baseline,
    );
    let [above, below] = if border_box {
        run.entry.vertical_edges
    } else {
        [0., 0.]
    };
    let first = !border_box && run.left_edge;
    let last = !border_box && run.right_edge;
    let x0 = run.x0 + if first { run.entry.edges[1] } else { 0. };
    let x1 = (run.x1 - if last { run.entry.edges[2] } else { 0. }).max(x0);
    if line.sideways {
        Rect {
            x0: f.x + f.w - bottom - below,
            x1: f.x + f.w - top + above,
            y0: f.y + x0,
            y1: f.y + x1,
        }
    } else {
        Rect {
            x0: f.x + x0,
            y0: f.y + top - above,
            x1: f.x + x1,
            y1: f.y + bottom + below,
        }
    }
}

#[derive(Debug, Default)]
pub(super) struct ClientRects {
    pub multiple: FxHashMap<NodeId, Vec<CssRect>>,
    pub anchors: FxHashMap<NodeId, crate::core::CssPoint>,
}

/// CSSOM View #dom-element-getclientrects. Project fragment border areas in
/// content order only on demand. The common single-rectangle case already
/// has a box in the geometry snapshot, so retain only fragmented elements.
pub(super) fn client_rects(root: &Frag, fixed: &[Frag], top: &[TopFrag]) -> ClientRects {
    let mut anchors = FxHashMap::default();
    let mut first = FxHashMap::default();
    let mut multiple = FxHashMap::<NodeId, Vec<CssRect>>::default();
    let mut record = |id: NodeId, rect: CssRect| {
        if id == NO_NODE {
            return;
        }
        if let Some(&initial) = first.get(&id) {
            multiple
                .entry(id)
                .or_insert_with(|| vec![initial])
                .push(rect);
        } else {
            first.insert(id, rect);
        }
    };
    for subtree in std::iter::once(root)
        .chain(fixed)
        .chain(top.iter().map(|layer| &layer.fragment))
    {
        let mut pending = vec![(std::slice::from_ref(subtree).iter(), Affine2d::IDENTITY)];
        while let Some((children, parent)) = pending.last_mut() {
            let Some(f) = children.next() else {
                pending.pop();
                continue;
            };
            let transform = parent.then(super::transform::matrix(f));
            if let Some(points) = &f.paint.phantom_anchors {
                for &(node, [x, y]) in points.iter() {
                    let p = transform.map_point(crate::core::CssPoint::new(f.x + x, f.y + y));
                    anchors.entry(node).or_insert(p);
                }
            }
            if let FragKind::Line(line) = &f.kind {
                for (node, rect) in inline_box_fragments(f, line) {
                    let r = rect.transformed(transform);
                    record(node, CssRect::new(r.x0, r.y0, r.x1 - r.x0, r.y1 - r.y0));
                }
            } else if f.node != NO_NODE
                && matches!(f.kind, FragKind::Block | FragKind::TableCell(_))
            {
                record(
                    f.node,
                    super::transform::bounds(transform, CssRect::new(f.x, f.y, f.w, f.h)),
                );
            }
            if !f.children.is_empty() {
                pending.push((
                    f.children.iter(),
                    if f.paint.child_viewport {
                        Affine2d::IDENTITY
                    } else {
                        transform
                    },
                ));
            }
        }
    }
    ClientRects { multiple, anchors }
}

/// CSS 2 #anonymous-block-level: an in-flow block-level box inside an inline
/// box splits it, and CSSOM View engines report the inline's geometry around
/// that block too. Union each such block into its inline ancestors (up to the
/// enclosing block container), never an atomic inline, float or positioned
/// box, whose geometry stays outside the inline box.
fn blocks_in_inlines(dom: &Dom, own: &Own) -> FxHashMap<NodeId, Rect> {
    let mut out = FxHashMap::default();
    for (&node, &rect) in &own.block {
        let Some(parent) = dom
            .parent_composed(node)
            .filter(|p| own.inline.contains_key(p))
        else {
            continue;
        };
        let in_flow_block = !dom
            .effective_display(node)
            // Ruby annotations have independent line boxes. Their
            // geometry contributes to overflow, never to the base's rect.
            .is_some_and(|display| display.starts_with("inline") || display.starts_with("ruby"))
            && !dom
                .computed_value(node, "position")
                .is_some_and(|position| matches!(position.trim(), "absolute" | "fixed"))
            && dom
                .computed_value(node, "float")
                .is_none_or(|float| float.trim() == "none");
        if !in_flow_block {
            continue;
        }
        let mut current = Some(parent);
        while let Some(inline) = current.filter(|p| own.inline.contains_key(p)) {
            add(&mut out, inline, rect);
            current = dom.parent_composed(inline);
        }
    }
    out
}

/// Bottom-up composed-tree union of `base`, restricted to nodes passing `keep`.
/// Each node's result is its own box unioned with its composed children's
/// results (visiting `composed_descendants` in reverse reaches every child
/// before its parent). This gives a scroll container / the root element their
/// CONTENT extent and aggregates inline ancestors, empty containers, and shadow
/// hosts. Filtering by `keep` keeps the pinned fixed layer from inflating the
/// scrollable document (fixed boxes do not contribute to scroll overflow).
fn composed_union(
    dom: &Dom,
    base: &FxHashMap<NodeId, Rect>,
    keep: impl Fn(NodeId) -> bool,
) -> FxHashMap<NodeId, Rect> {
    let mut content: FxHashMap<NodeId, Rect> = base
        .iter()
        .filter(|&(&k, _)| keep(k))
        .map(|(&k, &v)| (k, v))
        .collect();
    for &id in dom.composed_document_order().iter().rev() {
        if !keep(id) {
            continue;
        }
        let mut acc = content.get(&id).copied();
        // `composed_children` order (light, then shadow) without a list.
        let shadow = dom
            .shadow_root(id)
            .into_iter()
            .flat_map(|root| dom.child_iter(root));
        for child in dom.child_iter(id).chain(shadow) {
            if !keep(child) {
                continue;
            }
            if let Some(&cr) = content.get(&child) {
                acc = Some(acc.map_or(cr, |a| Rect::union(a, cr)));
            }
        }
        if let Some(acc) = acc {
            content.insert(id, acc);
        }
    }
    content
}

/// Select each node's border box and, independently, any scrolling-area extent.
/// CSSOM View §6 requires `getBoundingClientRect()` to keep the element's own
/// box while `scrollWidth`/`scrollHeight` return the size of its scrolling area.
fn select_into(
    dom: &Dom,
    content: &FxHashMap<NodeId, Rect>,
    own: &Own,
    out: &mut HashMap<NodeId, PxRect>,
    mut scroll: Option<&mut HashMap<NodeId, PxRect>>,
) {
    let block = &own.block;
    let css_size = &own.css_size;
    let split = blocks_in_inlines(dom, own);
    for (&node, &cbox) in content {
        // CSS Display 3 #box-tree and CSSOM View #dom-element-getclientrects:
        // a composed descendant extent does not establish an associated box.
        // Keep that extent in `content` so a box-generating ancestor includes
        // the children, but never expose it as the box of display:contents.
        // Actual block fragments need no style lookup; only the composed
        // inline fallback needs this box-generation check.
        if !block.contains_key(&node) && !dom.generates_principal_box(node) {
            continue;
        }
        // A non-replaced inline box reports its own line fragments (with any
        // block it was split around); other non-block elements (shadow hosts
        // without their own generated block, display:contents) use the union
        // of their generated pieces.
        let inline = own.inline.get(&node).map(|&rect| {
            split
                .get(&node)
                .map_or(rect, |&blocks| Rect::union(rect, blocks))
        });
        let c = block.get(&node).copied().or(inline).unwrap_or(cbox);
        out.insert(
            node,
            PxRect {
                left: c.x0 as f64,
                top: c.y0 as f64,
                width: (c.x1 - c.x0) as f64,
                height: (c.y1 - c.y0) as f64,
                css_width: css_size.get(&node).map(|size| f64::from(size[0])),
                css_height: css_size.get(&node).map(|size| f64::from(size[1])),
            },
        );
        if let Some(scroll) = scroll.as_deref_mut()
            && (dom.is_scroll_container(node)
                || dom.is_hscroll_container(node)
                || matches!(dom.tag_name(node), Some("html" | "body")))
        {
            scroll.insert(
                node,
                PxRect {
                    left: cbox.x0 as f64,
                    top: cbox.y0 as f64,
                    width: (cbox.x1 - cbox.x0) as f64,
                    height: (cbox.y1 - cbox.y0) as f64,
                    css_width: None,
                    css_height: None,
                },
            );
        }
    }
}

/// Build the `NodeId → PxRect` geometry map from the laid fragment tree (the
/// in-flow root + the pinned fixed layer), directly in CSS pixels.
#[allow(clippy::type_complexity)]
pub(super) fn boxes(
    dom: &Dom,
    root: &Frag,
    fixed: &[Frag],
    top_layer: &[TopFrag],
) -> (
    HashMap<NodeId, PxRect>,
    HashMap<NodeId, PxRect>,
    HashMap<NodeId, crate::render::CssRect>,
) {
    project(dom, root, fixed, top_layer, true, true, true)
}

/// [`boxes`] without the scrolling areas: the border boxes and child
/// Document viewports a rendering update needs. Only CSSOM View's
/// `scrollWidth`/`scrollHeight` and scroll clamping read scrolling areas.
#[allow(clippy::type_complexity)]
pub(super) fn border_boxes(
    dom: &Dom,
    root: &Frag,
    fixed: &[Frag],
    top_layer: &[TopFrag],
) -> (
    HashMap<NodeId, PxRect>,
    HashMap<NodeId, crate::render::CssRect>,
) {
    let (boxes, _, frame_viewports) = project(dom, root, fixed, top_layer, true, true, false);
    (boxes, frame_viewports)
}

/// [`boxes`] for graphical layout, which keeps only the border boxes. Its
/// scrolling areas skip textarea values: paint lays only the lines of a value
/// that reach the scrollport, and only CSSOM View pays to lay the rest.
pub(super) fn painted_boxes(
    dom: &Dom,
    root: &Frag,
    fixed: &[Frag],
    top_layer: &[TopFrag],
) -> HashMap<NodeId, PxRect> {
    project(dom, root, fixed, top_layer, true, false, true).0
}

pub(super) fn layout_boxes(
    dom: &Dom,
    root: &Frag,
    fixed: &[Frag],
    top_layer: &[TopFrag],
) -> HashMap<NodeId, PxRect> {
    project(dom, root, fixed, top_layer, false, false, true).0
}

/// Each element's first box fragment's `UsedBasis` (CSSOM #resolved-values).
/// Elements without a box fragment (display:none or contents, inline boxes)
/// have no entry, and keep their computed values.
pub(super) fn used_bases(
    root: &Frag,
    fixed: &[Frag],
    top_layer: &[TopFrag],
) -> rustc_hash::FxHashMap<NodeId, crate::layout2::UsedBasis> {
    let mut result = rustc_hash::FxHashMap::default();
    for root in std::iter::once(root)
        .chain(fixed)
        .chain(top_layer.iter().map(|top| &top.fragment))
    {
        let mut pending = vec![std::slice::from_ref(root).iter()];
        while let Some(children) = pending.last_mut() {
            let Some(frag) = children.next() else {
                pending.pop();
                continue;
            };
            if frag.node != NO_NODE && matches!(frag.kind, FragKind::Block | FragKind::TableCell(_))
            {
                result.entry(frag.node).or_insert(frag.flow.used);
            }
            if !frag.children.is_empty() {
                pending.push(frag.children.iter());
            }
        }
    }
    result
}

/// CSSOM View client* consumes unscaled padding/border edges, not a visual
/// bounding rectangle or frontend-reported, quantized scroll-region size.
/// Non-replaced inline boxes deliberately have no entry.
pub(super) fn client_metrics(
    root: &Frag,
    fixed: &[Frag],
    top_layer: &[TopFrag],
) -> rustc_hash::FxHashMap<NodeId, [f32; 4]> {
    let mut result = rustc_hash::FxHashMap::default();
    for root in std::iter::once(root)
        .chain(fixed)
        .chain(top_layer.iter().map(|top| &top.fragment))
    {
        let mut pending = vec![std::slice::from_ref(root).iter()];
        while let Some(children) = pending.last_mut() {
            let Some(frag) = children.next() else {
                pending.pop();
                continue;
            };
            if frag.node != NO_NODE && matches!(frag.kind, FragKind::Block | FragKind::TableCell(_))
            {
                let [top, right, bottom, left] = frag.border;
                result.entry(frag.node).or_insert([
                    left,
                    top,
                    (frag.w - left - right).max(0.),
                    (frag.h - top - bottom).max(0.),
                ]);
            }
            // CSSOM View #dom-element-clientwidth returns zero only for an
            // inline box, which CSS Display 3 defines as non-replaced. An
            // atomic inline replaced element or control reports its padding
            // box and border widths like a block.
            if let FragKind::Line(line) = &frag.kind {
                for piece in line.laid_pieces() {
                    let Some(replaced) = piece.replaced_box else {
                        continue;
                    };
                    if piece.item.node == NO_NODE {
                        continue;
                    }
                    let padding = piece_rect(frag, line, piece).outset(replaced.outsets().1);
                    let [top, _, _, left] = replaced.border();
                    result.entry(piece.item.node).or_insert([
                        left,
                        top,
                        (padding.x1 - padding.x0).max(0.),
                        (padding.y1 - padding.y0).max(0.),
                    ]);
                }
            }
            if !frag.children.is_empty() {
                pending.push(frag.children.iter());
            }
        }
    }
    result
}

#[allow(clippy::type_complexity)]
fn project(
    dom: &Dom,
    root: &Frag,
    fixed: &[Frag],
    top_layer: &[TopFrag],
    visual: bool,
    text_controls: bool,
    scrolling_areas: bool,
) -> (
    HashMap<NodeId, PxRect>,
    HashMap<NodeId, PxRect>,
    HashMap<NodeId, crate::render::CssRect>,
) {
    // In-flow tree: its own boxes never include the fixed layer.
    let mut flow = Own::default();
    walk(dom, root, &mut flow, Affine2d::IDENTITY, visual);

    // The pinned fixed layer: measured separately so a fixed header never
    // inflates the document's scrollable height (a fixed box is viewport-
    // relative, contributing no scroll overflow — CSS Overflow L3).
    let mut fx = Own::default();
    for f in fixed {
        walk(dom, f, &mut fx, Affine2d::IDENTITY, visual);
    }
    // Top-layer boxes do not inflate the document scroll area, but CSSOM View
    // still reports their actual ICB-relative border boxes.
    for top in top_layer {
        walk(dom, &top.fragment, &mut fx, Affine2d::IDENTITY, visual);
    }

    let mut out: HashMap<NodeId, PxRect> = HashMap::new();
    let mut scroll: HashMap<NodeId, PxRect> = HashMap::new();
    let flow_content = composed_union(dom, &flow.own, |_| true);
    let wanted = visual && scrolling_areas;
    select_into(
        dom,
        &flow_content,
        &flow,
        &mut out,
        wanted.then_some(&mut scroll),
    );
    if !fx.own.is_empty() {
        let fixed_nodes = std::mem::take(&mut fx.nodes);
        let fx_content = composed_union(dom, &fx.own, |id| fixed_nodes.contains(&id));
        select_into(
            dom,
            &fx_content,
            &fx,
            &mut out,
            wanted.then_some(&mut scroll),
        );
    }
    // Scroll overflow follows containing blocks and local overflow clipping;
    // the composed union above remains solely the inline border-box fallback.
    if !visual {
        return (out, HashMap::new(), flow.frame_viewports);
    }
    if !scrolling_areas {
        flow.frame_viewports.extend(fx.frame_viewports);
        return (out, HashMap::new(), flow.frame_viewports);
    }
    let mut areas = if text_controls {
        super::overflow::ScrollAreas::cssom(dom, root)
    } else {
        super::overflow::ScrollAreas::new(dom, root)
    };
    for f in fixed {
        areas.extend(dom, f);
    }
    for top in top_layer {
        areas.extend(dom, &top.fragment);
    }
    for (node, rect) in areas.nodes {
        scroll.insert(node, rect);
    }
    flow.frame_viewports.extend(fx.frame_viewports);
    (out, scroll, flow.frame_viewports)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn fragment(node: NodeId, kind: FragKind, children: Vec<Frag>) -> Frag {
        Frag {
            flow: Default::default(),
            node,
            x: 13.375,
            y: -2.25,
            w: 0.125,
            h: 0.0,
            border: [0.0; 4],
            css_size: Some([0.125, 0.0]),
            content_size: Some([0.125, 0.0]),
            content_offset: [0.0; 2],
            paint: Default::default(),
            clip: None,
            kind,
            children,
        }
    }

    #[test]
    fn single_box_index_preserves_fragment_eligibility_and_edge_arithmetic() {
        let root = fragment(
            NO_NODE,
            FragKind::Block,
            vec![
                fragment(
                    1,
                    FragKind::Block,
                    vec![fragment(2, FragKind::Block, vec![])],
                ),
                fragment(3, FragKind::Block, vec![]),
                fragment(3, FragKind::Block, vec![]),
                fragment(4, FragKind::TableCell(Box::new([])), vec![]),
                fragment(5, FragKind::Block, vec![]),
                fragment(6, FragKind::Fixed(0), vec![]),
                fragment(7, FragKind::Block, vec![]),
                fragment(8, FragKind::Block, vec![]),
                fragment(8, FragKind::TableCell(Box::new([])), vec![]),
            ],
        );
        let fixed = vec![
            fragment(5, FragKind::Block, vec![]),
            fragment(6, FragKind::Block, vec![]),
        ];
        let top_layer = vec![
            TopFrag {
                fragment: fragment(7, FragKind::Block, vec![]),
                fixed: true,
                order: 0,
            },
            TopFrag {
                fragment: fragment(9, FragKind::Block, vec![]),
                fixed: false,
                order: 1,
            },
        ];
        let index = SingleBoxIndex::new(&root, &fixed, &top_layer);
        for node in 0..=12 {
            assert_eq!(
                index.get(node),
                single_border_box(&root, &fixed, &top_layer, node),
                "node {node}"
            );
        }
        assert_eq!(index.visited, 15);
        assert!(
            index.get(NO_NODE).is_none(),
            "anonymous/generated boxes are not DOM elements"
        );
        for node in [3, 4, 5, 7, 8] {
            assert!(index.get(node).is_none(), "ambiguous/table node {node}");
        }
        let rect = index.get(2).unwrap();
        assert_eq!(rect.width, 0.125);
        assert_eq!(rect.height, 0.0, "zero-area generated boxes must survive");
        assert_eq!(rect.top, -2.25);
        assert_eq!(rect.css_width, Some(0.125));
        assert_eq!(
            index.get(6),
            Some(rect),
            "fixed markers must not duplicate the fixed fragment"
        );
        assert_eq!(index.get(9), Some(rect));
    }
}
