//! CSS Overflow 3 #scrollable-overflow-calculation and #overflow-propagation.
//! Keep CSSOM scrolling areas and the desktop's scroll ranges on the same
//! fragment calculation; clipped child content belongs to its own scrollport.
use super::flow::{Frag, FragKind};
use super::inline::Piece;
use super::{Dom, ItemKind, NO_NODE, NodeId, PxRect};
use crate::render::CssRect;
use std::collections::HashMap;

/// CSS Overflow 3 #overflow-clip-margin. The clipping edge changes the
/// visible area of descendants, never the layout size or scroll range.
/// The same rectangle is used for flow, painting and pointer clipping.
pub(super) fn clip_edge(dom: &Dom, f: &Frag, axes: [Overflow; 2]) -> CssRect {
    let padding = f.scroll_padding_box();
    let Some(value) = dom.computed_value_resolved(f.node, "overflow-clip-margin") else {
        return padding;
    };
    let (origin, length) = crate::dom::clip_margin_parts(&value);
    let px = length
        .strip_suffix("px")
        .and_then(|n| n.parse::<f32>().ok())
        .filter(|n| n.is_finite())
        .unwrap_or(0.);
    let scrolling = axes.iter().any(|axis| axis.scrollable());
    let bounds = match origin {
        "border-box" if scrolling => return padding,
        "border-box" if f.paint.legend_gap.is_some() => padding,
        "border-box" => CssRect::new(f.x, f.y, f.w, f.h),
        "content-box" => f.content_box(),
        _ => padding,
    };
    expanded_edge(bounds, px, scrolling.then_some(padding))
}

fn expanded_edge(rect: CssRect, offset: f32, limit: Option<CssRect>) -> CssRect {
    let mut left = rect.x - offset;
    let mut top = rect.y - offset;
    let mut right = rect.x + rect.width + offset;
    let mut bottom = rect.y + rect.height + offset;
    if let Some(limit) = limit {
        left = left.max(limit.x);
        top = top.max(limit.y);
        right = right.min(limit.x + limit.width);
        bottom = bottom.min(limit.y + limit.height);
    }
    CssRect::new(left, top, (right - left).max(0.), (bottom - top).max(0.))
}

/// Computed overflow eligibility, independent of whether a frontend offers a
/// scrollbar. In particular, hidden is programmatically scrollable; clip is
/// not. CSS Overflow 3 #overflow-control (CSSWG snapshot 81c27f686901).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(crate) enum Overflow {
    #[default]
    Visible,
    Clip,
    Hidden,
    Auto,
    Scroll,
}

impl Overflow {
    pub fn scrollable(self) -> bool {
        matches!(self, Self::Hidden | Self::Auto | Self::Scroll)
    }

    pub fn user_scrollable(self) -> bool {
        matches!(self, Self::Auto | Self::Scroll)
    }

    pub fn parse(value: &str) -> Self {
        match value.trim() {
            "clip" => Self::Clip,
            "hidden" => Self::Hidden,
            "auto" | "overlay" => Self::Auto,
            "scroll" => Self::Scroll,
            _ => Self::Visible,
        }
    }

    pub fn axes(cv: impl Fn(&str) -> Option<String>) -> [Self; 2] {
        Self::axes_from(cv("overflow"), cv("overflow-x"), cv("overflow-y"))
    }

    /// `axes` for a reader whose `overflow` value is the CSSOM serialization
    /// of its two longhands, as `computed_value_resolved` produces it: each
    /// longhand is read once instead of again through the shorthand.
    pub fn axes_from_longhands(x: Option<String>, y: Option<String>) -> [Self; 2] {
        let shorthand = (x.is_some() || y.is_some()).then(|| {
            let (x, y) = (
                x.as_deref().unwrap_or("visible"),
                y.as_deref().unwrap_or("visible"),
            );
            if x == y {
                x.to_string()
            } else {
                format!("{x} {y}")
            }
        });
        Self::axes_from(shorthand, x, y)
    }

    fn axes_from(
        shorthand: Option<String>,
        longhand_x: Option<String>,
        longhand_y: Option<String>,
    ) -> [Self; 2] {
        let shorthand = shorthand.unwrap_or_default();
        let mut tokens = shorthand.split_whitespace();
        let x = tokens.next().unwrap_or("visible");
        let y = tokens.next().unwrap_or(x);
        let mut axes = [
            Self::parse(longhand_x.as_deref().unwrap_or(x)),
            Self::parse(longhand_y.as_deref().unwrap_or(y)),
        ];
        let scrollable = axes.map(Self::scrollable);
        for axis in 0..2 {
            // The consulted draft supports single-axis scroll containers:
            // visible becomes auto, whereas clip remains non-scrollable.
            if scrollable[1 - axis] && axes[axis] == Self::Visible {
                axes[axis] = Self::Auto;
            }
        }
        axes
    }
}

/// The element's resolved overflow axes (`Dom::overflow_axes`); `visible`
/// for the anonymous boxes no element owns.
pub(super) fn overflow_axes(dom: &Dom, node: NodeId) -> [Overflow; 2] {
    if node == NO_NODE {
        return [Overflow::Visible; 2];
    }
    dom.overflow_axes(node)
}

/// HTML Rendering #the-input-element-as-a-text-entry-widget. The
/// one-line editor has its own inline-axis scrollport, even though the
/// CSS outer box clips its contents. The block axis never scrolls.
pub(super) fn input_axis(dom: &Dom, node: NodeId) -> Option<usize> {
    if node == NO_NODE
        || dom.tag_name(node) != Some("input")
        || !matches!(
            dom.input_type(node).as_str(),
            "text" | "search" | "tel" | "url" | "email" | "password"
        )
    {
        return None;
    }
    let vertical = dom
        .computed_value_resolved(node, "writing-mode")
        .is_some_and(|mode| mode.starts_with("vertical-") || mode.starts_with("sideways-"));
    Some(usize::from(vertical))
}

pub(super) fn input_overflow(axis: usize) -> [Overflow; 2] {
    let mut axes = [Overflow::Clip; 2];
    axes[axis] = Overflow::Hidden;
    axes
}

/// HTML Rendering #the-textarea-element-2: the multiline widget scrolls its
/// value even when the surrounding CSS box uses the default visible overflow.
pub(super) fn textarea_overflow(dom: &Dom, node: NodeId) -> [Overflow; 2] {
    dom.overflow_axes(node).map(|overflow| match overflow {
        Overflow::Visible => Overflow::Auto,
        other => other,
    })
}

pub(super) fn viewport_overflow_source(dom: &Dom) -> Option<NodeId> {
    viewport_overflow_source_for(dom, dom.document_element()?)
}

pub(super) fn viewport_overflow_source_for(dom: &Dom, root: NodeId) -> Option<NodeId> {
    if !dom.is_valid(root) {
        return None;
    }
    if dom.computed_value_resolved(root, "display").as_deref() == Some("none") {
        return None;
    }
    let contained = |node| {
        let c = dom.used_containment(node);
        c.size != 0 || c.paint || c.layout || c.style
    };
    if dom.tag_name(root) == Some("html")
        && !contained(root)
        && overflow_axes(dom, root) == [Overflow::Visible; 2]
        && let Some(body) = dom
            .children(root)
            .into_iter()
            .find(|&node| dom.tag_name(node) == Some("body"))
        && !contained(body)
        && dom.computed_value_resolved(body, "display").as_deref() != Some("none")
    {
        return Some(body);
    }
    Some(root)
}

/// CSS Overflow 3 #overflow-propagation, including the HTML body fallback.
pub(crate) fn viewport_overflow_disabled(dom: &Dom) -> [bool; 2] {
    viewport_overflow_source(dom).map_or([false; 2], |node| {
        overflow_axes(dom, node).map(|v| matches!(v, Overflow::Hidden | Overflow::Clip))
    })
}

/// CSSOM View #scrolling-area and CSS Overflow 3 #scrolling: the origin is
/// block-start/inline-start, or main-start/cross-start for a flex container.
pub(crate) fn scroll_reverse(dom: &Dom, node: NodeId) -> [bool; 2] {
    dom.typed_memo(
        node,
        |typed| typed.scroll_reverse,
        |typed, reverse| typed.scroll_reverse = Some(reverse),
        || scroll_reverse_uncached(dom, node),
    )
}

fn scroll_reverse_uncached(dom: &Dom, node: NodeId) -> [bool; 2] {
    reverse_axes(dom.effective_display(node).as_deref(), |prop| {
        dom.computed_value_resolved(node, prop)
    })
}

fn picker_reverse(dom: &Dom, node: NodeId) -> [bool; 2] {
    let read = |name: &str| dom.pseudo_layout_value(node, crate::dom::PseudoEl::SelectPicker, name);
    reverse_axes(read("display").as_deref(), read)
}

fn reverse_axes(display: Option<&str>, read: impl Fn(&str) -> Option<String>) -> [bool; 2] {
    let axes = super::flex::WritingAxes::new(&read);
    let mut reverse = axes.reverse;
    if matches!(display, Some("flex" | "inline-flex")) {
        let direction = read("flex-direction").unwrap_or_default();
        let main = usize::from(axes.vertical ^ direction.starts_with("column"));
        if direction.ends_with("-reverse") {
            reverse[main] = !reverse[main];
        }
        if read("flex-wrap").as_deref() == Some("wrap-reverse") {
            reverse[1 - main] = !reverse[1 - main];
        }
    }
    reverse
}

/// CSSOM View #scroll-an-element clamps each physical axis between its
/// origin and the corresponding far scrollable edge.
pub(crate) fn clamp_scroll_axis(value: f64, range: f64, reverse: bool) -> f64 {
    let value = if value.is_finite() { value } else { 0. };
    let range = range.max(0.);
    if reverse {
        value.clamp(-range, 0.)
    } else {
        value.clamp(0., range)
    }
}

/// One independent anonymous select popup. Never merge its extent
/// into the select button's public CSSOM scrollWidth/scrollHeight.
#[derive(Clone, Copy, Debug)]
pub(super) struct PickerArea {
    pub node: NodeId,
    pub viewport: CssRect,
    pub content: crate::core::CssSize,
    pub axes: [bool; 2],
    pub reverse: [bool; 2],
}

impl PickerArea {
    pub fn clamp(&self, point: crate::core::CssPoint) -> crate::core::CssPoint {
        let reverse = self.reverse;
        let clamp = |axis: usize, value: f32, extent: f32| {
            if self.axes[axis] {
                clamp_scroll_axis(f64::from(value), f64::from(extent), reverse[axis]) as f32
            } else {
                0.
            }
        };
        crate::core::CssPoint::new(
            clamp(0, point.x, self.content.width - self.viewport.width),
            clamp(1, point.y, self.content.height - self.viewport.height),
        )
    }
}
#[derive(Clone, Debug, Default)]
pub(super) struct ScrollAreas {
    pub pickers: Vec<PickerArea>,
    pub nodes: HashMap<NodeId, PxRect>,
    pub document: (f32, f32),
    /// Whether textareas report the extent of their whole value. CSSOM View
    /// needs it; paint, which lays only the lines that reach a scrollport,
    /// does not, and must not pay for laying a long value in full.
    text_controls: bool,
}

#[derive(Clone, Copy)]
struct Edge(f32, f32, f32, f32);

impl Edge {
    // Union identity. Returning the point (0, 0) for an excluded
    // descendant would extend a reversed scroller to the page origin.
    const EMPTY: Self = Self(
        f32::NEG_INFINITY,
        f32::NEG_INFINITY,
        f32::INFINITY,
        f32::INFINITY,
    );

    fn rect(x: f32, y: f32, right: f32, bottom: f32) -> Self {
        Self(right, bottom, x, y)
    }
    fn union(&mut self, other: Self) {
        self.0 = self.0.max(other.0);
        self.1 = self.1.max(other.1);
        self.2 = self.2.min(other.2);
        self.3 = self.3.min(other.3);
    }
}

impl ScrollAreas {
    pub fn new(dom: &Dom, root: &Frag) -> Self {
        Self::build(dom, root, false)
    }

    pub fn for_layout(
        dom: &Dom,
        root: &Frag,
        fixed: &[Frag],
        top_layer: &[super::flow::TopFrag],
    ) -> Self {
        let mut areas = Self::new(dom, root);
        for fragment in fixed
            .iter()
            .chain(top_layer.iter().map(|top| &top.fragment))
        {
            areas.extend(dom, fragment);
        }
        areas
    }

    /// The scrolling areas CSSOM View reports, including each textarea's
    /// value (CSSOM View #scrolling-area, #dom-element-scrollheight).
    pub fn cssom(dom: &Dom, root: &Frag) -> Self {
        Self::build(dom, root, true)
    }

    fn build(dom: &Dom, root: &Frag, text_controls: bool) -> Self {
        let mut result = Self {
            text_controls,
            ..Self::default()
        };
        let mut escaping = Vec::new();
        let edge = result.walk(
            dom,
            root,
            viewport_overflow_source(dom),
            true,
            &mut escaping,
        );
        result.document = (edge.0.max(0.), edge.1.max(0.));
        result
    }

    pub fn extend(&mut self, dom: &Dom, root: &Frag) {
        self.walk(dom, root, None, true, &mut Vec::new());
    }

    fn walk(
        &mut self,
        dom: &Dom,
        f: &Frag,
        viewport_source: Option<NodeId>,
        root: bool,
        escaping: &mut Vec<(bool, Edge)>,
    ) -> Edge {
        if matches!(f.kind, FragKind::Fixed(_) | FragKind::Oof(..)) {
            return Edge::EMPTY;
        }
        if f.flow.hidden || f.flow.float_clip_end.is_some() {
            // CSS Overflow 4 #line-clamp-containers: these boxes retain
            // CSSOM geometry but contribute only ink overflow. An abspos
            // descendant whose containing block escapes the hidden subtree
            // can still contribute to that external containing block.
            for child in &f.children {
                self.walk(dom, child, viewport_source, false, escaping);
            }
            return Edge::EMPTY;
        }
        let frame = f.node != NO_NODE && dom.is_child_viewport(f.node);
        let content = f.content_box();
        let viewport = if frame {
            content
        } else {
            f.scroll_padding_box()
        };
        let (x, y) = (viewport.x, viewport.y);
        let end = Edge::rect(x, y, x + viewport.width, y + viewport.height);
        if self.text_controls
            && let FragKind::Line(line) = &f.kind
            && !line.sideways
        {
            for piece in line.laid_pieces() {
                if let Some(rect) = textarea_scrolling_area(dom, f, piece) {
                    merge_area(&mut self.nodes, piece.item.node, rect);
                }
            }
        }
        let mut area = end;
        let picker = f.select_popup();
        let reverse = if f.node != NO_NODE {
            scroll_reverse(dom, f.node)
        } else {
            picker.map_or([false; 2], |node| picker_reverse(dom, node))
        };
        let mut flow_end = Edge::rect(
            content.x,
            content.y,
            content.x + content.width,
            content.y + content.height,
        );
        let scrollable = root || frame || f.paint.overflow.iter().any(|a| a.scrollable());
        let mut pending = Vec::new();
        // The rendered legend is a sibling of the scrolling box. Its
        // overflow contributes to the parent even with overflow:hidden.
        let legend = f
            .paint
            .legend_gap
            .as_ref()
            .and_then(|_| f.children.first())
            .map(|child| self.walk(dom, child, viewport_source, false, &mut pending));
        for child in f.scroll_children() {
            let edge = self.walk(dom, child, viewport_source, false, &mut pending);
            area.union(edge);
            if !child.paint.position.out_of_flow()
                && !child.flow.hidden
                && child.flow.float_clip_end.is_none()
                && !matches!(child.kind, FragKind::Fixed(_) | FragKind::Oof(..))
            {
                // CSS Overflow 3 #scrollable-overflow-calculation. The
                // alignment subject ends at the margin edge, which can lie
                // *inside* the border box. The independent border and visible
                // descendant overflow contributions above receive no padding.
                // Include optional positive block margins at a scrollport,
                // but don't propagate adjoining margins through a non-scroller.
                let mut margin = child.flow.margin;
                if !scrollable && !child.flow.item_margins {
                    margin = margin.map(|v| v.min(0.));
                }
                let [top, right, bottom, left] = margin;
                flow_end.union(Edge::rect(
                    child.x - left,
                    child.y - top,
                    child.x + child.w + right,
                    child.y + child.h + bottom,
                ));
            }
        }
        // #scrolling: padding belongs at the reachable end on either
        // axis. Adding padding at the other end would leak unreachable
        // overflow from a reversed box to its ancestors.
        if reverse[0] {
            area.2 = area.2.min(flow_end.2 - (content.x - x).max(0.));
        } else {
            area.0 = area
                .0
                .max(flow_end.0 + (end.0 - content.x - content.width).max(0.));
        }
        if reverse[1] {
            area.3 = area.3.min(flow_end.3 - (content.y - y).max(0.));
        } else {
            area.1 = area
                .1
                .max(flow_end.1 + (end.1 - content.y - content.height).max(0.));
        }
        // CSSOM View #scrolling-area: positioned descendants whose containing
        // block is outside this box bypass it, including its overflow clip.
        // They join the area only at the appropriate containing block.
        for (fixed, edge) in pending {
            if root
                || frame
                || if fixed {
                    f.paint.cb_fixed
                } else {
                    f.paint.cb_abs
                }
            {
                area.union(edge);
            } else {
                escaping.push((fixed, edge));
            }
        }
        if f.node != NO_NODE || picker.is_some() {
            let (left, right) = if reverse[0] {
                (area.2.min(x), end.0)
            } else {
                (x, area.0)
            };
            let (top, bottom) = if reverse[1] {
                (area.3.min(y), end.1)
            } else {
                (y, area.1)
            };
            let rect = PxRect {
                left: left as f64,
                top: top as f64,
                width: (right - left).max(0.) as f64,
                height: (bottom - top).max(0.) as f64,
                css_width: None,
                css_height: None,
            };
            if let Some(node) = picker {
                self.pickers.push(PickerArea {
                    node,
                    viewport,
                    content: crate::core::CssSize::new(rect.width as f32, rect.height as f32),
                    axes: f.paint.overflow.map(Overflow::scrollable),
                    reverse,
                });
            } else {
                merge_area(&mut self.nodes, f.node, rect);
            }
        }
        if !root && Some(f.node) != viewport_source {
            let axes = if picker.is_some() {
                f.paint.overflow
            } else {
                overflow_axes(dom, f.node)
            };
            // CSS Containment 2 #containment-layout, item 3. Visible
            // overflow becomes ink outside the containment box. Retain
            // the local scrolling area above for CSSOM View, just as for
            // boxes whose overflow is clipped.
            let contained = f.paint.contains_overflow;
            if frame || contained || axes[0] != Overflow::Visible {
                area.0 = end.0;
                area.2 = end.2;
            }
            if frame || contained || axes[1] != Overflow::Visible {
                area.1 = end.1;
                area.3 = end.3;
            }
        }
        if let Some(edge) = legend {
            area.union(edge);
        }
        // A child's border box also contributes independently of its clipped
        // scrollable overflow. The box's own scrolling area excludes borders.
        area.union(Edge::rect(f.x, f.y, f.x + f.w, f.y + f.h));
        // CSS Transforms 1 #transform-rendering: transforms extend, never
        // shrink, overflow. The box's own scrolling area above is local and
        // unscaled; its contribution to an ancestor includes both bounds.
        if f.paint.transform.is_some() {
            let r = super::transform::bounds(
                super::transform::matrix(f),
                crate::render::CssRect::new(area.2, area.3, area.0 - area.2, area.1 - area.3),
            );
            area.union(Edge::rect(r.x, r.y, r.x + r.width, r.y + r.height));
        }
        // Fully styleable generated boxes can be positioned without owning
        // a DOM node. Follow the fragment's positioning scheme so they reach
        // the same containing block as positioned element boxes.
        if !root {
            match f.paint.position {
                // Its containing block is an inline box of the parent's
                // formatting context, so it joins the parent's area.
                super::style::Pos::Absolute if f.flow.inline_cb => {}
                super::style::Pos::Absolute => {
                    escaping.push((false, area));
                    return Edge::EMPTY;
                }
                super::style::Pos::Fixed => {
                    escaping.push((true, area));
                    return Edge::EMPTY;
                }
                _ => {}
            }
        }
        area
    }
}

/// Union `rect` into `node`'s scrolling area: an element whose boxes span
/// several fragments scrolls over all of them.
fn merge_area(nodes: &mut HashMap<NodeId, PxRect>, node: NodeId, rect: PxRect) {
    nodes
        .entry(node)
        .and_modify(|old| {
            let end_x = (old.left + old.width).max(rect.left + rect.width);
            let end_y = (old.top + old.height).max(rect.top + rect.height);
            old.left = old.left.min(rect.left);
            old.top = old.top.min(rect.top);
            old.width = end_x - old.left;
            old.height = end_y - old.top;
        })
        .or_insert(rect);
}

/// An inline replaced control's piece holds the border box. Its scrollport
/// is the padding box (CSS Overflow 3 #scrolling).
pub(super) fn inline_textarea_scrollport(f: &Frag, piece: &Piece) -> Option<CssRect> {
    let [top, right, bottom, left] = piece.replaced_box?.border();
    Some(CssRect::new(
        f.x + piece.x + left,
        f.y + piece.y + top,
        (piece.box_width - left - right).max(0.0),
        (piece.box_height - top - bottom).max(0.0),
    ))
}

/// HTML Rendering #the-textarea-element-2: a textarea depicts a multiline
/// text control whose value scrolls inside the control. Its lines are laid
/// within the control's piece rather than as child fragments, so its
/// scrolling area (CSSOM View #scrolling-area) is the padding box extended
/// by the value's line boxes and the block-end and inline-end padding
/// (CSS Overflow 3 #scrollable). A placeholder is not scrollable content.
fn textarea_scrolling_area(dom: &Dom, f: &Frag, piece: &Piece) -> Option<PxRect> {
    if piece.item.node == NO_NODE
        || !matches!(piece.item.kind, ItemKind::Form)
        || dom.tag_name(piece.item.node) != Some("textarea")
    {
        return None;
    }
    let text = piece.control_text.as_deref();
    let content = (f.x + piece.x + piece.paint_x, f.y + piece.y + piece.paint_y);
    // An inline-level control's piece is its border box. A blockified
    // control's piece is its content box inside the block fragment, whose
    // padding box that fragment already contributes.
    let [mut x0, mut y0, mut x1, mut y1] = if let Some(port) = inline_textarea_scrollport(f, piece)
    {
        [port.x, port.y, port.x + port.width, port.y + port.height]
    } else {
        let [top, right, bottom, left] = text?.scrollport;
        [
            content.0 - left,
            content.1 - top,
            content.0 + piece.paint_width + right,
            content.1 + piece.paint_height + bottom,
        ]
    };
    if let Some(text) = text {
        let [width, height] = text.extent();
        let [top, right, bottom, left] = text.scrollport;
        x0 = x0.min(content.0 - left);
        y0 = y0.min(content.1 - top);
        if scroll_reverse(dom, piece.item.node)[0] {
            x0 = x0.min(content.0 + piece.paint_width - width - left);
        } else {
            x1 = x1.max(content.0 + width + right);
        }
        y1 = y1.max(content.1 + height + bottom);
    }
    Some(PxRect {
        left: f64::from(x0),
        top: f64::from(y0),
        width: f64::from((x1 - x0).max(0.0)),
        height: f64::from((y1 - y0).max(0.0)),
        css_width: None,
        css_height: None,
    })
}
