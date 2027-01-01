//! The intrinsic-size query (css-sizing-3 min-/max-content), the
//! explicit, memoized replacement for the old engine's `measuring`-flag
//! probes.
//!
//! The load-bearing idea: INLINE intrinsic widths are measured by running
//! the REAL line breaker (`Ifc`) under the spec's constraints — min-content
//! = lay at a near-zero CSS-pixel available width (every soft-wrap opportunity taken; a
//! line's used width is then its widest unbreakable segment), max-content =
//! lay at an effectively infinite width (only forced breaks break). One
//! source of truth: an item floored at its min-content size provably fits
//! when later laid at that width, because the measurement IS the layout.
//! The old engine's probe-band leaks and measuring-state contamination are
//! structurally impossible here — the probe constructs a fresh IFC and
//! touches no flow state.
//!
//! Results are CONTENT-box px, memoized per (element, mode); anonymous
//! boxes are cheap composites of memoized elements.

use crate::layout2::{NO_NODE, NodeId, Units};

use super::flow::Flow;
use super::inline::{AtomBoxSize, Ifc, compressible_control, media_label, media_source};
use super::style::{Align2, InlineStyle};
use super::tree::{AtomKind, BoxNode, Content};
use super::value::Len;

/// The max-content probe's effectively infinite CSS-pixel width.
const PROBE_MAX_PX: f32 = 10_000_000.0;
/// HTML Rendering §15.4.1: an iframe's default object width.
const FRAME_DEFAULT_WIDTH: f32 = 300.0;

#[derive(Copy, Clone, PartialEq, Eq, Debug)]
pub(crate) enum IMode {
    Min,
    Max,
}

pub(super) type IntrinsicMemo =
    std::collections::HashMap<(NodeId, bool, bool), super::memo::Intrinsic>;

impl Flow<'_> {
    /// CSS Writing Modes 4 #dimension-mapping and CSS Sizing 3 §5.
    /// In vertical flow a block's intrinsic inline size constrains its
    /// physical height. Probe text along the inline axis, and keep these
    /// results distinct from the column widths used by intrinsic_w.
    pub(super) fn vertical_inline_value(
        &self,
        value: &Len,
        b: &BoxNode,
        basis: Option<f32>,
        edges: f32,
    ) -> Option<f32> {
        b.style.vertical?;
        if !(matches!(&b.content, Content::Blocks(_)) || self.vertical_text(b)) {
            return None;
        }
        let size = |mode| self.vertical_inline_intrinsic(b, mode, &InlineStyle::root());
        match value {
            Len::MinContent => Some(size(IMode::Min)),
            Len::MaxContent => Some(size(IMode::Max)),
            Len::FitContent | Len::FitContentLimit(_) => {
                let s = &b.style;
                let limit = match value {
                    Len::FitContentLimit(l) => l
                        .resolve(basis)
                        .map(|v| v - if s.border_box { edges } else { 0. }),
                    _ => basis.map(|v| {
                        v - edges
                            - s.margin[0].resolve(basis).unwrap_or(0.)
                            - s.margin[2].resolve(basis).unwrap_or(0.)
                    }),
                };
                let max = size(IMode::Max);
                Some(limit.map_or(max, |v| v.min(max).max(size(IMode::Min))))
            }
            _ => None,
        }
    }

    fn vertical_inline_intrinsic(&self, b: &BoxNode, mode: IMode, parent: &InlineStyle) -> f32 {
        if let Some(height) = b.contained_intrinsic_height() {
            return height;
        }
        let key = (b.node, mode == IMode::Min, true);
        if b.node != NO_NODE
            && let Some(hit) = self.imemo.borrow().get(&key)
        {
            self.dom
                .layout_cache
                .borrow_mut()
                .replay_inputs(&hit.inputs);
            return hit.value;
        }
        let inputs = super::memo::ReadScope::new(self.dom, self.reuse && b.node != NO_NODE);
        let here = InlineStyle::for_box(self.dom, b.node, &b.style, parent, self.base);
        let contribution = |child: &BoxNode| {
            let s = &child.style;
            if s.position.out_of_flow() {
                return 0.;
            }
            // #cyclic-percentage-contribution. A percentage in the
            // preferred/maximum size is indefinite. Resolve a cyclic
            // minimum, padding and margins against zero.
            let margins = [0, 2]
                .map(|i| s.margin[i].resolve(Some(0.)).unwrap_or(0.))
                .iter()
                .sum::<f32>();
            let edges = [0, 2]
                .map(|i| s.border[i] + s.padding[i].resolve(Some(0.)).unwrap_or(0.).max(0.))
                .iter()
                .sum::<f32>();
            let content = |v: f32| (v - if s.border_box { edges } else { 0. }).max(0.);
            let resolve = |l: &Len, basis| match l {
                Len::MinContent => Some(self.vertical_inline_intrinsic(child, IMode::Min, &here)),
                Len::MaxContent => Some(self.vertical_inline_intrinsic(child, IMode::Max, &here)),
                _ => l.resolve(basis).map(content),
            };
            let min = resolve(&s.min_height, Some(0.)).unwrap_or(0.);
            let max = resolve(&s.max_height, None)
                .unwrap_or(f32::INFINITY)
                .max(min);
            let inner = resolve(&s.height, None)
                .unwrap_or_else(|| self.vertical_inline_intrinsic(child, mode, &here));
            inner.clamp(min, max) + edges + margins
        };
        let mut value = match &b.content {
            Content::Blocks(kids) => kids
                .iter()
                .map(|child| contribution(child))
                .fold(0.0f32, f32::max),
            Content::Inlines(inls) if self.vertical_text(b) => {
                let cap = if mode == IMode::Min {
                    0.01
                } else {
                    PROBE_MAX_PX
                };
                let mut ifc = Ifc::new(
                    self.dom,
                    self.base,
                    self.images,
                    self.forms,
                    self.vp,
                    cap,
                    None,
                    Align2::Left,
                    self.indent_px(super::style::TextSource::of(&here), 0.),
                    None,
                    &[],
                );
                ifc.mark_sideways();
                ifc.mark_measuring(mode == IMode::Min);
                ifc.run(inls, &here);
                ifc.finish()
                    .0
                    .iter()
                    .map(|line| line.width)
                    .fold(0.0f32, f32::max)
            }
            _ => 0.,
        };
        if let Some(legend) = &b.legend {
            value = value.max(contribution(legend));
        }
        let inputs = inputs.finish();
        if b.node != NO_NODE {
            self.imemo
                .borrow_mut()
                .insert(key, super::memo::Intrinsic { value, inputs });
        }
        value
    }

    /// CSS Sizing 3/4 #sizing-values. Intrinsic keywords name content-box
    /// sizes; the argument of fit-content() resolves like a specified size,
    /// including box-sizing, before applying its min/max-content bounds.
    pub(super) fn intrinsic_width_value(
        &self,
        value: &Len,
        b: &BoxNode,
        basis: Option<f32>,
        inl: &InlineStyle,
    ) -> Option<f32> {
        if matches!(value, Len::Stretch) {
            let s = &b.style;
            let bp = s.border[3]
                + s.border[1]
                + s.padding[3].resolve(basis).unwrap_or(0.).max(0.)
                + s.padding[1].resolve(basis).unwrap_or(0.).max(0.);
            return super::stretch::content_size(self.dom, b.node, s, value, 0, basis, basis, bp);
        }
        let mode = match value {
            Len::MinContent => Some(IMode::Min),
            Len::MaxContent => Some(IMode::Max),
            Len::FitContent | Len::FitContentLimit(_) => None,
            _ => return None,
        };
        if let Some(mode) = mode {
            return Some(self.intrinsic_w(b, mode, inl));
        }
        let s = &b.style;
        let side = |v: &Len| v.resolve(basis).unwrap_or(0.);
        let bp =
            s.border[3] + s.border[1] + side(&s.padding[3]).max(0.) + side(&s.padding[1]).max(0.);
        let stretch = match value {
            Len::FitContentLimit(limit) => limit
                .resolve(basis)
                .map(|v| (v - if s.border_box { bp } else { 0. }).max(0.))?,
            _ => (basis? - bp - side(&s.margin[3]) - side(&s.margin[1])).max(0.),
        };
        let min = self.intrinsic_w(b, IMode::Min, inl);
        let max = self.intrinsic_w(b, IMode::Max, inl).max(min);
        Some(stretch.clamp(min, max))
    }

    /// The CONTENT-box intrinsic width of `b`'s content, px. `inl` is the
    /// inherited inline context (only measurement-relevant pieces matter:
    /// white-space, letter-spacing, transform, font-zero — all re-derived
    /// per element from the cascade, so element results are context-free
    /// and memoizable; anonymous boxes use the passed context).
    pub(crate) fn intrinsic_w(&self, b: &BoxNode, mode: IMode, inl: &InlineStyle) -> f32 {
        self.intrinsic_w_keyed(b, mode, inl, None)
    }

    /// `intrinsic_w` for a box whose containing block has the definite
    /// content height `cb_h`. css-sizing-3 #cyclic-percentage-contribution:
    /// that basis does not depend on the width being measured, so the box's
    /// own percentage height resolves against it, and its children's
    /// percentages against the result (featherfae.neocities.org's
    /// `height:100%` flex items holding `height=200%` banners).
    pub(crate) fn intrinsic_w_in(
        &self,
        b: &BoxNode,
        mode: IMode,
        inl: &InlineStyle,
        cb_h: Option<f32>,
    ) -> f32 {
        // A replaced box resolves its own percentage heights as it is sized
        // (CSS 2 §10.6.2), so its measurement is keyed by the containing
        // block's height instead (see `intrinsic_w_keyed`).
        if matches!(b.content, Content::Atomic(_)) {
            return match cb_h {
                Some(_) => self.intrinsic_w_keyed(b, mode, inl, Some(cb_h)),
                None => self.intrinsic_w(b, mode, inl),
            };
        }
        let resolved = self.intrinsic_height_basis_in(b, cb_h);
        if self.vertical_text(b) && cb_h.is_some() {
            // CSS Writing Modes #orthogonal-flows and Grid #algo-grid-sizing:
            // the containing row is the available inline space of vertical
            // text, even when its own height is auto. Key this constraint so
            // the second track-sizing pass cannot reuse an unconstrained probe.
            return self.intrinsic_w_keyed(b, mode, inl, Some(resolved.or(cb_h)));
        }
        if resolved == self.intrinsic_height_basis(b) {
            self.intrinsic_w(b, mode, inl)
        } else {
            self.intrinsic_w_keyed(b, mode, inl, Some(resolved))
        }
    }

    /// `height` overrides the box's own height basis (for a replaced box,
    /// its containing block's height); it is part of the memo key, and the
    /// per-pass memo holds only the context-free results.
    fn intrinsic_w_keyed(
        &self,
        b: &BoxNode,
        mode: IMode,
        inl: &InlineStyle,
        height: Option<Option<f32>>,
    ) -> f32 {
        let _profile = super::diagnostics::enter(super::diagnostics::Op::Intrinsic);
        // CSS Containment 2 §3.1/§3.2: content cannot contribute to a size
        // container's inline intrinsic size, otherwise queries form a cycle.
        if let Some(width) = b.style.contained_intrinsic_width()
            && !matches!(&b.content, Content::Atomic(atom) if matches!(atom.kind, AtomKind::Control { .. } | AtomKind::Gauge))
        {
            // CSS Containment 2 #sizing-as-if-empty preserves the empty
            // multicolumn box's columns and gaps (CSSWG #9103). An explicit
            // intrinsic inner size supersedes that content calculation.
            if b.style.contain_intrinsic[0].is_none()
                && b.style.vertical.is_none()
                && mode == IMode::Max
                && matches!(&b.content, Content::Blocks(_) | Content::Inlines(_))
                && let Some((count, column, gap)) = self.multicol_inputs(b.node, 0.0)
            {
                let count = count.unwrap_or(1);
                return column.unwrap_or(0.0) * count as f32 + gap * (count - 1) as f32;
            }
            return width;
        }
        // Subgrid track constraints are transaction-local and are not part
        // of either intrinsic memo key (CSS Grid 2 #algo-grid-sizing).
        let independent =
            !self.subgrid_columns.borrow().active() && !self.subgrid_rows.borrow().active();
        if independent
            && b.node != NO_NODE
            && height.is_none()
            && let Some(hit) = self
                .imemo
                .borrow()
                .get(&(b.node, mode == IMode::Min, false))
        {
            self.dom
                .layout_cache
                .borrow_mut()
                .replay_inputs(&hit.inputs);
            return hit.value;
        }
        let request = super::memo::Request::new(
            self.dom,
            b,
            inl,
            super::memo::Constraint::Intrinsic(mode == IMode::Min, height),
        );
        let reuse = self.reuse && b.node != NO_NODE && independent;
        if reuse && let Some(value) = self.dom.layout_cache.borrow_mut().intrinsic(&request) {
            let width = value.value;
            if height.is_none() {
                self.imemo
                    .borrow_mut()
                    .insert((b.node, mode == IMode::Min, false), value);
            }
            return width;
        }
        let inputs = super::memo::ReadScope::new(self.dom, reuse);
        let basis = match (&b.content, height) {
            (Content::Atomic(_), height) => height.flatten(),
            (_, Some(height)) => height,
            (_, None) => self.intrinsic_height_basis(b),
        };
        let v = self.intrinsic_w_inner(b, mode, inl, basis);
        let value = super::memo::Intrinsic {
            value: v,
            inputs: inputs.finish(),
        };
        if reuse {
            self.dom
                .layout_cache
                .borrow_mut()
                .store_intrinsic(&request, &value);
        }
        if independent && b.node != NO_NODE && height.is_none() {
            self.imemo
                .borrow_mut()
                .insert((b.node, mode == IMode::Min, false), value);
        }
        v
    }

    fn intrinsic_w_inner(
        &self,
        b: &BoxNode,
        mode: IMode,
        inl: &InlineStyle,
        basis: Option<f32>,
    ) -> f32 {
        let _profile = super::diagnostics::enter(super::diagnostics::Op::IntrinsicCompute);
        let here = InlineStyle::for_box(self.dom, b.node, &b.style, inl, self.base);
        if let Some((_, width, _)) = self.vertical_lines(b, basis, None, &here) {
            return width;
        }
        // HTML Rendering #the-marquee-element-2 slides a horizontal marquee's
        // contents in from beyond its edge, so they are not expected to fit
        // and the spec gives the box no content-based size. Gecko and Blink
        // both give it a zero min-content width, whatever its display type,
        // and size its max-content width from its contents. Without this a
        // long strip of 88x31 buttons widened a flex row past its container.
        // The engines disagree for up/down marquees (Gecko zero, Blink the
        // contents' min-content); those keep the contents' width.
        if mode == IMode::Min
            && b.node != NO_NODE
            && self.dom.tag_name(b.node) == Some("marquee")
            && !self.dom.marquee_scrolls_vertically(b.node)
        {
            return 0.0;
        }
        let width = match &b.content {
            Content::Math(m) => self.math_width(b, m, &here),
            Content::RubyColumn(levels) => self.ruby_width(levels, &here),
            Content::Blocks(kids) => kids
                .iter()
                .map(|k| self.contribution(k, mode, &here, basis))
                .fold(0.0f32, f32::max),
            Content::Inlines(inls) => {
                let cap = match mode {
                    IMode::Min => 0.01,
                    IMode::Max => PROBE_MAX_PX,
                };
                // An atomic inline box is opaque: it contributes its own
                // min/max-content MARGIN-box width to the line (it never breaks
                // across the parent's lines). The probe IFC places it like the
                // real one, so pre-size each in walk order (mirroring floats,
                // which the IFC instead skips + folds below).
                let mut atoms: Vec<(&BoxNode, InlineStyle)> = Vec::new();
                super::flow::collect_atom_boxes(self.dom, self.base, inls, &here, &mut atoms);
                let atom_sizes: Vec<AtomBoxSize> = atoms
                    .iter()
                    .map(|(ab, actx)| {
                        let w = self.contribution(ab, mode, actx, basis);
                        AtomBoxSize {
                            width: w.max(0.0),
                            height: actx.text_style().size.max(1.0),
                            baseline: None,
                            continues: false,
                        }
                    })
                    .collect();
                // css-sizing-3 #cyclic-percentage-contribution: only a
                // percentage against a size that depends on this one is
                // cyclic. A definite content height still resolves an inline
                // replaced element's percentage height, whose width follows
                // through its ratio (featherfae.neocities.org's 200%-tall
                // banners), as the block children above already do.
                let mut ifc = Ifc::new(
                    self.dom,
                    self.base,
                    self.images,
                    self.forms,
                    self.vp,
                    cap,
                    basis,
                    Align2::Left,
                    // text-indent participates in intrinsic widths;
                    // percentages resolve against a zero basis here.
                    self.indent_px(super::style::TextSource::of(&here), 0.0),
                    None,
                    &atom_sizes,
                );
                ifc.mark_measuring(mode == IMode::Min);
                // An inside marker is inline content like any other (CSS
                // Lists 3 #valdef-list-style-position-inside).
                if b.marker_inside {
                    ifc.inside_marker(b.marker.as_deref(), b.marker_image.as_deref(), &here);
                }
                ifc.run(inls, &here);
                let (lines, _, _, _, _) = ifc.finish();
                let inline_w = lines.iter().map(|l| l.width).fold(0.0, f32::max);
                // Floats: the probe IFC skips them, so fold them here. At
                // max-content no soft-wrap opportunity is taken (§10.3.5 /
                // css-sizing-3), so consecutive floats sit side by side on one
                // shelf and inline content flows beside them — their margin
                // boxes ADD (a float menu bar measures as the sum of its
                // items); a float that clears an earlier one starts a new
                // shelf below, and shelves compete by max. At min-content
                // every wrap is taken — each float may drop to its own shelf,
                // so each contributes individually by max.
                let mut floats: Vec<(&BoxNode, InlineStyle)> = Vec::new();
                super::flow::collect_floats(self.dom, self.base, inls, &here, &mut floats);
                if mode == IMode::Max {
                    let mut shelves: Vec<f32> = vec![0.0];
                    let mut has = super::float::Clear::default();
                    for (fb, fctx) in &floats {
                        let cl = fb.style.clear;
                        if (cl.left && has.left) || (cl.right && has.right) {
                            shelves.push(0.0);
                            has = super::float::Clear::default();
                        }
                        match fb.style.float {
                            Some(super::float::Side::Left) => has.left = true,
                            Some(super::float::Side::Right) => has.right = true,
                            None => {}
                        }
                        *shelves.last_mut().unwrap() += self.contribution(fb, mode, fctx, basis);
                    }
                    // Inline content flows beside the first shelf's floats.
                    let first = shelves[0] + inline_w;
                    shelves.into_iter().skip(1).fold(first, f32::max)
                } else {
                    floats
                        .iter()
                        .map(|(fb, fctx)| self.contribution(fb, mode, fctx, basis))
                        .fold(inline_w, f32::max)
                }
            }
            Content::Atomic(atom) => self.atom_intrinsic_w(atom, mode, &here, basis),
            Content::Grid(items) => self.grid_intrinsic_width(b, items, mode, &here),
            Content::Flex(items) => {
                let u = Units::used(self.dom, b.node);
                let fs = super::flex::container_style(self.dom, b.node, u, self.vp);
                let gap = fs.gap_main.resolve(None).unwrap_or(0.0).max(0.0);
                if fs.row {
                    // CSS Flexbox 1 #algo-visibility: a collapsed item has a
                    // zero main size and, like `display: none`, no gutter.
                    let contributions = items
                        .iter()
                        .filter(|it| !self.collapsed_flex_item(it.node))
                        .map(|it| self.contribution(it, mode, &here, basis))
                        .collect::<Vec<_>>();
                    // §9.9.1 shape: a row container's max-content is the sum
                    // of its items' max-content contributions; its
                    // min-content is the largest item contribution when it
                    // can wrap, else the sum (nowrap can't break the row).
                    if mode == IMode::Min && fs.wrap {
                        contributions.into_iter().fold(0.0f32, f32::max)
                    } else {
                        let n = contributions.len();
                        contributions.into_iter().sum::<f32>() + gap * n.saturating_sub(1) as f32
                    }
                } else {
                    // A collapsed item's strut keeps its cross size.
                    let contributions = items
                        .iter()
                        .map(|it| self.contribution(it, mode, &here, basis));
                    // Column: the widest item governs both modes.
                    contributions.fold(0.0f32, f32::max)
                }
            }
            Content::Table(tb) => self.table_intrinsic(tb, b, mode, &here),
        };
        // HTML #the-fieldset-and-legend-elements: the rendered legend
        // and the anonymous content box contribute independently.
        if let Some(legend) = &b.legend {
            width.max(self.contribution(legend, mode, &here, basis))
        } else {
            width
        }
    }

    /// The definite content height a box's children resolve percentage
    /// heights against while it is measured (CSS 2 §10.5): its own height
    /// when that is a length, clamped by its min/max lengths. A percentage
    /// height would tie the per-element measurement to its context, so it
    /// stays indefinite here, as does an automatic height.
    fn intrinsic_height_basis(&self, b: &BoxNode) -> Option<f32> {
        self.intrinsic_height_basis_in(b, None)
    }

    /// `intrinsic_height_basis`, with percentages of the box's min, max and
    /// preferred heights resolved against its containing block's definite
    /// content height `cb_h` when there is one.
    fn intrinsic_height_basis_in(&self, b: &BoxNode, cb_h: Option<f32>) -> Option<f32> {
        let s = &b.style;
        let side = |l: &Len| l.resolve(Some(0.0)).unwrap_or(0.0).max(0.0);
        let edges = s.border[super::style::TOP]
            + s.border[super::style::BOTTOM]
            + side(&s.padding[super::style::TOP])
            + side(&s.padding[super::style::BOTTOM]);
        let content = |l: &Len| {
            l.resolve(cb_h).map(|v| {
                if s.border_box {
                    (v - edges).max(0.0)
                } else {
                    v.max(0.0)
                }
            })
        };
        let min = content(&s.min_height).unwrap_or(0.0);
        let max = content(&s.max_height).unwrap_or(f32::INFINITY).max(min);
        content(&s.height)
            .or_else(|| b.contained_intrinsic_height())
            .map(|height| height.clamp(min, max))
    }

    /// A block-level child's margin-box contribution to its parent's
    /// intrinsic width: its definite (non-percentage) width — else its own
    /// intrinsic width — clamped by non-percentage min/max, plus borders,
    /// padding, and margins (css-sizing-3 §5.2.1). `cb_h` is the parent's
    /// definite content height, against which the child's percentage
    /// heights resolve for a size transferred through its aspect ratio.
    pub(crate) fn contribution(
        &self,
        b: &BoxNode,
        mode: IMode,
        inl: &InlineStyle,
        cb_h: Option<f32>,
    ) -> f32 {
        let s = &b.style;
        // Cyclic percentages in min sizes, margins, and padding resolve
        // against zero for every intrinsic contribution. A compressible
        // replaced element's preferred/max size does the same specifically
        // for its min-content contribution; this is what lets an image with
        // `max-width:100%` shrink inside an intrinsically-sized flex item.
        let side = |l: &Len| l.resolve(Some(0.0)).unwrap_or(0.0);
        // An iframe is replaced too: its nested document's content is not its
        // intrinsic size (HTML Rendering §15.4.1's 300×150 default object
        // size is, once a cyclic percentage behaves as auto). So are a
        // replaced embed and object (#embedded-content-rendering-rules).
        let frame = b.node != NO_NODE
            && (matches!(self.dom.tag_name(b.node), Some("iframe" | "frame"))
                || super::tree::embedded_representation(self.dom, b.node)
                    == Some(super::tree::Embedded::Replaced));
        let compressible_min = mode == IMode::Min
            && (frame
                || matches!(
                    &b.content,
                    Content::Atomic(atom)
                        if matches!(&atom.kind, AtomKind::Img { .. })
                            || matches!(&atom.kind, AtomKind::Control { .. } | AtomKind::Gauge)
                                && compressible_control(self.dom, atom.node)
                ));
        let preferred_basis = compressible_min.then_some(0.0);
        let bp = s.border[super::style::LEFT]
            + s.border[super::style::RIGHT]
            + side(&s.padding[super::style::LEFT]).max(0.0)
            + side(&s.padding[super::style::RIGHT]).max(0.0);
        let to_content = |v: f32| {
            if s.border_box {
                (v - bp).max(0.0)
            } else {
                v.max(0.0)
            }
        };
        // css-sizing-4 #aspect-ratio-automatic: an auto width with a ratio and
        // a definite height is that height through the ratio, contributing
        // at least the box's min-content width (#aspect-ratio-minimum), and
        // any auto width keeps the min/max heights transferred through the
        // ratio (#aspect-ratio-size-transfers).
        let ratio = {
            let bt = s.border[super::style::TOP] + side(&s.padding[super::style::TOP]).max(0.0);
            let bb =
                s.border[super::style::BOTTOM] + side(&s.padding[super::style::BOTTOM]).max(0.0);
            self.ratio_auto_width(b, bp, bt, bb, 0., cb_h)
        };
        let ratio_width = || {
            ratio.and_then(|ratio| {
                ratio
                    .preferred
                    .map(|w| w.max(self.ratio_auto_minimum(b, inl).min(ratio.max)))
            })
        };
        let content = self
            .intrinsic_width_value(&s.width, b, preferred_basis, inl)
            .or_else(|| s.width.resolve(preferred_basis).map(to_content))
            .or_else(ratio_width)
            .unwrap_or_else(|| {
                if frame {
                    s.contained_intrinsic_width().unwrap_or_else(|| {
                        FRAME_DEFAULT_WIDTH * self.dom.effective_zoom(b.node) as f32
                    })
                } else {
                    self.intrinsic_w_in(b, mode, inl, cb_h)
                }
            });
        // Only an auto width has a ratio here.
        let content = ratio.map_or(content, |ratio| ratio.constrain(content));
        // CSS Tables 3 #computing-the-table-width / CSS 2 §17.5.2.2: a table
        // is never narrower than its minimum content width (GRIDMIN),
        // whatever width it declares, in CSS or through HTML's `width`
        // attribute (#tables-2 maps it to the width property).
        let content = match (
            &b.content,
            super::tree::declared_track_width(self.dom, b.node),
        ) {
            (Content::Table(_), Some(super::tree::ColSpec::Px(px))) => {
                to_content(px).max(self.intrinsic_w(b, IMode::Min, inl))
            }
            _ => content,
        };
        let min = self
            .intrinsic_width_value(&s.min_width, b, Some(0.), inl)
            .or_else(|| s.min_width.resolve(Some(0.0)).map(to_content))
            .unwrap_or(0.0);
        let max = match &s.max_width {
            Len::None => f32::INFINITY,
            l => self
                .intrinsic_width_value(l, b, preferred_basis, inl)
                .or_else(|| l.resolve(preferred_basis).map(to_content))
                .unwrap_or(f32::INFINITY),
        }
        .max(min);
        content.clamp(min, max)
            + bp
            + side(&s.margin[super::style::LEFT])
            + side(&s.margin[super::style::RIGHT])
    }

    /// A replaced/control/media atom's content intrinsic width, px. Under an
    /// intrinsic constraint a percentage width behaves as auto here;
    /// `contribution` applies the special cyclic-percentage constraints
    /// around this content. css-sizing-3 #cyclic-percentage-contribution:
    /// the containing block's definite height `cb_h` does not depend on the
    /// width being measured, so an image's percentage height resolves
    /// against it and its width follows through the ratio, as the inline
    /// probe already sizes an inline image (a block-level `height:100%`
    /// cover in a 400px card measured its natural width instead).
    fn atom_intrinsic_w(
        &self,
        atom: &super::tree::Atom,
        mode: IMode,
        inl: &InlineStyle,
        cb_h: Option<f32>,
    ) -> f32 {
        match &atom.kind {
            AtomKind::GeneratedImage { url } => crate::responsive_image::density_corrected_size(
                super::memo::image_size(self.dom, self.images, url),
                1.0,
            )
            .map_or(0.0, |(w, _)| w),
            AtomKind::Img {
                url,
                density,
                dimension_source,
                alt,
                ..
            } => {
                let natural = crate::responsive_image::density_corrected_size(
                    url.as_deref()
                        .and_then(|url| super::memo::image_size(self.dom, self.images, url)),
                    *density,
                );
                match super::replaced::size(
                    self.dom,
                    atom.node,
                    super::replaced::ImageInput {
                        density: *density,
                        dimension_source: *dimension_source,
                        natural,
                        url: url.as_deref(),
                    },
                    None,
                    cb_h,
                    self.vp,
                ) {
                    Some(r) => r.box_w,
                    None => text_intrinsic(alt, mode, inl),
                }
            }
            AtomKind::Gauge => super::inline::gauge_intrinsic_width(
                self.dom,
                atom.node,
                self.vp,
                mode == IMode::Min,
            ),
            AtomKind::Control { form, field } => {
                let Some(f) = self.forms.get(*form).and_then(|f| f.fields.get(*field)) else {
                    return 0.0;
                };
                // CSS Sizing 3 #intrinsic-sizes: the min-content/max-content
                // keywords (and field-sizing:content) size a text control to
                // its value, but an auto width is the control's preferred
                // `cols`/`size` width under every constraint, as in Gecko and
                // Blink: a long value never widens a shrink-to-fit parent.
                let content_sized = ["width", "field-sizing"].iter().any(|property| {
                    self.dom
                        .computed_value_resolved(atom.node, property)
                        .is_some_and(|value| {
                            matches!(
                                value.trim(),
                                "min-content" | "fit-content" | "max-content" | "content"
                            )
                        })
                });
                if mode == IMode::Min && content_sized {
                    super::inline::control_intrinsic_width_for_mode(
                        self.dom, atom.node, f, inl, self.vp, true,
                    )
                } else {
                    super::inline::control_intrinsic_width(self.dom, atom.node, f, inl, self.vp)
                }
            }
            AtomKind::Media { video } => {
                // A decoded poster's box, else the external-player text
                // affordance's width.
                let poster = self
                    .dom
                    .video_poster(atom.node)
                    .and_then(|p| match crate::http::resolve(self.base, p.trim()) {
                        crate::doc::Link::Http(u) => Some(u.to_string()),
                        _ => None,
                    })
                    .and_then(|p| {
                        crate::responsive_image::density_corrected_size(
                            super::memo::image_size(self.dom, self.images, &p),
                            1.0,
                        )
                    });
                if let Some((w, _)) = poster {
                    return w;
                }
                let label = match media_source(self.dom, self.base, atom.node) {
                    Some((_, sn)) => media_label(self.dom, *video, sn),
                    None if *video => String::from("▶ Watch in mpv"),
                    None => return 0.0,
                };
                text_intrinsic(&label, mode, inl)
            }
        }
    }
}

/// Text intrinsic width from the same Unicode shaper/break analyzer used by
/// inline layout. No character count or terminal-cell proxy participates.
fn text_intrinsic(t: &str, mode: IMode, inl: &InlineStyle) -> f32 {
    let (min, max) =
        crate::text::content_widths(t, &inl.text_style(), crate::text::TextBreakStyle::default());
    match mode {
        IMode::Min => min,
        IMode::Max => max,
    }
}
