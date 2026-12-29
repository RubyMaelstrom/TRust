//! Block-level layout (CSS 2.1 §10.3.3 widths, §8.3.1 margin collapsing,
//! §10.5-§10.7 heights) producing the fragment tree.
//!
//! Everything here is f32 CSS px; positions are ABSOLUTE document
//! coordinates, assigned as a single cursor descends the box tree. Widths
//! resolve top-down: a box's used width comes from its containing block's
//! already-computed used width — a child never guesses (the whole point of
//! the overhaul). Heights resolve bottom-up from content.
//!
//! Margin collapsing is a streaming "margin strut": adjoining vertical
//! margins accumulate as (max positive, min negative) and flush to the
//! cursor the moment real content — a line box, border, or padding —
//! separates them. A parent whose top margin collapses with its first
//! child's takes its border-top edge from that joint flush (the positions
//! coincide per §8.3.1); a fully self-collapsing box takes the position it
//! would flush at "if it had a non-zero bottom border" (the spec's own
//! definition).

mod fieldset;

use url::Url;

use crate::doc::Form;
use crate::dom::{Dom, NodeId, PseudoEl};
use crate::layout2::{Emphasis, ImageSizes, NO_NODE};

use super::flex::{
    AlignContent, AlignItem, FlexCalc, Justify, align_content_offsets, align_item_from,
    container_style, item_flex, justify_offsets, resolve_flexible_lengths,
};
use super::float::{FloatBox, FloatCtx, Side};
use super::inline::{AtomBoxSize, FloatEnv, Ifc, InlineItem, LineOut, OofMark, Piece};
use super::intrinsic::IMode;
use super::style::{
    BOTTOM, BoxStyle, InlineStyle, LEFT, Outline, Pos, RIGHT, TOP, TextSource, block_align,
    box_value, legacy_descendant_align,
};
use super::table::{TableItemSize, TableWidth};
use super::tree::{Atom, AtomKind, BoxNode, Content, Inline, SharedBox};
use super::value::{Len, Vp};

/// One laid-out fragment: a border-box rect in absolute px, plus content.
/// Deferred positioned boxes retain immutable box-tree nodes. Layout results
/// own their dependencies and can outlive the transient tree-building pass.
#[derive(Clone, Debug)]
pub(crate) struct Frag {
    pub flow: super::clamp::FlowInfo,
    /// The generating element (`NO_NODE` for anonymous boxes/line boxes).
    pub node: NodeId,
    pub x: f32,
    pub y: f32,
    /// Used border-box size — the stored used geometry (replaced sizing,
    /// positioned containing blocks, JS geometry from fragments — P7).
    pub w: f32,
    pub h: f32,
    /// Used border widths TRBL: the padding box (the containing block a
    /// positioned fragment offers its abspos descendants — §10.1) is the
    /// border box inset by these.
    pub border: [f32; 4],
    /// Used values of the CSS `width` and `height` properties. `None` for
    /// anonymous/line fragments and boxes to which those properties do not
    /// apply. CSSOM §9 exposes these instead of the computed `auto`/percentage.
    pub css_size: Option<[f32; 2]>,
    /// Untransformed content-box size for CSS container queries (never a
    /// border-box, even when box-sizing:border-box controls CSSOM width).
    pub content_size: Option<[f32; 2]>,
    /// Used content-box origin relative to this border box. Keep the resolved
    /// padding from layout (including percentages), not a later CSS reparse.
    pub content_offset: [f32; 2],
    /// How the Appendix E painter treats this fragment.
    pub paint: PaintFlags,
    /// The effective clip rectangle (absolute px) applied to this fragment's
    /// own paint output — `None` = unclipped. Set by the
    /// CB-aware `resolve_oof` pass: clip inheritance follows the containing-
    /// block chain (a positioned box is clipped by its containing block's
    /// clip, NOT by its static-position tree parent), which is exactly the
    /// chain `resolve_oof` already walks. CSS Overflow L3 §2/§3.
    pub clip: Option<Clip>,
    pub kind: FragKind,
    pub children: Vec<Frag>,
}

impl Frag {
    /// CSS Forms 1 #picker-pseudo. Only the anonymous popup root
    /// establishes this scrollport, never a generated inline or a line.
    pub(super) fn select_popup(&self) -> Option<NodeId> {
        if self.node == NO_NODE
            && matches!(self.kind, FragKind::Block)
            && let Some((origin, PseudoEl::SelectPicker)) = self.paint.pseudo
        {
            return Some(origin);
        }
        None
    }

    pub(super) fn content_box(&self) -> crate::render::CssRect {
        let [width, height] = self.content_size.unwrap_or([0.0; 2]);
        crate::render::CssRect::new(
            self.x + self.content_offset[0],
            self.y + self.content_offset[1],
            width,
            height,
        )
    }
}

/// A box promoted into the document top layer. CSS Positioned Layout 4 §3
/// lays it as a sibling of the root against the initial containing block and
/// paints top-layer entries after the document in ordered-set order.
#[derive(Clone, Debug)]
pub(crate) struct TopFrag {
    pub fragment: Frag,
    pub fixed: bool,
    /// Each DOM element and its backdrop are consecutive. The gap
    /// before them accommodates an anonymous select popover added
    /// after the preceding element (CSS Position 4 #top-layer).
    pub order: usize,
}

/// A clip rectangle in absolute CSS px. Each axis is independent — an
/// unclipped axis carries ±∞ bounds so intersection is a component-wise
/// max-of-lows / min-of-highs. The clip established by a scroll container is
/// its **padding box** (the scrollport, CSS Overflow L3 §2).
#[derive(Copy, Clone, Debug, PartialEq)]
pub(crate) struct Clip {
    pub x0: f32,
    pub y0: f32,
    pub x1: f32,
    pub y1: f32,
}

impl Clip {
    /// Intersect two clips (a `None` operand is the unbounded clip).
    pub(super) fn intersect(a: Option<Clip>, b: Option<Clip>) -> Option<Clip> {
        match (a, b) {
            (None, c) | (c, None) => c,
            (Some(a), Some(b)) => Some(Clip {
                x0: a.x0.max(b.x0),
                y0: a.y0.max(b.y0),
                x1: a.x1.min(b.x1),
                y1: a.y1.min(b.y1),
            }),
        }
    }
}

/// What an out-of-flow placeholder hands the positioned post-pass besides
/// its box.
#[derive(Clone, Debug)]
pub(crate) struct OofStatic {
    /// The inline context the box inherits (by DOM tree, not by containing
    /// block).
    pub ctx: InlineStyle,
    /// For a flex container's child, its alignment in the static-position
    /// rectangle.
    pub flex: Option<FlexStatic>,
    /// The containing block that a positioned inline ancestor forms (CSS 2
    /// §10.1 item 4), as (x, y, width, height) with x/y relative to this
    /// placeholder, so it moves with every later translation of the line
    /// boxes. `None` when a fragment ancestor's box contains it.
    pub inline_cb: Option<[f32; 4]>,
}

/// CSS Flexbox 1 #abspos-items: the static-position rectangle of an
/// absolutely positioned child of a flex container is the container's
/// content box, and the child aligns in it as if it were the sole flex item
/// (CSS Position 3 #staticpos-rect). Each physical axis keeps the alignment
/// that applies to it: justify-content on the main axis, the child's
/// align-self on the cross axis, both flipped for reversed axes.
#[derive(Clone, Copy, Debug, PartialEq)]
pub(crate) struct FlexStatic {
    pub x: Justify,
    pub y: Justify,
}

#[derive(Clone, Debug)]
pub(crate) enum FragKind {
    Block,
    /// Non-selectable rule belonging to a math box. Its geometry is
    /// relative to that box until normal fragment placement.
    MathBar(NodeId),
    /// A table cell with row/row-group background layers underneath it.
    /// Relative positioning rectangles survive every later fragment offset.
    TableCell(Box<[(NodeId, [f32; 4])]>),
    /// A line box with retained typographic metrics in CSS pixels.
    Line(std::sync::Arc<LineFrag>),
    /// An out-of-flow box's placeholder, sitting at its STATIC POSITION
    /// (§10.3.7/§10.6.4) in the fragment tree so every later translation
    /// moves it consistently; the positioned post-pass (`resolve_oof`)
    /// replaces it with the laid box.
    Oof(SharedBox, Box<OofStatic>),
    /// Marker retained at the original tree position of a viewport-fixed box.
    /// The laid fragment lives in the flow's fixed list; graphical paint
    /// resolves this marker there so fixed positioning remains viewport-pinned
    /// without losing CSS Appendix E tree order.
    Fixed(usize),
}

#[derive(Clone, Debug, PartialEq)]
pub(crate) struct LineFrag {
    /// Pieces are in inline/block coordinates; the enclosing fragment is physical.
    pub sideways: bool,
    pub atom_boxes: Vec<Piece>,
    pub band: [f32; 2],
    pub alignment_offset: f32,
    pub justification: f32,
    pub pieces: Vec<Piece>,
    pub contains_atomic_inline: bool,
    /// Inline boxes holding no content on this line (CSS 2 §10.8).
    pub empty_boxes: Vec<super::inline::EmptyInlineBox>,
    pub width: f32,
    pub height: f32,
    pub baseline: f32,
    pub ascent: f32,
    pub descent: f32,
    /// Whether this line ended at a forced break. Soft wraps are only
    /// canonical line-box boundaries; the terminal adapter may reflow them
    /// again after CSS pixels are quantized to display cells.
    pub forced: bool,
    /// The laid content of a line whose painted `pieces`/`atom_boxes`
    /// `text-overflow: ellipsis` replaced. CSS Overflow 3
    /// #ellipsing-details: ellipsing only affects rendering, so CSSOM
    /// geometry, scrollable overflow and layout read this instead.
    pub laid: Option<Box<LaidLine>>,
}

/// A line box's content as laid out, before ellipsing.
#[derive(Clone, Debug, PartialEq)]
pub(crate) struct LaidLine {
    pub pieces: Vec<Piece>,
    pub atom_boxes: Vec<Piece>,
}

impl LineFrag {
    /// The line's laid pieces: what layout and CSSOM View measure.
    pub(crate) fn laid_pieces(&self) -> &[Piece] {
        self.laid.as_ref().map_or(&self.pieces, |laid| &laid.pieces)
    }

    /// The line's laid atomic inline placeholders.
    pub(crate) fn laid_atom_boxes(&self) -> &[Piece] {
        self.laid
            .as_ref()
            .map_or(&self.atom_boxes, |laid| &laid.atom_boxes)
    }
}

/// Retain a completed fragment tree so graphical paint can be replayed against
/// updated computed styles without repeating box construction or flow layout.
/// Deferred positioned `Oof` placeholders must have
/// been resolved by the positioned post-pass; encountering one makes retained
/// repaint unavailable and preserves the ordinary full-layout fallback.
pub(super) fn retain_for_paint(fragment: &Frag) -> Option<Frag> {
    positioned_complete(fragment).then(|| fragment.clone())
}

pub(super) fn positioned_complete(fragment: &Frag) -> bool {
    !matches!(fragment.kind, FragKind::Oof(..)) && fragment.children.iter().all(positioned_complete)
}

type PhantomPositions = std::sync::Arc<Vec<(NodeId, [f32; 2])>>;

/// The painter-facing summary of a box's stacking/positioning style
/// (§9.9/Appendix E, css-position-3 §2.2, css-transforms-1 §3).
#[derive(Clone, Debug)]
pub(crate) struct PaintFlags {
    /// Positions of inline descendants on phantom lines, relative to
    /// this box. A scroll destination only. No line, hit area or ink.
    pub phantom_anchors: Option<PhantomPositions>,
    pub legend_gap: Option<Box<fieldset::LegendGap>>,
    pub position: Pos,
    pub overflow: [super::overflow::Overflow; 2],
    /// CSS Lists 3: an outside marker follows the list item's border box,
    /// rather than scrolling with that item's own contents.
    pub outside_marker: bool,
    /// Style source for a generated `::before`/`::after` fragment. Its
    /// geometry node remains `NO_NODE`, but it is not paint-anonymous.
    pub pseudo: Option<(NodeId, crate::dom::PseudoEl)>,
    /// CSS Containment 2 #skips-its-contents. This also records a generated
    /// box's own skip state, since it lacks a DOM identity of its own.
    pub skips_contents: bool,
    /// A positioned box (§9.3.2) — Appendix E step 8 when no real stacking
    /// context is formed (the z:auto pseudo-stacking-context).
    pub positioned: bool,
    /// Forms a stacking context, painted atomically at level
    /// `z.unwrap_or(0)`.
    pub sc: bool,
    pub has_clip_path: bool,
    /// Layout and paint containment stop descendant overflow at the
    /// principal box, independently of whether its ink is clipped.
    pub contains_overflow: bool,
    /// The inline generating the anonymous wrapper for an in-flow
    /// block split (CSS 2 §9.2.1.1). Only hit testing uses its identity.
    pub split_inline: NodeId,
    pub z: Option<i32>,
    /// Exact group opacity retained from the typed box snapshot.
    pub opacity: f32,
    pub filters: std::sync::Arc<[crate::render::CssFilter]>,
    /// A `backdrop-filter` other than `none` (Filter Effects 2).
    pub backdrop: bool,
    pub transform: Option<std::sync::Arc<super::transform::Transform>>,
    pub child_viewport: bool,
    /// Paints a background over the border box in display-list order.
    pub bg: bool,
    /// CSS UI 4 §3 outline decoration. Unlike `border`, this is paint-only and
    /// does not affect the fragment's used geometry.
    pub outline: Outline,
    /// Containing block for absolutely positioned descendants (§10.1:
    /// positioned; transforms-1 §3: any transform).
    pub cb_abs: bool,
    /// Containing block for FIXED descendants (transformed boxes only).
    pub cb_fixed: bool,
    /// A non-positioned float (§9.5): painted in Appendix E step 5 as its own
    /// pseudo-stacking-context (between in-flow block backgrounds and in-flow
    /// inline content). A float that is ALSO positioned or forms a stacking
    /// context rides the normal positioned/SC path instead, so this stays false
    /// for it (`build_floats` re-checks `sc`/`positioned`).
    pub float: bool,
    /// CSS 2.2 §17.6.2: in the collapsing border model the table resolves
    /// and paints this box's borders (CSS Tables 3
    /// #drawing-collapsed-borders-1 and #drawing-collapsed-borders-2), so
    /// paint draws none of its own. Set on the table and its cells.
    pub border_collapsed: bool,
    /// The zero-size fragment, last among a collapsed table's grid
    /// fragments, that paints the table's resolved borders over every cell
    /// background (CSS 2.2 Appendix E: "all table borders"); or a positioned
    /// cell, which repaints them over its own background.
    pub collapsed_borders: Option<std::sync::Arc<super::table::CollapsedRef>>,
    /// A multi-column container's column rules (css-multicol-1 #crs).
    pub column_rules: Option<std::sync::Arc<ColumnRules>>,
}

impl Default for PaintFlags {
    fn default() -> Self {
        Self {
            phantom_anchors: None,
            outside_marker: false,
            position: Pos::Static,
            overflow: [super::overflow::Overflow::Visible; 2],
            pseudo: None,
            skips_contents: false,
            positioned: false,
            sc: false,
            has_clip_path: false,
            contains_overflow: false,
            split_inline: NO_NODE,
            z: None,
            opacity: 1.0,
            filters: Default::default(),
            backdrop: false,
            transform: None,
            child_viewport: false,
            bg: false,
            outline: Outline::NONE,
            cb_abs: false,
            cb_fixed: false,
            float: false,
            border_collapsed: false,
            collapsed_borders: None,
            legend_gap: None,
            column_rules: None,
        }
    }
}

/// A table in the collapsing border model, whose borders its grid paints
/// (CSS Tables 3 #drawing-collapsed-borders-1).
fn collapsed_table(b: &BoxNode) -> bool {
    matches!(&b.content, Content::Table(table) if table.collapsed.is_some())
}

/// Derive the paint flags from a box style. `item` = the box is a flex/grid
/// item (a non-auto z-index then forms a stacking context even at
/// position:static — css-flexbox §4.3).
pub(super) fn paint_flags(s: &BoxStyle, item: bool) -> PaintFlags {
    PaintFlags {
        phantom_anchors: None,
        outside_marker: false,
        position: s.position,
        overflow: s.overflow,
        pseudo: s.pseudo,
        skips_contents: s.skips_contents,
        positioned: s.position.positioned(),
        sc: s.stacking_context(item),
        has_clip_path: s.has_clip_path,
        contains_overflow: s.contain_layout || s.contain_paint,
        split_inline: s.inline_context.unwrap_or(NO_NODE),
        z: s.z_index,
        opacity: s.opacity,
        filters: s.filters.clone(),
        backdrop: s.backdrop_filter,
        transform: s.transform.clone(),
        child_viewport: s.child_viewport,
        bg: s.bg,
        outline: s.outline,
        // CSS Containment 2: layout and paint containment establish both
        // positioning containing blocks.
        cb_abs: s.position.positioned()
            || s.has_transform
            || s.contain_layout
            || s.contain_paint
            || (s.filter_containing_block && (!s.filters.is_empty() || s.backdrop_filter)),
        cb_fixed: s.has_transform
            || s.contain_layout
            || s.contain_paint
            || (s.filter_containing_block && (!s.filters.is_empty() || s.backdrop_filter)),
        // Set on the laid float fragment by `lay_inlines`, not from style
        // (positioning wins over `float`, so the style bit alone is ambiguous).
        float: false,
        // Set on collapsed tables and their cells by table layout.
        border_collapsed: false,
        collapsed_borders: None,
        legend_gap: None,
        // Set on multi-column containers once their columns are laid.
        column_rules: None,
    }
}

impl Frag {
    pub(super) fn empty() -> Frag {
        Frag {
            flow: Default::default(),
            node: NO_NODE,
            x: 0.0,
            y: 0.0,
            w: 0.0,
            h: 0.0,
            border: [0.0; 4],
            css_size: None,
            content_size: None,
            content_offset: [0.0; 2],
            paint: PaintFlags::default(),
            clip: None,
            kind: FragKind::Block,
            children: Vec::new(),
        }
    }

    /// The lowest border-box bottom edge in this subtree (scrollable-extent
    /// contribution), CLIPPED. Content an ancestor clips away with
    /// `overflow: hidden|clip` is NOT part of the scrollable overflow region
    /// (CSS Overflow L3 §3.2), so each fragment contributes at most its own
    /// effective clip bottom — otherwise a deliberately-oversized clipped box
    /// (the 100000px `element-resize-detector` sensor, an off-screen sizing
    /// probe) would inflate the document to a giant blank scroll. `Frag.clip`
    /// is populated tree-wide by `resolve_oof` before this runs. `pub(crate)`
    /// because paint recomputes the document height after scroll-region
    /// extraction empties region frags.
    pub(crate) fn max_bottom(&self) -> f32 {
        let own = match self.clip {
            Some(c) => (self.y + self.h).min(c.y1),
            None => self.y + self.h,
        };
        self.children
            .iter()
            .map(Frag::max_bottom)
            .fold(own, f32::max)
    }
}

#[derive(Copy, Clone)]
struct ButtonContentBounds {
    x0: f32,
    y0: f32,
    x1: f32,
    y1: f32,
}

impl ButtonContentBounds {
    fn union(self, other: ButtonContentBounds) -> ButtonContentBounds {
        ButtonContentBounds {
            x0: self.x0.min(other.x0),
            y0: self.y0.min(other.y0),
            x1: self.x1.max(other.x1),
            y1: self.y1.max(other.y1),
        }
    }
}

/// The laid border-box bounds of content participating in HTML's anonymous
/// button content box. Out-of-flow placeholders do not contribute to the
/// anonymous box's in-flow size. For a line, use its actual inline boxes (not
/// the line's full alignment band), so an authored `text-align` offset is not
/// mistaken for content width and then applied a second time.
fn button_content_bounds(f: &Frag) -> Option<ButtonContentBounds> {
    if matches!(f.kind, FragKind::Oof(..)) {
        return None;
    }
    let mut bounds = match &f.kind {
        FragKind::Line(line) => {
            line.laid_pieces()
                .iter()
                .fold(None::<ButtonContentBounds>, |bounds, piece| {
                    let rect = ButtonContentBounds {
                        x0: f.x + piece.x,
                        y0: f.y + piece.y,
                        x1: f.x + piece.x + piece.box_width,
                        y1: f.y + piece.y + piece.box_height,
                    };
                    Some(match bounds {
                        Some(bounds) => bounds.union(rect),
                        None => rect,
                    })
                })
        }
        FragKind::Block | FragKind::TableCell(_) | FragKind::MathBar(_) => {
            Some(ButtonContentBounds {
                x0: f.x,
                y0: f.y,
                x1: f.x + f.w,
                y1: f.y + f.h,
            })
        }
        FragKind::Oof(..) | FragKind::Fixed(_) => None,
    };
    for child in &f.children {
        if let Some(rect) = button_content_bounds(child) {
            bounds = Some(match bounds {
                Some(bounds) => bounds.union(rect),
                None => rect,
            });
        }
    }
    bounds
}

/// A containing block's padding-box rectangle in absolute px (§10.1).
#[derive(Copy, Clone, Debug)]
struct CbRect {
    x: f32,
    y: f32,
    w: f32,
    h: f32,
}

/// An out-of-flow box's placeholder fragment at its static position
/// (`content_x + the IFC pen offset`, the line's y plus the relative offset
/// of the inline boxes around it).
fn oof_placeholder(m: OofMark<'_>, content_x: f32, y: f32) -> Frag {
    Frag {
        flow: Default::default(),
        node: NO_NODE,
        x: content_x + m.x_px,
        y: y + m.dy,
        w: 0.0,
        h: 0.0,
        border: [0.0; 4],
        css_size: None,
        content_size: None,
        content_offset: [0.0; 2],
        paint: PaintFlags::default(),
        clip: None,
        kind: FragKind::Oof(
            m.b.clone(),
            Box::new(OofStatic {
                ctx: m.ctx,
                flex: None,
                inline_cb: m.inline_cb,
            }),
        ),
        children: Vec::new(),
    }
}

/// The §8.3.1 margin strut + the descending cursor.
#[derive(Default)]
struct Cursor {
    y: f32,
    pos: f32,
    neg: f32,
    /// Every flush position, in order — a box whose top edge collapsed
    /// through to a descendant reads its border-top position from the first
    /// flush that happened inside it.
    flush_log: Vec<f32>,
    /// Flow positions of inline ELEMENTS (from the IFCs' entry marks) — the
    /// anchor positions of boxes that paint nothing (`<a name>`, empty ids).
    anchors: Vec<(NodeId, f32)>,
}

/// Pair horizontal positions from the IFC with the ordinary anchor
/// marks. Use the latter's final Y after alignment and positioning.
#[derive(Default)]
struct PhantomAnchors(Vec<(usize, f32)>);

impl PhantomAnchors {
    fn record(&mut self, cur: &mut Cursor, mark: super::inline::EntryMark, line_top: f32) {
        if let Some(x) = mark.empty_x {
            self.0.push((cur.anchors.len(), x));
        }
        cur.anchors.push((mark.node, line_top + mark.dy));
    }

    fn attach(self, frag: &mut Frag, anchors: &[(NodeId, f32)]) {
        if !self.0.is_empty() {
            let mut positions = Vec::with_capacity(self.0.len());
            for (index, x) in self.0 {
                let (node, y) = anchors[index];
                positions.push((node, [frag.content_offset[0] + x, y - frag.y]));
            }
            frag.paint.phantom_anchors = Some(std::sync::Arc::new(positions));
        }
    }
}

impl Cursor {
    fn margin(&mut self, m: f32) {
        if m >= 0.0 {
            self.pos = self.pos.max(m);
        } else {
            self.neg = self.neg.min(m);
        }
    }

    /// Where a flush NOW would land (§8.3.1: collapsed margin = max of the
    /// positives + min of the negatives).
    fn preview(&self) -> f32 {
        self.y + self.pos + self.neg
    }

    fn flush(&mut self) -> f32 {
        let y = self.preview();
        self.y = y;
        self.pos = 0.0;
        self.neg = 0.0;
        self.flush_log.push(y);
        y
    }
}

pub(crate) struct Flow<'a> {
    pub dom: &'a Dom,
    pub base: &'a Url,
    pub forms: &'a [Form],
    pub images: &'a ImageSizes,
    pub vp: Vp,
    /// Only full canonical transactions prepare the persistent cache's inputs.
    pub reuse: bool,
    /// The intrinsic-size memo: (element, is-min-mode, vertical inline
    /// axis) → content px. Pass-wide for nested intrinsic constraints.
    pub imemo: std::cell::RefCell<super::intrinsic::IntrinsicMemo>,
    /// Grid container → its USED track sizes in px `(columns, rows)`, recorded
    /// by `grid_content` as it lays each grid. This is the CSSOM "resolved
    /// value" `getComputedStyle` must report for `grid-template-columns`/`-rows`
    /// (the used track list, e.g. `320px 320px 320px` — NOT the declared
    /// `repeat(auto-fill, …)`). Populated by the layout pass; read by
    /// `measure_boxes_and_grid_tracks`.
    pub grid_tracks: std::cell::RefCell<GridTrackMap>,
    pub subgrid_rows: std::cell::RefCell<super::grid::SubgridAxis>,
    pub subgrid_columns: std::cell::RefCell<super::grid::SubgridAxis>,
    /// An outside list marker's ascent above its baseline, until the list
    /// item's first in-flow line box takes it (`lay_inlines`). Blink grows
    /// that line to hold a marker taller than its content, by the marker's
    /// ascent only; Gecko does so when the item's own content forms it.
    pub marker_line: std::cell::Cell<Option<f32>>,
}

/// Each grid container's used track sizes in px `(columns, rows)`, keyed by node
/// — the CSSOM resolved value for `grid-template-columns`/`-rows`.
pub(crate) type GridTrackMap = std::collections::HashMap<NodeId, (Vec<f32>, Vec<f32>)>;

/// The top and baseline of the first line box among `frags`.
fn first_line(frags: &[Frag]) -> Option<(f32, f32)> {
    let mut best: Option<(f32, f32)> = None;
    for f in frags {
        let line = match &f.kind {
            FragKind::Line(line) => Some((f.y, line.baseline)),
            FragKind::Block | FragKind::TableCell(_) => first_line(&f.children),
            FragKind::MathBar(_) => None,
            FragKind::Oof(..) | FragKind::Fixed(_) => None,
        };
        if let Some(line) = line
            && best.is_none_or(|best| line.0 < best.0)
        {
            best = Some(line);
        }
    }
    best
}

/// An outside list marker's line box, before it is placed.
struct MarkerLine {
    pieces: Vec<Piece>,
    w: f32,
    h: f32,
    baseline: f32,
}

/// Resolved horizontal geometry of one block box (§10.3.3/§10.4).
struct H {
    ml: f32,
    bp_l: f32,
    bp_r: f32,
    content_w: f32,
    /// The minimum content-box width after `min-width` resolution. A BFC root
    /// may become narrower beside a float, but never through its minimum.
    min_w: f32,
    /// `width:auto` boxes may use the narrower band beside an ancestor float;
    /// definite/intrinsic widths retain their used width and move below when
    /// that width does not fit.
    auto_w: bool,
}

/// An auto width's sizing through a preferred aspect ratio, in content-box
/// px (`Flow::ratio_auto_width`).
#[derive(Clone, Copy, Debug)]
pub(super) struct RatioWidth {
    /// css-sizing-4 #aspect-ratio-automatic: the width transferred from a
    /// definite height clamped by its min/max heights.
    pub preferred: Option<f32>,
    /// #aspect-ratio-size-transfers: a definite min/max height transferred
    /// to an indefinite (`auto`/`none`) min/max width; 0 and ∞ without one.
    pub min: f32,
    pub max: f32,
}

impl RatioWidth {
    /// Apply the transferred limits to an automatic width. The transferred
    /// maximum is floored by the transferred minimum; the box's definite
    /// min/max widths still apply afterwards, so neither transferred limit
    /// overrides them.
    pub fn constrain(self, width: f32) -> f32 {
        width.min(self.max).max(self.min)
    }
}

impl Flow<'_> {
    /// Lay the document: the root element against the initial containing
    /// block (the viewport). Returns the fragment tree, the in-flow bottom
    /// in px (paint finalizes the document height post-extraction), the flow
    /// positions of paint-less inline elements (anchor targets), and the laid
    /// `position:fixed` boxes (viewport coordinates — the pinned layer,
    /// painted separately), and boxes promoted to the document top layer.
    #[allow(clippy::type_complexity)]
    pub fn layout(
        &self,
        root: &BoxNode,
    ) -> (Frag, f32, Vec<(NodeId, f32)>, Vec<Frag>, Vec<TopFrag>) {
        let mut cur = Cursor::default();
        let inl = InlineStyle::root();
        // The block pass owns both root margins exactly once, including
        // negative margins. CSS Display #root seals its independent context;
        // pre-adding margins here both doubled them and failed to seal it.
        let cb_h = (self.vp.h > 0.0).then_some(self.vp.h);
        // The initial containing block establishes the document's block
        // formatting context; the root element's floats live here (§9.4.1).
        let mut root_fc = FloatCtx::new();
        let mut frag = self.block(root, 0.0, self.vp.w, cb_h, &mut cur, &inl, &mut root_fc);
        // The document's height includes trailing collapsed-out margins (the
        // scrollable extent a browser gives a body bottom margin).
        let flow_bottom = cur.flush();
        let mut anchors = std::mem::take(&mut cur.anchors);
        // The positioned post-pass: every out-of-flow placeholder resolves
        // against its containing block's FINAL geometry (§10.1 — all
        // translations already applied), fixed boxes peel off to the pinned
        // layer (§9.6.1: their containing block is the viewport).
        let icb = CbRect {
            x: 0.0,
            y: 0.0,
            w: self.vp.w,
            h: self.vp.h.max(0.0),
        };
        let mut fixed: Vec<Frag> = Vec::new();
        let mut top_layer: Vec<TopFrag> = Vec::new();
        self.resolve_oof(
            &mut frag,
            icb,
            None,
            icb,
            &mut anchors,
            &mut fixed,
            &mut top_layer,
            None,
            None,
            None,
        );
        // TRUST_FRAG_DIAG=1: dump the resolved fragment tree (tag/x/y/w/h/clip
        // per box) — the ground-truth diagnostic for "an element lays right
        // but paints wrong" (clip/cover/paint-order bugs). Pairs with the
        // `layout_dump` harness in http.rs.
        if std::env::var_os("TRUST_FRAG_DIAG").is_some() {
            fn dump(dom: &Dom, f: &Frag, depth: usize) {
                let tag = if f.node == NO_NODE {
                    "·".to_string()
                } else {
                    format!(
                        "{}#{}.{}",
                        dom.tag_name(f.node).unwrap_or("?"),
                        dom.attr(f.node, "id").unwrap_or(""),
                        dom.attr(f.node, "class")
                            .unwrap_or("")
                            .split_whitespace()
                            .next()
                            .unwrap_or("")
                    )
                };
                eprintln!(
                    "{:indent$}{tag} x={:.0} y={:.0} w={:.0} h={:.0} clip={:?} kind={}",
                    "",
                    f.x,
                    f.y,
                    f.w,
                    f.h,
                    f.clip.map(|c| (c.x0, c.x1, c.y0, c.y1)),
                    match &f.kind {
                        FragKind::Block | FragKind::TableCell(_) => "B",
                        FragKind::Line(_) => "L",
                        FragKind::MathBar(_) => "RULE",
                        FragKind::Oof(..) => "OOF",
                        FragKind::Fixed(_) => "FIXED",
                    },
                    indent = depth * 2
                );
                for c in &f.children {
                    dump(dom, c, depth + 1);
                }
            }
            dump(self.dom, &frag, 0);
        }
        let mut fi = 0;
        while fi < fixed.len() {
            // A fixed box's own subtree can hold more out-of-flow boxes
            // (its abspos children position against IT; nested fixed boxes
            // pin independently).
            let mut f = std::mem::replace(&mut fixed[fi], Frag::empty());
            self.resolve_oof(
                &mut f,
                icb,
                None,
                icb,
                &mut Vec::new(),
                &mut fixed,
                &mut top_layer,
                None,
                None,
                None,
            );
            fixed[fi] = f;
            fi += 1;
        }
        self.resolve_top_layer(&mut top_layer, 0, icb, None, &mut fixed, None);
        // Return the in-flow bottom (trailing collapsed margins included);
        // paint computes the final document height as `max_bottom ∪ flow_bottom`
        // AFTER scroll-region extraction has emptied any region frags (so an
        // extracted region contributes its reserved band height, not the full
        // height of its scrolled-away content).
        (frag, flow_bottom.max(0.0), anchors, fixed, top_layer)
    }

    /// Lay one block-level box. `cb_x`/`cb_w` are the containing block's
    /// content-box left edge and width; `cb_h` its definite content height
    /// when it has one (percentage-height basis, §10.5).
    /// Cache a normal-flow transaction only when its external float context
    /// is empty before and after layout. Preserve the complete cursor output,
    /// including margin flushes used by collapsing ancestors (CSS 2 §8.3.1).
    #[allow(clippy::too_many_arguments)]
    fn block(
        &self,
        b: &BoxNode,
        cb_x: f32,
        cb_w: f32,
        cb_h: Option<f32>,
        cur: &mut Cursor,
        parent_inl: &InlineStyle,
        fc: &mut FloatCtx,
    ) -> Frag {
        let _profile = super::diagnostics::enter(super::diagnostics::Op::Block);
        // A block holding a pending marker line lays it into its own first
        // line, which its cache key does not record.
        let reuse = self.reuse
            && b.node != NO_NODE
            && fc.is_empty()
            && !self.subgrid_rows.borrow().active()
            && !self.subgrid_columns.borrow().active()
            && self.marker_line.get().is_none();
        let request = super::memo::Request {
            node: b,
            parent: parent_inl,
            constraint: super::memo::Constraint::Block {
                x: cb_x,
                width: cb_w,
                height: cb_h,
                y: cur.y,
                positive_margin: cur.pos,
                negative_margin: cur.neg,
            },
        };
        if reuse && let Some(item) = self.dom.layout_cache.borrow_mut().item(&request) {
            let block = item.block.expect("block constraint has cursor output");
            cur.y = block.y;
            cur.pos = block.positive_margin;
            cur.neg = block.negative_margin;
            cur.flush_log.extend(block.flushes);
            cur.anchors.extend(item.anchors);
            self.grid_tracks.borrow_mut().extend(item.tracks);
            return item.fragment;
        }
        let (anchor_start, flush_start) = (cur.anchors.len(), cur.flush_log.len());
        let inputs = super::memo::ReadScope::new(self.dom, reuse);
        let fragment = self.block_uncached(b, cb_x, cb_w, cb_h, cur, parent_inl, fc, None);
        let inputs = inputs.finish();
        if reuse && fc.is_empty() {
            self.dom.layout_cache.borrow_mut().store_block(
                &request,
                &fragment,
                &cur.anchors[anchor_start..],
                &self.grid_tracks.borrow(),
                super::memo::BlockOutput {
                    y: cur.y,
                    positive_margin: cur.pos,
                    negative_margin: cur.neg,
                    flushes: cur.flush_log[flush_start..].to_vec(),
                },
                inputs,
            );
        }
        fragment
    }

    #[allow(clippy::too_many_arguments)]
    fn block_uncached(
        &self,
        b: &BoxNode,
        cb_x: f32,
        cb_w: f32,
        cb_h: Option<f32>,
        cur: &mut Cursor,
        parent_inl: &InlineStyle,
        fc: &mut FloatCtx,
        imposed_inline: Option<f32>,
    ) -> Frag {
        let _profile = super::diagnostics::enter(super::diagnostics::Op::BlockCompute);
        let s = &b.style;
        // Anchors recorded inside this box shift with its §9.4.3/transform
        // paint offset.
        let a0 = cur.anchors.len();
        let inl = InlineStyle::for_box(self.dom, b.node, s, parent_inl, self.base);
        // Anonymous boxes inherit the text properties of their parent
        // element (§9.2.1.1) — alignment/indent read from it; a generated
        // box's are its pseudo-element's own.
        let style_node = if b.node == NO_NODE { inl.node } else { b.node };
        let text = TextSource::of(&inl);
        // `h`/`x_border` are mutable because a table box shrinks to fit
        // (§17.5.2) and repositions within its band (§17.4 auto margins /
        // align) — its used content width and border-box left are known only
        // after the column algorithm runs, inside the `Content::Table` arm.
        let cb_rtl = parent_inl.node != NO_NODE
            && self
                .dom
                .computed_value_resolved(parent_inl.node, "direction")
                .as_deref()
                == Some("rtl");
        let mut h = self.horizontal(b, cb_w, cb_h, &inl, cb_rtl, cb_w);
        // CSS 2.1 §10.3.4 says a block-level replaced element's auto width is
        // resolved by the inline-replaced algorithm (§10.3.2), then its
        // margins are solved with the ordinary block equation. The generic
        // non-replaced `width:auto` path above fills the containing block;
        // applying it to `<img style="display:flex">` (a valid replaced
        // element display value) turns an intrinsic logo into a full-width
        // block and pushes following content out of the viewport.
        if s.width.is_auto()
            && let Some(replaced) = self.replaced_box(b, cb_w, cb_h)
        {
            let ml = s.margin[LEFT].resolve(Some(cb_w));
            let mr = s.margin[RIGHT].resolve(Some(cb_w));
            let free = cb_w - replaced.box_w - h.bp_l - h.bp_r;
            h.ml = match (s.margin[LEFT].is_auto(), s.margin[RIGHT].is_auto()) {
                (true, true) => (free / 2.0).max(0.0),
                (true, false) => (free - mr.unwrap_or(0.0)).max(0.0),
                _ => ml.unwrap_or(0.0),
            };
            h.content_w = replaced.box_w.max(0.0);
            h.auto_w = false;
        }
        let mut x_border = cb_x + h.ml;
        let bt = s.border[TOP] + self.pad(s, TOP, cb_w);
        let bb = s.border[BOTTOM] + self.pad(s, BOTTOM, cb_w);
        let mt = s.margin[TOP].resolve(Some(cb_w)).unwrap_or(0.0);
        let mb = s.margin[BOTTOM].resolve(Some(cb_w)).unwrap_or(0.0);
        cur.margin(mt);

        // `clear` (§9.5.2): drop the box past the floats it clears in the
        // ANCESTOR block formatting context (`fc`), before its own content.
        // Clearance lands the border-top at the cleared floats' bottom and
        // inhibits margin collapsing across it (the strut is discarded).
        if s.clear.any() {
            let ct = fc.clear_y(s.clear);
            if ct > cur.preview() {
                // CSS2 #collapsing-margins / #clearance: clearance separates
                // this child's top margin from its parent. Seal the preceding
                // margin strut before moving the child below the floats; the
                // parent's top must not follow the clearing child's bottom.
                cur.flush();
                cur.y = ct;
                cur.pos = 0.0;
                cur.neg = 0.0;
            }
        }

        // Does this box establish a NEW block formatting context (§9.4.1:
        // `overflow≠visible`, `display:flow-root`)? Then its floats are
        // contained here and don't intrude from the ancestor context; a fresh
        // context descends into its content. Flex/grid/table items and
        // out-of-flow boxes already lay through independent paths (`item_frag`)
        // with their own contexts.
        let own_bfc = self.establishes_bfc(b);
        let mut own_fc = FloatCtx::new();

        // CSS 2.2 §9.5: the border box of an in-flow BFC root, table, or
        // block-level replaced element must not overlap a preceding float's
        // margin box. Flexbox §3 and Grid §5.1 give their containers the
        // same independent-formatting-context exclusion. Prefer the adjacent
        // band (narrowing an auto-width box as CSS 2 explicitly permits); if
        // its used/minimum width cannot fit, place it below the floats.
        let avoids_floats = own_bfc
            || matches!(
                b.content,
                Content::Flex(_) | Content::Grid(_) | Content::Table(_) | Content::Atomic(_)
            );
        if avoids_floats && !fc.is_empty() {
            let top = cur.preview();
            let (float_l, float_r, float_bottom) = fc.exclusion_band(top);
            let stretch = [&s.width, &s.min_width, &s.max_width]
                .into_iter()
                .any(|value| matches!(value, Len::Stretch));
            if stretch {
                // CSS Sizing 3 #stretch-fit-sizing substitutes the space
                // available to line boxes for an independent block's inline
                // containing size. Keep percentages against the real CB.
                let left = cb_x.max(float_l);
                let right = (cb_x + cb_w).min(float_r);
                let available = (right - left).max(0.);
                let fitted = self.horizontal(b, cb_w, cb_h, &inl, cb_rtl, available);
                if fitted.bp_l + fitted.content_w + fitted.bp_r <= available + 0.01 {
                    h = fitted;
                    x_border = (left + h.ml).max(left);
                } else if float_bottom > top {
                    cur.y = float_bottom;
                    cur.pos = 0.;
                    cur.neg = 0.;
                }
            } else {
                let mr = s.margin[RIGHT].resolve(Some(cb_w)).unwrap_or(0.0);
                // CSS 2 §8.3/§9.5: exclude the actual float boxes, retaining
                // negative margins outside the CB on an unconstrained side.
                // An ended float leaves both limits unbounded.
                let left = (cb_x + h.ml).max(float_l);
                let right = (cb_x + cb_w - mr).min(float_r);
                let available_border = (right - left).max(0.0);
                let used_border = h.bp_l + h.content_w + h.bp_r;
                let min_border = h.bp_l + h.min_w + h.bp_r;
                if h.auto_w && available_border >= min_border {
                    x_border = left;
                    h.content_w = (available_border - h.bp_l - h.bp_r)
                        .max(h.min_w)
                        .min(h.content_w);
                } else if available_border >= used_border {
                    x_border = left.min(right - used_border).max(float_l);
                } else if float_bottom > top {
                    // CSS 2.2 §9.5 explicitly permits clearing the formatting-
                    // context root when there is insufficient adjacent space.
                    cur.y = float_bottom;
                    cur.pos = 0.0;
                    cur.neg = 0.0;
                    x_border = cb_x + h.ml;
                }
            }
        }
        let box_top = cur.preview();

        // Definite heights (content-box px). A percentage against an
        // indefinite CB height is auto (§10.5).
        let authored_h = imposed_inline
            .map(|size| (size - bt - bb).max(0.))
            .or_else(|| self.height_value(&s.height, b, bt, bb, cb_h, cb_w))
            .or_else(|| self.iframe_auto_height(b, s, bt, bb));
        // CSS Sizing 4 §§4.1–4.2: with an automatic block size and a
        // preferred aspect ratio, transfer the definite used inline size
        // through the ratio. A specified ratio uses the box selected by
        // `box-sizing`; layout stores content dimensions, so convert a
        // border-box result back to the content box before height layout.
        // A percentage height against an indefinite containing block height
        // behaves as auto (CSS 2 §10.5), so it takes the ratio too.
        let ratio_h = authored_h
            .is_none()
            .then(|| {
                s.aspect_ratio.map(|ratio| {
                    if s.border_box {
                        ((h.content_w + h.bp_l + h.bp_r) / ratio - bt - bb).max(0.0)
                    } else {
                        h.content_w / ratio
                    }
                })
            })
            .flatten();
        let spec_h = authored_h
            .or(ratio_h)
            .or_else(|| b.contained_intrinsic_height());
        let min_h = self
            .height_value(&s.min_height, b, bt, bb, cb_h, cb_w)
            .unwrap_or(0.0);
        let max_h = self
            .height_value(&s.max_height, b, bt, bb, cb_h, cb_w)
            .unwrap_or(f32::INFINITY);

        let legend = self.lay_legend(
            b,
            h.content_w,
            spec_h.map(|v| v.clamp(min_h, max_h.max(min_h))),
            cb_w,
            &inl,
        );
        let spill = legend.as_ref().map_or(0., |legend| legend.spill(TOP));
        if let Some(legend) = &legend {
            let left = legend.spill(LEFT);
            let right = legend.spill(RIGHT);
            h.bp_l += left;
            h.bp_r += right;
            h.content_w = (h.content_w - left - right).max(0.);
        }
        let content_x = x_border + h.bp_l;
        let bt = bt + spill;
        let spec_h = spec_h.map(|value| (value - spill).max(0.));
        let min_h = (min_h - spill).max(0.);
        let max_h = (max_h - spill).max(0.);

        // The definite content height children/replaced content resolve
        // percentages against (clamped — §10.5 wants the used basis).
        let ifc_cb_h = spec_h.map(|v| v.clamp(min_h, max_h.max(min_h)));
        // Quirks Mode: an auto-height block container hands its children a
        // percentage-height basis.
        let child_cb_h = ifc_cb_h
            .or_else(|| (b.node == NO_NODE).then_some(cb_h).flatten())
            .or_else(|| {
                spec_h
                    .is_none()
                    .then(|| self.quirks_percentage_basis(b, style_node, cb_h, mt + mb, bt + bb))
                    .flatten()
            });

        let mut column_rules = None;
        let mut y_border: Option<f32> = None;
        if bt > 0.0 || own_bfc {
            let yb = cur.flush();
            y_border = Some(yb);
            cur.y = yb + bt;
        }
        let content_top_of = |yb: f32| yb + bt;

        // ---- content ----
        // A multi-column container (css-multicol-1) lays its content once at the
        // column width and slices it into balanced columns. Only block
        // containers multicol; flex/grid/table with `column-*` are not multicol.
        let multicol = matches!(b.content, Content::Blocks(_) | Content::Inlines(_))
            .then(|| self.resolve_multicol(b.node, h.content_w))
            .flatten();

        // The float context this box's content lays against: a fresh one when
        // this box establishes a BFC (its floats stay contained), else the
        // ancestor's (so a float wraps content ACROSS sibling blocks — §9.5).
        let mut children: Vec<Frag> = Vec::new();
        let mut phantoms = PhantomAnchors::default();
        // The outside marker's line box joins the first line of an in-flow
        // block container's content, combined with an enclosing item's
        // still-pending one. Other content (flex, grid, tables, multicol,
        // vertical lines) keeps the marker on its own line, and an
        // independent formatting context keeps an enclosing item's marker out,
        // so it lays the same alone as a relayout boundary: CSS Lists 3
        // #list-style-position-outside leaves this interaction undefined.
        let flow_content = multicol.is_none()
            && match &b.content {
                Content::Blocks(_) => true,
                Content::Inlines(_) => !self.vertical_text(b),
                _ => false,
            };
        let outer_marker_line = self.marker_line.take().filter(|_| !own_bfc);
        let marker = (!b.marker_inside && (b.marker.is_some() || b.marker_image.is_some()))
            .then(|| self.marker_line_box(b.marker.as_deref(), b.marker_image.as_deref(), &inl));
        if flow_content {
            let own = marker.as_ref().map(|m| m.baseline);
            self.marker_line.set(match (outer_marker_line, own) {
                (Some(a), Some(b)) => Some(a.max(b)),
                (a, b) => a.or(b),
            });
        }
        // Where this item's own marker line box sits below its content top,
        // when it has to make one.
        let mut own_marker_line = None;
        let mut math_baseline = None;
        {
            let cfc: &mut FloatCtx = if own_bfc { &mut own_fc } else { fc };
            if let Some((n, col_w, gap_px)) = multicol {
                // The container establishes an independent formatting context;
                // its content flushes at the top edge like a flex/grid box.
                let yb = *y_border.get_or_insert_with(|| {
                    let yb = cur.flush();
                    cur.y = yb;
                    yb
                });
                cur.y = content_top_of(yb).max(cur.y);
                let top = cur.y;
                // css-multicol-1 #overflow-columns: a definite height (or a
                // max-height) constrains the column height.
                let limit = spec_h
                    .map(|h| h.clamp(min_h, max_h.max(min_h)))
                    .or_else(|| max_h.is_finite().then_some(max_h.max(min_h)));
                let mut laid =
                    self.lay_multicol(b, content_x, top, n, col_w, gap_px, ifc_cb_h, limit, &inl);
                column_rules = self.column_rules(b, &laid, content_x - x_border, top - yb);
                children.append(&mut laid.frags);
                cur.anchors.append(&mut laid.anchors);
                cur.y = top + laid.height;
            } else {
                match &b.content {
                    Content::Math(m) => {
                        let yb = *y_border.get_or_insert_with(|| {
                            let yb = cur.flush();
                            cur.y = yb;
                            yb
                        });
                        let top = content_top_of(yb).max(cur.y);
                        let result = self.math_layout(
                            b,
                            m,
                            &inl,
                            h.content_w,
                            child_cb_h,
                            [content_x, top],
                            None,
                        );
                        cur.y = top + result.height;
                        math_baseline = Some(top - yb + result.baseline);
                        cur.anchors.extend(result.anchors);
                        children.extend(result.children);
                        self.container_oof(b, &inl, content_x, top, &mut children);
                    }
                    // Ruby columns only occur inside the container's inline list.
                    Content::RubyColumn(_) => unreachable!("ruby column outside an inline context"),
                    // CSS Writing Modes 4 #dimension-mapping. Definite
                    // block sizes stack on the x axis in a vertical flow.
                    // The inline size equation and overconstraint use the
                    // containing block's direction on the y axis.
                    Content::Blocks(kids)
                        if s.vertical.is_some()
                            && spec_h.is_some()
                            && !kids.is_empty()
                            && kids.iter().all(|child| {
                                child.node != NO_NODE
                                    && !child.style.position.out_of_flow()
                                    && child.style.float.is_none()
                                    && (!child.style.width.is_auto() || self.vertical_text(child))
                            }) =>
                    {
                        let yb = *y_border.get_or_insert_with(|| cur.flush());
                        let top = content_top_of(yb);
                        let height = spec_h.unwrap().clamp(min_h, max_h.max(min_h));
                        let leftward = s.vertical == Some(true);
                        let upward = s.rtl
                            ^ (self
                                .dom
                                .computed_value(style_node, "writing-mode")
                                .as_deref()
                                == Some("sideways-lr"));
                        let mut edge = if leftward {
                            content_x + h.content_w
                        } else {
                            content_x
                        };
                        let mut end_margin = 0_f32;
                        for child in kids {
                            let cs = &child.style;
                            let (margin, auto) = self.margins_of(cs, height);
                            let (start, end) = if leftward {
                                (RIGHT, LEFT)
                            } else {
                                (LEFT, RIGHT)
                            };
                            let gap = margin[start].max(end_margin).max(0.)
                                + margin[start].min(end_margin).min(0.);
                            let mut flow = Cursor::default();
                            let mut floats = FloatCtx::default();
                            let mut frag = if cs.height.is_auto()
                                && !matches!(child.content, Content::Atomic(_))
                            {
                                // An auto inline size fills the available
                                // space. The imposed constraint is not a
                                // cached block-size request.
                                self.block_uncached(
                                    child,
                                    0.,
                                    h.content_w,
                                    Some(height),
                                    &mut flow,
                                    &inl,
                                    &mut floats,
                                    Some(height - margin[TOP] - margin[BOTTOM]),
                                )
                            } else {
                                self.block(
                                    child,
                                    0.,
                                    h.content_w,
                                    Some(height),
                                    &mut flow,
                                    &inl,
                                    &mut floats,
                                )
                            };
                            let x = if leftward {
                                edge - gap - frag.w
                            } else {
                                edge + gap
                            };
                            edge = if leftward { x } else { x + frag.w };
                            end_margin = margin[end];
                            let free = height - frag.h;
                            let y = top
                                + match (auto[TOP], auto[BOTTOM]) {
                                    (true, true) => free * 0.5,
                                    (true, false) => free - margin[BOTTOM],
                                    (false, true) => margin[TOP],
                                    _ if upward => free - margin[BOTTOM],
                                    _ => margin[TOP],
                                };
                            let (rx, ry) =
                                cs.paint_offset(h.content_w, Some(height), frag.w, frag.h);
                            let dx = x + rx - frag.x;
                            let dy = y + ry - frag.y;
                            Self::offset_frag(&mut frag, dx, dy);
                            cur.anchors
                                .extend(flow.anchors.into_iter().map(|(id, y)| (id, y + dy)));
                            children.push(frag);
                        }
                        cur.y = top + height;
                    }
                    Content::Blocks(kids) => {
                        // A formatting-context root's child margins do not
                        // collapse through its boundary (CSS 2.2 §8.3.1 /
                        // §9.4.1). Establish its top before the first child;
                        // that child's own margin is then applied inside it.
                        if own_bfc && !kids.is_empty() {
                            let yb = *y_border.get_or_insert_with(|| cur.flush());
                            cur.y = content_top_of(yb).max(cur.y);
                        }
                        let log = cur.flush_log.len();
                        for (index, k) in kids.iter().enumerate() {
                            // CSS 2 §8.3.1: while this box's top is unresolved,
                            // its top margin collapses with the first in-flow
                            // child's through an empty anonymous block holding
                            // only floats, so the box's content edge, where those
                            // floats are placed, lies below that child's margin
                            // too (as in Gecko and Blink). Once an earlier child
                            // has resolved that top, a float-only run instead
                            // sits where it would with a non-zero bottom border,
                            // above the next child's margin.
                            let unresolved = y_border.is_none() && cur.flush_log.len() == log;
                            let lookahead = (unresolved && float_only_run(k))
                                .then(|| {
                                    kids[index + 1..].iter().find(|next| !float_only_run(next))
                                })
                                .flatten()
                                .map(|next| self.margins_of(&next.style, h.content_w).0[TOP]);
                            let strut = (cur.pos, cur.neg, cur.flush_log.len());
                            if let Some(margin) = lookahead {
                                cur.margin(margin);
                            }
                            children.push(self.block(
                                k,
                                content_x,
                                h.content_w,
                                child_cb_h,
                                cur,
                                &inl,
                                cfc,
                            ));
                            if lookahead.is_some() && cur.flush_log.len() == strut.2 {
                                (cur.pos, cur.neg) = (strut.0, strut.1);
                            }
                        }
                        if y_border.is_none() && cur.flush_log.len() > log {
                            // Top margin collapsed through to a descendant: our
                            // border-top edge coincides with that first flush.
                            y_border = Some(cur.flush_log[log]);
                        }
                    }
                    Content::Inlines(_) if self.vertical_text(b) => {
                        let (lines, _, height) =
                            self.vertical_lines(b, ifc_cb_h, cb_h, &inl).unwrap();
                        let yb = *y_border.get_or_insert_with(|| cur.flush());
                        let top = content_top_of(yb).max(cur.y);
                        children.extend(self.vertical_fragments(
                            lines,
                            content_x,
                            top,
                            h.content_w,
                            s.vertical == Some(true),
                        ));
                        cur.y = top + height;
                    }
                    Content::Inlines(inls) => {
                        // Floats are placed at the position the first line box would
                        // land (the collapsed-margin landing point); the IFC lays
                        // line boxes shortened beside them.
                        let content_top_y = cur.preview();
                        let marker = (b.marker_inside).then_some(b.marker.as_deref()).flatten();
                        let marker_image = (b.marker_inside)
                            .then_some(b.marker_image.as_deref())
                            .flatten();
                        let laid = self.lay_inlines(
                            inls,
                            content_x,
                            content_top_y,
                            h.content_w,
                            child_cb_h,
                            block_align(self.dom, text),
                            self.indent_px(text, h.content_w),
                            marker,
                            marker_image,
                            &inl,
                            cfc,
                            b.style.line_clamp,
                            bb - s.border[BOTTOM],
                        );
                        let InlineLaid {
                            lines,
                            marks,
                            oofs,
                            float_frags,
                            float_anchors,
                            atom_frags,
                        } = laid;
                        cur.anchors.extend(float_anchors);
                        if !lines.is_empty() {
                            let yb = *y_border.get_or_insert_with(|| {
                                let yb = cur.flush();
                                cur.y = yb; // bt == 0 on this path
                                yb
                            });
                            cur.y = content_top_of(yb).max(cur.y);
                            let n = lines.len();
                            self.emit_lines(lines, content_x, cur, &mut children);
                            let first = children.len() - n;
                            let end_y = cur.y;
                            let line_y = |idx: usize, children: &[Frag]| {
                                if idx < n {
                                    children[first + idx].y
                                } else {
                                    end_y
                                }
                            };
                            for mark in marks {
                                let y = line_y(mark.line, &children);
                                phantoms.record(cur, mark, y);
                            }
                            for m in oofs {
                                let y = line_y(m.line, &children);
                                children.push(oof_placeholder(m, content_x, y));
                            }
                        } else {
                            // No line boxes: the elements still sit at this flow
                            // position (where the box self-collapses to).
                            let y = cur.preview();
                            for mark in marks {
                                phantoms.record(cur, mark, y);
                            }
                            for m in oofs {
                                children.push(oof_placeholder(m, content_x, y));
                            }
                        }
                        // Floats sit at their placed positions regardless of whether
                        // any line box was produced (a float-only block collapses,
                        // but still places its float).
                        children.extend(float_frags);
                        // Atomic inline boxes' content fragments, positioned on
                        // their line spots.
                        children.extend(atom_frags);
                    }
                    Content::Flex(items) => {
                        // A flex container establishes an independent formatting
                        // context: child margins never escape it, so an occupied
                        // container flushes at its top edge like an IFC does; an
                        // empty one self-collapses like an empty block.
                        if !items.is_empty() || !b.oof.is_empty() {
                            let yb = *y_border.get_or_insert_with(|| {
                                let yb = cur.flush();
                                cur.y = yb;
                                yb
                            });
                            cur.y = content_top_of(yb).max(cur.y);
                            let top = cur.y;
                            if !items.is_empty() {
                                let (frags, fh) = self.flex_content(
                                    b,
                                    items,
                                    content_x,
                                    top,
                                    h.content_w,
                                    ifc_cb_h,
                                    (min_h, max_h),
                                    &inl,
                                    &mut cur.anchors,
                                );
                                children.extend(frags);
                                cur.y += fh;
                            }
                            self.container_oof(b, &inl, content_x, top, &mut children);
                        }
                    }
                    Content::Grid(items) => {
                        // A grid container establishes an independent formatting
                        // context, exactly like the flex arm above.
                        if !items.is_empty() || !b.oof.is_empty() {
                            let yb = *y_border.get_or_insert_with(|| {
                                let yb = cur.flush();
                                cur.y = yb;
                                yb
                            });
                            cur.y = content_top_of(yb).max(cur.y);
                            let top = cur.y;
                            if !items.is_empty() {
                                let (frags, gh) = self.grid_content(
                                    b,
                                    items,
                                    content_x,
                                    top,
                                    h.content_w,
                                    ifc_cb_h,
                                    min_h,
                                    &inl,
                                    &mut cur.anchors,
                                );
                                children.extend(frags);
                                cur.y += gh;
                            }
                            self.container_oof(b, &inl, content_x, top, &mut children);
                        } else {
                            // An EMPTY grid still self-collapses (lays nothing),
                            // but a browser sizes its template tracks — and a
                            // virtualized feed reads `getComputedStyle().grid-
                            // template-columns` to count columns BEFORE it has
                            // any items. Record the resolved tracks (side effect
                            // only; frags/height discarded, cursor untouched).
                            let _ = self.grid_content(
                                b,
                                items,
                                content_x,
                                cur.preview(),
                                h.content_w,
                                ifc_cb_h,
                                min_h,
                                &inl,
                                &mut Vec::new(),
                            );
                        }
                    }
                    Content::Table(tb) => {
                        // A table establishes an independent formatting context (like
                        // flex/grid): it flushes at its top edge when occupied and
                        // self-collapses when empty.
                        let occupied = tb.ncols > 0
                            || !tb.top_captions.is_empty()
                            || !tb.bottom_captions.is_empty();
                        if occupied {
                            let yb = *y_border.get_or_insert_with(|| {
                                let yb = cur.flush();
                                cur.y = yb;
                                yb
                            });
                            cur.y = content_top_of(yb).max(cur.y);
                            // §17.5.2: a definite width fills the band; an auto (or
                            // min/max-content) width shrinks to fit and repositions
                            // by §17.4 auto margins / align context. The table's width
                            // is its CSS `width` (already resolved into `h.content_w`),
                            // else the HTML `width` attribute (HTML §15.3.13 — not a
                            // CSS property, so `BoxStyle` never saw it), else auto.
                            // HTML Rendering #tables-2 makes a table `box-sizing:
                            // border-box`, so the attribute width includes the
                            // table's own border and padding, as a CSS width does.
                            let content = |width: f32| {
                                if s.border_box {
                                    (width - h.bp_l - h.bp_r).max(1.0)
                                } else {
                                    width.max(1.0)
                                }
                            };
                            let (avail_w, width) = if s.width.resolve(Some(cb_w)).is_some() {
                                (h.content_w, TableWidth::Specified)
                            } else {
                                match super::tree::declared_track_width(self.dom, b.node) {
                                    Some(super::tree::ColSpec::Px(px)) => {
                                        (content(px), TableWidth::Specified)
                                    }
                                    Some(super::tree::ColSpec::Pct(p)) => {
                                        (content(p * cb_w), TableWidth::Specified)
                                    }
                                    None => (h.content_w, TableWidth::Auto),
                                }
                            };
                            let cols = self.table_columns(tb, b, avail_w, width, &inl);
                            // Position a table narrower than its band (§17.4 auto
                            // margins / align). A CSS-definite width already centered
                            // via §10.3.3 auto margins in `horizontal` (its band ==
                            // `h.content_w` == the width, so this is a no-op there).
                            let lead = self.table_lead(b.node, cols.table_w, h.content_w);
                            self.table_contents(
                                tb,
                                &cols,
                                (content_x + lead, s.border),
                                ifc_cb_h,
                                None,
                                cur,
                                &inl,
                                &mut children,
                            );
                            // Enclose the (possibly shrunk + shifted) table.
                            x_border += lead;
                            h.content_w = cols.table_w;
                        }
                    }
                    Content::Atomic(atom) => {
                        // A block-level replaced box: size through the same replaced
                        // sizing the IFC uses, then place per §10.3.4 (auto margins
                        // center a definite-width replaced box).
                        let mut ifc = Ifc::new(
                            self.dom,
                            self.base,
                            self.images,
                            self.forms,
                            self.vp,
                            h.content_w,
                            ifc_cb_h,
                            block_align(self.dom, text),
                            0.0,
                            None,
                            &[],
                        );
                        // css-sizing-3 #box-sizing and CSS 2 §10.2/§10.5: the
                        // image's own percentages and border-box lengths
                        // resolve against its containing block, as the auto
                        // width above did, not against its content box.
                        ifc.set_replaced_containing_block(cb_w, cb_h);
                        ifc.block_atom_content(
                            atom,
                            &inl,
                            s.contained_intrinsic_height().is_some(),
                        );
                        let (lines, _, _, _, _) = ifc.finish();
                        if !lines.is_empty() {
                            let yb = *y_border.get_or_insert_with(|| {
                                let yb = cur.flush();
                                cur.y = yb;
                                yb
                            });
                            cur.y = content_top_of(yb).max(cur.y);
                            // §10.3.4: auto left/right margins center the box. The
                            // line's pen-based width is the box extent — a painted
                            // `contain` item can be narrower than its box.
                            let box_w = lines.iter().map(|l| l.width).fold(0.0f32, f32::max);
                            let free = (h.content_w - box_w).max(0.0);
                            let off = match (s.margin[LEFT].is_auto(), s.margin[RIGHT].is_auto()) {
                                (true, true) => free / 2.0,
                                (true, false) => free,
                                _ => 0.0,
                            };
                            self.emit_lines(lines, content_x + off, cur, &mut children);
                        }
                    }
                }
            } // end multicol else
        } // end cfc borrow
        // A marker line that no line box took, when this content has no line
        // at all, gives an item's own marker a line box at its content top,
        // holding an enclosing item's marker too: an empty <li> is one line
        // tall in Gecko and Blink, and Blink seats an outer marker on it.
        // Without an own marker, it stays pending for later content.
        if flow_content
            && let Some(ascent) = self.marker_line.take()
            && first_line(&children).is_none()
        {
            match &marker {
                Some(marker) => {
                    let yb = *y_border.get_or_insert_with(|| {
                        let yb = cur.flush();
                        cur.y = yb;
                        yb
                    });
                    let line_ascent = ascent.max(marker.baseline);
                    own_marker_line = Some(line_ascent - marker.baseline);
                    cur.y = cur
                        .y
                        .max(content_top_of(yb) + line_ascent + marker.h - marker.baseline);
                }
                None => self.marker_line.set(outer_marker_line),
            }
        }

        // A generated clearing pseudo-element participates as the final
        // in-flow child. The live serializer bakes this signal because the
        // app-side layout parse no longer has the originating stylesheet.
        // Emulate its `clear` operation, rather than turning the parent into a
        // BFC: a clearfix contains descendant floats but does not isolate the
        // parent from floats in its surrounding formatting context.
        if b.node != NO_NODE && self.dom.has_clearing_pseudo(b.node) {
            let clear_fc = if own_bfc { &own_fc } else { &*fc };
            let ct = clear_fc.clear_y(super::float::Clear {
                left: true,
                right: true,
            });
            if ct > cur.preview() {
                y_border.get_or_insert(box_top);
                cur.y = ct;
                cur.pos = 0.0;
                cur.neg = 0.0;
            }
        }

        // Contain floats (§9.5): a BFC-establishing, auto-height box grows to
        // enclose the lowest float bottom in its own context (the ubiquitous
        // `overflow:hidden`/`flow-root` clearfix). A definite height overflows.
        if own_bfc && s.line_clamp.is_none() && spec_h.is_none() && !own_fc.is_empty() {
            let fb = own_fc.bottom();
            if fb > cur.preview() {
                cur.y = fb;
                cur.pos = 0.0;
                cur.neg = 0.0;
                // CSS 2 #root-height increases the bottom edge; it must
                // preserve the original top even when only floats exist.
                // Moving that top to the float bottom produced a zero-height
                // clipping box around otherwise correctly positioned floats.
                y_border.get_or_insert(box_top);
            }
        }

        if let Some(max_lines) = s.line_clamp
            && let Some(bottom) = super::clamp::apply(
                &mut children,
                max_lines,
                content_top_of(y_border.unwrap_or(box_top)),
                self.dom,
                self.base,
                &inl,
            )
        {
            cur.y = bottom;
            cur.pos = 0.0;
            cur.neg = 0.0;
        }
        if super::text_overflow::applies(s) {
            let rtl = super::style::right_to_left(self.dom, text);
            let scroll = self.ellipsis_scroll(b.node, s);
            super::text_overflow::apply(&mut children, &inl, rtl, scroll);
        }

        // ---- the ::marker (outside position) ----
        if let Some(marker) = marker {
            let x = (content_x - marker.w).max(0.0);
            let marker = self.marker_frag(marker, x, &children, y_border, bt, own_marker_line);
            // CSS Lists 3 §3.1 defines ::marker as the list item's first
            // child, before ::before and principal content. Preserve that
            // painting order too. At the terminal boundary a sub-cell marker
            // separator can quantize onto the content's first cell; painting
            // the real first child first lets the later content own that cell
            // instead of losing its leading character.
            children.insert(0, marker);
        }

        // CSS Box Alignment 3 #distribution-block: the block's contents as a
        // unit, floats included (an alignment-establishing block contains
        // them as an independent formatting context).
        let content_align = self.content_align(b);
        let content_extent = content_align.map(|_| {
            let mut bottom = cur.preview();
            if !own_fc.is_empty() {
                bottom = bottom.max(own_fc.bottom());
            }
            bottom - content_top_of(y_border.unwrap_or(box_top))
        });

        // ---- bottom edge / used height (§10.6.3, §10.7, §8.3.1) ----
        let frag_h;
        let y_final;
        match spec_h {
            Some(h0) => {
                let mut hc = h0.clamp(min_h, max_h.max(min_h));
                let yb = match y_border {
                    Some(yb) => yb,
                    None if hc == 0.0 && bt == 0.0 && bb == 0.0 => {
                        // Zero definite height with no border/padding still
                        // self-collapses (§8.3.1's "zero computed height").
                        let yb = cur.preview();
                        cur.margin(mb);
                        return self.finish_frag(
                            b,
                            x_border,
                            yb,
                            &h,
                            0.0,
                            children,
                            (cb_w, cb_h),
                            cur,
                            a0,
                        );
                    }
                    None => cur.flush(),
                };
                // CSS 2 §17.5.3: a table's height is only a minimum; it is
                // as tall as its rows and captions need.
                if matches!(b.content, Content::Table(_)) {
                    hc = hc.max(cur.y - content_top_of(yb));
                }
                // Children's trailing margins stay inside a definite-height
                // box (no collapse-through; nothing paints in them).
                cur.pos = 0.0;
                cur.neg = 0.0;
                frag_h = bt + hc + bb;
                y_final = yb;
                cur.y = yb + frag_h;
                cur.margin(mb);
            }
            None => {
                if bb > 0.0 || own_bfc {
                    // Bottom border/padding separate: trailing child margins
                    // resolve inside the box.
                    let content_bottom = cur.flush();
                    let yb = y_border.unwrap_or(content_bottom);
                    let hc = (content_bottom - content_top_of(yb))
                        .max(0.0)
                        .clamp(min_h, max_h.max(min_h));
                    frag_h = bt + hc + bb;
                    y_final = yb;
                    cur.y = content_top_of(yb) + hc + bb;
                    cur.margin(mb);
                } else {
                    match y_border {
                        Some(yb) => {
                            // Bottom margin adjoins the last child's
                            // (height:auto, no separation): the strut keeps
                            // the trailing margins and gains ours.
                            let content_bottom = cur.y;
                            let tentative = (content_bottom - content_top_of(yb)).max(0.0);
                            let hc = tentative.clamp(min_h, max_h.max(min_h));
                            frag_h = bt + hc;
                            y_final = yb;
                            // §8.3.1 lets only a zero min-height collapse
                            // through. max-height takes over as the computed
                            // height only when the tentative height exceeds
                            // it (§10.7), so a max-height the content fits
                            // under leaves the height auto and the margins
                            // adjoining (damian-96's 70px header).
                            if min_h > 0.0 || hc < tentative {
                                // A clamp made the height definite-ish: the
                                // box ends at its clamped edge.
                                cur.y = content_top_of(yb) + hc;
                                cur.pos = 0.0;
                                cur.neg = 0.0;
                            }
                            cur.margin(mb);
                        }
                        None => {
                            // Fully self-collapsing: position = the strut's
                            // current landing point (§8.3.1), then our bottom
                            // margin joins the same strut.
                            if min_h > 0.0 {
                                // min-height keeps the box open (§8.3.1's
                                // self-collapse requires min-height 0).
                                let yb = cur.flush();
                                cur.y = yb + min_h;
                                cur.margin(mb);
                                return self.finish_frag(
                                    b,
                                    x_border,
                                    yb,
                                    &h,
                                    min_h,
                                    children,
                                    (cb_w, cb_h),
                                    cur,
                                    a0,
                                );
                            }
                            frag_h = 0.0;
                            y_final = cur.preview();
                            cur.margin(mb);
                        }
                    }
                }
            }
        }
        if let (Some(align), Some(extent)) = (content_align, content_extent) {
            let offset = align.offset((frag_h - bt - bb).max(0.0) - extent);
            Self::offset_contents(&mut children, &mut cur.anchors[a0..], offset);
        }
        self.center_button_content(
            b,
            &mut children,
            x_border + h.bp_l,
            y_final + bt,
            h.content_w,
            (frag_h - bt - bb).max(0.0),
            &mut cur.anchors[a0..],
        );
        let mut frag = self.finish_frag(
            b,
            x_border,
            y_final,
            &h,
            frag_h,
            children,
            (cb_w, cb_h),
            cur,
            a0,
        );
        frag.flow.baseline = math_baseline;
        frag.paint.column_rules = column_rules;
        phantoms.attach(&mut frag, &cur.anchors);
        if let Some(legend) = legend {
            frag.content_offset[1] += spill;
            frag.content_size = Some([h.content_w, (frag_h - bt - bb).max(0.)]);
            if !s.border_box
                && let Some(css) = &mut frag.css_size
            {
                css[0] += legend.spill(LEFT) + legend.spill(RIGHT);
            }
            legend.attach(&mut frag, &mut cur.anchors);
        }
        frag
    }

    /// Lay a table's contents down from `cur` (CSS 2.2 §17.4): its top
    /// captions, the grid at `grid_x` (the content-box left edge of a table
    /// whose used border widths are `border`), then its bottom captions. A
    /// table establishes an independent formatting context, so its
    /// captions' floats stay contained here. Each caption is a block box at
    /// the table's used width. CSS Tables 3
    /// #drawing-table-backgrounds-and-borders puts captions outside the
    /// grid's border: a collapsed table's borders straddle its outer grid
    /// lines (CSS 2.2 §17.6.2), so there a caption spans the border box and
    /// the grid's half border lies between it and the grid. Separated tables
    /// keep their captions inside the border.
    #[allow(clippy::too_many_arguments)]
    fn table_contents(
        &self,
        tb: &super::tree::TableBox,
        cols: &super::table::TableCols,
        (grid_x, border): (f32, [f32; 4]),
        cb_h: Option<f32>,
        grid_limits: Option<[f32; 2]>,
        cur: &mut Cursor,
        inl: &InlineStyle,
        children: &mut Vec<Frag>,
    ) {
        let edges = if tb.collapsed.is_some() {
            border
        } else {
            [0.0; 4]
        };
        let cap_x = grid_x - edges[LEFT];
        let cap_w = (cols.table_w + edges[LEFT] + edges[RIGHT]).max(1.0);
        let mut tfc = FloatCtx::new();
        let top = if tb.top_captions.is_empty() {
            0.0
        } else {
            edges[TOP]
        };
        let content_top = cur.y;
        cur.y -= top;
        for cap in &tb.top_captions {
            children.push(self.block(cap, cap_x, cap_w, cb_h, cur, inl, &mut tfc));
        }
        let grid_top = cur.flush() + top;
        let bottom = if tb.bottom_captions.is_empty() {
            0.0
        } else {
            edges[BOTTOM]
        };
        if let (Some([min_grid, max_grid]), Some(wrapper_height)) = (grid_limits, cb_h) {
            // Flexbox 1 #flex-items: captions occupy part of the distance
            // from the assigned wrapper edge to the grid's content edge.
            // Lay out bottom captions once at the provisional grid bottom,
            // then place them below the actual rows after height distribution.
            let mut after_grid = Cursor {
                y: grid_top + bottom,
                ..Default::default()
            };
            let mut captions = Vec::with_capacity(tb.bottom_captions.len());
            for cap in &tb.bottom_captions {
                captions.push(self.block(cap, cap_x, cap_w, cb_h, &mut after_grid, inl, &mut tfc));
            }
            let end = after_grid.flush() - bottom;
            let grid_height = (wrapper_height - (end - content_top)).clamp(min_grid, max_grid);
            let (frags, gh) = self.table_grid(
                tb,
                cols,
                grid_x,
                grid_top,
                Some(grid_height),
                inl,
                &mut cur.anchors,
            );
            let gh = if tb.nrows == 0 || tb.ncols == 0 {
                grid_height
            } else {
                gh
            };
            children.extend(frags);
            Self::offset_contents(&mut captions, &mut after_grid.anchors, gh);
            children.extend(captions);
            cur.anchors.extend(after_grid.anchors);
            cur.y = end + gh;
            return;
        }
        let (frags, gh) = self.table_grid(tb, cols, grid_x, grid_top, cb_h, inl, &mut cur.anchors);
        children.extend(frags);
        cur.y = grid_top + gh;
        cur.y += bottom;
        for cap in &tb.bottom_captions {
            children.push(self.block(cap, cap_x, cap_w, cb_h, cur, inl, &mut tfc));
        }
        if bottom > 0.0 {
            // The table's bottom border edge is below its last caption.
            cur.y = cur.flush() - bottom;
        }
    }

    /// Finish a block-level box's fragment: record its used geometry and
    /// paint flags, then apply its paint-time offset — §9.4.3 relative
    /// positioning and the transform translation — to the whole subtree
    /// (following boxes are unaffected: the cursor is never touched).
    /// `a0` = the anchor high-water mark at the box's entry, so anchors
    /// recorded inside it ride along.
    #[allow(clippy::too_many_arguments)]
    fn finish_frag(
        &self,
        b: &BoxNode,
        x: f32,
        y: f32,
        h: &H,
        frag_h: f32,
        children: Vec<Frag>,
        cb: (f32, Option<f32>),
        cur: &mut Cursor,
        a0: usize,
    ) -> Frag {
        let border_box_width = h.bp_l + h.content_w + h.bp_r;
        let vertical_edges = b.style.border[TOP]
            + self.pad(&b.style, TOP, cb.0)
            + b.style.border[BOTTOM]
            + self.pad(&b.style, BOTTOM, cb.0);
        let mut frag = Frag {
            flow: super::clamp::FlowInfo {
                clamp_container: b.style.line_clamp.is_some(),
                independent: self.establishes_bfc(b)
                    || matches!(
                        b.content,
                        Content::Flex(_)
                            | Content::Grid(_)
                            | Content::Table(_)
                            | Content::Atomic(_)
                    ),
                auto_height: b.style.height.is_auto().then(|| {
                    [
                        self.height_px(&b.style.min_height, &b.style, 0.0, vertical_edges, cb.1)
                            .unwrap_or(0.0),
                        self.height_px(&b.style.max_height, &b.style, 0.0, vertical_edges, cb.1)
                            .unwrap_or(f32::INFINITY),
                    ]
                }),
                margin: self.margins_of(&b.style, cb.0).0,
                ..Default::default()
            },
            node: b.node,
            x,
            y,
            w: border_box_width,
            h: frag_h,
            border: b.style.border,
            css_size: Some(if b.style.border_box {
                [border_box_width, frag_h]
            } else {
                [h.content_w, (frag_h - vertical_edges).max(0.0)]
            }),
            content_size: Some([h.content_w, (frag_h - vertical_edges).max(0.0)]),
            content_offset: [h.bp_l, b.style.border[TOP] + self.pad(&b.style, TOP, cb.0)],
            paint: PaintFlags {
                border_collapsed: collapsed_table(b),
                ..paint_flags(&b.style, false)
            },
            clip: None,
            kind: FragKind::Block,
            children,
        };
        let (dx, dy) = self.paint_offset(&b.style, cb.0, cb.1, &mut frag);
        frag.flow.offset_y = dy;
        if dx != 0.0 || dy != 0.0 {
            Self::offset_frag(&mut frag, dx, dy);
            for a in &mut cur.anchors[a0..] {
                a.1 += dy;
            }
        }
        frag
    }

    /// The layout offset of a box: §9.4.3 relative positioning. CSS transforms
    /// are retained separately in paint state. Sticky offsets are scroll-driven and
    /// contribute zero at the initial scroll position (css-position-3 §3.4).
    ///
    /// Every element box is placed through here against its containing block
    /// (`cb_w` × `cb_h`), the basis it also resolved its margin and padding
    /// percentages against; its fragment records that basis for the used
    /// values CSSOM #resolved-values exposes.
    pub(super) fn paint_offset(
        &self,
        s: &BoxStyle,
        cb_w: f32,
        cb_h: Option<f32>,
        frag: &mut Frag,
    ) -> (f32, f32) {
        frag.flow.used.cb = [cb_w, cb_h.unwrap_or(f32::NAN)];
        s.paint_offset(cb_w, cb_h, frag.w, frag.h)
    }

    /// Placeholders for a flex/grid container's out-of-flow children. Their
    /// static-position rectangle is the container's content box (css-flexbox
    /// §4.1 / css-grid §9.1). A flex child aligns in it as the sole flex item
    /// would (`FlexStatic`); a grid child keeps the rectangle's start corner
    /// (its justify-self/align-self alignment is not done).
    fn container_oof(&self, b: &BoxNode, inl: &InlineStyle, x: f32, y: f32, out: &mut Vec<Frag>) {
        if b.oof.is_empty() {
            return;
        }
        let items = match &b.content {
            Content::Flex(items) | Content::Grid(items) => items,
            Content::Math(m) => &m.children,
            _ => return,
        };
        // CSS Flexbox #abspos-items / CSS2 Appendix E: removing a child
        // from layout must preserve its place in painting order. In particular
        // ::before precedes the items, rather than becoming a foreground layer.
        let mut source_indices =
            rustc_hash::FxHashMap::<_, std::collections::VecDeque<usize>>::default();
        for (index, item) in items.iter().enumerate() {
            source_indices
                .entry((item.node, item.style.pseudo))
                .or_default()
                .push_back(index);
        }
        let mut ordered: Vec<_> = out
            .drain(..)
            .enumerate()
            .map(|(fallback, frag)| {
                let index = source_indices
                    .get_mut(&(frag.node, frag.paint.pseudo))
                    .and_then(|indices| indices.pop_front())
                    .unwrap_or(fallback);
                (
                    self.order_of(frag.node, frag.paint.pseudo),
                    index * 2 + 1,
                    frag,
                )
            })
            .collect();
        let flex = matches!(b.content, Content::Flex(_)).then(|| {
            container_style(
                self.dom,
                b.node,
                super::Units::used(self.dom, b.node),
                self.vp,
            )
        });
        for (index, ob) in &b.oof {
            let align = flex.as_ref().map(|fs| {
                let flip = |justify| match justify {
                    Justify::Start | Justify::Between => Justify::End,
                    Justify::End | Justify::SafeEnd => Justify::Start,
                    other => other,
                };
                let main = if fs.reverse {
                    flip(fs.justify)
                } else {
                    fs.justify
                };
                let cross = match fs.item_alignment(self.dom, ob.node, ob.style.pseudo) {
                    AlignItem::Center => Justify::Center,
                    AlignItem::End => Justify::End,
                    AlignItem::SafeCenter => Justify::SafeCenter,
                    AlignItem::SafeEnd => Justify::SafeEnd,
                    AlignItem::Start
                    | AlignItem::SafeStart
                    | AlignItem::Stretch
                    | AlignItem::Baseline => Justify::Start,
                };
                let cross = if fs.wrap_reverse { flip(cross) } else { cross };
                if fs.row {
                    FlexStatic { x: main, y: cross }
                } else {
                    FlexStatic { x: cross, y: main }
                }
            });
            ordered.push((
                0,
                index * 2,
                Frag {
                    flow: Default::default(),
                    node: NO_NODE,
                    x,
                    y,
                    w: 0.0,
                    h: 0.0,
                    border: [0.0; 4],
                    css_size: None,
                    content_size: None,
                    content_offset: [0.0; 2],
                    paint: PaintFlags::default(),
                    clip: None,
                    kind: FragKind::Oof(
                        ob.clone(),
                        Box::new(OofStatic {
                            ctx: inl.clone(),
                            flex: align,
                            inline_cb: None,
                        }),
                    ),
                    children: Vec::new(),
                },
            ));
        }
        ordered.sort_by_key(|(order, index, _)| (*order, *index));
        out.extend(ordered.into_iter().map(|(_, _, frag)| frag));
    }

    /// Turn finished line boxes into Line fragments at `x`, advancing the
    /// cursor by each line's height (line boxes pack — no margins between).
    /// CSS Writing Modes 4 #text-orientation and #orthogonal-flows.
    /// Shape sideways-script text in logical coordinates, then map its line
    /// boxes to physical coordinates before measurement or either painter.
    /// Upright glyphs, replaced content and nested formatting contexts need
    /// vertical shaping/layout of their own and must not be rotated as text.
    pub(super) fn vertical_text(&self, b: &BoxNode) -> bool {
        fn text_only(inls: &[Inline], sideways: bool) -> bool {
            inls.iter().all(|inline| match inline {
                Inline::Text(text, _) => {
                    sideways
                        || text
                            .chars()
                            .all(|c| c <= '\u{052f}' || ('\u{2000}'..='\u{206f}').contains(&c))
                }
                Inline::Br(_) | Inline::Opportunity => true,
                Inline::Box { kids, .. } => text_only(kids, sideways),
                _ => false,
            })
        }
        b.style.vertical.is_some()
            && b.style.sideways_text.is_some_and(|sideways| matches!(&b.content, Content::Inlines(inls) if text_only(inls, sideways)))
    }

    pub(super) fn vertical_lines(
        &self,
        b: &BoxNode,
        height: Option<f32>,
        available: Option<f32>,
        parent: &InlineStyle,
    ) -> Option<(Vec<LineOut>, f32, f32)> {
        if !self.vertical_text(b) {
            return None;
        }
        let Content::Inlines(inls) = &b.content else {
            return None;
        };
        let inl = parent;
        let height = height.or_else(|| b.style.height.resolve(available));
        // #orthogonal-auto / #auto-multicol: short auto-sized orthogonal
        // contents shrink to their max-content inline size. The initial
        // containing block supplies the fallback for an indefinite height.
        let cap = height.or(available).unwrap_or(self.vp.h).max(0.);
        let probe = |width, align| {
            let mut ifc = Ifc::new(
                self.dom,
                self.base,
                self.images,
                self.forms,
                self.vp,
                width,
                None,
                align,
                self.indent_px(TextSource::of(inl), width),
                None,
                &[],
            );
            ifc.mark_sideways();
            ifc.run(inls, inl);
            ifc.finish().0
        };
        let lines = if height.is_some() {
            probe(cap, block_align(self.dom, TextSource::of(inl)))
        } else {
            let max_lines = probe(10_000_000., super::style::Align2::Left);
            let max = max_lines.iter().map(|line| line.width).fold(0., f32::max);
            probe(max.min(cap), block_align(self.dom, TextSource::of(inl)))
        };
        let block = lines.iter().map(|line| line.gap_before + line.height).sum();
        let inline =
            height.unwrap_or_else(|| lines.iter().map(|line| line.width).fold(0., f32::max));
        Some((lines, block, inline))
    }

    fn vertical_fragments(
        &self,
        lines: Vec<LineOut>,
        x: f32,
        y: f32,
        width: f32,
        right_to_left: bool,
    ) -> Vec<Frag> {
        let mut fragments = Vec::new();
        self.emit_lines(lines, 0., &mut Cursor::default(), &mut fragments);
        for f in &mut fragments {
            let block = f.y;
            let (inline, thickness) = (f.w, f.h);
            f.x = x + if right_to_left {
                width - block - thickness
            } else {
                block
            };
            f.y = y;
            f.w = thickness;
            f.h = inline;
            if let FragKind::Line(line) = &mut f.kind {
                let line = std::sync::Arc::make_mut(line);
                line.sideways = true;
                line.width = thickness;
                line.height = inline;
            }
        }
        fragments
    }

    fn emit_lines(&self, lines: Vec<LineOut>, x: f32, cur: &mut Cursor, out: &mut Vec<Frag>) {
        use crate::render::selection::LineStart;
        let mut start = LineStart::Block;
        for mut line in lines {
            // The logically first text of each line records how the line
            // began, which copying a selection turns into a space or a
            // line break.
            if let Some(piece) = line
                .pieces
                .iter_mut()
                .filter(|piece| !piece.sources.is_empty())
                .min_by_key(|piece| piece.bidi_pos)
            {
                piece.line_start = start;
            }
            start = if line.forced {
                LineStart::Forced
            } else {
                LineStart::Soft
            };
            cur.y += line.gap_before;
            let hpx = line.height;
            let line_frag = LineFrag {
                sideways: false,
                atom_boxes: line.atom_boxes,
                band: [line.left, line.right],
                alignment_offset: line.alignment_offset,
                justification: line.justification,
                pieces: line.pieces,
                contains_atomic_inline: line.contains_atomic_inline,
                empty_boxes: line.empty_boxes,
                width: line.width,
                height: line.height,
                baseline: line.baseline,
                ascent: line.ascent,
                descent: line.descent,
                forced: line.forced,
                laid: None,
            };
            out.push(Frag {
                flow: Default::default(),
                node: NO_NODE,
                x,
                y: cur.y,
                w: line.width,
                h: hpx,
                border: [0.0; 4],
                css_size: None,
                content_size: None,
                content_offset: [0.0; 2],
                paint: PaintFlags::default(),
                clip: None,
                kind: FragKind::Line(line_frag.into()),
                children: Vec::new(),
            });
            cur.y += hpx;
        }
    }

    /// The line box of an outside `::marker`: its pieces, width, height and
    /// baseline, measured before the list item's content so that the item's
    /// first line can make room for it.
    fn marker_line_box(
        &self,
        marker: Option<&str>,
        marker_image: Option<&str>,
        inl: &InlineStyle,
    ) -> MarkerLine {
        // CSS Lists 3 #marker-properties: the marker's own text style.
        let marker_style = inl.marker(self.dom);
        let inl: &InlineStyle = &marker_style;
        if let Some(source) = marker_image {
            // CSS Lists 3 §3.2 represents a list-style-image marker as an
            // anonymous inline replaced element followed by one U+0020. Until
            // the image has natural dimensions it is one em square; the image
            // decode pass triggers a later layout with them. Both sit on one
            // baseline, the image's bottom edge on it.
            let (width, height) =
                super::inline::marker_image_size(self.dom, self.images, source, inl.font_size);
            let space = crate::text::shape(" ", &inl.text_style());
            let baseline = height.max(space.baseline);
            let descent = space.line_height - space.baseline;
            let mut image = Piece::boxed(
                InlineItem {
                    text: String::new(),
                    terminal_text: None,
                    kind: crate::layout2::ItemKind::Image,
                    graphical_image: None,
                    image: Some(source.to_string()),
                    emph: Emphasis::default(),
                    style_node: inl.node,
                    pseudo: inl.pseudo,
                    node: NO_NODE,
                    link: None,
                    crop: false,
                    pixelated: false,
                    invisible: inl.invisible,
                },
                width,
                height,
                0.0,
                0.0,
                width,
                height,
            );
            image.y = baseline - height;
            let mut space_piece = Piece::shaped(
                InlineItem {
                    text: " ".to_string(),
                    terminal_text: None,
                    kind: crate::layout2::ItemKind::Text,
                    graphical_image: None,
                    image: None,
                    emph: inl.emph,
                    style_node: inl.node,
                    pseudo: inl.pseudo,
                    node: NO_NODE,
                    link: None,
                    crop: false,
                    pixelated: false,
                    invisible: inl.invisible,
                },
                space.clone(),
            );
            space_piece.x = width;
            space_piece.y = baseline - space.baseline;
            MarkerLine {
                pieces: vec![image, space_piece],
                w: width + space.advance,
                h: (baseline + descent).max(height),
                baseline,
            }
        } else {
            let marker = marker.unwrap_or_default();
            let shaped = crate::text::shape(marker, &inl.text_style());
            let (w, h, baseline) = (shaped.advance, shaped.line_height, shaped.baseline);
            let piece = Piece::shaped(
                InlineItem {
                    text: marker.to_string(),
                    terminal_text: None,
                    kind: crate::layout2::ItemKind::Text,
                    graphical_image: None,
                    image: None,
                    emph: inl.emph,
                    style_node: inl.node,
                    pseudo: inl.pseudo,
                    node: NO_NODE,
                    link: None,
                    crop: false,
                    pixelated: false,
                    invisible: inl.invisible,
                },
                shaped,
            );
            MarkerLine {
                pieces: vec![piece],
                w,
                h,
                baseline,
            }
        }
    }

    /// The outside `::marker` of a list item at `x`: right-aligned against
    /// the content edge, on the first line box (CSS Lists — the marker sits in
    /// the gutter the UA list padding provides).
    fn marker_frag(
        &self,
        marker: MarkerLine,
        x: f32,
        children: &[Frag],
        y_border: Option<f32>,
        bt: f32,
        own_line: Option<f32>,
    ) -> Frag {
        let MarkerLine {
            mut pieces,
            w,
            mut h,
            mut baseline,
        } = marker;
        // The marker shares the first line's baseline; that line grew to
        // hold it (`marker_line`). Content that took no marker line (a
        // table or flex box first) keeps the marker from rising above it.
        // A line box of its own spans the item's content top, where an
        // enclosing item's marker on the same line aligns with it.
        let y = match first_line(children) {
            Some((top, line_baseline)) => top + (line_baseline - baseline).max(0.0),
            None => {
                let offset = own_line.unwrap_or(0.0);
                for piece in &mut pieces {
                    piece.y += offset;
                }
                h += offset;
                baseline += offset;
                y_border.map_or(0.0, |yb| yb + bt)
            }
        };
        Frag {
            flow: Default::default(),
            node: NO_NODE,
            x,
            y,
            w,
            h,
            border: [0.0; 4],
            css_size: None,
            content_size: None,
            content_offset: [0.0; 2],
            paint: PaintFlags {
                outside_marker: true,
                ..PaintFlags::default()
            },
            clip: None,
            kind: FragKind::Line(
                LineFrag {
                    sideways: false,
                    atom_boxes: Vec::new(),
                    band: [0.0, w],
                    alignment_offset: 0.0,
                    justification: 0.0,
                    pieces,
                    contains_atomic_inline: false,
                    empty_boxes: Vec::new(),
                    width: w,
                    height: h,
                    baseline,
                    ascent: baseline,
                    descent: (h - baseline).max(0.0),
                    forced: false,
                    laid: None,
                }
                .into(),
            ),
            children: Vec::new(),
        }
    }

    /// §10.3.3 + §10.4: the used horizontal geometry of a block-level,
    /// non-replaced box in normal flow. `b`/`inl` feed the intrinsic-size
    /// query for the css-sizing-3 keywords (`width: min-content`/
    /// `max-content`/`fit-content`), which name the CONTENT size directly —
    /// box-sizing does not apply to them (§5.2.2).
    fn horizontal(
        &self,
        b: &BoxNode,
        cb_w: f32,
        cb_h: Option<f32>,
        inl: &InlineStyle,
        cb_rtl: bool,
        available_w: f32,
    ) -> H {
        let s = &b.style;
        let bp_l = s.border[LEFT] + self.pad(s, LEFT, cb_w);
        let bp_r = s.border[RIGHT] + self.pad(s, RIGHT, cb_w);
        let bp = bp_l + bp_r;
        // A declared width, content-box px (box-sizing adjusts).
        let intrinsic = |l: &Len| {
            super::stretch::content_size(
                self.dom,
                b.node,
                s,
                l,
                0,
                Some(available_w),
                Some(cb_w),
                bp,
            )
            .or_else(|| self.intrinsic_width_value(l, b, Some(cb_w), inl))
        };
        let spec = |l: &Len| {
            intrinsic(l).or_else(|| {
                l.resolve(Some(cb_w)).map(|w| {
                    if s.border_box {
                        (w - bp).max(0.0)
                    } else {
                        w.max(0.0)
                    }
                })
            })
        };
        let min_w = spec(&s.min_width).unwrap_or(0.0);
        let max_w = match &s.max_width {
            Len::None => f32::INFINITY,
            l => spec(l).unwrap_or(f32::INFINITY),
        };
        // WHATWG HTML Rendering §15.2/15.3.3: `<center>` and legacy
        // `align` hints additionally align qualifying over-constrained
        // descendant blocks by changing the margin that CSS 2.1 §10.3.3
        // would otherwise force. Floats and out-of-flow boxes do not use that
        // normal-flow block equation.
        let legacy_align = (s.float.is_none() && !s.position.out_of_flow())
            .then(|| legacy_descendant_align(self.dom, b.node))
            .flatten();
        // §10.3.3 for one candidate width; returns (ml, content_w).
        let solve = |w: Option<f32>| -> (f32, f32) {
            let ml = s.margin[LEFT].resolve(Some(cb_w));
            let mr = s.margin[RIGHT].resolve(Some(cb_w));
            match w {
                None => {
                    // width:auto — auto margins become 0 and the width fills.
                    let ml = ml.unwrap_or(0.0);
                    let mr = mr.unwrap_or(0.0);
                    (ml, (available_w - ml - mr - bp).max(0.0))
                }
                Some(w) => {
                    let free = available_w - w - bp;
                    // CSS 2.2 #blockwidth: negative free space first makes
                    // auto margins zero, then the containing block's (not
                    // the child's) direction selects the discarded margin.
                    let overfull = free < ml.unwrap_or(0.) + mr.unwrap_or(0.);
                    let ml_auto = s.margin[LEFT].is_auto() && !overfull;
                    let mr_auto = s.margin[RIGHT].is_auto() && !overfull;
                    let mut ml = match (ml_auto, mr_auto) {
                        (true, true) => free / 2.0,
                        (true, false) => free - mr.unwrap_or(0.0),
                        (false, false)
                            if cb_rtl && s.float.is_none() && !s.position.out_of_flow() =>
                        {
                            free - mr.unwrap_or(0.)
                        }
                        _ => ml.unwrap_or(0.0),
                    };
                    if !ml_auto && !mr_auto {
                        // A positive remainder is the case where the normal
                        // ltr block equation forces margin-right to a greater
                        // used value. Split or transfer only that remainder;
                        // authored non-auto margins remain intact.
                        let remainder = free - ml - mr.unwrap_or(0.0);
                        if remainder > 0.0 {
                            ml += match legacy_align {
                                Some(super::style::Align2::Center) => remainder / 2.0,
                                Some(super::style::Align2::Right) => remainder,
                                _ => 0.0,
                            };
                        }
                    }
                    (ml, w)
                }
            }
        };
        let width =
            spec(&s.width).or_else(|| self.vertical_lines(b, None, cb_h, inl).map(|(_, w, _)| w));
        // CSS Sizing 4 #aspect-ratio-automatic: like a block-level replaced
        // element's (CSS 2 §10.3.4 → §10.3.2), the auto width of a box with
        // a preferred ratio and a definite height is that height through the
        // ratio, not the containing block's width. Otherwise the stretched
        // width still obeys the min/max heights transferred through the
        // ratio (#aspect-ratio-size-transfers).
        let ratio = width
            .is_none()
            .then(|| {
                let bt = s.border[TOP] + self.pad(s, TOP, cb_w);
                let bb = s.border[BOTTOM] + self.pad(s, BOTTOM, cb_w);
                self.ratio_auto_width(b, bp, bt, bb, cb_w, cb_h)
            })
            .flatten();
        let ratio_width = ratio.and_then(|ratio| {
            ratio.preferred.map(|w| {
                ratio.constrain(w.max(self.ratio_auto_minimum(b, inl).min(max_w).min(ratio.max)))
            })
        });
        // HTML Rendering #button-layout supplies the fit-content inline size
        // for buttons whose automatic width has no definite ratio transfer.
        let width = width.or(ratio_width).or_else(|| {
            (s.width.is_auto() && b.node != NO_NODE && self.dom.tag_name(b.node) == Some("button"))
                .then(|| self.intrinsic_width_value(&Len::FitContent, b, Some(cb_w), inl))
                .flatten()
        });
        let (ml, w) = solve(width);
        let (ml, w) = match ratio {
            Some(ratio) if ratio_width.is_none() && ratio.constrain(w) != w => {
                solve(Some(ratio.constrain(w)))
            }
            _ => (ml, w),
        };
        let (ml, w) = if w > max_w {
            solve(Some(max_w))
        } else {
            (ml, w)
        };
        let (ml, w) = if w < min_w {
            solve(Some(min_w))
        } else {
            (ml, w)
        };
        H {
            ml,
            bp_l,
            bp_r,
            content_w: w,
            min_w,
            auto_w: s.width.is_auto() && ratio_width.is_none(),
        }
    }

    /// One padding side in px (percentages against the CB WIDTH — §8.4, both
    /// axes; that spec sentence is the whole "aspect-spacer idiom").
    pub(super) fn pad(&self, s: &BoxStyle, side: usize, cb_w: f32) -> f32 {
        s.padding[side].resolve(Some(cb_w)).unwrap_or(0.0).max(0.0)
    }

    /// A height-family property as content-box px, `None` when indefinite
    /// (`auto`, or a percentage against an indefinite CB height — §10.5).
    pub(super) fn height_px(
        &self,
        l: &Len,
        s: &BoxStyle,
        bt: f32,
        bb: f32,
        cb_h: Option<f32>,
    ) -> Option<f32> {
        let v = l.resolve(cb_h)?;
        Some(if s.border_box {
            (v - bt - bb).max(0.0)
        } else {
            v.max(0.0)
        })
    }

    /// CSS Sizing 3 #stretch-fit-sizing uses the margin box even when
    /// box-sizing is content-box; ordinary heights retain their box-sizing.
    pub(super) fn height_value(
        &self,
        value: &Len,
        b: &BoxNode,
        bt: f32,
        bb: f32,
        cb_h: Option<f32>,
        cb_w: f32,
    ) -> Option<f32> {
        if matches!(
            value,
            Len::MinContent | Len::MaxContent | Len::FitContent | Len::FitContentLimit(_)
        ) && let Some(height) = b
            .contained_intrinsic_height()
            .or_else(|| self.vertical_inline_value(value, b, cb_h, bt + bb))
        {
            return Some(height);
        }
        super::stretch::content_size(
            self.dom,
            b.node,
            &b.style,
            value,
            1,
            cb_h,
            Some(cb_w),
            bt + bb,
        )
        .or_else(|| self.height_px(value, &b.style, bt, bb, cb_h))
    }

    /// CSS Sizing 4 #aspect-ratio-automatic: a box with a preferred aspect
    /// ratio computes its automatic inline size like a replaced element with
    /// that natural ratio and no natural size (CSS 2 §10.3.2, which floats
    /// and inline-blocks reach through §10.3.6 and §10.3.10): a definite
    /// height, once its min/max heights clamp it (the used height, as in
    /// §10.4's table), transfers through the ratio in the box `box-sizing`
    /// selects. #aspect-ratio-size-transfers also carries definite min/max
    /// heights to an indefinite min/max width. `None` when the width is not
    /// auto or there is no ratio. Replaced content keeps its own
    /// natural-ratio sizing, and tables their own width algorithm.
    /// The used size of an `img`-kind replaced box against containing block
    /// (`cb_w`, `cb_h`): CSS 2 §10.3.2's inline-replaced algorithm, which also
    /// sizes block-level replaced elements (§10.3.4) and the stacking-context
    /// wrapper an inline one gets (it is not an inline-block).
    fn replaced_box(
        &self,
        b: &BoxNode,
        cb_w: f32,
        cb_h: Option<f32>,
    ) -> Option<super::replaced::Replaced> {
        let Content::Atomic(Atom {
            kind:
                AtomKind::Img {
                    url,
                    density,
                    dimension_source,
                    ..
                },
            ..
        }) = &b.content
        else {
            return None;
        };
        let natural = crate::responsive_image::density_corrected_size(
            url.as_deref()
                .and_then(|url| super::memo::image_size(self.dom, self.images, url)),
            *density,
        );
        super::replaced::size(
            self.dom,
            b.node,
            super::replaced::ImageInput {
                density: *density,
                dimension_source: *dimension_source,
                natural,
                url: url.as_deref(),
            },
            Some(cb_w),
            cb_h,
            self.vp,
        )
    }

    pub(super) fn ratio_auto_width(
        &self,
        b: &BoxNode,
        bp_h: f32,
        bt: f32,
        bb: f32,
        cb_w: f32,
        cb_h: Option<f32>,
    ) -> Option<RatioWidth> {
        let s = &b.style;
        let ratio = s
            .aspect_ratio
            .filter(|ratio| ratio.is_finite() && *ratio > 0.0)?;
        if !s.width.is_auto() || matches!(b.content, Content::Atomic(_) | Content::Table(_)) {
            return None;
        }
        let width = |height: f32| {
            if s.border_box {
                ((height + bt + bb) * ratio - bp_h).max(0.0)
            } else {
                height * ratio
            }
        };
        let min_h = self.height_value(&s.min_height, b, bt, bb, cb_h, cb_w);
        let max_h = self
            .height_value(&s.max_height, b, bt, bb, cb_h, cb_w)
            .map(|max| max.max(min_h.unwrap_or(0.0)));
        let min = min_h.filter(|_| s.min_width.is_auto()).map_or(0.0, width);
        let max = max_h
            .filter(|_| matches!(s.max_width, Len::None))
            .map_or(f32::INFINITY, width)
            .max(min);
        Some(RatioWidth {
            preferred: self
                .height_value(&s.height, b, bt, bb, cb_h, cb_w)
                .map(|height| {
                    width(height.clamp(min_h.unwrap_or(0.0), max_h.unwrap_or(f32::INFINITY)))
                }),
            min,
            max,
        })
    }

    /// The automatic content-box width of a box with a preferred aspect
    /// ratio, before its own min/max widths: the ratio-transferred width,
    /// at least its automatic minimum (#aspect-ratio-minimum) capped by the
    /// maximum, else `fallback` (its shrink-to-fit width), within the
    /// transferred limits. `fallback` alone without a ratio.
    #[allow(clippy::too_many_arguments)]
    pub(super) fn ratio_or_auto_width(
        &self,
        b: &BoxNode,
        edges: [f32; 3],
        cb_w: f32,
        cb_h: Option<f32>,
        max_w: f32,
        inl: &InlineStyle,
        fallback: impl FnOnce() -> f32,
    ) -> f32 {
        let [bp_h, bt, bb] = edges;
        let Some(ratio) = self.ratio_auto_width(b, bp_h, bt, bb, cb_w, cb_h) else {
            return fallback();
        };
        ratio.constrain(match ratio.preferred {
            Some(width) => width.max(self.ratio_auto_minimum(b, inl).min(max_w).min(ratio.max)),
            None => fallback(),
        })
    }

    /// css-sizing-4 #aspect-ratio-minimum: with `min-width: auto`, a
    /// ratio-sized box that is not a scroll container in the inline axis is
    /// at least its min-content width (the caller caps it by the maximum).
    pub(super) fn ratio_auto_minimum(&self, b: &BoxNode, inl: &InlineStyle) -> f32 {
        if b.style.min_width.is_auto() && !b.style.overflow[0].scrollable() {
            self.intrinsic_w(b, super::intrinsic::IMode::Min, inl)
        } else {
            0.0
        }
    }

    /// CSS Sizing 3 §§3.2.1 and 5.1: a percentage block size against an
    /// indefinite containing block behaves as `auto`; an iframe is a replaced
    /// element without natural dimensions, so its missing block dimension uses
    /// the 150px max-content fallback. (`tree::frame` has already supplied the
    /// same default when the computed value itself is `auto`.)
    fn iframe_auto_height(&self, b: &BoxNode, s: &BoxStyle, bt: f32, bb: f32) -> Option<f32> {
        (b.node != NO_NODE
            && (self.dom.is_child_viewport(b.node)
                || super::tree::embedded_representation(self.dom, b.node)
                    == Some(super::tree::Embedded::Replaced)))
        .then(|| {
            s.contained_intrinsic_height().or_else(|| {
                let height = 150. * self.dom.effective_zoom(b.node) as f32;
                self.height_px(&Len::px(height), s, bt, bb, Some(height))
            })
        })
        .flatten()
    }

    /// Whether `node`'s own Document (a frame's, not the top-level page's)
    /// is in quirks mode.
    pub(super) fn in_quirks_document(&self, node: NodeId) -> bool {
        node != NO_NODE
            && self.dom.owner_document(node).is_some_and(|document| {
                self.dom.document_mode(document) == html5ever::tree_builder::QuirksMode::Quirks
            })
    }

    /// Quirks Mode #the-percentage-height-calculation-quirk: in a quirks
    /// document an auto-height block container is skipped when its children
    /// resolve percentage heights, so they inherit its own basis. A table
    /// cell or an absolutely positioned box ends the walk. The root and body
    /// contribute the sizes that #the-html-element-fills-the-viewport-quirk
    /// and #the-body-element-fills-the-html-element-quirk give them: the
    /// viewport less margins, borders and padding. Like Gecko, those fills
    /// only feed this percentage basis; the boxes keep their content height.
    fn quirks_percentage_basis(
        &self,
        b: &BoxNode,
        style_node: NodeId,
        cb_h: Option<f32>,
        margins: f32,
        edges: f32,
    ) -> Option<f32> {
        let s = &b.style;
        if style_node == NO_NODE
            || !s.height.is_auto()
            || s.position.out_of_flow()
            || !matches!(b.content, Content::Blocks(_) | Content::Inlines(_))
            || !self.in_quirks_document(style_node)
        {
            return None;
        }
        if b.node == NO_NODE {
            return cb_h;
        }
        let fills = match self.dom.tag_name(b.node) {
            Some("html") => self.dom.is_document_element(b.node),
            // HTML #the-body-element-2: the root html element's first body
            // or frameset child.
            Some("body")
                if s.float.is_none()
                    && s.vertical != Some(true)
                    && !self
                        .dom
                        .effective_display(b.node)
                        .is_some_and(|display| display.starts_with("inline")) =>
            {
                self.dom
                    .node(b.node)
                    .parent
                    .filter(|&root| {
                        self.dom.tag_name(root) == Some("html")
                            && self.dom.is_document_element(root)
                    })
                    .is_some_and(|root| {
                        self.dom.child_iter(root).find(|&child| {
                            matches!(self.dom.tag_name(child), Some("body" | "frameset"))
                        }) == Some(b.node)
                    })
            }
            _ => {
                if self.dom.effective_display(b.node).as_deref() == Some("table-cell") {
                    return None;
                }
                false
            }
        };
        if fills {
            cb_h.map(|available| (available - margins - edges).max(0.0))
        } else {
            cb_h
        }
    }

    /// `text-indent` in px for a box's IFC (inherited; percentages against
    /// the box's own content width — CSS Text §6.2).
    pub(crate) fn indent_px(&self, source: super::style::TextSource, content_w: f32) -> f32 {
        source
            .text_indent(self.dom)
            .and_then(|v| Len::parse(&v, source.units(self.dom), self.vp))
            .and_then(|l| l.resolve(Some(content_w)))
            .unwrap_or(0.0)
    }
}

/// One flex item mid-algorithm: prepared numbers, then the laid fragment
/// and its final placement (content-relative until the single translation
/// at the end).
struct FItem<'t> {
    /// A collapsed flex item in the second #algo-visibility round.
    collapsed: bool,
    b: &'t BoxNode,
    /// Resolved margins TRBL (`auto` → 0 — §9.5/§9.6 hand autos their
    /// share separately) and the auto flags.
    m: [f32; 4],
    auto: [bool; 4],
    bp_main: f32,
    /// Border + padding in the cross axis. Flex stretch determines a used
    /// BORDER-box cross size; `item_frag` consumes a CONTENT-box size.
    bp_cross: f32,
    align: AlignItem,
    /// The item's definite content height, when its `height` resolves
    /// (row: the cross size; column: the specified-size suggestion).
    def_h: Option<f32>,
    /// The cross-size property is `auto` (stretch eligibility).
    cross_auto: bool,
    /// The imposed content width for a column item awaiting its definite main size.
    deferred_width: Option<f32>,
    frag: Option<Frag>,
    anchors: Vec<(NodeId, f32)>,
    border_x: f32,
    border_y: f32,
}

/// Which round of CSS Flexbox 1 #algo-visibility a flex layout performs.
pub(super) enum Collapse<'a> {
    /// No item is collapsed.
    None,
    /// The first round, with every item uncollapsed: record each collapsed
    /// item's strut size, the cross size of its line. The fragments are
    /// discarded.
    Measure {
        collapsed: &'a [bool],
        struts: &'a mut [Option<f32>],
    },
    /// The second round: items with a strut size are collapsed.
    Struts(&'a [Option<f32>]),
}

impl Collapse<'_> {
    fn collapsed(&self, item: usize) -> bool {
        matches!(self, Collapse::Struts(struts) if struts.get(item).copied().flatten().is_some())
    }

    /// The second round's adjustment after the line cross sizes: a line is
    /// at least as large as the largest strut among its collapsed items.
    fn strut(&self, line: std::ops::Range<usize>) -> f32 {
        match self {
            Collapse::Struts(struts) => struts[line]
                .iter()
                .flatten()
                .copied()
                .fold(0.0f32, f32::max),
            _ => 0.0,
        }
    }

    /// The first round's record of each collapsed item's line cross size.
    fn note(&mut self, lines: &[std::ops::Range<usize>], line_cross: &[f32]) {
        if let Collapse::Measure { collapsed, struts } = self {
            for (line, &cross) in lines.iter().zip(line_cross) {
                for item in line.clone() {
                    if collapsed[item] {
                        struts[item] = Some(cross);
                    }
                }
            }
        }
    }

    fn measuring(&self) -> bool {
        matches!(self, Collapse::Measure { .. })
    }
}

/// §9.3 greedy line collection over outer hypothetical main sizes. The
/// first item of a line always fits (spec: "If the very first uncollected
/// item wouldn’t fit, collect just it"). Collapsed items (#algo-visibility)
/// have a zero main size and, like `display: none` boxes, no gutter.
fn collect_lines(
    outer: &[f32],
    collapsed: &dyn Fn(usize) -> bool,
    wrap: bool,
    avail: f32,
    gap: f32,
) -> Vec<std::ops::Range<usize>> {
    let mut lines = Vec::new();
    if !wrap || outer.len() <= 1 {
        lines.push(0..outer.len());
        return lines;
    }
    let mut start = 0usize;
    let mut sum = 0.0f32;
    // Whether the current line holds an uncollapsed item yet.
    let mut occupied = false;
    for (i, &oh) in outer.iter().enumerate() {
        let collapsed = collapsed(i);
        let (oh, gap) = match (collapsed, occupied) {
            (true, _) => (0.0, 0.0),
            (false, false) => (oh, 0.0),
            (false, true) => (oh, gap),
        };
        if i == start {
            sum = oh;
            occupied = !collapsed;
            continue;
        }
        if sum + gap + oh > avail + 1e-3 {
            lines.push(start..i);
            start = i;
            sum = oh;
            occupied = !collapsed;
        } else {
            sum += gap + oh;
            occupied |= !collapsed;
        }
    }
    lines.push(start..outer.len());
    lines
}

/// §9.6's per-item cross placement: the margin-box shift within the line
/// for the given auto-margin flags and alignment.
pub(super) fn cross_shift(extra: f32, auto_start: bool, auto_end: bool, align: AlignItem) -> f32 {
    match (auto_start, auto_end) {
        // Flexbox §8.1: auto margins are treated as zero when the item
        // overflows, so negative free space never pulls it past cross-start.
        (true, true) => extra.max(0.0) / 2.0,
        (true, false) => extra.max(0.0),
        (false, true) => 0.0,
        // CSS Box Alignment 3 §4.4.1.3: the default overflow alignment for a
        // flex item's self-alignment is unsafe. Preserve negative free space
        // for center/end instead of silently changing them to flex-start.
        (false, false) => match align {
            AlignItem::Start | AlignItem::SafeStart | AlignItem::Stretch | AlignItem::Baseline => {
                0.0
            }
            AlignItem::Center => extra / 2.0,
            AlignItem::End => extra,
            // `safe`: an overflowing item aligns as `start`.
            AlignItem::SafeCenter => extra.max(0.0) / 2.0,
            AlignItem::SafeEnd => extra.max(0.0),
        },
    }
}

fn flex_cross_shift(
    extra: f32,
    auto_start: bool,
    auto_end: bool,
    align: AlignItem,
    style: &super::flex::FlexStyle,
) -> f32 {
    // Flexbox §9.6: physical auto margins absorb available space before
    // alignment. Overflowing auto margins preserve the writing-mode start
    // edge, independent of the wrap direction.
    if auto_start || auto_end {
        if extra < 0.0 {
            if style.cross_normal_reverse {
                extra
            } else {
                0.0
            }
        } else {
            cross_shift(extra, auto_start, auto_end, align)
        }
    } else {
        if extra < 0.0
            && matches!(
                align,
                AlignItem::SafeStart | AlignItem::SafeCenter | AlignItem::SafeEnd
            )
        {
            return if style.cross_normal_reverse {
                extra
            } else {
                0.0
            };
        }
        let logical = cross_shift(extra, false, false, align);
        if style.wrap_reverse {
            extra - logical
        } else {
            logical
        }
    }
}

fn flex_line_offsets(style: &super::flex::FlexStyle, free: f32, count: usize) -> (f32, f32) {
    if free < 0.0
        && matches!(
            style.align_content,
            AlignContent::SafeStart | AlignContent::SafeCenter | AlignContent::SafeEnd
        )
    {
        (
            if style.cross_normal_reverse == style.wrap_reverse {
                0.0
            } else {
                free
            },
            0.0,
        )
    } else {
        align_content_offsets(style.align_content, free, count)
    }
}

/// First in-flow line baseline relative to a fragment's border-box top. This
/// is the baseline set exported by an ordinary flex item for `align-items:
/// baseline` (CSS Flexbox §8.5/§9.4). A caller supplies the border-edge
/// fallback for a fragment with no line boxes.
pub(super) fn first_baseline(fragment: &Frag) -> Option<f32> {
    fn absolute(fragment: &Frag, best: &mut Option<(f32, f32)>) {
        if let Some(baseline) = fragment.flow.baseline {
            let candidate = (fragment.y, fragment.y + baseline);
            if best.is_none_or(|current| candidate.0 < current.0) {
                *best = Some(candidate);
            }
            return;
        }
        if let FragKind::Line(line) = &fragment.kind {
            let candidate = (fragment.y, fragment.y + line.baseline);
            if best.is_none_or(|current| candidate.0 < current.0) {
                *best = Some(candidate);
            }
        }
        for child in &fragment.children {
            absolute(child, best);
        }
    }
    let mut best = None;
    absolute(fragment, &mut best);
    best.map(|(_, baseline)| baseline - fragment.y)
}

pub(super) fn last_baseline(fragment: &Frag) -> Option<f32> {
    fn absolute(fragment: &Frag, best: &mut Option<(f32, f32)>) {
        if let Some(baseline) = fragment.flow.baseline {
            let candidate = (fragment.y, fragment.y + baseline);
            if best.is_none_or(|current| candidate.0 >= current.0) {
                *best = Some(candidate);
            }
            return;
        }
        if let FragKind::Line(line) = &fragment.kind {
            let candidate = (fragment.y, fragment.y + line.baseline);
            if best.is_none_or(|current| candidate.0 >= current.0) {
                *best = Some(candidate);
            }
        }
        for child in &fragment.children {
            absolute(child, best);
        }
    }
    let mut best = None;
    absolute(fragment, &mut best);
    best.map(|(_, baseline)| baseline - fragment.y)
}

impl Flow<'_> {
    /// Lay a flex container's items (css-flexbox-1 §9, from the spec text).
    /// Returns the item fragments (absolute coordinates) and the container's
    /// content height.
    #[allow(clippy::too_many_arguments)] // the container's whole resolved context
    fn flex_content<'t>(
        &self,
        b: &'t BoxNode,
        items: &'t [SharedBox],
        content_x: f32,
        content_top: f32,
        content_w: f32,
        def_ch: Option<f32>,
        cross_clamp: (f32, f32),
        inl: &InlineStyle,
        anchors: &mut Vec<(NodeId, f32)>,
    ) -> (Vec<Frag>, f32) {
        let u = crate::layout2::Units::used(self.dom, b.node);
        let fs = container_style(self.dom, b.node, u, self.vp);
        // Gap percentages resolve against the container's content box in
        // the gap's own axis (indefinite → zero).
        let (gap_main, gap_cross) = if fs.row {
            (
                fs.gap_main.resolve(Some(content_w)),
                fs.gap_cross.resolve(def_ch),
            )
        } else {
            (
                fs.gap_main.resolve(def_ch),
                fs.gap_cross.resolve(Some(content_w)),
            )
        };
        let gap_main = gap_main.unwrap_or(0.0).max(0.0);
        let gap_cross = gap_cross.unwrap_or(0.0).max(0.0);
        // §5.4 `order`: stable reorder.
        let mut idx: Vec<usize> = (0..items.len()).collect();
        idx.sort_by_key(|&i| self.order_of(items[i].node, items[i].style.pseudo));
        let ordered: Vec<&BoxNode> = idx.iter().map(|&i| items[i].as_ref()).collect();
        let run = |round: Collapse<'_>, anchors: &mut Vec<(NodeId, f32)>| {
            if fs.row {
                self.flex_row(
                    &fs,
                    &ordered,
                    gap_main,
                    gap_cross,
                    content_x,
                    content_top,
                    content_w,
                    def_ch,
                    cross_clamp,
                    inl,
                    anchors,
                    round,
                )
            } else {
                // For a column, the block axis IS the main axis, so the same
                // (min_h, max_h) the row path treats as its cross clamp is
                // this container's own main-size clamp.
                self.flex_col(
                    &fs,
                    &ordered,
                    b.style.vertical.is_none(),
                    gap_main,
                    gap_cross,
                    content_x,
                    content_top,
                    content_w,
                    def_ch,
                    cross_clamp,
                    inl,
                    anchors,
                    round,
                )
            }
        };
        // CSS Flexbox 1 #algo-visibility: with any `visibility: collapse`
        // item, lay out once with every item uncollapsed to note each
        // collapsed item's strut size (its line's cross size), then restart
        // with those items collapsed.
        let collapsed: Vec<bool> = ordered
            .iter()
            .map(|item| self.collapsed_flex_item(item.node))
            .collect();
        if !collapsed.contains(&true) {
            return run(Collapse::None, anchors);
        }
        let mut struts = vec![None; ordered.len()];
        run(
            Collapse::Measure {
                collapsed: &collapsed,
                struts: &mut struts,
            },
            &mut Vec::new(),
        );
        run(Collapse::Struts(&struts), anchors)
    }

    /// The inline-axis scroll offset the ellipsis of a scroll container
    /// follows (`text_overflow::follows_scroll`): the live offset, or the one
    /// a presentation snapshot baked.
    fn ellipsis_scroll(&self, node: NodeId, style: &BoxStyle) -> f32 {
        if node == NO_NODE || !super::text_overflow::follows_scroll(style) {
            return 0.0;
        }
        let axis = if style.vertical.is_some() { 0 } else { 1 };
        let marker = if axis == 0 {
            "data-trust-scroll-top"
        } else {
            "data-trust-scroll-left"
        };
        self.dom
            .internal_marker(node, marker)
            .and_then(|value| value.parse::<f32>().ok())
            .or_else(|| self.dom.scroll_metric(node, axis).map(|value| value as f32))
            .filter(|value| value.is_finite())
            .unwrap_or(0.0)
    }

    /// CSS Flexbox 1 #visibility-collapse: a flex item with
    /// `visibility: collapse` is a collapsed flex item.
    pub(super) fn collapsed_flex_item(&self, node: NodeId) -> bool {
        node != NO_NODE
            && self
                .dom
                .computed_value_resolved(node, "visibility")
                .is_some_and(|value| value.trim().eq_ignore_ascii_case("collapse"))
    }

    /// Row-direction flex layout: §9.2 base sizes → §9.3 lines → §9.7
    /// flexing → §9.4 cross sizing → §9.5/§9.6 alignment.
    #[allow(clippy::too_many_arguments)]
    fn flex_row(
        &self,
        fs: &super::flex::FlexStyle,
        items: &[&BoxNode],
        gap_main: f32,
        gap_cross: f32,
        content_x: f32,
        content_top: f32,
        content_w: f32,
        def_ch: Option<f32>,
        cross_clamp: (f32, f32),
        inl: &InlineStyle,
        anchors: &mut Vec<(NodeId, f32)>,
        mut round: Collapse<'_>,
    ) -> (Vec<Frag>, f32) {
        // ---- §9.2: flex base size and hypothetical main size ----
        let mut fi: Vec<FItem> = Vec::with_capacity(items.len());
        let mut calcs: Vec<FlexCalc> = Vec::with_capacity(items.len());
        for (index, it) in items.iter().enumerate() {
            let collapsed = round.collapsed(index);
            let s = &it.style;
            let (m, auto) = self.margins_of(s, content_w);
            let bp_l = s.border[LEFT] + self.pad(s, LEFT, content_w);
            let bp_r = s.border[RIGHT] + self.pad(s, RIGHT, content_w);
            let bp_t = s.border[TOP] + self.pad(s, TOP, content_w);
            let bp_b = s.border[BOTTOM] + self.pad(s, BOTTOM, content_w);
            let bp_main = bp_l + bp_r;
            let (grow, shrink, basis) = item_flex(self.dom, it.node, s.pseudo, self.vp);
            // Content-box normalization WITHOUT the zero floor — §9.2.3's
            // own note (border-box basis 0 with padding ⇒ negative inner
            // base, corrected by the §9.7 clamp).
            let to_content = |v: f32| if s.border_box { v - bp_main } else { v };
            // CSS Sizing 3 §3.2: intrinsic sizing keywords on min/max-width
            // use the corresponding CONTENT size directly (box-sizing does
            // not transform it). fit-content clamps the stretch-fit size
            // between the item's min- and max-content sizes.
            let intrinsic_main = |l: &Len| self.intrinsic_width_value(l, it, Some(content_w), inl);
            let width_def = intrinsic_main(&s.width)
                .or_else(|| s.width.resolve(Some(content_w)).map(to_content));
            // CSS Flexbox 1 #algo-main-item step B: an automatic flex basis
            // without a specified main size uses the definite cross size
            // through the preferred aspect ratio.
            let transferred = self
                .ratio_auto_width(it, bp_main, bp_t, bp_b, content_w, def_ch)
                .and_then(|ratio| ratio.preferred);
            let base = match &basis {
                Len::Auto => width_def.or(transferred),
                Len::MinContent => Some(self.intrinsic_w(it, IMode::Min, inl)),
                Len::MaxContent | Len::FitContent | Len::FitContentLimit(_) | Len::Stretch => {
                    intrinsic_main(&basis)
                }
                l => l.resolve(Some(content_w)).map(to_content),
            }
            .unwrap_or_else(|| self.intrinsic_w_in(it, IMode::Max, inl, def_ch));
            let max_main = match &s.max_width {
                Len::None => f32::INFINITY,
                l => intrinsic_main(l)
                    .or_else(|| l.resolve(Some(content_w)).map(to_content))
                    .map(|v| v.max(0.0))
                    .unwrap_or(f32::INFINITY),
            };
            // §4.5 automatic minimum: content-based for non-scroll-
            // containers (min-content, capped by the specified size
            // suggestion and a definite max), zero for scroll containers.
            let min_main = match &s.min_width {
                Len::Auto => {
                    if self.scroll_container(it.node) {
                        0.0
                    } else {
                        // #min-size-auto: a non-replaced item's content-based
                        // minimum uses the greater of its transferred and
                        // content size suggestions.
                        let mut v = self
                            .intrinsic_w_in(it, IMode::Min, inl, def_ch)
                            .max(transferred.unwrap_or(0.0));
                        if let Some(sp) = width_def {
                            v = v.min(sp.max(0.0));
                        }
                        v.min(max_main)
                    }
                }
                l => intrinsic_main(l)
                    .or_else(|| l.resolve(Some(content_w)).map(to_content))
                    .map(|v| v.max(0.0))
                    .unwrap_or(0.0),
            };
            // Cross-axis (height) resolution for stretch/def-h bookkeeping.
            let bp_v = bp_t + bp_b;
            let hmin = self
                .height_value(&s.min_height, it, bp_t, bp_b, def_ch, content_w)
                .unwrap_or(0.);
            let hmax = self
                .height_value(&s.max_height, it, bp_t, bp_b, def_ch, content_w)
                .unwrap_or(f32::INFINITY)
                .max(hmin);
            let def_h = self
                .height_value(&s.height, it, bp_t, bp_b, def_ch, content_w)
                .map(|v| v.clamp(hmin, hmax));
            let align = fs.item_alignment(self.dom, it.node, s.pseudo);
            // #algo-visibility: a collapsed item has a zero main size.
            calcs.push(if collapsed {
                FlexCalc::new(0.0, 0.0, 0.0, 0.0, 0.0, 0.0)
            } else {
                FlexCalc::new(
                    base,
                    min_main,
                    max_main.max(min_main),
                    grow,
                    shrink,
                    bp_main + m[LEFT] + m[RIGHT],
                )
            });
            fi.push(FItem {
                collapsed,
                b: it,
                m,
                auto,
                bp_main,
                bp_cross: bp_v,
                align,
                def_h,
                cross_auto: matches!(s.height, Len::Auto),
                deferred_width: None,
                frag: None,
                anchors: Vec::new(),
                border_x: 0.0,
                border_y: 0.0,
            });
        }

        // ---- §9.3 lines, §9.7 per line, item layout, line cross sizes ----
        let outer: Vec<f32> = calcs.iter().map(FlexCalc::outer_hypo).collect();
        let lines = collect_lines(&outer, &|i| fi[i].collapsed, fs.wrap, content_w, gap_main);
        let mut line_cross: Vec<f32> = Vec::with_capacity(lines.len());
        let mut line_baseline: Vec<Option<f32>> = Vec::with_capacity(lines.len());
        for r in &lines {
            let n = r.clone().filter(|&i| !fi[i].collapsed).count();
            let inner = content_w - gap_main * n.saturating_sub(1) as f32;
            resolve_flexible_lengths(inner, &mut calcs[r.clone()]);
            let mut cross = 0.0f32;
            for i in r.clone() {
                let used = calcs[i].target.max(0.0);
                let (mut frag, mut anc) =
                    self.item_frag(fi[i].b, used, content_w, fi[i].def_h, inl);
                // #algo-visibility: the rest of the algorithm ignores a
                // collapsed item; its fragment keeps only CSSOM geometry.
                if fi[i].collapsed {
                    fi[i].frag = Some(frag);
                    fi[i].anchors = anc;
                    continue;
                }
                // Flexbox §9.4's hypothetical cross size comes from ordinary
                // block layout, which includes the item's own min/max-height
                // constraints (CSS Sizing 3 §3.1). `item_frag` receives an
                // imposed height from its caller, so an auto-height item needs
                // this explicit clamp and a second layout when the clamp
                // changes the definite basis seen by its descendants.
                if fi[i].def_h.is_none() {
                    let s = &fi[i].b.style;
                    let to_content = |value: f32| {
                        if s.border_box {
                            (value - fi[i].bp_cross).max(0.0)
                        } else {
                            value.max(0.0)
                        }
                    };
                    let min_cross = s.min_height.resolve(def_ch).map(to_content).unwrap_or(0.0);
                    let max_cross = match &s.max_height {
                        Len::None => f32::INFINITY,
                        value => value
                            .resolve(def_ch)
                            .map(to_content)
                            .unwrap_or(f32::INFINITY),
                    }
                    .max(min_cross);
                    let natural = (frag.h - fi[i].bp_cross).max(0.0);
                    if let Some(clamped) = self.clamped_item_height(
                        fi[i].b,
                        used,
                        content_w,
                        natural,
                        [min_cross, max_cross],
                        inl,
                    ) {
                        (frag, anc) = self.item_frag(fi[i].b, used, content_w, Some(clamped), inl);
                    }
                }
                cross = cross.max(frag.h + fi[i].m[TOP] + fi[i].m[BOTTOM]);
                fi[i].frag = Some(frag);
                fi[i].anchors = anc;
            }
            // Flexbox §9.4 step 8: baseline participants share one real
            // typographic baseline; the line cross size includes the largest
            // distance above and below it. Items without a line synthesize a
            // baseline from their border-box end edge.
            let mut above = 0.0f32;
            let mut below = 0.0f32;
            let mut has_baseline = false;
            for i in r.clone() {
                if fi[i].collapsed
                    || fi[i].align != AlignItem::Baseline
                    || fi[i].auto[TOP]
                    || fi[i].auto[BOTTOM]
                {
                    continue;
                }
                let frag = fi[i].frag.as_ref().expect("laid above");
                let baseline = first_baseline(frag).unwrap_or(frag.h);
                above = above.max(fi[i].m[TOP] + baseline);
                below = below.max(fi[i].m[BOTTOM] + (frag.h - baseline).max(0.0));
                has_baseline = true;
            }
            if has_baseline {
                cross = cross.max(above + below);
                line_baseline.push(Some(if fs.wrap_reverse { below } else { above }));
            } else {
                line_baseline.push(None);
            }
            // #algo-visibility, second round: a line is at least as large as
            // the struts of its collapsed items.
            line_cross.push(cross.max(round.strut(r.clone())));
        }
        // §9.4: single-line + definite container cross → the line IS the
        // container's inner cross, clamped by the container's min/max.
        if lines.len() == 1 {
            if let Some(d) = def_ch {
                line_cross[0] = d;
            }
            line_cross[0] = line_cross[0].clamp(cross_clamp.0, cross_clamp.1.max(cross_clamp.0));
        } else if let Some(d) = def_ch
            && fs.align_content == AlignContent::Stretch
        {
            let total: f32 = line_cross.iter().sum::<f32>() + gap_cross * (lines.len() - 1) as f32;
            if d > total {
                let extra = (d - total) / lines.len() as f32;
                for c in &mut line_cross {
                    *c += extra;
                }
            }
        }
        // #algo-visibility: the first round only notes the strut sizes.
        round.note(&lines, &line_cross);
        if round.measuring() {
            return (Vec::new(), 0.0);
        }

        // ---- §9.5 main-axis: auto margins, then justify-content ----
        for r in &lines {
            let n = r.clone().filter(|&i| !fi[i].collapsed).count();
            let gaps = gap_main * n.saturating_sub(1) as f32;
            let used_sum: f32 = r
                .clone()
                .map(|i| calcs[i].target.max(0.0) + calcs[i].mbp)
                .sum();
            let mut free = content_w - gaps - used_sum;
            let autos: usize = r
                .clone()
                .filter(|&i| !fi[i].collapsed)
                .map(|i| usize::from(fi[i].auto[LEFT]) + usize::from(fi[i].auto[RIGHT]))
                .sum();
            let share = if free > 0.0 && autos > 0 {
                let s = free / autos as f32;
                free = 0.0;
                s
            } else {
                0.0
            };
            let (lead, between) = justify_offsets(fs.justify, free, n);
            let mut run = lead;
            let mut k = 0;
            for i in r.clone() {
                if fi[i].collapsed {
                    fi[i].border_x = if fs.reverse { content_w - run } else { run };
                    continue;
                }
                k += 1;
                let ml = fi[i].m[LEFT] + if fi[i].auto[LEFT] { share } else { 0.0 };
                let mr = fi[i].m[RIGHT] + if fi[i].auto[RIGHT] { share } else { 0.0 };
                let outer_full = calcs[i].target.max(0.0) + fi[i].bp_main + ml + mr;
                let margin_x = run;
                run += outer_full;
                if k < n {
                    run += between + gap_main;
                }
                // CSS Flexbox 1 #flex-direction-property: reversing swaps
                // main-start and main-end, not the item's physical margins;
                // its left margin still lies on its left side.
                fi[i].border_x = if fs.reverse {
                    content_w - (margin_x + outer_full) + ml
                } else {
                    margin_x + ml
                };
            }
        }

        // ---- cross stacking (+ align-content), §9.6 per-item alignment ----
        let total_cross: f32 =
            line_cross.iter().sum::<f32>() + gap_cross * line_cross.len().saturating_sub(1) as f32;
        let (lead_c, between_c) = match def_ch {
            Some(d) => flex_line_offsets(fs, d - total_cross, lines.len()),
            None => (0.0, 0.0),
        };
        let mut cross_cursor = lead_c;
        let mut frags: Vec<Frag> = Vec::with_capacity(fi.len());
        for li in 0..lines.len() {
            let cross = line_cross[li];
            let top = if fs.wrap_reverse {
                def_ch.unwrap_or(total_cross) - cross_cursor - cross
            } else {
                cross_cursor
            };
            for i in lines[li].clone() {
                if fi[i].collapsed {
                    fi[i].border_y = top;
                    continue;
                }
                // §9.4 step 11: stretch sets the item's used cross size to the
                // line's cross size (cross-size auto, no auto cross margins).
                // The item was laid at its HYPOTHETICAL size in the first pass
                // (step 7) with an INDEFINITE cross size — its subtree must be
                // laid AGAIN at the now-definite stretched height, or a
                // descendant resolving a percentage height (or an
                // `overflow:auto` box sizing its own scrollport) sees no
                // constraint at all instead of the real one (an auto-height
                // stretched item can only ever grow via a plain max() patch on
                // its reported height — it can never shrink-and-scroll a
                // content subtree that was laid unconstrained).
                if fi[i].align == AlignItem::Stretch
                    && fi[i].cross_auto
                    && !fi[i].auto[TOP]
                    && !fi[i].auto[BOTTOM]
                {
                    // Flexbox §8.3 makes the item's margin-box cross size
                    // match the line. Convert that resulting border-box size
                    // to the content-box height expected by `item_frag`;
                    // otherwise vertical padding is added a second time and
                    // the stretched child overflows its card.
                    let stretched =
                        (cross - fi[i].m[TOP] - fi[i].m[BOTTOM] - fi[i].bp_cross).max(0.0);
                    let hypothetical = fi[i]
                        .frag
                        .as_ref()
                        .map(|frag| (frag.h - fi[i].bp_cross).max(0.0))
                        .unwrap_or(0.0);
                    // Flexbox §9.4 step 5 requires the second descendant
                    // layout only when resolving the used cross size actually
                    // CHANGED the item's hypothetical cross size. Re-laying an
                    // unchanged, auto-height stretch item is both unnecessary
                    // and pathologically expensive: N nested one-child flex
                    // rows otherwise perform 2^N identical subtree layouts.
                    if (stretched - hypothetical).abs() > 0.01 {
                        let used = calcs[i].target.max(0.0);
                        let (frag2, anc2) = self.item_frag_at_used_size(
                            fi[i].b, used, content_w, stretched, def_ch, inl,
                        );
                        fi[i].frag = Some(frag2);
                        fi[i].anchors = anc2;
                    }
                }
                let it = &mut fi[i];
                let frag = it.frag.as_mut().expect("laid above");
                let extra = cross - (frag.h + it.m[TOP] + it.m[BOTTOM]);
                if it.align == AlignItem::Baseline
                    && !it.auto[TOP]
                    && !it.auto[BOTTOM]
                    && let Some(line_baseline) = line_baseline[li]
                {
                    let baseline = first_baseline(frag).unwrap_or(frag.h);
                    it.border_y =
                        top + if fs.wrap_reverse {
                            cross - line_baseline
                        } else {
                            line_baseline
                        } - baseline;
                } else {
                    let shift =
                        flex_cross_shift(extra, it.auto[TOP], it.auto[BOTTOM], it.align, fs);
                    it.border_y = top + shift + it.m[TOP];
                }
            }
            cross_cursor += cross + between_c + gap_cross;
        }
        for it in &mut fi {
            let mut frag = it.frag.take().expect("laid above");
            frag.flow.margin = it.m;
            frag.flow.item_margins = true;
            // A collapsed flex item is removed from rendering entirely
            // (#visibility-collapse): no paint, hit testing or overflow.
            frag.flow.hidden |= it.collapsed;
            // §9.4.3 relative offset + transform translation — a flex item's
            // containing block is the container's content box.
            let (rx, ry) = self.paint_offset(&it.b.style, content_w, def_ch, &mut frag);
            let dx = content_x + it.border_x + rx;
            let dy = content_top + it.border_y + ry;
            Self::offset_frag(&mut frag, dx, dy);
            for &(n, y) in &it.anchors {
                anchors.push((n, y + dy));
            }
            frags.push(frag);
        }
        (frags, total_cross.max(0.0))
    }

    /// Column-direction flex layout. The cross axis (width) is always
    /// definite, so cross sizing runs FIRST (stretch/fit-content per §9.4's
    /// hypothetical cross size), items lay at those widths, and their laid
    /// content heights feed the §9.2 base sizes; a container with an auto
    /// main size takes each line at its content sum (§9.2's "automatic
    /// block size ... is its max-content size" — no free space to flex).
    #[allow(clippy::too_many_arguments)]
    fn flex_col(
        &self,
        fs: &super::flex::FlexStyle,
        items: &[&BoxNode],
        horizontal_writing: bool,
        gap_main: f32,
        gap_cross: f32,
        content_x: f32,
        content_top: f32,
        content_w: f32,
        def_ch: Option<f32>,
        main_clamp: (f32, f32),
        inl: &InlineStyle,
        anchors: &mut Vec<(NodeId, f32)>,
        mut round: Collapse<'_>,
    ) -> (Vec<Frag>, f32) {
        let mut fi: Vec<FItem> = Vec::with_capacity(items.len());
        let mut calcs: Vec<FlexCalc> = Vec::with_capacity(items.len());
        let mut post_flex_main_definite: Vec<bool> = Vec::with_capacity(items.len());
        let may_defer = horizontal_writing
            && def_ch.is_some_and(f32::is_finite)
            && matches!(round, Collapse::None)
            && !self.subgrid_rows.borrow().active()
            && !self.subgrid_columns.borrow().active();
        for (index, it) in items.iter().enumerate() {
            let collapsed = round.collapsed(index);
            let s = &it.style;
            let (m, auto) = self.margins_of(s, content_w);
            let bp_l = s.border[LEFT] + self.pad(s, LEFT, content_w);
            let bp_r = s.border[RIGHT] + self.pad(s, RIGHT, content_w);
            let bp_t = s.border[TOP] + self.pad(s, TOP, content_w);
            let bp_b = s.border[BOTTOM] + self.pad(s, BOTTOM, content_w);
            let bp_cross = bp_l + bp_r;
            let bp_main = bp_t + bp_b;
            let (grow, shrink, basis) = item_flex(self.dom, it.node, s.pseudo, self.vp);
            let align = fs.item_alignment(self.dom, it.node, s.pseudo);
            // Cross size (width): definite → that; stretch-eligible → fill;
            // else fit-content (§9.4.1 "treating auto as fit-content").
            let to_content_h = |v: f32| {
                if s.border_box {
                    (v - bp_cross).max(0.0)
                } else {
                    v.max(0.0)
                }
            };
            let width_value = |l: &Len| {
                self.intrinsic_width_value(l, it, Some(content_w), inl)
                    .or_else(|| l.resolve(Some(content_w)).map(to_content_h))
            };
            let wmin = width_value(&s.min_width).unwrap_or(0.);
            let wmax = width_value(&s.max_width).unwrap_or(f32::INFINITY).max(wmin);
            let width_def = width_value(&s.width);
            let avail_c = content_w - m[LEFT] - m[RIGHT] - bp_cross;
            let cross_auto = matches!(s.width, Len::Auto);
            let w = match width_def {
                Some(v) => v,
                None if align == AlignItem::Stretch
                    && cross_auto
                    && !auto[LEFT]
                    && !auto[RIGHT] =>
                {
                    avail_c
                }
                None => {
                    // fit-content = min(max-content, max(min-content, avail))
                    let minc = self.intrinsic_w(it, IMode::Min, inl);
                    let maxc = self.intrinsic_w(it, IMode::Max, inl).max(minc);
                    avail_c.max(minc).min(maxc)
                }
            }
            .clamp(wmin, wmax)
            .max(0.0);
            // The specified-size suggestion / % basis for children.
            let height_value =
                |value: &Len| self.height_value(value, it, bp_t, bp_b, def_ch, content_w);
            let def_h = height_value(&s.height);
            let scrollable_auto_minimum = s.min_height.is_auto() && self.scroll_container(it.node);
            // Flexbox #algo-main-item and #definite-sizes: a resolved flex
            // basis and a content-independent main-size minimum determine
            // the hypothetical main size without laying out descendants.
            // With a definite container and unresolved preferred height,
            // #algo-cross-item will lay them out at the definite used size.
            let deferred_basis = (may_defer
                && def_h.is_none()
                && s.vertical.is_none()
                && s.aspect_ratio.is_none()
                && matches!(
                    &it.content,
                    Content::Blocks(_) | Content::Inlines(_) | Content::Flex(_)
                )
                && matches!(&basis, Len::Val(_))
                && (matches!(&s.min_height, Len::Val(_)) || scrollable_auto_minimum)
                && matches!(&s.max_height, Len::Val(_) | Len::None))
            .then(|| height_value(&basis))
            .flatten()
            .filter(|basis| basis.is_finite());
            let (frag, anc, deferred_width) = if deferred_basis.is_some() {
                // Match the content width recovered from item_frag's border
                // box, including floating-point rounding with fractional padding.
                (
                    None,
                    Vec::new(),
                    Some(((bp_l + w + bp_r) - bp_cross).max(0.0)),
                )
            } else {
                let (frag, anc) = self.item_frag(it, w, content_w, def_h.map(|v| v.max(0.0)), inl);
                (Some(frag), anc, None)
            };
            let natural_main = frag
                .as_ref()
                .map_or(0.0, |frag| (frag.h - bp_main).max(0.0));
            let wrapper_height =
                |height| self.table_item_wrapper_height(it, w, content_w, height, inl);
            let base = deferred_basis
                .or_else(|| match &basis {
                    Len::Auto if Self::horizontal_table_has_captions(it) => None,
                    Len::Auto => def_h,
                    Len::MinContent
                    | Len::MaxContent
                    | Len::FitContent
                    | Len::FitContentLimit(_) => None,
                    l => height_value(l).map(wrapper_height),
                })
                .unwrap_or(natural_main);
            // Flexbox §9.8: a post-flexing main size is definite when either
            // the container's main size or the item's flex basis is definite.
            // Keep this separate from the numeric target: an auto-height
            // container can produce the same number without making percentage
            // heights inside its item definite.
            let basis_definite = deferred_basis.is_some()
                || match &basis {
                    Len::Auto => def_h.is_some(),
                    Len::MinContent
                    | Len::MaxContent
                    | Len::FitContent
                    | Len::FitContentLimit(_) => false,
                    value => height_value(value).is_some(),
                };
            post_flex_main_definite.push(def_ch.is_some() || basis_definite);
            let max_main = match &s.max_height {
                Len::None => f32::INFINITY,
                l => height_value(l).map(wrapper_height).unwrap_or(f32::INFINITY),
            };
            // §4.5 in the block axis: the content-based minimum is the laid
            // content height; shaped line boxes do not compress after layout.
            let min_main = match &s.min_height {
                Len::Auto => {
                    if scrollable_auto_minimum {
                        0.0
                    } else {
                        // Flexbox §4.5 defines the automatic minimum from
                        // two distinct inputs: the content-size suggestion is
                        // the min-content block size, while `def_h` is the
                        // specified-size suggestion that only CAPS it. The
                        // flex-base probe above laid the item at `def_h`, so
                        // using that fragment's forced height for both inputs
                        // makes a percentage-height item unable to shrink.
                        // Probe its contents with an indefinite block-size;
                        // cyclic percentage heights then behave as auto, as
                        // required for intrinsic block sizing.
                        let mut v = if def_h.is_some() && shrink > 0.0 {
                            // CSS Sizing 3 #min-content: in vertical
                            // writing the physical Y axis is the inline axis.
                            // A regular block layout would re-apply the
                            // preferred height while wrapping the lines.
                            self.vertical_inline_value(&Len::MinContent, it, def_ch, bp_main)
                                .unwrap_or_else(|| {
                                    let (content_frag, _) =
                                        self.item_frag_for_content_size(it, w, content_w, inl);
                                    (content_frag.h - bp_main).max(0.0)
                                })
                        } else {
                            natural_main
                        };
                        if let Some(sp) = def_h {
                            v = v.min(if Self::horizontal_table_has_captions(it) {
                                natural_main
                            } else {
                                sp.max(0.0)
                            });
                        }
                        v.min(max_main)
                    }
                }
                l => height_value(l).map(wrapper_height).unwrap_or(0.0),
            };
            // #algo-visibility: a collapsed item has a zero main size.
            calcs.push(if collapsed {
                FlexCalc::new(0.0, 0.0, 0.0, 0.0, 0.0, 0.0)
            } else {
                FlexCalc::new(
                    base,
                    min_main,
                    max_main.max(min_main),
                    grow,
                    shrink,
                    bp_main + m[TOP] + m[BOTTOM],
                )
            });
            fi.push(FItem {
                collapsed,
                b: it,
                m,
                auto,
                bp_main,
                bp_cross,
                align,
                def_h,
                cross_auto,
                deferred_width,
                frag,
                anchors: anc,
                border_x: 0.0,
                border_y: 0.0,
            });
        }

        // ---- lines (columns) ----
        let outer: Vec<f32> = calcs.iter().map(FlexCalc::outer_hypo).collect();
        let lines = collect_lines(
            &outer,
            &|i| fi[i].collapsed,
            fs.wrap && def_ch.is_some(),
            def_ch.unwrap_or(f32::INFINITY),
            gap_main,
        );
        // ---- §9.7 per column + used box heights ----
        let mut line_main: Vec<f32> = Vec::with_capacity(lines.len());
        let mut line_cross: Vec<f32> = Vec::with_capacity(lines.len());
        for r in &lines {
            let n = r.clone().filter(|&i| !fi[i].collapsed).count();
            let gaps = gap_main * n.saturating_sub(1) as f32;
            // §9.2/§9.7: flexing distributes the container's INNER MAIN SIZE —
            // its used height. When `height` is auto but `min-height` is definite
            // (the full-height app shell: `min-h-full`/`min-h-screen` wrapping a
            // `flex-1` child) that used height is at least the min-height, so
            // there IS free space for grow. `def_ch` carries only an EXPLICIT
            // height, so floor the content-derived available by the container's
            // own block-axis min (and cap by max); otherwise a `flex-1` child
            // never fills a min-height container and bottom-anchored content
            // (`margin-top:auto`, a trailing footer) never reaches the bottom.
            let (min_main_c, max_main_c) = main_clamp;
            // An auto-height column is intrinsically sized from the items'
            // max-content block contributions, not from their flex bases.
            // This matters for the common `flex: 1 1` (zero flex basis)
            // scroll-content idiom: with no definite free-space constraint,
            // §9.2/§9.9.1 size the container to the content before §9.7
            // distributes any resulting free space. Using flex hypothetical
            // sizes here made a zero-basis, scroll-container item contribute zero and
            // collapsed all of its descendants (including modal headers and
            // close controls) while leaving a non-flexing footer visible.
            let avail = def_ch
                .unwrap_or_else(|| {
                    let content_outer: f32 = r
                        .clone()
                        .map(|i| {
                            let natural = fi[i]
                                .frag
                                .as_ref()
                                .map(|frag| (frag.h - fi[i].bp_main).max(0.0))
                                .unwrap_or(0.0);
                            // Use the item’s content contribution for an
                            // intrinsic main size, clamped by its min/max.
                            natural.clamp(calcs[i].min, calcs[i].max) + calcs[i].mbp
                        })
                        .sum();
                    content_outer + gaps
                })
                .clamp(min_main_c, max_main_c.max(min_main_c));
            let inner = avail - gaps;
            resolve_flexible_lengths(inner, &mut calcs[r.clone()]);
            let mut cross = 0.0f32;
            for i in r.clone() {
                if fi[i].collapsed {
                    // #algo-visibility: ignored by the rest of the algorithm.
                    continue;
                }
                let used = calcs[i].target.max(0.0);
                let bp_main = fi[i].bp_main;
                let (ml, mr) = (fi[i].m[LEFT], fi[i].m[RIGHT]);
                // §9.4 step 1: "Determine the hypothetical cross size of each
                // item by performing layout ... with the USED MAIN SIZE" — an
                // unconditional step, not one gated on stretch. The item's
                // content was laid out above (§9.2) against its OWN declared
                // height (or, if auto, an indefinite one) purely to measure a
                // flex base size; §9.7 above just resolved the item's real
                // used main size, which can differ (grow/shrink, or an auto
                // basis that was never definite to begin with). If it does,
                // the subtree must be laid out again treating `used` as the
                // definite height — the same "redo layout... so percentage-
                // sized children can be resolved" the stretch case performs
                // in `flex_row`, just on the main axis instead of the cross
                // axis. Without it a shrunk column (e.g. a locked-viewport
                // shell squeezed by a flex-shrink:0 sibling) keeps every
                // percentage-height descendant resolving against the stale
                // pre-shrink guess, so an `overflow:auto` panel inside never
                // sees a bounded box and just renders unclipped.
                let prior_main = fi[i]
                    .frag
                    .as_ref()
                    .map(|frag| (frag.h - bp_main).max(0.0))
                    .unwrap_or(0.0);
                let main_size_changed = (prior_main - used).abs() > 0.01;
                let became_definite = post_flex_main_definite[i]
                    && fi[i]
                        .def_h
                        .is_none_or(|height| (height - used).abs() > 0.01);
                debug_assert!(fi[i].deferred_width.is_none() || became_definite);
                // §9.4 performs hypothetical-cross-size layout with the used
                // main size. The first pass is already that layout when an
                // indefinite, auto-height item kept its natural main size.
                // Repeating it in that case adds no information and turns a
                // nested one-child column into 2^N work. A changed target still
                // needs layout, as does an unchanged target that became
                // definite under §9.8 so percentage descendants can resolve.
                if main_size_changed || became_definite {
                    // Fragments store border-box widths; item_frag takes a
                    // content-box width. Keep the original cross size when
                    // redoing layout at the post-flexing main size (§9.4).
                    let item = &mut fi[i];
                    let w = item.deferred_width.take().unwrap_or_else(|| {
                        (item.frag.as_ref().expect("laid above").w - item.bp_cross).max(0.0)
                    });
                    let (frag2, anc2) =
                        self.item_frag_at_used_size(item.b, w, content_w, used, def_ch, inl);
                    item.frag = Some(frag2);
                    item.anchors = anc2;
                }
                let includes_captions = Self::horizontal_table_has_captions(fi[i].b);
                let frag = fi[i].frag.as_mut().expect("laid above");
                if includes_captions {
                    calcs[i].target = (frag.h - bp_main).max(0.0);
                } else {
                    frag.h = bp_main + used;
                }
                cross = cross.max(frag.w + ml + mr);
            }
            line_main.push(inner + gaps);
            // #algo-visibility, second round: a line is at least as large
            // as the struts of its collapsed items.
            line_cross.push(cross.max(round.strut(r.clone())));
        }

        // ---- §9.5 main (vertical): auto margins then justify ----
        for (li, r) in lines.iter().enumerate() {
            let n = r.clone().filter(|&i| !fi[i].collapsed).count();
            let gaps = gap_main * n.saturating_sub(1) as f32;
            let used_sum: f32 = r
                .clone()
                .map(|i| calcs[i].target.max(0.0) + calcs[i].mbp)
                .sum();
            let main_size = line_main[li];
            let mut free = main_size - gaps - used_sum;
            let autos: usize = r
                .clone()
                .filter(|&i| !fi[i].collapsed)
                .map(|i| usize::from(fi[i].auto[TOP]) + usize::from(fi[i].auto[BOTTOM]))
                .sum();
            let share = if free > 0.0 && autos > 0 {
                let s = free / autos as f32;
                free = 0.0;
                s
            } else {
                0.0
            };
            let (lead, between) = justify_offsets(fs.justify, free, n);
            let mut run = lead;
            let mut k = 0;
            for i in r.clone() {
                if fi[i].collapsed {
                    fi[i].border_y = if fs.reverse { main_size - run } else { run };
                    continue;
                }
                k += 1;
                let mt = fi[i].m[TOP] + if fi[i].auto[TOP] { share } else { 0.0 };
                let mb = fi[i].m[BOTTOM] + if fi[i].auto[BOTTOM] { share } else { 0.0 };
                let outer_full = calcs[i].target.max(0.0) + fi[i].bp_main + mt + mb;
                let margin_y = run;
                run += outer_full;
                if k < n {
                    run += between + gap_main;
                }
                // As for rows: the top margin stays on the item's top side.
                fi[i].border_y = if fs.reverse {
                    main_size - (margin_y + outer_full) + mt
                } else {
                    margin_y + mt
                };
            }
        }

        // §9.4 step 8: a column container's cross size (its width) is always
        // definite — a single line IS the container's inner cross size, and
        // align-content:stretch grows multiple lines to fill it.
        if line_cross.len() == 1 {
            line_cross[0] = content_w;
        } else if fs.align_content == AlignContent::Stretch {
            let total: f32 =
                line_cross.iter().sum::<f32>() + gap_cross * (line_cross.len() - 1) as f32;
            if content_w > total {
                let extra = (content_w - total) / line_cross.len() as f32;
                for c in &mut line_cross {
                    *c += extra;
                }
            }
        }
        // #algo-visibility: the first round only notes the strut sizes.
        round.note(&lines, &line_cross);
        if round.measuring() {
            return (Vec::new(), 0.0);
        }

        // ---- columns across (cross axis is the definite content width) ----
        let total_cross: f32 =
            line_cross.iter().sum::<f32>() + gap_cross * line_cross.len().saturating_sub(1) as f32;
        let (lead_c, between_c) = flex_line_offsets(fs, content_w - total_cross, lines.len());
        let mut cross_cursor = lead_c;
        for li in 0..lines.len() {
            let cross = line_cross[li];
            let left = if fs.wrap_reverse {
                content_w - cross_cursor - cross
            } else {
                cross_cursor
            };
            for i in lines[li].clone() {
                let it = &mut fi[i];
                if it.collapsed {
                    it.border_x = left;
                    continue;
                }
                let frag = it.frag.as_mut().expect("laid above");
                let extra = cross - (frag.w + it.m[LEFT] + it.m[RIGHT]);
                let shift = flex_cross_shift(extra, it.auto[LEFT], it.auto[RIGHT], it.align, fs);
                it.border_x = left + shift + it.m[LEFT];
            }
            cross_cursor += cross + between_c + gap_cross;
        }
        let mut frags: Vec<Frag> = Vec::with_capacity(fi.len());
        for it in &mut fi {
            let mut frag = it.frag.take().expect("laid above");
            frag.flow.margin = it.m;
            frag.flow.item_margins = true;
            // A collapsed flex item is removed from rendering entirely
            // (#visibility-collapse): no paint, hit testing or overflow.
            if it.collapsed {
                frag.h = it.bp_main;
                frag.flow.hidden = true;
            }
            let (rx, ry) = self.paint_offset(&it.b.style, content_w, def_ch, &mut frag);
            let dx = content_x + it.border_x + rx;
            let dy = content_top + it.border_y + ry;
            Self::offset_frag(&mut frag, dx, dy);
            for &(n, y) in &it.anchors {
                anchors.push((n, y + dy));
            }
            frags.push(frag);
        }
        let content_h = line_main.iter().copied().fold(0.0f32, f32::max);
        (frags, content_h.max(0.0))
    }

    /// Apply WHATWG HTML Rendering §15.5.3's anonymous button content-box
    /// alignment after the button's used content size is known. The operation
    /// is shared by normal-flow block/flow-root buttons and atomic inline
    /// buttons; flex/grid buttons intentionally retain their authored layout.
    #[allow(clippy::too_many_arguments)]
    fn center_button_content(
        &self,
        b: &BoxNode,
        children: &mut [Frag],
        content_left: f32,
        content_top: f32,
        content_w: f32,
        content_h: f32,
        anchors: &mut [(NodeId, f32)],
    ) {
        let ordinary_button = b.node != NO_NODE
            && self.dom.tag_name(b.node) == Some("button")
            && !matches!(
                self.dom.effective_display(b.node).as_deref(),
                Some("inline-grid" | "grid" | "inline-flex" | "flex")
            );
        if !ordinary_button {
            return;
        }
        let Some(bounds) = children
            .iter()
            .filter_map(button_content_bounds)
            .reduce(ButtonContentBounds::union)
        else {
            return;
        };
        let used_w = (bounds.x1 - bounds.x0).max(0.0);
        let used_h = (bounds.y1 - bounds.y0).max(0.0);
        let dx = if used_w <= content_w {
            content_left + (content_w - used_w) / 2.0 - bounds.x0
        } else {
            0.0
        };
        let dy = if used_h <= content_h {
            content_top + (content_h - used_h) / 2.0 - bounds.y0
        } else {
            0.0
        };
        if dx == 0.0 && dy == 0.0 {
            return;
        }
        for child in children {
            Self::offset_frag(child, dx, dy);
        }
        for anchor in anchors {
            anchor.1 += dy;
        }
    }

    /// Lay a flex item at its IMPOSED used content width. A flex item
    /// establishes an independent formatting context (§4): child margins
    /// stay inside (no collapsing across the boundary), and the item's OWN
    /// margins belong to the flex algorithm, not this fragment. Returns the
    /// fragment at (0,0) border-box origin plus its local anchor marks —
    /// the caller translates both.
    pub(super) fn item_frag(
        &self,
        b: &BoxNode,
        content_w: f32,
        pct_basis: f32,
        def_h: Option<f32>,
        parent_inl: &InlineStyle,
    ) -> (Frag, Vec<(NodeId, f32)>) {
        self.item_frag_inner(
            b,
            content_w,
            pct_basis,
            def_h,
            parent_inl,
            true,
            TableItemSize::Inline,
        )
    }

    /// Relayout against an assigned wrapper block size (flex or grid stretch).
    pub(super) fn item_frag_at_used_size(
        &self,
        b: &BoxNode,
        content_w: f32,
        pct_basis: f32,
        height: f32,
        parent_block_size: Option<f32>,
        parent_inl: &InlineStyle,
    ) -> (Frag, Vec<(NodeId, f32)>) {
        let table_size = if Self::horizontal_table_has_captions(b) {
            let s = &b.style;
            let bt = s.border[TOP] + self.pad(s, TOP, pct_basis);
            let bb = s.border[BOTTOM] + self.pad(s, BOTTOM, pct_basis);
            let resolve = |size| self.height_value(size, b, bt, bb, parent_block_size, pct_basis);
            let min = resolve(&s.min_height).unwrap_or(0.0);
            let max = resolve(&s.max_height).unwrap_or(f32::INFINITY).max(min);
            TableItemSize::Wrapper([min, max])
        } else {
            TableItemSize::Inline
        };
        self.item_frag_inner(
            b,
            content_w,
            pct_basis,
            Some(height),
            parent_inl,
            true,
            table_size,
        )
    }

    /// Lay a positioned box, float or atomic inline. Auto table columns in
    /// these contexts still resolve in their available content band.
    fn item_frag_in_band(
        &self,
        b: &BoxNode,
        content_w: f32,
        pct_basis: f32,
        def_h: Option<f32>,
        parent_inl: &InlineStyle,
    ) -> (Frag, Vec<(NodeId, f32)>) {
        self.item_frag_inner(
            b,
            content_w,
            pct_basis,
            def_h,
            parent_inl,
            true,
            TableItemSize::Band,
        )
    }

    /// Measure a flex item's content-size suggestion with an indefinite block
    /// axis. CSS Flexbox §4.5 needs this independently of the preferred main
    /// size. In particular, a percentage height is cyclic during intrinsic
    /// block sizing and behaves as auto; a preferred `aspect-ratio` transfer is
    /// likewise a separate transferred-size suggestion, not content.
    fn item_frag_for_content_size(
        &self,
        b: &BoxNode,
        content_w: f32,
        pct_basis: f32,
        parent_inl: &InlineStyle,
    ) -> (Frag, Vec<(NodeId, f32)>) {
        self.item_frag_inner(
            b,
            content_w,
            pct_basis,
            None,
            parent_inl,
            false,
            TableItemSize::Inline,
        )
    }

    pub(super) fn horizontal_table_has_captions(b: &BoxNode) -> bool {
        b.style.vertical.is_none()
            && matches!(&b.content, Content::Table(tb)
                if !tb.top_captions.is_empty() || !tb.bottom_captions.is_empty())
    }

    /// Flexbox 1 #flex-items: a table's specified grid size and limits
    /// exclude the caption area when determining the wrapper's outer size.
    fn table_item_wrapper_height(
        &self,
        b: &BoxNode,
        content_w: f32,
        width_basis: f32,
        grid_height: f32,
        inl: &InlineStyle,
    ) -> f32 {
        if !Self::horizontal_table_has_captions(b) || !grid_height.is_finite() {
            return grid_height;
        }
        let (frag, _) = self.item_frag(b, content_w, width_basis, Some(grid_height), inl);
        (frag.h
            - frag.content_offset[1]
            - b.style.border[BOTTOM]
            - self.pad(&b.style, BOTTOM, width_basis))
        .max(0.0)
    }

    /// Compare the natural item against its limits in the same box. Return
    /// the grid limit for captions, since `item_frag` lays the grid at it.
    pub(super) fn clamped_item_height(
        &self,
        b: &BoxNode,
        width: f32,
        width_basis: f32,
        natural: f32,
        [min, max]: [f32; 2],
        inl: &InlineStyle,
    ) -> Option<f32> {
        let wrapper = |height| self.table_item_wrapper_height(b, width, width_basis, height, inl);
        if min > 0.0 && natural < wrapper(min) - 0.01 {
            Some(min)
        } else if natural > wrapper(max) + 0.01 {
            Some(max)
        } else {
            None
        }
    }

    #[allow(clippy::too_many_arguments)]
    fn item_frag_inner(
        &self,
        b: &BoxNode,
        content_w: f32,
        pct_basis: f32,
        def_h: Option<f32>,
        parent_inl: &InlineStyle,
        transfer_preferred_ratio: bool,
        table_size: TableItemSize,
    ) -> (Frag, Vec<(NodeId, f32)>) {
        let _profile = super::diagnostics::enter(super::diagnostics::Op::Item);
        // This table grid places its columns on the physical horizontal axis.
        // Leave vertical tables on their existing layout path until its
        // tracks run in the proper axes (CSS Writing Modes 4 #vertical-layout).
        let table_size = if matches!(b.content, Content::Table(_)) && b.style.vertical.is_none() {
            table_size
        } else {
            TableItemSize::Band
        };
        let request = super::memo::Request {
            node: b,
            parent: parent_inl,
            constraint: super::memo::Constraint::Item {
                width: content_w,
                basis: pct_basis,
                height: def_h,
                ratio: transfer_preferred_ratio,
                table_size,
            },
        };
        // Subgrid descendants depend on inherited track positions as well as
        // their own containing-block size. Do not reuse independent-item
        // entries while these additional per-axis constraints are active.
        let reuse = self.reuse
            && b.node != NO_NODE
            && !self.subgrid_rows.borrow().active()
            && !self.subgrid_columns.borrow().active();
        if reuse && let Some(item) = self.dom.layout_cache.borrow_mut().item(&request) {
            self.grid_tracks.borrow_mut().extend(item.tracks);
            return (item.fragment, item.anchors);
        }
        let inputs = super::memo::ReadScope::new(self.dom, reuse);
        let result = self.item_frag_uncached(
            b,
            content_w,
            pct_basis,
            def_h,
            parent_inl,
            transfer_preferred_ratio,
            table_size,
            None,
        );
        let inputs = inputs.finish();
        if reuse {
            self.dom.layout_cache.borrow_mut().store_item(
                &request,
                &result.0,
                &result.1,
                &self.grid_tracks.borrow(),
                inputs,
            );
        }
        result
    }

    /// A constraint from a surrounding embellished operator is additional
    /// input to this one wrapper. Skip the normal independent item memo
    /// for that wrapper. Descendants still use their own normal entries.
    pub(super) fn math_wrapper(
        &self,
        b: &BoxNode,
        width: f32,
        basis: f32,
        def_h: Option<f32>,
        parent: &InlineStyle,
        inherited: super::math::Inherited,
    ) -> (Frag, Vec<(NodeId, f32)>) {
        self.item_frag_uncached(
            b,
            width,
            basis,
            def_h,
            parent,
            true,
            TableItemSize::Inline,
            Some(inherited),
        )
    }

    #[allow(clippy::too_many_arguments)]
    fn item_frag_uncached(
        &self,
        b: &BoxNode,
        mut content_w: f32,
        pct_basis: f32,
        def_h: Option<f32>,
        parent_inl: &InlineStyle,
        transfer_preferred_ratio: bool,
        table_size: TableItemSize,
        inherited: Option<super::math::Inherited>,
    ) -> (Frag, Vec<(NodeId, f32)>) {
        let _profile = super::diagnostics::enter(super::diagnostics::Op::ItemCompute);
        let s = &b.style;
        let inl = InlineStyle::for_box(self.dom, b.node, s, parent_inl, self.base);
        let text = TextSource::of(&inl);
        let bp_l = s.border[LEFT] + self.pad(s, LEFT, pct_basis);
        let bp_r = s.border[RIGHT] + self.pad(s, RIGHT, pct_basis);
        let bt = s.border[TOP] + self.pad(s, TOP, pct_basis);
        let bb = s.border[BOTTOM] + self.pad(s, BOTTOM, pct_basis);
        // CSS Sizing 4 §§4.1–4.2: item layout is still ordinary box sizing.
        // When the caller has imposed a definite content width but the block
        // size is automatic, transfer that width through the preferred ratio.
        // Flexbox §9.2 explicitly uses the definite cross size and ratio when
        // determining a content-based main size; grid and positioned items use
        // the same `item_frag` entry point and the same automatic-size rule.
        let def_h = def_h
            .or_else(|| self.iframe_auto_height(b, s, bt, bb))
            .or_else(|| {
                (transfer_preferred_ratio && !self.subgrid_rows.borrow().contains(b.node))
                    .then_some(s.aspect_ratio)
                    .flatten()
                    .map(|ratio| {
                        if s.border_box {
                            ((content_w + bp_l + bp_r) / ratio - bt - bb).max(0.0)
                        } else {
                            content_w / ratio
                        }
                    })
            })
            .or_else(|| b.contained_intrinsic_height());
        let legend = self.lay_legend(b, content_w, def_h, pct_basis, &inl);
        let spill = legend.as_ref().map_or(0., |legend| legend.spill(TOP));
        let left = legend.as_ref().map_or(0., |legend| legend.spill(LEFT));
        let right = legend.as_ref().map_or(0., |legend| legend.spill(RIGHT));
        let bp_l = bp_l + left;
        let bp_r = bp_r + right;
        let bt = bt + spill;
        content_w = (content_w - left - right).max(0.);
        let def_h = def_h.map(|height| (height - spill).max(0.));
        let mut cur = Cursor {
            y: bt,
            ..Default::default()
        };
        // An item box (flex/grid item, table cell, out-of-flow box) establishes
        // an independent block formatting context: its floats are contained here
        // and cannot intrude from the ancestor context (§9.4.1).
        let mut own_fc = FloatCtx::new();
        let mut children: Vec<Frag> = Vec::new();
        let mut phantoms = PhantomAnchors::default();
        // CSS Lists 3 #list-style-position-outside: a list item that is a
        // flex or grid item (CSS Display 3 #blockify keeps `list-item`) or
        // out of flow still has its outside marker, which joins its first
        // line box as in `block_compute`. The independent formatting context
        // keeps any enclosing item's pending marker out.
        let outer_marker_line = self.marker_line.take();
        let flow_content = match &b.content {
            Content::Blocks(_) => true,
            Content::Inlines(_) => !self.vertical_text(b),
            _ => false,
        };
        let marker = (!b.marker_inside && (b.marker.is_some() || b.marker_image.is_some()))
            .then(|| self.marker_line_box(b.marker.as_deref(), b.marker_image.as_deref(), &inl));
        if flow_content {
            self.marker_line.set(marker.as_ref().map(|m| m.baseline));
        }
        let multicol = matches!(b.content, Content::Blocks(_) | Content::Inlines(_))
            .then(|| self.resolve_multicol(b.node, content_w))
            .flatten();
        let mut column_rules = None;
        let mut table_has_captions = false;
        let mut baseline = None;
        match &b.content {
            Content::Math(m) => {
                let result = self.math_layout(b, m, &inl, content_w, def_h, [bp_l, bt], inherited);
                content_w = result.width;
                cur.y = bt + result.height;
                baseline = Some(bt + result.baseline);
                cur.anchors.extend(result.anchors);
                children.extend(result.children);
                self.container_oof(b, &inl, bp_l, bt, &mut children);
            }
            Content::RubyColumn(levels) => {
                let column = self.ruby_column(levels, content_w, &inl);
                baseline = Some(column.baseline);
                children = column.children;
                cur.anchors.extend(column.anchors);
                cur.y = column.height;
            }
            // css-multicol-1: a multicol item lays its columns like a block.
            Content::Blocks(_) | Content::Inlines(_) if let Some((n, col_w, gap)) = multicol => {
                let max_h = self
                    .height_px(&s.max_height, s, bt, bb, def_h)
                    .filter(|h| h.is_finite());
                let mut laid =
                    self.lay_multicol(b, bp_l, bt, n, col_w, gap, def_h, def_h.or(max_h), &inl);
                column_rules = self.column_rules(b, &laid, bp_l, bt);
                children.append(&mut laid.frags);
                cur.anchors.append(&mut laid.anchors);
                cur.y = bt + laid.height;
            }
            Content::Blocks(kids) => {
                for k in kids {
                    children.push(self.block(
                        k,
                        bp_l,
                        content_w,
                        def_h,
                        &mut cur,
                        &inl,
                        &mut own_fc,
                    ));
                }
            }
            Content::Inlines(_) if self.vertical_text(b) => {
                let (lines, _, height) = self.vertical_lines(b, def_h, None, &inl).unwrap();
                children.extend(self.vertical_fragments(
                    lines,
                    bp_l,
                    bt,
                    content_w,
                    s.vertical == Some(true),
                ));
                cur.y = bt + height;
            }
            Content::Inlines(inls) => {
                let laid = self.lay_inlines(
                    inls,
                    bp_l,
                    bt,
                    content_w,
                    def_h,
                    block_align(self.dom, text),
                    self.indent_px(text, content_w),
                    (b.marker_inside).then_some(b.marker.as_deref()).flatten(),
                    (b.marker_inside)
                        .then_some(b.marker_image.as_deref())
                        .flatten(),
                    &inl,
                    &mut own_fc,
                    s.line_clamp,
                    bb - s.border[BOTTOM],
                );
                let InlineLaid {
                    lines,
                    marks,
                    oofs,
                    float_frags,
                    float_anchors,
                    atom_frags,
                } = laid;
                cur.anchors.extend(float_anchors);
                let n = lines.len();
                if n > 0 {
                    self.emit_lines(lines, bp_l, &mut cur, &mut children);
                }
                let first = children.len() - n;
                let end_y = cur.y;
                let line_y = |idx: usize, children: &[Frag]| {
                    if n > 0 && idx < n {
                        children[first + idx].y
                    } else {
                        end_y
                    }
                };
                for mark in marks {
                    let y = line_y(mark.line, &children);
                    phantoms.record(&mut cur, mark, y);
                }
                for m in oofs {
                    let y = line_y(m.line, &children);
                    children.push(oof_placeholder(m, bp_l, y));
                }
                children.extend(float_frags);
                children.extend(atom_frags);
            }
            Content::Atomic(atom) => match &atom.kind {
                // An img representing its alt text lays that text as the
                // item's content instead (HTML Rendering #images-3).
                AtomKind::Img {
                    url,
                    density,
                    dimension_source,
                    ..
                } if !super::replaced::represents_alt_text(
                    self.dom,
                    atom.node,
                    *dimension_source,
                    url.as_deref(),
                    self.vp,
                ) =>
                {
                    // The imposed width IS the replaced item's used main
                    // size; the cross comes from its definite height, else
                    // through the natural ratio (§9.4 replaced hypothetical
                    // cross), else the natural/ratio-less fallbacks.
                    let line = self.img_line_at(
                        atom.node,
                        *dimension_source,
                        url.as_deref(),
                        *density,
                        content_w,
                        def_h,
                        &inl,
                        bp_l,
                        bt,
                    );
                    cur.y = bt + line.h;
                    children.push(line);
                }
                _ => {
                    let mut ifc = Ifc::new(
                        self.dom,
                        self.base,
                        self.images,
                        self.forms,
                        self.vp,
                        content_w,
                        def_h,
                        block_align(self.dom, text),
                        0.0,
                        None,
                        &[],
                    );
                    ifc.block_atom_content(atom, &inl, s.contained_intrinsic_height().is_some());
                    let (lines, _, _, _, _) = ifc.finish();
                    if !lines.is_empty() {
                        self.emit_lines(lines, bp_l, &mut cur, &mut children);
                    }
                }
            },
            Content::Flex(nested) => {
                if !nested.is_empty() {
                    let (frags, fh) = self.flex_content(
                        b,
                        nested,
                        bp_l,
                        bt,
                        content_w,
                        def_h,
                        (0.0, f32::INFINITY),
                        &inl,
                        &mut cur.anchors,
                    );
                    children.extend(frags);
                    cur.y = bt + fh;
                }
                self.container_oof(b, &inl, bp_l, bt, &mut children);
            }
            Content::Grid(nested) => {
                if !nested.is_empty() {
                    let (frags, gh) = self.grid_content(
                        b,
                        nested,
                        bp_l,
                        bt,
                        content_w,
                        def_h,
                        0.0,
                        &inl,
                        &mut cur.anchors,
                    );
                    children.extend(frags);
                    cur.y = bt + gh;
                } else {
                    // Empty grid: record the resolved tracks (see the block()
                    // grid arm) without laying anything.
                    let _ = self.grid_content(
                        b,
                        nested,
                        bp_l,
                        bt,
                        content_w,
                        def_h,
                        0.0,
                        &inl,
                        &mut Vec::new(),
                    );
                }
                self.container_oof(b, &inl, bp_l, bt, &mut children);
            }
            Content::Table(tb) => {
                // Flexbox 1 #flex-items and Grid 2 #grid-item-sizing: the
                // assigned used inline size applies to the grid as well as
                // the wrapper. CSS Tables 3 #table-layout-property still
                // selects automatic column layout for a declared width:auto.
                let width = if s.width.resolve(Some(pct_basis)).is_some()
                    || super::tree::declared_track_width(self.dom, b.node).is_some()
                {
                    TableWidth::Specified
                } else if table_size != TableItemSize::Band {
                    TableWidth::Imposed
                } else {
                    TableWidth::Auto
                };
                let cols = self.table_columns(tb, b, content_w, width, &inl);
                let lead = if matches!(width, TableWidth::Auto) {
                    self.table_lead(b.node, cols.table_w, content_w)
                } else {
                    0.0
                };
                if table_size != TableItemSize::Band {
                    table_has_captions =
                        !tb.top_captions.is_empty() || !tb.bottom_captions.is_empty();
                    content_w = cols.table_w;
                }
                self.table_contents(
                    tb,
                    &cols,
                    (bp_l + lead, s.border),
                    def_h,
                    if let TableItemSize::Wrapper(limits) = table_size {
                        Some(limits)
                    } else {
                        None
                    },
                    &mut cur,
                    &inl,
                    &mut children,
                );
            }
        }
        // As in `block_compute`: content with no line box gives the marker a
        // line box of its own at the content top.
        let mut own_marker_line = None;
        if flow_content
            && let Some(ascent) = self.marker_line.take()
            && first_line(&children).is_none()
            && let Some(marker) = &marker
        {
            let line_ascent = ascent.max(marker.baseline);
            own_marker_line = Some(line_ascent - marker.baseline);
            cur.y = cur.y.max(bt + line_ascent + marker.h - marker.baseline);
        }
        self.marker_line.set(outer_marker_line);
        if let Some(max_lines) = s.line_clamp
            && let Some(bottom) =
                super::clamp::apply(&mut children, max_lines, bt, self.dom, self.base, &inl)
        {
            cur.y = bottom;
            cur.pos = 0.0;
            cur.neg = 0.0;
        }
        if super::text_overflow::applies(s) {
            let rtl = super::style::right_to_left(self.dom, text);
            let scroll = self.ellipsis_scroll(b.node, s);
            super::text_overflow::apply(&mut children, &inl, rtl, scroll);
        }
        // The marker hangs outside the item's content box, before its first
        // child in painting order.
        if let Some(marker) = marker {
            let x = bp_l - marker.w;
            let marker = self.marker_frag(marker, x, &children, Some(0.0), bt, own_marker_line);
            children.insert(0, marker);
        }
        let mut content_h = (cur.flush() - bt).max(0.0);
        // CSS Box Alignment 3 #distribution-block: the contents as a unit,
        // floats included.
        let content_extent = if own_fc.is_empty() {
            content_h
        } else {
            content_h.max(own_fc.bottom() - bt)
        };
        // Contain floats (§9.5): an auto-height item box grows to the lowest
        // float bottom in its own context; a definite height overflows.
        if def_h.is_none() && s.line_clamp.is_none() && !own_fc.is_empty() {
            content_h = content_h.max((own_fc.bottom() - bt).max(0.0));
        }
        if let Some(hd) = def_h
            && !matches!(table_size, TableItemSize::Wrapper(_))
        {
            content_h = if table_has_captions {
                content_h.max(hd)
            } else {
                hd
            };
        }
        let mut anchors = std::mem::take(&mut cur.anchors);
        if let Some(align) = self.content_align(b) {
            let offset = align.offset(content_h - content_extent);
            Self::offset_contents(&mut children, &mut anchors, offset);
        }

        // This is button layout, not `text-align`: it centers an image, SVG,
        // inline-block, or multi-box subtree after flex stretch has supplied
        // the button's final height.
        self.center_button_content(
            b,
            &mut children,
            bp_l,
            bt,
            content_w,
            content_h,
            &mut anchors,
        );
        let mut frag = Frag {
            flow: super::clamp::FlowInfo {
                baseline,
                independent: true,
                clamp_container: s.line_clamp.is_some(),
                ..Default::default()
            },
            node: b.node,
            x: 0.0,
            y: 0.0,
            w: bp_l + content_w + bp_r,
            h: bt + content_h + bb,
            border: s.border,
            css_size: Some(if s.border_box {
                [bp_l + content_w + bp_r, bt + content_h + bb]
            } else {
                [content_w + left + right, content_h + spill]
            }),
            content_size: Some([content_w, content_h]),
            content_offset: [bp_l, bt],
            // `item = true`: only flex/grid items and out-of-flow boxes
            // lay through here, and for the (always-positioned)
            // out-of-flow ones the item bit can't change the result.
            paint: PaintFlags {
                border_collapsed: collapsed_table(b),
                column_rules,
                ..paint_flags(s, true)
            },
            clip: None,
            kind: FragKind::Block,
            children,
        };
        phantoms.attach(&mut frag, &anchors);
        if let Some(legend) = legend {
            legend.attach(&mut frag, &mut anchors);
        }
        (frag, anchors)
    }

    /// A replaced flex item's single line at an IMPOSED content width:
    /// height from its definite height, else the natural ratio, else the
    /// natural height, else the spec's ratio-less 2:1/150px cap; object-fit
    /// maps the pixels into that box.
    #[allow(clippy::too_many_arguments)]
    fn img_line_at(
        &self,
        node: NodeId,
        dimension_source: NodeId,
        url: Option<&str>,
        density: f64,
        content_w: f32,
        def_h: Option<f32>,
        inl: &InlineStyle,
        x: f32,
        y: f32,
    ) -> Frag {
        // A canvas's bitmap and a playing video's frames have natural
        // dimensions of their own (`replaced::size` sizes by the same):
        // `object-fit` fits them, not a poster's or a missing image's.
        let zoom = self.dom.effective_zoom(node) as f32;
        let natural = super::replaced::embedded_natural(self.dom, node)
            .or_else(|| {
                crate::responsive_image::density_corrected_size(
                    url.and_then(|url| super::memo::image_size(self.dom, self.images, url)),
                    density,
                )
            })
            .map(|(w, h)| (w * zoom, h * zoom));
        // CSS Flexbox 1 #algo-cross-item: without a definite height the
        // hypothetical cross size comes through the natural ratio, which for
        // a ratio-only SVG is its viewBox's, not the default object size's.
        let box_h = def_h
            .or_else(|| {
                super::replaced::natural_ratio(self.dom, node, dimension_source, url, natural)
                    .map(|r| content_w / r)
            })
            .unwrap_or_else(|| {
                if super::replaced::is_inline_svg(self.dom, node)
                    && self.dom.content_replacement_image(node).is_none()
                {
                    // SVG 2 #SizingSVGInCSS: absent a sizing property or
                    // viewport ratio, no raster size may supply this axis.
                    super::replaced::DEFAULT_OBJECT_SIZE.1 * zoom
                } else {
                    natural.map_or_else(|| (content_w / 2.0).min(150.0 * zoom), |(_, nh)| nh)
                }
            });
        let r = super::replaced::apply_fit(
            self.dom,
            node,
            natural,
            natural
                .is_none()
                .then(|| super::replaced::object_ratio(self.dom, node, url))
                .flatten(),
            content_w.max(1.0),
            box_h.max(1.0),
            self.vp,
        );
        let pixelated = matches!(
            self.dom
                .computed_value_resolved(node, "image-rendering")
                .as_deref(),
            Some("pixelated" | "crisp-edges" | "-moz-crisp-edges" | "-webkit-optimize-contrast")
        );
        let item = InlineItem {
            text: String::new(),
            terminal_text: None,
            kind: crate::layout2::ItemKind::Image,
            // Replaced content with a source remains a graphical resource
            // while pending; intrinsic availability controls both sizing and
            // whether the terminal's decoded-pixel field is populated.
            graphical_image: url.map(str::to_string),
            image: natural
                .is_some()
                .then_some(url)
                .flatten()
                .map(str::to_string),
            emph: crate::layout2::Emphasis::default(),
            style_node: node,
            pseudo: None,
            node,
            // Where media is a link to the external player (see
            // `Ifc::image`); inline players are not.
            link: url
                .filter(|_| !self.dom.inline_media())
                .and_then(|u| super::inline::poster_media_target(self.dom, self.base, node, u))
                .map(crate::doc::Link::Media)
                .or_else(|| inl.link.clone()),
            crop: r.crop,
            pixelated,
            invisible: inl.invisible,
        };
        Frag {
            flow: Default::default(),
            node: NO_NODE,
            x,
            y,
            w: r.box_w,
            h: r.box_h,
            border: [0.0; 4],
            css_size: None,
            content_size: None,
            content_offset: [0.0; 2],
            paint: PaintFlags::default(),
            clip: None,
            kind: FragKind::Line(
                LineFrag {
                    sideways: false,
                    atom_boxes: Vec::new(),
                    band: [0.0, r.box_w],
                    alignment_offset: 0.0,
                    justification: 0.0,
                    pieces: vec![Piece::boxed(
                        item, r.box_w, r.box_h, r.off_x, r.off_y, r.paint_w, r.paint_h,
                    )],
                    contains_atomic_inline: false,
                    empty_boxes: Vec::new(),
                    width: r.box_w,
                    height: r.box_h,
                    baseline: r.box_h,
                    ascent: r.box_h,
                    descent: 0.0,
                    forced: false,
                    laid: None,
                }
                .into(),
            ),
            children: Vec::new(),
        }
    }

    pub(super) fn margins_of(&self, s: &BoxStyle, basis: f32) -> ([f32; 4], [bool; 4]) {
        let mut m = [0.0f32; 4];
        let mut auto = [false; 4];
        for i in 0..4 {
            auto[i] = s.margin[i].is_auto();
            m[i] = s.margin[i].resolve(Some(basis)).unwrap_or(0.0);
        }
        (m, auto)
    }

    fn item_align(&self, node: NodeId, container: AlignItem) -> AlignItem {
        if node == NO_NODE {
            return container;
        }
        align_item_from(
            self.dom
                .computed_value_resolved(node, "align-self")
                .as_deref()
                .unwrap_or(""),
            container,
        )
    }

    /// CSS Display 3 #order-property orders boxes, including generated items.
    pub(super) fn order_of(&self, node: NodeId, pseudo: Option<(NodeId, PseudoEl)>) -> i32 {
        box_value(self.dom, node, pseudo, "order")
            .and_then(|v| crate::dom::css_integer(&v))
            .unwrap_or(0)
    }

    /// Flexbox §4.5 / Grid §6.6 use computed scrollable overflow values,
    /// including hidden, rather than the presence of scrollbars or overflow.
    pub(super) fn scroll_container(&self, node: NodeId) -> bool {
        if node == NO_NODE {
            return false;
        }
        for prop in ["overflow-x", "overflow-y", "overflow"] {
            if matches!(
                self.dom.computed_value_resolved(node, prop).as_deref(),
                Some("hidden" | "auto" | "scroll" | "overlay")
            ) {
                return true;
            }
        }
        false
    }

    /// CSS Box Alignment 3 #distribution-block: a block container's
    /// `align-content` other than `normal`. Flex, grid and table boxes align
    /// their content in their own layout; sideways content is not aligned.
    fn content_align(&self, b: &BoxNode) -> Option<super::style::BlockContentAlign> {
        if !matches!(b.content, Content::Blocks(_) | Content::Inlines(_))
            || b.style.vertical.is_some()
        {
            return None;
        }
        let align = super::style::block_content_align(self.dom, b.node)?;
        // A table cell aligns in its row band, where `vertical-align` would
        // (`Table::cell_valign_offset`).
        (self.dom.effective_display(b.node).as_deref() != Some("table-cell")).then_some(align)
    }

    /// Shift a box's laid contents (and their anchor marks) down by `dy`.
    fn offset_contents(children: &mut [Frag], anchors: &mut [(NodeId, f32)], dy: f32) {
        if dy == 0.0 {
            return;
        }
        for child in children {
            Self::offset_frag(child, 0.0, dy);
        }
        for anchor in anchors {
            anchor.1 += dy;
        }
    }

    pub(super) fn offset_frag(f: &mut Frag, dx: f32, dy: f32) {
        let _profile = super::diagnostics::enter(super::diagnostics::Op::Offset);
        f.x += dx;
        f.y += dy;
        for c in &mut f.children {
            Self::offset_frag(c, dx, dy);
        }
    }

    /// The positioned post-pass: walk the finished fragment tree, lay every
    /// out-of-flow placeholder against its containing block's FINAL padding
    /// box (§10.1), and splice the laid fragment back at the placeholder's
    /// tree position (which is its Appendix E paint-order slot). Fixed boxes
    /// with no transformed ancestor peel off into `fixed_out` — the pinned
    /// layer (§9.6.1: their containing block is the viewport); under a
    /// transformed ancestor that ancestor IS their containing block
    /// (css-transforms-1 §3) and they stay in the document.
    ///
    /// This pass ALSO computes each fragment's clip rectangle: `own_clip` is
    /// the clip applying to a fragment's own paint output (from its
    /// containing-block chain), and it threads a separate abspos/fixed clip so
    /// a positioned box picks up its containing block's clip — the CB chain,
    /// not the static-position tree parent, is what CSS Overflow L3 §3 clips a
    /// positioned box by, and this walk already tracks it.
    ///
    /// Which axes of `id` are a PURE CLIP — `overflow: hidden|clip`, the
    /// non-scrolling values that clip content to the padding box with no
    /// scroll (CSS Overflow L3 §2). The scrolling values (`auto`/`scroll`) are
    /// NOT clipped in place: their overflow rides the scroll axis into a buffer
    /// (a vertical Region) or strip (a horizontal Carousel), handled by the
    /// paint-time scroller extraction — so only `hidden`/`clip` land here.
    /// `axes` are the element's resolved `overflow-x`/`-y` (`Dom::overflow_axes`).
    /// CSS Overflow 3 #overflow-control only turns `visible` into `auto` and
    /// keeps `clip`, so an axis clips exactly when its longhand is `hidden` or
    /// `clip`.
    fn overflow_clips(&self, id: NodeId, axes: [super::overflow::Overflow; 2]) -> (bool, bool) {
        if id == NO_NODE {
            return (false, false);
        }
        // The nested document's viewport is the iframe's content box (HTML
        // Rendering §15.2/§15.4.1). Its contents never paint through the
        // replaced element's border box even when the iframe's own computed
        // overflow is the initial `visible` value.
        if self.dom.is_child_viewport(id) {
            return (true, true);
        }
        let clips = |axis| {
            matches!(
                axis,
                super::overflow::Overflow::Hidden | super::overflow::Overflow::Clip
            )
        };
        (clips(axes[0]), clips(axes[1]))
    }

    /// The clip rectangle a fragment ESTABLISHES for its descendants: its
    /// padding box on each clipped axis (CSS Overflow L3 §2 — the scrollport
    /// is the padding box), ±∞ on an unclipped axis. `None` when it clips
    /// neither axis. `axes` are the fragment element's resolved overflow axes.
    fn clip_box(&self, f: &Frag, axes: Option<[super::overflow::Overflow; 2]>) -> Option<Clip> {
        // Anonymous/line frags never clip. (Guarded first: `tag_name` indexes
        // the arena, so it must not see `NO_NODE`.)
        // The select menu scrollport moves its contents at paint
        // time. An additional hard clip in content space would move too.
        if f.node == NO_NODE {
            return None;
        }
        let axes = axes?;
        // The ROOT element's overflow propagates to the VIEWPORT (CSS Overflow
        // L3 §3.1) — it never clips the document to a sub-box. paint applies the
        // viewport clip (columns + document height) and page scroll handles the
        // rest (a locked `html`/`body` overflow delegates to the principal
        // scroller, which flows into the document).
        if matches!(self.dom.tag_name(f.node), Some("html" | "body")) {
            return None;
        }
        let (cx, cy) = self.overflow_clips(f.node, axes);
        if !cx && !cy {
            return None;
        }
        if self.dom.is_child_viewport(f.node) {
            let content = f.content_box();
            return Some(Clip {
                x0: content.x,
                y0: content.y,
                x1: content.x + content.width,
                y1: content.y + content.height,
            });
        }
        let edge = super::overflow::clip_edge(self.dom, f, axes);
        let (x0, y0) = (edge.x, edge.y);
        let (x1, y1) = (x0 + edge.width, y0 + edge.height);
        Some(Clip {
            x0: if cx { x0 } else { f32::NEG_INFINITY },
            x1: if cx { x1 } else { f32::INFINITY },
            y0: if cy { y0 } else { f32::NEG_INFINITY },
            y1: if cy { y1 } else { f32::INFINITY },
        })
    }

    /// CSS Position 4 #top-styling. Each navigable owns an ordered
    /// top layer. The child viewport clips its entire document, including
    /// its top layer, while the dialog's ancestors inside it do not.
    fn resolve_top_layer(
        &self,
        top_layer: &mut Vec<TopFrag>,
        first: usize,
        icb: CbRect,
        fixed_cb: Option<CbRect>,
        fixed: &mut Vec<Frag>,
        clip: Option<Clip>,
    ) {
        let mut ti = first;
        while ti < top_layer.len() {
            // A promoted top-layer box is a root sibling for containing-block,
            // clipping and paint purposes. Resolve its own positioned subtree
            // with no DOM-ancestor clip; nested showing popovers peel into the
            // same ordered top-layer vector.
            let mut top = std::mem::replace(
                &mut top_layer[ti],
                TopFrag {
                    fragment: Frag::empty(),
                    fixed: false,
                    order: 0,
                },
            );
            self.resolve_oof(
                &mut top.fragment,
                icb,
                fixed_cb,
                icb,
                &mut Vec::new(),
                fixed,
                top_layer,
                clip,
                clip,
                clip,
            );
            top_layer[ti] = top;
            ti += 1;
        }
        top_layer[first..].sort_by_key(|top| top.order);
    }

    #[allow(clippy::too_many_arguments)]
    fn resolve_oof(
        &self,
        f: &mut Frag,
        abs_cb: CbRect,
        fixed_cb: Option<CbRect>,
        icb: CbRect,
        anchors: &mut Vec<(NodeId, f32)>,
        fixed_out: &mut Vec<Frag>,
        top_layer_out: &mut Vec<TopFrag>,
        own_clip: Option<Clip>,
        abs_clip: Option<Clip>,
        fixed_clip: Option<Clip>,
    ) {
        let _profile = super::diagnostics::enter(super::diagnostics::Op::Positioned);
        if f.flow.clamp_container {
            let content = f.content_box();
            super::clamp::clip_floats(&mut f.children, content.y + content.height);
        }
        // ANY `overflow: auto|scroll` container's scrollable overflow is its
        // OWN concern (CSS Overflow L3 §3.2), never an ancestor's: its own box
        // is already sized by ORDINARY layout inside that ancestor (never by
        // the ancestor's overflow-clip machinery), so an inherited hard clip
        // is redundant for a well-formed nested scrollport — and once its
        // content overflows, that content is pulled into its own scroll
        // region/carousel buffer at paint time, a separate surface the main
        // document's clip chain has no bearing on. Without this, a
        // definite-height `overflow:hidden` ANCESTOR (a flex row locking the
        // app shell to one screen, the ubiquitous Twitch/Mastodon-style
        // layout) bakes ITS clip into every descendant fragment — including
        // ones belonging to a nested `overflow:auto` sidebar/panel — so that
        // panel's own content never reads as overflowing its own (correctly
        // sized) box: `is_scroll_region`'s content-bottom test is clipped down
        // to the ancestor's bound before the panel's own overflow is ever
        // measured, and the panel silently flows in-place instead of getting
        // its own internal scroll. (The principal scroller — CSS Overflow L3
        // §3.1, its content becomes the document scroll — was already exempt
        // for the analogous reason; this generalizes the same escape to every
        // scroll container.) This holds on EITHER axis: a HORIZONTAL scroll
        // container (`overflow-x:auto`, a `<pre>` code block) whose long lines
        // are pulled into a carousel buffer must likewise escape the ancestor's
        // clip — otherwise the ancestor's right edge truncates every line at
        // paint time (composite clips to the inherited bound), so the scrolled-
        // away tail is never in the buffer and the strip "cuts off" mid-band no
        // matter how far you scroll. Gated on the cheap scroll-container reads
        // so the common non-scrolling fragment is untouched.
        // Both the exemption below and the fragment's own clip read its
        // resolved overflow axes; read the two longhands once per fragment.
        let axes = (f.node != NO_NODE).then(|| self.dom.overflow_axes(f.node));
        let own_clip = if own_clip.is_some_and(|c| c.x0 < c.x1 && c.y0 < c.y1)
            && axes.is_some_and(|axes| axes.iter().any(|axis| axis.user_scrollable()))
        {
            None
        } else {
            own_clip
        };
        // This fragment's own paint output is clipped by its containing-block
        // chain (`own_clip`); its in-flow descendants — and the abspos/fixed
        // descendants for which it is the containing block — are additionally
        // clipped by the padding box it establishes when it clips overflow.
        // CSS Overflow 4 #line-clamp-containers: invisible content retains
        // layout boxes. Suppression follows the containing-block chain for
        // abspos/fixed descendants, just like overflow clipping.
        // CSS Overflow 3 #text-overflow: an elided atomic inline box (and its
        // in-flow content) paints nothing, but keeps its layout.
        if f.flow.elided {
            for child in &mut f.children {
                if !matches!(child.kind, FragKind::Oof(..) | FragKind::Fixed(_)) {
                    child.flow.elided = true;
                }
            }
        }
        let own_clip = if f.flow.hidden || f.flow.elided {
            Some(Clip {
                x0: 0.0,
                x1: 0.0,
                y0: 0.0,
                y1: 0.0,
            })
        } else {
            Clip::intersect(
                own_clip,
                f.flow.float_clip_end.map(|end| Clip {
                    x0: f32::NEG_INFINITY,
                    x1: f32::INFINITY,
                    y0: f32::NEG_INFINITY,
                    y1: f.y + end,
                }),
            )
        };
        // A zero-area clip suppresses paint, while its contents still
        // contribute to the scroller's local CSSOM geometry. Only real
        // layout suppression (line clamp and collapsed flex items) should
        // remove that contribution in ScrollAreas::walk.
        if !f.flow.hidden && own_clip.is_some_and(|c| c.x0 == c.x1 && c.y0 == c.y1) {
            f.flow.elided = true;
        }
        f.clip = own_clip;
        let content_clip = Clip::intersect(own_clip, self.clip_box(f, axes));
        // CSS Overflow 3 §3 clips an abspos descendant through its containing-
        // block chain, not through intervening static ancestors. An iframe is
        // different: its nested viewport establishes the initial containing
        // block for the child navigable. `data-trust-frame` is the equivalent
        // presentation wrapper used after serializing that navigable.
        let frame_viewport = f.node != NO_NODE
            && (self.dom.is_child_viewport(f.node)
                || self
                    .dom
                    .internal_marker(f.node, "data-trust-frame")
                    .is_some());
        let establishes_abs_cb = f.paint.cb_abs || frame_viewport;
        let child_abs_clip = if establishes_abs_cb {
            content_clip
        } else {
            abs_clip
        };
        let child_fixed_clip = if f.paint.cb_fixed || frame_viewport {
            content_clip
        } else {
            fixed_clip
        };
        let pad = CbRect {
            x: f.x + f.border[LEFT],
            y: f.y + f.border[TOP],
            w: (f.w - f.border[LEFT] - f.border[RIGHT]).max(0.0),
            h: (f.h - f.border[TOP] - f.border[BOTTOM]).max(0.0),
        };
        let child_abs = if frame_viewport {
            // HTML #the-page: a child Document's initial containing block
            // fills the container's content box. The iframe is not a DOM
            // ancestor establishing a CSS padding-box containing block.
            let content = f.content_box();
            CbRect {
                x: content.x,
                y: content.y,
                w: content.width,
                h: content.height,
            }
        } else if establishes_abs_cb {
            pad
        } else {
            abs_cb
        };
        // CSS Position 3 #fixed-cb: a fixed box's containing block is its
        // document's viewport, which for a child navigable is the frame's
        // content box, not the top-level viewport.
        let child_fixed = if frame_viewport {
            Some(child_abs)
        } else if f.paint.cb_fixed {
            Some(pad)
        } else {
            fixed_cb
        };
        // Keep positioned siblings in CSS 2 Appendix E tree order. Replace
        // placeholders in place and compact any top-layer removals in the
        // same pass, so each later sibling is moved at most once.
        let icb = if frame_viewport { child_abs } else { icb };
        let first_layer = top_layer_out.len();
        let border_box = CbRect {
            x: f.x,
            y: f.y,
            w: f.w,
            h: f.h,
        };
        let content = f.content_box();
        let mut legend_first = f.paint.legend_gap.is_some();
        f.children.retain_mut(|child| {
            if std::mem::take(&mut legend_first) {
                // The anonymous content clip does not contain its
                // sibling, the rendered legend (HTML Rendering).
                self.resolve_oof(
                    child,
                    child_abs,
                    child_fixed,
                    icb,
                    anchors,
                    fixed_out,
                    top_layer_out,
                    own_clip,
                    if establishes_abs_cb {
                        own_clip
                    } else {
                        abs_clip
                    },
                    if f.paint.cb_fixed {
                        own_clip
                    } else {
                        fixed_clip
                    },
                );
                return true;
            }
            let child_own_clip = if let FragKind::Oof(b, placeholder) = &child.kind {
                let (x0, y0) = (child.x, child.y);
                let flex = placeholder
                    .flex
                    .map(|align| (align, content.width, content.height));
                // CSS Color 4 #transparency applies opacity after layout.
                // Even a fully transparent, pointer-events:none positioned
                // box retains geometry and scrollable overflow. CSSOM View
                // offset*/getClientRects measure it; carousel navigation
                // commonly uses those dimensions to find eligible slides.
                // Suppress transparent pixels in paint, never box generation.
                let fixed = b.style.position == Pos::Fixed;
                // CSS Position 4 #top-layer: elements rendered in the top layer
                // and their `::backdrop` boxes are promoted to root siblings.
                let top_order = if b.node != NO_NODE {
                    self.dom.top_layer_order(b.node).map(|order| 3 * order + 2)
                } else if let Some((origin, crate::dom::PseudoEl::Backdrop)) = b.style.pseudo {
                    self.dom.top_layer_order(origin).map(|order| 3 * order + 1)
                } else if let Some((origin, crate::dom::PseudoEl::SelectPicker)) = b.style.pseudo {
                    self.dom.select_popover_order(origin).map(|order| 3 * order)
                } else {
                    None
                };
                let top_layer = top_order.is_some();
                // CSS 2 §10.1 item 4: a positioned inline ancestor, nearer
                // than any fragment that establishes one, forms an absolute
                // box's containing block from its line fragments.
                let inline_cb = placeholder.inline_cb.filter(|_| !fixed && !top_layer);
                // CSS Positioned Layout 4 §3: top-layer boxes generate as root
                // siblings and use the initial containing block, regardless of
                // positioned/transformed DOM ancestors.
                let cb = if top_layer {
                    icb
                } else if fixed {
                    child_fixed.unwrap_or(icb)
                } else if let Some([dx, dy, w, h]) = inline_cb {
                    CbRect {
                        x: x0 + dx,
                        y: y0 + dy,
                        w,
                        h,
                    }
                } else {
                    child_abs
                };
                // CSS Position 4 #top-styling uses a static position
                // of zero and ignores the original flex/grid alignment.
                let (stat, flex) = if top_layer {
                    ((0., 0.), None)
                } else {
                    ((x0 - cb.x, y0 - cb.y), flex)
                };
                let (mut laid, anc) =
                    if let Some((origin, crate::dom::PseudoEl::SelectPicker)) = b.style.pseudo {
                        (
                            self.lay_select_popover(b, origin, cb, border_box, &placeholder.ctx),
                            Vec::new(),
                        )
                    } else {
                        self.lay_oof(b, cb, stat, flex, &placeholder.ctx)
                    };
                laid.flow.inline_cb = inline_cb.is_some();
                if let Some(order) = top_order {
                    top_layer_out.push(TopFrag {
                        fragment: laid,
                        fixed,
                        order,
                    });
                    return false;
                }
                if fixed && child_fixed.is_none() {
                    // Pinned-layer content scrolls with the viewport, not the
                    // document — its anchors can't be doc scroll targets. It is
                    // clipped only by the viewport, so it resolves with no
                    // ambient clip in `layout`'s separate pinned-layer pass.
                    // Keep a zero-sized marker at the original tree position
                    // as well. The graphical painter uses it to interleave the
                    // viewport-pinned stacking context with normal positioned
                    // siblings; the terminal painter continues to consume the
                    // separate fixed list.
                    let fixed_index = fixed_out.len();
                    let z = laid.paint.z;
                    fixed_out.push(laid);
                    *child = Frag {
                        paint: PaintFlags {
                            positioned: true,
                            sc: true,
                            z,
                            ..PaintFlags::default()
                        },
                        kind: FragKind::Fixed(fixed_index),
                        ..Frag::empty()
                    };
                    return true;
                }
                anchors.extend(anc);
                *child = laid;
                // A positioned box is clipped by its containing block's clip
                // chain (§3) — threaded down as the abspos/fixed clip. An
                // inline containing block is in-flow content of this box.
                if fixed {
                    child_fixed_clip
                } else if inline_cb.is_some() {
                    content_clip
                } else {
                    child_abs_clip
                }
            } else {
                // An in-flow child is clipped by this box's content clip.
                content_clip
            };
            self.resolve_oof(
                child,
                child_abs,
                child_fixed,
                icb,
                anchors,
                fixed_out,
                top_layer_out,
                child_own_clip,
                child_abs_clip,
                child_fixed_clip,
            );
            true
        });
        if frame_viewport && top_layer_out.len() > first_layer {
            self.resolve_top_layer(
                top_layer_out,
                first_layer,
                icb,
                Some(icb),
                fixed_out,
                content_clip,
            );
            // Keep the entire child document atomic in the parent
            // stacking context. Its top-layer siblings are ordered after
            // all child z levels, including the greatest author value
            // (the painters' stable sorts preserve insertion order).
            f.paint.sc = true;
            for top in top_layer_out.drain(first_layer..) {
                let mut layer = top.fragment;
                layer.paint.sc = true;
                layer.paint.z = Some(i32::MAX);
                f.children.push(layer);
            }
        }
    }

    /// HTML #the-select-element-2, CSS Anchor Position 1 #anchor-size-fn
    /// and #position-try-order-property. The default areas adjoin either
    /// block edge of the button. Prefer the side with more room and retain
    /// the declared order on a tie. Try the opposite inline alignment when
    /// the default would overflow. Size the list only once.
    fn lay_select_popover(
        &self,
        source: &BoxNode,
        select: NodeId,
        viewport: CbRect,
        anchor: CbRect,
        context: &InlineStyle,
    ) -> Frag {
        let shift = self.dom.select_anchor_shift(select);
        let anchor = CbRect {
            x: anchor.x + shift.x,
            y: anchor.y + shift.y,
            ..anchor
        };
        let which = crate::dom::PseudoEl::SelectPicker;
        let read = |name| self.dom.pseudo_layout_value(select, which, name);
        let mut picker = source.clone();
        let vertical = source.style.vertical.is_some();
        let (block, inline) = if vertical {
            (
                (anchor.x, anchor.w, viewport.x, viewport.w),
                (anchor.y, anchor.h, viewport.y, viewport.h),
            )
        } else {
            (
                (anchor.y, anchor.h, viewport.y, viewport.h),
                (anchor.x, anchor.w, viewport.x, viewport.w),
            )
        };
        let (start, size, low, extent) = block;
        let before = (start - low).clamp(0., extent);
        let after = (low + extent - start - size).clamp(0., extent);
        let reversed = source.style.vertical == Some(true);
        let above = before > after || (reversed && before == after);
        let space = if above { before } else { after };
        let s = &mut picker.style;
        if vertical {
            if read("min-height").as_deref() == Some("anchor-size(self-inline)") {
                s.min_height = Len::px(anchor.h);
            }
            if read("max-width").as_deref() == Some("stretch") {
                s.max_width = Len::px(space);
            }
        } else {
            if read("min-width").as_deref() == Some("anchor-size(self-inline)") {
                s.min_width = Len::px(anchor.w);
            }
            if read("max-height").as_deref() == Some("stretch") {
                s.max_height = Len::px(space);
            }
        }
        let (mut laid, _) = self.lay_oof(&picker, viewport, (0., 0.), None, context);
        let s = &picker.style;
        let (block_size, inline_size) = if vertical {
            (laid.w, laid.h)
        } else {
            (laid.h, laid.w)
        };
        let edge = if above {
            start - block_size
        } else {
            start + size
        };
        let (start, size, low, extent) = inline;
        let end = start + size - inline_size;
        let high = (low + extent - inline_size).max(low);
        let prefer_end = source.style.rtl;
        let (first, second) = if prefer_end {
            (end, start)
        } else {
            (start, end)
        };
        let align = if (low..=high).contains(&first) {
            first
        } else {
            second.clamp(low, high)
        };
        let (x, y) = if vertical {
            (edge, align)
        } else {
            (align, edge)
        };
        let dx = if s.inset[LEFT].is_auto() && s.inset[RIGHT].is_auto() {
            x - viewport.x
        } else {
            0.
        };
        let dy = if s.inset[TOP].is_auto() && s.inset[BOTTOM].is_auto() {
            y - viewport.y
        } else {
            0.
        };
        Self::offset_frag(&mut laid, dx, dy);
        laid
    }

    /// Lay one absolutely positioned box against its containing block:
    /// §10.3.7 (widths; §10.3.8 replaced), §10.6.4 (heights; §10.6.5
    /// replaced), §10.4/§10.7 min/max re-solving, ltr. `stat` is the static
    /// position relative to the CB's padding-box origin; `flex` aligns the
    /// box in a flex container's static-position rectangle of the given
    /// size. Returns the laid fragment in ABSOLUTE coordinates plus its
    /// (already offset) anchors.
    fn lay_oof(
        &self,
        b: &BoxNode,
        cb: CbRect,
        stat: (f32, f32),
        flex: Option<(FlexStatic, f32, f32)>,
        ctx: &InlineStyle,
    ) -> (Frag, Vec<(NodeId, f32)>) {
        let s = &b.style;
        let (m, mauto) = self.margins_of(s, cb.w);
        let bp_l = s.border[LEFT] + self.pad(s, LEFT, cb.w);
        let bp_r = s.border[RIGHT] + self.pad(s, RIGHT, cb.w);
        let bp_t = s.border[TOP] + self.pad(s, TOP, cb.w);
        let bp_b = s.border[BOTTOM] + self.pad(s, BOTTOM, cb.w);
        let bp_h = bp_l + bp_r;
        let bp_v = bp_t + bp_b;
        let left = s.inset[LEFT].resolve(Some(cb.w));
        let right = s.inset[RIGHT].resolve(Some(cb.w));
        let top = s.inset[TOP].resolve(Some(cb.h));
        let bottom = s.inset[BOTTOM].resolve(Some(cb.h));
        // A replaced box's used size comes from the replaced sizing
        // algorithm (§10.3.8/§10.6.5) — its own §10.4 ratio table included —
        // before any constraint solving.
        let replaced = match &b.content {
            Content::Atomic(atom) => match &atom.kind {
                AtomKind::Img {
                    url,
                    density,
                    dimension_source,
                    ..
                } => {
                    let natural = crate::responsive_image::density_corrected_size(
                        url.as_deref()
                            .and_then(|url| super::memo::image_size(self.dom, self.images, url)),
                        *density,
                    );
                    super::replaced::size(
                        self.dom,
                        atom.node,
                        super::replaced::ImageInput {
                            density: *density,
                            dimension_source: *dimension_source,
                            natural,
                            url: url.as_deref(),
                        },
                        Some(cb.w),
                        Some(cb.h),
                        self.vp,
                    )
                    .map(|r| (r.box_w, r.box_h))
                }
                _ => None,
            },
            _ => None,
        };
        let stretch_available = [
            (cb.w - left.unwrap_or(0.) - right.unwrap_or(0.)).max(0.),
            (cb.h - top.unwrap_or(0.) - bottom.unwrap_or(0.)).max(0.),
        ];
        let positioned_size = |l: &Len, axis: usize| {
            // CSS Position 3 #abspos-layout: intrinsic/stretch sizes use
            // inset-modified available space; percentages keep the full CB.
            super::stretch::content_size(
                self.dom,
                b.node,
                s,
                l,
                axis,
                Some(stretch_available[axis]),
                Some(cb.w),
                if axis == 0 { bp_h } else { bp_v },
            )
        };
        let spec_w = |l: &Len| {
            positioned_size(l, 0)
                .or_else(|| self.intrinsic_width_value(l, b, Some(cb.w), ctx))
                .or_else(|| {
                    l.resolve(Some(cb.w))
                        .map(|v| (v - if s.border_box { bp_h } else { 0. }).max(0.))
                })
        };
        let min_w = spec_w(&s.min_width).unwrap_or(0.0);
        let max_w = match &s.max_width {
            Len::None => f32::INFINITY,
            l => spec_w(l).unwrap_or(f32::INFINITY),
        }
        .max(min_w);
        // §10.3.7's constraint: left + ml + bp + width + mr + right = cb.w.
        // Returns (left, width, margin-left) — what placement needs.
        let solve_h = |width: Option<f32>| -> (f32, f32, f32) {
            let (ml0, mr0) = (m[LEFT], m[RIGHT]);
            match (left, width, right) {
                // All three auto: auto margins → 0, left = static position,
                // width shrink-to-fit (rule 3's shape).
                (None, None, None) => {
                    let avail = cb.w - stat.0 - ml0 - mr0 - bp_h;
                    (stat.0, self.shrink_to_fit(b, avail, ctx), ml0)
                }
                // None auto: solve the margins — both auto split the rest
                // equally (negative → ml 0, ltr); over-constrained ignores
                // 'right'.
                (Some(l), Some(w), Some(r)) => {
                    let rest = cb.w - l - w - r - bp_h;
                    let ml = match (mauto[LEFT], mauto[RIGHT]) {
                        (true, true) => {
                            if rest >= 0.0 {
                                rest / 2.0
                            } else {
                                0.0
                            }
                        }
                        (true, false) => rest - mr0,
                        _ => ml0,
                    };
                    (l, w, ml)
                }
                // Rule 1: left+width auto → shrink-to-fit, solve left.
                (None, None, Some(r)) => {
                    let avail = cb.w - r - ml0 - mr0 - bp_h;
                    let w = self.shrink_to_fit(b, avail, ctx);
                    (cb.w - r - w - bp_h - ml0 - mr0, w, ml0)
                }
                // Rule 2: left+right auto → left = static position.
                (None, Some(w), None) => (stat.0, w, ml0),
                // Rule 3: width+right auto → shrink-to-fit at left.
                (Some(l), None, None) => {
                    let avail = cb.w - l - ml0 - mr0 - bp_h;
                    (l, self.shrink_to_fit(b, avail, ctx), ml0)
                }
                // Rule 4: solve left.
                (None, Some(w), Some(r)) => (cb.w - r - w - bp_h - ml0 - mr0, w, ml0),
                // Rule 5: solve width (negative → 0).
                (Some(l), None, Some(r)) => (l, (cb.w - l - r - ml0 - mr0 - bp_h).max(0.0), ml0),
                // Rule 6: solve right — placement needs nothing more.
                (Some(l), Some(w), None) => (l, w, ml0),
            }
        };
        // Writing Modes 4 #block-flow. A horizontal positioned box
        // cannot take the vertical line-sizing path. Avoid constructing
        // its text style and height basis on every cache hit. The ordinary
        // content layout below still derives the style when needed.
        let vertical = if s.vertical.is_some() {
            let vertical_inl = InlineStyle::for_box(self.dom, b.node, s, ctx, self.base);
            self.vertical_lines(
                b,
                self.height_value(&s.height, b, bp_t, bp_b, Some(cb.h), cb.w),
                Some(
                    (cb.h - top.unwrap_or(0.) - bottom.unwrap_or(0.) - bp_v - m[TOP] - m[BOTTOM])
                        .max(0.),
                ),
                &vertical_inl,
            )
        } else {
            None
        };
        // CSS Sizing 4 #aspect-ratio-automatic: an auto width with a
        // preferred aspect ratio and a definite height is transferred from
        // that height through the ratio (in the box-sizing box).
        let ratio_w = || {
            let ratio = s.aspect_ratio.filter(|ratio| *ratio > 0.0)?;
            if !s.width.is_auto() {
                return None;
            }
            // The used height: clamped by the min/max heights first.
            let min_h = self
                .height_value(&s.min_height, b, bp_t, bp_b, Some(cb.h), cb.w)
                .unwrap_or(0.0);
            let max_h = self
                .height_value(&s.max_height, b, bp_t, bp_b, Some(cb.h), cb.w)
                .unwrap_or(f32::INFINITY)
                .max(min_h);
            let height = self
                .height_value(&s.height, b, bp_t, bp_b, Some(cb.h), cb.w)?
                .clamp(min_h, max_h);
            Some(if s.border_box {
                ((height + bp_v) * ratio - bp_h).max(0.0)
            } else {
                height * ratio
            })
        };
        let (mut lx, mut used_w, mut ml) = solve_h(replaced.map(|(rw, _)| rw).or_else(|| {
            spec_w(&s.width)
                .or_else(ratio_w)
                .or_else(|| vertical.as_ref().map(|(_, w, _)| *w))
                .map(|w| w.clamp(min_w, max_w))
        }));
        if replaced.is_none() {
            // §10.4 on a SOLVED width: clamp, then re-solve with the clamped
            // value as the computed width.
            if used_w > max_w {
                (lx, used_w, ml) = solve_h(Some(max_w));
            }
            if used_w < min_w {
                (lx, used_w, ml) = solve_h(Some(min_w));
            }
        }
        // CSS Position 3 #staticpos-rect: with both insets auto, the margin
        // box (auto margins as zero) aligns in the static-position rectangle.
        let static_shift =
            |justify: Justify, rect: f32, outer: f32| justify_offsets(justify, rect - outer, 1).0;
        if let Some((align, rect_w, _)) = flex
            && left.is_none()
            && right.is_none()
        {
            lx += static_shift(align.x, rect_w, m[LEFT] + bp_h + used_w + m[RIGHT]);
        }
        // §10.6.4 heights. A height solvable BEFORE layout — specified, or
        // both insets given (rule 5) — becomes the definite content height
        // children resolve against; otherwise the content decides (§10.6.7).
        let spec_v = |l: &Len| {
            positioned_size(l, 1).or_else(|| self.height_px(l, s, bp_t, bp_b, Some(cb.h)))
        };
        let min_h = spec_v(&s.min_height).unwrap_or(0.0);
        let max_h = match &s.max_height {
            Len::None => f32::INFINITY,
            l => spec_v(l).unwrap_or(f32::INFINITY),
        }
        .max(min_h);
        let height_spec = match replaced {
            Some((_, rh)) => Some(rh),
            None => spec_v(&s.height),
        };
        let pre_h = height_spec.or(match (top, bottom, replaced) {
            (Some(t), Some(bm), None) => Some((cb.h - t - bm - m[TOP] - m[BOTTOM] - bp_v).max(0.0)),
            _ => None,
        });
        let pre_h = pre_h.or_else(|| vertical.as_ref().map(|(_, _, h)| *h));
        let def_h = pre_h.map(|v| {
            if replaced.is_some() {
                v
            } else {
                v.clamp(min_h, max_h)
            }
        });
        let (mut frag, mut anc) = self.item_frag_in_band(b, used_w, cb.w, def_h, ctx);
        let used_h = match def_h {
            Some(h) => h,
            // §10.7: the content-based height clamps; content overflows the
            // clamped box visibly (items keep their laid positions).
            None => (frag.h - bp_v).max(0.0).clamp(min_h, max_h),
        };
        frag.h = bp_v + used_h;
        // Vertical placement (§10.6.4/§10.6.5): only top + margin-top place
        // the box; over-constrained ignores 'bottom'.
        let mt_used = match (top, bottom, mauto[TOP], mauto[BOTTOM]) {
            (Some(t), Some(bm), true, true) => (cb.h - t - bm - used_h - bp_v) / 2.0,
            (Some(t), Some(bm), true, false) => cb.h - t - bm - used_h - bp_v - m[BOTTOM],
            _ => m[TOP],
        };
        let top_used = match (top, bottom) {
            (Some(t), _) => t,
            (None, Some(bm)) => cb.h - bm - used_h - bp_v - mt_used - m[BOTTOM],
            (None, None) => {
                stat.1
                    + flex.map_or(0.0, |(align, _, rect_h)| {
                        static_shift(align.y, rect_h, m[TOP] + bp_v + used_h + m[BOTTOM])
                    })
            }
        };
        // The box's own transform translation (an abspos box is never also
        // relative, so this is the whole paint offset).
        let (dx, dy) = self.paint_offset(s, cb.w, Some(cb.h), &mut frag);
        // CSS Position 3 #resolving-inset-auto: the insets that placed the
        // margin box, an `auto` one being its distance from the containing
        // block's edge (#resolving-inset-overconstraint). Auto margins are
        // zero whenever an inset is auto (CSS 2 §10.3.7, §10.6.4).
        frag.flow.used.inset = [
            top_used,
            cb.w - lx - ml - frag.w - m[RIGHT],
            cb.h - top_used - mt_used - frag.h - m[BOTTOM],
            lx,
        ];
        let x = cb.x + lx + ml + dx;
        let y = cb.y + top_used + mt_used + dy;
        Self::offset_frag(&mut frag, x, y);
        for a in &mut anc {
            a.1 += y;
        }
        (frag, anc)
    }

    /// §10.3.7's shrink-to-fit width: min(max(preferred minimum width,
    /// available width), preferred width), via the intrinsic probe.
    fn shrink_to_fit(&self, b: &BoxNode, avail: f32, ctx: &InlineStyle) -> f32 {
        let minc = self.intrinsic_w(b, IMode::Min, ctx);
        let maxc = self.intrinsic_w(b, IMode::Max, ctx).max(minc);
        let bounded_avail = avail.max(minc);
        // CSS 2.2 §10.3.5/§10.3.7 defines this comparison over real CSS
        // lengths. Nested intrinsic contributions, borders, and padding are
        // stored as f32, so a value assembled by addition can come back a few
        // representable values smaller after the inverse subtraction. Treat
        // only that floating-point noise as equality; otherwise a box sized
        // to its max-content width can spuriously take a CSS Text soft wrap.
        if super::css_px_fits(maxc, bounded_avail) {
            maxc
        } else {
            bounded_avail
        }
        .max(0.0)
    }

    /// Whether `b` establishes a new block formatting context (§9.4.1) — so its
    /// floats are contained and its border box excludes ancestor floats.
    /// Flex/grid/table items and out-of-flow boxes lay through `item_frag`,
    /// which establishes its own context directly.
    fn establishes_bfc(&self, b: &BoxNode) -> bool {
        if matches!(b.content, Content::Math(_)) {
            return true;
        }
        // CSS Containment 2 #containment-layout / #containment-paint.
        if b.style.size_container != 0
            || b.style.vertical.is_some()
            || b.style.contain_layout
            || b.style.contain_paint
        {
            return true;
        }
        if b.node == NO_NODE {
            return false;
        }
        if matches!(self.dom.tag_name(b.node), Some("button" | "fieldset"))
            && self.dom.is_html_element(b.node)
        {
            return true;
        }
        // CSS Display 3 #root / CSS2 #collapsing-margins: every Document's
        // root establishes an independent context. The marker represents that
        // same box only in a non-authoritative serialized presentation arena.
        if self.dom.is_document_element(b.node)
            || self
                .dom
                .internal_marker(b.node, "data-trust-frame-root")
                .is_some()
        {
            return true;
        }
        // CSS Display 3 #layout-specific-display: captions have a flow-root
        // inner display type, so their floats contribute to caption height.
        if matches!(
            self.dom.effective_display(b.node).as_deref(),
            Some("flow-root" | "table-caption")
        ) {
            return true;
        }
        // CSS Box Alignment 3 #distribution-block: `align-content` other than
        // `normal` makes a block container an independent formatting context.
        if self.content_align(b).is_some() {
            return true;
        }
        // css-multicol-1 #column-span: a `column-span: all` box always
        // establishes an independent formatting context.
        if self
            .dom
            .computed_value_resolved(b.node, "column-span")
            .is_some_and(|value| value.trim().eq_ignore_ascii_case("all"))
        {
            return true;
        }
        // CSS Overflow 3 #overflow-propagation: a body whose overflow went to
        // the viewport has a used overflow of `visible`.
        if self.dom.tag_name(b.node) == Some("body")
            && let Some(root) = self.dom.node(b.node).parent
            && self.dom.tag_name(root) == Some("html")
            && super::overflow::viewport_overflow_source_for(self.dom, root) == Some(b.node)
        {
            return false;
        }
        // CSS Overflow 3 §3.1: visible/clip are the non-formatting-context
        // values. In particular, unlike hidden, `overflow:clip` does *not*
        // establish an independent formatting context.
        for prop in ["overflow-x", "overflow-y", "overflow"] {
            if self
                .dom
                .computed_value_resolved(b.node, prop)
                .is_some_and(|v| {
                    v.split_whitespace()
                        .any(|v| matches!(v, "hidden" | "auto" | "scroll" | "overlay"))
                })
            {
                return true;
            }
        }
        false
    }

    /// Pre-lay one float's box (§9.5 / §10.3.5): resolve its used width (shrink-
    /// to-fit when `auto`, since a float never fills its containing block) and
    /// lay the box, returning its margin-box size + leading margins + the laid
    /// border-box fragment. The block flow owns box laying; the IFC is handed
    /// only the resulting sizes to place. `cb_w`/`cb_h` are the float's
    /// containing block (its parent block's content box).
    fn lay_float_box(
        &self,
        fb: &BoxNode,
        cb_w: f32,
        cb_h: Option<f32>,
        parent_inl: &InlineStyle,
    ) -> PrelaidFloat {
        let s = &fb.style;
        let side = s.float.unwrap_or(Side::Left);
        // §9.5: a float's `auto` margins compute to zero.
        let (m, _auto) = self.margins_of(s, cb_w);
        let bp_l = s.border[LEFT] + self.pad(s, LEFT, cb_w);
        let bp_r = s.border[RIGHT] + self.pad(s, RIGHT, cb_w);
        let bp_h = bp_l + bp_r;
        let bt = s.border[TOP] + self.pad(s, TOP, cb_w);
        let bb = s.border[BOTTOM] + self.pad(s, BOTTOM, cb_w);
        let spec_w = |l: &Len| {
            self.intrinsic_width_value(l, fb, Some(cb_w), parent_inl)
                .or_else(|| {
                    l.resolve(Some(cb_w))
                        .map(|v| (v - if s.border_box { bp_h } else { 0. }).max(0.))
                })
        };
        let min_w = spec_w(&s.min_width).unwrap_or(0.0);
        let max_w = match &s.max_width {
            Len::None => f32::INFINITY,
            l => spec_w(l).unwrap_or(f32::INFINITY),
        }
        .max(min_w);
        let content_w = match spec_w(&s.width) {
            Some(w) => w.clamp(min_w, max_w),
            None => self
                .ratio_or_auto_width(fb, [bp_h, bt, bb], cb_w, cb_h, max_w, parent_inl, || {
                    let avail = (cb_w - m[LEFT] - m[RIGHT] - bp_h).max(0.0);
                    self.shrink_to_fit(fb, avail, parent_inl)
                })
                .clamp(min_w, max_w),
        };
        // CSS 2 §10.7: min/max-height apply to floats too. `item_frag` lays
        // an imposed content height, so enforce them here, as for atomic
        // inlines: clamp a definite height, else re-lay an automatic one
        // whose laid height falls outside them.
        let min_h = self
            .height_value(&s.min_height, fb, bt, bb, cb_h, cb_w)
            .unwrap_or(0.0);
        let max_h = self
            .height_value(&s.max_height, fb, bt, bb, cb_h, cb_w)
            .unwrap_or(f32::INFINITY)
            .max(min_h);
        let def_h = self
            .height_value(&s.height, fb, bt, bb, cb_h, cb_w)
            .map(|height| height.clamp(min_h, max_h));
        let (mut frag, mut anchors) =
            self.item_frag_in_band(fb, content_w, cb_w, def_h, parent_inl);
        if def_h.is_none() {
            let natural = (frag.h - bt - bb).max(0.0);
            let clamped = natural.clamp(min_h, max_h);
            if (clamped - natural).abs() > 0.01 {
                (frag, anchors) =
                    self.item_frag_in_band(fb, content_w, cb_w, Some(clamped), parent_inl);
            }
        }
        // CSS Positioned Layout 3 §2/§3.3: `position:relative` lays the
        // box out in its ordinary formatting context first, then shifts it as
        // a purely visual effect. A float therefore keeps its unshifted margin
        // box in FloatCtx (so following floats and lines exclude the original
        // position), while its fragment, descendants, and anchors receive the
        // same paint offset as an ordinary block. `item_frag` intentionally
        // returns unshifted geometry for its other flex/grid/oof callers.
        let (dx, dy) = self.paint_offset(s, cb_w, cb_h, &mut frag);
        if dx != 0.0 || dy != 0.0 {
            Self::offset_frag(&mut frag, dx, dy);
            for anchor in &mut anchors {
                anchor.1 += dy;
            }
        }
        PrelaidFloat {
            side,
            mw: m[LEFT] + frag.w + m[RIGHT],
            mh: m[TOP] + frag.h + m[BOTTOM],
            ml: m[LEFT],
            mt: m[TOP],
            frag,
            anchors,
        }
    }

    /// Lay an ATOMIC INLINE box (`inline-block`/`-flex`/`-grid` — CSS-Display-3
    /// §2.5) as its own formatting context, ready to place on a line. Used width
    /// = an explicit `width` (clamped) else shrink-to-fit (§10.3.9); auto margins
    /// compute to 0 (§10.3.9). Same shape as `lay_float_box`, minus the float
    /// side — the IFC places it in-flow instead of pulling it aside.
    fn lay_atom_box(
        &self,
        ab: &BoxNode,
        cb_w: f32,
        cb_h: Option<f32>,
        parent_inl: &InlineStyle,
    ) -> PrelaidAtom {
        let s = &ab.style;
        let (m, _auto) = self.margins_of(s, cb_w);
        let bp_l = s.border[LEFT] + self.pad(s, LEFT, cb_w);
        let bp_r = s.border[RIGHT] + self.pad(s, RIGHT, cb_w);
        let bp_h = bp_l + bp_r;
        let bt = s.border[TOP] + self.pad(s, TOP, cb_w);
        let bb = s.border[BOTTOM] + self.pad(s, BOTTOM, cb_w);
        let spec_w = |l: &Len| {
            self.intrinsic_width_value(l, ab, Some(cb_w), parent_inl)
                .or_else(|| {
                    l.resolve(Some(cb_w))
                        .map(|v| (v - if s.border_box { bp_h } else { 0. }).max(0.))
                })
        };
        let min_w = spec_w(&s.min_width).unwrap_or(0.0);
        let max_w = match &s.max_width {
            Len::None => f32::INFINITY,
            l => spec_w(l).unwrap_or(f32::INFINITY),
        }
        .max(min_w);
        let content_w = match spec_w(&s.width) {
            Some(w) => w.clamp(min_w, max_w),
            None => {
                let avail = (cb_w - m[LEFT] - m[RIGHT] - bp_h).max(0.0);
                // HTML Rendering §15.5.13 gives MARQUEE an inline-block
                // principal box, but interoperable marquee widgets use the
                // available inline size for an authored auto width and
                // separately measure their contents at max-content. Treating
                // it as an ordinary shrink-to-fit inline-block collapsed the
                // viewport to the moving text, so a loop restarted partway
                // across the containing block instead of at its start edge.
                // CSS Pseudo 4 §4.1 makes ::before/::after fully styleable,
                // so an `inline-block` pseudo reaches this path as a generated
                // box with no DOM node. The WHATWG HTML Rendering §15.5.13
                // available-size exception applies only to an actual MARQUEE
                // element; anonymous/generated atom boxes use shrink-to-fit.
                if ab.node != NO_NODE && self.dom.tag_name(ab.node) == Some("marquee") {
                    avail.clamp(min_w, max_w)
                } else if let Some(replaced) = self.replaced_box(ab, cb_w, cb_h) {
                    // A stacking context does not make an inline replaced
                    // element an inline-block: it keeps its own used size
                    // against the containing block (a ratio-only SVG fills
                    // it; archive.org's filtered media icons). Its min/max
                    // widths already apply.
                    replaced.box_w.max(0.0)
                } else {
                    self.ratio_or_auto_width(
                        ab,
                        [bp_h, bt, bb],
                        cb_w,
                        cb_h,
                        max_w,
                        parent_inl,
                        || self.shrink_to_fit(ab, avail, parent_inl),
                    )
                    .clamp(min_w, max_w)
                }
            }
        };
        // CSS Sizing 3 #min-size-properties/#max-size-properties also apply
        // to atomic inlines. `item_frag` accepts an imposed content height;
        // its callers must enforce the box's own constraints. In particular,
        // an auto-height inline-flex button must not ignore min-height.
        let min_h = self
            .height_value(&s.min_height, ab, bt, bb, cb_h, cb_w)
            .unwrap_or(0.0);
        let max_h = self
            .height_value(&s.max_height, ab, bt, bb, cb_h, cb_w)
            .unwrap_or(f32::INFINITY)
            .max(min_h);
        let def_h = self
            .height_value(&s.height, ab, bt, bb, cb_h, cb_w)
            .map(|height| height.clamp(min_h, max_h));
        let (mut frag, mut anchors) =
            self.item_frag_in_band(ab, content_w, cb_w, def_h, parent_inl);
        if def_h.is_none() {
            let natural = (frag.h - bt - bb).max(0.0);
            let clamped = natural.clamp(min_h, max_h);
            if (clamped - natural).abs() > 0.01 {
                (frag, anchors) =
                    self.item_frag_in_band(ab, content_w, cb_w, Some(clamped), parent_inl);
            }
        }
        // CSS 2 §10.8.1, refined by CSS Align 3 #baseline-export: export
        // the last normal-flow line unless this is a block-axis scroll
        // container. Overflow:clip does not create a scroll container.
        // Inspect fragments before this box's relative/transform offset.
        let value = |prop| match s.pseudo {
            Some((origin, pseudo)) => self.dom.pseudo_style(origin, pseudo, prop),
            None if ab.node != NO_NODE => self.dom.computed_value_resolved(ab.node, prop),
            None => None,
        };
        let shorthand = value("overflow").unwrap_or_else(|| "visible".into());
        let mut tokens = shorthand.split_whitespace();
        let x = tokens.next().unwrap_or("visible");
        let y = tokens.next().unwrap_or(x);
        let x = value("overflow-x").unwrap_or_else(|| x.into());
        let y = value("overflow-y").unwrap_or_else(|| y.into());
        let scrollable = |axis: &str| matches!(axis, "hidden" | "auto" | "scroll" | "overlay");
        let scrolls_block = scrollable(&y) || (y == "visible" && scrollable(&x));
        // CSS Containment 2 #containment-layout: a layout containment box
        // has no baseline for vertical-align.
        let baseline = if s.contain_layout {
            None
        } else if let Some(baseline) = frag.flow.baseline {
            Some(m[TOP] + baseline)
        } else if matches!(ab.content, Content::Flex(_) | Content::Grid(_)) {
            // CSS Inline 3 #baseline-source: `auto` aligns an inline flex
            // or grid container by its first baseline set.
            self.container_first_baseline(ab, &frag)
                .map(|baseline| m[TOP] + baseline)
        } else {
            ((matches!(ab.content, Content::Blocks(_) | Content::Inlines(_))
                || matches!(&ab.content, Content::Atomic(atom) if matches!(atom.kind, AtomKind::Control { .. })))
                && !scrolls_block)
                .then(|| inline_block_baseline(self.dom, &frag).map(|baseline| m[TOP] + baseline))
                .flatten()
        };
        // CSS Transforms 1 #transform-rendering and CSS Position 3
        // #relpos-insets: visual offsets move the atomic inline's fragment,
        // descendants, and anchors, but not its margin-box space on the line.
        // `item_frag` returns unshifted geometry, just as for flex items and
        // floats. Apply the same offset here before placing it on its line.
        let (dx, dy) = self.paint_offset(s, cb_w, cb_h, &mut frag);
        if dx != 0.0 || dy != 0.0 {
            Self::offset_frag(&mut frag, dx, dy);
            for anchor in &mut anchors {
                anchor.1 += dy;
            }
        }
        let ruby_underside = if matches!(ab.content, Content::RubyColumn(_)) {
            frag.children
                .first()
                .map_or(0., |base| (frag.y + frag.h - base.y - base.h).max(0.))
        } else {
            0.
        };
        PrelaidAtom {
            ruby_underside,
            mw: m[LEFT] + frag.w + m[RIGHT],
            mh: m[TOP] + frag.h + m[BOTTOM],
            ml: m[LEFT],
            mt: m[TOP],
            baseline,
            frag,
            anchors,
        }
    }

    /// Lay one inline formatting context that may contain floats (§9.5): pre-lay
    /// the floats it holds (in the order the IFC meets them), run the line
    /// breaker against the shared `fc` so the line boxes shorten beside them,
    /// then offset each placed float's border-box fragment to its resolved
    /// position. Returns the line boxes plus the anchor/out-of-flow marks and
    /// the positioned float fragments (in the same content frame the caller
    /// gave, so it can splice them straight into its children). `content_top_y`
    /// is where the first line box lands (floats can be no higher — §9.5.1).
    #[allow(clippy::too_many_arguments)]
    fn lay_inlines<'t>(
        &self,
        inls: &'t [Inline],
        content_x: f32,
        content_top_y: f32,
        content_w: f32,
        cb_h: Option<f32>,
        align: super::style::Align2,
        indent_px: f32,
        marker: Option<&str>,
        marker_image: Option<&str>,
        inl: &InlineStyle,
        fc: &mut FloatCtx,
        line_clamp: Option<usize>,
        end_padding: f32,
    ) -> InlineLaid<'t> {
        let _profile = super::diagnostics::enter(super::diagnostics::Op::Inline);
        // This content's first line holds a pending outside marker; floats
        // and inline-blocks laid below do not.
        let first_line_ascent = self.marker_line.take();
        // Pre-lay every float in walk order; `boxes[k]` is the k-th one the IFC
        // meets, `prelaid[k]` its laid fragment.
        let mut float_nodes: Vec<(&'t BoxNode, InlineStyle)> = Vec::new();
        collect_floats(self.dom, self.base, inls, inl, &mut float_nodes);
        let mut prelaid: Vec<Option<PrelaidFloat>> = Vec::with_capacity(float_nodes.len());
        let mut boxes: Vec<FloatBox> = Vec::with_capacity(float_nodes.len());
        for (fb, fctx) in &float_nodes {
            let pf = self.lay_float_box(fb, content_w, cb_h, fctx);
            boxes.push(FloatBox {
                side: pf.side,
                mw: pf.mw,
                mh: pf.mh,
                clear: fb.style.clear,
            });
            prelaid.push(Some(pf));
        }
        // Pre-lay every atomic inline box (inline-block/-flex/-grid) as its own
        // formatting context; the IFC reserves its margin box on the line
        // and reports where it landed, so we splice the content fragment there.
        let mut atom_nodes: Vec<(&'t BoxNode, InlineStyle)> = Vec::new();
        collect_atom_boxes(self.dom, self.base, inls, inl, &mut atom_nodes);
        let mut prelaid_atoms: Vec<PrelaidAtom> = Vec::with_capacity(atom_nodes.len());
        let mut atom_sizes: Vec<AtomBoxSize> = Vec::with_capacity(atom_nodes.len());
        let mut push = |pa: PrelaidAtom, continues: bool| {
            atom_sizes.push(AtomBoxSize {
                width: pa.mw.max(0.),
                height: pa.mh.max(0.),
                baseline: pa.baseline,
                continues,
            });
            prelaid_atoms.push(pa);
        };
        for (ab, actx) in &atom_nodes {
            let pa = self.lay_atom_box(ab, content_w, cb_h, actx);
            if !super::css_px_fits(pa.mw, content_w)
                && let Some(groups) = self.split_ruby(ab, content_w, actx)
            {
                for (index, part) in groups.iter().enumerate() {
                    push(
                        self.lay_atom_box(part, content_w, cb_h, actx),
                        index + 1 < groups.len(),
                    );
                }
            } else {
                push(pa, false);
            }
        }
        // CSS Text 3 #valdef-text-align-last-auto: justified text's last line
        // is start-aligned, which is the right edge in right-to-left text.
        let text = TextSource::of(inl);
        let align_last = super::style::block_align_last(self.dom, text).or_else(|| {
            (align == super::style::Align2::Justify && super::style::right_to_left(self.dom, text))
                .then_some(super::style::Align2::Right)
        });
        let rtl = super::style::right_to_left(self.dom, text);
        // One line layout of this content; `inset` narrows line breaking
        // from line `from` on (CSS Text 4 #text-wrap-style).
        let lay = |fc: &mut FloatCtx, inset: f32, from: usize| {
            let mut ifc = Ifc::new(
                self.dom,
                self.base,
                self.images,
                self.forms,
                self.vp,
                content_w,
                cb_h,
                align,
                indent_px,
                Some(FloatEnv {
                    fc,
                    boxes: &boxes,
                    left_x: content_x,
                    top_y: content_top_y,
                }),
                &atom_sizes,
            );
            if let Some(align_last) = align_last {
                ifc.set_align_last(align_last);
            }
            ifc.set_rtl(rtl);
            ifc.enable_bidi(inl.node);
            ifc.set_first_line_ascent(first_line_ascent);
            ifc.inside_marker(marker, marker_image, inl);
            ifc.set_break_inset(inset, from);
            ifc.run(inls, inl);
            ifc.finish()
        };
        let (inset, from) = wrap_style_inset(inl, content_w, line_clamp, |inset, from| {
            lay(&mut fc.clone(), inset, from).0
        })
        .unwrap_or((0.0, 0));
        let (mut lines, marks, oofs, placements, atom_places) = lay(fc, inset, from);
        if end_padding > 0.
            && !prelaid_atoms.is_empty()
            && let Some((line, before)) = lines.split_last_mut()
            && !line.atom_boxes.is_empty()
        {
            // CSS Ruby 1 #line-height: the final under-annotation can
            // occupy end padding. Never consume another box's space or
            // undo the clearance of a final inline break (CSS 2 §9.5.2).
            let last = &prelaid_atoms[prelaid_atoms.len().saturating_sub(line.atom_boxes.len())..];
            if last.iter().any(|pa| pa.ruby_underside > 0.) {
                let mut bottom = line.height - end_padding;
                for (piece, pa) in line.atom_boxes.iter().zip(last) {
                    bottom = bottom.max(piece.y + piece.box_height - pa.ruby_underside);
                }
                for piece in &line.pieces {
                    bottom = bottom.max(piece.y + piece.box_height);
                }
                let top = content_top_y
                    + before.iter().map(|l| l.gap_before + l.height).sum::<f32>()
                    + line.gap_before;
                for empty in &line.empty_boxes {
                    bottom = bottom
                        .max(fc.clear_y(super::float::clear_of(self.dom, empty.entry.key.0)) - top);
                }
                let descent = (line.height - bottom).clamp(0., line.descent.max(0.));
                line.height -= descent;
                line.descent -= descent;
            }
        }
        if lines.is_empty() {
            self.marker_line.set(first_line_ascent);
        }
        // Place each float's fragment: its margin-box top-left is the IFC's
        // resolved position, the border box sits inside it by the leading
        // margins.
        let mut float_frags = Vec::new();
        let mut float_anchors = Vec::new();
        for pl in placements {
            let Some(mut pf) = prelaid.get_mut(pl.index).and_then(|s| s.take()) else {
                continue;
            };
            let bx = pl.x + pf.ml;
            let by = pl.y + pf.mt;
            Self::offset_frag(&mut pf.frag, bx, by);
            for a in &mut pf.anchors {
                a.1 += by;
            }
            float_anchors.append(&mut pf.anchors);
            // Flag it for Appendix E step 5 (unless it already forms its own
            // stacking context / is positioned, in which case the painter's
            // sc/positioned checks route it normally).
            pf.frag.paint.float = true;
            float_frags.push(pf.frag);
        }
        // Splice each atomic inline box's content fragment at its line spot.
        // Line tops are `content_top_y` + the cumulative line heights (the exact
        // ys `emit_lines` will assign), so these frags are positioned absolutely
        // in the content frame like floats and the caller just appends them.
        let mut line_tops = Vec::with_capacity(lines.len());
        {
            let mut y = content_top_y;
            for l in &lines {
                y += l.gap_before;
                line_tops.push(y);
                y += l.height;
            }
        }
        debug_assert_eq!(atom_places.len(), prelaid_atoms.len());
        let mut atom_frags = Vec::with_capacity(atom_places.len());
        for (pl, mut pa) in atom_places.into_iter().zip(prelaid_atoms) {
            // The placeholder's margin-box top-left → the border box sits inside
            // it by the leading margins.
            let bx = content_x + pl.x + pa.ml;
            let by = line_tops.get(pl.line).copied().unwrap_or(content_top_y) + pl.y + pa.mt;
            Self::offset_frag(&mut pa.frag, bx, by);
            // CSS 2 §10.1 item 4: the positioned inline box around this
            // atomic inline contains the absolutely positioned boxes inside
            // it that none of its own boxes contains.
            if let Some([x, y, w, h]) = pl.inline_cb {
                adopt_inline_cb(&mut pa.frag, [content_x + x, content_top_y + y, w, h]);
            }
            for a in &mut pa.anchors {
                a.1 += by;
            }
            // The atom box's inner anchors ride out with the float anchors (both
            // become `cur.anchors` in the caller).
            float_anchors.append(&mut pa.anchors);
            pa.frag.flow.inline_box = true;
            atom_frags.push(pa.frag);
        }
        InlineLaid {
            lines,
            marks,
            oofs,
            float_frags,
            float_anchors,
            atom_frags,
        }
    }

    pub(super) fn multicol_inputs(
        &self,
        id: NodeId,
        u: f32,
    ) -> Option<(Option<usize>, Option<f32>, f32)> {
        if id == NO_NODE {
            return None;
        }
        let vunits = crate::layout2::Units::used(self.dom, id);
        let count = self
            .dom
            .computed_value_resolved(id, "column-count")
            .and_then(|v| v.trim().parse::<usize>().ok())
            .filter(|&c| c > 0);
        let width = self
            .dom
            .computed_value_resolved(id, "column-width")
            .filter(|v| !v.trim().eq_ignore_ascii_case("auto"))
            .and_then(|v| Len::parse(v.trim(), vunits, self.vp))
            .and_then(|l| l.resolve(None))
            .filter(|&w| w > 0.0);
        if count.is_none() && width.is_none() {
            return None; // `column-width: auto` and `column-count: auto` ⇒ not multicol
        }
        // `column-gap: normal` = 1em; a length/percentage resolves against U.
        let gap = match self
            .dom
            .computed_value_resolved(id, "column-gap")
            .as_deref()
            .map(str::trim)
        {
            None | Some("") | Some("normal") => vunits.used_font_size(),
            Some(v) => Len::parse(v, vunits, self.vp)
                .and_then(|l| l.resolve(Some(u)))
                .unwrap_or(vunits.used_font_size()),
        }
        .max(0.0);
        Some((count, width, gap))
    }

    /// Whether `id` establishes a multi-column container and, if so, its used
    /// column count `N`, column content width `W`, and gap (css-multicol-1
    /// §3.4). `None` when neither `column-width` nor `column-count` is set, or
    /// the resolved count is 1 (a single column is plain block flow). `u` is the
    /// container's content width.
    fn resolve_multicol(&self, id: NodeId, u: f32) -> Option<(usize, f32, f32)> {
        let (count, width, gap) = self.multicol_inputs(id, u)?;
        // §3.4 used count.
        let n = match (width, count) {
            (None, Some(c)) => c,
            (Some(w), None) => (((u + gap) / (w + gap)).floor().max(1.0)) as usize,
            (Some(w), Some(c)) => c.min((((u + gap) / (w + gap)).floor().max(1.0)) as usize),
            (None, None) => return None,
        }
        .max(1);
        if n <= 1 {
            return None; // one column is identical to normal block flow
        }
        let w = ((u - (n - 1) as f32 * gap) / n as f32).max(0.0);
        Some((n, w, gap))
    }

    /// Lay a multi-column container's content (css-multicol-1): lay the content
    /// ONCE as ordinary block/inline flow at the column content width `col_w`,
    /// then choose the column starts among the content's break opportunities
    /// (CSS Fragmentation 3 #breaking-rules) and move each fragment into its
    /// column (`place_in_columns`). Forced breaks start new columns. With an
    /// unconstrained column height the columns balance (#cf, the least height
    /// for `n` columns); a definite `limit` (the container's used content
    /// height) is the column height, which `column-fill: auto` fills
    /// sequentially, and content that does not fit continues in overflow
    /// columns in the inline direction (#overflow-columns). `content_top` is
    /// the content-box top; column k sits at `content_x + k·(col_w + gap)`.
    #[allow(clippy::too_many_arguments)]
    fn lay_multicol(
        &self,
        b: &BoxNode,
        content_x: f32,
        content_top: f32,
        n: usize,
        col_w: f32,
        gap_px: f32,
        cb_h: Option<f32>,
        limit: Option<f32>,
        inl: &InlineStyle,
    ) -> MulticolLaid {
        // ---- lay the content once, as a single tall column at col_w ----
        // A multicol container establishes an independent formatting context.
        let mut cur = Cursor {
            y: content_top,
            ..Default::default()
        };
        let mut sub_fc = FloatCtx::new();
        let mut single: Vec<Frag> = Vec::new();
        match &b.content {
            Content::Blocks(kids) => {
                for k in kids {
                    single.push(self.block(k, content_x, col_w, cb_h, &mut cur, inl, &mut sub_fc));
                }
            }
            Content::Inlines(inls) => {
                let laid = self.lay_inlines(
                    inls,
                    content_x,
                    content_top,
                    col_w,
                    cb_h,
                    block_align(self.dom, TextSource::of(inl)),
                    self.indent_px(TextSource::of(inl), col_w),
                    (b.marker_inside).then_some(b.marker.as_deref()).flatten(),
                    (b.marker_inside)
                        .then_some(b.marker_image.as_deref())
                        .flatten(),
                    inl,
                    &mut sub_fc,
                    b.style.line_clamp,
                    0.,
                );
                self.emit_lines(laid.lines, content_x, &mut cur, &mut single);
                single.extend(laid.float_frags);
                cur.anchors.extend(laid.float_anchors);
            }
            // Multicol applies only to block containers; other content types
            // never reach here (`resolve_multicol` gates the caller).
            _ => {}
        }
        let mut end = cur.flush().max(content_top);
        if !sub_fc.is_empty() {
            end = end.max(sub_fc.bottom());
        }
        let anchors = std::mem::take(&mut cur.anchors);
        let container = if b.node == NO_NODE { inl.node } else { b.node };
        let balance = !self
            .dom
            .computed_value_resolved(container, "column-fill")
            .is_some_and(|value| value.trim().eq_ignore_ascii_case("auto"));
        let step = col_w + gap_px;

        // ---- multi-column lines and spanners (css-multicol-1 #column-span) ----
        // A spanner takes its content out of the columns: the content before
        // it balances in one multi-column line, the spanner lays at the full
        // content width below that line, and the content after it starts a
        // new multi-column line.
        let spanners = self.column_spanners(b, inl);
        let mut rows: Vec<MulticolSegment> = Vec::new();
        let mut pending = single;
        let mut pending_anchors = anchors;
        let mut segment_start = content_top;
        let mut spanner_boxes = Vec::new();
        for (spanner, parent_inl) in &spanners {
            let Some((top, bottom)) = find_fragment_extent(&pending, spanner.node) else {
                continue;
            };
            let (mut before, mut after) = (Vec::new(), Vec::new());
            split_at_spanner(pending, spanner.node, top, &mut before, &mut after);
            let in_flow = |f: &&Frag| !matches!(f.kind, FragKind::Oof(..) | FragKind::Fixed(_));
            let before_end = before
                .iter()
                .filter(in_flow)
                .map(|f| f.y + f.h)
                .fold(segment_start, f32::max);
            let next_start = after
                .iter()
                .filter(in_flow)
                .map(|f| f.y)
                .fold(f32::INFINITY, f32::min)
                .min(end)
                .max(bottom);
            let (mut before_anchors, mut after_anchors) = (Vec::new(), Vec::new());
            for anchor in pending_anchors {
                if self.within(anchor.0, spanner.node) {
                    continue;
                }
                if anchor.1 < bottom {
                    before_anchors.push(anchor);
                } else {
                    after_anchors.push(anchor);
                }
            }
            rows.push((before, before_anchors, segment_start, before_end));
            spanner_boxes.push((spanner.clone(), parent_inl.clone()));
            pending = after;
            pending_anchors = after_anchors;
            segment_start = next_start;
        }
        rows.push((
            pending,
            pending_anchors,
            segment_start,
            end.max(segment_start),
        ));

        let mut out: Vec<Frag> = Vec::new();
        let mut out_anchors = Vec::new();
        let mut lines = Vec::new();
        let mut y = content_top;
        let content_w = n as f32 * col_w + n.saturating_sub(1) as f32 * gap_px;
        let row_count = rows.len();
        for (index, (frags, mut anchors, start, finish)) in rows.into_iter().enumerate() {
            let last_row = index + 1 == row_count;
            // ---- the column starts (css-multicol-1 #cf, css-break-3) ----
            // Lines before a spanner always balance; column-fill applies to
            // the last line, and a constrained height to what remains of it.
            let mut breaks = ColumnBreaks::default();
            self.column_breaks(&frags, false, container, &mut breaks);
            let row_limit = if last_row {
                limit.map(|limit| (limit - (y - content_top)).max(0.0))
            } else {
                None
            };
            let (starts, row_height) = column_starts(
                &breaks,
                start,
                finish,
                n,
                row_limit,
                !last_row || balance || row_limit.is_none(),
            );
            for a in &mut anchors {
                let k = column_of(&starts, a.1);
                a.1 += y - starts[k];
            }
            out_anchors.append(&mut anchors);
            let mut bottoms = vec![y; starts.len()];
            let mut filled = vec![false; starts.len()];
            for f in frags {
                place_in_columns(f, &starts, step, y, &mut bottoms, &mut filled, &mut out);
            }
            // CSS Fragmentation 3 #break-margins truncates margins at a
            // column break; the last column keeps the content's own end.
            let last = starts.len() - 1;
            let tallest = bottoms[..last]
                .iter()
                .map(|bottom| bottom - y)
                .fold(finish - starts[last], f32::max)
                .max(0.0);
            let height = if row_limit.is_some() {
                row_height
            } else {
                tallest
            };
            lines.push(MulticolLine {
                top: y - content_top,
                height,
                filled,
            });
            y += height;
            if let Some((spanner, parent_inl)) = spanner_boxes.get(index).filter(|_| !last_row) {
                // The spanner, an independent formatting context, at the
                // multicol container's content width.
                let mut cursor = Cursor {
                    y,
                    ..Default::default()
                };
                let mut fc = FloatCtx::new();
                out.push(self.block(
                    spanner,
                    content_x,
                    content_w,
                    cb_h,
                    &mut cursor,
                    parent_inl,
                    &mut fc,
                ));
                out_anchors.append(&mut cursor.anchors);
                y = cursor.flush();
            }
        }
        MulticolLaid {
            frags: out,
            height: (y - content_top).max(0.0),
            anchors: out_anchors,
            lines,
            col_w,
            gap: gap_px,
        }
    }

    /// css-multicol-1 #column-span: the spanners of a multicol container —
    /// in-flow block-level descendants with `column-span: all` in its own
    /// block formatting context — in tree order, with the inline style of
    /// their parent.
    fn column_spanners(&self, b: &BoxNode, inl: &InlineStyle) -> Vec<(SharedBox, InlineStyle)> {
        let mut out = Vec::new();
        let Content::Blocks(kids) = &b.content else {
            return out;
        };
        for k in kids {
            if k.style.float.is_some() || k.style.position.out_of_flow() {
                continue;
            }
            if k.node != NO_NODE
                && self
                    .dom
                    .computed_value_resolved(k.node, "column-span")
                    .is_some_and(|value| value.trim().eq_ignore_ascii_case("all"))
            {
                out.push((k.clone(), inl.clone()));
                continue;
            }
            if matches!(k.content, Content::Blocks(_))
                && !self.establishes_bfc(k)
                && self.resolve_multicol(k.node, 1.0e6).is_none()
            {
                let child_inl = if k.node == NO_NODE {
                    inl.clone()
                } else {
                    InlineStyle::derive(self.dom, k.node, inl, self.base)
                };
                out.extend(self.column_spanners(k, &child_inl));
            }
        }
        out
    }

    /// Whether `node` is `ancestor` or one of its descendants.
    fn within(&self, node: NodeId, ancestor: NodeId) -> bool {
        let mut current = Some(node);
        while let Some(id) = current {
            if id == ancestor {
                return true;
            }
            current = self.dom.node(id).parent;
        }
        false
    }

    /// CSS Fragmentation 3 #possible-breaks and #unforced-breaks for a
    /// multi-column flow laid as one tall column: class A points before each
    /// in-flow block-level box after the first among its siblings, class B
    /// points between line boxes, and forced breaks (`column`, and css-break-4's
    /// `always`/`all`) where a `break-before`/`break-after` applied to or
    /// propagated to the adjoining boxes demands one. Table cells, floats,
    /// atomic inlines, out-of-flow boxes and scroll containers (monolithic)
    /// are not descended into. `avoid_inside`: an ancestor's `break-inside`
    /// avoids column breaks; `container` supplies `orphans`/`widows`.
    fn column_breaks(
        &self,
        frags: &[Frag],
        avoid_inside: bool,
        container: NodeId,
        out: &mut ColumnBreaks,
    ) {
        let dom = self.dom;
        let block = |f: &Frag| {
            matches!(f.kind, FragKind::Block)
                && !f.paint.float
                && !f.paint.outside_marker
                && (f.node == NO_NODE
                    || !dom
                        .effective_display(f.node)
                        .is_some_and(|display| display.starts_with("inline")))
        };
        let count = |property: &str| {
            dom.computed_value_resolved(container, property)
                .and_then(|value| value.trim().parse::<usize>().ok())
                .filter(|&n| n > 0)
                .unwrap_or(2)
        };
        let (orphans, widows) = (count("orphans"), count("widows"));
        let lines = frags
            .iter()
            .filter(|f| matches!(f.kind, FragKind::Line(_)) && !f.paint.outside_marker)
            .count();
        let mut line = 0;
        let mut previous: Option<&Frag> = None;
        for f in frags {
            if matches!(f.kind, FragKind::Line(_)) && !f.paint.outside_marker {
                // Rule 3 (orphans, widows) and Rule 4 (break-inside).
                if line > 0 {
                    let tier = if avoid_inside {
                        2
                    } else if line >= orphans && lines - line >= widows {
                        0
                    } else {
                        1
                    };
                    out.points.push(ColumnBreak { y: f.y, tier });
                }
                line += 1;
            } else if block(f) {
                if let Some(previous) = previous {
                    let after = self.break_after(previous);
                    let before = self.break_before(f);
                    if after == BreakValue::Force || before == BreakValue::Force {
                        out.forced.push(f.y);
                    } else {
                        // Rules 1 and 2.
                        let avoided = after == BreakValue::Avoid
                            || before == BreakValue::Avoid
                            || avoid_inside;
                        out.points.push(ColumnBreak {
                            y: f.y,
                            tier: if avoided { 2 } else { 0 },
                        });
                    }
                }
                previous = Some(f);
                let monolithic = f
                    .children
                    .iter()
                    .any(|c| matches!(c.kind, FragKind::TableCell(_)))
                    || f.paint.overflow.iter().any(|overflow| {
                        matches!(
                            overflow,
                            super::overflow::Overflow::Auto | super::overflow::Overflow::Scroll
                        )
                    });
                if !monolithic {
                    let avoid = avoid_inside
                        || (f.node != NO_NODE
                            && dom
                                .computed_value_resolved(f.node, "break-inside")
                                .is_some_and(|value| {
                                    matches!(
                                        value.trim().to_ascii_lowercase().as_str(),
                                        "avoid" | "avoid-column"
                                    )
                                }));
                    let inner = if f.node == NO_NODE { container } else { f.node };
                    self.column_breaks(&f.children, avoid, inner, out);
                }
            }
        }
    }

    /// CSS Containment 2 #containment-layout: forced breaks inside a layout
    /// containment box do not propagate to its parent.
    fn traps_breaks(&self, f: &Frag) -> bool {
        f.node != NO_NODE && self.dom.used_containment(f.node).layout
    }

    /// CSS Fragmentation 3 #break-propagation: a box's `break-before`, with
    /// that of its first in-flow block child (and so on down).
    fn break_before(&self, f: &Frag) -> BreakValue {
        let own = BreakValue::of(self.dom, f.node, "break-before");
        if self.traps_breaks(f) {
            return own;
        }
        let first = f.children.iter().find(|c| {
            matches!(c.kind, FragKind::Block | FragKind::Line(_))
                && !c.paint.float
                && !c.paint.outside_marker
        });
        match first {
            Some(child) if matches!(child.kind, FragKind::Block) => {
                own.combine(self.break_before(child))
            }
            _ => own,
        }
    }

    /// css-multicol-1 #crs: the rules `laid` paints, relative to the
    /// container's border box whose content box starts at (`dx`, `dy`), or
    /// none when its rule style is `none`/`hidden` or no two adjacent
    /// columns both have content.
    fn column_rules(
        &self,
        b: &BoxNode,
        laid: &MulticolLaid,
        dx: f32,
        dy: f32,
    ) -> Option<std::sync::Arc<ColumnRules>> {
        if b.node == NO_NODE {
            return None;
        }
        let style = self
            .dom
            .computed_value_resolved(b.node, "column-rule-style")?;
        if matches!(
            style.trim().to_ascii_lowercase().as_str(),
            "none" | "hidden"
        ) {
            return None;
        }
        // <line-width>: thin, medium, thick or a non-negative length,
        // snapped as a border width (#snap-a-length-as-a-border-width).
        let width = match self
            .dom
            .computed_value_resolved(b.node, "column-rule-width")
            .map(|value| value.trim().to_ascii_lowercase())
            .as_deref()
        {
            Some("thin") => 1.0,
            Some("thick") => 5.0,
            None | Some("medium") => 3.0,
            Some(value) => Len::parse(
                value,
                crate::layout2::Units::used(self.dom, b.node),
                self.vp,
            )
            .and_then(|length| length.resolve(None))
            .unwrap_or(3.0)
            .max(0.0),
        };
        let width = if width > 0.0 && width < 1.0 {
            1.0
        } else {
            width.floor()
        };
        let lines: Vec<[f32; 3]> = laid
            .rule_lines()
            .into_iter()
            .map(|[x, y, h]| [x + dx, y + dy, h])
            .collect();
        (width > 0.0 && !lines.is_empty())
            .then(|| std::sync::Arc::new(ColumnRules { width, lines }))
    }

    /// `break-after`, with that of the last in-flow block child.
    fn break_after(&self, f: &Frag) -> BreakValue {
        let own = BreakValue::of(self.dom, f.node, "break-after");
        if self.traps_breaks(f) {
            return own;
        }
        let last = f.children.iter().rev().find(|c| {
            matches!(c.kind, FragKind::Block | FragKind::Line(_))
                && !c.paint.float
                && !c.paint.outside_marker
        });
        match last {
            Some(child) if matches!(child.kind, FragKind::Block) => {
                own.combine(self.break_after(child))
            }
            _ => own,
        }
    }
}

/// One multi-column container's laid content: the column-placed fragments,
/// its used content height, its anchors, which columns hold content, and the
/// geometry its column rules follow (css-multicol-1 #column-gaps-and-rules).
pub(super) struct MulticolLaid {
    frags: Vec<Frag>,
    height: f32,
    anchors: Vec<(NodeId, f32)>,
    lines: Vec<MulticolLine>,
    col_w: f32,
    gap: f32,
}

/// The tall column's content of one multi-column line before placement:
/// its fragments, anchors, and start and end in the tall column.
type MulticolSegment = (Vec<Frag>, Vec<(NodeId, f32)>, f32, f32);

/// One multi-column line (css-multicol-1 #multi-column-line): its top
/// relative to the content box, its column height, and which of its
/// columns hold content.
struct MulticolLine {
    top: f32,
    height: f32,
    filled: Vec<bool>,
}

impl MulticolLaid {
    /// The rules between adjacent columns of a line that both have content,
    /// relative to the content box's top-left corner (x of each rule's
    /// center), each the line's column height long.
    fn rule_lines(&self) -> Vec<[f32; 3]> {
        let step = self.col_w + self.gap;
        self.lines
            .iter()
            .flat_map(|line| {
                line.filled
                    .windows(2)
                    .enumerate()
                    .filter(|(_, pair)| pair[0] && pair[1])
                    .map(move |(k, _)| {
                        [
                            k as f32 * step + self.col_w + self.gap / 2.0,
                            line.top,
                            line.height,
                        ]
                    })
            })
            .collect()
    }
}

/// The column rules a multi-column container paints (css-multicol-1 #crs):
/// their used width and, per rule, its center x and top y relative to the
/// container's border box, and its length.
#[derive(Clone, Debug, PartialEq)]
pub(crate) struct ColumnRules {
    pub width: f32,
    pub lines: Vec<[f32; 3]>,
}

/// A possible column break in the tall column (CSS Fragmentation 3
/// #possible-breaks): tier 0 is allowed by every rule, tier 1 only once
/// Rule 3 (orphans/widows) is dropped, tier 2 only once Rules 1, 2 and 4
/// (the `avoid` values) are dropped (#unforced-breaks).
#[derive(Clone, Copy, Debug)]
struct ColumnBreak {
    y: f32,
    tier: u8,
}

#[derive(Default)]
struct ColumnBreaks {
    points: Vec<ColumnBreak>,
    forced: Vec<f32>,
}

/// The column-break meaning of a `break-before`/`break-after` value
/// (CSS Fragmentation 3 #break-between): page and region values have no
/// effect in a continuous multi-column context.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
enum BreakValue {
    Auto,
    Avoid,
    Force,
}

impl BreakValue {
    fn of(dom: &Dom, node: NodeId, property: &str) -> Self {
        if node == NO_NODE {
            return Self::Auto;
        }
        match dom
            .computed_value_resolved(node, property)
            .map(|value| value.trim().to_ascii_lowercase())
            .as_deref()
        {
            Some("column" | "always" | "all") => Self::Force,
            Some("avoid" | "avoid-column") => Self::Avoid,
            _ => Self::Auto,
        }
    }

    /// #forced-breaks: a forced value wins over an avoid value.
    fn combine(self, other: Self) -> Self {
        self.max(other)
    }
}

/// css-multicol-1 #cf with css-break-3 #breaking-rules: the start of each
/// column, in the single tall column's coordinates, and the column height.
/// Forced breaks start new columns. Balancing finds the least height for
/// which the content fits `n` columns at breaks every rule allows; a
/// `limit` caps the height (and is the height when not balancing), and
/// then rules are dropped in order where a column would otherwise
/// overflow, and columns beyond `n` are overflow columns.
fn column_starts(
    breaks: &ColumnBreaks,
    top: f32,
    end: f32,
    n: usize,
    limit: Option<f32>,
    balance: bool,
) -> (Vec<f32>, f32) {
    let mut forced: Vec<f32> = breaks
        .forced
        .iter()
        .copied()
        .filter(|&y| y > top + 0.01 && y < end - 0.01)
        .collect();
    forced.sort_by(f32::total_cmp);
    forced.dedup_by(|a, b| (*a - *b).abs() < 0.01);
    let mut points: Vec<ColumnBreak> = breaks
        .points
        .iter()
        .copied()
        .filter(|point| point.y > top + 0.01 && point.y < end - 0.01)
        .collect();
    points.sort_by(|a, b| a.y.total_cmp(&b.y));
    let mut segments = Vec::with_capacity(forced.len() + 1);
    let mut start = top;
    for &y in &forced {
        segments.push((start, y));
        start = y;
    }
    segments.push((start, end));
    // Greedy sequential fill at column height `height`, using breaks of at
    // most `max_tier`, preferring the lowest tier that keeps each column
    // within the height.
    let fill = |height: f32, max_tier: u8| -> Vec<f32> {
        let mut starts = Vec::new();
        for &(segment_start, segment_end) in &segments {
            let mut start = segment_start;
            starts.push(start);
            while segment_end - start > height + 0.01 {
                let within = |tier: u8| {
                    points
                        .iter()
                        .rev()
                        .find(|p| {
                            p.tier <= tier
                                && p.y > start + 0.01
                                && p.y <= start + height + 0.01
                                && p.y < segment_end - 0.01
                        })
                        .map(|p| p.y)
                };
                let next = (0..=max_tier).find_map(within).or_else(|| {
                    points
                        .iter()
                        .find(|p| {
                            p.tier <= max_tier && p.y > start + 0.01 && p.y < segment_end - 0.01
                        })
                        .map(|p| p.y)
                });
                match next {
                    Some(next) => {
                        starts.push(next);
                        start = next;
                    }
                    None => break,
                }
            }
        }
        starts
    };
    let tallest = |starts: &[f32]| {
        starts
            .iter()
            .enumerate()
            .map(|(i, &start)| {
                let next = starts.get(i + 1).copied().unwrap_or(end);
                // A forced break ends a column too.
                let segment_end = segments
                    .iter()
                    .find(|(s, e)| start >= *s - 0.01 && start < *e - 0.01)
                    .map_or(end, |(_, e)| *e);
                next.min(segment_end) - start
            })
            .fold(0.0f32, f32::max)
    };
    let balanced = balance.then(|| {
        let longest = segments.iter().map(|(s, e)| e - s).fold(0.0f32, f32::max);
        let fits = |height: f32| {
            let starts = fill(height, 0);
            starts.len() <= n.max(segments.len()) && tallest(&starts) <= height + 0.01
        };
        let (mut lo, mut hi) = (((end - top) / n as f32).max(0.0), longest.max(0.0));
        if fits(lo) {
            hi = lo;
        } else if fits(hi) {
            for _ in 0..24 {
                let mid = (lo + hi) / 2.0;
                if fits(mid) {
                    hi = mid;
                } else {
                    lo = mid;
                }
            }
        } else {
            // Unbreakable content taller than any balanced height: one
            // segment per column at most, overflowing where it must.
            let starts = fill(longest, 0);
            hi = if starts.len() <= n {
                longest
            } else {
                tallest(&starts)
            };
        }
        hi
    });
    match (limit, balanced) {
        (None, Some(height)) => {
            let starts = fill(height, 0);
            let height = tallest(&starts);
            (starts, height)
        }
        (Some(limit), balanced) => {
            let height = balanced
                .map_or(limit, |balanced| balanced.min(limit))
                .max(1.0);
            let starts = fill(height, 2);
            (starts, limit)
        }
        (None, None) => {
            let starts = fill(end - top, 0);
            let height = tallest(&starts);
            (starts, height)
        }
    }
}

/// The block-axis extent (top, bottom) of `node`'s fragment in a fragment
/// tree.
fn find_fragment_extent(frags: &[Frag], node: NodeId) -> Option<(f32, f32)> {
    frags.iter().find_map(|f| {
        if f.node == node && matches!(f.kind, FragKind::Block) {
            Some((f.y, f.y + f.h))
        } else {
            find_fragment_extent(&f.children, node)
        }
    })
}

/// Split a tall column's fragments around the spanner `node` (whose border
/// box starts at `top`): the fragments before it and after it,
/// dropping the spanner itself; a box containing the spanner is split into
/// its children, as `place_in_columns` splits a box straddling columns.
fn split_at_spanner(
    frags: Vec<Frag>,
    node: NodeId,
    top: f32,
    before: &mut Vec<Frag>,
    after: &mut Vec<Frag>,
) {
    for mut f in frags {
        if f.node == node && matches!(f.kind, FragKind::Block) {
            continue;
        }
        if find_fragment_extent(&f.children, node).is_some() {
            let children = std::mem::take(&mut f.children);
            split_at_spanner(children, node, top, before, after);
        } else if f.y < top - 0.01 {
            before.push(f);
        } else {
            after.push(f);
        }
    }
}

/// The column whose start is the last at or above `y`.
fn column_of(starts: &[f32], y: f32) -> usize {
    starts
        .iter()
        .rposition(|&start| start <= y + 0.01)
        .unwrap_or(0)
}

/// Move one laid fragment into its column (css-multicol-1): a fragment
/// that fits in the column its top falls in moves as a unit, keeping its
/// own background and border; a block straddling a column start is split
/// into its children (its own box decoration is not repeated per column).
/// `bottoms` records each column's lowest placed edge, `filled` whether it
/// received content.
fn place_in_columns(
    mut f: Frag,
    starts: &[f32],
    step: f32,
    top: f32,
    bottoms: &mut [f32],
    filled: &mut [bool],
    out: &mut Vec<Frag>,
) {
    let k = column_of(starts, f.y);
    let column_end = starts.get(k + 1).copied().unwrap_or(f32::INFINITY);
    let splittable =
        matches!(f.kind, FragKind::Block | FragKind::TableCell(_)) && !f.children.is_empty();
    if f.y + f.h <= column_end + 0.01 || !splittable {
        Flow::offset_frag(&mut f, k as f32 * step, top - starts[k]);
        if !matches!(f.kind, FragKind::Oof(..) | FragKind::Fixed(_)) {
            bottoms[k] = bottoms[k].max(f.y + f.h);
            filled[k] = true;
        }
        out.push(f);
    } else {
        for c in std::mem::take(&mut f.children) {
            place_in_columns(c, starts, step, top, bottoms, filled, out);
        }
    }
}

/// A float's box, pre-laid by the block flow and handed to the IFC for
/// placement: its margin-box size, leading margins, and the laid border-box
/// fragment (at origin, offset to its placed position once the IFC resolves it).
struct PrelaidFloat {
    side: Side,
    mw: f32,
    mh: f32,
    ml: f32,
    mt: f32,
    frag: Frag,
    anchors: Vec<(NodeId, f32)>,
}

/// A pre-laid atomic inline box awaiting placement: its margin-box size, leading
/// margins (the border box's offset within the margin box), and the laid
/// border-box fragment (at origin, offset to its line spot once the IFC resolves
/// it). Placements and fragments both stay in logical order.
struct PrelaidAtom {
    ruby_underside: f32,
    mw: f32,
    mh: f32,
    ml: f32,
    mt: f32,
    baseline: Option<f32>,
    frag: Frag,
    anchors: Vec<(NodeId, f32)>,
}

impl Flow<'_> {
    /// The first baseline set of a flex container (CSS Flexbox 1
    /// #flex-baselines) or grid container (CSS Grid 1 #grid-baselines),
    /// measured in normal flow from its border-box top: the shared baseline
    /// of the items that participate in baseline alignment, else that of the
    /// first item with a baseline set, else one synthesized from the first
    /// item's border-box end edge. Only the startmost item counts in a column
    /// flexbox, whose inline axis is its cross axis. Without in-flow items
    /// the container has none, and its alignment context synthesizes one.
    fn container_first_baseline(&self, ab: &BoxNode, frag: &Frag) -> Option<f32> {
        let flow_y = |child: &Frag| child.y - child.flow.offset_y - frag.y;
        let items: Vec<&Frag> = frag
            .children
            .iter()
            .filter(|child| {
                !child.paint.float && !matches!(child.kind, FragKind::Oof(..) | FragKind::Fixed(_))
            })
            .collect();
        let first = *items.first()?;
        let synthesized = |item: &Frag| flow_y(item) + first_baseline(item).unwrap_or(item.h);
        let value = |property| {
            (ab.node != NO_NODE)
                .then(|| self.dom.computed_value_resolved(ab.node, property))
                .flatten()
                .unwrap_or_default()
        };
        let column = matches!(ab.content, Content::Flex(_))
            && ab.node != NO_NODE
            && !container_style(
                self.dom,
                ab.node,
                crate::layout2::Units::used(self.dom, ab.node),
                self.vp,
            )
            .row;
        if column {
            return Some(synthesized(first));
        }
        let container_align = align_item_from(&value("align-items"), AlignItem::Stretch);
        items
            .iter()
            .find(|item| self.item_align(item.node, container_align) == AlignItem::Baseline)
            .map(|item| synthesized(item))
            .or_else(|| {
                items
                    .iter()
                    .find_map(|item| first_baseline(item).map(|baseline| flow_y(item) + baseline))
            })
            .or_else(|| Some(synthesized(first)))
    }
}

/// Last line in normal-flow tree order. Atomic inline fragments are appended
/// beside their containing line; that line already incorporates their
/// alignment, so its baseline takes precedence over descendants' lines.
fn inline_block_baseline(dom: &Dom, fragment: &Frag) -> Option<f32> {
    if fragment.paint.float || matches!(fragment.kind, FragKind::Oof(..) | FragKind::Fixed(_))
        // CSS Align 3 preserves CSS 2's exclusion of table baselines here.
        || (fragment.node != NO_NODE && matches!(dom.effective_display(fragment.node).as_deref(), Some("table" | "inline-table")))
    {
        return None;
    }
    if let Some(baseline) = fragment.flow.baseline {
        return Some(baseline);
    }
    if let FragKind::Line(line) = &fragment.kind {
        return Some(line.baseline);
    }
    // CSS 2 §10.8.1 takes the last line box's baseline in normal flow: a
    // relatively positioned descendant's offset is visual only (CSS
    // Position 3 §3.4), so measure from where normal flow put it.
    let flow_y = |child: &Frag| child.y - child.flow.offset_y - fragment.y;
    if let Some(line) = fragment
        .children
        .iter()
        .rev()
        .find(|child| matches!(child.kind, FragKind::Line(_)))
    {
        return inline_block_baseline(dom, line).map(|baseline| flow_y(line) + baseline);
    }
    fragment.children.iter().rev().find_map(|child| {
        inline_block_baseline(dom, child).map(|baseline| flow_y(child) + baseline)
    })
}

/// Give each out-of-flow placeholder in `fragment`'s subtree that no fragment
/// there contains the containing block `cb` (absolute x, y, width, height)
/// that a positioned inline box around `fragment` forms (CSS 2 §10.1 item 4).
fn adopt_inline_cb(fragment: &mut Frag, cb: [f32; 4]) {
    if fragment.paint.cb_abs {
        return;
    }
    for child in &mut fragment.children {
        if let FragKind::Oof(_, placeholder) = &mut child.kind {
            if placeholder.inline_cb.is_none() {
                placeholder.inline_cb = Some([cb[0] - child.x, cb[1] - child.y, cb[2], cb[3]]);
            }
        } else {
            adopt_inline_cb(child, cb);
        }
    }
}

/// The result of laying one inline formatting context: its line boxes, the
/// entered-element/out-of-flow marks, and any floats it placed (already
/// positioned in the content frame).
struct InlineLaid<'t> {
    lines: Vec<LineOut>,
    marks: Vec<super::inline::EntryMark>,
    oofs: Vec<OofMark<'t>>,
    float_frags: Vec<Frag>,
    float_anchors: Vec<(NodeId, f32)>,
    /// The pre-laid content fragments of the atomic inline boxes, already
    /// positioned in the content frame (absolute, like `float_frags`) — the
    /// caller appends them to its children.
    atom_frags: Vec<Frag>,
}

/// CSS Text 4 #text-wrap-style: the line-breaking inset (and the first line it
/// applies to) that `balance`, `pretty` and `avoid-short-last-line` choose,
/// or `None` to break as `auto`. `lines(inset, from)` lays the content's line
/// boxes on a scratch float context.
///
/// * `balance` narrows every line to the least width that keeps the number
///   of line boxes, which evens out the remaining space in each line box
///   (equal widths for an even run of words). The count never changes. The
///   specification lets a UA treat more than ten lines as `auto`, and applies
///   `line-clamp` first; a block whose clamp hides lines is broken as `auto`.
/// * `pretty` and `avoid-short-last-line` avoid an excessively short last
///   line, here one filling less than a third of its line box: they narrow
///   the next-to-last line until the last two lines are as even as possible
///   with the same line count, leaving earlier lines as `auto` broke them.
fn wrap_style_inset(
    inl: &InlineStyle,
    width: f32,
    line_clamp: Option<usize>,
    lines: impl Fn(f32, usize) -> Vec<LineOut>,
) -> Option<(f32, usize)> {
    use super::style::WrapStyle;
    const MAX_BALANCED_LINES: usize = 10;
    const MAX_PRETTY_LINES: usize = 64;
    if inl.wrap_style == WrapStyle::Auto || !inl.ws.wraps() || width <= 0.0 {
        return None;
    }
    let auto = lines(0.0, 0);
    let count = auto.len();
    // The largest inset in [0, width] for which `accept` holds, to half a
    // CSS pixel; `accept(0)` holds for the auto layout.
    let search = |from: usize, accept: &dyn Fn(&[LineOut]) -> bool| {
        let (mut low, mut high) = (0.0f32, width);
        while high - low > 0.5 {
            let middle = (low + high) / 2.0;
            if accept(&lines(middle, from)) {
                low = middle;
            } else {
                high = middle;
            }
        }
        (low > 0.0).then_some((low, from))
    };
    match inl.wrap_style {
        WrapStyle::Balance => {
            if !(2..=MAX_BALANCED_LINES).contains(&count)
                || line_clamp.is_some_and(|clamp| clamp < count)
            {
                return None;
            }
            search(0, &|laid| laid.len() == count)
        }
        WrapStyle::Pretty | WrapStyle::AvoidShortLastLine => {
            if !(2..=MAX_PRETTY_LINES).contains(&count) {
                return None;
            }
            let (previous, last) = (&auto[count - 2], &auto[count - 1]);
            // Lines separated by a forced break cannot exchange content.
            if previous.forced || last.width * 3.0 >= (last.right - last.left).max(0.0) {
                return None;
            }
            let from = count - 2;
            search(from, &|laid| {
                laid.len() == count && laid[count - 1].width <= laid[count - 2].width + 0.5
            })
        }
        WrapStyle::Auto => None,
    }
}

/// An anonymous block holding only floats, out-of-flow boxes and collapsible
/// white space: it generates no line box and its margins collapse through.
fn float_only_run(b: &BoxNode) -> bool {
    b.node == NO_NODE
        && matches!(&b.content, Content::Inlines(items) if !items.is_empty() && items.iter().all(|item| match item {
            Inline::Float(_) | Inline::OutOfFlow(_) => true,
            Inline::Text(text, _) => text.chars().all(|c| matches!(c, ' ' | '\t' | '\n' | '\r' | '\x0c')),
            _ => false,
        }) && items.iter().any(|item| matches!(item, Inline::Float(_))))
}

/// Collect the floats an inline content list holds, in the exact order the IFC
/// meets them (document pre-order, descending into inline boxes) — so the k-th
/// collected float pairs with the k-th `Inline::Float` the line breaker places.
/// Each float is paired with its OWN ambient `InlineStyle` — derived the same
/// way `Ifc::walk` derives it for `Inline::Box` — so a float nested inside an
/// `<a>`/`<span>` inherits that element's link/emphasis/etc, not just the
/// IFC-root context.
pub(super) fn collect_floats<'t>(
    dom: &Dom,
    base: &Url,
    inls: &'t [Inline],
    ctx: &InlineStyle,
    out: &mut Vec<(&'t BoxNode, InlineStyle)>,
) {
    for i in inls {
        match i {
            Inline::Float(b) => out.push((b, ctx.clone())),
            Inline::Box { node, kids, .. } => {
                let inner = if *node == NO_NODE {
                    ctx.clone()
                } else {
                    InlineStyle::derive(dom, *node, ctx, base)
                };
                collect_floats(dom, base, kids, &inner, out);
            }
            _ => {}
        }
    }
}

/// Collect the atomic inline boxes (`inline-block`/`-flex`/`-grid`) an inline
/// content list holds, in the exact order the IFC meets them — so the k-th
/// collected box pairs with the k-th `Inline::AtomBox` the line breaker places.
/// Descends into inline boxes (an atom box can nest in a `<span>`) but NOT into
/// an atom box's own content (that is laid as its own formatting context).
/// Each box is paired with its OWN ambient `InlineStyle`, derived through every
/// wrapping `Inline::Box` it nests in — an `<a href="x-trust-js:…">` wrapping a
/// `<button>` (default `display:inline-block`) must hand its link down to the
/// button's content the same way it would to a plain inline text run.
pub(super) fn collect_atom_boxes<'t>(
    dom: &Dom,
    base: &Url,
    inls: &'t [Inline],
    ctx: &InlineStyle,
    out: &mut Vec<(&'t BoxNode, InlineStyle)>,
) {
    for i in inls {
        match i {
            Inline::AtomBox(b) => out.push((b, ctx.clone())),
            Inline::Box { node, kids, .. } => {
                let inner = if *node == NO_NODE {
                    ctx.clone()
                } else {
                    InlineStyle::derive(dom, *node, ctx, base)
                };
                collect_atom_boxes(dom, base, kids, &inner, out);
            }
            _ => {}
        }
    }
}
