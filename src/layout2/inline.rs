//! The inline formatting context (CSS 2.1 §9.4.2, CSS Text §4-§7) for the
//! layout2 engine: inline-level content flows into line boxes.
//!
//! White-space collapsing runs as ONE state machine across the whole IFC, so
//! collapsing spans inline-box boundaries (`a <b> b</b>` keeps one space) and
//! the mode can change mid-context (a `white-space:pre` span inside a normal
//! paragraph). Text is shaped and measured in CSS pixels by TRust's Parley
//! adapter; terminal quantization is a later compatibility stage. Everything
//! else is CSS inline behavior:
//! greedy breaking at soft-wrap opportunities (spaces, and between CJK
//! ideographs), an unbreakable word longer than the line OVERFLOWS (clipped
//! at the viewport edge at paint, like a browser before you scroll right),
//! `text-align` incl. real justification, `text-indent` on the first line,
//! forced breaks from `<br>`/preserved newlines, measured tab stops, and real
//! baseline-aligned text and atomic inlines.

mod bidi;
mod first_line;
mod shaping;

use url::Url;

use crate::doc::{Form, Link};
use crate::dom::{Dom, NodeId, PseudoEl};
use crate::layout2::{Emphasis, ImageSizes, ItemKind, NO_NODE, is_collapsible_space};

use super::float::{FloatBox, FloatCtx, FloatPlace};
use super::style::{
    Align2, BOTTOM, BoxStyle, InlineStyle, LEFT, RIGHT, TOP, TabSize, VerticalAlign,
};
use super::tree::{Atom, AtomKind, BoxNode, Inline, TextOrigin};
use super::value::Vp;
use crate::render::selection::{TextSourceSpan, utf16_len};

/// The float environment an IFC lays its line boxes against: the block
/// formatting context's [`FloatCtx`] (queried per line and appended to when an
/// inline float is met), the pre-laid float margin-box sizes in walk order
/// (`boxes[k]` is the k-th `Inline::Float` the IFC encounters — the layout
/// engine owns box laying, so the block flow lays floats and hands the IFC only
/// their sizes), and the content box's absolute top-left in px (the frame the
/// band queries and returned placements use). Absent = no floats: line boxes
/// span the full content width, byte-identical to the pre-float engine.
pub(crate) struct FloatEnv<'f> {
    pub fc: &'f mut FloatCtx,
    pub boxes: &'f [FloatBox],
    pub left_x: f32,
    pub top_y: f32,
}

/// An out-of-flow box met in the IFC: the static-position mark (§10.3.7's
/// hypothetical-box position) — the line it would have entered on and the
/// pen x (px from the content edge) at that point — plus the inline context
/// the box inherits (inheritance follows the DOM tree, not the containing
/// block: an abspos box inside an `<a>` keeps the link).
pub(crate) struct OofMark<'t> {
    pub b: &'t super::tree::SharedBox,
    pub line: usize,
    pub x_px: f32,
    /// The static position's vertical offset from its line's top: the
    /// relative offset of the enclosing inline boxes, which move their
    /// descendants, the hypothetical box included (CSS 2 §9.4.3).
    pub dy: f32,
    pub ctx: InlineStyle,
    /// CSS 2 §10.1 item 4 / CSS Positioned Layout 3 #absolute-cb: the
    /// containing block formed by the nearest positioned inline ancestor,
    /// as (x, y, width, height) with x/y relative to the static position.
    /// `None` when no inline box of this formatting context positions it.
    pub inline_cb: Option<[f32; 4]>,
    /// The nearest enclosing positioned inline box (`Ifc::positioned`).
    cb: Option<usize>,
    /// `x_px` includes its line's text-align offset.
    aligned: bool,
}

/// One placed inline item in CSS pixels. Shaped text is retained so paint does
/// not repeat font selection or shaping.
#[derive(Clone, Debug, PartialEq)]
pub(crate) struct Piece {
    pub x: f32,
    pub y: f32,
    pub box_width: f32,
    pub box_height: f32,
    /// Vertical space outside this piece's box. Replaced inline boxes align
    /// and size lines by their margin box; paint/CSSOM retain the inner box.
    vertical_edges: [f32; 2],
    /// Object-fit paint rectangle relative to the piece box.
    pub paint_x: f32,
    pub paint_y: f32,
    pub paint_width: f32,
    pub paint_height: f32,
    pub ascent: f32,
    pub descent: f32,
    pub vertical_align: VerticalAlign,
    pub item: InlineItem,
    pub shaped: Option<crate::text::ShapedText>,
    /// Ordinary text pieces retain their CSS text style so adjacent words can
    /// be accumulated by advance and shaped once when the line closes.
    text_style: Option<crate::text::TextStyle>,
    /// Shared glyph context across inline boundaries; each piece retains
    /// its own text, source spans, inline boxes and paint style.
    pub(crate) shaping: Option<crate::text::context::ContextSlice>,
    /// Whether this piece's text is justification-stretchable (built under a
    /// collapsing white-space mode — preserved spaces never stretch).
    stretch: bool,
    /// A collapsible space materialized as the measured gap before this piece
    /// (a justification slot).
    pub(crate) space_before: bool,
    /// A PLACEHOLDER for an atomic inline box (`inline-block`/`inline-flex`/
    /// `inline-grid`): it reserves the box on the line (pen + line
    /// height) but paints NOTHING — the box's real content is a separate
    /// pre-laid fragment positioned at this piece's resolved spot (`flush_line`
    /// records it, the block flow splices it in). `item.node` is the box id.
    atom_box: bool,
    /// Whether this form piece owns the replaced control's border-box paint.
    /// Blockified controls already have an outer fragment and use their child
    /// form piece only for the label.
    pub(crate) paint_control_box: bool,
    /// The box of an inline-level replaced element or form control that
    /// this piece stands for, which CSSOM View measures and paint decorates.
    /// Block-level and stacking-context replaced boxes have their own
    /// fragment instead.
    pub(crate) replaced_box: Option<ReplacedBox>,
    /// A multiline text control's (`<textarea>`) laid-out value. When
    /// present, graphical paint draws its line runs instead of `shaped`,
    /// which remains the single-run label for the other consumers.
    pub(crate) control_text: Option<std::sync::Arc<ControlText>>,
    /// Position and orientation of a slider, progress bar or meter.
    pub(crate) control_track: Option<std::sync::Arc<ControlTrack>>,
    pub(crate) picker: Option<PickerMark>,
    /// The non-replaced inline boxes containing this piece.
    pub(crate) boxes: Option<Box<InlineBoxes>>,
    /// The relative-positioning offset already applied to `x`/`y` (CSS 2
    /// §9.4.3): the innermost enclosing inline box's `offset`, plus a
    /// relatively positioned replaced element's own offset. The line box
    /// and the pieces after it are laid as if it were zero.
    pub(crate) shift: [f32; 2],
    /// UAX #9 (CSS Writing Modes 4 #bidi-algo): the embedding level the
    /// paragraph's bidi resolution gave this piece's characters. Text is
    /// split where the level changes, so it is uniform; an odd level reads
    /// right to left. Zero outside right-to-left content.
    pub(crate) bidi_level: u8,
    /// The byte offset of this piece's characters (an atomic inline's object
    /// replacement character) in its bidi paragraph's text, `u32::MAX` when
    /// no paragraph text is kept (intrinsic probes, sideways text).
    pub(super) bidi_pos: u32,
    /// The DOM text this text piece lays out (Selection API §2): byte
    /// ranges of `item.text` and the Text data they came from. Empty for
    /// generated text, controls and intrinsic probes.
    pub(crate) sources: Vec<TextSourceSpan>,
    /// How this piece's line started, on the logically first text piece of
    /// each line (`flow::emit_lines`).
    pub(crate) line_start: crate::render::selection::LineStart,
}

/// The box of an inline-level replaced element or form control, as edge
/// widths in CSS px (top, right, bottom, left).
#[derive(Clone, Copy, Debug, PartialEq)]
pub(crate) enum ReplacedBox {
    /// An image-like replaced element whose piece is its content box. Layout
    /// carries the border and padding as inline space around it, and the
    /// piece paints that box's background and border (CSS 2 Appendix E step
    /// 7.2.1).
    Content {
        border: [f32; 4],
        padding: [f32; 4],
        border_box: bool,
    },
    /// A form control whose piece is its border box, painted by the control.
    Border {
        border: [f32; 4],
        padding: [f32; 4],
        border_box: bool,
    },
}

impl ReplacedBox {
    /// CSS Sizing 3 #box-sizing. The line stores the content box of
    /// an image and the border box of a form control, independently of
    /// the box the sizing properties address. Use physical coordinates
    /// before applying the physical border and padding widths.
    fn size(self, piece: &Piece, sideways: bool, border_box: bool) -> [f32; 2] {
        let [width, height] = if sideways {
            [piece.box_height, piece.box_width]
        } else {
            [piece.box_width, piece.box_height]
        };
        let (border, padding, sign) = match self {
            Self::Content {
                border, padding, ..
            } if border_box => (border, padding, 1.0),
            Self::Border {
                border, padding, ..
            } if !border_box => (border, padding, -1.0),
            _ => return [width, height],
        };
        let edge = |side: usize| border[side] + padding[side];
        [
            (width + sign * (edge(LEFT) + edge(RIGHT))).max(0.0),
            (height + sign * (edge(TOP) + edge(BOTTOM))).max(0.0),
        ]
    }

    pub(crate) fn content_size(self, piece: &Piece, sideways: bool) -> [f32; 2] {
        self.size(piece, sideways, false)
    }

    pub(crate) fn border_size(self, piece: &Piece, sideways: bool) -> [f32; 2] {
        self.size(piece, sideways, true)
    }
    pub(crate) fn padding(self) -> [f32; 4] {
        match self {
            Self::Content { padding, .. } | Self::Border { padding, .. } => padding,
        }
    }

    pub(crate) fn css_size(self, piece: &Piece, sideways: bool) -> [f32; 2] {
        let (Self::Content { border_box, .. } | Self::Border { border_box, .. }) = self;
        self.size(piece, sideways, border_box)
    }

    /// The border and padding box edges as outsets of the piece box: the
    /// border box's, then the padding box's.
    pub(crate) fn outsets(self) -> ([f32; 4], [f32; 4]) {
        match self {
            ReplacedBox::Content {
                border, padding, ..
            } => (
                std::array::from_fn(|side| border[side] + padding[side]),
                padding,
            ),
            ReplacedBox::Border { border, .. } => ([0.0; 4], border.map(|width| -width)),
        }
    }

    /// The used border widths.
    pub(crate) fn border(self) -> [f32; 4] {
        match self {
            ReplacedBox::Content { border, .. } | ReplacedBox::Border { border, .. } => border,
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq)]
pub(crate) enum PickerMark {
    Arrow(bool),
    Swatch([u8; 4]),
}

/// Keep variable-size range ticks out of ordinary text pieces.
#[derive(Clone, Debug, PartialEq)]
pub(crate) struct ControlTrack {
    pub ticks: Vec<f32>,
    pub gauge: Option<crate::dom::gauge::Indication>,
    pub fraction: f32,
    pub vertical: bool,
    pub reversed: bool,
}

/// A multiline control's laid-out content.
#[derive(Clone, Debug, PartialEq)]
pub(crate) struct ControlText {
    /// Shaped text runs at their CSS-pixel offsets from the control's
    /// content (paint) rectangle, with wrapping, alignment and indentation
    /// already resolved.
    pub lines: Vec<ControlLine>,
    /// The control's scrollport — its padding box — as outsets of the
    /// content rectangle (top, right, bottom, left). Like Gecko's and
    /// Blink's textarea, overflowing lines clip there, not at the content
    /// edge (CSS Overflow 3 #overflow-clip-edge of a scroll container).
    pub scrollport: [f32; 4],
    /// The used scroll offset from the content origin.
    pub scroll: crate::core::CssPoint,
    /// The value's line boxes as (width, height) from the content-box
    /// origin: the control's scrollable overflow (CSS Overflow 3
    /// #scrollable), which CSSOM View #dom-element-scrollheight reports.
    /// Known at layout when every line was laid; see [`ControlText::extent`].
    extent: Option<[f32; 2]>,
    /// What laying the whole value needs when paint laid only the lines
    /// that reach the scrollport.
    rest: Option<std::sync::Arc<ControlTextRest>>,
}

/// The inputs of a multiline control's value layout, retained when paint
/// laid only a prefix of it.
#[derive(Debug)]
pub(super) struct ControlTextRest {
    text: String,
    layout: ControlTextLayout,
    extent: std::sync::OnceLock<[f32; 2]>,
}

#[derive(Debug, PartialEq)]
struct ControlTextLayout {
    style: InlineStyle,
    quirks: Option<NodeId>,
    width: f32,
    rtl: bool,
    align: super::style::Align2,
    align_last: Option<super::style::Align2>,
    indent: f32,
    vp: Vp,
}

/// Two laid values are the same only when they share this retained state:
/// comparing its inputs would cost more than re-deriving the prefix.
impl PartialEq for ControlTextRest {
    fn eq(&self, other: &Self) -> bool {
        std::ptr::eq(self, other)
    }
}

impl ControlText {
    /// The value's scrollable extent as (width, height) from the content
    /// origin. Paint bounds its work by the scrollport, so a value with more
    /// lines than reach it is laid in full when CSSOM View or native input
    /// needs those bounds. Moving the scroll window keeps the same extent.
    pub(crate) fn extent(&self) -> [f32; 2] {
        self.extent
            .unwrap_or_else(|| self.rest.as_ref().map_or([0.0; 2], |rest| rest.extent()))
    }

    pub(crate) fn same_scroll_extent(&self, other: &Self) -> bool {
        if self.extent != other.extent {
            return false;
        }
        match (&self.rest, &other.rest) {
            (Some(a), Some(b)) => {
                std::sync::Arc::ptr_eq(a, b) || a.matches_layout(&b.text, &b.layout)
            }
            (None, None) => true,
            _ => false,
        }
    }
}

impl ControlTextRest {
    fn matches_layout(&self, text: &str, layout: &ControlTextLayout) -> bool {
        self.layout == *layout && self.text == text
    }

    fn extent(&self) -> [f32; 2] {
        *self.extent.get_or_init(|| {
            // The value is one text run with fully resolved style. A detached
            // formatting context can lay it on the native input thread without
            // consulting the live DOM, URLs, images or form controls.
            static BASE: std::sync::LazyLock<Url> =
                std::sync::LazyLock::new(|| Url::parse("about:blank").expect("valid URL"));
            let dom = Dom::new();
            let images = ImageSizes::new();
            let content = [Inline::Text(self.text.clone(), TextOrigin::NONE)];
            let layout = &self.layout;
            let mut ifc = Ifc::new(
                &dom,
                &BASE,
                &images,
                &[],
                layout.vp,
                layout.width,
                None,
                layout.align,
                layout.indent,
                None,
                &[],
            );
            if let Some(align_last) = layout.align_last {
                ifc.set_align_last(align_last);
            }
            ifc.set_rtl(layout.rtl);
            ifc.run_resolved(&content, &layout.style, layout.quirks);
            let (lines, _, _, _, _) = ifc.finish();
            textarea_extent(&lines, &self.text, &layout.style, layout.width, layout.rtl)
        })
    }
}

/// The (width, height) of laid line boxes from their content origin.
fn textarea_extent(
    lines: &[LineOut],
    value: &str,
    style: &InlineStyle,
    width: f32,
    rtl: bool,
) -> [f32; 2] {
    let mut extent = [0.0f32; 2];
    for line in lines {
        for piece in &line.pieces {
            let edge = if rtl {
                width - piece.x
            } else {
                piece.x + piece.box_width
            };
            extent[0] = extent[0].max(edge);
        }
        extent[1] += line.height;
    }
    // The insertion point after a preserved final newline occupies a new
    // row of the editing widget even though it has no visible glyphs.
    if style.ws.preserves_newlines() && value.ends_with('\n') {
        extent[1] += crate::text::shape(" ", &style.text_style()).line_height;
    }
    extent
}

/// One shaped text run of a multiline control's content.
#[derive(Clone, Debug, PartialEq)]
pub(crate) struct ControlLine {
    /// UTF-16 positions in the textarea's API value. These belong
    /// to the editor, not to a DOM selection of the element's children.
    pub sources: Vec<TextSourceSpan>,
    pub x: f32,
    pub y: f32,
    pub shaped: crate::text::ShapedText,
}

/// Line-fragment geometry for the non-replaced inline boxes that contain a
/// piece: decorated boxes paint it, and CSSOM View reports an element's
/// boxes. CSS Backgrounds 3 #box-decoration-break (`slice`): a box's line
/// fragment has its start edge only where the box begins and its end edge
/// only where it ends.
#[derive(Clone, Debug, PartialEq)]
pub(crate) struct InlineBoxes {
    /// Enclosing inline boxes, outermost first.
    pub chain: std::sync::Arc<[InlineBoxEntry]>,
    /// Box fragments whose left border edge precedes this piece, the
    /// fragment's leftmost one. As laid in logical order these are the boxes
    /// the piece begins (their start edge); the bidi pass rewrites them in
    /// visual order (CSS Writing Modes 4 #bidi-box-model).
    pub opens: Vec<BoxBound>,
    /// Box fragments whose right border edge follows this piece, the
    /// fragment's rightmost one; in logical order the boxes it ends.
    pub closes: Vec<BoxBound>,
}

/// One side of an inline box's line fragment, relative to the piece at
/// that side of it.
#[derive(Clone, Copy, Debug, PartialEq)]
pub(crate) struct BoxBound {
    pub key: InlineBoxKey,
    /// The distance between the piece and the box's border edge on this
    /// side.
    pub distance: f32,
    /// Whether the fragment has the box's margin, border and padding on this
    /// side (CSS Backgrounds 3 #box-decoration-break, `slice`).
    pub edge: bool,
}

/// A non-replaced inline box: an element's own, or one of the generated
/// (`::before`/`::after`/`::first-letter`) boxes of an originating element.
pub(crate) type InlineBoxKey = (NodeId, Option<PseudoEl>);

/// One inline box of a piece's chain. Every element box is tracked for
/// CSSOM View geometry; generated boxes only when they paint.
#[derive(Clone, Copy, Debug, PartialEq)]
pub(crate) struct InlineBoxEntry {
    pub key: InlineBoxKey,
    /// Whether the box paints a background, border or shadow.
    pub decorated: bool,
    /// Inline boxes with opacity below 1 establish a stacking
    /// context without becoming atomic for layout (CSS Color 4 #transparency).
    pub opacity_group: Option<InlineOpacity>,
    /// Top and bottom padding plus border, which surround the box's content
    /// area (CSS 2 #inline-non-replaced).
    pub vertical_edges: [f32; 2],
    /// The box's own font metrics: its first available font's ascent and
    /// descent, and its baseline's offset within a layout box of the box's
    /// own line-height (CSS 2 #leading).
    pub ascent: f32,
    pub descent: f32,
    pub baseline: f32,
    pub line_height: f32,
    /// The box's own alignment on the line, which its baseline-aligned
    /// contents share.
    pub vertical_align: VerticalAlign,
    /// The visual offset of the box: its own relative-positioning offset
    /// plus those of its enclosing inline boxes. CSS 2 §9.4.3 and CSS
    /// Positioned Layout 3 #relpos-insets move a relatively positioned box
    /// and its descendants after line layout without changing the line.
    pub offset: [f32; 2],
    /// The box's `direction` is `rtl`: its start edge is its right edge
    /// (CSS Writing Modes 4 #bidi-box-model, CSS 2 §8.6).
    pub rtl: bool,
    /// Its horizontal edges: left margin, left border plus padding, right
    /// border plus padding, right margin.
    pub edges: [f32; 4],
}

#[derive(Clone, Copy, Debug, PartialEq)]
pub(crate) struct InlineOpacity {
    pub alpha: f32,
    pub z: i32,
}

impl InlineBoxEntry {
    /// The margin, border and padding on the box's start side.
    pub(crate) fn start_edge(&self) -> f32 {
        if self.rtl {
            self.edges[2] + self.edges[3]
        } else {
            self.edges[0] + self.edges[1]
        }
    }

    /// The margin, border and padding on the box's end side.
    pub(crate) fn end_edge(&self) -> f32 {
        if self.rtl {
            self.edges[0] + self.edges[1]
        } else {
            self.edges[2] + self.edges[3]
        }
    }
}

impl InlineBoxEntry {
    /// The top and bottom of the box's content area on a line whose top is
    /// `line_top`, given the line box's height and baseline offset. CSS 2
    /// #inline-non-replaced bases a non-replaced inline box's content area
    /// on its own font, whatever the line holds: neither a descendant's
    /// larger font nor an atomic inline stretches it. The box sits on the
    /// line where an inline box of its own font and alignment would, placed
    /// like a text piece is (CSS 2 #propdef-vertical-align), then moves by
    /// its relative-positioning offset (CSS 2 §9.4.3).
    pub(crate) fn content_area(
        &self,
        line_top: f32,
        line_height: f32,
        line_baseline: f32,
    ) -> (f32, f32) {
        let baseline = line_top
            + self.offset[1]
            + match self.vertical_align {
                VerticalAlign::Baseline => line_baseline,
                VerticalAlign::Shift(rise) => line_baseline - rise,
                VerticalAlign::Top => self.baseline,
                VerticalAlign::Bottom => (line_height - self.line_height).max(0.0) + self.baseline,
                VerticalAlign::Middle(half_x) => {
                    line_baseline - half_x - self.line_height / 2.0 + self.baseline
                }
                VerticalAlign::TextTop(ascent) => line_baseline - ascent + self.baseline,
                VerticalAlign::TextBottom(descent) => {
                    line_baseline + descent - (self.line_height - self.baseline)
                }
            };
        (baseline - self.ascent, baseline + self.descent)
    }
}

/// An inline box holding no in-flow content on its line. CSS 2 §10.8: empty
/// inline elements still generate (empty) inline boxes, with margins,
/// padding, borders and a content area at their place on the line, and a
/// positioned one establishes a containing block (CSS 2 §10.1).
#[derive(Clone, Copy, Debug, PartialEq)]
pub(crate) struct EmptyInlineBox {
    pub entry: InlineBoxEntry,
    /// Border-box start and end edges from the line box origin, before the
    /// box's relative offset.
    pub x0: f32,
    pub x1: f32,
    /// Whether it has its left and right margin, border and padding (not
    /// for the inner sides of a box split around blocks, CSS 2 §9.2.1.1).
    pub edges: [bool; 2],
}

/// Element entry in a line formatting context. A phantom line has
/// no painted fragment but still positions descendant content (CSS
/// Inline 3 #invisible-line-boxes). Keep its actual pen position.
pub(crate) struct EntryMark {
    pub node: NodeId,
    pub line: usize,
    pub dy: f32,
    pub empty_x: Option<f32>,
}

/// One line fragment of an inline box: its border-box horizontal extent from
/// the line box origin, including its relative offset, and whether it has
/// the box's left and right margin, border and padding (CSS Backgrounds 3
/// #box-decoration-break, `slice`; CSS Writing Modes 4 #bidi-box-model).
#[derive(Clone, Copy, Debug)]
pub(crate) struct BoxFragment {
    pub entry: InlineBoxEntry,
    pub x0: f32,
    pub x1: f32,
    pub left_edge: bool,
    pub right_edge: bool,
}

/// The line fragments, on one line, of the inline boxes `keep` selects, in
/// order of appearance. A box spans its pieces on the line, plus its edges
/// where it begins and ends; an empty box spans its edges.
///
/// CSS Writing Modes 4 #bidi-fragmentation: on a line whose bidi
/// reordering separated a box's pieces by intervening content, the box has
/// one fragment per visually contiguous run, which the bidi pass delimits
/// with the pieces' `opens`/`closes`; such lines are walked left to right.
pub(crate) fn line_box_fragments<'p>(
    pieces: impl IntoIterator<Item = &'p Piece>,
    empty: &[EmptyInlineBox],
    mut keep: impl FnMut(&InlineBoxEntry) -> bool,
) -> Vec<BoxFragment> {
    line_box_fragments_in_groups(pieces, empty, |entry, _| keep(entry))
}

/// Like `line_box_fragments`, with the box's enclosing generated opacity
/// group available to paint. An inline `::first-letter` within `::before`
/// or `::after` shares the surrounding box's compositing group.
pub(crate) fn line_box_fragments_in_groups<'p>(
    pieces: impl IntoIterator<Item = &'p Piece>,
    empty: &[EmptyInlineBox],
    mut keep: impl FnMut(&InlineBoxEntry, Option<InlineBoxKey>) -> bool,
) -> Vec<BoxFragment> {
    let mut pieces: Vec<&Piece> = pieces.into_iter().collect();
    let reordered = pieces.iter().any(|piece| piece.bidi_level != 0);
    if reordered {
        pieces.sort_by(|a, b| (a.x - a.shift[0]).total_cmp(&(b.x - b.shift[0])));
    }
    // A run is finished once a piece closes it; a later piece of the same
    // box (only on a reordered line) begins another fragment.
    let mut runs: Vec<(BoxFragment, bool)> = Vec::new();
    for piece in pieces {
        let Some(boxes) = &piece.boxes else {
            continue;
        };
        let mut group = None;
        for entry in boxes.chain.iter() {
            if entry.opacity_group.is_some() {
                group = Some(entry.key);
            }
            if !keep(entry, group) {
                continue;
            }
            let (start, end) = piece.extent_in(entry);
            let mut run = BoxFragment {
                entry: *entry,
                x0: start,
                x1: end,
                left_edge: false,
                right_edge: false,
            };
            if let Some(open) = boxes.opens.iter().find(|open| open.key == entry.key) {
                run.x0 = start - open.distance;
                run.left_edge = open.edge;
            }
            let close = boxes.closes.iter().find(|close| close.key == entry.key);
            if let Some(close) = close {
                run.x1 = end + close.distance;
                run.right_edge = close.edge;
            }
            match runs
                .iter_mut()
                .find(|(other, done)| other.entry.key == entry.key && !(reordered && *done))
            {
                Some((other, done)) => {
                    other.x0 = other.x0.min(run.x0);
                    other.x1 = other.x1.max(run.x1);
                    other.left_edge |= run.left_edge;
                    other.right_edge |= run.right_edge;
                    *done |= close.is_some();
                }
                None => runs.push((run, close.is_some())),
            }
        }
    }
    let mut runs: Vec<BoxFragment> = runs.into_iter().map(|(run, _)| run).collect();
    for empty in empty {
        let group = empty.entry.opacity_group.map(|_| empty.entry.key);
        if keep(&empty.entry, group) {
            runs.push(BoxFragment {
                entry: empty.entry,
                x0: empty.x0 + empty.entry.offset[0],
                x1: empty.x1 + empty.entry.offset[0],
                left_edge: empty.edges[0],
                right_edge: empty.edges[1],
            });
        }
    }
    runs
}

/// What follows an inline item in its formatting context: the rest of its
/// sibling list (in their context), then, past the end edge of the box that
/// holds them, what follows that box.
struct Following<'s, 't> {
    rest: &'t [Inline],
    ctx: &'s InlineStyle,
    closing_edge: f32,
    outer: Option<&'s Following<'s, 't>>,
}

/// Whether a scan for a word's continuation met a break opportunity.
enum Continues {
    Stopped,
    Through,
}

/// UAX #14 (CSS Text 3 #line-breaking) between two adjacent characters,
/// using the rule-based segmenter Parley breaks text runs with.
fn breaks_between(before: char, after: char, ctx: &InlineStyle) -> bool {
    // Two adjacent Unicode scalars fit on the stack. This query occurs
    // at every style boundary, including intrinsic-size probes.
    let mut buf = [0u8; 8];
    let n = before.encode_utf8(&mut buf).len();
    let m = after.encode_utf8(&mut buf[n..]).len();
    let pair = std::str::from_utf8(&buf[..n + m]).expect("two UTF-8 characters");
    crate::text::line_opportunities(pair, ctx.text_break_style(true).word_break).next() == Some(n)
}

/// CSS Ruby 1 #break-between: ignore annotations at a ruby boundary.
/// Adjacent bases behave as though they were ordinary inline text.
fn ruby_edges(b: &BoxNode) -> Option<(char, char)> {
    use super::tree::Content;
    fn base(b: &BoxNode) -> Option<&[Inline]> {
        let Content::RubyColumn(levels) = &b.content else {
            return None;
        };
        let Content::Inlines(items) = &levels.first()?.content else {
            return None;
        };
        Some(items)
    }
    fn edge(items: &[Inline], last: bool) -> Option<char> {
        let mut iter = items.iter();
        while let Some(item) = if last { iter.next_back() } else { iter.next() } {
            let c = match item {
                Inline::Text(t, _) => {
                    if last {
                        t.chars().next_back()
                    } else {
                        t.chars().next()
                    }
                }
                Inline::Box { kids, .. } => edge(kids, last),
                Inline::AtomBox(child) => {
                    base(child).map_or(Some('\u{fffc}'), |items| edge(items, last))
                }
                Inline::Atom(_) => Some('\u{fffc}'),
                Inline::Br(_) | Inline::Opportunity => Some('\u{200b}'),
                _ => None,
            };
            if c.is_some() {
                return c;
            }
        }
        None
    }
    let items = base(b)?;
    Some((edge(items, false)?, edge(items, true)?))
}

/// Frontend-neutral inline paint and interaction payload. Canonical fragments
/// never carry the terminal `Item`'s cell coordinates or dimensions; the
/// terminal adapter constructs those only while quantizing a piece.
#[derive(Clone, Debug, PartialEq)]
pub(crate) struct InlineItem {
    /// Authored/native-control text used by canonical CSS-pixel layout and
    /// graphical paint.
    pub text: String,
    /// Character-cell representation used only by `layout2::paint`.
    ///
    /// Keeping this separate is the same one-way adapter rule as cell
    /// quantization: terminal widget punctuation must never affect graphical
    /// glyphs, flex sizing, wrapping, or CSSOM geometry.
    pub terminal_text: Option<String>,
    pub kind: ItemKind,
    /// Source retained for graphical resource scheduling while decoded pixels
    /// are still unavailable. The terminal adapter intentionally ignores it
    /// and leaves a dimensioned pending image box blank.
    pub graphical_image: Option<String>,
    pub image: Option<String>,
    pub emph: Emphasis,
    /// Element whose computed style supplies paint values for this item.
    ///
    /// This is deliberately separate from `node`: CSS Display 3 anonymous
    /// boxes inherit through their box-tree parentage, while synthesized
    /// content such as an outside list marker has no DOM node of its own.
    /// Keeping `node == NO_NODE` preserves the interaction/selection contract
    /// without making graphical paint query the DOM with the sentinel.
    pub style_node: NodeId,
    pub pseudo: Option<(NodeId, crate::dom::PseudoEl)>,
    pub node: NodeId,
    pub link: Option<Link>,
    pub crop: bool,
    pub pixelated: bool,
    pub invisible: bool,
}

impl Piece {
    /// Replace this text piece's text by `text`, a prefix or suffix of it
    /// (an ellipsis cut, trimmed white space), keeping the sources of what
    /// remains.
    pub(crate) fn retain_text(&mut self, text: String) {
        if !self.sources.is_empty() {
            let old = self.item.text.as_str();
            self.sources = if old.starts_with(text.as_str()) {
                crate::render::selection::slice_sources(old, &self.sources, 0..text.len())
            } else if old.ends_with(text.as_str()) {
                crate::render::selection::slice_sources(
                    old,
                    &self.sources,
                    old.len() - text.len()..old.len(),
                )
            } else {
                Vec::new()
            };
        }
        self.item.text = text;
    }

    /// Whether this piece is a run of text (not an atomic inline).
    pub(crate) fn is_text(&self) -> bool {
        self.text_style.is_some() && !self.atom_box
    }

    fn layout_height(&self) -> f32 {
        self.box_height + self.vertical_edges[0] + self.vertical_edges[1]
    }

    /// The piece's horizontal extent from the line box origin as placed in
    /// its enclosing inline box `entry`. CSS 2 §9.4.3 moves a relatively
    /// positioned box together with its descendants, so a box's fragment
    /// spans its pieces at the box's own offset, without a descendant's
    /// further offset.
    pub(crate) fn extent_in(&self, entry: &InlineBoxEntry) -> (f32, f32) {
        let x = self.x - self.shift[0] + entry.offset[0];
        (x, x + self.box_width)
    }

    pub(super) fn retained_bytes(&self) -> usize {
        self.item.text.capacity()
            + self.sources.capacity() * std::mem::size_of::<TextSourceSpan>()
            + [
                &self.item.terminal_text,
                &self.item.graphical_image,
                &self.item.image,
            ]
            .into_iter()
            .map(|value| value.as_ref().map_or(0, String::capacity))
            .sum::<usize>()
            + self
                .item
                .link
                .as_ref()
                .map_or(0, |link| link.retained_memory().0)
            + self
                .shaped
                .as_ref()
                .map_or(0, crate::text::ShapedText::retained_bytes)
            + self.control_text.as_ref().map_or(0, |text| {
                text.lines
                    .iter()
                    .map(|line| {
                        std::mem::size_of::<ControlLine>()
                            + line.shaped.retained_bytes()
                            + line.sources.capacity() * std::mem::size_of::<TextSourceSpan>()
                    })
                    .sum()
            })
            + self.text_style.as_ref().map_or(0, |style| {
                style.family.capacity() + style.language.as_ref().map_or(0, String::capacity)
            })
    }

    /// Shared shaping contexts can span many pieces and lines. Count their
    /// allocation once for the retained subtree whose budget is being read.
    pub(super) fn shaping_bytes(&self, seen: &mut rustc_hash::FxHashSet<usize>) -> usize {
        self.shaping.as_ref().map_or(0, |slice| {
            let key = std::sync::Arc::as_ptr(&slice.context) as usize;
            if seen.insert(key) {
                slice.context.retained_bytes()
            } else {
                0
            }
        })
    }

    /// An atomic piece with an explicit box (a replaced flex item laid at
    /// an imposed size), with an independent object-fit paint rectangle.
    pub(crate) fn boxed(
        item: InlineItem,
        box_width: f32,
        box_height: f32,
        paint_x: f32,
        paint_y: f32,
        paint_width: f32,
        paint_height: f32,
    ) -> Piece {
        Piece {
            x: 0.0,
            y: 0.0,
            box_width,
            box_height,
            vertical_edges: [0.0; 2],
            paint_x,
            paint_y,
            paint_width,
            paint_height,
            ascent: box_height,
            descent: 0.0,
            vertical_align: VerticalAlign::Baseline,
            item,
            shaped: None,
            text_style: None,
            shaping: None,
            stretch: false,
            space_before: false,
            atom_box: false,
            paint_control_box: false,
            replaced_box: None,
            control_text: None,
            control_track: None,
            picker: None,
            boxes: None,
            shift: [0.0; 2],
            bidi_level: 0,
            bidi_pos: u32::MAX,
            sources: Vec::new(),
            line_start: Default::default(),
        }
    }

    pub(crate) fn shaped(item: InlineItem, shaped: crate::text::ShapedText) -> Piece {
        let width = shaped.advance;
        let height = shaped.line_height;
        let ascent = shaped.baseline;
        Piece {
            x: 0.0,
            y: 0.0,
            box_width: width,
            box_height: height,
            vertical_edges: [0.0; 2],
            paint_x: 0.0,
            paint_y: 0.0,
            paint_width: width,
            paint_height: height,
            ascent,
            descent: height - ascent,
            vertical_align: VerticalAlign::Baseline,
            item,
            shaped: Some(shaped),
            text_style: None,
            shaping: None,
            stretch: false,
            space_before: false,
            atom_box: false,
            paint_control_box: false,
            replaced_box: None,
            control_text: None,
            control_track: None,
            picker: None,
            boxes: None,
            shift: [0.0; 2],
            bidi_level: 0,
            bidi_pos: u32::MAX,
            sources: Vec::new(),
            line_start: Default::default(),
        }
    }
}

/// The pre-laid CSS-pixel size of an atomic inline box (`inline-block`/
/// `inline-flex`/`inline-grid`) — its MARGIN box (margins occupy
/// inline space). The block flow lays the box (`item_frag`) and hands these
/// to the IFC in walk order (`boxes[k]` = k-th `Inline::AtomBox` met), exactly
/// like `FloatBox`.
#[derive(Copy, Clone, Debug)]
pub(crate) struct AtomBoxSize {
    pub width: f32,
    pub height: f32,
    /// Exported baseline measured from the margin-box top. Absence means
    /// the bottom margin edge (CSS 2 §10.8.1).
    pub baseline: Option<f32>,
    /// Another part of the same ruby column follows on a new line.
    pub continues: bool,
}

#[derive(Clone, Copy, Debug)]
struct AtomGeometry {
    box_width: f32,
    box_height: f32,
    paint_x: f32,
    paint_y: f32,
    paint_width: f32,
    paint_height: f32,
}

/// A resolved atomic-inline-box placement returned from the IFC: the
/// line it landed on, and its margin-box top-left in CSS pixels relative to the
/// line box.
#[derive(Copy, Clone, Debug)]
pub(crate) struct AtomBoxPlace {
    pub line: usize,
    pub x: f32,
    pub y: f32,
    /// The containing block that the box's nearest positioned inline
    /// ancestor forms for absolutely positioned descendants of the box that
    /// no closer box contains (CSS 2 §10.1 item 4), as (x, y, width, height)
    /// in the formatting context's frame: x from the content edge, y from
    /// the first line box's top.
    pub inline_cb: Option<[f32; 4]>,
}

/// One finished line box.
#[derive(Debug)]
pub(crate) struct LineOut {
    pub atom_boxes: Vec<Piece>,
    pub alignment_offset: f32,
    pub justification: f32,
    pub pieces: Vec<Piece>,
    /// The line includes an atomic inline box whose independently laid
    /// fragment must stay beside the remaining inline content.
    pub contains_atomic_inline: bool,
    pub height: f32,
    pub baseline: f32,
    pub ascent: f32,
    pub descent: f32,
    /// Ended by a forced break (`<br>`/preserved newline) — exempt from
    /// justification, like the IFC's last line.
    pub forced: bool,
    /// Used CSS pixels (the pen at flush) — the alignment/justify extent. Kept on
    /// the line because a `contain`-fitted replaced box occupies more space
    /// than its painted item reports.
    pub width: f32,
    /// The line box's available band in CSS pixels (float-shortened).
    /// against — every line can differ beside floats). Justification at
    pub left: f32,
    pub right: f32,
    /// Space above this line box where it moved down past floats too close
    /// for any of its content (CSS 2 §9.5).
    pub gap_before: f32,
    /// Inline boxes that hold no content on this line (CSS 2 §10.8).
    pub empty_boxes: Vec<EmptyInlineBox>,
}

/// A positioned (relative or sticky) non-replaced inline box met in the
/// formatting context: CSS 2 §10.1 item 4 forms the containing block of its
/// absolutely positioned descendants from its padding boxes, so it retains
/// its used borders and padding (TRBL).
#[derive(Clone, Copy, Debug)]
struct PositionedInline {
    key: InlineBoxKey,
    border: [f32; 4],
    padding: [f32; 4],
}

/// The inline formatting context builder. Feed it the IFC's inline content,
/// then `finish()` into line boxes. `'t` is the box tree — out-of-flow
/// boxes met in the content are handed back as static-position marks; `'f` is
/// the float environment borrow.
pub(crate) struct Ifc<'a, 'f, 't> {
    dom: &'a Dom,
    base: &'a Url,
    images: &'a ImageSizes,
    forms: &'a [Form],
    vp: Vp,
    /// The content width in CSS pixels — the line-box cap when no float
    /// shortens it.
    cap: f32,
    /// The content box width in px (percentage basis for inline-box edges
    /// and replaced sizing; also the float band's right containing-block edge).
    cb_w_px: f32,
    /// The containing block's definite content HEIGHT in px, when it has one
    /// — the percentage basis for replaced `height`/`min-height`/`max-height`
    /// (§10.5: a percentage against an indefinite height is auto).
    cb_h_px: Option<f32>,
    align: Align2,
    /// CSS Text 3 #text-align-last-property: the alignment of the last line
    /// and of lines ending in a forced break.
    align_last: Align2,
    /// The block's `direction` is `rtl`: the start edge of its line boxes
    /// is their right edge.
    rtl: bool,
    /// Set while `finish` flushes the final line.
    finishing: bool,
    /// A list item's outside marker ascent, which the first line box grows
    /// to hold, as in Blink.
    first_line_ascent: Option<f32>,
    lines: Vec<LineOut>,
    cur: Vec<Piece>,
    /// Every inline ELEMENT entered, with the index of the line it entered
    /// on — the flow positions of boxes that emit no pieces (an empty
    /// `<a name>`/`<span id>` is a real box and a fragment anchor even
    /// though it paints nothing). Content-bearing elements are covered by
    /// their pieces' nodes too; the mark is just their upper bound.
    /// Each mark also carries the element's vertical relative offset.
    marks: Vec<EntryMark>,
    /// Out-of-flow boxes met (static-position marks for the positioned
    /// post-pass) — they emit no pieces.
    oofs: Vec<OofMark<'t>>,
    /// Positioned inline boxes met, in walk order, and the currently open
    /// ones (indices, innermost last).
    positioned: Vec<PositionedInline>,
    positioned_open: Vec<usize>,
    /// Whether a tracked inline box has a relative offset to apply after
    /// line layout. Sideways text keeps its boxes in place: its pieces are
    /// in rotated inline/block coordinates.
    relative_offsets: bool,
    sideways: bool,
    /// Tracked inline boxes that closed without content on the current
    /// line, and those on lines that generated no line box (with the index
    /// of the line box that follows them).
    cur_empty: Vec<EmptyInlineBox>,
    unlined_empty: Vec<(usize, EmptyInlineBox)>,
    pen: f32,
    line_start: f32,
    pending_space: bool,
    /// The first collapsed space owns its typography, even across a style
    /// boundary. Shared shaping can give it a contextual advance as well.
    pending_space_width: Option<f32>,
    /// Whether the pending space allows a soft wrap: CSS Text 3 #line-breaking
    /// lets the box containing a space control the opportunity there, and
    /// of a run of collapsible spaces the first is the one kept.
    pending_space_wraps: bool,
    /// Explicit soft wrap before the next run. Unlike a collapsed space
    /// this has no advance, and can occur inside preserved white space.
    pending_wbr: bool,
    /// The last character of the text just placed in a collapsing mode,
    /// while no space or atomic inline has followed it: a following text run
    /// continues its word unless UAX #14 breaks between them.
    word_end: Option<char>,
    /// A break-spaces opportunity survives inline element/text boundaries.
    preserved_break: bool,
    /// Owed inline-box edge width (margins/borders/padding of opened/closed
    /// inline boxes), in px — folded into the next placement so an edge at a
    /// wrap point travels with the content it precedes.
    pending_gap_px: f32,
    /// The tracked inline boxes currently open, outermost first, shared by
    /// the pieces placed inside them.
    box_stack: Vec<InlineBoxEntry>,
    box_chain: Option<std::sync::Arc<[InlineBoxEntry]>>,
    /// Opened boxes awaiting their first piece: (box, the offset of the
    /// box's border-box start edge within `pending_gap_px`).
    /// Boxes opening at the next piece: key, offset, and whether the box has
    /// its start edge here (`BoxStyle::inline_edges`).
    pending_opens: Vec<(InlineBoxKey, f32, bool)>,
    // ---- floats (§9.5) — inert when `fc` is None ----
    /// The BFC's float context: queried per line (`band`) and appended to when
    /// an inline float is met (`place`). `None` = no floats (intrinsic probe,
    /// atomic-only content) — line boxes span `[0, cap)`, byte-for-byte the
    /// pre-float engine.
    fc: Option<&'f mut FloatCtx>,
    /// The pre-laid float margin-box sizes, in the order the IFC meets them.
    float_boxes: &'f [FloatBox],
    /// Content-box absolute top-left px (the frame float bands/placements use).
    content_left_x: f32,
    content_top_y: f32,
    /// Running px height of the line boxes already flushed — the current line's
    /// top y is `content_top_y + laid_h`.
    laid_h: f32,
    /// Vertical space owed above the next line box (`LineOut::gap_before`).
    line_gap: f32,
    /// Index of the next `Inline::Float` to meet (into `float_boxes`).
    float_next: usize,
    /// Resolved placements (margin-box top-left px), returned by `finish`.
    placements: Vec<FloatPlace>,
    // ---- atomic inline boxes (inline-block/-flex/-grid) — empty slice = none ----
    /// Pre-laid margin-box CSS sizes, in the order the IFC meets the boxes.
    atom_boxes: &'f [AtomBoxSize],
    /// Index of the next `Inline::AtomBox` to meet (into `atom_boxes`).
    atom_next: usize,
    /// Resolved atom-box placements, returned by `finish`.
    atom_places: Vec<AtomBoxPlace>,
    /// The current line box's CSS-pixel float band: `line_end` is its end
    /// edge, which alignment uses; `line_right` is the edge content breaks
    /// against, `line_end` less any `break_inset`.
    line_left: f32,
    line_right: f32,
    line_end: f32,
    /// CSS Text 4 #text-wrap-style: an inline-size reduction that only
    /// line breaking sees, applied to the lines from `break_inset_from` on.
    /// Balancing narrows break decisions; line boxes keep their full width
    /// for alignment and justification.
    break_inset: f32,
    break_inset_from: usize,
    /// `text-indent`, applied to the first formatted line (CSS px).
    indent: f32,
    /// Whether the line about to be composed is the IFC's first (indent gate).
    on_first_line: bool,
    first_line: Option<Box<first_line::FirstLine>>,
    /// An intrinsic-size probe (`intrinsic_w`), not a real layout pass:
    /// `overflow-wrap: break-word`'s emergency breaks must NOT count as
    /// min-content opportunities (CSS Text §5.5 — unlike `anywhere`).
    measuring: bool,
    /// The probe measures min-content (else max-content).
    measuring_min: bool,
    /// Block-level replaced content is positioned by its enclosing fragment.
    /// Only genuine inline atoms need their own post-line position adjustment.
    position_inline_atoms: bool,
    /// A block-level replaced element's own containing block (width, and
    /// height when definite). Its synthetic content line is laid inside the
    /// element's content box, which is not the basis its percentages and
    /// box-sizing resolve against.
    replaced_cb: Option<(f32, Option<f32>)>,
    /// The block container's inherited font/line-height strut. CSS Inline 3
    /// §5.1 requires it to participate even on an otherwise empty line.
    strut: crate::text::ShapedText,
    /// Quirks Mode #the-blocks-ignore-line-height-quirk: in a (limited-)
    /// quirks document the strut sizes only lines with text directly in the
    /// block (or no content), so a column of images stacks without baseline
    /// gaps. Holds the block's node in such documents.
    quirky_strut_root: Option<NodeId>,
    /// Lay no more than this many line boxes: content past them cannot be
    /// seen (a multiline control's scrollport, `textarea_line_budget`).
    line_budget: Option<usize>,
    /// The terminal frontend's cell font (`crate::text::cells`): line boxes
    /// are whole rows and text sits on its row. `None` for graphical layout.
    cells: Option<crate::text::CellMetrics>,
    /// The current bidi paragraph's text and state (CSS Writing Modes 4
    /// #bidi-algo), kept for a block container's laid content; `None` in
    /// intrinsic probes and other formatting contexts.
    bidi: Option<Box<bidi::BidiState>>,
    /// The DOM text being placed, while `text_followed` places a Text
    /// node's run in a painted (not intrinsic or terminal) layout.
    source: Option<SourceCursor>,
    /// Built lazily only for context-dependent text transforms. The content
    /// remains borrowed for this IFC, so run addresses are stable keys.
    text_content: Option<&'t [Inline]>,
    transform_context: std::cell::OnceCell<InlineTextContext>,
    shaping: shaping::Plan,
    shaping_cursor: Option<shaping::Cursor>,
}

struct InlineTextContext {
    offsets: rustc_hash::FxHashMap<(usize, usize), usize>,
    context: crate::text::transform::Context,
}

impl InlineTextContext {
    fn new(content: &[Inline]) -> Self {
        fn collect(
            items: &[Inline],
            text: &mut String,
            offsets: &mut rustc_hash::FxHashMap<(usize, usize), usize>,
        ) {
            for item in items {
                match item {
                    Inline::Text(run, _) => {
                        offsets.insert((run.as_ptr() as usize, run.len()), text.len());
                        text.push_str(run);
                    }
                    Inline::Box { kids, .. } => collect(kids, text, offsets),
                    Inline::Br(_) => text.push('\n'),
                    Inline::Atom(_) | Inline::AtomBox(_) => text.push('\u{fffc}'),
                    Inline::OutOfFlow(_) | Inline::Float(_) | Inline::Opportunity => {}
                }
            }
        }
        let mut text = String::new();
        let mut offsets = rustc_hash::FxHashMap::default();
        collect(content, &mut text, &mut offsets);
        Self {
            offsets,
            context: crate::text::transform::Context::new(&text),
        }
    }
}

/// Where the text being placed came from (`TextOrigin`). Laid-out text is
/// the Text data after `text-transform` and segment-break normalization;
/// this maps each placed segment back to its UTF-16 range of the data, in
/// placement order. Expanding/contracting transformations retain each
/// affected cluster's original range, without shifting unrelated letters.
struct SourceCursor {
    node: NodeId,
    origin: u32,
    ascii: bool,
    byte: usize,
    unit: u32,
    mapped: Option<(String, Vec<TextSourceSpan>)>,
}

impl SourceCursor {
    fn new(origin: TextOrigin, laid: &crate::text::transform::Transformed<'_>) -> Self {
        let mapped = (!laid.mappings.is_empty()).then(|| {
            (
                laid.text.to_string(),
                laid.mappings
                    .iter()
                    .map(|mapping| TextSourceSpan {
                        start: mapping.bytes.start as u32,
                        end: mapping.bytes.end as u32,
                        node: origin.node,
                        offset: origin.offset + mapping.units.start,
                        offset_end: origin.offset + mapping.units.end,
                    })
                    .collect(),
            )
        });
        Self {
            node: origin.node,
            origin: origin.offset,
            ascii: laid.text.is_ascii(),
            byte: 0,
            unit: 0,
            mapped,
        }
    }

    /// Pass over laid-out text that is not placed (collapsed white space,
    /// segment breaks, tabs).
    fn skip(&mut self, text: &str) {
        if self.mapped.is_none() {
            self.unit += if self.ascii {
                text.len() as u32
            } else {
                utf16_len(text)
            };
        }
        self.byte += text.len();
    }

    /// The span of the next placed segment, `text`.
    fn take(&mut self, text: &str) -> Vec<TextSourceSpan> {
        if let Some((laid, spans)) = &self.mapped {
            let end = self.byte + text.len();
            let sources = crate::render::selection::slice_sources(laid, spans, self.byte..end);
            self.byte = end;
            return sources;
        }
        let offset = self.origin + self.unit;
        self.skip(text);
        vec![TextSourceSpan {
            start: 0,
            end: text.len() as u32,
            node: self.node,
            offset,
            offset_end: self.origin + self.unit,
        }]
    }
}

impl<'a, 'f, 't> Ifc<'a, 'f, 't> {
    #[allow(clippy::too_many_arguments)] // a formatting context has this many real inputs
    pub fn new(
        dom: &'a Dom,
        base: &'a Url,
        images: &'a ImageSizes,
        forms: &'a [Form],
        vp: Vp,
        content_w_px: f32,
        cb_h_px: Option<f32>,
        align: Align2,
        indent_px: f32,
        floats: Option<FloatEnv<'f>>,
        atom_boxes: &'f [AtomBoxSize],
    ) -> Ifc<'a, 'f, 't> {
        let cap = content_w_px.max(0.0);
        // CSS Text 3 §9.1 permits a negative hanging indent; do not clamp it
        // to a presentation edge in canonical layout.
        let indent = if indent_px.is_finite() {
            indent_px
        } else {
            0.0
        };
        let (fc, float_boxes, content_left_x, content_top_y) = match floats {
            Some(env) => (Some(env.fc), env.boxes, env.left_x, env.top_y),
            None => (None, &[][..], 0.0, 0.0),
        };
        let mut ifc = Ifc {
            dom,
            base,
            images,
            forms,
            vp,
            cap,
            cb_w_px: content_w_px,
            cb_h_px,
            align,
            align_last: if align == Align2::Justify {
                Align2::Left
            } else {
                align
            },
            rtl: false,
            finishing: false,
            first_line_ascent: None,
            lines: Vec::new(),
            cur: Vec::new(),
            marks: Vec::new(),
            oofs: Vec::new(),
            positioned: Vec::new(),
            positioned_open: Vec::new(),
            relative_offsets: false,
            sideways: false,
            cur_empty: Vec::new(),
            unlined_empty: Vec::new(),
            pen: 0.0,
            line_start: 0.0,
            pending_space: false,
            pending_space_width: None,
            pending_space_wraps: false,
            pending_wbr: false,
            word_end: None,
            preserved_break: false,
            pending_gap_px: 0.0,
            box_stack: Vec::new(),
            box_chain: None,
            pending_opens: Vec::new(),
            fc,
            float_boxes,
            content_left_x,
            content_top_y,
            laid_h: 0.0,
            line_gap: 0.0,
            float_next: 0,
            placements: Vec::new(),
            atom_boxes,
            atom_next: 0,
            atom_places: Vec::new(),
            line_left: 0.0,
            line_right: cap,
            line_end: cap,
            break_inset: 0.0,
            break_inset_from: 0,
            indent,
            on_first_line: true,
            first_line: None,
            measuring: false,
            measuring_min: false,
            position_inline_atoms: true,
            replaced_cb: None,
            strut: crate::text::shape(" ", &crate::text::TextStyle::default()),
            quirky_strut_root: None,
            line_budget: None,
            cells: crate::text::cell_metrics(),
            bidi: None,
            source: None,
            text_content: None,
            transform_context: std::cell::OnceCell::new(),
            shaping: shaping::Plan::default(),
            shaping_cursor: None,
        };
        ifc.begin_line();
        ifc
    }

    /// The vertical alignment a piece is laid with. The terminal's cell font
    /// has no sub-row positions: `sub`/`super`, `middle` and length shifts
    /// cannot move a run of text part of a row and never warrant a row of
    /// their own, so text stays on the line's baseline. Atomic inline boxes
    /// keep their CSS 2.2 §10.8.1 alignment.
    fn piece_align(&self, piece: &Piece) -> VerticalAlign {
        if self.cells.is_some() && piece.text_style.is_some() && !piece.atom_box {
            VerticalAlign::Baseline
        } else {
            piece.vertical_align
        }
    }

    /// Size a block-level replaced element laid by `block_atom_content`
    /// against its own containing block rather than this IFC's width.
    pub fn set_replaced_containing_block(&mut self, width: f32, height: Option<f32>) {
        self.replaced_cb = Some((width, height));
    }

    /// Mark this IFC as an intrinsic-size probe (see the `measuring` field).
    pub fn mark_measuring(&mut self, min_content: bool) {
        self.measuring = true;
        self.measuring_min = min_content;
    }

    /// Lay sideways (vertical) text: inline boxes keep their laid positions,
    /// because the pieces are in rotated coordinates.
    pub fn mark_sideways(&mut self) {
        self.sideways = true;
    }

    /// Set the current line box's left/right boundaries from the float band at
    /// its vertical position (§9.5.1 — the current and subsequent line boxes are
    /// shortened to make room for a float's margin box). With no floats the band
    /// is the full content width, so `pen`/`line_start` land exactly where the
    /// pre-float engine put them.
    fn begin_line(&mut self) {
        let (left, right) = match &self.fc {
            Some(fc) if !fc.is_empty() => {
                let y = self.content_top_y + self.laid_h;
                // Probe with the root inline's nominal line height. Once a
                // line is built, `laid_h` advances by its actual metrics and
                // the next band is queried at the true y.
                let probe_h = 1.2 * crate::dom::FONT_SIZE_INITIAL;
                let (li, ri) = fc.band(y, probe_h);
                let own_l = self.content_left_x;
                let own_r = own_l + self.cb_w_px;
                let l = (own_l.max(li) - own_l).max(0.0);
                let r = (own_r.min(ri) - own_l).max(0.0);
                (l.min(self.cap), r.min(self.cap))
            }
            _ => (0.0, self.cap),
        };
        self.line_left = left;
        self.line_end = right.max(left);
        self.line_right = self.breaking_edge();
        let indent = if self.on_first_line { self.indent } else { 0.0 };
        let moved = self.line_left + indent - self.line_start;
        self.line_start = self.line_left + indent;
        self.pen = self.line_start;
        self.pending_space = false;
        self.preserved_break = false;
        self.pending_wbr = false;
        // Empty boxes at the start of a line that moves past floats move
        // with it.
        for empty in &mut self.cur_empty {
            empty.x0 += moved;
            empty.x1 += moved;
        }
    }

    /// CSS 2 §9.5: an empty line box shortened by floats so far that its next
    /// content does not fit moves down to the nearest float bottom, until
    /// some content fits or no float shortens it. Returns whether it moved.
    fn move_line_below_floats(&mut self) -> bool {
        if !self.cur.is_empty()
            || self.pen > self.line_start
            || (self.line_left <= 0.0 && self.line_end >= self.cap)
        {
            return false;
        }
        let y = self.content_top_y + self.laid_h;
        let probe_h = 1.2 * crate::dom::FONT_SIZE_INITIAL;
        let Some(bottom) = self
            .fc
            .as_deref()
            .and_then(|fc| fc.next_bottom(y, probe_h))
            .filter(|&bottom| bottom > y)
        else {
            return false;
        };
        self.laid_h += bottom - y;
        self.line_gap += bottom - y;
        self.begin_line();
        true
    }

    /// Place the k-th inline float met (§9.5.1): pull it aside into the float
    /// context and shorten the current + subsequent line boxes. CSS 2.2 §9.5
    /// explicitly keeps a float encountered after inline content on the same
    /// line when its margin box fits the remaining space. Earlier inline boxes
    /// move to the other side of a left float; a right float shortens their band.
    /// https://www.w3.org/TR/CSS22/visuren.html#floats
    /// The ascent and height of the line box holding `pieces` (CSS 2
    /// §10.8): baseline-aligned pieces and the strut set the ascent and
    /// descent; top/bottom-aligned pieces only the height.
    fn line_extent(&self, pieces: &[Piece]) -> (f32, f32) {
        let no_strut = crate::text::ShapedText::default();
        // Quirks #the-line-height-calculation-quirk: whitespace that
        // survives collapsing, such as a space between two images (held as
        // the next piece's `space_before`), is text too.
        let strut = if let Some(root) = self.quirky_strut_root
            && !pieces.is_empty()
            && !pieces.iter().enumerate().any(|(index, piece)| {
                (piece.text_style.is_some() && piece.item.style_node == root)
                    || (index > 0 && piece.space_before)
            }) {
            &no_strut
        } else {
            &self.strut
        };
        // Quirks Mode #the-line-height-calculation-quirk. An empty
        // inline with no inline-axis border or padding (including a br
        // recorded for CSSOM) keeps its rect without growing this line.
        // An otherwise empty forced line still receives its own strut.
        let empty_boxes = self.cur_empty.iter().filter(|e| {
            self.quirky_strut_root.is_none() || e.entry.edges[1] != 0. || e.entry.edges[2] != 0.
        });
        // CSS 2 #line-height: top/bottom-aligned boxes constrain the whole
        // line's height, not its baseline ascent/descent. Counting a tall
        // top-aligned slide as an ascent adds an unnecessary descender gap.
        let edge_aligned_height = pieces
            .iter()
            .filter(|p| {
                matches!(
                    self.piece_align(p),
                    VerticalAlign::Top | VerticalAlign::Bottom
                )
            })
            .map(Piece::layout_height)
            .chain(empty_boxes.clone().filter_map(|empty| {
                matches!(
                    empty.entry.vertical_align,
                    VerticalAlign::Top | VerticalAlign::Bottom
                )
                .then_some(empty.entry.line_height)
            }))
            .fold(0.0, f32::max);
        let ascent = pieces
            .iter()
            .map(|p| match self.piece_align(p) {
                VerticalAlign::Top | VerticalAlign::Bottom => 0.0,
                VerticalAlign::Shift(rise) => p.ascent + rise,
                VerticalAlign::Middle(half_x) => p.layout_height() / 2.0 + half_x,
                VerticalAlign::TextTop(ascent) => ascent,
                VerticalAlign::TextBottom(descent) => p.layout_height() - descent,
                _ => p.ascent,
            })
            .chain(empty_boxes.clone().map(|empty| {
                let entry = empty.entry;
                match entry.vertical_align {
                    VerticalAlign::Top | VerticalAlign::Bottom => 0.,
                    VerticalAlign::Shift(rise) => entry.baseline + rise,
                    VerticalAlign::Middle(half_x) => entry.line_height / 2. + half_x,
                    VerticalAlign::TextTop(ascent) => ascent,
                    VerticalAlign::TextBottom(descent) => entry.line_height - descent,
                    _ => entry.baseline,
                }
            }))
            .fold(strut.baseline, f32::max);
        let descent = pieces
            .iter()
            .map(|p| match self.piece_align(p) {
                VerticalAlign::Top | VerticalAlign::Bottom => 0.0,
                VerticalAlign::Shift(rise) => p.descent - rise,
                VerticalAlign::Middle(half_x) => p.layout_height() / 2.0 - half_x,
                VerticalAlign::TextTop(ascent) => p.layout_height() - ascent,
                VerticalAlign::TextBottom(descent) => descent,
                _ => p.descent,
            })
            // CSS 2.2 §10.8.1: a line-height below the content area gives a
            // negative half-leading, so these depths can be negative.
            .chain(empty_boxes.clone().map(|empty| {
                let entry = empty.entry;
                let descent = entry.line_height - entry.baseline;
                match entry.vertical_align {
                    VerticalAlign::Top | VerticalAlign::Bottom => 0.,
                    VerticalAlign::Shift(rise) => descent - rise,
                    VerticalAlign::Middle(half_x) => entry.line_height / 2. - half_x,
                    VerticalAlign::TextTop(ascent) => entry.line_height - ascent,
                    VerticalAlign::TextBottom(descent) => descent,
                    _ => descent,
                }
            }))
            .fold(strut.line_height - strut.baseline, f32::max);
        let ascent = match self.first_line_ascent {
            Some(marker_ascent) if self.lines.is_empty() => ascent.max(marker_ascent),
            _ => ascent,
        };
        let height = (ascent + descent)
            .max(strut.line_height)
            .max(edge_aligned_height);
        (ascent, height)
    }

    fn place_float(&mut self) {
        let idx = self.float_next;
        self.float_next += 1;
        let leading = self.pen <= self.line_start;
        let line_y = self.content_top_y + self.laid_h;
        let cb_l = self.content_left_x;
        let cb_r = self.content_left_x + self.cb_w_px;
        // The line box as it stands, aligned on its baseline: a float
        // that does not fit beside it goes below it (CSS 2 §9.5).
        let (_, line_height) = self.line_extent(&self.cur);
        let (Some(fc), Some(fb)) = (self.fc.as_deref_mut(), self.float_boxes.get(idx).copied())
        else {
            return;
        };
        let fits_current = leading || super::css_px_fits(fb.mw, self.line_end - self.pen);
        let top_min = if fits_current {
            line_y
        } else {
            line_y + line_height
        };
        let (x, y) = fc.place(fb, top_min, cb_l, cb_r);
        self.placements.push(FloatPlace { index: idx, x, y });
        if leading {
            // The current (empty) line's edges just moved — re-query the band.
            self.begin_line();
        } else if fits_current && y < line_y + line_height {
            let (left, right) = fc.band(line_y, line_height);
            let next_left = (cb_l.max(left) - cb_l).clamp(0.0, self.cap);
            let next_right = (cb_r.min(right) - cb_l).clamp(next_left, self.cap);
            let shift = next_left - self.line_left;
            for piece in &mut self.cur {
                piece.x += shift;
            }
            for empty in &mut self.cur_empty {
                empty.x0 += shift;
                empty.x1 += shift;
            }
            // Atomic-inline placeholders are in `cur` until flush_line, so
            // their eventual fragment placements receive the same translation.
            self.pen += shift;
            self.line_start += shift;
            self.line_left = next_left;
            self.line_end = next_right;
            self.line_right = self.breaking_edge();
        }
    }

    /// The edge the current line's content breaks against.
    fn breaking_edge(&self) -> f32 {
        if self.lines.len() >= self.break_inset_from {
            (self.line_end - self.break_inset).max(self.line_left)
        } else {
            self.line_end
        }
    }

    /// CSS Text 4 #text-wrap-style: narrow line breaking by `inset` CSS px
    /// from line `from` on, without narrowing the line boxes. Must precede
    /// `run`.
    pub fn set_break_inset(&mut self, inset: f32, from: usize) {
        self.break_inset = inset.max(0.0);
        self.break_inset_from = from;
        self.line_right = self.breaking_edge();
    }

    /// Lay the IFC's content. `root` is the block container's own inline
    /// context (text directly under the block uses it).
    pub fn run(&mut self, content: &'t [Inline], root: &InlineStyle) {
        let mut root = self.form_context(root.node, root);
        // CSS 2 #propdef-vertical-align is not inherited. Its accumulated
        // aligned-subtree offset only belongs to the enclosing line; a new
        // inline formatting context starts at its own baseline. In particular
        // a table cell's top/middle alignment must not align every descendant.
        root.vertical_align = VerticalAlign::Baseline;
        let quirks = self.quirky_strut_root(root.node);
        self.first_line = self.first_line_plan(content, &root, quirks);
        self.run_resolved(content, &root, quirks);
    }

    fn quirky_strut_root(&self, node: NodeId) -> Option<NodeId> {
        let document = self
            .dom
            .owner_document(node)
            .filter(|_| node != NO_NODE)
            .unwrap_or(self.dom.document());
        (self.dom.document_mode(document) != html5ever::tree_builder::QuirksMode::NoQuirks)
            .then_some(node)
    }

    fn run_resolved(&mut self, content: &'t [Inline], root: &InlineStyle, quirks: Option<NodeId>) {
        self.text_content = Some(content);
        self.transform_context.take();
        self.shaping = shaping::Plan::new(self, content, root);
        self.strut = crate::text::shape(" ", &root.text_style());
        self.quirky_strut_root = quirks;
        for (index, inl) in content.iter().enumerate() {
            let following = Following {
                rest: &content[index + 1..],
                ctx: root,
                closing_edge: 0.0,
                outer: None,
            };
            self.walk(inl, root, &following);
        }
    }

    /// Preserve the semantic form activation target while flowing a live
    /// button's authored child boxes. The button must not become a synthetic
    /// control atom, but its text/icon items still need the same `Link::Form`
    /// target that the terminal form interaction path uses for submission.
    fn form_context(&self, node: NodeId, parent: &InlineStyle) -> InlineStyle {
        let mut context = if node == NO_NODE || parent.pseudo.is_some() {
            parent.clone()
        } else {
            InlineStyle::derive(self.dom, node, parent, self.base)
        };
        if let Some((form, field)) = self.forms.iter().enumerate().find_map(|(form, form_data)| {
            form_data
                .fields
                .iter()
                .enumerate()
                .find_map(|(field, field_data)| {
                    (field_data.live_node == Some(node)).then_some((form, field))
                })
        }) {
            context.kind = ItemKind::Form;
            context.link = Some(Link::Form { form, field });
        }
        context
    }

    fn walk(&mut self, inl: &'t Inline, ctx: &InlineStyle, following: &Following<'_, 't>) {
        match inl {
            Inline::Text(t, origin) => self.text_followed(t, *origin, ctx, Some(following)),
            Inline::Br(id) => self.html_break(*id, ctx),
            Inline::Opportunity => {
                self.word_end = None;
                self.pending_wbr = true;
            }
            // An inline-level replaced box: its margin/border/padding edges
            // take real inline space around the content box (§9.4.2/§10.8),
            // through the same owed-edge channel as inline boxes — a
            // `margin-left:50%` hero video sits at mid-line, not col 0.
            Inline::Atom(a) if a.node != NO_NODE => {
                let style = BoxStyle::of(self.dom, a.node, self.vp);
                // Replaced inline elements establish their own computed text
                // style for intrinsic labels/alt text. In particular, form
                // controls commonly reset the surrounding form's font size;
                // measuring with the parent context makes an auto-width
                // button substantially too wide.
                let atom_context = self.form_context(a.node, ctx);
                // Replaced form controls' AtomGeometry is their complete
                // border box (the graphical painter needs that exact surface
                // and hit target). Other atomic content retains the historical
                // content-box geometry with border/padding carried as inline
                // edges. Margins remain outside both representations.
                let complete_border_box =
                    matches!(&a.kind, AtomKind::Control { .. } | AtomKind::Gauge);
                let edges = if complete_border_box {
                    [self.margin_px(&style, LEFT), self.margin_px(&style, RIGHT)]
                } else {
                    [self.edge_px(&style, LEFT), self.edge_px(&style, RIGHT)]
                };
                self.pending_gap_px += edges[0];
                if let Some(bidi) = self.bidi.as_mut() {
                    bidi.next_atom = Some(bidi::AtomBidi::replaced(&style, edges));
                }
                self.atom(a, &atom_context, ctx.ws.wraps());
                if let Some(bidi) = self.bidi.as_mut() {
                    bidi.next_atom = None;
                }
                self.pending_gap_px += edges[1];
            }
            Inline::Atom(a) => self.atom(a, ctx, ctx.ws.wraps()),
            // A static-position mark, nothing more: the hypothetical box
            // would have entered here (§10.3.7 — "UAs are free to make a
            // guess"; ours is the exact pen position).
            Inline::OutOfFlow(b) => {
                // §10.3.7: only an originally inline-level box's hypothetical
                // box sits on the line (and follows text-align); a block-level
                // one starts at the containing block's edge. Generated boxes
                // default to inline.
                let inline_level = b.node == NO_NODE
                    || self
                        .dom
                        .effective_display(b.node)
                        .is_some_and(|display| display.starts_with("inline"));
                // CSS 2 §9.4.3: the hypothetical box moves with the
                // relatively positioned inline boxes enclosing it.
                let offset = self.box_stack.last().map_or([0.0; 2], |entry| entry.offset);
                if inline_level && let Some(bidi) = self.bidi.as_mut() {
                    bidi.insert_static(self.oofs.len(), self.box_chain.clone());
                }
                self.oofs.push(OofMark {
                    b,
                    line: self.lines.len(),
                    // A block-level box's margin box ignores floats (CSS 2
                    // §9.5), so its hypothetical box starts at the content
                    // edge even beside a float (CSS Position 3 #staticpos-rect).
                    x_px: if inline_level {
                        self.pen + self.pending_gap_px
                    } else {
                        0.0
                    } + offset[0],
                    dy: offset[1],
                    ctx: ctx.clone(),
                    inline_cb: None,
                    cb: self.positioned_open.last().copied(),
                    aligned: !inline_level,
                })
            }
            // A float (§9.5): pulled aside into the float context; it emits no
            // inline content, but shortens the line boxes beside it.
            Inline::Float(_) => self.place_float(),
            // An atomic inline box (inline-block/-flex/-grid): reserve its
            // pre-laid margin box on the line; the block flow splices its
            // content fragment at the resolved position.
            Inline::AtomBox(b) => self.place_atom_box(b, ctx, following),
            Inline::Box { node, style, kids } => {
                // Generated ::before/::after inline boxes have no DOM node;
                // their inherited text context is the originating element's
                // surrounding context and their own box model is in `style`.
                let inner = if *node == crate::layout2::NO_NODE {
                    ctx.with_pseudo(self.dom, style.pseudo)
                } else {
                    self.form_context(*node, ctx)
                };
                let key = if *node == crate::layout2::NO_NODE {
                    style.pseudo.map(|(origin, which)| (origin, Some(which)))
                } else {
                    Some((*node, None))
                };
                // CSS Positioned Layout 3 #position-property: a relative or
                // sticky inline box is offset after line layout and forms
                // the containing block of its absolutely positioned
                // descendants (an absolute/fixed one was blockified).
                let positioned = style.position.positioned() && !self.sideways;
                // Decorated boxes paint their line fragments; CSSOM View
                // #dom-element-getclientrects also measures every element's
                // non-replaced inline box. Intrinsic sizing needs neither.
                // CSS Writing Modes 4 #bidi-box-model / CSS 2 §8.6: the
                // box's start edge is its left edge, or its right edge when
                // its direction is right-to-left. The logical pen lays the
                // start edge first; the bidi pass places both physically.
                let (start_side, end_side) = if style.rtl {
                    (RIGHT, LEFT)
                } else {
                    (LEFT, RIGHT)
                };
                let tracked = key.filter(|_| !self.measuring).and_then(|key| {
                    let decorated = inline_box_decorated(self.dom, key, style);
                    let edge = |side: usize| self.bp_px(style, side);
                    // CSS Color 4 #transparency and CSS Pseudo 4
                    // #first-letter-styling. Paint every translucent
                    // inline box as a group without changing line layout.
                    let opacity_group = (style.opacity < 1.0).then(|| InlineOpacity {
                        alpha: style.opacity,
                        z: if style.position.positioned() {
                            style.z_index.unwrap_or(0)
                        } else {
                            0
                        },
                    });
                    if key.1.is_some() && !decorated && !positioned && opacity_group.is_none() {
                        return None;
                    }
                    // The box's own strut, like the block container's
                    // (CSS 2 #inline-non-replaced, #leading).
                    let strut = crate::text::shape(" ", &inner.text_style());
                    // CSS 2 §9.4.3 / CSS Positioned Layout 3
                    // #relpos-insets: percentages refer to the containing
                    // block, this formatting context's content box (CSS 2
                    // §10.1 item 2). The offsets of enclosing boxes add.
                    let (dx, dy) = if positioned {
                        style.paint_offset(self.cb_w_px, self.cb_h_px, 0.0, 0.0)
                    } else {
                        (0.0, 0.0)
                    };
                    let outer = self.box_stack.last().map_or([0.0; 2], |entry| entry.offset);
                    Some(InlineBoxEntry {
                        key,
                        decorated,
                        opacity_group,
                        vertical_edges: [edge(TOP), edge(BOTTOM)],
                        ascent: strut.ascent,
                        descent: strut.descent,
                        baseline: strut.baseline,
                        line_height: strut.line_height,
                        vertical_align: inner.vertical_align,
                        offset: [outer[0] + dx, outer[1] + dy],
                        rtl: style.rtl,
                        edges: [
                            self.margin_px(style, LEFT),
                            edge(LEFT),
                            edge(RIGHT),
                            self.margin_px(style, RIGHT),
                        ],
                    })
                });
                if *node != crate::layout2::NO_NODE {
                    let dy = tracked.map_or(0.0, |entry| entry.offset[1]);
                    self.marks.push(EntryMark {
                        node: *node,
                        line: self.lines.len(),
                        dy,
                        empty_x: None,
                    });
                }
                let positioned_index = tracked.filter(|_| positioned).map(|entry| {
                    let padding = |side: usize| {
                        style.padding[side]
                            .resolve(Some(self.cb_w_px))
                            .unwrap_or(0.0)
                    };
                    self.positioned.push(PositionedInline {
                        key: entry.key,
                        border: style.border,
                        padding: [padding(TOP), padding(RIGHT), padding(BOTTOM), padding(LEFT)],
                    });
                    self.positioned_open.push(self.positioned.len() - 1);
                    self.relative_offsets |= entry.offset != [0.0; 2];
                });
                // HL3 (CSS Writing Modes 4 #unicode-bidi): the box's bidi
                // controls precede its start edge in the paragraph text.
                let controls = style.unicode_bidi.controls(style.rtl);
                if let Some(bidi) = self.bidi.as_mut() {
                    bidi.open_box(controls, style.rtl);
                }
                if let Some(entry) = tracked {
                    self.pending_opens.push((
                        entry.key,
                        self.pending_gap_px + self.margin_px(style, start_side),
                        style.inline_edges[0],
                    ));
                    self.box_stack.push(entry);
                    self.box_chain = Some(self.box_stack.as_slice().into());
                }
                self.pending_gap_px += self.edge_px(style, start_side);
                let closing_edge = self.edge_px(style, end_side);
                for (index, k) in kids.iter().enumerate() {
                    let rest = Following {
                        rest: &kids[index + 1..],
                        ctx: &inner,
                        closing_edge,
                        outer: Some(following),
                    };
                    self.walk(k, &inner, &rest);
                }
                if let Some(entry) = tracked {
                    self.close_box(entry, style, ctx);
                }
                if positioned_index.is_some() {
                    self.positioned_open.pop();
                }
                self.pending_gap_px += self.edge_px(style, end_side);
                if let Some(bidi) = self.bidi.as_mut() {
                    bidi.close_box(controls, style.rtl);
                }
            }
        }
    }

    /// An inline box's leading/trailing edge (margin+border+padding) in px —
    /// real inline space per §9.4.2, replacing the old engine's "abutting
    /// links" gap heuristic with the page's own geometry.
    fn edge_px(&self, style: &BoxStyle, side: usize) -> f32 {
        let m = style.margin[side]
            .resolve(Some(self.cb_w_px))
            .unwrap_or(0.0);
        let p = style.padding[side]
            .resolve(Some(self.cb_w_px))
            .unwrap_or(0.0);
        m + style.border[side] + p
    }

    fn margin_px(&self, style: &BoxStyle, side: usize) -> f32 {
        let basis = if self.measuring { 0.0 } else { self.cb_w_px };
        style.margin[side].resolve(Some(basis)).unwrap_or(0.0)
    }

    /// An inline box's border plus padding on `side`, in px.
    fn bp_px(&self, style: &BoxStyle, side: usize) -> f32 {
        style.border[side]
            + style.padding[side]
                .resolve(Some(self.cb_w_px))
                .unwrap_or(0.0)
    }

    /// Emit a text run under `ctx`.
    pub fn text(&mut self, t: &str, ctx: &InlineStyle) {
        self.text_followed(t, TextOrigin::NONE, ctx, None);
    }

    /// Whether the line budget is laid: what follows cannot be seen.
    fn line_budget_spent(&self) -> bool {
        self.line_budget
            .is_some_and(|budget| self.lines.len() >= budget)
    }

    /// `text` within the inline tree, where a word ending the run can be
    /// continued by the following items: CSS Text 3 #line-breaking provides
    /// no soft wrap opportunity at an inline box boundary itself, so
    /// `<a>link</a>.` or `<b>W</b>ord` wraps as one word.
    fn text_followed(
        &mut self,
        t: &str,
        origin: TextOrigin,
        ctx: &InlineStyle,
        following: Option<&Following<'_, 't>>,
    ) {
        if self.on_first_line
            && let Some(plan) = &self.first_line
            && let Some((first, end, units)) = plan.styled_prefix(self.dom, origin, t, ctx)
        {
            if end < t.len() {
                self.place_run(&t[..end], origin, &first, None);
                self.place_run(
                    &t[end..],
                    TextOrigin {
                        node: origin.node,
                        offset: origin.offset + units,
                    },
                    ctx,
                    following,
                );
            } else {
                self.place_run(t, origin, &first, following);
            }
            return;
        }
        self.place_run(t, origin, ctx, following);
    }

    fn place_run(
        &mut self,
        t: &str,
        origin: TextOrigin,
        ctx: &InlineStyle,
        following: Option<&Following<'_, 't>>,
    ) {
        if ctx.font_zero {
            // `font-size:0` text occupies no CSS geometry (the copyable-but-unseen
            // idiom); it neither paints nor owes spaces.
            return;
        }
        self.shaping_cursor = self.shaping.cursor(t);
        let t = self.transformed_text(t, origin, ctx);
        // Graphical selection and Find need the first DOM text node of
        // a match. A terminal normally needs only cell positions. Preserve
        // source spans for skipped lines so it can also reveal those nodes.
        self.source = (!origin.is_none()
            && !self.measuring
            && (self.cells.is_none()
                || self.first_line.is_some()
                || matches!(ctx.pseudo, Some((_, PseudoEl::FirstLetter)))
                || self.dom.inside_hidden_contents(origin.node)))
        .then(|| SourceCursor::new(origin, &t));
        self.place_text(&t.text, ctx, following);
        self.source = None;
        self.shaping_cursor = None;
    }

    fn transformed_text<'s>(
        &self,
        text: &'s str,
        origin: TextOrigin,
        ctx: &InlineStyle,
    ) -> crate::text::transform::Transformed<'s> {
        let context = if ctx.transform.needs_context() {
            self.text_content.and_then(|content| {
                let context = self
                    .transform_context
                    .get_or_init(|| InlineTextContext::new(content));
                context
                    .offsets
                    .get(&(text.as_ptr() as usize, text.len()))
                    .map(|&offset| (&context.context, offset))
            })
        } else {
            None
        };
        let single = !ctx.transform.is_math()
            || origin.is_none()
            || self.dom.text_content(origin.node).chars().count() == 1;
        ctx.transform.transform(
            text,
            ctx.language.as_deref(),
            ctx.ws.converts_to_spaces(),
            !ctx.ws.collapses_spaces(),
            single,
            context,
        )
    }

    fn skip_source(&mut self, text: &str) {
        if let Some(cursor) = self.shaping_cursor.as_mut() {
            cursor.byte += text.len();
        }
        if let Some(source) = self.source.as_mut() {
            source.skip(text);
        }
    }

    fn take_source(&mut self, text: &str) -> Vec<TextSourceSpan> {
        if let Some(cursor) = self.shaping_cursor.as_mut() {
            cursor.byte += text.len();
        }
        self.source
            .as_mut()
            .map_or_else(Vec::new, |source| source.take(text))
    }

    fn context_for(&self, text: &str) -> Option<crate::text::context::ContextSlice> {
        let slice = self
            .shaping
            .range(self.shaping_cursor.as_ref()?, text.len())?;
        (slice.context.text.get(slice.range.clone()) == Some(text)).then_some(slice)
    }

    fn shape_current(&self, text: &str, ctx: &InlineStyle) -> crate::text::ShapedText {
        self.context_for(text).map_or_else(
            || crate::text::shape(text, &ctx.text_style()),
            |context| context.shape(&ctx.text_style()),
        )
    }

    fn advance_in(
        text: &str,
        ctx: &InlineStyle,
        context: Option<&crate::text::context::ContextSlice>,
    ) -> f32 {
        context.map_or_else(
            || crate::text::shape(text, &ctx.text_style()).advance,
            |context| context.advance(),
        )
    }

    fn first_line_in(
        text: &str,
        ctx: &InlineStyle,
        width: f32,
        breaks: crate::text::TextBreakStyle,
        context: Option<&crate::text::context::ContextSlice>,
    ) -> usize {
        context.map_or_else(
            || crate::text::first_line_end(text, &ctx.text_style(), width, breaks),
            |context| {
                crate::text::context::first_line_end(
                    context,
                    text,
                    width,
                    breaks,
                    !ctx.ws.collapses_spaces() && !ctx.ws.breaks_spaces(),
                )
            },
        )
    }

    /// `text_followed`'s laid-out text `t`, placed word by word or as
    /// preserved segments.
    fn place_text(&mut self, t: &str, ctx: &InlineStyle, following: Option<&Following<'_, 't>>) {
        if ctx.ws.collapses_spaces() {
            let mut word = String::new();
            for c in t.chars() {
                if is_collapsible_space(c) {
                    if !word.is_empty() {
                        if self.line_budget_spent() {
                            return;
                        }
                        self.word(&word, ctx, 0.0);
                        word.clear();
                    }
                    let space_width = self
                        .shaping_cursor
                        .as_ref()
                        .and_then(|cursor| self.shaping.range(cursor, c.len_utf8()))
                        .map(|context| context.advance())
                        .unwrap_or_else(|| Self::space_advance(ctx));
                    self.skip_source(c.encode_utf8(&mut [0; 4]));
                    if c == '\n' && ctx.ws.preserves_newlines() {
                        self.forced_break();
                    } else {
                        if !self.pending_space {
                            self.pending_space_wraps = ctx.ws.wraps();
                            self.pending_space_width = Some(space_width);
                            // The collapsed space is one U+0020 of the bidi
                            // paragraph, at its logical place among the
                            // inline boxes' controls, whether or not it is
                            // kept on the line.
                            if let Some(bidi) = self.bidi.as_mut() {
                                bidi.text.push(' ');
                            }
                        }
                        self.pending_space = true;
                    }
                    self.word_end = None;
                } else {
                    word.push(c);
                }
            }
            if !word.is_empty() {
                let continuation = following.map_or(0.0, |following| {
                    self.continuation(word.chars().next_back().unwrap(), following)
                });
                self.word(&word, ctx, continuation);
            }
        } else {
            self.word_end = None;
            // Preserved modes: newlines force breaks; tabs advance to the
            // next `tab-size` stop (CSS Text §3; a 0 tab renders no advance);
            // spaces are literal.
            for (i, seg) in t.split('\n').enumerate() {
                if self.line_budget_spent() {
                    return;
                }
                if i > 0 {
                    self.skip_source("\n");
                    self.forced_break();
                }
                for (j, piece) in seg.split('\t').enumerate() {
                    if j > 0 {
                        self.skip_source("\t");
                        let tab = self.tab_advance(ctx);
                        if tab > 0.0 {
                            // A preserved tab is a UAX #9 segment separator.
                            // A zero tab renders nothing and leaves the
                            // adjacent runs one piece.
                            if let Some(bidi) = self.bidi.as_mut() {
                                bidi.text.push('\t');
                            }
                            let explicit = std::mem::take(&mut self.pending_wbr);
                            if ctx.ws.breaks_spaces() || explicit {
                                let advance =
                                    |pen: f32, start: f32| tab - (pen - start).max(0.0) % tab;
                                if (explicit || self.preserved_break && ctx.ws.wraps())
                                    && self.pen > self.line_start
                                    && !super::css_px_fits(
                                        advance(self.pen, self.line_start),
                                        self.line_right - self.pen,
                                    )
                                {
                                    self.soft_break();
                                }
                                // The tab's advance is a gap, not a shaped
                                // U+0020: merging it into a text run would
                                // replace its tab-stop width when reshaped.
                                self.pen += advance(self.pen, self.line_start);
                                self.preserved_break = ctx.ws.breaks_spaces();
                            } else {
                                let rel = (self.pen - self.line_start).max(0.0);
                                self.pen = self.line_start + (rel / tab).floor().mul_add(tab, tab);
                            }
                        }
                    }
                    if !piece.is_empty() {
                        self.preserved(piece, ctx);
                    }
                }
            }
        }
    }

    /// Place the anonymous replaced element generated by
    /// `list-style-image` (CSS Lists 3 §3.2). The marker has no DOM node of
    /// its own, but it inherits the list item's paint context and participates
    /// in the same line-breaking stream as the following content.
    pub fn marker_image(&mut self, source: &str, ctx: &InlineStyle) {
        let (width, height) = marker_image_size(self.dom, self.images, source, ctx.font_size);
        self.place_atom(
            AtomGeometry {
                box_width: width,
                box_height: height,
                paint_x: 0.0,
                paint_y: 0.0,
                paint_width: width,
                paint_height: height,
            },
            InlineItem {
                text: String::new(),
                terminal_text: None,
                kind: ItemKind::Image,
                graphical_image: None,
                image: Some(source.to_string()),
                emph: Emphasis::default(),
                style_node: ctx.node,
                pseudo: ctx.pseudo,
                node: NO_NODE,
                link: None,
                crop: false,
                pixelated: false,
                invisible: ctx.invisible,
            },
            None,
            false,
            false,
            ctx.vertical_align,
            self.pending_space_advance(ctx),
            ctx.ws.wraps(),
        );
    }

    /// CSS Lists 3 #valdef-list-style-position-inside: an inside marker is an
    /// inline at the start of the list item's contents, its image before its
    /// text, in the marker's own text style (#marker-properties). `inl` is
    /// the item's.
    pub fn inside_marker(&mut self, text: Option<&str>, image: Option<&str>, inl: &InlineStyle) {
        if text.is_none() && image.is_none() {
            return;
        }
        let mut ctx = inl.marker(self.dom).into_owned();
        if let Some(source) = image {
            ctx.kind = ItemKind::Image;
            self.marker_image(source, &ctx);
        }
        if let Some(text) = text {
            ctx.kind = ItemKind::Text;
            self.text(text, &ctx);
        }
    }

    /// One word in a collapsing mode. Parley's Unicode line breaker supplies
    /// UAX #14 opportunities (including CJK and complex scripts); CSS remains
    /// responsible for the selected word/overflow break strengths.
    ///
    /// A word continuing the previous run's (no space, and no UAX #14
    /// opportunity between them) never wraps away from it; `continuation` is
    /// the width of what continues this word, which must share its line.
    fn word(&mut self, word: &str, ctx: &InlineStyle, continuation: f32) {
        let continues = !self.pending_space
            && self.word_end.is_some_and(|end| {
                word.chars()
                    .next()
                    .is_some_and(|start| !breaks_between(end, start, ctx))
            });
        self.place_wrapped(word, ctx, !continues, continues, true, continuation);
        self.word_end = word.chars().next_back();
    }

    /// The width of the content after this item that continues a word ending
    /// in `end`, up to the next soft wrap opportunity: text without spaces
    /// and the inline box edges between, across inline box boundaries.
    fn continuation(&self, end: char, following: &Following<'_, 't>) -> f32 {
        let mut width = 0.0;
        let mut end = Some(end);
        let mut level = Some(following);
        let mut atom = self.atom_next;
        while let Some(current) = level {
            match self.continuation_in(current.rest, current.ctx, &mut end, &mut width, &mut atom) {
                Continues::Stopped => return width,
                Continues::Through => width += current.closing_edge,
            }
            level = current.outer;
        }
        width
    }

    fn continuation_in(
        &self,
        items: &[Inline],
        ctx: &InlineStyle,
        end: &mut Option<char>,
        width: &mut f32,
        atom: &mut usize,
    ) -> Continues {
        for item in items {
            match item {
                Inline::Text(text, origin) => {
                    if !ctx.ws.collapses_spaces() || ctx.font_zero {
                        return Continues::Stopped;
                    }
                    let original = text.as_str();
                    let text = self.transformed_text(text, *origin, ctx).text;
                    let lead = text.split(is_collapsible_space).next().unwrap_or("");
                    if lead.is_empty() {
                        if text.is_empty() {
                            continue;
                        }
                        return Continues::Stopped;
                    }
                    let Some(before) = end.take() else {
                        return Continues::Stopped;
                    };
                    let mut chars = lead.chars();
                    let first = chars.next().unwrap();
                    if breaks_between(before, first, ctx) {
                        return Continues::Stopped;
                    }
                    // Up to the first opportunity inside the run itself.
                    let mut cut = lead.len();
                    let mut previous = first;
                    for (index, c) in lead.char_indices().skip(1) {
                        if breaks_between(previous, c, ctx) {
                            cut = index;
                            break;
                        }
                        previous = c;
                    }
                    *width += self
                        .shaping
                        .prefix_advance(original, cut)
                        .unwrap_or_else(|| {
                            crate::text::shape(&lead[..cut], &ctx.text_style()).advance
                        });
                    if cut < text.len() {
                        return Continues::Stopped;
                    }
                    *end = lead.chars().next_back();
                }
                Inline::Box { node, style, kids } => {
                    let inner = if *node == NO_NODE {
                        ctx.with_pseudo(self.dom, style.pseudo)
                    } else {
                        self.form_context(*node, ctx)
                    };
                    // The box's start edge, then its end edge (in logical
                    // order, as `walk` lays them).
                    let (start_side, end_side) = if style.rtl {
                        (RIGHT, LEFT)
                    } else {
                        (LEFT, RIGHT)
                    };
                    *width += self.edge_px(style, start_side);
                    if let Continues::Stopped = self.continuation_in(kids, &inner, end, width, atom)
                    {
                        return Continues::Stopped;
                    }
                    *width += self.edge_px(style, end_side);
                }
                Inline::Float(_) | Inline::OutOfFlow(_) => {}
                Inline::AtomBox(b) if let Some((first, last)) = ruby_edges(b) => {
                    if end.is_none_or(|c| breaks_between(c, first, ctx)) {
                        return Continues::Stopped;
                    }
                    let Some(size) = self.atom_boxes.get(*atom) else {
                        return Continues::Stopped;
                    };
                    *width += size.width;
                    if size.continues {
                        return Continues::Stopped;
                    }
                    *end = Some(last);
                    *atom += 1;
                    if *width > self.cap {
                        return Continues::Stopped;
                    }
                }
                Inline::Atom(_) | Inline::AtomBox(_) | Inline::Br(_) | Inline::Opportunity => {
                    return Continues::Stopped;
                }
            }
        }
        Continues::Through
    }

    /// Preserved-mode text: wrap at CSS/Unicode opportunities when permitted,
    /// overflowing when wrapping is disabled (`pre`/`nowrap`).
    fn preserved(&mut self, t: &str, ctx: &InlineStyle) {
        if self.pending_wbr && !ctx.ws.breaks_spaces() {
            self.place_wrapped(t, ctx, true, false, true, 0.);
            return;
        }
        if !ctx.ws.wraps() {
            self.place(t, ctx, false, true);
            return;
        }
        if ctx.ws.breaks_spaces() {
            // CSS Text 4 #white-space-collapse: every preserved separator
            // supplies a break AFTER itself and keeps its advance at line end.
            // U+00A0 is explicitly excluded from "other space separators".
            let separator = |c: char| {
                matches!(
                    c,
                    ' ' | '\u{1680}' | '\u{2000}'
                        ..='\u{200a}' | '\u{202f}' | '\u{205f}' | '\u{3000}'
                )
            };
            for part in t.split_inclusive(separator) {
                self.place_wrapped(part, ctx, self.preserved_break, false, true, 0.0);
                self.preserved_break = part.chars().next_back().is_some_and(separator);
            }
            return;
        }
        // With no active float exclusions, all following lines span `cap`.
        // Keep small runs on the bounded shape cache, but break long paragraphs
        // from one shape instead of shaping/breaking every remaining tail.
        // Floats retain per-line band queries and the general composition path.
        let available = self.line_right - self.pen - self.pending_gap_px;
        // A break inset that starts on a later line makes the following
        // lines' widths unequal; such runs take the per-line path.
        let following = (self.cap - self.break_inset).max(0.0);
        if t.len() >= 256
            && self.context_for(t).is_none()
            && self.fc.as_ref().is_none_or(|fc| fc.is_empty())
            && available > 0.0
            && following > 0.0
            && (self.break_inset == 0.0 || self.lines.len() >= self.break_inset_from)
            && !self.pending_space
        {
            let style = ctx.text_style();
            // Under a line budget, break only as much of a long paragraph
            // as the budget can lay; those are the lines the whole
            // paragraph breaks into. One line holding it all takes the
            // ordinary path below.
            let budgeted = self.line_budget.map(|budget| {
                crate::text::wrapped_lines_limited(
                    t,
                    &style,
                    available,
                    following,
                    ctx.text_break_style(self.measuring),
                    budget.saturating_sub(self.lines.len()).max(1),
                )
            });
            if let Some(lines) = budgeted.filter(|lines| {
                lines.len() > 1 || lines.first().is_some_and(|line| line.text.len() < t.len())
            }) {
                for (index, shaped) in lines.into_iter().enumerate() {
                    if index > 0 {
                        self.soft_break();
                    }
                    let text = shaped.text.clone();
                    self.place_shaped(&text, shaped, ctx, false, false);
                }
                return;
            }
            // Preserve the bounded cache fast path for paragraphs which fit
            // on one line (including very wide intrinsic-size probes).
            let full = crate::text::shape(t, &style);
            if super::css_px_fits(
                self.pen + self.pending_gap_px + full.advance,
                self.line_right,
            ) {
                self.place_shaped(t, full, ctx, false, false);
                return;
            }
            let lines = crate::text::wrapped_lines(
                t,
                &style,
                available,
                following,
                ctx.text_break_style(self.measuring),
            );
            for (index, shaped) in lines.into_iter().enumerate() {
                if index > 0 {
                    self.soft_break();
                }
                let text = shaped.text.clone();
                self.place_shaped(&text, shaped, ctx, false, false);
            }
            return;
        }
        self.place_wrapped(t, ctx, false, false, true, 0.0);
    }

    /// Break a styled run at Unicode cluster boundaries. This is deliberately
    /// an inline-composition loop rather than a second text layout engine:
    /// Parley chooses every break and measures every produced piece.
    /// `glued`: no soft wrap opportunity precedes `rest` (it continues the
    /// previous word), so the line may break only inside or after it.
    fn place_wrapped(
        &mut self,
        mut rest: &str,
        ctx: &InlineStyle,
        may_wrap: bool,
        glued: bool,
        mut spaced: bool,
        continuation: f32,
    ) {
        // Validate the source/context mapping once. Each chosen break then
        // advances that slice together with the source cursor, rather than
        // comparing the whole shrinking source tail on every line.
        let mut context = self.context_for(rest);
        let explicit = std::mem::take(&mut self.pending_wbr);
        let may_wrap = may_wrap || explicit;
        while !rest.is_empty() {
            // A control's scrollport can expose only the budgeted lines.
            // Preserve the whole paragraph's shaping context, but do not
            // retain or break its unseen tail after that budget is laid.
            if self.line_budget_spent() {
                return;
            }
            let gap = self.pending_gap_px;
            let space = if spaced && self.pending_space && self.pen > self.line_start {
                self.pending_space_advance(ctx)
            } else {
                0.0
            };
            let avail = (self.line_right - self.pen - gap - space).max(0.0);
            // Compare end positions, not the remaining width: the pen sums
            // per-word advances in another order than the intrinsic probe
            // that sized this line, so their rounding differs on the scale
            // of the line, not of the word (letter-spaced text otherwise
            // wrapped its last word inside its own max-content box).
            let (line_end, line_right) = (self.pen + gap + space, self.line_right);
            let fits = move |width: f32| super::css_px_fits(line_end + width, line_right);
            // Fitting needs only an advance. Materializing this entire
            // shrinking tail on every line would copy and reshape a long
            // paragraph quadratically, despite its shared retained context.
            let full = Self::advance_in(rest, ctx, context.as_ref());
            // Parley line breaking is substantially more expensive than
            // retaining an already-shaped run. If the complete run fits,
            // there cannot be a chosen soft wrap inside it; only ask Parley
            // for the first legal break when the line actually overflows.
            // CSS Text's break opportunities and emergency-wrap rules remain
            // authoritative in `first_line_end` for that overflow case.
            let break_style = ctx.text_break_style(self.measuring);
            // CSS Text 3 #line-breaking: the kept space before this word lies
            // in wrapping content, so a nowrap word may still move to the
            // next line there (`web <nobr>[input]</nobr>`).
            if !break_style.wrap
                && (explicit || (spaced && self.pending_space && self.pending_space_wraps))
                && self.pen > self.line_start
                && !fits(full + continuation)
            {
                self.soft_break();
                spaced = false;
                continue;
            }
            let emergency_wrap = matches!(
                break_style.overflow_wrap,
                crate::text::TextOverflowWrap::Anywhere | crate::text::TextOverflowWrap::BreakWord
            );
            if break_style.wrap
                && emergency_wrap
                && may_wrap
                && !fits(full)
                && self.pen > self.line_start
            {
                // CSS Text 3 §5/§5.4: overflow wrapping adds an
                // arbitrary opportunity only when there is no otherwise-
                // acceptable break point in the line. Test this word with
                // overflow wrapping disabled first: a UAX #14 opportunity
                // inside it (for example after punctuation) may still fill
                // the current line, but absent one the preceding collapsible
                // space wins and the intact word moves to a fresh line.
                let normal_cut = Self::first_line_in(
                    rest,
                    ctx,
                    avail,
                    crate::text::TextBreakStyle {
                        overflow_wrap: crate::text::TextOverflowWrap::Normal,
                        ..break_style
                    },
                    context.as_ref(),
                );
                // A legal punctuation break may itself be beyond the line's
                // remaining width ("significantly—Median"). It must not let
                // emergency wrapping split the word before that opportunity;
                // the preceding space still supplies an acceptable break.
                if normal_cut == 0
                    || normal_cut == rest.len()
                    || !fits(Self::advance_in(
                        &rest[..normal_cut],
                        ctx,
                        context
                            .as_ref()
                            .map(|context| context.subrange(0..normal_cut))
                            .as_ref(),
                    ))
                {
                    self.soft_break();
                    spaced = false;
                    continue;
                }
            }
            // Under normal/keep-all breaking an ASCII identifier contains no
            // internal soft-wrap opportunity. This covers common class/tag
            // labels without asking Parley to rediscover that fact under the
            // 0px min-content probe; punctuation and every complex script
            // still go through Parley's Unicode line breaker.
            let plainly_unbreakable = !break_style.wrap
                || (matches!(
                    break_style.word_break,
                    crate::text::TextWordBreak::Normal | crate::text::TextWordBreak::KeepAll
                ) && matches!(
                    break_style.overflow_wrap,
                    crate::text::TextOverflowWrap::Normal
                ) && rest
                    .chars()
                    .all(|character| character.is_ascii_alphanumeric() || character == '_'));
            // CSS Text 3 #line-breaking and UAX #14 LB13/LB14. When
            // the final segment is glued to the start of a later box, a
            // legal break inside this run can still precede that segment
            // (e.g. a fullwidth opening bracket just before a ruby base).
            let cut = if fits(full)
                && continuation > 0.
                && !fits(full + continuation)
                && !plainly_unbreakable
            {
                crate::text::line_opportunities(rest, break_style.word_break)
                    .take_while(|&i| i < rest.len())
                    .last()
                    .unwrap_or(rest.len())
            } else if fits(full) || plainly_unbreakable {
                rest.len()
            } else {
                Self::first_line_in(rest, ctx, avail, break_style, context.as_ref())
            };
            if break_style.wrap
                && !emergency_wrap
                && (cut == 0 || (cut == rest.len() && !fits(full)))
                && self.move_line_below_floats()
            {
                spaced = false;
                continue;
            }
            // The run's last segment and the content continuing it share one
            // line: when only the segment fits, wrap before it.
            if continuation > 0.0
                && cut == rest.len()
                && may_wrap
                && break_style.wrap
                && self.pen > self.line_start
                && fits(full)
                && !fits(full + continuation)
            {
                self.soft_break();
                spaced = false;
                continue;
            }
            if cut > 0 && cut < rest.len() {
                let (head, tail) = rest.split_at(cut);
                // Parley returns the first legal in-word break even when that
                // first segment cannot fit the REMAINDER of an occupied line
                // (for example `Ubuntu-` after a nearly full prefix). CSS
                // Text 3 §5 also supplies the preceding collapsed space as a
                // soft-wrap opportunity. Take that earlier opportunity first;
                // on the fresh line the whole word may fit, or Parley can
                // choose its internal opportunity against the full line box.
                let head_width = Self::advance_in(
                    head,
                    ctx,
                    context
                        .as_ref()
                        .map(|context| context.subrange(0..cut))
                        .as_ref(),
                );
                if may_wrap
                    && ctx.ws.wraps()
                    && self.pen > self.line_start
                    && head_width > avail + 0.01
                {
                    self.soft_break();
                    spaced = false;
                    continue;
                }
                self.place(head, ctx, false, spaced);
                self.soft_break();
                context = context.map(|context| context.subrange(cut..rest.len()));
                rest = tail;
                spaced = false;
                continue;
            }
            // CSS Text 3 #line-breaking: a word with no opportunity before
            // it overflows with the content it continues ("oll" + an
            // element starting ".neocities") rather than wrapping alone.
            if ctx.ws.wraps()
                && !fits(full)
                && self.pen > self.line_start
                && (may_wrap
                    || (cut == 0 && !glued)
                    || ((emergency_wrap
                        || break_style.word_break == crate::text::TextWordBreak::BreakAll)
                        && context
                            .as_ref()
                            .is_none_or(|context| context.is_grapheme_boundary())))
            {
                self.soft_break();
                // Collapsible leading whitespace is discarded at the break;
                // inline box edges remain pending in CSS pixels.
                spaced = false;
                continue;
            }
            self.place(rest, ctx, false, spaced);
            break;
        }
    }

    fn space_advance(ctx: &InlineStyle) -> f32 {
        crate::text::shape(" ", &ctx.text_style()).advance.max(0.0)
    }

    fn pending_space_advance(&self, ctx: &InlineStyle) -> f32 {
        self.pending_space_width
            .filter(|_| self.pending_space)
            .unwrap_or_else(|| Self::space_advance(ctx))
    }

    fn tab_advance(&self, ctx: &InlineStyle) -> f32 {
        match ctx.tab {
            TabSize::Spaces(n) => Self::space_advance(ctx) * n.max(0.0),
            TabSize::Length(px) => px.max(0.0),
        }
    }

    /// Place one unbreakable segment. `may_wrap` = a soft break before it is
    /// allowed; `spaced` = an owed collapsible space applies before it (false
    /// between CJK segments of one word).
    fn place(&mut self, seg: &str, ctx: &InlineStyle, may_wrap: bool, spaced: bool) {
        let shaped = self.shape_current(seg, ctx);
        self.place_shaped(seg, shaped, ctx, may_wrap, spaced);
    }

    fn place_shaped(
        &mut self,
        seg: &str,
        shaped: crate::text::ShapedText,
        ctx: &InlineStyle,
        may_wrap: bool,
        spaced: bool,
    ) {
        let context = self.context_for(seg);
        let shaped = context
            .as_ref()
            .map_or(shaped, |context| context.shape(&ctx.text_style()));
        let w = shaped.advance;
        if seg.is_empty() {
            self.skip_source(seg);
            return;
        }
        let space = spaced && self.pending_space && self.pen > self.line_start;
        let space_width = if space {
            self.pending_space_advance(ctx)
        } else {
            0.0
        };
        let gap = self.take_gap();
        if may_wrap
            && ctx.ws.wraps()
            && !super::css_px_fits(self.pen + space_width + gap + w, self.line_right)
            && self.pen > self.line_start
            // `break-all` breaks mid-line inside the word instead of first
            // wrapping whole (CSS Text §5.2 — every character boundary is a
            // soft-wrap opportunity, so the greedy fill uses this line).
            && ctx.brk != super::style::WordBrk::BreakAll
        {
            self.soft_break();
            // The owed collapsible space dies at the wrap (CSS Text §4.1.3);
            // an owed inline-box edge travels with the content it precedes.
            self.pending_gap_px = gap;
            self.place(seg, ctx, false, false);
            return;
        }
        let source = self.take_source(seg);
        // Merge adjacent same-styled words into one retained shaped run so
        // shaping can cross ordinary whitespace and selection/hit testing
        // keeps useful run granularity. Justified lines keep spaces
        // as explicit gaps because their advances are expanded per line.
        if !self.measuring
            && self.align != Align2::Justify
            && self.align_last != Align2::Justify
            && gap == 0.0
            && self.pending_opens.is_empty()
            && let Some(last) = self.cur.last_mut()
            && match (&last.shaping, &context) {
                (None, None) => true,
                (Some(previous), Some(next)) => previous.joins(next),
                _ => false,
            }
            && last.item.kind == ctx.kind
            && last.item.emph == ctx.emph
            && last.item.node == ctx.node
            && last.item.pseudo == ctx.pseudo
            && last.item.link == ctx.link
            && last.item.invisible == ctx.invisible
            && last.stretch == ctx.ws.collapses_spaces()
            && last.item.image.is_none()
            && (last.x + last.box_width - self.pen).abs() < 0.01
            && self
                .bidi
                .as_ref()
                .is_none_or(|bidi| bidi.continues(last.bidi_pos, last.item.text.len(), space))
        {
            if space {
                last.item.text.push(' ');
            }
            for mut span in source {
                let at = last.item.text.len() as u32;
                span.start += at;
                span.end += at;
                last.sources.push(span);
            }
            last.item.text.push_str(seg);
            if let Some(bidi) = self.bidi.as_mut() {
                bidi.push_text(seg);
            }
            // The advance of ordinary words separated by a collapsed U+0020
            // is additive. Keep the greedy line geometry now, then perform
            // one complete bidi/fallback shape in `flush_line`. Reshaping the
            // growing prefix here performed 1+2+…+N glyph work for N words.
            last.box_width += space_width + w;
            last.paint_width = last.box_width;
            last.shaped = None;
            if let (Some(previous), Some(next)) = (last.shaping.as_mut(), context.as_ref()) {
                previous.range.end = next.range.end;
            }
            last.text_style = Some(ctx.text_style());
            self.pen = last.x + last.box_width;
            self.pending_space = false;
            return;
        }
        let x = self.pen + space_width + gap;
        let height = shaped.line_height;
        let ascent = shaped.baseline;
        let bidi_pos = self
            .bidi
            .as_mut()
            .map_or(u32::MAX, |bidi| bidi.push_text(seg));
        self.cur.push(Piece {
            x,
            y: 0.0,
            box_width: w,
            box_height: height,
            vertical_edges: [0.0; 2],
            paint_x: 0.0,
            paint_y: 0.0,
            paint_width: w,
            paint_height: height,
            ascent,
            descent: height - ascent,
            vertical_align: ctx.vertical_align,
            item: InlineItem {
                text: seg.to_string(),
                terminal_text: None,
                kind: ctx.kind,
                graphical_image: None,
                image: None,
                emph: ctx.emph,
                style_node: ctx.node,
                pseudo: ctx.pseudo,
                node: ctx.node,
                link: ctx.link.clone(),
                crop: false,
                pixelated: false,
                invisible: ctx.invisible,
            },
            shaped: Some(shaped),
            text_style: Some(ctx.text_style()),
            shaping: context,
            stretch: ctx.ws.collapses_spaces(),
            space_before: space,
            atom_box: false,
            paint_control_box: false,
            replaced_box: None,
            control_text: None,
            control_track: None,
            picker: None,
            boxes: None,
            shift: [0.0; 2],
            bidi_level: 0,
            bidi_pos,
            sources: source,
            line_start: Default::default(),
        });
        self.attach_boxes(gap);
        self.pen = x + w;
        self.pending_space = false;
    }

    /// An atomic inline box (image or form control). Its own text style
    /// sizes the content; the surrounding inline context controls wrapping.
    fn atom(&mut self, a: &Atom, ctx: &InlineStyle, can_wrap: bool) {
        match &a.kind {
            AtomKind::GeneratedImage { url } => {
                // CSS 2 #content: unavailable generated images are omitted.
                // Resource discovery is independent of this zero-size state,
                // and decoded natural dimensions trigger ordinary relayout.
                let Some((mut width, mut height)) = crate::responsive_image::density_corrected_size(
                    super::memo::image_size(self.dom, self.images, url),
                    1.0,
                ) else {
                    return;
                };
                // CSS Images 3 #sizing / CSS 2 #inline-replaced-width:
                // generated images are anonymous replaced elements with auto
                // dimensions. A ratio-only SVG has no natural pixel width;
                // the decoder's fallback raster is not an intrinsic size.
                // Match ordinary replaced images' containing-block constraint
                // when this is a definite layout, preserving intrinsic probes.
                if !self.measuring
                    && let Some(ratio) = crate::img::svg_url_ratio_only(url)
                        .or_else(|| crate::img::svg_ratio_only_get(url))
                        .filter(|ratio| ratio.is_finite() && *ratio > 0.)
                {
                    width = self.cb_w_px.max(0.);
                    height = width / ratio;
                }
                self.place_atom(
                    AtomGeometry {
                        box_width: width,
                        box_height: height,
                        paint_x: 0.0,
                        paint_y: 0.0,
                        paint_width: width,
                        paint_height: height,
                    },
                    InlineItem {
                        text: String::new(),
                        terminal_text: None,
                        kind: ItemKind::Image,
                        graphical_image: Some(url.clone()),
                        image: Some(url.clone()),
                        emph: ctx.emph,
                        style_node: ctx.node,
                        pseudo: ctx.pseudo,
                        node: NO_NODE,
                        link: ctx.link.clone(),
                        crop: false,
                        pixelated: false,
                        invisible: ctx.invisible,
                    },
                    None,
                    false,
                    false,
                    ctx.vertical_align,
                    self.pending_space_advance(ctx),
                    can_wrap,
                );
            }
            AtomKind::Img {
                url,
                density,
                dimension_source,
                alt,
                control,
            } => self.image(
                a.node,
                *dimension_source,
                url.as_deref(),
                *density,
                alt,
                *control,
                ctx,
                can_wrap,
            ),
            AtomKind::Gauge => self.gauge(a.node, ctx, can_wrap),
            AtomKind::Media { video } => self.media(a.node, *video, ctx, can_wrap),
            AtomKind::Control { form, field } => {
                let Some(f) = self.forms.get(*form).and_then(|f| f.fields.get(*field)) else {
                    return;
                };
                let labels = control_labels(
                    self.dom,
                    a.node,
                    f,
                    if self.measuring_min {
                        ControlWidthBasis::MinContribution
                    } else if self.measuring {
                        ControlWidthBasis::Intrinsic
                    } else {
                        ControlWidthBasis::ContainingBlock(self.cb_w_px)
                    },
                    // The intrinsic probe's narrow available width asks the
                    // line breaker to take soft breaks, not to shrink atomic
                    // controls. In particular nowrap min-content must retain
                    // the complete sequence of control margin boxes.
                    if self.measuring {
                        f32::INFINITY
                    } else {
                        self.cap
                    },
                    ctx,
                    self.vp,
                );
                let range = control_track(self.dom, a.node, f);
                let shaped = control_shaped(&labels.visual, ctx);
                let label = ControlLabel::new(self.dom, a.node, f, ctx);
                let lines = (f.kind == crate::doc::FieldKind::Textarea)
                    .then(|| {
                        self.textarea_lines(
                            a.node,
                            &labels.visual,
                            &label.style,
                            labels.geometry.paint_width,
                            labels.geometry.paint_height,
                            Some(self.cb_w_px),
                            label.align,
                            label.pseudo.is_some(),
                        )
                    })
                    .flatten();
                let painted = label.shaped(&labels.visual, &shaped);
                self.place_atom(
                    reserve_select_indicator(labels.geometry, labels.indicator_side),
                    InlineItem {
                        text: labels.visual,
                        terminal_text: Some(label.terminal(f, labels.terminal)),
                        kind: ItemKind::Form,
                        graphical_image: None,
                        image: None,
                        emph: Emphasis::default(),
                        style_node: a.node,
                        pseudo: label.pseudo,
                        node: a.node,
                        link: Some(Link::Form {
                            form: *form,
                            field: *field,
                        }),
                        crop: false,
                        pixelated: false,
                        invisible: ctx.invisible,
                    },
                    range.is_none().then_some(shaped),
                    false,
                    true,
                    ctx.vertical_align,
                    self.pending_space_advance(ctx),
                    can_wrap,
                );
                // `place_atom` always ends by pushing this control's piece.
                if let Some(piece) = self.cur.last_mut() {
                    piece.control_text = lines;
                    piece.control_track = range;
                    piece.picker = picker_mark(f, labels.indicator_side);
                    if piece.control_track.is_none()
                        && let Some(painted) = painted
                    {
                        piece.shaped = Some(painted);
                    }
                }
            }
        }
    }

    fn gauge(&mut self, node: NodeId, ctx: &InlineStyle, can_wrap: bool) {
        let Some(points) = self.dom.gauge(node) else {
            return;
        };
        let inline = self.position_inline_atoms;
        let (width, height) = self.replaced_cb.unwrap_or((self.cb_w_px, self.cb_h_px));
        let mut geometry = gauge_geometry(
            self.dom,
            node,
            self.vp,
            (!self.measuring).then_some(width),
            height,
            self.measuring_min,
        );
        if !inline {
            // The outer block already consumed the border and padding,
            // including any constraints imposed by grid/flex layout.
            self.strut = crate::text::ShapedText::default();
            geometry.paint_width = self.cap.max(0.);
            if let Some(height) = self.cb_h_px {
                geometry.paint_height = height.max(0.);
            }
            geometry.paint_x = 0.;
            geometry.paint_y = 0.;
            geometry.box_width = geometry.paint_width;
            geometry.box_height = geometry.paint_height;
        }
        let paint =
            self.dom.native_gauge(node) && geometry.paint_width > 0. && geometry.paint_height > 0.;
        let track = paint.then(|| {
            std::sync::Arc::new(ControlTrack::new(
                self.dom,
                node,
                points.fraction(),
                Some(points.indication()),
            ))
        });
        self.place_atom(
            geometry,
            InlineItem {
                text: String::new(),
                terminal_text: None,
                kind: ItemKind::Form,
                graphical_image: None,
                image: None,
                emph: Emphasis::default(),
                style_node: node,
                pseudo: None,
                node,
                link: ctx.link.clone(),
                crop: false,
                pixelated: false,
                invisible: ctx.invisible,
            },
            None,
            false,
            inline,
            ctx.vertical_align,
            self.pending_space_advance(ctx),
            can_wrap,
        );
        if let Some(piece) = self.cur.last_mut() {
            piece.control_track = track;
        }
    }

    /// HTML Rendering #the-textarea-element-2: a textarea is an inline-block
    /// depicting a multiline text control, and user agents apply its
    /// `white-space` (UA `pre-wrap`, or `pre` for `wrap=off`). Its value or
    /// placeholder therefore lays out as ordinary text at the content width:
    /// preserved newlines force breaks and long lines take soft wraps (CSS
    /// Text 3 §4/§5). Laying it as its own inline formatting context shares
    /// the IFC's white-space processing, tab stops, breaking, `text-align`
    /// and `text-indent` with every other block of text. Intrinsic probes
    /// skip this: the control's preferred size comes from `cols`/`rows`.
    ///
    /// `width` and `height` are the control's content box; `padding_basis`
    /// resolves percentage padding for the scrollport: the control's
    /// containing-block width, when known.
    ///
    /// The value is laid through the scrollport's bottom edge. Keep only
    /// lines near the scrollport for paint and hit testing. At the initial
    /// scroll position a value far longer than the control (a log, a pasted
    /// file) still costs only the prefix that can be shown.
    #[allow(clippy::too_many_arguments)] // The control's box and its label's style are independent.
    fn textarea_lines(
        &self,
        node: NodeId,
        text: &str,
        ctx: &InlineStyle,
        width: f32,
        height: f32,
        padding_basis: Option<f32>,
        align: super::style::Align2,
        placeholder: bool,
    ) -> Option<std::sync::Arc<ControlText>> {
        if self.measuring {
            return None;
        }
        let padding = BoxStyle::of(self.dom, node, self.vp)
            .padding
            .map(|length| length.resolve(padding_basis).unwrap_or(0.0).max(0.0));
        if text.is_empty() {
            return Some(std::sync::Arc::new(ControlText {
                lines: Vec::new(),
                scrollport: padding,
                scroll: crate::core::CssPoint::default(),
                extent: Some([0.0; 2]),
                rest: None,
            }));
        }
        // The scrollport's bottom edge below the content top, plus an em of
        // slack: glyphs of a line box shorter than its font (a negative
        // half-leading, CSS 2 §10.8.1) overflow it upwards into view.
        let visible = height.max(0.0) + padding[BOTTOM] + ctx.font_size.max(0.0);
        let [x, y] = super::overflow::textarea_overflow(self.dom, node);
        let mut scroll_top = if placeholder || !y.scrollable() {
            0.0
        } else {
            self.dom.scroll_metric(node, 0).unwrap_or(0.0) as f32
        }
        .max(0.0);
        let mut scroll_left = if placeholder || !x.scrollable() {
            0.0
        } else {
            self.dom.scroll_metric(node, 1).unwrap_or(0.0) as f32
        };
        let rtl = self
            .dom
            .computed_value_resolved(node, "direction")
            .as_deref()
            == Some("rtl");
        // The widest unwrapped line can be outside the visible vertical band.
        let budget = if scroll_left == 0.0 {
            textarea_line_budget(ctx, visible + scroll_top)
        } else {
            None
        };
        let value = text;
        let text = budget.map_or(text, |budget| textarea_visible_prefix(text, ctx, budget));
        let indent = self
            .dom
            .computed_value_resolved(node, "text-indent")
            .and_then(|value| {
                super::value::Len::parse(
                    &value,
                    crate::layout2::Units::used(self.dom, node),
                    self.vp,
                )
            })
            .and_then(|length| length.resolve(Some(width)))
            .unwrap_or(0.0);
        let content = [Inline::Text(
            text.to_string(),
            if placeholder {
                TextOrigin::NONE
            } else {
                TextOrigin::of(node)
            },
        )];
        let mut ifc = Ifc::new(
            self.dom,
            self.base,
            self.images,
            self.forms,
            self.vp,
            width.max(0.0),
            None,
            align,
            indent,
            None,
            &[],
        );
        let align_last = super::style::block_align_last(self.dom, node);
        if let Some(align_last) = align_last {
            ifc.set_align_last(align_last);
        }
        ifc.set_rtl(rtl);
        ifc.line_budget = budget;
        let mut root = ifc.form_context(ctx.node, ctx);
        root.vertical_align = VerticalAlign::Baseline;
        let quirks = ifc.quirky_strut_root(root.node);
        ifc.run_resolved(&content, &root, quirks);
        let (lines, _, _, _, _) = ifc.finish();
        // HTML #attr-textarea-placeholder: a placeholder is a hint shown in
        // place of the empty value, not content that can be scrolled to.
        // Otherwise these lines are the whole value unless the prefix cut
        // it or the budget stopped breaking.
        let complete = placeholder
            || (text.len() == value.len() && budget.is_none_or(|budget| lines.len() < budget));
        let (extent, rest) = if complete {
            let size = if placeholder {
                [0.0; 2]
            } else {
                textarea_extent(&lines, value, &root, width, rtl)
            };
            scroll_top = scroll_top.min((size[1] - height).max(0.0));
            let horizontal = (size[0] - width).max(0.0);
            scroll_left = if rtl {
                scroll_left.clamp(-horizontal, 0.0)
            } else {
                scroll_left.clamp(0.0, horizontal)
            };
            (Some(size), None)
        } else {
            let layout = ControlTextLayout {
                style: root,
                quirks,
                width: width.max(0.0),
                rtl,
                align,
                align_last,
                indent,
                vp: self.vp,
            };
            let mut cache = self.dom.layout_cache.borrow_mut();
            let previous = cache.textarea_extents.entry(node).or_default();
            let rest = previous
                .upgrade()
                .filter(|rest| rest.matches_layout(value, &layout))
                .unwrap_or_else(|| {
                    let rest = std::sync::Arc::new(ControlTextRest {
                        text: value.to_string(),
                        layout,
                        extent: Default::default(),
                    });
                    *previous = std::sync::Arc::downgrade(&rest);
                    rest
                });
            (None, Some(rest))
        };
        let mut runs = Vec::new();
        let mut top = 0.0;
        let visible_start = scroll_top - padding[TOP] - ctx.font_size.max(0.0);
        for line in lines {
            if top >= visible + scroll_top {
                break;
            }
            let next = top + line.height;
            if next <= visible_start {
                top = next;
                continue;
            }
            for piece in line.pieces {
                if let Some(shaped) = piece.shaped.filter(|s| !s.runs.is_empty()) {
                    runs.push(ControlLine {
                        x: piece.x + piece.paint_x - scroll_left,
                        y: top + piece.y + piece.paint_y - scroll_top,
                        shaped,
                        sources: piece.sources,
                    });
                }
            }
            top = next;
        }
        Some(std::sync::Arc::new(ControlText {
            lines: runs,
            scrollport: padding,
            scroll: crate::core::CssPoint::new(scroll_left, scroll_top),
            extent,
            rest,
        }))
    }

    /// Paint the CONTENT of an atom whose blockified/flex-item border box is
    /// already represented by its containing fragment. Re-running the normal
    /// inline-control path here would add the control's padding and border a
    /// second time, producing a smaller nested button surface. CSS Display 3
    /// blockification changes the outer display type; it does not nest a
    /// second replaced element inside the first one.
    pub fn block_atom_content(&mut self, a: &Atom, ctx: &InlineStyle, height_contained: bool) {
        self.position_inline_atoms = false;
        // The outer atomic box has already consumed vertical-align. Its
        // synthetic content line exports the control's internal baseline.
        let mut context = ctx.clone();
        context.vertical_align = VerticalAlign::Baseline;
        let ctx = &context;
        let AtomKind::Control { form, field } = &a.kind else {
            // CSS 2.2 #line-height / #propdef-vertical-align apply a strut
            // and vertical-align to inline-level boxes. This synthetic line
            // only carries the pixels of a block-level replaced element; it
            // must not create a baseline gap or move the image in its box.
            self.strut = crate::text::ShapedText::default();
            let mut block_context = ctx.clone();
            block_context.vertical_align = VerticalAlign::Baseline;
            self.atom(a, &block_context, false);
            return;
        };
        let Some(f) = self
            .forms
            .get(*form)
            .and_then(|form| form.fields.get(*field))
        else {
            return;
        };
        let labels = control_labels(
            self.dom,
            a.node,
            f,
            ControlWidthBasis::ContainingBlock(self.cb_w_px),
            self.cap,
            ctx,
            self.vp,
        );
        let shaped = control_shaped(&labels.visual, ctx);
        let label = ControlLabel::new(self.dom, a.node, f, ctx);
        // CSS Display #blockify changes the outer display, not the text
        // viewport of the control. Its content box is the editing line's
        // available width even when the current label is empty or short.
        // Using the old glyph advance here clips each newly typed character
        // and makes the desktop scroll a short value unnecessarily.
        let width = self.cap.max(0.0);
        // HTML Rendering #the-textarea-element-2: a textarea's content is
        // multiline text starting at the content-box top, and its automatic
        // height is the textarea effective height (`rows` lines), whatever
        // its outer display type.
        let textarea = f.kind == crate::doc::FieldKind::Textarea;
        let range = control_track(self.dom, a.node, f);
        if textarea || range.is_some() || height_contained {
            // The widget owns its height. Its synthetic content line
            // must not add a strut descent below that box.
            self.strut = crate::text::ShapedText::default();
        }
        let height = if textarea {
            self.cb_h_px
                .unwrap_or(shaped.line_height * textarea_rows(self.dom, a.node) as f32)
                .max(0.0)
        } else if range.is_some() {
            self.cb_h_px
                .unwrap_or(labels.geometry.paint_height)
                .max(0.0)
        } else {
            self.cb_h_px
                .unwrap_or(shaped.line_height)
                .max(shaped.line_height)
        };
        let lines = textarea
            // The outer fragment resolved this box's percentage padding;
            // the content-width IFC no longer knows that basis.
            .then(|| {
                self.textarea_lines(
                    a.node,
                    &labels.visual,
                    &label.style,
                    width,
                    height,
                    None,
                    label.align,
                    label.pseudo.is_some(),
                )
            })
            .flatten();
        let painted = label.shaped(&labels.visual, &shaped);
        self.place_atom(
            reserve_select_indicator(
                AtomGeometry {
                    box_width: width,
                    box_height: height,
                    paint_x: 0.0,
                    paint_y: if textarea || range.is_some() {
                        0.0
                    } else {
                        ((height - shaped.line_height) / 2.0).max(0.0)
                    },
                    paint_width: width,
                    paint_height: if textarea || range.is_some() {
                        height
                    } else {
                        shaped.line_height
                    },
                },
                labels.indicator_side,
            ),
            InlineItem {
                text: labels.visual,
                terminal_text: Some(label.terminal(f, labels.terminal)),
                kind: ItemKind::Form,
                graphical_image: None,
                image: None,
                emph: Emphasis::default(),
                style_node: a.node,
                pseudo: label.pseudo,
                node: a.node,
                link: Some(Link::Form {
                    form: *form,
                    field: *field,
                }),
                crop: false,
                pixelated: false,
                invisible: ctx.invisible,
            },
            range.is_none().then_some(shaped),
            false,
            false,
            ctx.vertical_align,
            self.pending_space_advance(ctx),
            false,
        );
        if let Some(piece) = self.cur.last_mut() {
            piece.control_text = lines;
            piece.control_track = range;
            piece.picker = picker_mark(f, labels.indicator_side);
            if piece.control_track.is_none()
                && let Some(painted) = painted
            {
                piece.shaped = Some(painted);
            }
        }
    }

    /// An `<img>`: a decoded or dimension-declared image reserves its used
    /// box per the standard replaced sizing (§10.3.2/§10.6.2/§10.4 +
    /// `aspect-ratio` + `object-fit` — `replaced::size`); otherwise its alt
    /// text flows as an Image-kind run (HTML's inline representation of an
    /// unavailable image), and the decode pipeline's re-layout turns it into
    /// pixels.
    #[allow(clippy::too_many_arguments)] // Outer wrapping is independent of the image's own text style.
    fn image(
        &mut self,
        node: NodeId,
        dimension_source: NodeId,
        url: Option<&str>,
        density: f64,
        alt: &str,
        control: Option<(usize, usize)>,
        ctx: &InlineStyle,
        can_wrap: bool,
    ) {
        // A player often paints its `<video poster>` again as an absolutely
        // positioned sibling `<img>` so custom controls can cover the native
        // element. That later image wins CSS painting order; where media is
        // represented as a link to the external player, carry the media
        // target onto the pixels the user actually sees, or the real media
        // representation underneath becomes an unreachable link (X-style
        // players). Association is by the standardized poster URL and nearest
        // containing band, never by a class or host name. Inline players are
        // not links: their context menu offers the external player.
        let link = control
            .map(|(form, field)| Link::Form { form, field })
            .or_else(|| {
                url.filter(|_| !self.dom.inline_media())
                    .and_then(|u| poster_media_target(self.dom, self.base, node, u))
                    .map(Link::Media)
            })
            .or_else(|| ctx.link.clone());
        let natural = crate::responsive_image::density_corrected_size(
            url.and_then(|url| super::memo::image_size(self.dom, self.images, url)),
            density,
        );
        // css-sizing-3 §5.2.1: a probe's containing block width is the
        // unknown size being measured. A cyclic percentage width behaves as
        // auto for the max-content contribution and resolves against zero
        // for the min-content one (`img { width: 105% }` in a fit-content box).
        let (cb_w, cb_h) = match self.replaced_cb {
            _ if self.measuring => (self.measuring_min.then_some(0.0), self.cb_h_px),
            Some((width, height)) => (Some(width), height),
            None => (Some(self.cb_w_px), self.cb_h_px),
        };
        let size = |natural| {
            super::replaced::size(
                self.dom,
                node,
                super::replaced::ImageInput {
                    density,
                    dimension_source,
                    natural,
                    url,
                },
                cb_w,
                cb_h,
                self.vp,
            )
        };
        // HTML Rendering #images-3: an unavailable image without alt text is
        // still a replaced element. Rule two (loading, or no alt attribute)
        // gives it no content; rule four gives one that represents nothing
        // zero natural dimensions. Either way it has a box: an empty line
        // box holding it takes the strut's height, as in Gecko and Blink,
        // and the lazy-load intersection observer (#lazy-loading-attributes)
        // can find a pending `loading=lazy` image to start its fetch.
        let sized =
            size(natural).or_else(|| alt.is_empty().then(|| size(Some((0.0, 0.0)))).flatten());
        if let Some(r) = sized {
            let pixelated = matches!(
                self.dom
                    .computed_value_resolved(node, "image-rendering")
                    .as_deref(),
                Some(
                    "pixelated" | "crisp-edges" | "-moz-crisp-edges" | "-webkit-optimize-contrast"
                )
            );
            self.place_atom(
                AtomGeometry {
                    box_width: r.box_w,
                    box_height: r.box_h,
                    paint_x: r.off_x,
                    paint_y: r.off_y,
                    paint_width: r.paint_w,
                    paint_height: r.paint_h,
                },
                InlineItem {
                    text: String::new(),
                    terminal_text: None,
                    kind: ItemKind::Image,
                    // Graphical paint owns an image request as soon as the
                    // replaced box has a valid source. Decoded availability is
                    // kept separate so the terminal adapter still paints its
                    // pending box blank.
                    graphical_image: url.map(str::to_string),
                    image: natural
                        .is_some()
                        .then_some(url)
                        .flatten()
                        .map(str::to_string),
                    emph: Emphasis::default(),
                    style_node: node,
                    pseudo: None,
                    node,
                    link,
                    crop: r.crop,
                    pixelated,
                    invisible: ctx.invisible,
                },
                None,
                false,
                false,
                ctx.vertical_align,
                self.pending_space_advance(ctx),
                can_wrap,
            );
            return;
        }
        if alt.is_empty() {
            return;
        }
        let mut alt_ctx = ctx.clone();
        alt_ctx.kind = ItemKind::Image;
        alt_ctx.node = node;
        self.text(alt, &alt_ctx);
    }

    /// A `<video>`/`<audio>` media representation. A terminal can't play
    /// media, so the representation IS the "play in mpv" affordance
    /// (`Link::Media`): a decoded poster thumbnail when one exists (the
    /// drawn preview IS the link — her call 2026-07-04, no extra text line
    /// under it), else a labeled text link. Durable decisions ported from
    /// the old engine: a sourceless (MSE/blob) streaming video targets the
    /// PAGE yt-dlp resolves — the enclosing card link, else this page.
    /// Every rendered video remains an activation target: HTML §4.8.8
    /// explicitly permits a user agent that cannot render video to represent
    /// the element as a link to an external playback utility. og:image is
    /// borrowed as a poster ONLY when the representation plays this page
    /// (og:image describes THIS page's media and nothing else). The old engine's
    /// faded-poster borrow (`hidden_preview_in_cb`) is deletion-list
    /// machinery and deliberately NOT ported — the fragment stack reads it
    /// once positioned layout lands (P4).
    fn media(&mut self, node: NodeId, video: bool, ctx: &InlineStyle, can_wrap: bool) {
        let own_suppressed = self.dom.paint_suppressed(node) || self.dom.visibility_hidden(node);
        // A paint-suppressed OUT-OF-FLOW media element contributes nothing:
        // an abspos box takes no normal-flow space (§9.3.1 — such boxes are
        // laid in-flow only until P4) and a suppressed one paints no content,
        // so its net contribution is zero (Steam's lingering `opacity:0`
        // abspos microtrailer must not grow its capsule).
        let invisible = ctx.invisible || own_suppressed;
        if invisible
            && matches!(
                self.dom
                    .computed_value_resolved(node, "position")
                    .as_deref(),
                Some("absolute" | "fixed")
            )
        {
            return;
        }
        let (play, src_node, streaming) = match media_source(self.dom, self.base, node) {
            Some((u, n)) => (Url::parse(&u).ok(), n, false),
            None if video => (media_target(self.dom, self.base, node), None, true),
            None => return, // sourceless audio: nothing to represent
        };
        let Some(play) = play else { return };
        self.dom.remember_media_target(node, &play);
        let plays_this_page = streaming && play == *self.base;
        let link = Some(Link::Media(play));
        let poster = video
            .then(|| {
                self.dom
                    .video_poster(node)
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                    .and_then(|p| match crate::http::resolve(self.base, p) {
                        Link::Http(u) => Some(u.to_string()),
                        _ => None,
                    })
                    .or_else(|| {
                        plays_this_page
                            .then(|| crate::layout2::page_preview_image(self.dom, self.base))
                            .flatten()
                    })
            })
            .flatten();
        if let Some(poster) = poster
            && let Some((iw, ih)) = crate::responsive_image::density_corrected_size(
                super::memo::image_size(self.dom, self.images, &poster),
                1.0,
            )
        {
            // The poster draws at its DECODED box capped to the line — never
            // the video's CSS box, which often carries a `height:0`/padding
            // aspect hack a poster must not inherit.
            let w = iw.min(self.cap).max(1.0);
            let h = (ih * w / iw).max(1.0);
            self.place_atom(
                AtomGeometry {
                    box_width: w,
                    box_height: h,
                    paint_x: 0.0,
                    paint_y: 0.0,
                    paint_width: w,
                    paint_height: h,
                },
                InlineItem {
                    text: String::new(),
                    terminal_text: None,
                    kind: ItemKind::Image,
                    graphical_image: None,
                    image: Some(poster),
                    emph: Emphasis::default(),
                    style_node: node,
                    pseudo: None,
                    node,
                    link: link.clone(),
                    crop: false,
                    pixelated: false,
                    invisible,
                },
                None,
                false,
                false,
                ctx.vertical_align,
                self.pending_space_advance(ctx),
                can_wrap,
            );
            return; // the drawn preview IS the mpv affordance
        }
        let label = if streaming {
            String::from("▶ Watch in mpv")
        } else {
            media_label(self.dom, video, src_node)
        };
        let mut mctx = ctx.clone();
        mctx.kind = ItemKind::Link;
        mctx.link = link;
        mctx.node = node;
        mctx.invisible = invisible;
        self.text(&label, &mctx);
    }

    /// Place an atomic CSS-pixel box (unbreakable). The
    /// painted `item` may be smaller than its box (`object-fit: contain`
    /// letterboxing), offset from the box's top-left;
    /// the pen and the line height always advance by the BOX.
    #[allow(clippy::too_many_arguments)] // Keep each independent CSS box/paint input explicit.
    fn place_atom(
        &mut self,
        geometry: AtomGeometry,
        item: InlineItem,
        shaped: Option<crate::text::ShapedText>,
        atom_box: bool,
        paint_control_box: bool,
        vertical_align: VerticalAlign,
        space_advance: f32,
        can_wrap: bool,
    ) {
        let space = self.pending_space && self.pen > self.line_start;
        let space_width = if space { space_advance.max(0.0) } else { 0.0 };
        // A space kept from wrapping content still offers a soft wrap
        // before a nowrap atom.
        let explicit = std::mem::take(&mut self.pending_wbr);
        let can_wrap = explicit || can_wrap || (space && self.pending_space_wraps);
        let gap = self.take_gap();
        if can_wrap
            && !super::css_px_fits(
                self.pen + space_width + gap + geometry.box_width,
                self.line_right,
            )
            && self.move_line_below_floats()
        {
            self.pending_gap_px = gap;
            self.place_atom(
                geometry,
                item,
                shaped,
                atom_box,
                paint_control_box,
                vertical_align,
                space_advance,
                can_wrap,
            );
            return;
        }
        // CSS Text 3 #white-space-property / #atomic-compat-wrap: the
        // opportunities around atomic inlines are soft breaks. `nowrap`
        // and `pre` must overflow horizontally instead of making new lines.
        // Use the surrounding context, independently of the atom's own
        // white-space (e.g. normal text inside a nowrap carousel's slides).
        if can_wrap
            && !super::css_px_fits(
                self.pen + space_width + gap + geometry.box_width,
                self.line_right,
            )
            && self.pen > self.line_start
        {
            self.soft_break();
            self.pending_gap_px = gap;
            self.place_atom(
                geometry,
                item,
                shaped,
                atom_box,
                paint_control_box,
                vertical_align,
                space_advance,
                can_wrap,
            );
            return;
        }
        let x = self.pen + space_width + gap;
        // CSS 2 #line-height / #propdef-vertical-align: an inline replaced
        // element contributes its margin box, including negative margins.
        // Auto margins resolve to zero and percentages use the CB width
        // (#margin-properties / #inline-replaced-height). Pre-laid atomic
        // placeholders already contain their margins; block-level atoms
        // receive these edges from their enclosing flow fragment.
        let (vertical_edges, replaced_box) =
            if self.position_inline_atoms && !atom_box && item.node != NO_NODE {
                let style = BoxStyle::of(self.dom, item.node, self.vp);
                let sides = |f: &dyn Fn(usize) -> f32| [f(TOP), f(RIGHT), f(BOTTOM), f(LEFT)];
                let border = sides(&|side| style.border[side]);
                let padding = sides(&|side| {
                    style.padding[side]
                        .resolve(Some(self.cb_w_px))
                        .unwrap_or(0.0)
                });
                if paint_control_box {
                    (
                        [self.margin_px(&style, TOP), self.margin_px(&style, BOTTOM)],
                        Some(ReplacedBox::Border {
                            border,
                            padding,
                            border_box: style.border_box,
                        }),
                    )
                } else {
                    (
                        [self.edge_px(&style, TOP), self.edge_px(&style, BOTTOM)],
                        (item.kind == ItemKind::Image && item.style_node == item.node).then_some(
                            ReplacedBox::Content {
                                border,
                                padding,
                                border_box: style.border_box,
                            },
                        ),
                    )
                }
            } else {
                ([0.0; 2], None)
            };
        let height = geometry.box_height + vertical_edges[0] + vertical_edges[1];
        // HTML #the-input-element-as-a-button / CSS 2 #line-height: text
        // controls export their internal text baseline, including when the
        // label is empty. A transform changes paint, not that baseline.
        let baseline = shaped
            .as_ref()
            .filter(|_| {
                item.kind == ItemKind::Form
                    && self.dom.tag_name(item.node) == Some("input")
                    && !matches!(
                        self.dom.input_type(item.node).as_str(),
                        "checkbox" | "radio" | "range" | "image" | "file" | "color"
                    )
            })
            .map(|text| vertical_edges[0] + geometry.paint_y + text.baseline);
        let bidi_pos = self.bidi.as_mut().map_or(u32::MAX, |bidi| bidi.push_atom());
        self.cur.push(Piece {
            x,
            y: 0.0,
            box_width: geometry.box_width,
            box_height: geometry.box_height,
            vertical_edges,
            paint_x: geometry.paint_x,
            paint_y: geometry.paint_y,
            paint_width: geometry.paint_width,
            paint_height: geometry.paint_height,
            ascent: baseline.unwrap_or(height),
            descent: baseline.map_or(0.0, |baseline| height - baseline),
            vertical_align,
            item,
            shaped,
            text_style: None,
            shaping: None,
            stretch: false,
            space_before: space,
            atom_box,
            paint_control_box,
            replaced_box,
            control_text: None,
            control_track: None,
            picker: None,
            boxes: None,
            shift: [0.0; 2],
            bidi_level: 0,
            bidi_pos,
            sources: Vec::new(),
            line_start: Default::default(),
        });
        self.attach_boxes(gap);
        self.pen = x + geometry.box_width;
        self.pending_space = false;
    }

    /// Place an atomic inline box (`inline-block`/`inline-flex`/`inline-grid`):
    /// reserve its pre-laid margin box on the line as an unbreakable
    /// paint-nothing placeholder (`item.node` = the box id). The box's real
    /// content is a fragment the block flow splices at this piece's resolved
    /// position (`finish` returns the placement). The IFC only needs the size.
    fn place_atom_box(&mut self, b: &BoxNode, ctx: &InlineStyle, following: &Following<'_, 't>) {
        while let Some(sz) = self.atom_boxes.get(self.atom_next).copied() {
            self.atom_next += 1;
            self.place_box_part(b, ctx, following, sz);
            if !sz.continues {
                break;
            }
            self.soft_break();
        }
    }

    fn place_box_part(
        &mut self,
        b: &BoxNode,
        ctx: &InlineStyle,
        following: &Following<'_, 't>,
        sz: AtomBoxSize,
    ) {
        let node = b.node;
        // CSS 2 #propdef-vertical-align: the atomic inline's own alignment
        // positions its margin box on the surrounding line. Keep its outer
        // wrapping and inter-box spaces in the parent's text context.
        let own = InlineStyle::for_box(self.dom, node, &b.style, ctx, self.base);
        let edges = ruby_edges(b);
        let can_wrap = ctx.ws.wraps()
            && (self.pending_space
                || self.pending_wbr
                || edges.is_none_or(|(first, _)| {
                    self.word_end
                        .is_none_or(|prev| breaks_between(prev, first, ctx))
                }));
        if !sz.continues
            && let Some((_, last)) = edges
            && can_wrap
            && self.pen > self.line_start
        {
            let extra = self.continuation(last, following);
            let gap = if self.pending_space {
                self.pending_space_advance(ctx)
            } else {
                0.
            };
            if extra > 0.
                && !super::css_px_fits(
                    self.pen + self.pending_gap_px + gap + sz.width + extra,
                    self.line_right,
                )
            {
                self.soft_break();
            }
        }
        self.place_atom(
            AtomGeometry {
                box_width: sz.width,
                box_height: sz.height,
                paint_x: 0.0,
                paint_y: 0.0,
                paint_width: sz.width,
                paint_height: sz.height,
            },
            InlineItem {
                text: String::new(),
                terminal_text: None,
                kind: crate::layout2::ItemKind::Text,
                graphical_image: None,
                image: None,
                emph: Emphasis::default(),
                style_node: node,
                pseudo: None,
                node,
                link: None,
                crop: false,
                pixelated: false,
                invisible: false,
            },
            None,
            true,
            false,
            own.vertical_align,
            self.pending_space_advance(ctx),
            can_wrap,
        );
        self.word_end = edges.map(|(_, last)| last);
        if let Some(baseline) = sz.baseline
            && let Some(piece) = self.cur.last_mut()
        {
            piece.ascent = baseline;
            piece.descent = sz.height - baseline;
        }
    }

    /// Give the piece just placed (after folding `gap`) its enclosing
    /// tracked boxes and the start edges of the boxes it begins.
    fn attach_boxes(&mut self, gap: f32) {
        let Some(chain) = self.box_chain.clone() else {
            return;
        };
        let opens = self
            .pending_opens
            .drain(..)
            .map(|(key, offset, edge)| BoxBound {
                key,
                distance: gap - offset,
                edge,
            })
            .collect();
        if let Some(piece) = self.cur.last_mut() {
            piece.boxes = Some(Box::new(InlineBoxes {
                chain,
                opens,
                closes: Vec::new(),
            }));
        }
    }

    /// Close a tracked inline box: its end edge follows the last piece
    /// placed inside it, past any edges owed since. A box that received no
    /// piece since it opened is an empty inline box at the pen (CSS 2
    /// §10.8), past a collapsible space owed before it (`ctx` is the context
    /// holding that space).
    fn close_box(&mut self, entry: InlineBoxEntry, style: &BoxStyle, ctx: &InlineStyle) {
        let node = entry.key;
        let end = self.pending_gap_px + self.bp_px(style, if style.rtl { LEFT } else { RIGHT });
        if let Some(index) = self
            .pending_opens
            .iter()
            .position(|&(open, _, _)| open == node)
        {
            let (_, start, start_edge) = self.pending_opens.remove(index);
            let space = if self.pending_space && self.pen > self.line_start {
                self.pending_space_advance(ctx)
            } else {
                0.0
            };
            let origin = self.pen + space;
            let (start_edge, end_edge) = (start_edge, style.inline_edges[1]);
            self.cur_empty.push(EmptyInlineBox {
                entry,
                x0: origin + start,
                x1: origin + end,
                edges: if style.rtl {
                    [end_edge, start_edge]
                } else {
                    [start_edge, end_edge]
                },
            });
            if let Some(bidi) = self.bidi.as_mut() {
                bidi.insert_empty(node, self.box_chain.clone());
            }
            self.box_stack.pop();
            self.box_chain = (!self.box_stack.is_empty()).then(|| self.box_stack.as_slice().into());
            return;
        }
        let last = match self.cur.last_mut() {
            Some(piece) => Some(piece),
            None => self
                .lines
                .last_mut()
                .and_then(|line| line.pieces.last_mut()),
        };
        if let Some(boxes) = last
            .and_then(|piece| piece.boxes.as_mut())
            .filter(|boxes| boxes.chain.iter().any(|entry| entry.key == node))
        {
            boxes.closes.push(BoxBound {
                key: node,
                distance: end,
                edge: style.inline_edges[1],
            });
        }
        self.box_stack.pop();
        self.box_chain = (!self.box_stack.is_empty()).then(|| self.box_stack.as_slice().into());
    }

    /// Consume the owed inline-box edge width without quantization.
    fn take_gap(&mut self) -> f32 {
        // CSS 2 #margin-properties / #inline-formatting: horizontal margins
        // can be negative. They move the next box's origin and reduce the
        // occupied line width, including during intrinsic measurement.
        std::mem::take(&mut self.pending_gap_px)
    }

    fn soft_break(&mut self) {
        self.flush_line(false);
    }

    /// HTML Rendering #br-wbr-content and CSS 2 #flow-control. Record
    /// the empty inline before ending the bidi paragraph, without inserting
    /// a glyph, a selectable space, or a replacement character.
    fn html_break(&mut self, id: NodeId, ctx: &InlineStyle) {
        if !self.measuring {
            let style = InlineStyle::derive(self.dom, id, ctx, self.base);
            let strut = crate::text::shape(" ", &style.text_style());
            let entry = InlineBoxEntry {
                key: (id, None),
                decorated: false,
                opacity_group: None,
                vertical_edges: [0.; 2],
                ascent: strut.ascent,
                descent: strut.descent,
                baseline: strut.baseline,
                line_height: strut.line_height,
                vertical_align: style.vertical_align,
                offset: self.box_stack.last().map_or([0.; 2], |e| e.offset),
                rtl: self.rtl,
                edges: [0.; 4],
            };
            let x = self.pen + self.pending_gap_px;
            self.cur_empty.push(EmptyInlineBox {
                entry,
                x0: x,
                x1: x,
                edges: [true; 2],
            });
            if let Some(bidi) = &mut self.bidi {
                self.box_stack.push(entry);
                bidi.insert_empty(entry.key, Some(self.box_stack.as_slice().into()));
                self.box_stack.pop();
            }
        }
        self.forced_break();
        // Keep the clearance even if this is the final break, where
        // nothing would consume a deferred gap on the following line.
        if let Some(fc) = self.fc.as_ref().filter(|fc| !fc.is_empty()) {
            let y = fc.clear_y(super::float::clear_of(self.dom, id));
            let extra = y - self.content_top_y - self.laid_h;
            if extra > 0.
                && let Some(line) = self.lines.last_mut()
            {
                line.height += extra;
                line.descent += extra;
                self.laid_h += extra;
                self.begin_line();
            }
        }
    }

    /// A forced break always terminates the current line — an empty one
    /// still yields a line box (`<br><br>` shows a blank row).
    pub fn forced_break(&mut self) {
        self.pending_wbr = false;
        self.pen += self.take_gap();
        // A box opened before the break begins on this (contentless) line;
        // its later pieces are continuation fragments.
        self.pending_opens.clear();
        self.flush_line(true);
        // CSS Writing Modes 4 #bidi-algo: a forced break is a bidi type B
        // paragraph break (HTML's `br` too, #bidi-rendering).
        self.end_bidi_paragraph();
    }

    /// CSS Text 3 #text-align-last-property, for a block whose
    /// `text-align-last` is not `auto`.
    pub fn set_align_last(&mut self, align_last: Align2) {
        self.align_last = align_last;
    }

    /// The block's inline base direction is right-to-left (CSS Writing
    /// Modes 4 #direction).
    pub fn set_rtl(&mut self, rtl: bool) {
        self.rtl = rtl;
    }

    /// An outside list marker's line, for the first line box to hold.
    pub fn set_first_line_ascent(&mut self, ascent: Option<f32>) {
        self.first_line_ascent = ascent;
    }

    /// The alignment of the line being flushed.
    fn line_align(&self, forced: bool) -> Align2 {
        if forced || self.finishing {
            self.align_last
        } else {
            self.align
        }
    }

    /// CSS 2.2 §10.3.7: a static position is that of the hypothetical box
    /// on its line, so it moves with the line's center/right alignment —
    /// including a line with no in-flow content.
    /// CSS Text 3 #text-align-property: the line's shift for `free` space
    /// (negative when the contents overflow). Contents too long for the
    /// line are start-aligned, overflowing its end edge: the right edge
    /// starts a right-to-left line.
    fn alignment_offset(&self, free: f32, align: Align2) -> f32 {
        if free < 0.0 {
            return if self.rtl { free } else { 0.0 };
        }
        match align {
            Align2::Center => free / 2.0,
            Align2::Right => free,
            Align2::Left | Align2::Justify => 0.0,
        }
    }

    fn align_oof_marks(&mut self, width: f32, align: Align2) {
        let line = self.lines.len();
        let off = self.alignment_offset(self.line_end - self.line_left - width, align);
        for mark in self
            .oofs
            .iter_mut()
            .filter(|m| m.line == line && !m.aligned)
        {
            mark.x_px += off;
            mark.aligned = true;
        }
    }

    fn flush_line(&mut self, forced: bool) {
        let mut pieces = std::mem::take(&mut self.cur);
        let align = self.line_align(forced);
        let empty_edges = self.cur_empty.iter().any(|empty| {
            let edge = empty.entry.edges;
            (empty.edges[0] && (edge[0] != 0. || edge[1] != 0.))
                || (empty.edges[1] && (edge[2] != 0. || edge[3] != 0.))
        });
        // CSS Inline 3 #invisible-line-boxes: an empty inline with any
        // nonzero inline-axis margin, border or padding prevents a phantom
        // line, even when those edges cancel or a margin is negative.
        if pieces.is_empty() && !forced && !empty_edges {
            self.align_oof_marks(0.0, align);
            // CSS 2 §9.4.2: a line holding only empty inline boxes is a
            // zero-height line box for positioning the boxes inside it and
            // does not exist otherwise. Keep them, aligned like the static
            // positions above, beside the line boxes.
            if !self.cur_empty.is_empty() {
                let free = (self.line_end - self.line_left).max(0.0);
                let off = match align {
                    Align2::Center => free / 2.0,
                    Align2::Right => free,
                    Align2::Left | Align2::Justify => 0.0,
                };
                let line = self.lines.len();
                for mut empty in std::mem::take(&mut self.cur_empty) {
                    empty.x0 += off;
                    empty.x1 += off;
                    self.unlined_empty.push((line, empty));
                }
            }
            self.pen = self.line_start;
            self.pending_space = false;
            return;
        }
        // Adjacent same-style words were measured individually for greedy
        // wrapping and accumulated into one logical piece. Shape that final
        // piece once here so bidi ordering, fallback runs, and cluster mapping
        // describe the complete painted text. A tiny shaping delta moves only
        // the following pieces and remains in CSS-pixel geometry.
        let mut shift = 0.0;
        for piece in &mut pieces {
            piece.x += shift;
            let Some(style) = piece.text_style.as_ref() else {
                continue;
            };
            if piece.shaped.is_some() || piece.item.text.is_empty() {
                continue;
            }
            let old_width = piece.box_width;
            let shaped = piece.shaping.as_ref().map_or_else(
                || crate::text::shape(&piece.item.text, style),
                |context| context.shape(style),
            );
            piece.box_width = shaped.advance;
            piece.paint_width = shaped.advance;
            piece.box_height = shaped.line_height;
            piece.paint_height = shaped.line_height;
            piece.ascent = shaped.baseline;
            piece.descent = shaped.line_height - shaped.baseline;
            piece.shaped = Some(shaped);
            shift += piece.box_width - old_width;
        }
        self.pen += shift;
        let (ascent, mut height) = self.line_extent(&pieces);
        if let Some(cells) = self.cells
            && pieces.iter().any(|p| p.text_style.is_some() && !p.atom_box)
        {
            // A terminal line of text is a whole number of rows: one, or more
            // only for atomic boxes reaching well into another row. A line of
            // atomic boxes alone (a block-level image's line) keeps their CSS
            // heights; the adapter quantizes its edges.
            height = (height / cells.height).round() * cells.height;
        }
        let descent = height - ascent;
        let baseline = ascent;
        for p in &mut pieces {
            p.y = match self.piece_align(p) {
                VerticalAlign::Baseline => baseline - p.ascent,
                VerticalAlign::Shift(rise) => baseline - p.ascent - rise,
                VerticalAlign::Top => 0.0,
                VerticalAlign::Bottom => (height - p.layout_height()).max(0.0),
                // CSS 2.2 #valdef-vertical-align-middle: x-height is above
                // the alphabetic baseline; CSS-pixel y grows downwards.
                VerticalAlign::Middle(half_x) => baseline - half_x - p.layout_height() / 2.0,
                // CSS 2.2 §10.8.1: the box top (bottom) at the parent's
                // content-area top (bottom).
                VerticalAlign::TextTop(ascent) => baseline - ascent,
                VerticalAlign::TextBottom(descent) => baseline + descent - p.layout_height(),
            } + p.vertical_edges[0];
        }
        // The pen is the line's used extent. A contain-fitted replaced box
        // occupies its full object box even when its paint rectangle is less.
        let width = (self.pen - self.line_left).max(0.0);
        let contains_atomic_inline = pieces.iter().any(|piece| piece.atom_box);
        let mut line = LineOut {
            atom_boxes: Vec::new(),
            alignment_offset: 0.0,
            justification: 0.0,
            pieces,
            contains_atomic_inline,
            height,
            baseline,
            ascent,
            descent,
            forced,
            width,
            left: self.line_left,
            right: self.line_end,
            gap_before: std::mem::take(&mut self.line_gap),
            empty_boxes: std::mem::take(&mut self.cur_empty),
        };
        // Center/right shift now, within this line's (float-shortened) band;
        // justification waits for `finish`, where "last line" is known.
        self.align_oof_marks(self.pen - self.line_left, align);
        let free = self.line_end - self.pen;
        if free > 0.0 || (self.rtl && free < 0.0) {
            let off = self.alignment_offset(free, align);
            if off != 0.0 {
                line.alignment_offset = off;
                for p in &mut line.pieces {
                    p.x += off;
                }
                for empty in &mut line.empty_boxes {
                    empty.x0 += off;
                    empty.x1 += off;
                }
            }
        }
        // Bidi reorders coordinates, never the logical sequence. Keep
        // anonymous columns in that same order all the way to finish().
        if line.contains_atomic_inline {
            line.pieces.retain(|p| {
                if p.atom_box {
                    line.atom_boxes.push(p.clone());
                }
                !p.atom_box
            });
        }
        self.lines.push(line);
        // Advance past this line box, then open the next against the band at
        // the new vertical position (a taller float may still shorten it).
        self.laid_h += height;
        self.on_first_line = false;
        self.begin_line();
    }

    /// Finish the IFC: flush the trailing line, then justify (every line
    /// except forced-break lines and the last — CSS Text §7.1). Returns the
    /// line boxes, the entered-element line marks, the out-of-flow
    /// static-position marks, the resolved float placements (margin-box
    /// top-left px, in the content frame), and the atomic-inline-box
    /// placements (the block flow splices each box's content fragment there).
    #[allow(clippy::type_complexity)]
    pub fn finish(
        mut self,
    ) -> (
        Vec<LineOut>,
        Vec<EntryMark>,
        Vec<OofMark<'t>>,
        Vec<FloatPlace>,
        Vec<AtomBoxPlace>,
    ) {
        // CSS 2 #inline-formatting / CSS Sizing 3 #intrinsic-contribution:
        // closing inline edges are real space, not collapsible whitespace.
        // Include the trailing margin/border/padding even without a following
        // text run to consume it (e.g. an image in an anonymous table cell).
        self.pen += self.take_gap();
        self.finishing = true;
        self.flush_line(false);
        self.end_bidi_paragraph();
        if self.align == Align2::Justify || self.align_last == Align2::Justify {
            let n = self.lines.len();
            for (i, line) in self.lines.iter_mut().enumerate() {
                let align = if i + 1 == n || line.forced {
                    self.align_last
                } else {
                    self.align
                };
                if align != Align2::Justify {
                    continue;
                }
                let cap = (line.right - line.left).max(0.0);
                if line.width < cap {
                    let extra = cap - line.width;
                    justify(line, extra);
                }
            }
        }
        if self.position_inline_atoms && !self.measuring {
            for line in &mut self.lines {
                for piece in &mut line.pieces {
                    let node = piece.item.node;
                    if node == NO_NODE
                        || (piece.item.graphical_image.is_none() && !piece.paint_control_box)
                        || super::style::Pos::of(self.dom, node) != super::style::Pos::Relative
                    {
                        continue;
                    }
                    // CSS 2.2 §9.4.3: move the used box AFTER line breaking,
                    // baseline alignment and justification. Neither the line's
                    // dimensions nor following pieces move with this box.
                    let style = BoxStyle::of(self.dom, node, self.vp);
                    let (dx, dy) = style.paint_offset(
                        self.cb_w_px,
                        self.cb_h_px,
                        piece.box_width,
                        piece.box_height,
                    );
                    piece.x += dx;
                    piece.y += dy;
                    piece.shift = [dx, dy];
                }
            }
        }
        if self.relative_offsets {
            self.offset_relative_boxes();
        }
        // Read final positions exactly once after bidi, justification
        // and relative offsets. Looking up by node would be quadratic
        // and would merge anonymous boxes that share NO_NODE.
        if self.atom_next != 0 {
            self.atom_places.reserve(self.atom_next);
            for (line, laid) in self.lines.iter().enumerate() {
                self.atom_places
                    .extend(laid.atom_boxes.iter().map(|p| AtomBoxPlace {
                        line,
                        x: p.x,
                        y: p.y,
                        inline_cb: None,
                    }));
            }
        }
        if !self.positioned.is_empty() {
            self.resolve_inline_containing_blocks();
        }
        if !self.unlined_empty.is_empty() {
            let mut origins = rustc_hash::FxHashMap::default();
            for (line, empty) in self.unlined_empty {
                let (node, pseudo) = empty.entry.key;
                if pseudo.is_none() {
                    origins
                        .entry((node, line))
                        .or_insert(empty.x0 + empty.entry.offset[0]);
                }
            }
            for mark in &mut self.marks {
                mark.empty_x = origins.get(&(mark.node, mark.line)).copied();
            }
        }
        (
            self.lines,
            self.marks,
            self.oofs,
            self.placements,
            self.atom_places,
        )
    }
}

impl Ifc<'_, '_, '_> {
    /// CSS 2 §9.4.3 / CSS Positioned Layout 3 #relpos-insets: once lines are
    /// broken, aligned and justified, move every piece of a relatively
    /// positioned inline box and of its descendants (atomic inline boxes
    /// included) by the box's offset. The line boxes, and everything laid
    /// after the box, keep the positions they had without it.
    fn offset_relative_boxes(&mut self) {
        for line in &mut self.lines {
            for piece in line.pieces.iter_mut().chain(line.atom_boxes.iter_mut()) {
                let Some(offset) = piece
                    .boxes
                    .as_ref()
                    .and_then(|boxes| boxes.chain.last())
                    .map(|entry| entry.offset)
                    .filter(|offset| *offset != [0.0; 2])
                else {
                    continue;
                };
                piece.x += offset[0];
                piece.y += offset[1];
                piece.shift[0] += offset[0];
                piece.shift[1] += offset[1];
            }
        }
    }

    /// CSS 2 §10.1 item 4 / CSS Positioned Layout 3 #absolute-cb: when the
    /// nearest positioned ancestor of an absolutely positioned box is an
    /// inline box, its containing block runs from the start-most edges of
    /// that box's first fragment to the end-most edges of its last fragment.
    /// CSS 2 takes those edges from the fragments' padding boxes, as Gecko
    /// and Blink do (the css-position-3 draft says content edges). A box split
    /// across lines can yield a negative extent, which clamps to zero, as in
    /// both engines. An empty box on a line without other content sits on a
    /// zero-height line box (CSS 2 §9.4.2) and forms an empty rectangle there.
    ///
    /// Out-of-flow marks receive the rectangle relative to their static
    /// position, which the block flow translates along with the line boxes;
    /// atomic inline boxes receive it in this formatting context's frame for
    /// the absolutely positioned boxes inside them.
    fn resolve_inline_containing_blocks(&mut self) {
        let innermost_positioned = |positioned: &[PositionedInline], piece: &Piece| {
            piece.boxes.as_ref().and_then(|boxes| {
                boxes.chain.iter().rev().find_map(|entry| {
                    positioned
                        .iter()
                        .position(|candidate| candidate.key == entry.key)
                })
            })
        };
        let atom_cbs: Vec<_> = self
            .lines
            .iter()
            .flat_map(|line| &line.atom_boxes)
            .map(|piece| innermost_positioned(&self.positioned, piece))
            .collect();
        let mut wanted: Vec<usize> = self
            .oofs
            .iter()
            .filter_map(|mark| mark.cb)
            .chain(atom_cbs.iter().flatten().copied())
            .collect();
        if wanted.is_empty() {
            return;
        }
        wanted.sort_unstable();
        wanted.dedup();
        // Line-box tops in the formatting context's frame, then the bottom
        // of the last line box (where marks after it sit).
        let mut tops = Vec::with_capacity(self.lines.len() + 1);
        let mut y = 0.0;
        for line in &self.lines {
            y += line.gap_before;
            tops.push(y);
            y += line.height;
        }
        tops.push(y);
        let positioned = &self.positioned;
        let slot = |key: InlineBoxKey| {
            wanted
                .iter()
                .position(|&index| positioned[index].key == key)
        };
        // Per wanted box: the first fragment's start padding edges (x, top)
        // and the last fragment's end padding edges (x, bottom). The start
        // is the right side of a right-to-left box (CSS Writing Modes 4
        // #bidi-box-model), and bidi reordering can leave several fragments
        // on a line, of which the start-most and end-most count.
        let mut first: Vec<Option<[f32; 2]>> = vec![None; wanted.len()];
        let mut last: Vec<Option<[f32; 2]>> = vec![None; wanted.len()];
        let mut rtl = vec![false; wanted.len()];
        for (line, &top) in self.lines.iter().zip(&tops) {
            let fragments = line_box_fragments(
                line.pieces.iter().chain(&line.atom_boxes),
                &line.empty_boxes,
                |entry| slot(entry.key).is_some(),
            );
            let mut on_line: Vec<Option<[f32; 4]>> = vec![None; wanted.len()];
            for fragment in fragments {
                let Some(at) = slot(fragment.entry.key) else {
                    continue;
                };
                let edges = &positioned[wanted[at]];
                let (content_top, content_bottom) =
                    fragment.entry.content_area(top, line.height, line.baseline);
                // A fragment has its left (right) border only where the box
                // begins or ends on that side.
                let border = |present: bool, side: usize| {
                    if present { edges.border[side] } else { 0.0 }
                };
                let left = fragment.x0 + border(fragment.left_edge, LEFT);
                let right = fragment.x1 - border(fragment.right_edge, RIGHT);
                rtl[at] = fragment.entry.rtl;
                let (start, end) = if rtl[at] {
                    (right, left)
                } else {
                    (left, right)
                };
                let top = content_top - edges.padding[TOP];
                let bottom = content_bottom + edges.padding[BOTTOM];
                let extent = on_line[at].get_or_insert([start, top, end, bottom]);
                if rtl[at] {
                    extent[0] = extent[0].max(start);
                    extent[2] = extent[2].min(end);
                } else {
                    extent[0] = extent[0].min(start);
                    extent[2] = extent[2].max(end);
                }
            }
            for (at, extent) in on_line.into_iter().enumerate() {
                let Some([start, top, end, bottom]) = extent else {
                    continue;
                };
                first[at].get_or_insert([start, top]);
                last[at] = Some([end, bottom]);
            }
        }
        for (line, empty) in &self.unlined_empty {
            let Some(at) = slot(empty.entry.key).filter(|&at| first[at].is_none()) else {
                continue;
            };
            let edges = &positioned[wanted[at]];
            let top = tops[(*line).min(tops.len() - 1)] + empty.entry.offset[1];
            let [dx, _] = empty.entry.offset;
            let left = empty.x0 + dx + edges.border[LEFT];
            let right = empty.x1 + dx - edges.border[RIGHT];
            rtl[at] = empty.entry.rtl;
            let (start, end) = if rtl[at] {
                (right, left)
            } else {
                (left, right)
            };
            first[at] = Some([start, top]);
            last[at] = Some([end, top]);
        }
        let rect = |index: usize| {
            let at = wanted.binary_search(&index).ok()?;
            let ([start, y0], [end, y1]) = (first[at]?, last[at]?);
            let (x0, x1) = if rtl[at] { (end, start) } else { (start, end) };
            Some([x0, y0, (x1 - x0).max(0.0), (y1 - y0).max(0.0)])
        };
        for mark in &mut self.oofs {
            let Some([x, y, width, height]) = mark.cb.and_then(rect) else {
                continue;
            };
            let top = tops[mark.line.min(tops.len() - 1)] + mark.dy;
            mark.inline_cb = Some([x - mark.x_px, y - top, width, height]);
        }
        for (place, cb) in self.atom_places.iter_mut().zip(atom_cbs) {
            place.inline_cb = cb.and_then(rect);
        }
    }
}

/// The URL handed to mpv when a media element is activated. Native HTML
/// sources and associated structured-media URLs win; a sourceless video is an
/// MSE/blob player whose stable, externally resolvable target is its nearest
/// enclosing page link or the current page. Sourceless audio has no honest
/// target.
pub(crate) fn media_target(dom: &Dom, base: &Url, node: NodeId) -> Option<Url> {
    if let Some((source, _)) = media_source(dom, base, node) {
        return Url::parse(&source).ok();
    }
    if dom.tag_name(node) != Some("video") {
        return None;
    }
    let page = dom.media_document_url(node, base);
    let base = dom.resource_base_url(node, base);
    let document = dom.owner_document(node);
    let mut ancestor = dom.parent_composed(node);
    while let Some(id) = ancestor {
        if dom.owner_document(id) != document {
            break;
        }
        if dom.tag_name(id) == Some("a")
            && let Some(href) = dom.attr(id, "href")
        {
            return match crate::http::resolve(&base, &crate::dom::display_text(href)) {
                Link::Http(url) => Some(url),
                Link::JsClick { href, .. } if !href.trim().is_empty() => {
                    match crate::http::resolve(&base, &href) {
                        Link::Http(url) => Some(url),
                        _ => Some(page),
                    }
                }
                _ => Some(page),
            };
        }
        ancestor = dom.parent_composed(id);
    }
    Some(page)
}

/// If `image` repeats a nearby `<video poster>`, return that video's playable
/// target. HTML §4.8.8 defines the poster as a representative frame; custom
/// players commonly duplicate it into a sibling image for their overlay UI.
pub(super) fn poster_media_target(
    dom: &Dom,
    base: &Url,
    image: NodeId,
    image_url: &str,
) -> Option<Url> {
    // The ordinary document may contain hundreds of images. Only a positioned
    // image can be the custom overlay that paints over the native poster; this
    // O(1) gate keeps the structural media scan off every normal `<img>` path.
    if !matches!(
        dom.computed_value_resolved(image, "position").as_deref(),
        Some("absolute" | "fixed")
    ) {
        return None;
    }
    let image_url = match crate::http::resolve(base, image_url) {
        Link::Http(u) => u,
        _ => return None,
    };
    let videos: Vec<_> = dom
        .flat_descendants(dom.document())
        .into_iter()
        .filter(|&id| dom.tag_name(id) == Some("video"))
        .filter(|&id| {
            dom.video_poster(id)
                .map(str::trim)
                .and_then(|p| match crate::http::resolve(base, p) {
                    Link::Http(u) => Some(u),
                    _ => None,
                })
                .is_some_and(|u| u == image_url)
        })
        .filter_map(|id| {
            media_source(dom, base, id)
                .and_then(|(target, _)| Url::parse(&target).ok())
                .map(|target| (id, target))
        })
        .collect();
    let mut ancestor = dom.parent_composed(image);
    while let Some(root) = ancestor {
        let mut nearby = videos
            .iter()
            .filter(|(id, _)| composed_contains(dom, root, *id));
        let first = nearby.next();
        if let Some((_, target)) = first
            && nearby.next().is_none()
        {
            return Some(target.clone());
        }
        ancestor = dom.parent_composed(root);
    }
    None
}

fn composed_contains(dom: &Dom, ancestor: NodeId, node: NodeId) -> bool {
    let mut current = Some(node);
    while let Some(id) = current {
        if id == ancestor {
            return true;
        }
        current = dom.parent_composed(id);
    }
    false
}

/// CSS Overflow 3 #text-overflow (`ellipsis`, local CSSWG snapshot
/// 81c27f686901): when the line's inline content overflows its end line box
/// edge `end`, hide the characters and atomic inline-level boxes at the end
/// edge as needed to fit an ellipsis, and place the ellipsis immediately
/// after the remaining content. The first character or atomic inline on
/// the line is clipped rather than ellipsed. #ellipsing-details: ellipsing
/// only affects rendering, so the laid pieces are retained in `line.laid`
/// for CSSOM geometry and scrollable overflow; the ellipsis is styled and
/// baseline-aligned per the block (`root`), and pointer events on it reach
/// the elided element. Returns the atomic inline boxes to hide.
///
/// Recomputing from `line.laid` keeps the operation idempotent when a
/// retained line is laid again.
pub(super) fn text_overflow_ellipsis(
    line: &mut super::flow::LineFrag,
    root: &InlineStyle,
    rtl: bool,
) -> Vec<NodeId> {
    const EPSILON: f32 = 0.01;
    if let Some(laid) = line.laid.take() {
        line.pieces = laid.pieces;
        line.atom_boxes = laid.atom_boxes;
    }
    if rtl {
        return text_overflow_ellipsis_rtl(line, root);
    }
    let end = line.band[1];
    let content_end = line
        .pieces
        .iter()
        .chain(&line.atom_boxes)
        .map(|piece| piece.x + piece.box_width)
        .fold(f32::NEG_INFINITY, f32::max);
    if content_end <= end + EPSILON {
        return Vec::new();
    }
    let shaped = crate::text::shape("…", &root.text_style());
    // `text-overflow: ellipsis` names U+2026 HORIZONTAL ELLIPSIS; a font
    // without it falls back like any other character.
    let limit = end - shaped.advance;
    line.laid = Some(Box::new(super::flow::LaidLine {
        pieces: line.pieces.clone(),
        atom_boxes: line.atom_boxes.clone(),
    }));
    let mut units: Vec<Piece> = std::mem::take(&mut line.pieces);
    units.append(&mut line.atom_boxes);
    // Visual order: ellipsing occurs after relative positioning, which
    // `x` already includes (#ellipsing-details).
    units.sort_by(|a, b| a.x.total_cmp(&b.x));
    let mut kept: Vec<Piece> = Vec::with_capacity(units.len());
    let mut hidden_atoms = Vec::new();
    // The element whose content the ellipsis represents.
    let mut elided: Option<(NodeId, Option<Link>)> = None;
    let mut cutting = false;
    for mut piece in units {
        if cutting {
            if piece.atom_box {
                hidden_atoms.push(piece.item.node);
            }
            elided.get_or_insert_with(|| (piece.item.node, piece.item.link.clone()));
            continue;
        }
        if piece.x + piece.box_width <= limit + EPSILON {
            kept.push(piece);
            continue;
        }
        cutting = true;
        let first = kept.is_empty();
        let text = !piece.atom_box
            && piece.replaced_box.is_none()
            && piece.control_text.is_none()
            && piece.item.image.is_none()
            && piece.text_style.is_some();
        if text && let Some(shaped) = piece.shaped.as_ref() {
            let local = limit - piece.x - piece.paint_x;
            if let Some(cut) = shaped.visual_elision_cut(local, first) {
                let mut prefix = shaped.visual_prefix(cut);
                // Left-to-right text keeps a logical prefix; reshaping it
                // keeps ligatures and kerning exact up to the cut. Bidi text
                // retains its visual glyph positions instead.
                if !shaped.clusters.iter().any(|cluster| cluster.rtl)
                    && let Some(style) = piece.text_style.as_ref()
                {
                    prefix = crate::text::shape(&prefix.text, style);
                }
                piece.retain_text(prefix.text.clone());
                piece.box_width = prefix.advance;
                piece.paint_width = prefix.advance;
                piece.shaped = Some(prefix);
                elided = Some((piece.item.node, piece.item.link.clone()));
                kept.push(piece);
                continue;
            }
        } else if first {
            // An atomic inline (or replaced) first unit is clipped rather
            // than ellipsed; the ellipsis follows it.
            kept.push(piece);
            continue;
        }
        if piece.atom_box {
            hidden_atoms.push(piece.item.node);
        }
        elided = Some((piece.item.node, piece.item.link.clone()));
    }
    let after = kept
        .iter()
        .map(|piece| piece.x + piece.box_width)
        .fold(line.band[0], f32::max);
    let (node, link) = elided.unwrap_or((NO_NODE, None));
    let mut ellipsis = Piece::shaped(
        InlineItem {
            text: "…".into(),
            terminal_text: None,
            kind: ItemKind::Text,
            graphical_image: None,
            image: None,
            emph: root.emph,
            style_node: root.node,
            pseudo: root.pseudo,
            node,
            link,
            crop: false,
            pixelated: false,
            invisible: root.invisible,
        },
        shaped,
    );
    ellipsis.x = after;
    ellipsis.y = line.baseline - ellipsis.ascent;
    kept.push(ellipsis);
    for piece in kept {
        if piece.atom_box {
            line.atom_boxes.push(piece);
        } else {
            line.pieces.push(piece);
        }
    }
    hidden_atoms
}

/// [`text_overflow_ellipsis`] for a right-to-left block, whose end edge is
/// the line box's left edge: content overflows to the left (CSS Text 3
/// #text-align-property starts it at the right), and the ellipsis replaces
/// what is visually at the left.
fn text_overflow_ellipsis_rtl(line: &mut super::flow::LineFrag, root: &InlineStyle) -> Vec<NodeId> {
    const EPSILON: f32 = 0.01;
    let start = line.band[0];
    let content_start = line
        .pieces
        .iter()
        .chain(&line.atom_boxes)
        .map(|piece| piece.x)
        .fold(f32::INFINITY, f32::min);
    if content_start >= start - EPSILON {
        return Vec::new();
    }
    let shaped = crate::text::shape("…", &root.text_style());
    let limit = start + shaped.advance;
    line.laid = Some(Box::new(super::flow::LaidLine {
        pieces: line.pieces.clone(),
        atom_boxes: line.atom_boxes.clone(),
    }));
    let mut units: Vec<Piece> = std::mem::take(&mut line.pieces);
    units.append(&mut line.atom_boxes);
    // Visual order from the start (right) edge.
    units.sort_by(|a, b| (b.x + b.box_width).total_cmp(&(a.x + a.box_width)));
    let mut kept: Vec<Piece> = Vec::with_capacity(units.len());
    let mut hidden_atoms = Vec::new();
    let mut elided: Option<(NodeId, Option<Link>)> = None;
    let mut cutting = false;
    for mut piece in units {
        if cutting {
            if piece.atom_box {
                hidden_atoms.push(piece.item.node);
            }
            elided.get_or_insert_with(|| (piece.item.node, piece.item.link.clone()));
            continue;
        }
        if piece.x >= limit - EPSILON {
            kept.push(piece);
            continue;
        }
        cutting = true;
        let first = kept.is_empty();
        let text = !piece.atom_box
            && piece.replaced_box.is_none()
            && piece.control_text.is_none()
            && piece.item.image.is_none()
            && piece.text_style.is_some();
        if text && let Some(shaped) = piece.shaped.as_ref() {
            let local = limit - piece.x - piece.paint_x;
            if let Some(cut) = shaped.visual_elision_cut_start(local, first) {
                let suffix = shaped.visual_suffix(cut);
                piece.x += piece.paint_x + cut;
                piece.paint_x = 0.0;
                piece.retain_text(suffix.text.clone());
                piece.box_width = suffix.advance;
                piece.paint_width = suffix.advance;
                piece.shaped = Some(suffix);
                elided = Some((piece.item.node, piece.item.link.clone()));
                kept.push(piece);
                continue;
            }
        } else if first {
            kept.push(piece);
            continue;
        }
        if piece.atom_box {
            hidden_atoms.push(piece.item.node);
        }
        elided = Some((piece.item.node, piece.item.link.clone()));
    }
    let before = kept
        .iter()
        .map(|piece| piece.x)
        .fold(line.band[1], f32::min);
    let (node, link) = elided.unwrap_or((NO_NODE, None));
    let mut ellipsis = Piece::shaped(
        InlineItem {
            text: "…".into(),
            terminal_text: None,
            kind: ItemKind::Text,
            graphical_image: None,
            image: None,
            emph: root.emph,
            style_node: root.node,
            pseudo: root.pseudo,
            node,
            link,
            crop: false,
            pixelated: false,
            invisible: root.invisible,
        },
        shaped,
    );
    ellipsis.x = before - ellipsis.box_width;
    ellipsis.y = line.baseline - ellipsis.ascent;
    kept.push(ellipsis);
    kept.sort_by(|a, b| a.x.total_cmp(&b.x));
    for piece in kept {
        if piece.atom_box {
            line.atom_boxes.push(piece);
        } else {
            line.pieces.push(piece);
        }
    }
    hidden_atoms
}

/// Insert the block ellipsis into the last visible line of clamped content.
pub(super) fn block_ellipsis(
    line: &mut super::flow::LineFrag,
    dom: &Dom,
    base: &Url,
    root: &InlineStyle,
) {
    // CSS Overflow 4 #block-ellipsis: insert an anonymous root-inline child,
    // displacing content at a soft wrap opportunity before text alignment.
    // Its zero line-height must not enlarge the line or move it past a float.
    let shaped = crate::text::shape("…", &root.text_style());
    let available = line.band[1] - shaped.advance;
    // Atomic inline fragments are stored beside the line after placement.
    // Their placeholders must still participate in ellipsis fitting; retained
    // replacements below let flow move or suppress the corresponding boxes.
    line.pieces.append(&mut line.atom_boxes);
    line.pieces.sort_by(|a, b| a.x.total_cmp(&b.x));
    let slots = line.pieces.iter().filter(|p| p.space_before).count();
    let per_slot = if slots == 0 {
        0.0
    } else {
        line.justification / slots as f32
    };
    let mut shift = line.alignment_offset;
    for piece in &mut line.pieces {
        if piece.space_before {
            shift += per_slot;
        }
        piece.x -= shift;
    }
    while let Some(piece) = line.pieces.last_mut() {
        if let Some(style) = piece.text_style.as_ref() {
            let mut text = piece.item.text.trim_end_matches(char::is_whitespace);
            if piece.x + crate::text::shape(text, style).advance > available {
                let context = InlineStyle::derive(dom, piece.item.style_node, root, base);
                let word_break = if context.keep_all {
                    crate::text::TextWordBreak::KeepAll
                } else if context.brk == super::style::WordBrk::BreakAll {
                    crate::text::TextWordBreak::BreakAll
                } else {
                    crate::text::TextWordBreak::Normal
                };
                let end = crate::text::first_line_end(
                    text,
                    style,
                    (available - piece.x).max(0.0),
                    crate::text::TextBreakStyle {
                        wrap: true,
                        word_break,
                        // Ellipsis placement ignores overflow-wrap's extra
                        // opportunities, and white-space's nowrap suppression.
                        overflow_wrap: crate::text::TextOverflowWrap::Normal,
                    },
                );
                text = text[..end].trim_end_matches(char::is_whitespace);
            }
            let shortened = crate::text::shape(text, style);
            if !text.is_empty() && piece.x + shortened.advance <= available + 0.01 {
                piece.retain_text(text.to_owned());
                piece.box_width = shortened.advance;
                piece.paint_width = shortened.advance;
                piece.shaped = Some(shortened);
                break;
            }
        } else if piece.x + piece.box_width <= available {
            break;
        }
        line.pieces.pop();
    }
    let end = line
        .pieces
        .last()
        .map_or(line.band[0], |p| p.x + p.box_width);
    let mut ellipsis = Piece::shaped(
        InlineItem {
            text: "…".into(),
            terminal_text: None,
            kind: ItemKind::Text,
            graphical_image: None,
            image: None,
            emph: root.emph,
            style_node: root.node,
            pseudo: root.pseudo,
            node: NO_NODE,
            link: None,
            crop: false,
            pixelated: false,
            invisible: root.invisible,
        },
        shaped,
    );
    ellipsis.x = end;
    ellipsis.y = line.baseline - ellipsis.ascent;
    line.width = end + ellipsis.box_width - line.band[0];
    line.pieces.push(ellipsis);
    let free = (line.band[1] - line.band[0] - line.width).max(0.0);
    let text = super::style::TextSource::of(root);
    line.alignment_offset = match super::style::block_align(dom, text) {
        Align2::Center => free / 2.0,
        Align2::Right => free,
        _ => 0.0,
    };
    line.justification = 0.0;
    for piece in &mut line.pieces {
        piece.x += line.alignment_offset;
    }
    line.pieces.retain(|piece| {
        if piece.atom_box {
            line.atom_boxes.push(piece.clone());
            false
        } else {
            true
        }
    });
    line.contains_atomic_inline = !line.atom_boxes.is_empty();
}

/// CSS Text §7.3 justification in CSS pixels. Collapsed spaces are retained
/// as explicit gaps between pieces, so expansion changes geometry without
/// manufacturing extra U+0020 characters or reshaping glyph runs.
/// CSS Lists 3 #marker-image: the default sizing algorithm with no
/// specified size, so the image's natural size, else a default object size
/// of 1em square (also while the image is still loading).
pub(super) fn marker_image_size(
    dom: &Dom,
    images: &ImageSizes,
    source: &str,
    em: f32,
) -> (f32, f32) {
    let em = em.max(0.0);
    super::memo::image_size(dom, images, source)
        .filter(|&&(w, h)| w > 0 && h > 0 && w != u32::MAX && h != u32::MAX)
        .map_or((em, em), |&(w, h)| (w as f32, h as f32))
}

/// Distribute `extra` over the line's justification opportunities (the
/// spaces before pieces), moving text and atomic inlines alike.
fn justify(line: &mut LineOut, extra: f32) {
    // Atomic inline boxes are held apart from the pieces: merge both in
    // visual order.
    let mut order: Vec<(f32, bool, usize)> = line
        .pieces
        .iter()
        .enumerate()
        .map(|(index, piece)| (piece.x, false, index))
        .chain(
            line.atom_boxes
                .iter()
                .enumerate()
                .map(|(index, piece)| (piece.x, true, index)),
        )
        .collect();
    order.sort_by(|a, b| a.0.total_cmp(&b.0));
    let slots = order
        .iter()
        .filter(|&&(_, atom, index)| {
            if atom {
                line.atom_boxes[index].space_before
            } else {
                line.pieces[index].space_before
            }
        })
        .count();
    if slots == 0 {
        return;
    }
    let per_slot = extra / slots as f32;
    let mut shift = 0.0;
    for (_, atom, index) in order {
        let piece = if atom {
            &mut line.atom_boxes[index]
        } else {
            &mut line.pieces[index]
        };
        if piece.space_before {
            shift += per_slot;
        }
        piece.x += shift;
    }
    line.width += extra;
    line.justification = extra;
}

/// The playable URL of a media element and the chosen `<source>` node (for
/// its quality label): the element's own `src` if set, else the first
/// `<source>` with an http(s) `src` (browser source-selection order).
pub(crate) fn media_source(dom: &Dom, base: &Url, id: NodeId) -> Option<(String, Option<NodeId>)> {
    // HTML #concept-media-load-algorithm parses sources relative to the
    // media element's node Document, including dynamically assigned URLs.
    let base_url = dom.resource_base_url(id, base);
    let base = &base_url;
    if let Some(src) = dom.attr(id, "src").map(str::trim).filter(|s| !s.is_empty())
        && let Link::Http(u) = crate::http::resolve(base, &crate::dom::display_text(src))
    {
        return Some((u.to_string(), None));
    }
    for c in dom.descendants(id) {
        if dom.tag_name(c) == Some("source")
            && let Some(src) = dom.attr(c, "src").map(str::trim).filter(|s| !s.is_empty())
            && let Link::Http(u) = crate::http::resolve(base, &crate::dom::display_text(src))
        {
            return Some((u.to_string(), Some(c)));
        }
    }
    // Native HTML source selection above remains authoritative. Only when the
    // media element is sourceless consult its associated standardized
    // structured-media item: modern MSE players publish the bytes/player here
    // while never assigning `video.src` (WHATWG HTML §5 Microdata; Schema.org
    // MediaObject `contentUrl`/`embedUrl`).
    let video = dom.tag_name(id) == Some("video");
    if matches!(dom.tag_name(id), Some("video" | "audio"))
        && let Some(media) = crate::layout2::structured_media_for(dom, base, id, video)
    {
        return Some((media.target.to_string(), None));
    }
    None
}

/// The caption for a media representation: a glyph + kind + optional quality
/// from the chosen `<source>`'s `res`/`label` (`▶ Video · 720p HD`).
pub(crate) fn media_label(dom: &Dom, video: bool, src_node: Option<NodeId>) -> String {
    let (glyph, kind) = if video {
        ('▶', "Video")
    } else {
        ('♪', "Audio")
    };
    let mut quality = String::new();
    if let Some(sn) = src_node {
        let res = dom
            .attr(sn, "res")
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(|r| format!("{r}p"));
        let lab = dom
            .attr(sn, "label")
            .map(str::trim)
            .filter(|s| !s.is_empty() && !s.eq_ignore_ascii_case(res.as_deref().unwrap_or("")))
            .map(str::to_owned);
        let parts: Vec<String> = [res, lab].into_iter().flatten().collect();
        if !parts.is_empty() {
            quality = format!(" · {}", parts.join(" "));
        }
    }
    format!("{glyph} {kind}{quality}")
}

/// A control's widget presentation. WHATWG HTML Rendering §15.5.6 describes
/// text inputs as inline-block one-line text controls: graphical paint carries
/// their value/placeholder with no terminal punctuation. Editable fields pad
/// to their used width — CSS `width` (needs a percentage basis; `None` under an
/// intrinsic-sizing constraint), else the HTML `size`/`cols` attribute, else
/// the UA default of 20 character advances. The value is never truncated
/// (typed content outranks the declared width).
#[derive(Clone, Copy, Debug)]
pub(crate) enum ControlWidthBasis {
    /// A normal layout pass with a definite containing-block width.
    ContainingBlock(f32),
    /// A max-content contribution, with cyclic preferred and maximum sizes
    /// treated as their initial values.
    Intrinsic,
    /// A min-content contribution to the containing block, with cyclic
    /// preferred and maximum sizes of compressible controls resolved at zero.
    MinContribution,
    /// The control's own min-content size based on its value or placeholder.
    MinContent,
}

/// CSS Sizing 3 #min-content-zero: these widgets can shrink like replaced
/// elements when a cyclic percentage supplies their preferred or maximum size.
pub(super) fn compressible_control(dom: &Dom, node: NodeId) -> bool {
    match dom.tag_name(node) {
        Some("input") => !matches!(
            dom.input_type(node).as_str(),
            "button" | "reset" | "submit" | "color" | "image"
        ),
        Some(tag) => matches!(tag, "select" | "textarea" | "progress" | "meter"),
        None => false,
    }
}

/// Whether a non-replaced inline box paints a background, border or shadow.
fn inline_box_decorated(dom: &Dom, (node, pseudo): InlineBoxKey, style: &BoxStyle) -> bool {
    let value = |property: &str| match pseudo {
        None => dom.computed_value_resolved(node, property),
        Some(which) => dom.pseudo_layout_value(node, which, property),
    };
    style.border.iter().any(|width| *width > 0.0)
        || value("background-color")
            .as_deref()
            .and_then(crate::render::PaintColor::parse_css)
            .is_some_and(|color| !color.is_transparent())
        || value("background-image").is_some_and(|image| !image.trim().eq_ignore_ascii_case("none"))
        || value("box-shadow").is_some_and(|shadow| !shadow.trim().eq_ignore_ascii_case("none"))
}

#[cfg(test)]
pub(crate) fn control_label(
    dom: &Dom,
    node: NodeId,
    f: &crate::doc::Field,
    width_basis: ControlWidthBasis,
    cap: f32,
    inline_style: &InlineStyle,
    vp: Vp,
) -> String {
    control_labels(dom, node, f, width_basis, cap, inline_style, vp).visual
}

pub(crate) fn control_intrinsic_width(
    dom: &Dom,
    node: NodeId,
    field: &crate::doc::Field,
    inline_style: &InlineStyle,
    vp: Vp,
) -> f32 {
    control_intrinsic_width_for_mode(dom, node, field, inline_style, vp, false)
}

pub(crate) fn control_intrinsic_width_for_mode(
    dom: &Dom,
    node: NodeId,
    field: &crate::doc::Field,
    inline_style: &InlineStyle,
    vp: Vp,
    min_content: bool,
) -> f32 {
    control_labels(
        dom,
        node,
        field,
        if min_content {
            ControlWidthBasis::MinContent
        } else {
            ControlWidthBasis::Intrinsic
        },
        f32::INFINITY,
        inline_style,
        vp,
    )
    // BoxNode intrinsic contribution adds the element's border/padding once
    // around this content size. Returning the complete AtomGeometry border
    // box here double-counts those edges for floated/blockified controls.
    .geometry
    .paint_width
}

struct ControlLabels {
    visual: String,
    terminal: String,
    geometry: AtomGeometry,
    indicator_side: Option<usize>,
}

fn picker_mark(field: &crate::doc::Field, side: Option<usize>) -> Option<PickerMark> {
    let def = field.picker.as_ref()?;
    if def.is_color() {
        def.color_sample(&field.value).map(PickerMark::Swatch)
    } else {
        side.map(|s| PickerMark::Arrow(s == LEFT))
    }
}

pub(super) const SELECT_INDICATOR_WIDTH: f32 = 18.0;

/// HTML Rendering #the-select-element-2 gives drop-down boxes a button.
/// CSS UI 4 #appearance-decorative suppresses it in primitive appearance.
pub(super) fn select_indicator_side(dom: &Dom, node: NodeId) -> Option<usize> {
    if dom.tag_name(node) != Some("select")
        || dom.select_size(node) != 1
        || dom.attr(node, "multiple").is_some()
        || dom
            .computed_value_resolved(node, "appearance")
            .is_some_and(|value| matches!(value.trim(), "none" | "base" | "base-select"))
    {
        return None;
    }
    let rtl = dom.computed_value_resolved(node, "direction").as_deref() == Some("rtl");
    Some(if rtl { LEFT } else { RIGHT })
}

fn reserve_select_indicator(mut geometry: AtomGeometry, side: Option<usize>) -> AtomGeometry {
    if let Some(side) = side {
        let width = geometry.paint_width.min(SELECT_INDICATOR_WIDTH);
        geometry.paint_width -= width;
        if side == LEFT {
            geometry.paint_x += width;
        }
    }
    geometry
}

/// HTML #attr-textarea-rows: the textarea's character height, a positive
/// integer defaulting to 2.
fn textarea_rows(dom: &Dom, node: NodeId) -> usize {
    dom.attr(node, "rows")
        .and_then(|value| value.trim().parse::<usize>().ok())
        .filter(|&rows| rows > 0)
        .unwrap_or(2)
}

/// How many line boxes of a multiline control are laid: those that can
/// start less than `visible` CSS pixels below its content top, plus one.
/// No line box is shorter than the strut's line-height (CSS 2 §10.8.1), so
/// line `n` starts at least `n` strut heights down. The extra line (also
/// slack for the rounding of accumulated heights) is never visible, and
/// keeps every visible line from being the last one laid, which `text-align:
/// justify` and `text-align-last` treat differently (CSS Text 3 §7.1).
fn textarea_line_budget(ctx: &InlineStyle, visible: f32) -> Option<usize> {
    let line_height = crate::text::shape(" ", &ctx.text_style()).line_height;
    (visible.is_finite() && line_height.is_finite() && line_height > 0.0)
        .then(|| ((visible / line_height).ceil() as usize).saturating_add(1))
}

/// The prefix of a multiline control's text that can produce its first
/// `budget` line boxes.
///
/// Where newlines are preserved (CSS Text 3 §4.1.1: each one is a forced
/// line break, `\r\n` and a lone `\r` normalized to it) every segment
/// between them begins a line box of its own, and a forced break ends
/// every line, bidi paragraph and shaping context before it, so the
/// following segments cannot change an earlier one. Collapsed newlines
/// join the whole value into one paragraph, which is not cut here.
fn textarea_visible_prefix<'s>(text: &'s str, ctx: &InlineStyle, budget: usize) -> &'s str {
    if !ctx.ws.preserves_newlines() {
        return text;
    }
    let segments = budget;
    let bytes = text.as_bytes();
    let mut seen = 0usize;
    for (index, &byte) in bytes.iter().enumerate() {
        let newline = byte == b'\n' || (byte == b'\r' && bytes.get(index + 1) != Some(&b'\n'));
        if newline {
            seen += 1;
            if seen == segments {
                return &text[..index];
            }
        }
    }
    text
}

/// A control label shaped in `ctx`'s text style. An empty label keeps the
/// style's line metrics but has no glyphs.
fn control_shaped(text: &str, ctx: &InlineStyle) -> crate::text::ShapedText {
    let mut shaped =
        crate::text::shape(if text.is_empty() { " " } else { text }, &ctx.text_style());
    if text.is_empty() {
        shaped.text.clear();
        shaped.advance = 0.0;
        shaped.runs.clear();
        shaped.clusters.clear();
    }
    shaped
}

/// How a text control paints its label. HTML #attr-input-placeholder and
/// #attr-textarea-placeholder: an input whose type the attribute applies to,
/// or a textarea, presents its placeholder while its value is empty. CSS
/// Pseudo 4 #placeholder-pseudo: that text is the control's `::placeholder`
/// and takes the pseudo-element's style. The control's own box, line and
/// baseline still come from the control, so a placeholder never resizes or
/// realigns it.
struct ControlLabel<'s> {
    style: std::borrow::Cow<'s, InlineStyle>,
    pseudo: Option<(NodeId, PseudoEl)>,
    align: super::style::Align2,
    /// The placeholder paints nothing (`visibility: hidden`, `opacity: 0` or
    /// a transparent color) although the control itself is visible.
    hidden: bool,
}

impl<'s> ControlLabel<'s> {
    fn new(dom: &Dom, node: NodeId, field: &crate::doc::Field, ctx: &'s InlineStyle) -> Self {
        let applies = match dom.tag_name(node) {
            Some("input") => crate::dom::placeholder_input_type(&dom.input_type(node)),
            Some("textarea") => true,
            _ => false,
        };
        if !applies || !field.shows_placeholder() {
            return Self {
                style: std::borrow::Cow::Borrowed(ctx),
                pseudo: None,
                align: super::style::block_align(dom, node),
                hidden: false,
            };
        }
        let style = ctx.placeholder(dom);
        let transparent = dom
            .pseudo_layout_value(node, PseudoEl::Placeholder, "color")
            .as_deref()
            .and_then(crate::render::PaintColor::parse_css)
            .is_some_and(crate::render::PaintColor::is_transparent);
        let hidden = !ctx.invisible && (style.invisible || transparent);
        Self {
            style,
            pseudo: Some((node, PseudoEl::Placeholder)),
            align: super::style::placeholder_align(dom, node),
            hidden,
        }
    }

    /// The painted placeholder when its style differs from the control's
    /// `shaped` text: it has its own font, or a `text-transform` (CSS Text 3
    /// #text-transform-property). Its line keeps the control's `line-height`
    /// (CSS Inline 3 properties do not apply to `::placeholder`), but another
    /// font changes its `normal` height and baseline; center it on the
    /// control's line as the field's one line of text is centered in its
    /// content box.
    fn shaped(
        &self,
        text: &str,
        control: &crate::text::ShapedText,
    ) -> Option<crate::text::ShapedText> {
        let transformed =
            self.pseudo.is_some() && self.style.transform != crate::layout2::TextTransform::NONE;
        if matches!(self.style, std::borrow::Cow::Borrowed(_)) && !transformed {
            return None;
        }
        let text = if transformed {
            self.style
                .transform
                .apply(text, self.style.language.as_deref())
        } else {
            std::borrow::Cow::Borrowed(text)
        };
        let mut shaped = control_shaped(&text, &self.style);
        crate::text::center_in_line(&mut shaped, control.line_height);
        Some(shaped)
    }

    /// The terminal widget text. Cells carry no CSS color, so a placeholder
    /// that paints nothing leaves its cells blank inside the brackets.
    fn terminal(&self, field: &crate::doc::Field, terminal: String) -> String {
        if !self.hidden {
            return terminal;
        }
        match terminal.strip_prefix('[') {
            Some(rest) if rest.starts_with(field.label.as_str()) => format!(
                "[{}{}",
                " ".repeat(crate::layout2::display_width(&field.label)),
                &rest[field.label.len()..]
            ),
            _ => terminal,
        }
    }
}

impl ControlTrack {
    // HTML Rendering puts the minimum at the left/top in LTR and
    // right/bottom in RTL, including in the sideways writing modes.
    fn new(
        dom: &Dom,
        node: NodeId,
        fraction: f32,
        gauge: Option<crate::dom::gauge::Indication>,
    ) -> Self {
        Self {
            fraction,
            gauge,
            ticks: Vec::new(),
            vertical: dom
                .computed_value_resolved(node, "writing-mode")
                .is_some_and(|mode| mode.starts_with("vertical-") || mode.starts_with("sideways-")),
            reversed: dom.computed_value_resolved(node, "direction").as_deref() == Some("rtl"),
        }
    }
}

/// HTML Rendering #the-progress-element-2 and #the-meter-element-2.
/// These controls have a natural size and no natural aspect ratio. CSS
/// Sizing 3 #min-content-zero treats cyclic percentages like form controls.
fn gauge_geometry(
    dom: &Dom,
    node: NodeId,
    vp: Vp,
    basis: Option<f32>,
    height: Option<f32>,
    minimum: bool,
) -> AtomGeometry {
    let style = BoxStyle::of(dom, node, vp);
    let pad = style
        .padding
        .each_ref()
        .map(|value| value.resolve(basis.or(Some(0.))).unwrap_or(0.).max(0.));
    let edges: [f32; 4] = std::array::from_fn(|i| style.border[i] + pad[i]);
    let [w, h] = super::style::natural_gauge_size(
        dom.tag_name(node).unwrap_or("progress"),
        style.vertical.is_some(),
        crate::layout2::Units::used(dom, node).used_font_size(),
    );
    let resolve =
        |preferred: Option<f32>, min: Option<f32>, max: Option<f32>, natural: f32, edge: f32| {
            let size = |v: f32| {
                if style.border_box {
                    v.max(edge)
                } else {
                    v.max(0.) + edge
                }
            };
            let mut result = preferred.map_or(natural + edge, size);
            if let Some(max) = max {
                result = result.min(size(max));
            }
            if let Some(min) = min {
                result = result.max(size(min));
            }
            result
        };
    let preferred = if minimum { Some(0.) } else { basis };
    let box_width = resolve(
        style.width.resolve(preferred),
        style.min_width.resolve(basis.or(Some(0.))),
        style.max_width.resolve(preferred),
        w,
        edges[LEFT] + edges[RIGHT],
    );
    let box_height = resolve(
        style.height.resolve(height),
        style.min_height.resolve(height),
        style.max_height.resolve(height),
        h,
        edges[TOP] + edges[BOTTOM],
    );
    AtomGeometry {
        box_width,
        box_height,
        paint_x: edges[LEFT],
        paint_y: edges[TOP],
        paint_width: (box_width - edges[LEFT] - edges[RIGHT]).max(0.),
        paint_height: (box_height - edges[TOP] - edges[BOTTOM]).max(0.),
    }
}

pub(super) fn gauge_intrinsic_width(dom: &Dom, node: NodeId, vp: Vp, minimum: bool) -> f32 {
    gauge_geometry(dom, node, vp, None, None, minimum).box_width
}

fn control_track(
    dom: &Dom,
    node: NodeId,
    field: &crate::doc::Field,
) -> Option<std::sync::Arc<ControlTrack>> {
    let crate::doc::FieldKind::Range(range) = &field.kind else {
        return None;
    };
    let mut track = ControlTrack::new(dom, node, range.fraction(&field.value) as f32, None);
    if let Some(def) = &field.picker {
        let (min, max) = (range.min(), range.max());
        track.ticks = def
            .tick_values()
            .map(|n| crate::doc::RangeControl::unit_fraction(n, min, max) as f32)
            .collect();
        track.ticks.sort_unstable_by(f32::total_cmp);
        track.ticks.dedup();
    }
    Some(std::sync::Arc::new(track))
}

fn control_labels(
    dom: &Dom,
    node: NodeId,
    f: &crate::doc::Field,
    width_basis: ControlWidthBasis,
    cap: f32,
    inline_style: &InlineStyle,
    vp: Vp,
) -> ControlLabels {
    let color = f.picker.as_ref().is_some_and(|d| d.is_color());
    let visual = if color {
        String::new()
    } else {
        f.visual_label()
    };
    let mut terminal = f.row_label();
    use crate::doc::FieldKind;
    let text_field = matches!(
        f.kind,
        FieldKind::Picker | FieldKind::Text | FieldKind::Password | FieldKind::Textarea
    );
    let number_field = f.kind == FieldKind::Number;
    let indicator_side = if f.picker.is_some()
        && !color
        && text_field
        && !dom
            .computed_value_resolved(node, "appearance")
            .is_some_and(|value| value.eq_ignore_ascii_case("none"))
    {
        Some(
            if dom.computed_value_resolved(node, "direction").as_deref() == Some("rtl") {
                LEFT
            } else {
                RIGHT
            },
        )
    } else {
        select_indicator_side(dom, node)
    };
    let basis = match width_basis {
        ControlWidthBasis::ContainingBlock(width) => Some(width),
        _ => None,
    };
    // CSS Sizing 3 #cyclic-percentage-contribution: the min-content probe
    // resolves cyclic widths and max-widths of compressible controls at zero.
    // Min-width and padding use zero under either intrinsic constraint.
    let minimum_basis = basis.or(Some(0.0));
    let preferred_basis = if matches!(width_basis, ControlWidthBasis::MinContribution)
        && compressible_control(dom, node)
    {
        minimum_basis
    } else {
        basis
    };
    let box_style = BoxStyle::of(dom, node, vp);
    // HTML #the-input-element-as-a-range-control: its preferred size is
    // that of the slider widget, independent of the value's digits.
    let widget_size = if color {
        Some([50., 26.])
    } else if f.checkbox_appearance == crate::doc::CheckboxAppearance::Switch {
        // HTML leaves the switch's natural dimensions to the UA. Keep
        // travel along the inline axis, independent of checkedness.
        let thickness = inline_style.font_size.max(1.0);
        Some(if box_style.vertical.is_some() {
            [thickness, 2.0 * thickness]
        } else {
            [2.0 * thickness, thickness]
        })
    } else {
        matches!(f.kind, FieldKind::Range(_)).then(|| {
            let em = inline_style.font_size.max(1.0);
            if box_style.vertical.is_some() {
                [em, 8.0 * em]
            } else {
                [8.0 * em, em]
            }
        })
    };
    let padding = box_style
        .padding
        .each_ref()
        .map(|length| length.resolve(minimum_basis).unwrap_or(0.0).max(0.0));
    let horizontal_edges =
        padding[LEFT] + padding[RIGHT] + box_style.border[LEFT] + box_style.border[RIGHT];
    let vertical_edges =
        padding[TOP] + padding[BOTTOM] + box_style.border[TOP] + box_style.border[BOTTOM];
    let attr_ch = |name: &str| {
        dom.attr(node, name)
            .and_then(|v| v.trim().parse::<usize>().ok())
            .filter(|&n| n > 0)
    };
    // HTML's `size`/`cols` are character advances. They are deliberately
    // resolved with this control's shaped `ch` basis, never terminal cells.
    let attr_name = if f.kind == FieldKind::Textarea {
        "cols"
    } else {
        "size"
    };
    let text_style = inline_style.text_style();
    let mut shaped = crate::text::shape(if visual.is_empty() { " " } else { &visual }, &text_style);
    if visual.is_empty() {
        shaped.text.clear();
        shaped.advance = 0.0;
        shaped.runs.clear();
        shaped.clusters.clear();
    }
    // WHATWG HTML Rendering §15.5.6: unless `field-sizing:content` is
    // requested, a text field's preferred inline size comes from `size`
    // (default 20), never from its value or placeholder. Buttons and other
    // controls use their one-line label as their intrinsic content width.
    let contained_width = box_style.contained_intrinsic_width().is_some();
    let intrinsic_content = if let Some(size) = widget_size {
        size[0]
    } else if matches!(width_basis, ControlWidthBasis::MinContent) && (text_field || number_field) {
        // CSS Sizing 3 §5.2: a text-rendering control's min-content size is
        // based on the value/placeholder it displays. The UA may impose a
        // usable floor; one character keeps an empty control measurable.
        // The placeholder participates even when the value is nonempty.
        shaped
            .advance
            .max(crate::text::shape(&f.label, &text_style).advance)
            .max(crate::text::zero_advance(&text_style))
    } else if text_field {
        crate::text::zero_advance(&text_style) * attr_ch(attr_name).unwrap_or(20) as f32
    } else if number_field {
        // HTML Number state does not apply the `size` attribute; retain the
        // UA's finite one-line fallback for its preferred width.
        crate::text::zero_advance(&text_style) * 20.0
    } else if contained_width && matches!(f.kind, FieldKind::Select(_)) {
        // CSS Containment 2 #containment-size: measure the empty control.
        // Any indicator remains part of the control's own appearance.
        0.0
    } else {
        shaped.advance
    } + indicator_side.map_or(0.0, |_| SELECT_INDICATOR_WIDTH);
    let intrinsic_content = if contained_width {
        box_style.contain_intrinsic[0].unwrap_or(intrinsic_content)
    } else {
        intrinsic_content
    };
    let to_border_box = |width| {
        if box_style.border_box {
            width
        } else {
            width + horizontal_edges
        }
    };
    let mut box_width = box_style
        .width
        .resolve(preferred_basis)
        .map_or(intrinsic_content + horizontal_edges, to_border_box);
    if let Some(maximum) = box_style.max_width.resolve(preferred_basis) {
        box_width = box_width.min(to_border_box(maximum));
    }
    if let Some(minimum) = box_style.min_width.resolve(minimum_basis) {
        box_width = box_width.max(to_border_box(minimum));
    }
    box_width = box_width.min(cap).max(horizontal_edges);
    let content_width = (box_width - horizontal_edges).max(0.0);
    let specified_height = box_style.height.resolve(None);
    // HTML Rendering #the-textarea-element-2: the textarea effective height
    // is its character height (`rows`, default 2) in lines; its text starts
    // at the top of the content box.
    let rows = (f.kind == FieldKind::Textarea).then(|| textarea_rows(dom, node));
    let natural_height = box_style
        .contained_intrinsic_height()
        .and(box_style.contain_intrinsic[1])
        .unwrap_or_else(|| {
            widget_size.map_or_else(
                || rows.map_or(shaped.line_height, |rows| shaped.line_height * rows as f32),
                |size| size[1],
            )
        });
    let mut box_height = specified_height.map_or(natural_height + vertical_edges, |height| {
        if box_style.border_box {
            height
        } else {
            height + vertical_edges
        }
    });
    if let Some(minimum) = box_style.min_height.resolve(None) {
        box_height = box_height.max(if box_style.border_box {
            minimum
        } else {
            minimum + vertical_edges
        });
    }
    if let Some(maximum) = box_style.max_height.resolve(None) {
        box_height = box_height.min(if box_style.border_box {
            maximum
        } else {
            maximum + vertical_edges
        });
    }
    box_height = box_height.max(vertical_edges);
    let content_height = (box_height - vertical_edges).max(0.0);
    let paint_y = box_style.border[TOP]
        + padding[TOP]
        + if rows.is_some() || widget_size.is_some() {
            0.0
        } else {
            (content_height - shaped.line_height).max(0.0) / 2.0
        };
    let geometry = AtomGeometry {
        box_width,
        box_height,
        paint_x: box_style.border[LEFT] + padding[LEFT],
        paint_y,
        paint_width: content_width,
        paint_height: content_height,
    };
    // The terminal adapter keeps its bracketed widget representation, padded
    // to approximately the same used width. Graphical geometry no longer
    // manufactures spaces or lets a long placeholder enlarge the CSS box.
    let space = crate::text::shape(" ", &text_style).advance.max(0.01);
    let terminal_have = crate::text::shape(&terminal, &text_style).advance;
    if terminal_have < box_width && terminal.ends_with(']') {
        let pad = " ".repeat(((box_width - terminal_have) / space).ceil() as usize);
        terminal.truncate(terminal.len() - 1);
        terminal.push_str(&pad);
        terminal.push(']');
    }
    ControlLabels {
        visual,
        terminal,
        geometry,
        indicator_side,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::layout2::WhiteSpace;

    #[test]
    fn textarea_visible_prefix_keeps_the_segments_that_can_reach_the_scrollport() {
        // CSS Text 3 §4.1.1: a preserved newline is a forced break, so each
        // segment starts a line box at least one strut (CSS 2 §10.8.1) below
        // the previous one. 25px reaches the lines at 0, 10 and 20px; one
        // more is laid as slack, and nothing after it.
        let mut ctx = InlineStyle::root();
        ctx.line_height = crate::text::CssLineHeight::Length(10.0);
        ctx.ws = WhiteSpace::PreWrap;
        assert_eq!(textarea_line_budget(&ctx, 25.0), Some(4));
        assert_eq!(textarea_line_budget(&ctx, 15.0), Some(3));
        assert_eq!(textarea_line_budget(&ctx, f32::INFINITY), None);
        let text: String = (0..100).map(|line| format!("{line}\n")).collect();
        assert_eq!(textarea_visible_prefix(&text, &ctx, 4), "0\n1\n2\n3");
        // CR LF and a lone CR are newlines too (§4.1.1 segment breaks).
        assert_eq!(
            textarea_visible_prefix("a\r\nb\rc\nd\ne", &ctx, 3),
            "a\r\nb\rc"
        );
        ctx.ws = WhiteSpace::PreLine;
        assert_eq!(textarea_visible_prefix(&text, &ctx, 4), "0\n1\n2\n3");
        ctx.ws = WhiteSpace::Pre;
        assert_eq!(textarea_visible_prefix(&text, &ctx, 4), "0\n1\n2\n3");
        // Collapsed newlines join the value into one paragraph.
        ctx.ws = WhiteSpace::Normal;
        assert_eq!(textarea_visible_prefix(&text, &ctx, 4), text);
        // A short value is laid whole.
        ctx.ws = WhiteSpace::PreWrap;
        assert_eq!(textarea_visible_prefix("a\nb", &ctx, 4), "a\nb");
    }

    #[test]
    fn a_line_budget_breaks_only_the_lines_it_lays_of_a_long_paragraph() {
        // The budgeted lines are the whole paragraph's first lines; breaking
        // stops at a window short of its end.
        let style = crate::text::TextStyle {
            size: 13.0,
            ..Default::default()
        };
        let breaks = crate::text::TextBreakStyle {
            wrap: true,
            ..Default::default()
        };
        let text: String = (0..20_000).map(|word| format!("w{word} ")).collect();
        let all = crate::text::wrapped_lines(&text, &style, 90.0, 200.0, breaks);
        let some = crate::text::wrapped_lines_limited(&text, &style, 90.0, 200.0, breaks, 6);
        assert_eq!(some.len(), 6);
        for (limited, whole) in some.iter().zip(&all) {
            assert_eq!(limited.text, whole.text);
        }
        let short = crate::text::wrapped_lines_limited("a b c", &style, 90.0, 200.0, breaks, 6);
        assert_eq!(short.len(), 1);
    }
}
