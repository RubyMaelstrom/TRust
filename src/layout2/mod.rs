//! layout2 — TRust's standards-oriented layout engine.
//!
//! The standard architecture, replacing the former single-pass text flow:
//!
//! ```text
//! styled DOM (dom.rs cascade, KEPT)
//!   → 1. BOX TREE  (tree.rs)   display/formatting context decided once,
//!                              anonymous boxes per CSS 2.1 §9.2; out-of-flow
//!                              boxes routed to static-position marks
//!   → 2. FRAGMENTS (flow.rs)   used geometry in f32 CSS px: widths top-down
//!                              (§10.3.3), real §8.3.1 margin collapsing,
//!                              heights bottom-up; inline.rs builds line
//!                              boxes (CSS Text collapsing/wrapping/align);
//!                              the positioned post-pass lays abspos/fixed
//!                              boxes against their containing blocks'
//!                              FINAL geometry (§10.1/§10.3.7/§10.6.4)
//!   → 3a. GRAPHICS (graphics.rs) retained shaped glyphs and CSS-pixel paint
//!                              primitives for native render backends
//!   → 3b. TERMINAL (paint.rs) CSS 2.1 Appendix E painting order + the ONE
//!                              px→cell compatibility quantization → existing
//!                              `Doc.rows`/`Item` and `FixedItem` consumers
//! ```
//!
//! P0 = the skeleton: block flow, inline text, images, form-control atoms,
//! lists, real UA-stylesheet margins. Flex (P2), grid (P3), positioned/
//! stacking/paint-order/transform-translate (P4), overflow (P5), tables
//! (P6, the CSS 2.1 §17 model in `table.rs`), floats + multi-column (P8b) are
//! all real.
//! P5 splits by CSS Overflow L3 §2: `hidden`/`clip` are a pure CLIP to the
//! padding box (P5a — sr-only boxes clip to nothing, definite-height panels
//! clip their overflow); `auto`/`scroll` are SCROLL CONTAINERS whose overflow
//! rides the scroll axis into a windowed buffer (a vertical Region, P5b —
//! unconditional, every `overflow:auto|scroll` element becomes one; the
//! viewport's OWN overflow is a separate, §3.3 concern, never delegated to a
//! descendant) or an inline strip (a horizontal Carousel, P5c). This is the
//! sole layout engine (the old flow engine was deleted after the P9 soak).
//! Incremental-layout boundaries (P7) are emitted, so a live mutation confined
//! to one re-lays only its subtree and splices back; everything else takes the
//! always-correct full-relayout path.

mod boundary;
mod cache_order;
pub(crate) mod captions;
mod clamp;
pub(crate) mod clip_path;
mod contract;
mod diagnostics;
#[cfg(test)]
mod engine_bench;
pub(crate) mod filter;
mod find;
pub use find::FindContent;
mod first_letter;
mod flex;
mod float;
mod flow;
mod graphics;
#[cfg(test)]
pub(crate) use graphics::audit_read as paint_audit_read;
pub(crate) use graphics::{PaintCache, switch_thumb_drag};
mod grid;
mod highlight;
pub(crate) use grid::serialize_subgrid_rows;
pub(crate) use grid::valid_areas as valid_grid_areas;
pub(crate) use highlight::selection_highlight;
mod inline;
pub(crate) use inline::{ControlText, media_target};
mod intrinsic;
mod math;
mod measure;
mod memo;
mod overflow;
mod range_text;
pub(crate) mod rendered_text;
mod replaced;
mod ruby;
mod scroll_anchor;
pub(crate) use scroll_anchor::{Anchoring, ScrollAdjustment};
mod session;
mod spatial;
mod sticky;
pub(crate) use overflow::{
    Overflow, clamp_scroll_axis, scroll_reverse, viewport_overflow_disabled,
};
mod stretch;
mod style;
mod table;
mod text_overflow;
pub(crate) mod transform;
// The legacy Row/Item output is now explicitly a terminal compatibility
// adapter. Its source filename is retained to keep this refactor reviewable.
#[path = "paint.rs"]
mod terminal;
mod tree;
mod tree_cache;
pub(crate) mod value;

pub(crate) use memo::LayoutCache;

/// Test-only serialization of the process-wide layout inputs that `memo`
/// compares before reusing any retained layout: page fonts, external SVG ratio
/// metadata and sprite sheets. Their writers take the write side; tests that
/// assert retained subtrees hold the read side, so a test running in parallel
/// cannot change those inputs (and expire every cache) between two layouts.
#[cfg(test)]
static GLOBAL_LAYOUT_INPUTS: std::sync::RwLock<()> = std::sync::RwLock::new(());

/// Serialize admission, not the layouts. A pending SVG size publication
/// (HTML #img-load) must get a turn when the last comparison finishes.
/// Otherwise a loop of short retained/full comparisons can reacquire the
/// read lock thousands of times while the publishing page stays blocked.
#[cfg(test)]
fn enter_layout_input_queue() -> std::sync::MutexGuard<'static, ()> {
    static QUEUE: std::sync::Mutex<()> = std::sync::Mutex::new(());
    QUEUE
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
}

#[cfg(test)]
pub(crate) fn global_layout_input_change() -> std::sync::RwLockWriteGuard<'static, ()> {
    let _entry = enter_layout_input_queue();
    GLOBAL_LAYOUT_INPUTS
        .write()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
}

#[cfg(test)]
pub(crate) fn stable_global_layout_inputs() -> std::sync::RwLockReadGuard<'static, ()> {
    let _entry = enter_layout_input_queue();
    GLOBAL_LAYOUT_INPUTS
        .read()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
}
pub(crate) use memo::box_style_bytes;

/// The internal computed-value function for a transition's matrix
/// interpolation that waits for the reference box (CSS Transforms 1
/// #interpolation-of-transforms with a percentage translation in the
/// composed remainder): `-trust-interpolate-matrix(<progress>, <from-list>,
/// <to-list>)`. Author style sheets cannot declare it: `<transform-list>`
/// has no such function.
pub(crate) const DEFERRED_TRANSFORM_INTERPOLATION: &str = "-trust-interpolate-matrix";
pub(crate) const DEFERRED_TRANSFORM_ACCUMULATION: &str = "-trust-accumulate-matrix";
pub(crate) use style::{BoxStyle, Containment, InlineStyle, Pos, StyleSource, pseudo_units};
pub(crate) use transform::serialize_list as serialize_transform_list;
pub(crate) use tree_cache::BoxTreeCache;

pub(crate) fn container_query_length(dom: &Dom, node: NodeId, text: &str) -> Option<f32> {
    let (w, h) = dom.viewport_px();
    value::Len::parse(text, Units::of(dom, node), Vp { w, h })?.resolve(None)
}

pub(crate) fn line_height_length<D: UnitSource + ?Sized>(
    dom: &D,
    node: NodeId,
    text: &str,
) -> Option<f32> {
    let (w, h) = dom.viewport_px();
    let units = Units::of(dom, node);
    let px = value::Len::parse(text, units, Vp { w, h })?.resolve(Some(units.fs))?;
    (px.is_finite() && (px >= 0.0 || value::is_math_function(text))).then_some(px.max(0.0))
}

pub(crate) fn absolute_css_length(dom: &Dom, node: NodeId, text: &str) -> Option<f32> {
    let (w, h) = dom.viewport_px();
    value::Len::parse(text, Units::of(dom, node), Vp { w, h })?
        .resolve(None)
        .filter(|value| value.is_finite())
}

/// CSS Values 4 #snap-a-length-as-a-line-width, which gives the computed
/// `border-*-width` and `outline-width` (CSS Backgrounds 3 #border-width,
/// CSS UI 4 #outline-width): a whole number of device pixels stays, a width
/// under one device pixel grows to one, and any other rounds toward zero.
pub(crate) fn snap_line_width(px: f32, device_pixel_ratio: f32) -> f32 {
    let ratio = if device_pixel_ratio.is_finite() && device_pixel_ratio > 0.0 {
        device_pixel_ratio
    } else {
        1.0
    };
    let device = px * ratio;
    if !device.is_finite() || device == 0.0 {
        return px;
    }
    // Arithmetic on em and calc() lengths leaves whole values a hair off.
    // Only a non-zero whole value absorbs that noise: any width above zero,
    // however small, must still grow to one device pixel below.
    let whole = device.round();
    if whole != 0.0 && (device - whole).abs() < 1e-3 {
        return whole / ratio;
    }
    if device.abs() < 1.0 {
        return device.signum() / ratio;
    }
    device.trunc() / ratio
}

#[cfg(test)]
pub(crate) use session::layout_pass_count;
pub(crate) use session::{LayoutFragments, LayoutWork};
pub(crate) use spatial::{ObserverMargin, ObserverViewport};

/// Validate SVG sizing presentation values without consulting an element's
/// font/cascade (which would recurse while constructing its cascade map).
pub(crate) fn svg_dimension_hint(value: &str) -> Option<String> {
    let value = value.trim();
    if let Ok(number) = value.parse::<f32>() {
        return (number.is_finite() && number >= 0.).then(|| format!("{number}px"));
    }
    let units = Units {
        zoom: 1.,
        fs: 16.,
        root: 16.,
        ch: 8.,
    };
    match Len::parse(value, units, Vp { w: 100., h: 100. })? {
        Len::Auto => Some("auto".into()),
        Len::Val(node)
            if node
                .resolve(Some(100.))
                .is_some_and(|n| n.is_finite() && n >= 0.) =>
        {
            Some(value.into())
        }
        _ => None,
    }
}

/// A CSS `<length>` in px that needs no containing block: font-relative
/// (`em`, `rem`, `ch`, …), viewport-relative and math-function lengths
/// resolved with `units` and `viewport`. `None` for a percentage, `auto` or
/// anything that is not a length.
pub(crate) fn absolute_length_px(value: &str, units: Units, viewport: (f32, f32)) -> Option<f32> {
    match Len::parse(
        value,
        units,
        Vp {
            w: viewport.0,
            h: viewport.1,
        },
    )? {
        Len::Val(node) => node.resolve(None).filter(|px| px.is_finite()),
        _ => None,
    }
}

/// SVG 2 §8.12: only definite CSS lengths supply intrinsic dimensions.
/// Resolve math/font/viewport units without treating percentages as intrinsic.
pub(crate) fn svg_resource_dimension(
    value: &str,
    units: Units,
    viewport: (f32, f32),
) -> Option<String> {
    let length = Len::parse(
        value,
        units,
        Vp {
            w: viewport.0,
            h: viewport.1,
        },
    )?;
    if !value.contains('%')
        && let Some(px) = length
            .resolve(None)
            .filter(|px| px.is_finite() && *px >= 0.)
    {
        return Some(px.to_string());
    }
    // Do not leave an overridden definite XML attribute behind when CSS
    // supplies auto/percentage/intrinsic sizing instead.
    Some("auto".into())
}

#[cfg(test)]
mod svg_effect_tests;
#[cfg(test)]
mod svg_replaced_box_tests;
#[cfg(test)]
mod visual_regression_tests;

use std::collections::HashMap;

use url::Url;

use crate::doc::Form;
use crate::dom::{Dom, NodeId};

/// Shared CSS geometry/value helpers plus the terminal adapter's
/// `Doc.rows`/`Item` output model (`Region`/`Carousel`/`FixedItem`). `Units`
/// contains only CSS font bases; cell and border settings are re-exported
/// separately from the terminal adapter.
/// Consumed by the renderer (ui.rs/app.rs) and by every engine module below,
/// so it is re-exported flat at `crate::layout2::*` (formerly `crate::layout`).
pub use contract::*;
pub use terminal::set_borders_enabled;

use flow::Flow;
use value::{Len, Vp};

/// Whether a computed CSS-pixel length fits within another after allowing for
/// the bounded f32 noise introduced by equivalent layout arithmetic. This is
/// deliberately relative and much smaller than any paintable subpixel; it
/// does not forgive a substantive overflow.
#[inline]
pub(crate) fn css_px_fits(used: f32, available: f32) -> bool {
    if used <= available {
        return true;
    }
    if !used.is_finite() || !available.is_finite() {
        return false;
    }
    let scale = used.abs().max(available.abs()).max(1.0);
    used - available <= 8.0 * f32::EPSILON * scale
}

/// Resolve HTML's `<source-size-value>` through the same CSS Values parser as
/// layout. Percentages are excluded by the HTML `sizes` grammar; `auto` and
/// non-length sizing keywords likewise do not produce a source size here.
pub(crate) fn image_source_size_px(
    dom: &Dom,
    node: NodeId,
    value: &str,
    viewport: Viewport,
) -> Option<f32> {
    if contains_css_percentage(value) || contains_non_math_css_function(value) {
        return None;
    }
    Len::parse(
        value,
        Units::of(dom, node),
        Vp {
            w: viewport.width,
            h: viewport.height,
        },
    )
    .and_then(|length| length.resolve(None))
    .filter(|value| value.is_finite() && *value >= 0.0)
}

fn contains_non_math_css_function(value: &str) -> bool {
    let bytes = value.as_bytes();
    let mut index = 0;
    while index < bytes.len() {
        if bytes[index].is_ascii_alphabetic() || matches!(bytes[index], b'-' | b'_') {
            let start = index;
            index += 1;
            while index < bytes.len()
                && (bytes[index].is_ascii_alphanumeric() || matches!(bytes[index], b'-' | b'_'))
            {
                index += 1;
            }
            let mut next = index;
            while next < bytes.len() && bytes[next].is_ascii_whitespace() {
                next += 1;
            }
            if bytes.get(next) == Some(&b'(') {
                let name = value[start..index].to_ascii_lowercase();
                // The shared length engine evaluates every CSS Values 4 math
                // function; other CSS functions are invalid in a source-size
                // value.
                if !value::is_math_function_name(&name) {
                    return true;
                }
            }
        } else {
            index += 1;
        }
    }
    false
}

fn contains_css_percentage(value: &str) -> bool {
    let mut quote = None;
    let mut escaped = false;
    for ch in value.chars() {
        if escaped {
            escaped = false;
            continue;
        }
        if ch == '\\' {
            escaped = true;
            continue;
        }
        if let Some(q) = quote {
            if ch == q {
                quote = None;
            }
        } else if matches!(ch, '\'' | '"') {
            quote = Some(ch);
        } else if ch == '%' {
            return true;
        }
    }
    false
}

/// Canonical graphical result: a CSS-pixel display list plus the same fragment
/// geometry consumed by CSSOM View. No terminal or device-pixel types occur.
#[derive(Clone, Debug)]
pub struct GraphicalLayout {
    pub paint: crate::render::PagePaint,
    pub boxes: HashMap<NodeId, PxRect>,
    /// Flow positions of empty inline boxes, including legacy named anchors.
    /// These are laid entry marks, not positions reconstructed from painting.
    pub(crate) inline_anchor_y: HashMap<NodeId, f32>,
    pub grid_tracks: HashMap<NodeId, (Vec<f32>, Vec<f32>)>,
    /// Actor ids of every laid independent formatting context that can safely
    /// be serialized as a width-stable subtree patch. Not every such boundary
    /// is independently spliceable in paint order; `boundaries` is the strict
    /// atomic subset. The frontend can still apply a non-atomic patch to its
    /// retained document and run the ordinary full graphical layout without a
    /// whole-document actor serialization or parse.
    pub patch_boundaries: Vec<GraphicalPatchBoundary>,
    /// Paint-only hover selector subjects correlated to actor nodes. Their
    /// geometry remains valid when the actor emits a `BoundaryTier::Paint`
    /// patch, so graphical paint can be replayed without box-tree or flow work.
    pub paint_boundaries: Vec<GraphicalPaintBoundary>,
    /// Layout-contained boxes that are also atomic CSS stacking contexts.
    /// Their Appendix-E command ranges can be replaced independently when the
    /// actor emits a subtree patch and the outer border box stays unchanged.
    pub boundaries: Vec<GraphicalBoundary>,
    paint_cache: Option<GraphicalPaintCache>,
}

#[derive(Clone, Debug)]
struct GraphicalPaintCache {
    fragments: std::sync::Arc<LayoutFragments>,
    /// Native-window actors omit this adapter-only payload. Layout entry
    /// points intended for terminal adaptation always retain it.
    terminal: Option<terminal::TerminalPaintModel>,
}

impl std::ops::Deref for GraphicalPaintCache {
    type Target = LayoutFragments;

    fn deref(&self) -> &Self::Target {
        &self.fragments
    }
}

/// The single shared CSS-pixel layout product. The historical name remains as
/// a compatibility alias while callers migrate: graphical frontends consume
/// `paint` directly, and the terminal frontend invokes [`adapt_terminal`] on
/// the retained CSS-pixel fragments. Neither frontend reparses HTML.
pub type PixelLayout = GraphicalLayout;

/// Resolved editing-overlay facts from the canonical layout. An editing host
/// is not a native widget (CSS UI 4 #appearance-switching): its authored text
/// and surface remain in the page display list when it receives focus.
#[derive(Clone, Debug, PartialEq)]
pub struct RichEditorPresentation {
    pub style: crate::text::TextStyle,
    pub caret_color: crate::render::PaintColor,
    pub origin: crate::core::CssPoint,
    pub width: f32,
    /// CSS Containment 2 #skips-its-contents suppresses native editor paint
    /// along with the canonical glyphs, while the principal box can focus.
    pub contents_skipped: bool,
    /// A single unformatted editing paragraph can present a pending native
    /// edit using its existing CSS text style while the actor handles input.
    pub pending_text: Option<PendingEditorText>,
    /// One-line HTML widgets retain their CSS surface and replace only the
    /// label with the editor's shaped glyphs, selection, and caret.
    pub native_input: Option<NativeInputPresentation>,
    pub textarea: Option<NativeTextareaPresentation>,
}

impl RichEditorPresentation {
    /// Text origin relative to the control's border box after internal scrolling.
    pub fn painted_origin(&self) -> crate::core::CssPoint {
        self.textarea.as_ref().map_or(self.origin, |view| {
            crate::core::CssPoint::new(self.origin.x - view.scroll.x, self.origin.y - view.scroll.y)
        })
    }
}

#[derive(Clone, Debug, PartialEq)]
pub struct NativeTextareaPresentation {
    /// The padding box, relative to the control's border box.
    pub scrollport: crate::render::CssRect,
    /// Height inside the vertical padding, where lines of the value start.
    pub content_height: f32,
    /// The offset of the already painted value from its content origin.
    pub scroll: crate::core::CssPoint,
    /// The same line-breaking properties used to lay out the value.
    pub breaks: crate::text::TextBreakStyle,
    pub rtl: bool,
    /// Whether the value can scroll on either axis, in x/y order.
    pub scroll_axes: [bool; 2],
}

#[derive(Clone, Debug, PartialEq)]
pub struct NativeInputPresentation {
    pub node: NodeId,
    indent: f32,
    reverse: bool,
    align: style::Align2,
    placeholder_align: style::Align2,
    pub placeholder: String,
    /// CSS Pseudo 4 #placeholder-pseudo: the text style, fill color and
    /// group opacity of the control's `::placeholder`, shown while the
    /// edited value is empty.
    pub placeholder_style: crate::text::TextStyle,
    pub placeholder_color: crate::render::PaintColor,
    pub placeholder_opacity: f32,
    /// The fill color of the control's own text.
    pub text_color: crate::render::PaintColor,
}

impl NativeInputPresentation {
    /// Resolve alignment again when an edit changes the line's advance.
    pub(crate) fn inset(&self, width: f32, advance: f32, placeholder: bool) -> f32 {
        graphics::line_inset(
            width,
            advance,
            self.indent,
            self.reverse,
            if placeholder {
                self.placeholder_align
            } else {
                self.align
            },
        )
    }
}

#[derive(Clone, Debug, PartialEq)]
pub struct PendingEditorText {
    pub text: String,
    pub nodes: Vec<NodeId>,
    /// Glyph owners that represent the editable value itself. Unlike `nodes`,
    /// this excludes generated before/after content on an editing host.
    /// A textarea's text is painted under the control node.
    pub text_nodes: Vec<NodeId>,
    /// Right edge of the first laid line's actual available band, in the
    /// untransformed paint coordinates. `None` denies line-local preview.
    pub line_right: Option<f32>,
    /// CSS Text 4 modes where edge spaces neither collapse nor hang.
    pub preserves_edge_spaces: bool,
    pub color: crate::render::PaintColor,
}

/// The content rectangle of a form control's laid piece and its text offset.
fn control_content(
    f: &flow::Frag,
    node: NodeId,
) -> Option<(crate::render::CssRect, crate::core::CssPoint)> {
    let (f, piece) = control_piece(f, node)?;
    Some((
        crate::render::CssRect::new(
            f.x + piece.x + piece.paint_x,
            f.y + piece.y + piece.paint_y,
            piece.paint_width,
            piece.paint_height,
        ),
        piece
            .control_text
            .as_ref()
            .map_or(crate::core::CssPoint::default(), |text| text.scroll),
    ))
}

fn control_piece(f: &flow::Frag, node: NodeId) -> Option<(&flow::Frag, &inline::Piece)> {
    if let flow::FragKind::Line(line) = &f.kind
        && !line.sideways
        && let Some(piece) = line
            .laid_pieces()
            .iter()
            .find(|piece| piece.item.node == node && matches!(piece.item.kind, ItemKind::Form))
    {
        return Some((f, piece));
    }
    f.children.iter().find_map(|f| control_piece(f, node))
}

pub(crate) fn rich_editor_presentation(
    dom: &Dom,
    base: &Url,
    layout: &GraphicalLayout,
    node: NodeId,
) -> Option<RichEditorPresentation> {
    use flow::{Frag, FragKind};
    fn find(f: &Frag, node: NodeId) -> Option<&Frag> {
        if f.node == node {
            return Some(f);
        }
        f.children.iter().find_map(|f| find(f, node))
    }
    fn first_line(f: &Frag, parent: NodeId) -> Option<(&Frag, NodeId)> {
        if matches!(f.kind, FragKind::Line(_)) {
            return Some((f, parent));
        }
        let parent = if f.node == NO_NODE { parent } else { f.node };
        f.children.iter().find_map(|f| first_line(f, parent))
    }
    let native_input = dom.tag_name(node) == Some("input")
        && matches!(
            dom.input_type(node).as_str(),
            "text" | "search" | "email" | "url" | "tel" | "password" | "number"
        );
    let contents_skipped = dom.skips_contents(node) || dom.inside_skipped_contents(node);
    if native_input {
        let bounds = layout.boxes.get(&node)?;
        let (origin, clip) = layout
            .paint
            .primitives
            .iter()
            .find_map(|command| {
                if let crate::render::DisplayCommand::BeginInputText {
                    node: id,
                    origin,
                    clip,
                } = command
                    && *id == node
                {
                    return Some((*origin, Some(*clip)));
                }
                if let crate::render::DisplayCommand::GlyphRun {
                    node: id,
                    origin,
                    clip,
                    ..
                } = command
                    && *id == node
                {
                    Some((*origin, *clip))
                } else {
                    None
                }
            })
            .or_else(|| contents_skipped.then_some((crate::core::CssPoint::default(), None)))?;
        let control = style::InlineStyle::derive(dom, node, &style::InlineStyle::root(), base);
        let style = control.text_style();
        let placeholder_style = control.placeholder(dom).text_style();
        let (text_color, placeholder_color, placeholder_opacity) =
            graphics::control_text_paint(dom, node);
        let caret_color = dom
            .computed_value_resolved(node, "caret-color")
            .filter(|v| !matches!(v.trim(), "auto" | "currentcolor" | "currentColor"))
            .or_else(|| dom.computed_value_resolved(node, "color"))
            .as_deref()
            .and_then(crate::render::PaintColor::parse_css)
            .unwrap_or(crate::render::CANVAS_TEXT);
        let width = clip.map_or(bounds.width as f32, |clip| clip.width);
        let viewport = layout.paint_cache.as_ref().map_or(
            Viewport::new(layout.paint.width, layout.paint.height),
            |cache| cache.viewport,
        );
        let vp = value::Vp {
            w: viewport.width,
            h: viewport.height,
        };
        return Some(RichEditorPresentation {
            style,
            caret_color,
            origin: crate::core::CssPoint::new(
                origin.x - bounds.left as f32,
                origin.y - bounds.top as f32,
            ),
            width,
            contents_skipped,
            pending_text: None,
            native_input: Some(NativeInputPresentation {
                node,
                indent: graphics::control_indent_for_width(dom, node, width, vp),
                reverse: overflow::input_axis(dom, node)
                    .is_some_and(|axis| overflow::scroll_reverse(dom, node)[axis]),
                align: style::block_align(dom, node),
                placeholder_align: style::placeholder_align(dom, node),
                // HTML #attr-input-placeholder: shown with newlines stripped.
                placeholder: dom
                    .attr(node, "placeholder")
                    .unwrap_or_default()
                    .replace(['\n', '\r'], ""),
                placeholder_style,
                placeholder_color,
                placeholder_opacity,
                text_color,
            }),
            textarea: None,
        });
    }
    if dom.tag_name(node) == Some("textarea") {
        // A textarea is a native multiline editing host. The existing CSS
        // paint supplies its background, border, text, and placeholder; focus
        // adds a caret and any pending user edit in that same box. Replacing it
        // with desktop chrome loses the author's appearance and geometry.
        let bounds = layout.boxes.get(&node)?;
        // The editing width is the used content box. The painted runs clip
        // to the wider scrollport (padding box), so derive it from the box.
        let viewport = layout.paint_cache.as_ref().map_or(
            Viewport::new(layout.paint.width, layout.paint.height),
            |cache| cache.viewport,
        );
        let vp = value::Vp {
            w: viewport.width,
            h: viewport.height,
        };
        let box_style = style::BoxStyle::of(dom, node, vp);
        let basis = dom
            .parent_flat(node)
            .and_then(|parent| layout.boxes.get(&parent))
            .map_or(bounds.width as f32, |parent| parent.width as f32);
        let inset = |side: usize| {
            box_style.border[side] + box_style.padding[side].resolve(Some(basis)).unwrap_or(0.0)
        };
        // HTML Rendering #the-textarea-element-2: the value starts at the
        // content-box top. The editor lays its own lines from there, so the
        // origin is that corner even when the painted value begins with a
        // blank line (which paints no glyph run) or with an aligned or
        // indented line. The laid control piece holds the used content box.
        let laid = layout.paint_cache.as_ref().and_then(|cache| {
            control_content(&cache.root, node)
                .or_else(|| cache.fixed.iter().find_map(|f| control_content(f, node)))
                .or_else(|| {
                    cache
                        .top_layer
                        .iter()
                        .find_map(|f| control_content(&f.fragment, node))
                })
        });
        let (content, scroll) = laid.unwrap_or_else(|| {
            (
                crate::render::CssRect::new(
                    bounds.left as f32 + inset(style::LEFT),
                    bounds.top as f32 + inset(style::TOP),
                    (bounds.width as f32 - inset(style::LEFT) - inset(style::RIGHT)).max(0.0),
                    (bounds.height as f32 - inset(style::TOP) - inset(style::BOTTOM)).max(0.0),
                ),
                crate::core::CssPoint::default(),
            )
        });
        let inline_style = style::InlineStyle::derive(dom, node, &style::InlineStyle::root(), base);
        let style = inline_style.text_style();
        let color = dom
            .computed_value_resolved(node, "color")
            .as_deref()
            .and_then(crate::render::PaintColor::parse_css)
            .unwrap_or(crate::render::CANVAS_TEXT);
        let caret_color = dom
            .computed_value_resolved(node, "caret-color")
            .filter(|value| !matches!(value.trim(), "auto" | "currentcolor" | "currentColor"))
            .as_deref()
            .and_then(crate::render::PaintColor::parse_css)
            .unwrap_or(color);
        return Some(RichEditorPresentation {
            style,
            caret_color,
            origin: crate::core::CssPoint::new(
                content.x - bounds.left as f32,
                content.y - bounds.top as f32,
            ),
            width: content.width,
            contents_skipped,
            pending_text: Some(PendingEditorText {
                // The paint already depicts the normalized API value. Its
                // default child text may differ after a user or script edit.
                text: dom.textarea_api_value(node),
                nodes: vec![node],
                text_nodes: vec![node],
                line_right: None,
                preserves_edge_spaces: false,
                color,
            }),
            native_input: None,
            textarea: Some(NativeTextareaPresentation {
                scrollport: crate::render::CssRect::new(
                    box_style.border[style::LEFT],
                    box_style.border[style::TOP],
                    (bounds.width as f32
                        - box_style.border[style::LEFT]
                        - box_style.border[style::RIGHT])
                        .max(0.0),
                    (bounds.height as f32
                        - box_style.border[style::TOP]
                        - box_style.border[style::BOTTOM])
                        .max(0.0),
                ),
                content_height: content.height,
                scroll,
                breaks: inline_style.text_break_style(false),
                rtl: dom.computed_value_resolved(node, "direction").as_deref() == Some("rtl"),
                scroll_axes: overflow::textarea_overflow(dom, node)
                    .map(overflow::Overflow::scrollable),
            }),
        });
    }
    if !dom.is_contenteditable_host(node) {
        return None;
    }
    let cache = layout.paint_cache.as_ref()?;
    let host = find(&cache.root, node)
        .or_else(|| cache.fixed.iter().find_map(|f| find(f, node)))
        .or_else(|| cache.top_layer.iter().find_map(|f| find(&f.fragment, node)))?;
    let (line, style_node) = first_line(host, node).unwrap_or((host, node));
    let inline_style =
        style::InlineStyle::derive(dom, style_node, &style::InlineStyle::root(), base);
    let preserves_edge_spaces = matches!(
        inline_style.ws,
        contract::WhiteSpace::Pre
            | contract::WhiteSpace::BreakSpaces
            | contract::WhiteSpace::BreakSpacesNoWrap
    );
    let style = inline_style.text_style();
    let color = dom
        .computed_value_resolved(style_node, "caret-color")
        .filter(|v| !matches!(v.trim(), "auto" | "currentcolor" | "currentColor"))
        .or_else(|| dom.computed_value_resolved(style_node, "color"))
        .as_deref()
        .and_then(crate::render::PaintColor::parse_css)
        .unwrap_or(crate::render::CANVAS_TEXT);
    let nodes: Vec<_> = std::iter::once(node).chain(dom.descendants(node)).collect();
    let mut paragraphs = 0;
    // CSS Pseudo 4 #first-letter-pseudo and CSS Backgrounds 4
    // #valdef-background-clip-text can make a separate paint depend on the
    // glyphs. Replacing one run cannot update those paints, including an
    // ancestor's text-clipped background or first-letter pseudo-element.
    let glyph_dependent_paint = nodes
        .iter()
        .copied()
        .chain(std::iter::successors(dom.parent_flat(node), |&id| {
            dom.parent_flat(id)
        }))
        .filter(|&id| dom.tag_name(id).is_some())
        .any(|id| {
            dom.has_first_letter_style(id)
                || dom
                    .computed_value_resolved(id, "background-clip")
                    .is_some_and(|value| {
                        value
                            .split(|c: char| !c.is_ascii_alphanumeric() && c != '-')
                            .any(|token| token.eq_ignore_ascii_case("text"))
                    })
        });
    // HTML #links-created-by-a-and-area-elements: an anchor with href=""
    // still creates a hyperlink, even though its script click metadata also
    // uses an empty string. Keep anchor editing hosts on the normal layout.
    let host_creates_hyperlink =
        dom.tag_name(node) == Some("a") && dom.attr(node, "href").is_some();
    let plain = nodes.iter().all(|&id| {
        if id == node {
            return true;
        }
        match dom.tag_name(id) {
            Some("p") => {
                paragraphs += 1;
                paragraphs == 1
            }
            Some("br") | None => true,
            _ => false,
        }
    }) && nodes.iter().all(|&id| {
        ["text-transform", "transform", "filter", "text-shadow"]
            .iter()
            .all(|property| {
                dom.computed_value_resolved(id, property)
                    .is_none_or(|v| v == "none")
            })
            && dom
                .computed_value_resolved(id, "text-align")
                .is_none_or(|v| matches!(v.as_str(), "left" | "start"))
            && dom
                .computed_value_resolved(id, "direction")
                .is_none_or(|v| v == "ltr")
            && dom
                .computed_value_resolved(id, "writing-mode")
                .is_none_or(|v| v == "horizontal-tb")
            // WHATWG Compatibility #the-webkit-text-stroke-width: graphics
            // emits glyph outlines separately from the fill run. The
            // computed value is normalized to px by the style system.
            && dom
                .computed_value_resolved(id, "-webkit-text-stroke-width")
                .is_none_or(|value| {
                    value
                        .trim()
                        .strip_suffix("px")
                        .and_then(|number| number.parse::<f32>().ok())
                        .is_some_and(|width| width == 0.0)
                })
    }) && !glyph_dependent_paint
        && !host_creates_hyperlink;
    let text_nodes = nodes
        .iter()
        .copied()
        .filter(|&id| matches!(&dom.node(id).data, crate::dom::NodeData::Text(_)))
        .collect();
    let line_right = match &line.kind {
        FragKind::Line(line_data) if !line_data.sideways => Some(line.x + line_data.band[1]),
        _ => None,
    };
    let pending_text = plain.then(|| PendingEditorText {
        text: dom.text_content(node),
        nodes,
        text_nodes,
        line_right,
        preserves_edge_spaces,
        color: dom
            .computed_value_resolved(style_node, "color")
            .as_deref()
            .and_then(crate::render::PaintColor::parse_css)
            .unwrap_or(color),
    });
    Some(RichEditorPresentation {
        style,
        caret_color: color,
        origin: crate::core::CssPoint::new(line.x - host.x, line.y - host.y),
        width: host.content_size.map_or(host.w, |s| s[0]),
        contents_skipped,
        pending_text,
        native_input: None,
        textarea: None,
    })
}

impl GraphicalLayout {
    pub(crate) fn presentation_eq(&self, other: &Self) -> bool {
        self.paint == other.paint
            && self.boxes == other.boxes
            && self.inline_anchor_y == other.inline_anchor_y
            && self.grid_tracks == other.grid_tracks
            && self.patch_boundaries == other.patch_boundaries
            && self.paint_boundaries == other.paint_boundaries
            && self.boundaries == other.boundaries
            && self.paint_cache.as_ref().map(|cache| &cache.terminal)
                == other.paint_cache.as_ref().map(|cache| &cache.terminal)
    }
}

fn missing_inline_anchors(
    anchors: &[(NodeId, f32)],
    boxes: &HashMap<NodeId, PxRect>,
) -> HashMap<NodeId, f32> {
    let mut positions = HashMap::<NodeId, f32>::new();
    for &(node, y) in anchors {
        if !boxes.contains_key(&node) {
            positions
                .entry(node)
                .and_modify(|top| *top = top.min(y))
                .or_insert(y);
        }
    }
    positions
}

#[derive(Clone, Debug, PartialEq)]
pub struct GraphicalBoundary {
    pub actor: usize,
    pub node: NodeId,
    pub rect: crate::render::CssRect,
    pub commands: std::ops::Range<usize>,
    pub lines: std::ops::Range<usize>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct GraphicalPatchBoundary {
    pub actor: usize,
    pub node: NodeId,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct GraphicalPaintBoundary {
    pub actor: usize,
    pub node: NodeId,
}

fn graphical_paint_boundaries(
    dom: &Dom,
    boxes: &HashMap<NodeId, PxRect>,
) -> Vec<GraphicalPaintBoundary> {
    let mut boundaries = dom
        .flat_document_order()
        .iter()
        .copied()
        .filter(|node| boxes.contains_key(node))
        .filter_map(|node| {
            if dom.render_live() && dom.paint_patch_host(node) {
                Some(node)
            } else {
                dom.internal_marker(node, "data-trust-paint-node")
                    .and_then(|actor| actor.parse().ok())
            }
            .map(|actor| GraphicalPaintBoundary { actor, node })
        })
        .collect::<Vec<_>>();
    boundaries.sort_unstable_by_key(|boundary| (boundary.actor, boundary.node));
    boundaries.dedup_by_key(|boundary| boundary.actor);
    boundaries
}

fn graphical_paint_cache(
    root: &flow::Frag,
    fixed: &[flow::Frag],
    top_layer: &[flow::TopFrag],
    flow_bottom: f32,
    viewport: Viewport,
    anchors: &[(NodeId, f32)],
    terminal: terminal::TerminalPaintModel,
) -> Option<GraphicalPaintCache> {
    Some(GraphicalPaintCache {
        fragments: LayoutFragments::retain(root, fixed, top_layer, flow_bottom, viewport, anchors)?,
        terminal: Some(terminal),
    })
}

/// Rebuild only Appendix-E paint commands from retained CSS-pixel fragments.
/// This is valid for `BoundaryTier::Paint`: the actor has proven that changed
/// declarations cannot affect box construction, intrinsic sizes, flow,
/// transforms, opacity, or stacking order. The painter still queries the
/// updated canonical DOM for colors, backgrounds, borders, shadows,
/// decoration, object fit, and hit-test metadata.
pub fn repaint_graphical(
    layout: &mut GraphicalLayout,
    dom: &Dom,
    base: &Url,
    controls: &ControlMap,
    images: &ImageSizes,
) -> bool {
    let Some(cache) = &layout.paint_cache else {
        return false;
    };
    let (paint, patch_boundaries, boundaries) = graphics::paint(
        dom,
        base,
        images,
        &cache.root,
        &cache.fixed,
        &cache.top_layer,
        cache.flow_bottom,
        cache.viewport.width,
        cache.viewport.height,
    );
    layout.paint = paint;
    layout.patch_boundaries = patch_boundaries;
    layout.boundaries = boundaries;
    if let Some(cache) = &mut layout.paint_cache
        && let Some(terminal) = &mut cache.terminal
    {
        *terminal = terminal::TerminalPaintModel::from_layout(dom, base, controls, &layout.boxes);
        terminal.capture_page_media(dom, base, images);
    }
    true
}

/// A structural subtree transplant changes presentation-arena node ids, so a
/// fragment cache made against the prior tree must not be replayed.
pub fn invalidate_graphical_paint_cache(layout: &mut GraphicalLayout) {
    layout.paint_cache = None;
}

/// Lay HTML out for a graphical viewport expressed in CSS pixels. OS device
/// scale is intentionally absent; Vello applies it while rendering.
pub fn lay_out_graphical(
    dom: &Dom,
    base: &Url,
    viewport: Viewport,
    forms: &[Form],
    controls: &ControlMap,
    images: &ImageSizes,
) -> GraphicalLayout {
    let trace = std::env::var_os("TRUST_LAYOUT_TRACE").is_some();
    let started = std::time::Instant::now();
    session::with_layout(dom, base, viewport, forms, controls, images, |layout| {
        let Some(layout) = layout else {
            return empty_graphical_layout(viewport);
        };
        let measure_started = std::time::Instant::now();
        let boxes = measure::painted_boxes(dom, &layout.root, &layout.fixed, &layout.top_layer);
        let measure_elapsed = measure_started.elapsed();
        let (paint, patch_boundaries, boundaries) = graphics::paint(
            dom,
            base,
            images,
            &layout.root,
            &layout.fixed,
            &layout.top_layer,
            layout.flow_bottom,
            viewport.width,
            viewport.height,
        );
        let paint_boundaries = graphical_paint_boundaries(dom, &boxes);
        let mut terminal_model =
            terminal::TerminalPaintModel::from_layout(dom, base, controls, &boxes);
        terminal_model.capture_page_media(dom, base, images);
        let paint_cache = graphical_paint_cache(
            &layout.root,
            &layout.fixed,
            &layout.top_layer,
            layout.flow_bottom,
            viewport,
            &layout.anchors,
            terminal_model,
        );
        if trace {
            eprintln!(
                "layout: tree={:?} flow={:?} measure={:?} paint={:?} total={:?} passes={} query_updates={}",
                layout.work.tree,
                layout.work.flow,
                measure_elapsed,
                measure_started.elapsed().saturating_sub(measure_elapsed),
                started.elapsed(),
                layout.work.passes,
                layout.work.query_updates,
            );
        }
        GraphicalLayout {
            paint,
            inline_anchor_y: missing_inline_anchors(&layout.anchors, &boxes),
            boxes,
            grid_tracks: layout.tracks,
            patch_boundaries,
            paint_boundaries,
            boundaries,
            paint_cache,
        }
    })
}

fn empty_graphical_layout(viewport: Viewport) -> GraphicalLayout {
    GraphicalLayout {
        paint: crate::render::PagePaint {
            width: viewport.width,
            ..Default::default()
        },
        boxes: HashMap::new(),
        inline_anchor_y: HashMap::new(),
        grid_tracks: HashMap::new(),
        patch_boundaries: Vec::new(),
        paint_boundaries: Vec::new(),
        boundaries: Vec::new(),
        paint_cache: None,
    }
}

/// Paint an already-current geometry transaction. The caller must validate
/// the DOM, resource, viewport and activation-metadata inputs before reuse.
/// This never constructs boxes, shapes text, or runs flow layout.
#[allow(clippy::too_many_arguments)]
pub(crate) fn paint_retained_layout(
    dom: &Dom,
    base: &Url,
    controls: &ControlMap,
    images: &ImageSizes,
    fragments: std::sync::Arc<LayoutFragments>,
    boxes: HashMap<NodeId, PxRect>,
    grid_tracks: HashMap<NodeId, (Vec<f32>, Vec<f32>)>,
    terminal_presentation: bool,
) -> GraphicalLayout {
    let started = std::env::var_os("TRUST_DIAG_FRAME").map(|_| std::time::Instant::now());
    let (paint, patch_boundaries, boundaries) =
        graphics::paint_retained(dom, base, images, &fragments, true);
    let painted = started.map(|started| started.elapsed());
    let paint_boundaries = graphical_paint_boundaries(dom, &boxes);
    let terminal = terminal_presentation.then(|| {
        let mut terminal = terminal::TerminalPaintModel::from_layout(dom, base, controls, &boxes);
        terminal.capture_page_media(dom, base, images);
        terminal
    });
    if let (Some(started), Some(painted)) = (started, painted) {
        eprintln!(
            "DIAGPAINT graphics={}us terminal={}us",
            painted.as_micros(),
            (started.elapsed() - painted).as_micros(),
        );
    }
    GraphicalLayout {
        paint,
        inline_anchor_y: missing_inline_anchors(&fragments.anchors, &boxes),
        boxes,
        grid_tracks,
        patch_boundaries,
        paint_boundaries,
        boundaries,
        paint_cache: Some(GraphicalPaintCache {
            fragments,
            terminal,
        }),
    }
}

/// CSSOM hit testing needs paint order and clipping, but does not need a
/// terminal adapter or a second layout after a preceding rectangle read.
pub(crate) fn paint_retained_hit_test(
    dom: &Dom,
    base: &Url,
    images: &ImageSizes,
    fragments: &LayoutFragments,
) -> crate::render::PagePaint {
    graphics::paint_retained(dom, base, images, fragments, false).0
}

/// Quantize one already-laid CSS-pixel page into the terminal compatibility
/// contract. This is the only terminal adapter boundary: it clones retained
/// fragments because scroll-region extraction windows/empties its working
/// copy, while the canonical pixel layout remains reusable by other adapters
/// and by repaint. A native-window-only retained paint has no terminal
/// metadata and returns empty output, as does a layout without fragments.
pub fn adapt_terminal(
    layout: &PixelLayout,
    viewport: TerminalViewport,
    alpha: &HashMap<String, bool>,
) -> Output {
    let Some((cache, terminal)) = layout
        .paint_cache
        .as_ref()
        .and_then(|cache| cache.terminal.as_ref().map(|terminal| (cache, terminal)))
    else {
        return Output {
            rows: Vec::new(),
            anchor_rows: HashMap::new(),
            fixed: Vec::new(),
            regions: Vec::new(),
            carousels: Vec::new(),
            scroll_clips: Vec::new(),
            boundaries: Vec::new(),
            composites: HashMap::new(),
        };
    };
    let mut root = cache.root.clone();
    let mut fixed = cache.fixed.clone();
    let mut top_layer = cache.top_layer.clone();
    // Terminal graphics consume image keys, but only the terminal adapter
    // names canvas frames. The shared fragments and graphical paint remain
    // native immutable bitmaps.
    if !layout.paint.canvas_images.is_empty() {
        let canvases: HashMap<_, _> = layout
            .paint
            .canvas_images
            .iter()
            .map(|(node, image)| (*node, image.terminal_url()))
            .collect();
        fn attach(fragment: &mut flow::Frag, canvases: &HashMap<NodeId, String>) {
            if let flow::FragKind::Line(line) = &mut fragment.kind {
                let line = std::sync::Arc::make_mut(line);
                for piece in &mut line.pieces {
                    if piece.shaped.is_none()
                        && piece.item.text.is_empty()
                        && let Some(url) = canvases.get(&piece.item.node)
                    {
                        piece.item.image = Some(url.clone());
                    }
                }
            }
            for child in &mut fragment.children {
                attach(child, canvases);
            }
        }
        attach(&mut root, &canvases);
        for fragment in &mut fixed {
            attach(fragment, &canvases);
        }
        for entry in &mut top_layer {
            attach(&mut entry.fragment, &canvases);
        }
    }
    let candidates = boundary::collect(terminal, &root, viewport.cell_width, viewport.cell_height);
    let out = terminal::paint(
        terminal,
        &mut root,
        &fixed,
        &top_layer,
        cache.flow_bottom,
        &cache.anchors,
        (viewport.columns, viewport.rows),
        viewport.cell_width,
        viewport.cell_height,
        alpha,
    );
    let boundaries = filter_boundaries(candidates, &out.regions, &out.carousels);
    let mut rows = out.rows;
    page_media_fallback(terminal, viewport.columns, &mut rows);
    terminal.append_image_maps(viewport.columns, &mut rows);
    Output {
        rows,
        anchor_rows: out.anchor_rows,
        fixed: out.fixed,
        regions: out.regions,
        carousels: out.carousels,
        scroll_clips: out.scroll_clips,
        boundaries,
        composites: out.composites,
    }
}

/// Re-lay one retained graphical patch boundary at its existing border-box
/// origin and width. The caller may splice the result only when the returned
/// boundary's complete outer rect equals the cached rect; otherwise parent flow
/// geometry changed and a full layout is required.
///
/// Like [`lay_subtree_fragment`], the boundary's own margins are suppressed:
/// they live outside its cached border box. CSS 2.2 Appendix E paint extraction
/// is the same `graphics::paint` pass as a full page, so an atomic stacking
/// context yields an equivalent replacement command segment.
#[allow(clippy::too_many_arguments)]
pub fn lay_graphical_subtree(
    dom: &Dom,
    base: &Url,
    boundary: NodeId,
    rect: crate::render::CssRect,
    viewport: Viewport,
    forms: &[Form],
    controls: &ControlMap,
    images: &ImageSizes,
) -> Option<GraphicalLayout> {
    if dom.style_depends_on_layout() {
        return None;
    }
    let vp = Vp {
        w: rect.width.max(1.0),
        h: viewport.height,
    };
    let mut root = tree::build_at(dom, base, controls, forms, vp, boundary)?;
    root.style.margin = std::array::from_fn(|_| value::Len::px(0.0));
    let flow = Flow {
        dom,
        base,
        forms,
        images,
        vp,
        reuse: false,
        imemo: Default::default(),
        grid_tracks: Default::default(),
        subgrid_rows: Default::default(),
        subgrid_columns: Default::default(),
        marker_line: Default::default(),
    };
    let (mut frag, mut flow_bottom, mut anchors, mut fixed, mut top_layer) = flow.layout(&root);
    Flow::offset_frag(&mut frag, rect.x, rect.y);
    for (_, y) in &mut anchors {
        *y += rect.y;
    }
    for fragment in &mut fixed {
        Flow::offset_frag(fragment, rect.x, rect.y);
    }
    for top in &mut top_layer {
        Flow::offset_frag(&mut top.fragment, rect.x, rect.y);
    }
    flow_bottom += rect.y;
    let boxes = measure::painted_boxes(dom, &frag, &fixed, &top_layer);
    let (paint, patch_boundaries, boundaries) = graphics::paint(
        dom,
        base,
        images,
        &frag,
        &fixed,
        &top_layer,
        flow_bottom,
        viewport.width,
        viewport.height,
    );
    let paint_boundaries = graphical_paint_boundaries(dom, &boxes);
    let paint_cache = graphical_paint_cache(
        &frag,
        &fixed,
        &top_layer,
        flow_bottom,
        Viewport::new(viewport.width, viewport.height),
        &anchors,
        terminal::TerminalPaintModel::from_layout(dom, base, controls, &boxes),
    );
    Some(GraphicalLayout {
        paint,
        inline_anchor_y: missing_inline_anchors(&anchors, &boxes),
        boxes,
        grid_tracks: flow.grid_tracks.into_inner(),
        patch_boundaries,
        paint_boundaries,
        boundaries,
        paint_cache,
    })
}

/// What the engine hands back to `http::parse_seeded`. Carousels, regions,
/// scroll clips, and boundaries arrive with their phases — consumers treat
/// the empty collections as "none on this page", and the live-page patch
/// machinery falls back to full relayout (always correct).
pub struct Output {
    pub rows: Vec<Row>,
    pub anchor_rows: HashMap<String, usize>,
    /// The pinned `position:fixed` layer (P4), in stack-level order.
    pub fixed: Vec<FixedItem>,
    /// Vertical inner-scroll viewports (P5b): each windows its own buffer over
    /// a reserved band of blank doc rows.
    pub regions: Vec<Region>,
    /// Horizontal scroll strips (P5c): items stay inline in the doc rows,
    /// column-shifted/clipped to the band at render.
    pub carousels: Vec<Carousel>,
    /// `(live actor node, clientHeight rows, scrollport width cells)` per scroll
    /// region, for the app's per-element scroll-geometry push (CSSOM View).
    pub scroll_clips: Vec<(usize, u16, u16)>,
    /// Incremental-layout boundaries (P7): block-filling IFC containers baked
    /// with `data-trust-node`, so a live mutation confined to one re-lays only
    /// its subtree (`lay_subtree_fragment`) and splices back. Empty ⇒ every live
    /// mutation takes the always-correct full-relayout path.
    pub boundaries: Vec<BoundaryBox>,
    /// Alpha-composited image overlap groups (P8): synthetic `x-trust-composite:`
    /// URL → ordered layers. A composite `Item` in `rows`/buffers carries the
    /// synthetic URL as its `image`; the app encodes it from these layers. Empty
    /// ⇒ no transparent image overlaps on the page.
    pub composites: HashMap<String, Vec<crate::layout2::CompositeLayer>>,
}

/// Lay an HTML document for a terminal content area. The fragment pass uses
/// `viewport.css_viewport()` and measures text in the terminal's cell font
/// (`crate::text::cells`); edges become cells only in the terminal adapter
/// after canonical layout.
pub fn lay_out_document(
    dom: &Dom,
    base: &Url,
    viewport: TerminalViewport,
    forms: &[Form],
    controls: &ControlMap,
    images: &ImageSizes,
    // `alpha` = URL→`has_alpha` from the app's decoded cache; the paint
    // compositor groups only image overlaps where an upper image is transparent.
    alpha: &HashMap<String, bool>,
) -> Output {
    let _cells = crate::text::cell_metrics_scope(viewport.cell_metrics());
    let css = viewport.css_viewport();
    let pixel = lay_out_graphical(dom, base, css, forms, controls, images);
    adapt_terminal(&pixel, viewport, alpha)
}

/// Drop any candidate boundary whose row span overlaps a scroll region or
/// carousel band — those hold content in a side buffer/strip, not in `Doc.rows`,
/// so the inline `Doc.rows` splice can't apply to them (they take the region
/// path or the full fallback). Mirrors the old engine's `harvest_boundaries`.
fn filter_boundaries(
    candidates: Vec<BoundaryBox>,
    regions: &[Region],
    carousels: &[Carousel],
) -> Vec<BoundaryBox> {
    let overlaps = |a: std::ops::Range<usize>, s: usize, e: usize| a.start < e && s < a.end;
    candidates
        .into_iter()
        .filter(|b| {
            !regions.iter().any(|r| {
                overlaps(
                    b.row_range.clone(),
                    r.start_row,
                    r.start_row + r.height as usize,
                )
            }) && !carousels
                .iter()
                .any(|c| overlaps(b.row_range.clone(), c.start, c.end))
        })
        .collect()
}

/// Terminal compatibility wrapper for JS geometry. It maps the TUI's content
/// cell extent to a CSS-pixel [`Viewport`] and then delegates to
/// [`measure_boxes_css`]. Returned `PxRect`s come straight from fragments; no
/// painted rows are reconstructed.
///
/// One pass ALSO yields each grid container's used track sizes in px
/// `(columns, rows)` — the CSSOM resolved value `getComputedStyle` reports for
/// `grid-template-columns`/`-rows` (`js::sys_computed_style`). One pass backs
/// both.
#[allow(clippy::type_complexity)]
pub fn measure_boxes_terminal(
    dom: &Dom,
    base: &Url,
    viewport: (usize, usize),
    forms: &[Form],
    controls: &ControlMap,
    cell_px: (u16, u16),
    images: &ImageSizes,
) -> (
    HashMap<NodeId, PxRect>,
    HashMap<NodeId, (Vec<f32>, Vec<f32>)>,
) {
    // Existing terminal page actors describe their viewport in cells. Convert
    // that frontend contract to a CSS-pixel viewport exactly once here; the
    // fragment geometry returned below never sees cells.
    let cell_w = f32::from(cell_px.0.max(1));
    let cell_h = f32::from(cell_px.1.max(1));
    let (boxes, tracks, _scrolling_areas) = measure_boxes_css(
        dom,
        base,
        Viewport::new(
            viewport.0.max(10) as f32 * cell_w,
            viewport.1 as f32 * cell_h,
        ),
        forms,
        controls,
        images,
    );
    (boxes, tracks)
}

/// CSSOM geometry pass for a native CSS-pixel viewport. Returned rectangles
/// are direct fragment coordinates, not reconstructed terminal cells.
#[allow(clippy::type_complexity)]
pub fn measure_boxes_css(
    dom: &Dom,
    base: &Url,
    viewport: Viewport,
    forms: &[Form],
    controls: &ControlMap,
    images: &ImageSizes,
) -> (
    HashMap<NodeId, PxRect>,
    HashMap<NodeId, (Vec<f32>, Vec<f32>)>,
    HashMap<NodeId, PxRect>,
) {
    session::with_layout(dom, base, viewport, forms, controls, images, |layout| {
        let Some(layout) = layout else {
            return (HashMap::new(), HashMap::new(), HashMap::new());
        };
        let (boxes, scrolling_areas, _) =
            measure::boxes(dom, &layout.root, &layout.fixed, &layout.top_layer);
        (boxes, layout.tracks, scrolling_areas)
    })
}

#[derive(Default)]
pub(crate) struct RetainedMeasurement {
    pub complete_geometry: bool,
    /// Whether `scrolling_areas` holds every scrolling area of the layout
    /// (`measure_retained_border_boxes` leaves them to a later projection).
    pub scrolling_areas_measured: bool,
    pub viewport_fixed_roots: Vec<NodeId>,
    pub boxes: HashMap<NodeId, PxRect>,
    pub tracks: HashMap<NodeId, (Vec<f32>, Vec<f32>)>,
    pub scrolling_areas: HashMap<NodeId, PxRect>,
    pub frame_viewports: HashMap<NodeId, crate::render::CssRect>,
    pub fragments: Option<std::sync::Arc<LayoutFragments>>,
    pub work: LayoutWork,
}

/// Measure once and keep the fragment tree for the next paint/hit-test
/// consumer. Unretainable trees still return complete geometry; painting
/// takes the ordinary borrowed full-layout fallback in that exceptional case.
#[cfg(test)]
pub(crate) fn measure_retained_layout(
    dom: &Dom,
    base: &Url,
    viewport: Viewport,
    forms: &[Form],
    controls: &ControlMap,
    images: &ImageSizes,
) -> RetainedMeasurement {
    measure_retained_layout_for_box(dom, base, viewport, forms, controls, images, None)
}

/// Keep the same complete layout, while allowing a rectangle-only consumer
/// to defer projecting unrelated boxes and scrolling areas from its fragments.
#[cfg(test)]
pub(crate) fn measure_retained_layout_for_box(
    dom: &Dom,
    base: &Url,
    viewport: Viewport,
    forms: &[Form],
    controls: &ControlMap,
    images: &ImageSizes,
    requested_box: Option<NodeId>,
) -> RetainedMeasurement {
    measure_retained(
        dom,
        base,
        viewport,
        forms,
        controls,
        images,
        requested_box,
        true,
    )
}

/// `measure_retained_layout_for_box` whose complete projection leaves the
/// scrolling areas, which only CSSOM View's scroll extents and scroll
/// clamping read, to the retained fragments (`LayoutFragments::measure_boxes`).
pub(crate) fn measure_retained_border_boxes(
    dom: &Dom,
    base: &Url,
    viewport: Viewport,
    forms: &[Form],
    controls: &ControlMap,
    images: &ImageSizes,
    requested_box: Option<NodeId>,
) -> RetainedMeasurement {
    measure_retained(
        dom,
        base,
        viewport,
        forms,
        controls,
        images,
        requested_box,
        false,
    )
}

#[allow(clippy::too_many_arguments)]
fn measure_retained(
    dom: &Dom,
    base: &Url,
    viewport: Viewport,
    forms: &[Form],
    controls: &ControlMap,
    images: &ImageSizes,
    requested_box: Option<NodeId>,
    scrolling_areas: bool,
) -> RetainedMeasurement {
    session::with_layout(dom, base, viewport, forms, controls, images, |layout| {
        let Some(layout) = layout else {
            return RetainedMeasurement {
                complete_geometry: true,
                scrolling_areas_measured: true,
                ..Default::default()
            };
        };
        // The same completed tree backs the single-box shortcut,
        // deferred scrolling areas and the retained paint. Check for
        // unresolved positioned placeholders only once.
        let positioned = flow::positioned_complete(&layout.root)
            && layout.fixed.iter().all(flow::positioned_complete)
            && layout
                .top_layer
                .iter()
                .all(|top| flow::positioned_complete(&top.fragment));
        let single_box = requested_box.filter(|_| positioned).and_then(|node| {
            let rect =
                measure::single_border_box(&layout.root, &layout.fixed, &layout.top_layer, node)?;
            // A node of a nested Document is reported in that Document's
            // viewport, which needs its container's content-box origin too.
            let frame = match dom.frame_owner(node) {
                Some(frame) => Some((
                    frame,
                    measure::frame_viewport(
                        dom,
                        &layout.root,
                        &layout.fixed,
                        &layout.top_layer,
                        frame,
                    )?,
                )),
                None => None,
            };
            Some((node, rect, frame))
        });
        // An unretainable tree keeps no fragments to project them from later.
        let scrolling_areas = scrolling_areas || !positioned;
        let (boxes, areas, frame_viewports) = match single_box {
            Some((node, rect, frame)) => (
                HashMap::from([(node, rect)]),
                HashMap::new(),
                frame.into_iter().collect(),
            ),
            None if scrolling_areas => {
                measure::boxes(dom, &layout.root, &layout.fixed, &layout.top_layer)
            }
            None => {
                let (boxes, frame_viewports) =
                    measure::border_boxes(dom, &layout.root, &layout.fixed, &layout.top_layer);
                (boxes, HashMap::new(), frame_viewports)
            }
        };
        RetainedMeasurement {
            complete_geometry: single_box.is_none(),
            scrolling_areas_measured: single_box.is_none() && scrolling_areas,
            viewport_fixed_roots: layout
                .fixed
                .iter()
                .map(|fragment| fragment.node)
                .chain(
                    layout
                        .top_layer
                        .iter()
                        .filter(|top| top.fixed)
                        .map(|top| top.fragment.node),
                )
                .collect(),
            boxes,
            tracks: layout.tracks,
            scrolling_areas: areas,
            frame_viewports,
            fragments: positioned.then(|| {
                LayoutFragments::from_positioned(
                    layout.root,
                    layout.fixed,
                    layout.top_layer,
                    layout.flow_bottom,
                    viewport,
                    layout.anchors,
                )
            }),
            work: layout.work,
        }
    })
}

/// CSSOM View layout plus the paint-ordered hit-test display list.
///
/// `elementFromPoint()` is a forced-layout API just like the box geometry
/// getters, but its normative result is selected in paint order after clips,
/// transforms, scrolling, and pointer hit-test eligibility are applied. Keep
/// those products on one fragment pass so an editor doing a bounding-box read
/// immediately before hit testing does not lay the document out twice.
#[allow(clippy::type_complexity)]
pub fn measure_cssom_with_paint_css(
    dom: &Dom,
    base: &Url,
    viewport: Viewport,
    forms: &[Form],
    controls: &ControlMap,
    images: &ImageSizes,
) -> (
    HashMap<NodeId, PxRect>,
    HashMap<NodeId, (Vec<f32>, Vec<f32>)>,
    HashMap<NodeId, PxRect>,
    crate::render::PagePaint,
) {
    session::with_layout(dom, base, viewport, forms, controls, images, |layout| {
        let Some(layout) = layout else {
            return (
                HashMap::new(),
                HashMap::new(),
                HashMap::new(),
                crate::render::PagePaint {
                    width: viewport.width,
                    ..Default::default()
                },
            );
        };
        let (boxes, scrolling_areas, _) =
            measure::boxes(dom, &layout.root, &layout.fixed, &layout.top_layer);
        let (paint, _, _) = graphics::paint(
            dom,
            base,
            images,
            &layout.root,
            &layout.fixed,
            &layout.top_layer,
            layout.flow_bottom,
            viewport.width,
            viewport.height,
        );
        (boxes, layout.tracks, scrolling_areas, paint)
    })
}

/// Lay one INLINE relayout-boundary subtree (a block-filling IFC box, NOT a
/// scroll region) for the general incremental splice (incremental-layout contract
/// §14; the layout2 sibling of `layout::lay_out_subtree_fragment`). `boundary`
/// is the box in a re-parsed fragment DOM (`serialize_patch` output, inherited
/// context materialized). `content_width` is the boundary's BORDER-box width
/// (the band it fills, captured in `boundary::collect`). Its OWN margins are
/// suppressed for the lay — the boundary is spliced by its border-box
/// `origin_col`/`row_range`, so the fragment lays its border box at `(0,0)` and
/// its content wraps at the same width, byte-for-byte with the full render (the
/// §9 differential guard). `rows` are fragment-relative (cols from 0); the app
/// shifts by `origin_col` and splices. Non-empty `regions`/`carousels` mean the
/// box grew a sub-frame since capture ⇒ the app resyncs.
#[allow(clippy::too_many_arguments)]
pub fn lay_subtree_fragment(
    dom: &Dom,
    base: &Url,
    content_width: usize,
    viewport: TerminalViewport,
    controls: &ControlMap,
    images: &ImageSizes,
    boundary: NodeId,
    _sub_box: bool,
    quantization_phase: (f32, f32),
) -> crate::layout2::SubtreeFragment {
    let _cells = crate::text::cell_metrics_scope(viewport.cell_metrics());
    let cols = content_width.max(1);
    let cell_w = viewport.cell_width;
    let cell_h = viewport.cell_height;
    let vp = Vp {
        w: cols as f32 * cell_w,
        h: viewport.rows as f32 * cell_h,
    };
    let empty = || crate::layout2::SubtreeFragment {
        rows: Vec::new(),
        height: 0,
        width: 0,
        carousels: Vec::new(),
        regions: Vec::new(),
        scroll_clips: Vec::new(),
    };
    let Some(mut root) = tree::build_at(dom, base, controls, &[], vp, boundary) else {
        return empty();
    };
    // Suppress the boundary's OWN margins: it is spliced at its border-box
    // origin, so the fragment must lay its border box at the top-left — margins
    // live outside the border box and belong to the splice position, not the
    // patched rows (matches `boundary::collect`'s border-box convention).
    root.style.margin = std::array::from_fn(|_| value::Len::px(0.0));
    let flow = Flow {
        dom,
        base,
        forms: &[],
        images,
        vp,
        reuse: false,
        imemo: Default::default(),
        grid_tracks: Default::default(),
        subgrid_rows: Default::default(),
        subgrid_columns: Default::default(),
        marker_line: Default::default(),
    };
    let (mut frag, mut flow_bottom, mut anchors, mut fixed, mut top_layer) = flow.layout(&root);
    // A standalone patch still quantizes at the full document's original
    // sub-cell phase. Otherwise proportional line heights make the same CSS
    // fragment snap to a different row when re-laid at origin (0,0).
    let phase_x = quantization_phase.0.rem_euclid(cell_w);
    let phase_y = quantization_phase.1.rem_euclid(cell_h);
    Flow::offset_frag(&mut frag, phase_x, phase_y);
    for (_, y) in &mut anchors {
        *y += phase_y;
    }
    for fragment in &mut fixed {
        Flow::offset_frag(fragment, phase_x, phase_y);
    }
    for top in &mut top_layer {
        Flow::offset_frag(&mut top.fragment, phase_x, phase_y);
    }
    flow_bottom += phase_y;
    // v1 subtree-patch cut: an inline boundary re-lay does NOT alpha-composite
    // transparent image overlaps (empty alpha ⇒ no grouping); they reappear on
    // the next full render, matching the region-patch v1 cut.
    let terminal_model = terminal::TerminalPaintModel::from_dom(dom, base, controls);
    let mut out = terminal::paint(
        &terminal_model,
        &mut frag,
        &fixed,
        &top_layer,
        flow_bottom,
        &anchors,
        (cols, viewport.rows),
        cell_w,
        cell_h,
        &HashMap::new(),
    );
    let origin_col = (phase_x / cell_w).round().max(0.0) as u16;
    let origin_row = (phase_y / cell_h).round().max(0.0) as usize;
    if origin_row > 0 {
        out.rows.drain(..origin_row.min(out.rows.len()));
    }
    if origin_col > 0 {
        for row in &mut out.rows {
            for item in &mut row.items {
                item.col = item.col.saturating_sub(origin_col);
                item.terminal_band = item.terminal_band.map(|(left, right)| {
                    (
                        left.saturating_sub(origin_col),
                        right.saturating_sub(origin_col),
                    )
                });
            }
            for hit in &mut row.hits {
                hit.col = hit.col.saturating_sub(origin_col);
            }
        }
    }
    let width = out
        .rows
        .iter()
        .flat_map(|r| &r.items)
        .map(|it| it.col + it.width)
        .max()
        .unwrap_or(0);
    crate::layout2::SubtreeFragment {
        height: out.rows.len(),
        width,
        rows: out.rows,
        carousels: out.carousels,
        regions: out.regions,
        scroll_clips: out.scroll_clips,
    }
}

/// Lay one scroll REGION's subtree into a fresh scrollable buffer for an
/// incremental region patch (incremental-layout contract; the layout2 sibling of
/// `layout::lay_out_region_fragment_cached`). `boundary` is the region node in a
/// re-parsed fragment DOM (`serialize_patch` output, inherited context
/// materialized); it is laid AS a fragment root at `content_width` (the existing
/// `Region.width` scrollport), then composited by the same `paint_region` the
/// full render uses — so the buffer is consistent with a full relayout. Returns
/// `(buffer rows, nested carousels, nested scroll-clip clientHeights)`; the app
/// swaps these into the live `Region`. (No row-cache memo in v1 — correctness
/// over the reuse optimization; the region is small.)
pub fn lay_region_fragment(
    dom: &Dom,
    base: &Url,
    content_width: usize,
    viewport: TerminalViewport,
    controls: &ControlMap,
    images: &ImageSizes,
    boundary: NodeId,
) -> terminal::RegionBuffer {
    let _cells = crate::text::cell_metrics_scope(viewport.cell_metrics());
    let cols = content_width.max(1);
    let cell_w = viewport.cell_width;
    let cell_h = viewport.cell_height;
    let vp = Vp {
        w: cols as f32 * cell_w,
        h: viewport.rows as f32 * cell_h,
    };
    let Some(root) = tree::build_at(dom, base, controls, &[], vp, boundary) else {
        return (Vec::new(), Vec::new(), Vec::new());
    };
    let flow = Flow {
        dom,
        base,
        forms: &[],
        images,
        vp,
        reuse: false,
        imemo: Default::default(),
        grid_tracks: Default::default(),
        subgrid_rows: Default::default(),
        subgrid_columns: Default::default(),
        marker_line: Default::default(),
    };
    let (mut frag, _flow_bottom, _anchors, _fixed, _top_layer) = flow.layout(&root);
    terminal::region_buffer(dom, base, controls, &mut frag, cell_w, cell_h)
}

/// The page-level media affordance: a page that declares itself a video page
/// (Open Graph `og:video` — `page_declares_video`) but mounts NO
/// `<video>`/`<audio>` element still gets a "play in mpv" representation,
/// because yt-dlp can resolve the page itself (the Twitch watch-page fix —
/// the player never mounts without MSE). The page's og:image preview IS the
/// link once decoded; the text affordance stands in until then.
fn page_media_fallback(model: &terminal::TerminalPaintModel, cols: usize, rows: &mut Vec<Row>) {
    use crate::layout2::{Emphasis, Item, ItemKind, NO_NODE, display_width};
    let Some((target, poster)) = model.page_media() else {
        return;
    };
    let link = Some(target.clone());
    let item = match poster {
        Some((url, iw, ih)) => {
            let w = (*iw as usize).min(cols).max(1) as u16;
            let h = (*ih * f32::from(w) / *iw).max(1.0) as u16;
            Item {
                col: 0,
                width: w,
                height: h,
                text: String::new(),
                kind: ItemKind::Image,
                image: Some(url.clone()),
                emph: Emphasis::default(),
                node: NO_NODE,
                link,
                crop: false,
                pixelated: false,
                invisible: false,
                terminal_band: None,
                image_clip: None,
            }
        }
        None => Item {
            col: 0,
            width: display_width("▶ Watch in mpv") as u16,
            height: 1,
            text: String::from("▶ Watch in mpv"),
            kind: ItemKind::Link,
            image: None,
            emph: Emphasis::default(),
            node: NO_NODE,
            link,
            crop: false,
            pixelated: false,
            invisible: false,
            terminal_band: None,
            image_clip: None,
        },
    };
    let extra = usize::from(item.height.max(1)) - 1;
    rows.push(Row {
        items: vec![item],
        hits: Vec::new(),
    });
    for _ in 0..extra {
        rows.push(Row::default());
    }
}

#[cfg(test)]
mod tests {
    include!("servo_regressions.rs");
    use super::*;
    use crate::layout2::{Item, ItemKind, display_width};

    #[test]
    fn content_visibility_hidden_keeps_principal_boxes_but_skips_paint_and_hits() {
        use crate::render::{DisplayCommand, PaintBrush, PaintColor};

        let mut dom = Dom::parse_document(
            r#"<!doctype html><style>
                  body { margin:0 }
                  #host, #object { display:block; content-visibility:hidden;
                     width:68px;height:32px;background:#24ac7e }
                  #child { display:block;width:44px;height:22px;visibility:visible }
                  #escape, #host::after { position:fixed;z-index:8;inset:0;
                     background:#f21d43 }
                  #host::after { content:'GENERATED' }
                </style>
                <button id=host>DIRECT<span id=child tabindex=0>DESCENDANT</span>
                    <span id=escape>ESCAPED</span></button>
                <svg id=object width=68 height=32 viewBox='0 0 68 32'>
                    <rect width=68 height=32 fill='#cc3388'/></svg>
                <a href='/one' id=shown>VISIBLE</a>"#,
        );
        let base = Url::parse("https://example.test/").unwrap();
        let (forms, controls) = crate::http::extract_forms_arena(&dom, &base, None);
        let layout = lay_out_graphical(
            &dom,
            &base,
            Viewport::new(320.0, 200.0),
            &forms,
            &controls,
            &Default::default(),
        );
        let [host, object, child, escape, shown] =
            ["host", "object", "child", "escape", "shown"].map(|id| dom.get_by_id(id).unwrap());
        assert!(dom.skips_contents(host));
        assert!(dom.skips_contents(object));
        assert!(layout.boxes[&host].width >= 68.0);
        assert_eq!(
            layout.boxes[&child].width, 44.0,
            "explicit geometry remains available"
        );
        let commands = layout
            .paint
            .primitives
            .iter()
            .chain(&layout.paint.fixed_primitives);
        let commands = commands.collect::<Vec<_>>();
        assert_eq!(
            commands
                .iter()
                .filter(|command| matches!(
                    command,
                    DisplayCommand::Fill {
                        brush: PaintBrush::Solid(PaintColor::Rgba(36, 172, 126, 255)),
                        ..
                    } | DisplayCommand::FillRect {
                        color: PaintColor::Rgba(36, 172, 126, 255),
                        ..
                    }
                ))
                .count(),
            2
        );
        assert!(!commands.iter().any(|command| matches!(command,
            DisplayCommand::Image { node, .. } if *node == object)));
        let glyphs = commands
            .iter()
            .filter_map(|command| match command {
                DisplayCommand::GlyphRun { shaped, .. } => Some(shaped.text.as_str()),
                _ => None,
            })
            .collect::<String>();
        assert_eq!(glyphs, "VISIBLE");
        assert!(commands.iter().any(|command| matches!(command,
            DisplayCommand::HitRegion(region) if region.node == host)));
        assert!(!commands.iter().any(|command| matches!(command,
            DisplayCommand::HitRegion(region) if region.node == child || region.node == escape)));
        assert_eq!(dom.sequential_focus_order(&layout.boxes), [host, shown]);
        let semantics = crate::accessibility::SemanticTree::for_document(
            &dom,
            &layout.boxes,
            &forms,
            &controls,
            None,
        );
        let host_semantics = semantics
            .nodes
            .iter()
            .find(|node| node.dom_node == Some(host))
            .unwrap();
        assert!(host_semantics.name.is_empty());
        assert!(
            !semantics
                .nodes
                .iter()
                .any(|node| node.dom_node == Some(child))
        );

        let terminal = lay_out_document(
            &dom,
            &base,
            TerminalViewport::new(40, 12, 8.0, 16.0),
            &forms,
            &controls,
            &Default::default(),
            &Default::default(),
        );
        let text = terminal
            .rows
            .iter()
            .chain(terminal.fixed.iter().flat_map(|item| &item.rows))
            .flat_map(|row| &row.items)
            .map(|item| item.text.as_str())
            .collect::<String>();
        assert!(text.contains("VISIBLE"), "{text:?}");
        for hidden in ["DIRECT", "DESCENDANT", "ESCAPED", "GENERATED"] {
            assert!(!text.contains(hidden), "{text:?}");
        }

        dom.set_attr(host, "style", "content-visibility:visible");
        let revealed = lay_out_graphical(
            &dom,
            &base,
            Viewport::new(320.0, 200.0),
            &forms,
            &controls,
            &Default::default(),
        );
        assert!(
            revealed
                .paint
                .primitives
                .iter()
                .any(|command| matches!(command,
            DisplayCommand::HitRegion(region) if region.node == child))
        );
    }

    #[test]
    fn content_visibility_hidden_ancestor_omits_top_layer_boxes() {
        let mut dom = Dom::parse_document(
            "<!doctype html><section style='content-visibility:hidden'>\
             <dialog id=dialog open>TOP LAYER</dialog></section>",
        );
        let dialog = dom.get_by_id("dialog").unwrap();
        dom.set_dialog_modal(dialog, true);
        let layout = lay_out_graphical(
            &dom,
            &Url::parse("https://example.test/").unwrap(),
            Viewport::new(320.0, 200.0),
            &[],
            &Default::default(),
            &Default::default(),
        );
        assert!(!layout.boxes.contains_key(&dialog));
        assert!(layout.paint.top_layer.is_empty());
    }

    #[test]
    fn content_visibility_hidden_on_pseudo_keeps_its_surface() {
        use crate::render::{DisplayCommand, PaintBrush, PaintColor};

        let dom = Dom::parse_document(
            r#"<!doctype html><style>
                #host::before { display:inline-block; content:'GENERATED';
                  width:64px;height:30px;content-visibility:hidden;background:#24ac7e }
                </style><p id=host>VISIBLE</p>"#,
        );
        let base = Url::parse("https://example.test/").unwrap();
        let layout = lay_out_graphical(
            &dom,
            &base,
            Viewport::new(320.0, 200.0),
            &[],
            &Default::default(),
            &Default::default(),
        );
        assert!(layout.paint.primitives.iter().any(|command| matches!(
            command,
            DisplayCommand::Fill {
                brush: PaintBrush::Solid(PaintColor::Rgba(36, 172, 126, 255)),
                ..
            } | DisplayCommand::FillRect {
                color: PaintColor::Rgba(36, 172, 126, 255),
                ..
            }
        )));
        let painted = layout
            .paint
            .primitives
            .iter()
            .filter_map(|command| match command {
                DisplayCommand::GlyphRun { shaped, .. } => Some(shaped.text.as_str()),
                _ => None,
            })
            .collect::<String>();
        assert_eq!(painted, "VISIBLE");

        let terminal = lay_out_document(
            &dom,
            &base,
            TerminalViewport::new(40, 12, 8.0, 16.0),
            &[],
            &Default::default(),
            &Default::default(),
            &Default::default(),
        );
        let text = terminal
            .rows
            .iter()
            .flat_map(|row| &row.items)
            .map(|item| item.text.as_str())
            .collect::<String>();
        assert!(text.contains("VISIBLE"), "{text:?}");
        assert!(!text.contains("GENERATED"), "{text:?}");
    }

    #[test]
    fn overflow_clip_axes_match_shorthand_and_longhand_reads() {
        // CSS Overflow 3 #overflow-control: the positioned pass reads each
        // fragment's resolved axes once. They must classify pure clips and
        // scroll containers exactly as reading the `overflow` serialization
        // and then each longhand did.
        let values = [
            None,
            Some("visible"),
            Some("hidden"),
            Some("clip"),
            Some("auto"),
            Some("scroll"),
            Some("overlay"),
        ];
        let mut styles = Vec::new();
        for x in values {
            for y in values {
                styles.push(
                    x.map(|x| format!("overflow-x:{x};")).unwrap_or_default()
                        + &y.map(|y| format!("overflow-y:{y};")).unwrap_or_default(),
                );
            }
        }
        styles.extend(
            [
                "overflow:hidden",
                "overflow:clip auto",
                "overflow:auto visible",
            ]
            .map(String::from),
        );
        let html: String = styles
            .iter()
            .enumerate()
            .map(|(index, style)| format!("<div id=d{index} style='{style}'></div>"))
            .collect();
        let dom = Dom::parse_document(&html);
        for (index, style) in styles.iter().enumerate() {
            let node = dom.get_by_id(&format!("d{index}")).unwrap();
            let clips =
                |v: Option<String>| matches!(v.as_deref().map(str::trim), Some("hidden" | "clip"));
            let (sx, sy) = match dom.computed_value_resolved(node, "overflow") {
                Some(shorthand) => {
                    let mut tokens = shorthand.split_whitespace();
                    let x = tokens.next().map(str::to_string);
                    let y = tokens.next().map(str::to_string).or_else(|| x.clone());
                    (x, y)
                }
                None => (None, None),
            };
            let read = (
                clips(dom.computed_value_resolved(node, "overflow-x").or(sx)),
                clips(dom.computed_value_resolved(node, "overflow-y").or(sy)),
            );
            let axes = dom.overflow_axes(node);
            let pure_clip = |axis| matches!(axis, Overflow::Hidden | Overflow::Clip);
            assert_eq!(read, (pure_clip(axes[0]), pure_clip(axes[1])), "{style}");
            assert_eq!(
                dom.is_scroll_container(node) || dom.is_hscroll_container(node),
                axes.iter().any(|axis| axis.user_scrollable()),
                "{style}"
            );
        }
    }

    fn lay(html: &str, cols: usize) -> Output {
        lay_images(html, cols, &HashMap::new())
    }

    fn lay_graphical(html: &str, width: f32, images: &ImageSizes) -> GraphicalLayout {
        let dom = Dom::parse_document(html);
        let base = Url::parse("http://e.com/").unwrap();
        let (forms, controls) = crate::http::extract_forms_arena(&dom, &base, None);
        lay_out_graphical(
            &dom,
            &base,
            Viewport::new(width, 600.0),
            &forms,
            &controls,
            images,
        )
    }

    fn graphical_text<'a>(layout: &'a GraphicalLayout, needle: &str) -> (f32, f32, &'a str) {
        let mut transforms = vec![crate::render::Affine2d::IDENTITY];
        for primitive in &layout.paint.primitives {
            match primitive {
                crate::render::Primitive::PushTransform(transform) => {
                    transforms.push(transforms.last().unwrap().then(*transform));
                }
                crate::render::Primitive::PopTransform => {
                    transforms.pop();
                }
                crate::render::Primitive::GlyphRun { origin, shaped, .. }
                    if shaped.text.contains(needle) =>
                {
                    let origin = transforms.last().unwrap().map_point(*origin);
                    return (origin.x, origin.y, shaped.text.as_str());
                }
                _ => {}
            }
        }
        panic!("graphical glyph run containing {needle:?} not found")
    }

    fn terminal_text(out: &Output) -> String {
        out.rows
            .iter()
            .flat_map(|row| row.items.iter())
            .map(|item| item.text.as_str())
            .collect()
    }

    #[test]
    fn terminal_gauge_shows_value_direction_thresholds_and_indeterminate_state() {
        let out = lay_with_cells(
            r#"<!doctype html><style>
           progress,meter{width:80px;height:16px;display:block}
           #vert{width:10px;height:64px;writing-mode:vertical-lr}
           </style><progress value=.25>FALLBACK</progress><progress value=.25 dir=rtl></progress>
           <progress></progress>
           <meter value=.5 low=.6 optimum=.7></meter>
           <meter value=.5 low=.6 high=.8 optimum=.9></meter>
           <progress id=vert dir=rtl value=.5></progress>"#,
            80,
            10.,
            16.,
        );
        let text = terminal_text(&out);
        assert!(!text.contains("FALLBACK"), "{text}");
        for pattern in ["██░░░░░░", "░░░░░░██", "◆ ◆ ◆ ◆", "▓▓▓▓░░░░", "▒▒▒▒░░░░"]
        {
            assert!(text.contains(pattern), "{pattern} missing from {text:?}");
        }
        assert!(text.ends_with("░░██"), "{text:?}");
        assert!(
            !out.rows
                .iter()
                .flat_map(|row| &row.items)
                .any(|item| matches!(item.kind, ItemKind::Range(_)))
        );
    }

    #[test]
    fn terminal_image_map_keeps_the_legend_and_associated_links() {
        let out = lay(
            r##"<img alt="Campus" usemap="#floors" src="floor.png" width=40 height=20>
        <map name=floors>
           <area href=/north alt=""><area href=/north alt="North entrance">
           <area alt=Dead><area href=/south alt=South><area href=/help>
           <p>Visible legend</p>
        </map>"##,
            40,
        );
        let text = terminal_text(&out);
        assert!(text.contains("Visible legend"), "{text}");
        assert!(text.contains("CampusNorth entranceSouth/help"), "{text}");
        let links: Vec<_> = out
            .rows
            .iter()
            .flat_map(|row| &row.items)
            .filter(|item| item.is_interactive())
            .map(|item| item.text.as_str())
            .collect();
        assert_eq!(links, ["North entrance", "South", "/help"]);
    }

    #[test]
    fn terminal_image_occlusion_keeps_later_menu_and_source_pixels() {
        use ratatui::{
            buffer::Buffer,
            layout::{Rect, Size},
            widgets::Widget,
        };
        use ratatui_image::{picker::Picker, sliced::SlicedImage};
        let html = r#"<body style="margin:0"><img src="background.png" style="display:block;width:160px;height:160px">
            <div style="position:absolute;left:32px;top:32px;width:80px;height:64px;background:white;z-index:2">Menu</div>"#;
        let images = HashMap::from([("http://e.com/background.png".into(), (160, 160))]);
        let output = lay_images(html, 24, &images);
        assert!(terminal_text(&output).contains("Menu"));
        let pieces: Vec<_> = output
            .rows
            .iter()
            .enumerate()
            .flat_map(|(row, line)| {
                line.items
                    .iter()
                    .filter(|item| item.image.is_some())
                    .map(move |item| (row, item))
            })
            .collect();
        assert!(pieces.len() > 1, "a partly covered image must be sliced");
        let mut coverage = [false; 20 * 10];
        let picker = Picker::halfblocks();
        let font = picker.font_size();
        let pixels = image::RgbaImage::from_fn(
            20 * u32::from(font.width),
            10 * u32::from(font.height),
            |x, y| {
                image::Rgba([
                    (x / u32::from(font.width) * 10) as u8,
                    (y / u32::from(font.height) * 20) as u8,
                    80,
                    255,
                ])
            },
        );
        let mut png = Vec::new();
        image::DynamicImage::ImageRgba8(pixels)
            .write_to(&mut std::io::Cursor::new(&mut png), image::ImageFormat::Png)
            .unwrap();
        let area = Rect::new(0, 0, 24, 12);
        let mut expected = Buffer::empty(area);
        let (full, _) = crate::img::encode_sliced_bytes(
            &picker,
            &png,
            Size::new(20, 10),
            false,
            true,
            None,
            None,
        )
        .unwrap();
        SlicedImage::new(&full, (0, 0).into()).render(area, &mut expected);
        let mut actual = Buffer::empty(area);
        for row in 2..6 {
            for col in 4..14 {
                actual[(col, row)].set_symbol("M");
            }
        }
        for (row, item) in pieces {
            let clip = item.image_clip.expect("source rectangle");
            assert_eq!((clip.source_width, clip.source_height), (20, 10));
            for y in row..row + usize::from(item.height) {
                for x in usize::from(item.col)..usize::from(item.col + item.width) {
                    assert!(
                        !(2..6).contains(&y) || !(4..14).contains(&x),
                        "image covered menu at {x},{y}"
                    );
                    assert!(!coverage[y * 20 + x], "overlapping image slices");
                    coverage[y * 20 + x] = true;
                }
            }
            let (proto, _) = crate::img::encode_sliced_bytes(
                &picker,
                &png,
                Size::new(item.width, item.height),
                false,
                true,
                None,
                Some(clip),
            )
            .unwrap();
            SlicedImage::new(&proto, (item.col as i16, row as i16).into())
                .render(area, &mut actual);
        }
        for y in 0..10u16 {
            for x in 0..20u16 {
                if (2..6).contains(&y) && (4..14).contains(&x) {
                    assert_eq!(actual[(x, y)].symbol(), "M");
                } else {
                    assert!(coverage[usize::from(y) * 20 + usize::from(x)]);
                    assert_eq!(actual[(x, y)].symbol(), expected[(x, y)].symbol());
                    // Half-block encoding filters at each crop's boundary;
                    // allow that small rounding change, but not a shifted
                    // source column (10 red levels) or row (20 green levels).
                    for (actual, expected) in [
                        (actual[(x, y)].fg, expected[(x, y)].fg),
                        (actual[(x, y)].bg, expected[(x, y)].bg),
                    ] {
                        match (actual, expected) {
                            (
                                ratatui::style::Color::Rgb(r, g, b),
                                ratatui::style::Color::Rgb(er, eg, eb),
                            ) => assert!(
                                r.abs_diff(er) <= 3 && g.abs_diff(eg) <= 3 && b.abs_diff(eb) <= 3,
                                "source pixels shifted at {x},{y}: {actual:?} vs {expected:?}"
                            ),
                            _ => assert_eq!(actual, expected),
                        }
                    }
                }
            }
        }
    }

    #[test]
    fn white_space_modes_preserve_separators_and_override_shorthands_in_order() {
        let layout = lay_graphical(
            "<body style='margin:0;font:16px monospace'><div style='white-space:preserve-spaces nowrap'>a\tb\nc</div></body>",
            300.,
            &HashMap::new(),
        );
        let (_, _, text) = graphical_text(&layout, "a");
        assert_eq!(text, "a b c");
        let layout = lay_graphical(
            "<body style='margin:0;font:16px monospace'><div style='width:20px;white-space:preserve-breaks nowrap'>abc def\nxyz uvw</div></body>",
            300.,
            &HashMap::new(),
        );
        let a = graphical_text(&layout, "abc");
        let b = graphical_text(&layout, "xyz");
        assert!(b.1 > a.1);
        assert!(a.2.contains("def") && b.2.contains("uvw"));
        let layout = lay_graphical(
            "<body style='margin:0;font:16px monospace'><div style='width:2ch;white-space:break-spaces'>a  b</div></body>",
            300.,
            &HashMap::new(),
        );
        let runs: Vec<_> = layout
            .paint
            .primitives
            .iter()
            .filter_map(|p| {
                if let crate::render::Primitive::GlyphRun { origin, shaped, .. } = p {
                    Some((origin.y, shaped.text.clone()))
                } else {
                    None
                }
            })
            .collect();
        assert!(runs.iter().any(|(_, text)| text == "a "), "{runs:?}");
        assert!(runs.iter().any(|(_, text)| text == " b"), "{runs:?}");
        let dom = Dom::parse_document(
            "<p id=x style='white-space-collapse:preserve;white-space:normal'></p>",
        );
        assert_eq!(
            dom.computed_value_resolved(dom.get_by_id("x").unwrap(), "white-space-collapse")
                .as_deref(),
            Some("collapse")
        );
    }

    #[test]
    fn fit_content_function_respects_argument_across_formatting_contexts() {
        for display in ["block", "inline-block", "flex", "grid"] {
            let html = format!(
                "<body style='margin:0;font:16px monospace'><div id=fit style='display:{display};width:fit-content(120px);padding:10px;box-sizing:border-box'>word word word word word word word</div></body>"
            );
            let dom = Dom::parse_document(&html);
            let base = Url::parse("http://e.com/").unwrap();
            let (forms, controls) = crate::http::extract_forms_arena(&dom, &base, None);
            let layout = lay_out_graphical(
                &dom,
                &base,
                Viewport::new(400., 600.),
                &forms,
                &controls,
                &HashMap::new(),
            );
            let rect = layout.boxes.get(&dom.get_by_id("fit").unwrap()).unwrap();
            assert!((rect.width - 120.).abs() < 0.1, "{display}: {rect:?}");
        }
    }

    #[test]
    fn generated_pseudo_metrics_and_hidden_geometry_follow_css() {
        let hidden = lay_graphical(
            "<style>body{margin:0} p{margin:0} p::before{content:'reserve';display:inline-block;width:80px;height:40px;visibility:hidden}</style><p>visible</p>",
            300.,
            &HashMap::new(),
        );
        let (x, _, _) = graphical_text(&hidden, "visible");
        assert!(x >= 80., "hidden pseudo retains its box: {x}");
        assert!(!hidden.paint.primitives.iter().any(|p|matches!(p,crate::render::Primitive::GlyphRun{shaped,..} if shaped.text.contains("reserve"))));
        let small = lay_graphical(
            "<style>body{margin:0;font-size:10px} p::before{content:'XX';font-size:10px}</style><p>after</p>",
            300.,
            &HashMap::new(),
        );
        let large = lay_graphical(
            "<style>body{margin:0;font-size:10px} p::before{content:'XX';font-size:30px}</style><p>after</p>",
            300.,
            &HashMap::new(),
        );
        assert!(graphical_text(&large, "after").0 > graphical_text(&small, "after").0 * 2.5);
    }

    #[test]
    fn long_preserved_text_keeps_indent_tabs_breaks_and_terminal_content() {
        let text = "alpha beta gamma delta ".repeat(30);
        for mode in ["pre-wrap", "break-spaces"] {
            let html = format!(
                "<body style='margin:0'><div style='white-space:{mode};font:16px monospace;line-height:24px;text-indent:40px'>{text}\nend\tTAB</div></body>"
            );
            let layout = lay_graphical(&html, 320.0, &HashMap::new());
            let runs: Vec<_> = layout
                .paint
                .primitives
                .iter()
                .filter_map(|primitive| {
                    if let crate::render::Primitive::GlyphRun { origin, shaped, .. } = primitive {
                        Some((origin, shaped))
                    } else {
                        None
                    }
                })
                .collect();
            assert!(runs.len() > 10);
            assert!((runs[0].0.x - 40.0).abs() < 0.01);
            assert!(runs.iter().skip(1).any(|(origin, _)| origin.x.abs() < 0.01));
            assert!(runs.iter().all(|(_, shaped)| shaped.baseline < 30.0));
            let tab = graphical_text(&layout, "TAB");
            let end = graphical_text(&layout, "end");
            assert!((tab.1 - end.1).abs() < 0.01);
            assert!(tab.0 > end.0 + 30.0);
            // Terminal text pieces store their column positions separately;
            // a tab is a gap between pieces, not a literal character in them.
            let output = lay(&html, 40);
            let terminal = output
                .rows
                .iter()
                .flat_map(|row| &row.items)
                .map(|item| item.text.as_str())
                .collect::<Vec<_>>()
                .join(" ");
            let actual: Vec<_> = terminal.split_whitespace().collect();
            let expected = format!("{text} end TAB");
            assert_eq!(
                actual,
                expected.split_whitespace().collect::<Vec<_>>(),
                "{mode}"
            );
        }
    }

    #[test]
    fn long_preserved_text_rechecks_float_bands() {
        let text = "alpha beta gamma delta ".repeat(20);
        let html = format!(
            "<body style='margin:0'><div style='float:left;width:80px;height:96px'></div><div style='white-space:pre-wrap;font:16px monospace;line-height:24px'>{text}</div></body>"
        );
        let layout = lay_graphical(&html, 320.0, &HashMap::new());
        let origins: Vec<_> = layout
            .paint
            .primitives
            .iter()
            .filter_map(|primitive| {
                if let crate::render::Primitive::GlyphRun { origin, shaped, .. } = primitive {
                    (!shaped.text.is_empty()).then_some(origin)
                } else {
                    None
                }
            })
            .collect();
        assert!((origins[0].x - 80.0).abs() < 0.01);
        assert!(
            origins
                .iter()
                .any(|origin| origin.y >= 96.0 && origin.x.abs() < 0.01)
        );
    }

    #[test]
    fn fixed_keyframe_animation_is_retained_for_scene_sampling() {
        let layout = lay_graphical(
            "<style>
               @keyframes fall { from { top:-10% } to { top:100% } }
               @keyframes shake { 0%,100% { transform:translateX(0) }
                                  50% { transform:translateX(80px) } }
               #snow { position:fixed; top:-10%; z-index:9;
                       animation-name:fall,shake;
                       animation-duration:10s,3s;
                       animation-timing-function:linear,ease-in-out;
                       animation-iteration-count:infinite,infinite }
             </style><div id=snow>snow</div>",
            800.0,
            &ImageSizes::new(),
        );
        let scope = layout
            .paint
            .primitives
            .iter()
            .find_map(|command| match command {
                crate::render::DisplayCommand::BeginCssAnimation(scope) => Some(scope),
                _ => None,
            })
            .expect("animated fixed element has a scene-sampled scope");
        assert_eq!(scope.animations.len(), 2);
        assert_eq!(scope.animations[0].position[0].value.y, 0.0);
        assert_eq!(scope.animations[0].position[1].value.y, 660.0);
        assert_eq!(
            scope.animations[1].transform[1].steps,
            [crate::render::TransformStep::Translate(80.0, 0.0)]
        );
        assert!(layout.paint.has_css_animations());
    }

    #[test]
    fn hscroll_strip_escapes_an_overflow_hidden_ancestor_clip() {
        // A `<pre overflow-x:auto>` code line nested inside an `overflow:hidden`
        // ancestor (a locked model-card / app-shell column — HuggingFace) must
        // pull its FULL line into the carousel buffer, not the ancestor's
        // clipped slice. The ancestor's clip escape (`resolve_oof`) fired only
        // for vertical scroll containers, so a horizontal-only scroller had its
        // long lines truncated to the ancestor's right edge at composite time —
        // the tail was never in the buffer and the strip "cut off" mid-band no
        // matter how far you scrolled.
        let line = "ABCDEFGHIJKLMNOPQRSTUVWXYZ0123456789abcdefghijklmnopqrstuvwxyz"; // 62
        let html = format!(
            "<div style=\"width:20ch;overflow:hidden\">\
             <pre style=\"overflow-x:auto;white-space:pre;font:16px sans-serif\"><code style=\"font:inherit\">{line}</code></pre></div>"
        );
        let out = lay(&html, 40);
        assert_eq!(out.carousels.len(), 1, "the pre is a horizontal strip");
        // The line item lives in the strip rows; its full width must survive
        // (not be truncated to the 20-cell ancestor clip).
        let widest = out
            .rows
            .iter()
            .flat_map(|r| &r.items)
            .filter(|it| it.text.starts_with("ABC"))
            .map(|it| it.width)
            .max()
            .unwrap_or(0);
        assert_eq!(
            widest,
            line.chars().count() as u16,
            "the full code line is in the buffer, not clipped to the ancestor"
        );
        // And it scrolls to reveal the tail: at a large offset the window shows
        // the end of the line, filling the band.
        let mut cars = out.carousels.clone();
        let band = cars[0].right - cars[0].left;
        cars[0].offset = cars[0].width.saturating_sub(band); // max offset
        let long_row = out
            .rows
            .iter()
            .position(|r| r.items.iter().any(|it| it.text.starts_with("ABC")))
            .unwrap();
        let vc = crate::layout2::visual_columns(&out.rows[long_row], &cars, long_row);
        let (i, _, w, cut) = vc[0];
        let vis = crate::layout2::slice_display(&out.rows[long_row].items[i].text, cut, w as usize);
        assert!(
            vis.ends_with("xyz"),
            "scrolled to the end, the strip shows the line's tail: {vis:?}"
        );
    }

    fn lay_images(html: &str, cols: usize, images: &ImageSizes) -> Output {
        lay_full(html, cols, images, &HashMap::new())
    }

    fn lay_with_cells(html: &str, cols: usize, cell_width: f32, cell_height: f32) -> Output {
        let html = html.to_string();
        std::thread::Builder::new()
            .stack_size(32 << 20)
            .spawn(move || {
                let dom = Dom::parse_document(&html);
                let base = Url::parse("http://e.com/").unwrap();
                lay_out_document(
                    &dom,
                    &base,
                    TerminalViewport::new(cols, 24, cell_width, cell_height),
                    &[],
                    &HashMap::new(),
                    &HashMap::new(),
                    &HashMap::new(),
                )
            })
            .unwrap()
            .join()
            .unwrap()
    }

    /// Lay out with an explicit `has_alpha` map, to exercise the P8 overlap
    /// compositor (which groups only overlaps where an upper image is transparent).
    fn lay_full(
        html: &str,
        cols: usize,
        images: &ImageSizes,
        alpha: &HashMap<String, bool>,
    ) -> Output {
        // Run on a big stack like the app does (layout is on the 64MB `trust-js`
        // thread in production): a pathologically deep box tree (the 40-nested-
        // tables stress test) exceeds a 2MB cargo-test thread otherwise.
        let (html, images, alpha) = (html.to_string(), images.clone(), alpha.clone());
        std::thread::Builder::new()
            .stack_size(32 << 20)
            .spawn(move || {
                let dom = Dom::parse_document(&html);
                let base = Url::parse("http://e.com/").unwrap();
                lay_out_document(
                    &dom,
                    &base,
                    TerminalViewport::new(cols, 24, 8.0, 16.0),
                    &[],
                    &HashMap::new(),
                    &images,
                    &alpha,
                )
            })
            .unwrap()
            .join()
            .unwrap()
    }

    /// A row's text with items placed at their columns (gaps = spaces).
    fn row_text(row: &Row) -> String {
        let mut out = String::new();
        let mut col = 0usize;
        for it in &row.items {
            while col < it.col as usize {
                out.push(' ');
                col += 1;
            }
            out.push_str(&it.text);
            col = it.col as usize + display_width(&it.text);
        }
        out
    }

    fn find<'a>(out: &'a Output, text: &str) -> (usize, &'a Item) {
        for (r, row) in out.rows.iter().enumerate() {
            for it in &row.items {
                if it.text.contains(text) {
                    return (r, it);
                }
            }
        }
        panic!("item containing {text:?} not found");
    }

    /// No painted item anywhere contains `text` (clipped away entirely).
    fn absent(out: &Output, text: &str) -> bool {
        !out.rows
            .iter()
            .any(|r| r.items.iter().any(|i| i.text.contains(text)))
    }

    #[test]
    fn float_run_max_content_sums_into_shrink_to_fit() {
        // §10.3.5/css-sizing-3: at max-content no soft breaks are taken, so a
        // run of block floats measures as the SUM of their margin boxes — a
        // shrink-to-fit abspos container (Steam's #global_header nav) must
        // come out wide enough to hold the whole float bar on one shelf, not
        // shrink to the widest single item and wrap every float below.
        let out = lay(
            r#"<body style="margin:0"><div style="position:absolute;left:200px;font:18px Arial,sans-serif">
                <a style="display:block;float:inline-start;padding:45px 7px 7px;position:relative">STORE</a>
                <a style="display:block;float:inline-start;padding:45px 7px 7px;position:relative">COMMUNITY</a>
                <a style="display:block;float:inline-start;padding:45px 7px 7px;position:relative">ABOUT</a>
                <a style="display:block;float:inline-start;padding:45px 7px 7px;position:relative">SUPPORT</a>
               </div></body>"#,
            120,
        );
        let (rs, s) = find(&out, "STORE");
        let (rc, _) = find(&out, "COMMUNITY");
        let (ra, _) = find(&out, "ABOUT");
        let (rp, _) = find(&out, "SUPPORT");
        assert_eq!((rs, rc, ra, rp), (rs, rs, rs, rs), "floats pack one shelf");
        assert_eq!(s.col, 26, "left:200px = col 25, + the float's 7px padding");
        // A clear starts a new shelf: the cleared float drops below and the
        // shelves compete by max.
        let out = lay(
            r#"<body style="margin:0"><div style="position:absolute;left:0">
                <a style="display:block;float:left">AAAA</a>
                <a style="display:block;float:left;clear:left">BB</a>
               </div></body>"#,
            240,
        );
        let (ra, _) = find(&out, "AAAA");
        let (rb, _) = find(&out, "BB");
        assert!(rb > ra, "the cleared float takes its own shelf");
    }

    #[test]
    fn nested_shrink_to_fit_float_keeps_spaced_label_on_one_line() {
        // CSS 2.2 §10.3.5: an auto-width float uses the shrink-to-fit
        // formula. Under its max-content constraint, the two inner floats and
        // every soft-wrappable word in them must be formatted without taking
        // soft line breaks. Repeated f32 addition/subtraction at the nested
        // intrinsic boundaries must not manufacture an infinitesimal deficit.
        let html = r#"<body id="body" style="margin:0;font-size:15px;font-family:-apple-system,system-ui,blinkmacsystemfont,'Segoe UI',roboto,oxygen,ubuntu,'Helvetica Neue',arial,sans-serif;font-weight:300;line-height:1.5">
                <nav style="height:40px">
                  <ul id="float-set" data-trust-clearfix style="float:right;margin:0;padding:0">
                    <li id="label-item" style="float:left;margin:0">
                      <a id="label" style="display:inline-block;padding:8px 12px;box-sizing:border-box">Sign In</a>
                    </li>
                    <li id="fixed-item" style="float:left;margin:0">
                      <span style="display:inline-block;min-width:42px;padding:8px 12px;box-sizing:border-box"></span>
                    </li>
                  </ul>
                </nav>
               </body>"#;
        let out = lay(html, 120);
        let (sign_row, _) = find(&out, "Sign");
        let (in_row, _) = find(&out, "In");
        let dom = Dom::parse_document(html);
        let base = Url::parse("http://e.com/").unwrap();
        let graphical = lay_out_graphical(
            &dom,
            &base,
            Viewport::new(960.0, 600.0),
            &[],
            &HashMap::new(),
            &HashMap::new(),
        );
        let label = graphical.boxes[&dom.get_by_id("label").unwrap()];
        assert_eq!(in_row, sign_row, "the spaced label must not soft-wrap");
        assert!(
            (label.height - 38.5).abs() < 0.01,
            "one 22.5px line plus 16px padding, got {label:?}"
        );
    }

    #[test]
    fn real_subpixel_inline_deficit_still_soft_wraps() {
        // CSS Text 3 §5: numerical equality must not become a blanket overflow
        // allowance. This definite content box is genuinely 0.15px narrower
        // than the shaped label, so the space remains a soft-wrap opportunity.
        let html = r#"<body style="margin:0;font-size:15px;font-family:-apple-system,system-ui,blinkmacsystemfont,'Segoe UI',roboto,oxygen,ubuntu,'Helvetica Neue',arial,sans-serif;font-weight:300;line-height:1.5">
                 <div id="label" style="width:69px;padding:8px 12px;box-sizing:border-box">Sign In</div>
               </body>"#;
        let dom = Dom::parse_document(html);
        let graphical = lay_out_graphical(
            &dom,
            &Url::parse("http://e.com/").unwrap(),
            Viewport::new(960.0, 600.0),
            &[],
            &HashMap::new(),
            &HashMap::new(),
        );
        let label = graphical.boxes[&dom.get_by_id("label").unwrap()];
        assert!(
            (label.height - 61.0).abs() < 0.01,
            "two 22.5px lines plus 16px padding, got {label:?}"
        );
    }

    #[test]
    fn inline_atom_margins_take_line_space() {
        // §9.4.2/§10.8: an inline-level replaced box's margin edges occupy
        // real inline space — Steam's hero `<video margin-left:50%>` label
        // sits at mid-line, not col 0 (its margin was silently dropped).
        let out = lay(
            r#"<body style="margin:0"><div style="position:relative">
                <div style="position:absolute;width:100%;overflow:hidden;z-index:1">
                  <div style="display:block">
                    <video preload="none" style="max-height:450px;margin-left:50%">
                      <source src="v.webm" type="video/webm">
                    </video>
                  </div>
                </div>
               </div></body>"#,
            240,
        );
        let (_, v) = find(&out, "▶ Video");
        assert_eq!(v.col, 120, "margin-left:50% of 1920px = 960px = col 120");
    }

    #[test]
    fn css_inline_block_exports_last_normal_flow_baseline() {
        // CSS 2 §10.8.1: a visible-overflow inline-block exports its last
        // in-flow line, not its bottom edge or a floated/positioned child's line.
        for (extra, overflow) in [
            ("", "visible"),
            ("", "clip"),
            ("<i style='float:left'>FLOAT</i>", "visible"),
            ("<i style='position:absolute;top:200px'>ABS</i>", "visible"),
            ("<table><tr><td>TABLE</td></tr></table>", "visible"),
        ] {
            let layout = lay_graphical(
                &format!(
                    "<body style='margin:0;font:16px/24px monospace'><span style='display:inline-block;overflow:{overflow};padding:3px;margin-top:7px'>first<br>last{extra}</span>outside</body>"
                ),
                500.,
                &Default::default(),
            );
            let baseline = |text: &str| {
                layout
                    .paint
                    .primitives
                    .iter()
                    .find_map(|p| match p {
                        crate::render::Primitive::GlyphRun { origin, shaped, .. }
                            if shaped.text == text =>
                        {
                            Some(origin.y + shaped.baseline)
                        }
                        _ => None,
                    })
                    .unwrap()
            };
            assert!(
                (baseline("last") - baseline("outside")).abs() < 0.01,
                "{extra}"
            );
        }
        let layout = lay_graphical(
            "<body style='margin:0;font:16px/24px monospace'><span style='display:inline-block'><span style='display:inline-block'><span style='display:inline-block;vertical-align:top;width:100px;height:48px'></span></span></span></body>",
            500.,
            &Default::default(),
        );
        assert!((layout.paint.lines[0].rect.height - 48.).abs() < 0.01);
    }

    #[test]
    fn css_inline_block_hidden_overflow_exports_bottom_margin_edge() {
        let dom = Dom::parse_document(
            "<body style='margin:0;font:16px/24px monospace'><span id=box style='display:inline-block;overflow:hidden;margin-bottom:5px'>inside</span>outside</body>",
        );
        let layout = lay_out_graphical(
            &dom,
            &Url::parse("https://example.test/").unwrap(),
            Viewport::new(500., 300.),
            &[],
            &Default::default(),
            &Default::default(),
        );
        let bounds = layout.boxes[&dom.get_by_id("box").unwrap()];
        let baseline = layout
            .paint
            .primitives
            .iter()
            .find_map(|p| match p {
                crate::render::Primitive::GlyphRun { origin, shaped, .. }
                    if shaped.text == "outside" =>
                {
                    Some(origin.y + shaped.baseline)
                }
                _ => None,
            })
            .unwrap();
        assert!((f64::from(baseline) - bounds.top - bounds.height - 5.).abs() < 0.01);
    }

    #[test]
    fn inline_flex_and_grid_containers_align_by_their_first_baseline() {
        // CSS Inline 3 #baseline-source: inline flex and grid containers use
        // their first baseline set (CSS Flexbox 1 #flex-baselines, CSS Grid 1
        // #grid-baselines), not the bottom margin edge an inline-block
        // without lines falls back to. A 48px blog.google CTA button grew
        // its line box to 56px when its baseline sat on its bottom edge.
        let base = Url::parse("https://example.test/").unwrap();
        let geometry = |content: &str| {
            let dom = Dom::parse_document(&format!(
                "<body style='margin:0;font:18px/26px monospace'><div id=line>{content}outside</div>"
            ));
            let layout = lay_out_graphical(
                &dom,
                &base,
                Viewport::new(500., 300.),
                &[],
                &Default::default(),
                &Default::default(),
            );
            let line = layout.boxes[&dom.get_by_id("line").unwrap()];
            let container = layout.boxes[&dom.get_by_id("box").unwrap()];
            let outside = layout
                .paint
                .primitives
                .iter()
                .find_map(|p| match p {
                    crate::render::Primitive::GlyphRun { origin, shaped, .. }
                        if shaped.text == "outside" =>
                    {
                        Some(f64::from(origin.y + shaped.baseline))
                    }
                    _ => None,
                })
                .unwrap();
            (line.height, outside - container.top)
        };
        // A centred label's text line supplies the baseline.
        let (height, baseline) = geometry(
            "<span id=box style='display:inline-flex;align-items:center;height:48px'>\
             <span style='font:16px/24px monospace'>Newsletter</span></span>",
        );
        assert!((height - 48.).abs() < 0.01, "{height}");
        assert!(baseline > 12. && baseline < 36., "{baseline}");
        // Without lines, the first item's border-box bottom synthesizes it,
        // as does the startmost item of a column flexbox.
        for (content, expected) in [
            (
                "<span id=box style='display:inline-flex;padding:5px;height:60px;align-items:center'>\
                 <i style='display:block;width:20px;height:30px'></i></span>",
                50.,
            ),
            (
                "<span id=box style='display:inline-flex;flex-direction:column;padding:5px'>\
                 <i style='display:block;width:20px;height:30px'></i><span>b</span></span>",
                35.,
            ),
            (
                "<span id=box style='display:inline-grid;padding:5px'>\
                 <i style='display:block;width:20px;height:30px'></i></span>",
                35.,
            ),
        ] {
            let (_, baseline) = geometry(content);
            assert!((baseline - expected).abs() < 0.01, "{baseline} {content}");
        }
    }

    #[test]
    fn css_inline_nowrap_intrinsic_width_preserves_control_sizes() {
        // CSS 2 §10.3.7 + CSS Text nowrap: an intrinsic probe takes legal
        // breaks; it must not squeeze controls to the probe's available width.
        let base = Url::parse("https://example.test/").unwrap();
        for width in ["width:140px", ""] {
            let dom = Dom::parse_document(&format!(
                "<body style='margin:0'><div style='position:relative;width:60px'><div id=menu style='position:absolute;white-space:nowrap'><input id=a size=16 style='{width};border:0;padding:0'><input id=b size=17 style='{width};border:0;padding:0'></div></div></body>"
            ));
            let (forms, controls) = crate::http::extract_forms_arena(&dom, &base, None);
            let layout = lay_out_graphical(
                &dom,
                &base,
                Viewport::new(500., 300.),
                &forms,
                &controls,
                &Default::default(),
            );
            let bounds = |id| layout.boxes[&dom.get_by_id(id).unwrap()];
            let (menu, a, b) = (bounds("menu"), bounds("a"), bounds("b"));
            assert!(menu.width > 100., "{menu:?}");
            assert!(
                (menu.width - a.width - b.width).abs() < 0.01,
                "{width}: {menu:?}, {a:?}, {b:?}"
            );
        }
    }

    #[test]
    fn css_inline_float_exclusion_preserves_negative_margins_on_unfloated_side() {
        // CSS 2 §9.5 excludes actual float margin boxes. It does not erase
        // negative margins on the opposite side or below completed floats.
        for side in ["left", "right"] {
            for gap in [0, 80] {
                let dom = Dom::parse_document(&format!(
                    "<style>body{{margin:0}}#parent{{margin:0 40px}}#float{{float:{side};width:60px;height:40px}}#gap{{height:{gap}px}}#box{{overflow:hidden;margin-{}:-40px;padding-{}:40px;height:20px}}</style><div id=parent><div id=float></div><div id=gap></div><div id=box>x</div></div>",
                    if side == "right" { "left" } else { "right" },
                    if side == "right" { "left" } else { "right" }
                ));
                let layout = lay_out_graphical(
                    &dom,
                    &Url::parse("https://example.test/").unwrap(),
                    Viewport::new(400., 300.),
                    &[],
                    &Default::default(),
                    &Default::default(),
                );
                let b = layout.boxes[&dom.get_by_id("box").unwrap()];
                if side == "right" {
                    assert!(b.left.abs() < 0.01, "{side}/{gap}: {b:?}");
                } else {
                    assert!(
                        (b.left + b.width - 400.).abs() < 0.01,
                        "{side}/{gap}: {b:?}"
                    );
                }
            }
        }
    }

    #[test]
    fn negative_inline_margins_position_controls_and_preserve_wrapping_space() {
        let base = Url::parse("https://example.test/").unwrap();
        for tag in ["img", "input"] {
            let dom = Dom::parse_document(&format!(
                "<style>body{{margin:0}}#line{{width:120px;line-height:20px}}\
                 img,input{{display:inline;box-sizing:border-box;width:20px;height:20px;\
                 border:0;padding:0;margin:0;vertical-align:top}}\
                 #first{{width:40px}}#overlap{{width:80px;margin-left:-15px;margin-right:-7px}}</style>\
                 <div id=line><{tag} src=photo.png id=first><{tag} src=photo.png id=overlap><{tag} src=photo.png id=last></div>"
            ));
            let (forms, controls) = crate::http::extract_forms_arena(&dom, &base, None);
            let layout = lay_out_graphical(
                &dom,
                &base,
                Viewport::new(400., 300.),
                &forms,
                &controls,
                &Default::default(),
            );
            let bounds = |id| layout.boxes[&dom.get_by_id(id).unwrap()];
            let (first, overlap, last) = (bounds("first"), bounds("overlap"), bounds("last"));
            assert!((overlap.left - 25.).abs() < 0.01, "{tag}: {overlap:?}");
            assert!((last.left - 98.).abs() < 0.01, "{tag}: {last:?}");
            assert!(
                (last.top - first.top).abs() < 0.01,
                "{tag}: no spurious line break"
            );
            assert!(
                (overlap.width - 80.).abs() < 0.01,
                "margin does not shrink border box"
            );
        }
    }

    #[test]
    fn shadow_font_references_keep_their_scope_when_inherited_by_pseudos() {
        let base = Url::parse("https://example.test/").unwrap();
        let mono = crate::img::base64_encode(include_bytes!(
            "../../assets/fonts/dejavu/DejaVuSansMono.ttf"
        ));
        let sans =
            crate::img::base64_encode(include_bytes!("../../assets/fonts/dejavu/DejaVuSans.ttf"));
        let mut dom = Dom::parse_document(&format!(
            "<style>@font-face{{font-family:ScopedFace;src:url(data:font/ttf;base64,{mono})}}\
             body{{font:20px ScopedFace}}</style><section id=host></section>"
        ));
        let root = dom.attach_shadow(dom.get_by_id("host").unwrap());
        let sheet = dom.create_element("style");
        dom.set_text(
            sheet,
            &format!(
                "@font-face{{font-family:ScopedFace;src:url(data:font/ttf;base64,{sans})}}\
             .local{{font-family:ScopedFace}}span::before{{content:'Wi';font-family:inherit}}"
            ),
        );
        dom.append(root, sheet);
        for local in [false, true] {
            let node = dom.create_element("span");
            if local {
                dom.set_attr(node, "class", "local");
            }
            dom.append(root, node);
            let style = style::InlineStyle::derive(&dom, node, &style::InlineStyle::root(), &base);
            for style in [
                style.clone(),
                style.with_pseudo(&dom, Some((node, crate::dom::PseudoEl::Before))),
            ] {
                let style = style.text_style();
                let wide = crate::text::shape("W", &style).advance;
                let narrow = crate::text::shape("i", &style).advance;
                assert_eq!(
                    (wide - narrow).abs() < 0.01,
                    !local,
                    "inherited references use the outer font; local declarations use the shadow font"
                );
            }
        }
    }

    #[test]
    fn embedded_fonts_follow_stylesheet_lifetime_and_document_scope() {
        let base = Url::parse("https://example.test/").unwrap();
        let font = crate::img::base64_encode(include_bytes!(
            "../../assets/fonts/dejavu/DejaVuSansMono.ttf"
        ));
        let sheet = format!(
            "@font-face{{font-family:EmbeddedScope;src:url(data:font/ttf;base64,{font})}} p{{font:20px EmbeddedScope,sans-serif}}"
        );
        let mut dom = Dom::parse_document(
            "<style>p{font:20px EmbeddedScope,sans-serif}</style><p id=parent>Wi</p><iframe id=one></iframe><iframe id=two></iframe>",
        );
        let one = dom.get_by_id("one").unwrap();
        let two = dom.get_by_id("two").unwrap();
        dom.install_frame_document(
            one,
            &format!("<style id=face>{sheet}</style><p id=child>Wi</p>"),
            base.as_str(),
        );
        dom.install_frame_document(
            two,
            "<style>p{font:20px EmbeddedScope,sans-serif}</style><p id=sibling>Wi</p>",
            base.as_str(),
        );
        let child = dom
            .descendants(one)
            .find(|&id| dom.attr(id, "id") == Some("child"))
            .unwrap();
        let sibling = dom
            .descendants(two)
            .find(|&id| dom.attr(id, "id") == Some("sibling"))
            .unwrap();
        let parent = dom.get_by_id("parent").unwrap();
        let style = |dom: &Dom, node| {
            style::InlineStyle::derive(dom, node, &style::InlineStyle::root(), &base).text_style()
        };
        let widths = |s: &crate::text::TextStyle| {
            (
                crate::text::shape("W", s).advance,
                crate::text::shape("i", s).advance,
            )
        };
        let child_style = style(&dom, child);
        let retained_widths = widths(&child_style);
        let (wide, narrow) = retained_widths;
        assert!(
            (wide - narrow).abs() < 0.01,
            "embedded monospace font must shape child text"
        );
        for node in [parent, sibling] {
            let (wide, narrow) = widths(&style(&dom, node));
            assert!(
                wide > narrow * 1.5,
                "child font must not leak to its parent or sibling"
            );
        }
        let face = dom
            .descendants(one)
            .find(|&id| dom.attr(id, "id") == Some("face"))
            .unwrap();
        dom.detach(face);
        let (wide, narrow) = widths(&style(&dom, child));
        assert!(wide > narrow * 1.5, "removing the sheet removes its font");
        assert_eq!(
            widths(&child_style),
            retained_widths,
            "retained layout keeps its immutable environment"
        );
        let new_sheet = dom.create_element("style");
        dom.set_text(new_sheet, &format!("@media (min-width:99999px){{{sheet}}}"));
        dom.append(dom.frame_body(one).unwrap(), new_sheet);
        let (wide, narrow) = widths(&style(&dom, child));
        assert!(
            wide > narrow * 1.5,
            "inactive conditional rules cannot activate fonts"
        );
        dom.set_text(new_sheet, &sheet);
        let (wide, narrow) = widths(&style(&dom, child));
        assert!(
            (wide - narrow).abs() < 0.01,
            "dynamic sheet text activates embedded fonts"
        );
    }

    #[test]
    fn inline_image_vertical_margins_size_the_line_without_changing_its_border_box() {
        // CSS 2 #line-height and #propdef-vertical-align use the replaced
        // element's margin box. CSSOM View still measures its border box.
        let base = Url::parse("https://example.test/").unwrap();
        for (margins, image_top, line_height) in [
            ("10px 0 6px", 10.0, 116.0),
            ("-17px 0 0", -17.0, 83.0),
            ("10% 0 auto", 20.0, 120.0),
        ] {
            for align in ["top", "middle", "bottom"] {
                let dom = Dom::parse_document(&format!(
                    "<style>body{{margin:0;font:14px/20px sans-serif}}\
                     #line{{width:200px}}img{{width:80px;height:100px;\
                     margin:{margins};vertical-align:{align}}}</style>\
                     <div id=line><img id=picture src=photo.png></div>\
                     <div id=after>After</div>"
                ));
                let layout = lay_out_graphical(
                    &dom,
                    &base,
                    Viewport::new(400.0, 400.0),
                    &[],
                    &Default::default(),
                    &Default::default(),
                );
                let picture = layout.boxes[&dom.get_by_id("picture").unwrap()];
                let line = layout.boxes[&dom.get_by_id("line").unwrap()];
                let after = layout.boxes[&dom.get_by_id("after").unwrap()];
                assert!(
                    (picture.top - image_top).abs() < 0.1,
                    "{margins} {align}: {picture:?}"
                );
                assert!((picture.height - 100.0).abs() < 0.1, "{picture:?}");
                assert!(
                    (line.height - line_height).abs() < 0.1,
                    "{margins} {align}: {line:?}"
                );
                assert!((after.top - line_height).abs() < 0.1, "{after:?}");
                let painted = layout
                    .paint
                    .primitives
                    .iter()
                    .find_map(|primitive| {
                        if let crate::render::DisplayCommand::Image { rect, .. } = primitive {
                            Some(*rect)
                        } else {
                            None
                        }
                    })
                    .unwrap();
                assert!(
                    (f64::from(painted.y) - image_top).abs() < 0.1,
                    "{painted:?}"
                );
                assert!((painted.height - 100.0).abs() < 0.1, "{painted:?}");
            }
        }
    }

    #[test]
    fn transparent_gradient_background_does_not_erase_content() {
        // A gradient with a transparent stop is a scrim/edge fade: a browser
        // shows the content beneath it, so it must not stamp an opaque fill
        // over earlier-painted cells. An all-opaque gradient (and any url()
        // layer) keeps the cover semantics.
        let scrim = lay(
            r#"<body style="margin:0"><div style="position:relative">
                <span>UNDERNEATH</span>
                <div style="position:absolute;left:0;top:0;width:400px;height:32px;z-index:5;background-image:linear-gradient(to right, rgba(0,0,0,0), rgba(0,0,0,1))"></div>
               </div></body>"#,
            80,
        );
        let (_, u) = find(&scrim, "UNDERNEATH");
        assert_eq!(u.col, 0, "the scrim leaves the text beneath");
        let opaque = lay(
            r#"<body style="margin:0"><div style="position:relative">
                <span>UNDERNEATH</span>
                <div style="position:absolute;left:0;top:0;width:400px;height:32px;z-index:5;background-image:linear-gradient(to right, rgb(0,0,0), rgb(9,9,9))"></div>
               </div></body>"#,
            80,
        );
        assert!(
            absent(&opaque, "UNDERNEATH"),
            "an all-opaque gradient still covers"
        );
        // A predominantly-opaque backdrop with one glow stop (mean alpha
        // ≈ 0.71 — Steam's store-nav radial) binarizes to a cover: the
        // browser's effectively-solid bar hides what's behind it.
        let backdrop = lay(
            r#"<body style="margin:0"><div style="position:relative">
                <span>UNDERNEATH</span>
                <div style="position:absolute;left:0;top:0;width:400px;height:32px;z-index:5;background-image:radial-gradient(107% 57% at 50% 100%, rgba(24,37,53,0.2) 0%, rgba(24,37,53,0.52) 5%, rgba(24,37,53,0.85) 20%, #182535 60%, #192330 100%)"></div>
               </div></body>"#,
            80,
        );
        assert!(
            absent(&backdrop, "UNDERNEATH"),
            "a mostly-opaque backdrop still covers"
        );
    }

    #[test]
    fn fractional_atom_box_reservation_ceils() {
        // A shrink-to-fit abspos sized from an inline-block whose max-content
        // is a fractional cell count (13 chars + 43px padding = 147px =
        // 18.375 cells at the 8px test cell): ROUNDING the atom-box probe
        // down under-reports the container's max-content, and the real pass
        // re-laying at that width re-wraps the box's own text — Steam's
        // header "Install Steam" button split into two rows at a 10px cell.
        // The reservation must CEIL: a box needing 18.375 cells fits in 19.
        let out = lay(
            r#"<body style="margin:0"><div style="position:absolute;left:0;top:0">
                <span style="display:inline-block;padding-left:35px;padding-right:8px">Install Steam</span>
               </div></body>"#,
            240,
        );
        let (r, _) = find(&out, "Install Steam");
        assert_eq!(r, 0, "the label stays on one line inside its box");
    }

    // ---- the P0 gate: plain articles render with a browser's structure ----
    // Test cells are the nominal 8×16 px, so 1em = 16px = 1 row = 2 cols and
    // the UA sheet's px values quantize predictably: body margin 8px = 1 col,
    // list gutter 40px = 5 cols.

    #[test]
    fn article_structure_matches_browser() {
        let out = lay(
            "<body><h1>Title</h1><p>One two three.</p><p>Second para.</p></body>",
            80,
        );
        // body's 8px top margin collapses with h1's 0.67em·32px = 21.44px
        // margin → h1's line at y=21.44px → row 1; its left content edge is
        // body's 8px margin → col 1.
        let (r1, h1) = find(&out, "Title");
        assert_eq!((r1, h1.col), (1, 1));
        assert_eq!(h1.kind, ItemKind::Heading(1));
        // h1 bottom 37.44 + collapsed max(21.44, 16) → p at 58.88px → row 4.
        let (r2, p1) = find(&out, "One two three.");
        assert!(
            r2 > r1,
            "paragraph follows the heading's variable-height line box"
        );
        assert_eq!(p1.col, 1);
        assert_eq!(p1.kind, ItemKind::Text);
        // p↕p: exactly one collapsed 1em margin → one blank row between.
        let (r3, _) = find(&out, "Second para.");
        assert!(r3 > r2, "the second paragraph follows the first");
    }

    #[test]
    fn paragraph_wraps_at_content_width() {
        let out = lay(
            r#"<body style="margin:0"><p style="margin:0">aaa bbb ccc ddd</p></body>"#,
            10,
        );
        assert_eq!(row_text(&out.rows[0]), "aaa bbb");
        assert_eq!(row_text(&out.rows[1]), "ccc ddd");
    }

    #[test]
    fn quantized_table_cell_text_does_not_cross_sibling_cell() {
        // The proportional line fits inside the 80% cell, but its Unicode
        // display-cell width is a couple of cells wider after terminal
        // adaptation. The terminal presentation must keep that quantization
        // overhang inside the cell instead of painting over the 20% sibling.
        // This is the same nested-table boundary used by CSS 2.1 §17.5.2;
        // the cell's default overflow is still visible for genuine CSS
        // overflow, covered by `overlong_word_overflows_and_clips_at_viewport`.
        let story_text = "i".repeat(100);
        let html = format!(
            r#"<body style="margin:0"><table style="width:980px;table-layout:auto"><tr>
                <td style="width:80%;padding:6px;vertical-align:top"><p style="margin:0;font-size:15px">{story_text}</p></td>
                <td style="width:20%;padding:6px;vertical-align:top"><div style="margin-top:16px">SIDE PANEL</div></td>
            </tr></table></body>"#
        );
        let out = lay(&html, 120);
        let (story_row, story) = find(&out, "iiii");
        let (side_row, side) = find(&out, "SIDE PANEL");
        assert!(
            story_row < side_row,
            "the boundary marker is below the story"
        );
        assert!(
            story.col as usize + story.width as usize <= side.col as usize,
            "main-cell item {:?} crosses into sibling at column {}",
            story,
            side.col
        );
        let story_cells: usize = out
            .rows
            .iter()
            .flat_map(|row| &row.items)
            .map(|item| item.text.chars().filter(|&ch| ch == 'i').count())
            .sum();
        assert_eq!(
            story_cells,
            story_text.len(),
            "terminal reflow must preserve text"
        );
    }

    #[test]
    fn terminal_reflow_continues_across_soft_css_line_boxes() {
        // CSS Text 3 §5 distinguishes soft-wrap opportunities from forced
        // breaks. A proportional CSS line box can end at the cell edge while
        // its terminal-cell equivalent still has room on the continuation
        // row; the next soft-wrapped line must use that room as part of the
        // same paragraph.
        let html = r#"<body style="margin:0"><table style="width:980px;table-layout:auto"><tr>
            <td style="width:80%;padding:6px;vertical-align:top"><p style="margin:0;font-size:15px">
                As I mentioned above, there are several editions of Helwan Linux, though each edition appears to be for a separate version (or generation) of the distribution. For version 5.0 I found just one edition, Developer, which ships with the Cinnamon desktop.
            </p></td>
            <td style="width:20%;padding:6px;vertical-align:top">SIDE PANEL</td>
        </tr></table></body>"#;
        let out = lay(html, 120);
        let be_row = out
            .rows
            .iter()
            .map(row_text)
            .find(|text| text.split_whitespace().any(|word| word == "be"))
            .expect("the paragraph contains be");
        assert!(
            be_row.contains("be for a separate"),
            "soft-wrapped continuation restarted a terminal row: {be_row:?}"
        );
        let edition_row = out
            .rows
            .iter()
            .map(row_text)
            .find(|text| text.contains("edition,"))
            .expect("the paragraph contains edition,");
        assert!(
            edition_row.contains("edition, Developer"),
            "the next soft-wrapped line was not packed into its available row: {edition_row:?}"
        );
    }

    #[test]
    fn positioned_text_reflows_without_reserving_document_rows() {
        // CSS Text 3 §3 permits normal text to wrap at soft opportunities after
        // the containing block has been sized. The graphical layout therefore
        // keeps this proportional line in one positioned box, but its terminal
        // cell equivalent needs a private continuation row. That row must not
        // erase the next canonical line or move unrelated in-flow content.
        let text = "systems. By using this legacy tool for fileless, low-visibility attacks, threat actors highlight the growing trend of weaponizing overlooked, living-off-the-land utilities.";
        let html = format!(
            r#"<body style="margin:0"><div style="position:absolute;left:0;top:0;width:624px;font-size:15px"><p style="margin:0">{text}</p></div><p style="margin:0;position:absolute;top:160px">after</p></body>"#
        );
        let out = lay(&html, 80);
        let (after_row, after) = find(&out, "after");
        let rendered = out
            .rows
            .iter()
            .take(after_row)
            .map(row_text)
            .collect::<Vec<_>>()
            .join(" ");
        let compact = |value: &str| value.split_whitespace().collect::<String>();
        assert_eq!(
            compact(&rendered),
            compact(text),
            "positioned text lost content during terminal-cell reflow: {rendered:?}"
        );
        assert!(
            after.col < 80,
            "the following positioned content remains visible"
        );
    }

    #[test]
    fn sidebar_viewport_clipping_does_not_add_main_flow_rows() {
        // The sidebar's containing block extends a little beyond the terminal
        // viewport. Its right-edge clipping must not be mistaken for a second
        // line in the shared row allocator; CSS 2.1 §10.8 line boxes remain
        // vertically adjacent in the main cell.
        let out = lay(
            r#"<body style="margin:0"><table style="width:980px;table-layout:auto"><tr>
                <td style="width:80%;padding:6px;vertical-align:top">
                    <p style="margin:0;line-height:16px">main line one</p><p style="margin:0;line-height:16px">main line two</p>
                </td>
                <td style="width:20%;padding:6px;vertical-align:top">
                    <p style="margin:0">PrivacyGuard Laptops</p><p style="margin:0">another sidebar line</p>
                </td>
            </tr></table></body>"#,
            120,
        );
        let (first_row, _) = find(&out, "main line one");
        let (second_row, _) = find(&out, "main line two");
        assert_eq!(second_row, first_row + 1, "sidebar clipping inserted a row");
    }

    #[test]
    fn overflow_wrap_breaks_an_overflowing_word() {
        // Under `normal` an unbreakable word overflows the line whole (the
        // output clips it at the viewport edge; nothing lands on row 1)…
        let out = lay(
            r#"<body style="margin:0"><p style="margin:0">abcdefghijklmno</p></body>"#,
            10,
        );
        let visible = row_text(&out.rows[0]);
        assert!("abcdefghijklmno".starts_with(&visible));
        assert!(absent(&out, "klmno"), "no emergency break under normal");
        // …`overflow-wrap: break-word` takes the emergency break instead
        // (CSS Text §5.5), and wrapped words still break normally.
        let out = lay(
            r#"<body style="margin:0"><p style="margin:0;overflow-wrap:break-word">abcdefghijklmno xy</p></body>"#,
            10,
        );
        assert!(out.rows.iter().filter(|row| !row.items.is_empty()).count() >= 2);
        assert_eq!(terminal_text(&out).replace(' ', ""), "abcdefghijklmnoxy");
        // The legacy `word-wrap` alias parses identically.
        let out = lay(
            r#"<body style="margin:0"><p style="margin:0;word-wrap:break-word">abcdefghijklmno</p></body>"#,
            10,
        );
        assert_eq!(terminal_text(&out).replace(' ', ""), "abcdefghijklmno");
    }

    #[test]
    fn overflow_wrap_prefers_the_existing_word_boundary_before_emergency_breaks() {
        // CSS Text 3 §5 and §5.4: `overflow-wrap:break-word` introduces
        // an arbitrary break only for an otherwise-unbreakable sequence. The
        // space before a word is already a normal soft-wrap opportunity, so a
        // word which fits on an empty line moves there intact instead of being
        // split merely to fill the preceding line's remaining pixels.
        let style = crate::text::TextStyle::default();
        let width = crate::text::shape("encyclopedia", &style).advance + 0.1;
        let layout = lay_graphical(
            r#"<body style="margin:0"><p style="margin:0;overflow-wrap:break-word">alpha encyclopedia</p></body>"#,
            width,
            &HashMap::new(),
        );
        assert!(layout.paint.lines.len() >= 2);
        let first = &layout.paint.lines[0].rect;
        let first_line: String = layout
            .paint
            .primitives
            .iter()
            .filter_map(|primitive| match primitive {
                crate::render::Primitive::GlyphRun { origin, shaped, .. }
                    if origin.y >= first.y && origin.y < first.y + first.height =>
                {
                    Some(shaped.text.as_str())
                }
                _ => None,
            })
            .collect();
        assert_eq!(first_line.trim_end(), "alpha");
    }

    #[test]
    fn overflow_wrap_prefers_space_when_the_next_punctuation_break_does_not_fit() {
        // CSS Text 3 §5.5: a later UAX #14 opportunity within the next word
        // does not justify an earlier arbitrary split if the preceding space
        // can break the line. Reduced from chart headings with an em dash.
        let style = crate::text::TextStyle::default();
        let width = crate::text::shape("significantly—", &style).advance + 0.1;
        for overflow in ["break-word", "anywhere"] {
            for whitespace in ["normal", "pre-line"] {
                let layout = lay_graphical(
                    &format!(
                        "<body style='margin:0'><p style='margin:0;overflow-wrap:{overflow};white-space:{whitespace}'>agents significantly—Median</p></body>"
                    ),
                    width,
                    &HashMap::new(),
                );
                let first = &layout.paint.lines[0].rect;
                let text: String = layout
                    .paint
                    .primitives
                    .iter()
                    .filter_map(|p| match p {
                        crate::render::Primitive::GlyphRun { origin, shaped, .. }
                            if origin.y >= first.y && origin.y < first.y + first.height =>
                        {
                            Some(shaped.text.as_str())
                        }
                        _ => None,
                    })
                    .collect();
                assert_eq!(text.trim_end(), "agents", "{overflow} / {whitespace}");
            }
        }
    }

    #[test]
    fn word_break_break_all_fills_lines() {
        // `word-break: break-all` breaks between any two characters, so the
        // greedy fill uses the current line before wrapping (CSS Text §5.2):
        // "bbbb" splits at the line edge instead of wrapping whole.
        let out = lay(
            r#"<body style="margin:0"><p style="margin:0;word-break:break-all">aaaaaaaa bbbb cccccc</p></body>"#,
            10,
        );
        assert!(out.rows.iter().filter(|row| !row.items.is_empty()).count() >= 2);
        assert_eq!(terminal_text(&out).replace(' ', ""), "aaaaaaaabbbbcccccc");

        // Prove the greedy decision in canonical CSS pixels. Give the line
        // exactly enough measured room for one `b` from the next word; a
        // character-count model cannot satisfy this proportional boundary.
        let style = crate::text::TextStyle::default();
        let width = crate::text::shape("aaaaaaaa b", &style).advance + 0.1;
        let graphics = lay_graphical(
            r#"<body style="margin:0"><p style="margin:0;word-break:break-all">aaaaaaaa bbbb</p></body>"#,
            width,
            &HashMap::new(),
        );
        let first_y = graphics.paint.lines[0].rect.y;
        let first_line: String = graphics
            .paint
            .primitives
            .iter()
            .filter_map(|primitive| match primitive {
                crate::render::Primitive::GlyphRun { origin, shaped, .. }
                    if (origin.y - first_y).abs() < graphics.paint.lines[0].rect.height =>
                {
                    Some(shaped.text.as_str())
                }
                _ => None,
            })
            .collect();
        assert!(first_line.replace(' ', "").len() > 8, "{first_line:?}");
    }

    #[test]
    fn word_break_keep_all_suppresses_cjk_wraps() {
        // CJK ideographs are normally soft-wrap opportunities per glyph…
        let out = lay(
            r#"<body style="margin:0"><p style="margin:0">漢字漢字漢字</p></body>"#,
            10,
        );
        assert_eq!(row_text(&out.rows[0]), "漢字漢字漢");
        assert_eq!(row_text(&out.rows[1]), "字");
        // …`keep-all` keeps the run unbreakable: it overflows like a long
        // word (clipped at the viewport; nothing lands on row 1).
        let out = lay(
            r#"<body style="margin:0"><p style="margin:0;word-break:keep-all">漢字漢字漢字</p></body>"#,
            10,
        );
        assert!(
            out.rows.len() < 2 || row_text(&out.rows[1]).is_empty(),
            "keep-all leaves nothing on the second row"
        );
    }

    #[test]
    fn overflow_wrap_min_content_distinction() {
        // `break-word` adds NO min-content break opportunities: a
        // width:min-content block still sizes to the widest word…
        let out = lay(
            r#"<body style="margin:0"><div style="width:min-content;overflow-wrap:break-word">abcdef</div></body>"#,
            40,
        );
        assert_eq!(row_text(&out.rows[0]), "abcdef");
        // …while `anywhere` shrinks min-content to a single glyph
        // (CSS Text §5.5 — the one difference between the two values).
        let out = lay(
            r#"<body style="margin:0"><div style="width:min-content;overflow-wrap:anywhere">abcdef</div></body>"#,
            40,
        );
        assert_eq!(row_text(&out.rows[0]), "a");
        assert_eq!(row_text(&out.rows[1]), "b");
    }

    #[test]
    fn block_width_intrinsic_keywords() {
        // css-sizing-3 §5: the keywords on a plain BLOCK box (previously
        // they fell to auto = fill). min-content = the widest word…
        let out = lay(
            r#"<body style="margin:0"><div style="width:min-content">aa bbbb</div></body>"#,
            20,
        );
        assert_eq!(row_text(&out.rows[0]), "aa");
        assert_eq!(row_text(&out.rows[1]), "bbbb");
        // …max-content = the unwrapped single line…
        let out = lay(
            r#"<body style="margin:0"><div style="width:max-content">aa bbbb</div></body>"#,
            20,
        );
        assert_eq!(row_text(&out.rows[0]), "aa bbbb");
        // …fit-content: at a wide viewport it hugs the content (a nested
        // full-width child would fill 20 cells under auto, 7 under
        // fit-content — probe via a right-aligned second line).
        let out = lay(
            r#"<body style="margin:0"><div style="width:fit-content;text-align:right">aa bbbb<br>c</div></body>"#,
            20,
        );
        assert_eq!(row_text(&out.rows[0]), "aa bbbb");
        let (_, c) = find(&out, "c");
        assert!(
            c.col > 0,
            "right-aligned inside the proportional fit-content box"
        );
    }

    #[test]
    fn generated_content_renders_as_first_and_last_children() {
        // CSS 2.1 §12.1: `::before`/`::after` boxes render (this regressed to
        // nothing when the old flow engine was deleted — the serializer bakes
        // the text but layout2 never consumed it). Both sources work: the
        // live cascade (this test) and the baked attribute (the second half).
        let out = lay(
            "<head><style>#a::before{content:\"B-\"} #a::after{content:\"-A\"}</style></head>\
             <body style=\"margin:0\"><p id=a style=\"margin:0\">mid</p></body>",
            40,
        );
        assert_eq!(row_text(&out.rows[0]), "B-mid-A");
        let out = lay(
            r#"<body style="margin:0"><p style="margin:0" data-trust-before="B-" data-trust-after="-A">mid</p></body>"#,
            40,
        );
        assert_eq!(row_text(&out.rows[0]), "B-mid-A");
    }

    #[test]
    fn generated_inline_block_is_laid_without_a_dom_node() {
        // CSS Pseudo 4 §4.1 makes ::before/::after fully styleable and CSS
        // Display 3 §2 classifies inline-block as an inline-level block
        // container. Its generated box has no DOM node, but must still take
        // the ordinary shrink-to-fit path and participate in the line.
        let out = lay(
            r#"<head><style>#a::before{content:"B";display:inline-block}</style></head>
               <body style="margin:0"><p id=a style="margin:0">mid</p></body>"#,
            40,
        );
        assert_eq!(row_text(&out.rows[0]), "Bmid");
    }

    #[test]
    fn empty_generated_block_reserves_percentage_padding_height() {
        // CSS Pseudo 4 §4.1 + CSS Content 3 §2: content:"" generates an
        // empty, fully styleable ::before box (only `none` inhibits it). CSS
        // Box 4 §4 then resolves vertical percentage padding against the
        // containing block's width. This is the standard ratio-box idiom used
        // by lazy-loaded media thumbnails: 320 * 56.25% = 180 CSS px.
        let (dom, boxes) = measure(
            r#"<head><style>
               #thumb::before{content:"";display:block;width:100%;padding-top:56.25%}
               </style></head><body style="margin:0">
               <div id=thumb style="width:320px"></div>
               <p id=next style="margin:0">next</p></body>"#,
            80,
            24,
        );
        let thumb = rect(&dom, &boxes, "thumb");
        let next = rect(&dom, &boxes, "next");
        assert!((thumb.width - 320.0).abs() < 0.01, "thumb={thumb:?}");
        assert!((thumb.height - 180.0).abs() < 0.01, "thumb={thumb:?}");
        assert!(next.top >= 180.0, "next={next:?}, thumb={thumb:?}");
    }

    #[test]
    fn tab_size_sets_preserved_tab_stops() {
        // <pre> is monospace at 13px (HTML Rendering; Gecko/Blink sizing).
        let style = crate::text::TextStyle {
            family: "monospace".into(),
            size: 13.0,
            ..Default::default()
        };
        let space = crate::text::shape(" ", &style).advance;
        // The default: tabs advance to eight measured space advances in
        // preserved modes. This is canonical CSS geometry, not eight cells.
        let layout = lay_graphical(
            "<body style=\"margin:0\"><pre style=\"margin:0\">a\tb</pre></body>",
            200.0,
            &HashMap::new(),
        );
        let (bx, _, _) = graphical_text(&layout, "b");
        assert!((bx - 8.0 * space).abs() < 0.25, "b at {bx}, space={space}");
        // `tab-size: 4` moves the stops (CSS Text §3).
        let layout = lay_graphical(
            "<body style=\"margin:0\"><pre style=\"margin:0;tab-size:4\">a\tb\tc</pre></body>",
            200.0,
            &HashMap::new(),
        );
        let (bx, _, _) = graphical_text(&layout, "b");
        let (cx, _, _) = graphical_text(&layout, "c");
        assert!((bx - 4.0 * space).abs() < 0.25, "b at {bx}, space={space}");
        assert!((cx - 8.0 * space).abs() < 0.25, "c at {cx}, space={space}");
        // A zero tab renders no advance.
        let layout = lay_graphical(
            "<body style=\"margin:0\"><pre style=\"margin:0;tab-size:0\">a\tb</pre></body>",
            200.0,
            &HashMap::new(),
        );
        let (x, _, text) = graphical_text(&layout, "b");
        assert_eq!(text, "ab", "zero tab leaves the adjacent runs abutting");
        assert!(x.abs() < 0.01);
        let run = layout
            .paint
            .primitives
            .iter()
            .find_map(|primitive| match primitive {
                crate::render::Primitive::GlyphRun { shaped, .. } if shaped.text == "ab" => {
                    Some(shaped)
                }
                _ => None,
            })
            .unwrap();
        assert!((run.advance - crate::text::shape("ab", &style).advance).abs() < 0.01);
    }

    #[test]
    fn soft_wrap_before_punctuation_word_when_its_first_break_does_not_fit() {
        // CSS Text 3 §5: the collapsible space is a valid soft-wrap
        // opportunity. If the next word also contains a later opportunity
        // (the hyphen), that later segment must not be forced into the
        // remaining sliver and overflow an otherwise wrap-capable line.
        let layout = lay_graphical(
            r#"<body style="margin:0"><div style="width:100px;font:15px Arial">prefixword Ubuntu-based</div></body>"#,
            300.0,
            &HashMap::new(),
        );
        for primitive in &layout.paint.primitives {
            if let crate::render::Primitive::GlyphRun { origin, shaped, .. } = primitive {
                assert!(
                    origin.x + shaped.advance <= 100.01,
                    "a breakable line must fit its line box: origin={origin:?}, shaped={shaped:?}"
                );
            }
        }
    }

    #[test]
    fn sibling_margins_collapse_to_max() {
        let out = lay(
            r#"<body style="margin:0"><div style="margin-bottom:32px">a</div><div style="margin-top:16px">b</div></body>"#,
            20,
        );
        let (ra, _) = find(&out, "a");
        let (rb, _) = find(&out, "b");
        assert_eq!(ra, 0);
        assert_eq!(rb, 3, "gap = max(32px, 16px) = 2 rows");
    }

    #[test]
    fn parent_child_top_margins_collapse_through() {
        let out = lay(
            r#"<body style="margin:0"><div style="margin-top:32px"><p style="margin-top:16px;margin-bottom:0">x</p></div></body>"#,
            20,
        );
        let (r, _) = find(&out, "x");
        assert_eq!(r, 2, "joint margin = max(32, 16) = 32px = 2 rows");
    }

    #[test]
    fn an_unreached_max_height_keeps_the_last_childs_bottom_margin_adjoining() {
        // CSS 2 §8.3.1 collapses an auto-height parent's bottom margin with
        // its last child's; §10.7 only substitutes max-height for the
        // computed height when the tentative height exceeds it. LibreWolf and
        // Chromium: the paragraph sits 24px below the 70px box, or right
        // under a 50px box that clipped its content.
        for (max, box_h, next) in [
            ("70px", 70.0, 94.0),
            ("200px", 70.0, 94.0),
            ("50px", 50.0, 50.0),
        ] {
            let html = format!(
                r#"<body style="margin:0"><div style="border-top:1px solid"><div id=h style="max-height:{max}"><div style="margin:24px 0;height:70px"></div></div><p id=p style="margin:0">next</p></div></body>"#
            );
            let dom = Dom::parse_document(&html);
            let layout = lay_graphical(&html, 400.0, &HashMap::new());
            let h = layout.boxes[&dom.get_by_id("h").unwrap()];
            let p = layout.boxes[&dom.get_by_id("p").unwrap()];
            assert_eq!((h.top, h.height), (25.0, box_h), "{max}");
            assert_eq!(p.top, 25.0 + next, "{max}");
        }
    }

    #[test]
    fn empty_block_self_collapses() {
        let out = lay(
            r#"<body style="margin:0"><div>a</div><div style="margin-top:16px;margin-bottom:16px"></div><div>b</div></body>"#,
            20,
        );
        let (ra, _) = find(&out, "a");
        let (rb, _) = find(&out, "b");
        assert_eq!(
            rb - ra,
            2,
            "empty div's margins collapse into one 1-row gap"
        );
    }

    #[test]
    fn width_auto_margins_center_and_padding_indents() {
        // 80 cols = 640px CB; content width 50% = 320px, border box 336px
        // with the 16px padding; §10.3.3: ml = (640−336)/2 = 152px; content
        // at 152+16 = 168px = col 21.
        let out = lay(
            r#"<body style="margin:0"><div style="width:50%;margin:0 auto;padding-left:16px">x</div></body>"#,
            80,
        );
        let (_, it) = find(&out, "x");
        assert_eq!(it.col, 21);
    }

    #[test]
    fn box_sizing_border_box_shrinks_content() {
        // width:320px border-box with 16px padding each side → content 288px
        // = 36 cells; text wraps there, not at 40.
        let out = lay(
            r#"<body style="margin:0"><div style="box-sizing:border-box;width:320px;padding:0 16px;margin:0">
               <p style="margin:0">aaaa</p></div></body>"#,
            80,
        );
        let (_, it) = find(&out, "aaaa");
        assert_eq!(it.col, 2, "16px padding-left = 2 cols");
    }

    #[test]
    fn nested_lists_indent_and_change_markers() {
        let out = lay(
            r#"<body style="margin:0"><ul style="margin:0"><li>one</li><li>two<ul><li>sub</li></ul></li></ul></body>"#,
            40,
        );
        let (r1, one) = find(&out, "one");
        assert_eq!((r1, one.col), (0, 5), "40px list gutter = 5 cols");
        let marker = &out.rows[0].items[0];
        assert_eq!(marker.text, "• ");
        assert_eq!(marker.col, 3, "marker right-aligned against content");
        let (r3, sub) = find(&out, "sub");
        assert_eq!(sub.col, 10, "nested list adds another 40px gutter");
        let sub_marker = &out.rows[r3].items[0];
        assert_eq!(sub_marker.text, "◦ ", "depth-2 UA marker is circle");
    }

    #[test]
    fn ordered_list_counts_with_start_and_value() {
        let out = lay(
            r#"<body style="margin:0"><ol start="3" style="margin:0"><li>a</li><li value="10">b</li><li>c</li></ol></body>"#,
            40,
        );
        let (ra, _) = find(&out, "a");
        assert_eq!(out.rows[ra].items[0].text, "3. ");
        let (rb, _) = find(&out, "b");
        assert_eq!(out.rows[rb].items[0].text, "10. ");
        let (rc, _) = find(&out, "c");
        assert_eq!(out.rows[rc].items[0].text, "11. ");
    }

    #[test]
    fn blockquote_indents_both_sides() {
        let out = lay(
            r#"<body style="margin:0"><blockquote style="margin-top:0">quoted text</blockquote></body>"#,
            80,
        );
        let (_, it) = find(&out, "quoted text");
        assert_eq!(it.col, 5, "40px UA margin-left = 5 cols");
        assert_eq!(it.kind, ItemKind::Quote);
    }

    #[test]
    fn pre_preserves_spaces_newlines_and_tabs() {
        let out = lay(
            "<body style=\"margin:0\"><pre style=\"margin:0\">a  b\n\tc</pre></body>",
            40,
        );
        assert_eq!(row_text(&out.rows[0]), "a  b");
        assert!(
            row_text(&out.rows[1]).ends_with('c') && find(&out, "c").1.col > 0,
            "the terminal adapter quantizes the measured eight-space tab stop"
        );
        let (_, it) = find(&out, "a  b");
        assert_eq!(it.kind, ItemKind::Pre);
    }

    #[test]
    fn br_forces_breaks_and_blank_lines() {
        let out = lay(
            r#"<body style="margin:0"><p style="margin:0">a<br>b<br><br>c</p></body>"#,
            40,
        );
        assert_eq!(row_text(&out.rows[0]), "a");
        assert_eq!(row_text(&out.rows[1]), "b");
        assert!(out.rows[2].items.is_empty(), "<br><br> yields a blank line");
        assert_eq!(row_text(&out.rows[3]), "c");
    }

    #[test]
    fn links_and_emphasis_thread_into_items() {
        let out = lay(
            r#"<body style="margin:0"><p style="margin:0">go <a href="/x">here <b>now</b></a></p></body>"#,
            40,
        );
        let (_, here) = find(&out, "here");
        assert_eq!(here.kind, ItemKind::Link);
        assert!(matches!(&here.link, Some(crate::doc::Link::Http(u)) if u.path() == "/x"));
        let (_, now) = find(&out, "now");
        assert!(now.emph.bold);
        assert_eq!(now.kind, ItemKind::Link);
        assert!(now.link.is_some(), "emphasis inside a link keeps the link");
    }

    #[test]
    fn collapsing_spans_inline_boundaries() {
        let out = lay(
            r#"<body style="margin:0"><p style="margin:0">a <b> b</b></p></body>"#,
            40,
        );
        assert_eq!(row_text(&out.rows[0]), "a b", "one collapsed space");
    }

    #[test]
    fn stacking_context_images_keep_their_inline_replaced_size() {
        // CSS 2 §10.3.2: an inline ratio-only SVG with auto width and height
        // takes the containing block's width. A filter makes it a stacking
        // context, not an inline-block, so it must not shrink-to-fit to the
        // default object size (archive.org's media icons; Chromium: 41x41).
        let svg = "data:image/svg+xml,%3Csvg%20viewBox='0%200%20300%20300'%20xmlns='http://www.w3.org/2000/svg'%3E%3Crect%20width='300'%20height='300'/%3E%3C/svg%3E";
        let mut images = HashMap::new();
        images.insert(svg.to_string(), (150u32, 150u32));
        for style in ["", "filter:invert(90%)", "opacity:.5"] {
            let html = format!(
                r#"<body style="margin:0"><div style="width:41px"><img id=i src="{svg}" style="{style}"></div></body>"#
            );
            let dom = Dom::parse_document(&html);
            let layout = lay_graphical(&html, 400.0, &images);
            let rect = layout.boxes[&dom.get_by_id("i").unwrap()];
            assert_eq!((rect.width, rect.height), (41.0, 41.0), "{style}");
        }
    }

    #[test]
    fn percentage_width_attributes_size_styled_images() {
        // HTML Rendering #dimRendering: `width="50%"` maps to the width
        // property, whatever else the element's style attribute sets
        // (item64.neocities.org's `style="filter:drop-shadow(...)"` image
        // kept its natural 56px width). LibreWolf: 200 x 439.3.
        let mut images = HashMap::new();
        images.insert("http://e.com/i.png".to_string(), (56u32, 123u32));
        let html = r#"<body style="margin:0"><div style="width:400px">
            <img id=a src="i.png" width="50%"><img id=b src="i.png" width="50%" style="opacity:.9">
            <img id=c src="i.png" width="50%" style="filter:drop-shadow(0 0 10px red)"></div></body>"#;
        let dom = Dom::parse_document(html);
        let layout = lay_graphical(html, 1024.0, &images);
        for id in ["a", "b", "c"] {
            let rect = layout.boxes[&dom.get_by_id(id).unwrap()];
            assert_eq!(rect.width, 200.0, "{id}");
            assert!((rect.height - 439.3).abs() < 0.1, "{id} {}", rect.height);
        }
    }

    #[test]
    fn decoded_image_reserves_box_and_text_sits_on_baseline() {
        let mut images = HashMap::new();
        images.insert("http://e.com/i.png".to_string(), (80u32, 48u32));
        let out = lay_images(
            r#"<body style="margin:0"><p style="margin:0"><img src="i.png" alt="pic">after</p></body>"#,
            40,
            &images,
        );
        let img = out.rows[0]
            .items
            .iter()
            .find(|it| it.kind == ItemKind::Image)
            .expect("image item");
        assert_eq!((img.col, img.width, img.height), (0, 10, 3));
        assert_eq!(img.image.as_deref(), Some("http://e.com/i.png"));
        // Baseline alignment: the replaced box's baseline is its bottom edge,
        // so the adjacent text sits on the image's LAST row.
        let (r, after) = find(&out, "after");
        assert_eq!((r, after.col), (2, 10));
    }

    #[test]
    fn shrink_to_fit_boxes_size_cyclic_percentage_images_by_their_natural_width() {
        // css-sizing-3 §5.2.1: while measuring a fit-content, inline-block,
        // float or flex item, an image's percentage width is cyclic: auto for
        // the max-content contribution, zero for the min-content one.
        let images = HashMap::from([("http://e.com/i.png".to_string(), (64u32, 80u32))]);
        let dom = Dom::parse_document(
            r#"<style>*{margin:0;padding:0}img{width:105%}div,span{border:2px solid}</style>
            <div id=fit style="width:fit-content"><img src="i.png"></div>
            <span id=inline style="display:inline-block"><img src="i.png"></span>
            <div style="display:flex;width:600px"><div style="flex:none;width:300px"></div>
            <div id=item><img src="i.png"></div></div>"#,
        );
        let base = Url::parse("http://e.com/").unwrap();
        let (forms, controls) = crate::http::extract_forms_arena(&dom, &base, None);
        let layout = lay_out_graphical(
            &dom,
            &base,
            Viewport::new(1000.0, 600.0),
            &forms,
            &controls,
            &images,
        );
        for id in ["fit", "inline", "item"] {
            let node = dom.get_by_id(id).unwrap();
            let width = layout.boxes[&node].width;
            assert!((width - 68.0).abs() < 1.0, "#{id}: {width}");
        }
    }

    #[test]
    fn graphical_inline_image_and_text_share_a_css_baseline() {
        let images = HashMap::from([("http://e.com/i.png".to_string(), (80u32, 48u32))]);
        let layout = lay_graphical(
            r#"<body style="margin:0"><p style="margin:0"><img src="i.png">after</p></body>"#,
            320.0,
            &images,
        );
        let line = layout.paint.lines.first().expect("line box");
        let image = layout
            .paint
            .primitives
            .iter()
            .find_map(|primitive| match primitive {
                crate::render::Primitive::Image { rect, .. } => Some(*rect),
                _ => None,
            })
            .expect("image paint operation");
        let (origin, shaped) = layout
            .paint
            .primitives
            .iter()
            .find_map(|primitive| match primitive {
                crate::render::Primitive::GlyphRun { origin, shaped, .. }
                    if shaped.text.contains("after") =>
                {
                    Some((*origin, shaped))
                }
                _ => None,
            })
            .expect("adjacent text");
        assert_eq!((image.width, image.height), (80.0, 48.0));
        assert!((image.y + image.height - line.baseline).abs() < 0.01);
        assert!((origin.y + shaped.baseline - line.baseline).abs() < 0.01);
        assert!(origin.x >= image.x + image.width - 0.01);
    }

    #[test]
    fn an_outside_marker_gets_room_on_the_first_line() {
        // CSS Lists 3 #list-style-position-outside leaves the marker's
        // effect on the first line box undefined; Gecko and Blink grow a
        // list item's first line to hold a taller marker, which sits on its
        // baseline, and give an item without line boxes one for its marker.
        // LibreWolf 153 and Chromium exhibit the same marker participation.
        let html = r#"<!doctype html><body style="margin:0;font:16px/20px sans-serif">
            <ul style="margin:0;padding-left:40px;list-style-image:url(tall.png)">
              <li id=a>a</li><li id=b><p style="margin:0">b</p></li><li id=c></li></ul>
            <ul style="margin:0;padding-left:40px;list-style-image:url(dot.png)"><li id=d>d</li></ul>
            <ul style="margin:0;padding-left:40px"><li id=e></li><li id=f style="padding:5px"></li>
              <li id=g><div style="height:50px"></div></li><li id=h> <!-- --> </li></ul></body>"#;
        let images = HashMap::from([
            ("http://e.com/tall.png".to_string(), (20u32, 40u32)),
            ("http://e.com/dot.png".to_string(), (7u32, 8u32)),
        ]);
        let dom = Dom::parse_document(html);
        let layout = lay_graphical(html, 400.0, &images);
        let rect = |id: &str| layout.boxes[&dom.get_by_id(id).unwrap()];
        let heights = ["a", "b", "c", "d", "e", "f", "g", "h"].map(|id| rect(id).height);
        // CSS Inline 3 #inline-height: the 20px strut gives its font half
        // the leading on each side. The 40px image raises the ascent alone.
        let font = crate::text::shape(" ", &crate::text::TextStyle::default());
        let half_leading = (20.0 - font.ascent - font.descent) * 0.5;
        let tall_height = f64::from(40.0 + (font.descent + half_leading));
        assert_eq!(heights[..3], [tall_height; 3]);
        assert_eq!(heights[3..], [20.0, 20.0, 30.0, 50.0, 20.0]);
        // The tall markers start at their items' tops and stand on the text
        // baseline in CSS pixels. Replaced image paint snaps its edges to
        // device pixels at this fixture's device scale of one.
        let markers: Vec<_> = layout
            .paint
            .primitives
            .iter()
            .filter_map(|primitive| match primitive {
                crate::render::Primitive::Image { rect, .. } if rect.height == 40.0 => Some(*rect),
                _ => None,
            })
            .collect();
        assert_eq!(markers.len(), 3);
        for (marker, id) in markers.iter().zip(["a", "b", "c"]) {
            let top = rect(id).top;
            assert_eq!(f64::from(marker.y), top.round(), "{id}");
            assert_eq!(
                f64::from(marker.y + marker.height),
                (top + 40.0).round(),
                "{id}"
            );
        }
        for id in ["a", "b"] {
            let baseline = layout
                .paint
                .primitives
                .iter()
                .find_map(|primitive| match primitive {
                    crate::render::Primitive::GlyphRun { origin, shaped, .. }
                        if shaped.text == id =>
                    {
                        Some(origin.y + shaped.baseline)
                    }
                    _ => None,
                })
                .unwrap();
            assert_eq!(f64::from(baseline), rect(id).top + 40.0, "{id}");
        }
        for id in ["e", "f", "h"] {
            let item = rect(id);
            let bullet = layout
                .paint
                .primitives
                .iter()
                .find_map(|primitive| match primitive {
                    crate::render::Primitive::GlyphRun { origin, shaped, .. }
                        if shaped.text.starts_with('•')
                            && f64::from(origin.y) >= item.top - 0.5
                            && f64::from(origin.y) < item.top + item.height =>
                    {
                        Some(origin.y)
                    }
                    _ => None,
                });
            assert!(bullet.is_some(), "{id}: its bullet lies within it");
        }
    }

    #[test]
    fn a_marker_grows_lines_by_its_ascent_only_and_where_blink_does() {
        // Blink adds an outside marker's ascent, not its descent, to the
        // first line, also inside nested blocks (Gecko does not grow those):
        // a 16px/20px bullet makes a 12px/14px paragraph's line 18px.
        // Independent formatting contexts and vertical lines keep an
        // enclosing marker out; an empty nested item seats both markers on
        // its own line.
        let html = r#"<!doctype html><body style="margin:0;font:16px/20px sans-serif">
            <ul style="margin:0;padding-left:40px"><li id=a><p style="margin:0;font:12px/14px sans-serif">a</p></li></ul>
            <ul style="margin:0;padding-left:40px;list-style-image:url(tall.png)">
              <li id=b><div style="display:flow-root">b</div></li>
              <li><div style="writing-mode:vertical-rl;height:30px">v</div><p id=c style="margin:0">c</p></li></ul>
            <ul style="margin:0;padding-left:40px"><li style="font-size:40px;line-height:normal">
              <ul style="margin:0;font-size:16px;line-height:20px"><li id=e></li></ul><p id=d style="margin:0;font:16px/20px sans-serif">d</p></li></ul></body>"#;
        let images = HashMap::from([("http://e.com/tall.png".to_string(), (20u32, 40u32))]);
        let dom = Dom::parse_document(html);
        let layout = lay_graphical(html, 400.0, &images);
        let rect = |id: &str| layout.boxes[&dom.get_by_id(id).unwrap()];
        assert!(
            (rect("a").height - 18.0).abs() < 0.5,
            "{}",
            rect("a").height
        );
        assert_eq!(rect("b").height, 20.0);
        assert_eq!(rect("c").height, 20.0);
        assert_eq!(rect("d").height, 20.0);
        // Both bullets of the empty nested item share one baseline.
        let bullets: Vec<f32> = layout
            .paint
            .primitives
            .iter()
            .filter_map(|primitive| match primitive {
                crate::render::Primitive::GlyphRun { origin, shaped, .. }
                    if shaped.text.starts_with('•') || shaped.text.starts_with('◦') =>
                {
                    Some(origin.y + shaped.baseline)
                }
                _ => None,
            })
            .collect();
        let e = rect("e");
        let seated: Vec<_> = bullets
            .iter()
            .filter(|y| f64::from(**y) > e.top && f64::from(**y) <= e.top + e.height)
            .collect();
        assert_eq!(seated.len(), 2, "{bullets:?} in {e:?}");
        assert!((seated[0] - seated[1]).abs() < 0.5, "{seated:?}");
    }

    #[test]
    fn a_list_items_flow_root_boundary_relays_like_the_full_document() {
        // The incremental-layout contract: a boundary re-laid alone matches
        // the full render, so an enclosing item's marker must not reach it.
        let base = Url::parse("http://e.com/").unwrap();
        let html = r#"<html><body style="margin:0"><ul><li style="font-size:40px"><div id="box" data-trust-node="7" style="display:flow-root;font-size:16px"><p style="margin:0">first</p><p style="margin:0">second</p></div></li></ul></body></html>"#;
        let dom = Dom::parse_document(html);
        let images = HashMap::new();
        let viewport = TerminalViewport::new(40, 24, 8.0, 16.0);
        let full = lay_out_document(
            &dom,
            &base,
            viewport,
            &[],
            &HashMap::new(),
            &images,
            &HashMap::new(),
        );
        assert_eq!(full.boundaries.len(), 1);
        let b = full.boundaries[0].clone();
        let full_rows = &full.rows[b.row_range.clone()];
        let frag = dom.serialize_patch(node_by_id(&dom, "box"), &std::collections::HashSet::new());
        let fdom = Dom::parse_document(&frag);
        let fnode = fdom
            .descendants(crate::dom::DOCUMENT)
            .find(|&n| fdom.attr(n, "data-trust-node").is_some())
            .unwrap();
        let sub = lay_subtree_fragment(
            &fdom,
            &base,
            b.content_width as usize,
            viewport,
            &HashMap::new(),
            &images,
            fnode,
            false,
            b.quantization_phase,
        );
        assert_eq!(sub.rows.len(), b.row_range.len(), "same height");
        // The full rows also hold the marker, outside the boundary.
        for (fr, fullr) in sub.rows.iter().zip(full_rows.iter()) {
            assert!(row_text(fullr).ends_with(&row_text(fr)), "{fr:?} {fullr:?}");
        }
    }

    /// The words of every row, split at a terminal column: (left, right).
    fn split_words(out: &Output, column: usize) -> (Vec<String>, Vec<String>) {
        let (mut left, mut right) = (Vec::new(), Vec::new());
        for row in &out.rows {
            let text: Vec<char> = row_text(row).chars().collect();
            let cut = column.min(text.len());
            let words = |chars: &[char]| {
                chars
                    .iter()
                    .collect::<String>()
                    .split_whitespace()
                    .map(str::to_string)
                    .collect::<Vec<_>>()
            };
            left.extend(words(&text[..cut]));
            right.extend(words(&text[cut..]));
        }
        (left, right)
    }

    #[test]
    fn terminal_text_wraps_inside_its_own_column() {
        // CSS Fonts 4 #font-matching-algorithm: the terminal lays text out in
        // the cell font it renders, so each column breaks its lines at its own
        // width in cells. Proportional advances painted one glyph per cell
        // used to spill every line into the neighbouring column.
        let left = "mastodon.sdf.org is one of the many independent Mastodon servers you can use";
        let right = "These are the most recent public posts from people whose accounts are hosted";
        let out = lay(
            &format!(
                r#"<body style="margin:0;font:15px/1.5 sans-serif"><div style="display:flex">
                     <p style="width:160px;margin:0">{left}</p>
                     <p style="width:160px;margin:0">{right}</p>
                   </div><p id=after style="margin:0">after</p></body>"#
            ),
            40,
        );
        let (mut painted_left, painted_right) = split_words(&out, 20);
        assert_eq!(painted_left.pop().as_deref(), Some("after"));
        assert_eq!(painted_left, left.split_whitespace().collect::<Vec<_>>());
        assert_eq!(painted_right, right.split_whitespace().collect::<Vec<_>>());
        // Canonical geometry (what CSSOM View reports) agrees with the paint:
        // no terminal-only continuation rows push later content down.
        let after_row = out
            .rows
            .iter()
            .position(|row| row_text(row).trim() == "after")
            .unwrap();
        assert_eq!(out.anchor_rows["after"], after_row);
    }

    #[test]
    fn terminal_text_lines_are_consecutive_rows_whatever_the_line_height() {
        // A terminal glyph row has no sub-row positions: loose author line
        // heights must not leave irregular blank rows between wrapped lines.
        let out = lay(
            r#"<body style="margin:0"><p style="margin:0;font-size:21px;line-height:1.6;width:160px">one two three four five six seven eight nine ten eleven twelve thirteen fourteen</p><p style="margin:0">after</p></body>"#,
            40,
        );
        let rows: Vec<usize> = out
            .rows
            .iter()
            .enumerate()
            .filter(|(_, row)| !row_text(row).trim().is_empty())
            .map(|(index, _)| index)
            .collect();
        assert!(rows.len() >= 5, "{rows:?}");
        assert_eq!(rows, (0..rows.len()).collect::<Vec<_>>(), "{:?}", out.rows);
        assert_eq!(row_text(&out.rows[*rows.last().unwrap()]).trim(), "after");
    }

    #[test]
    fn terminal_table_rows_keep_every_cell_line() {
        // Hacker News: rank and title cells with `overflow:hidden`, then a
        // smaller subtext row. Each table row's text keeps its own terminal
        // row; the adapter used to overwrite titles with subtext.
        let out = lay(
            r#"<body style="font-family:Verdana"><table cellspacing=0 cellpadding=0>
                 <tr><td style="overflow:hidden;font-size:10pt" align=right>1.</td>
                     <td><div style="width:14px;height:10px"></div></td>
                     <td style="overflow:hidden;font-size:10pt"><a href="/a">Beam: an open-weight model</a> (example.ai)</td></tr>
                 <tr><td colspan=2></td><td style="font-size:7pt">395 points by someone | 123 comments</td></tr>
                 <tr><td style="overflow:hidden;font-size:10pt" align=right>2.</td>
                     <td><div style="width:14px;height:10px"></div></td>
                     <td style="overflow:hidden;font-size:10pt"><a href="/b">Find the flattest route</a> (flatten.com)</td></tr>
                 <tr><td colspan=2></td><td style="font-size:7pt">162 points by another | 54 comments</td></tr>
               </table></body>"#,
            80,
        );
        let painted: Vec<String> = out
            .rows
            .iter()
            .map(row_text)
            .filter(|text| !text.trim().is_empty())
            .collect();
        let expected = [
            "1. Beam: an open-weight model (example.ai)",
            "395 points by someone | 123 comments",
            "2. Find the flattest route (flatten.com)",
            "162 points by another | 54 comments",
        ];
        assert_eq!(painted.len(), expected.len(), "{painted:?}");
        for (row, text) in painted.iter().zip(expected) {
            assert_eq!(
                row.split_whitespace().collect::<Vec<_>>(),
                text.split_whitespace().collect::<Vec<_>>()
            );
        }
    }

    fn painted_rows(out: &Output) -> Vec<(usize, String)> {
        out.rows
            .iter()
            .enumerate()
            .map(|(index, row)| (index, row_text(row).trim().to_string()))
            .filter(|(_, text)| !text.is_empty())
            .collect()
    }

    #[test]
    fn terminal_float_beside_text_does_not_push_it_down() {
        // Lobsters: a float of vote arrow and score beside each story's title
        // and byline. A line placed in the float's column reserves its row
        // only against content it overlaps (CSS 2.2 §9.5: line boxes beside a
        // float are shortened, not moved below it).
        let out = lay_with_cells(
            r#"<body style="margin:0;font:15px sans-serif"><div style="display:flex"><div style="flex:1">
                 <div style="float:left;width:30px"><div>^</div><div>31</div></div>
                 <div style="margin-left:40px"><div style="padding-top:2px">Title text</div><div>byline text</div></div>
               </div></div></body>"#,
            40,
            10.0,
            20.0,
        );
        let rows = painted_rows(&out);
        assert_eq!(rows[0].0, 0, "{rows:?}");
        assert!(
            rows[0].1.contains('^') && rows[0].1.contains("Title text"),
            "{rows:?}"
        );
        assert_eq!(rows[1].0, 1, "{rows:?}");
        assert!(
            rows[1].1.contains("31") && rows[1].1.contains("byline text"),
            "{rows:?}"
        );
    }

    #[test]
    fn terminal_inline_block_content_shares_its_host_line_row() {
        // CSS 2.2 §10.8: a padded, bordered inline-block (a tag chip) sits in
        // its host line box; its own line starts a few pixels lower. Those
        // pixels straddle a row boundary here (top 7px, chip text 11px at
        // 20px rows), yet the chip is on the same visual line as its host.
        let out = lay_with_cells(
            r#"<body style="margin:0;font:15px sans-serif">
                 <div style="padding-top:7px">Title <span style="display:inline-block;padding:3px 0;border:1px solid">chip</span> domain</div>
                 <div>byline</div>
               </body>"#,
            40,
            10.0,
            20.0,
        );
        let rows = painted_rows(&out);
        assert_eq!(
            rows.iter()
                .map(|(_, text)| text.as_str())
                .collect::<Vec<_>>(),
            ["Title chip domain", "byline"],
            "{rows:?}"
        );
    }

    #[test]
    fn terminal_focus_container_is_not_a_page_wide_link() {
        // HTML #tabindex-value: a negative tabindex is click focusable, with
        // no activation behavior. Mastodon wraps its whole UI in one; as a
        // terminal link it made every word of the page one selectable target
        // whose hit box also covered its fixed side rails.
        let mut dom = Dom::parse_document(
            r#"<body style="margin:0"><div id=wrapper tabindex=-1>
                 <p>Plain words <a href="/next">next</a></p>
                 <div id=lone tabindex=-1>Focusable alone</div>
               </div></body>"#,
        );
        let wrapper = node_by_id(&dom, "wrapper");
        let lone = node_by_id(&dom, "lone");
        dom.set_render_clickables(std::collections::HashSet::from([wrapper, lone]), true);
        let base = Url::parse("http://e.com/").unwrap();
        let out = lay_out_document(
            &dom,
            &base,
            TerminalViewport::new(40, 24, 8.0, 16.0),
            &[],
            &HashMap::new(),
            &HashMap::new(),
            &HashMap::new(),
        );
        let items: Vec<&Item> = out.rows.iter().flat_map(|row| &row.items).collect();
        let link_of = |text: &str| {
            items
                .iter()
                .find(|item| item.text.contains(text))
                .unwrap_or_else(|| panic!("{text:?} painted"))
                .link
                .clone()
        };
        assert_eq!(link_of("Plain"), None, "text is not the wrapper's link");
        assert!(matches!(link_of("next"), Some(crate::doc::Link::Http(_))));
        assert!(
            matches!(link_of("Focusable"), Some(crate::doc::Link::JsClick { node, .. }) if node == lone),
            "a focusable element with no inner targets stays activatable"
        );
        assert!(
            !out.rows
                .iter()
                .flat_map(|row| &row.hits)
                .any(|hit| out.rows.iter().any(|row| row
                    .items
                    .get(hit.item)
                    .is_some_and(|item| matches!(item.link, Some(crate::doc::Link::JsClick { node, .. }) if node == wrapper)))),
            "no hit surface for the wrapper"
        );
    }

    #[test]
    fn graphical_layout_stays_proportional_beside_terminal_layout() {
        // The cell font is a terminal layout's own: graphical layout on the
        // same thread, before and after one, measures proportional glyphs.
        let html = r#"<body style="margin:0;font:16px sans-serif"><span id=narrow style="display:inline-block">iiiiiiii</span><br><span id=wide style="display:inline-block">MMMMMMMM</span></body>"#;
        let widths = || {
            let dom = Dom::parse_document(html);
            let base = Url::parse("http://e.com/").unwrap();
            let layout = lay_out_graphical(
                &dom,
                &base,
                Viewport::new(640.0, 400.0),
                &[],
                &HashMap::new(),
                &HashMap::new(),
            );
            let width = |id| layout.boxes[&dom.get_by_id(id).unwrap()].width;
            (width("narrow"), width("wide"))
        };
        let before = widths();
        assert!(before.0 < before.1, "proportional advances: {before:?}");
        let dom = Dom::parse_document(html);
        let base = Url::parse("http://e.com/").unwrap();
        let terminal = lay_out_document(
            &dom,
            &base,
            TerminalViewport::new(80, 24, 8.0, 16.0),
            &[],
            &HashMap::new(),
            &HashMap::new(),
            &HashMap::new(),
        );
        assert_eq!(
            terminal.rows.iter().map(row_text).collect::<Vec<_>>()[..2],
            ["iiiiiiii", "MMMMMMMM"]
        );
        assert_eq!(widths(), before);
        assert_eq!(crate::text::cell_metrics(), None);
    }

    #[test]
    fn terminal_outside_markers_share_the_text_row() {
        // In the cell grid a small marker image shares its item's text row;
        // a tall one lays out like a tall inline image, the text on its last
        // row.
        let html = r#"<body style="font-size:15px"><ul style="list-style-image:url(m.gif)"><li>first</li><li>second</li></ul></body>"#;
        let rows = |size: (u32, u32)| {
            let images = HashMap::from([("http://e.com/m.gif".to_string(), size)]);
            let out = lay_images(html, 80, &images);
            out.rows
                .iter()
                .enumerate()
                .filter(|(_, row)| !row.items.is_empty())
                .map(|(index, row)| {
                    let images = row.items.iter().filter(|item| item.image.is_some()).count();
                    let text: String = row
                        .items
                        .iter()
                        .filter(|item| item.image.is_none())
                        .map(|item| item.text.trim())
                        .collect();
                    (index, images, text)
                })
                .collect::<Vec<_>>()
        };
        assert_eq!(
            rows((7, 8)),
            [(1, 1, "first".to_string()), (2, 1, "second".to_string())]
        );
        let inline = lay_images(
            r#"<body style="font-size:15px"><p><img src="m.gif"> first</p></body>"#,
            80,
            &HashMap::from([("http://e.com/m.gif".to_string(), (20, 40))]),
        );
        let tall = rows((20, 40));
        let text_row = |rows: &[(usize, usize, String)], text: &str| {
            rows.iter().find(|row| row.2 == text).unwrap().0
        };
        let inline_rows: Vec<_> = inline
            .rows
            .iter()
            .enumerate()
            .filter(|(_, row)| !row.items.is_empty())
            .map(|(index, row)| (index, row.items.iter().any(|item| item.image.is_some())))
            .collect();
        let image_rows = |rows: &[(usize, usize, String)], text: &str| {
            let end = text_row(rows, text);
            rows.iter().filter(|row| row.1 > 0 && row.0 <= end).count()
        };
        assert_eq!(
            image_rows(&tall, "first"),
            inline_rows.iter().filter(|row| row.1).count(),
            "{tall:?} {inline_rows:?}"
        );
        assert_eq!(text_row(&tall, "first"), inline_rows.last().unwrap().0);
    }

    #[test]
    fn flex_grid_and_positioned_list_items_keep_outside_markers() {
        // CSS Display 3 #blockify keeps a flex or grid item's `list-item`
        // display, so it still generates a marker, which CSS Lists 3
        // #list-style-position-outside places outside its principal box on
        // its first line, as Blink and Gecko do.
        let html = r#"<!doctype html><body style="margin:0;font:16px/20px sans-serif">
            <ul style="display:flex;margin:0;padding-left:40px"><li id=a>a</li><li id=b style="margin-left:40px">b</li></ul>
            <ul style="display:grid;margin:0;padding-left:40px"><li id=c><p style="margin:0">c</p></li></ul>
            <ul style="position:relative;height:20px;margin:0"><li id=d style="position:absolute;left:60px">d</li></ul>
            <ul style="display:flex;margin:0"><li id=e style="padding-left:30px">e</li></ul></body>"#;
        let dom = Dom::parse_document(html);
        let layout = lay_graphical(html, 400.0, &HashMap::new());
        let bullets: Vec<_> = layout
            .paint
            .primitives
            .iter()
            .filter_map(|command| match command {
                crate::render::DisplayCommand::GlyphRun { origin, shaped, .. }
                    if shaped.text.starts_with('•') =>
                {
                    Some((f64::from(origin.x + shaped.advance), f64::from(origin.y)))
                }
                _ => None,
            })
            .collect();
        for id in ["a", "b", "c", "d", "e"] {
            let item = layout.boxes[&dom.get_by_id(id).unwrap()];
            let content_left = item.left + if id == "e" { 30.0 } else { 0.0 };
            assert!(
                bullets.iter().any(|&(right, y)| {
                    right <= content_left + 0.5
                        && right > content_left - 20.0
                        && y >= item.top - 0.5
                        && y < item.top + item.height
                }),
                "{id}: {item:?} {bullets:?}"
            );
        }
        let terminal = lay(html, 80);
        let bullets = terminal
            .rows
            .iter()
            .flat_map(|row| &row.items)
            .filter(|item| item.text.contains('•'))
            .count();
        assert_eq!(bullets, 5);
    }

    #[test]
    fn inside_markers_take_part_in_intrinsic_widths() {
        // CSS Lists 3 #valdef-list-style-position-inside: an inside marker
        // is inline content of its list item, so it counts toward the item's
        // min- and max-content widths; shrink-to-fit items keep it on their
        // text's line, as in Blink and Gecko.
        let html = r#"<!doctype html><body style="margin:0;font:16px/20px sans-serif">
            <ul style="display:flex;margin:0;list-style-position:inside"><li id=a>flex item</li></ul>
            <ul style="margin:0;list-style-position:inside"><li id=b style="float:left">float item</li></ul>
            <details id=c style="float:left;clear:left"><summary id=d>Caption</summary></details></body>"#;
        let dom = Dom::parse_document(html);
        let layout = lay_graphical(html, 400.0, &HashMap::new());
        for id in ["a", "b", "d"] {
            let item = layout.boxes[&dom.get_by_id(id).unwrap()];
            assert_eq!(item.height, 20.0, "{id}: {item:?}");
        }
    }

    #[test]
    fn a_marker_image_takes_its_natural_size() {
        // CSS Lists 3 #marker-image: the default sizing algorithm with no
        // specified size, so a 7x8 image stays 7x8; 1em square without one.
        let html = r#"<body style="margin:0;font-size:20px"><ul style="list-style-image:url(dot.gif)"><li>a</li></ul>
            <ul style="list-style-image:url(pending.gif)"><li>b</li></ul></body>"#;
        let images = HashMap::from([("http://e.com/dot.gif".to_string(), (7u32, 8u32))]);
        let layout = lay_graphical(html, 320.0, &images);
        let images: Vec<_> = layout
            .paint
            .primitives
            .iter()
            .filter_map(|primitive| match primitive {
                crate::render::Primitive::Image { rect, .. } => Some(*rect),
                _ => None,
            })
            .collect();
        let sizes: Vec<_> = images
            .iter()
            .map(|rect| (rect.width, rect.height))
            .collect();
        assert_eq!(sizes, [(7.0, 8.0), (20.0, 20.0)]);
        // It sits on the first line's baseline.
        let baseline = layout
            .paint
            .primitives
            .iter()
            .find_map(|primitive| match primitive {
                crate::render::Primitive::GlyphRun { origin, shaped, .. }
                    if shaped.text.contains('a') =>
                {
                    Some(origin.y + shaped.baseline)
                }
                _ => None,
            })
            .unwrap();
        assert!((images[0].y + images[0].height - baseline).abs() < 0.5);
    }

    #[test]
    fn list_style_image_creates_an_image_marker() {
        let svg = "data:image/svg+xml,%3Csvg xmlns='http://www.w3.org/2000/svg' width='4' height='4'%3E%3Crect width='4' height='4'/%3E%3C/svg%3E";
        let html = format!(
            r#"<body style="margin:0"><ul style="margin:0;padding:0;list-style-image:url(&quot;{svg}&quot;)"><li>heart</li></ul></body>"#
        );
        let layout = lay_graphical(&html, 320.0, &HashMap::new());
        let image = layout
            .paint
            .primitives
            .iter()
            .find_map(|primitive| match primitive {
                crate::render::Primitive::Image { rect, .. } => Some(*rect),
                _ => None,
            })
            .expect("list-style-image should paint an image marker");
        assert!(image.width > 0.0 && image.height > 0.0);
        assert!(
            layout
                .paint
                .image_requests
                .iter()
                .any(|request| request.source == svg),
            "the marker image must enter the normal subresource request path"
        );
        assert!(
            layout.paint.primitives.iter().any(|primitive| matches!(
                primitive,
                crate::render::Primitive::GlyphRun { shaped, .. }
                    if shaped.text.contains("heart")
            )),
            "list content remains alongside the anonymous marker image"
        );
    }

    #[test]
    fn outside_image_marker_keeps_its_absolute_resource_and_the_first_text_cell() {
        // rubymaelstrom.com: the 15px marker box and body/list percentages hit
        // an adverse cell phase at 100 columns. The marker's trailing U+0020
        // used to paint after the principal text in that shared cell, turning
        // "20 February" into "0 February"; its relative URL also missed the
        // decoded cache even though the resource had been fetched.
        let out = lay(
            r#"<style>
                body { box-sizing:border-box; font-size:15px; width:65vw;
                       padding:20px; border:3px ridge;
                       margin-left:17.5vw; margin-right:17.5vw }
                ul { list-style-image:url('/images/HeartDot.png') }
               </style>
               <body><ul><li><a href="/post">20 February, 2026</a></li></ul></body>"#,
            100,
        );
        let (row, text) = find(&out, "20 February, 2026");
        assert_eq!(text.text, "20 February, 2026");
        let marker = out.rows[row]
            .items
            .iter()
            .find(|item| item.image.is_some())
            .expect("outside image marker");
        assert_eq!(
            marker.image.as_deref(),
            Some("http://e.com/images/HeartDot.png")
        );
        assert!(
            usize::from(marker.col + marker.width) <= usize::from(text.col),
            "terminal marker must end before the principal text: marker={marker:?} text={text:?}"
        );
    }

    #[test]
    fn responsive_density_corrects_decoded_natural_dimensions() {
        let images = HashMap::from([("http://e.com/two.png".to_string(), (600u32, 400u32))]);
        let layout = lay_graphical(
            r#"<body style="margin:0"><img src="giant.png"
                srcset="two.png 600w, giant.png 3840w"
                sizes="300px"></body>"#,
            800.0,
            &images,
        );
        let image = layout
            .paint
            .primitives
            .iter()
            .find_map(|primitive| match primitive {
                crate::render::Primitive::Image { rect, .. } => Some(*rect),
                _ => None,
            })
            .expect("selected responsive image paint operation");
        assert_eq!((image.width, image.height), (300.0, 200.0));
        assert_eq!(
            layout.paint.image_requests[0].source,
            "http://e.com/two.png"
        );
    }

    #[test]
    fn mixed_font_spans_retain_real_metrics_on_one_baseline() {
        let layout = lay_graphical(
            r#"<body style="margin:0"><p style="margin:0"><span style="font-size:12px">small</span><strong style="font-size:28px;font-style:italic">BIG</strong></p></body>"#,
            320.0,
            &HashMap::new(),
        );
        let line = layout.paint.lines.first().expect("line box");
        let runs: Vec<_> = layout
            .paint
            .primitives
            .iter()
            .filter_map(|primitive| match primitive {
                crate::render::Primitive::GlyphRun { origin, shaped, .. } => {
                    Some((*origin, shaped))
                }
                _ => None,
            })
            .collect();
        assert_eq!(runs.len(), 2);
        assert!(runs[1].1.line_height > runs[0].1.line_height);
        for (origin, shaped) in runs {
            assert!((origin.y + shaped.baseline - line.baseline).abs() < 0.01);
        }
    }

    #[test]
    fn nested_inline_text_moves_with_its_vertically_aligned_parent() {
        // CSS 2.2 §10.8.1 aligns an inline element's whole aligned subtree.
        // Flattening the two anchors into independent runs must not leave them
        // on the baseline while the parent's literal separator moves.
        let layout = lay_graphical(
            r##"<body style="margin:0"><p style="margin:0;line-height:40px">
               <span style="vertical-align:middle"><a href="#a">SIGN UP</a>|<a href="#b">LOG IN</a></span>
               </p></body>"##,
            320.0,
            &HashMap::new(),
        );
        let origins: Vec<_> = layout
            .paint
            .primitives
            .iter()
            .filter_map(|primitive| match primitive {
                crate::render::DisplayCommand::GlyphRun { origin, shaped, .. }
                    if ["SIGN", "UP", "|", "LOG", "IN"]
                        .iter()
                        .any(|part| shaped.text.contains(part)) =>
                {
                    Some(origin.y)
                }
                _ => None,
            })
            .collect();
        assert!(origins.len() >= 3, "missing toolbar runs: {origins:?}");
        assert!(
            origins.iter().all(|y| (*y - origins[0]).abs() < 0.1),
            "aligned subtree split across baselines: {origins:?}"
        );
    }

    #[test]
    fn proportional_advances_decide_graphical_line_wrapping() {
        let style = crate::text::TextStyle::default();
        let narrow = crate::text::shape("iiii iiii", &style).advance;
        let wide = crate::text::shape("WWWW WWWW", &style).advance;
        assert!(wide > narrow);
        let viewport = (narrow + wide) / 2.0;
        let narrow_layout = lay_graphical(
            r#"<body style="margin:0"><p style="margin:0">iiii iiii</p></body>"#,
            viewport,
            &HashMap::new(),
        );
        let wide_layout = lay_graphical(
            r#"<body style="margin:0"><p style="margin:0">WWWW WWWW</p></body>"#,
            viewport,
            &HashMap::new(),
        );
        assert_eq!(narrow_layout.paint.lines.len(), 1);
        assert!(wide_layout.paint.lines.len() >= 2);
    }

    #[test]
    fn undecoded_image_falls_back_to_alt_text() {
        let out = lay(
            r#"<body style="margin:0"><p style="margin:0"><img src="i.png" alt="a kitten"></p></body>"#,
            40,
        );
        let (_, it) = find(&out, "a kitten");
        assert_eq!(it.kind, ItemKind::Image);
        assert_eq!(it.image, None);
    }

    #[test]
    fn undecoded_image_with_attr_dims_reserves_blank_box() {
        let out = lay(
            r#"<body style="margin:0"><img src="i.png" width="80" height="64" alt="x"></body>"#,
            40,
        );
        let img = out
            .rows
            .iter()
            .flat_map(|r| &r.items)
            .find(|it| it.kind == ItemKind::Image)
            .expect("reserved box");
        assert_eq!((img.width, img.height), (10, 4));
        assert_eq!(img.image, None, "no pixels yet — renderer paints blank");
    }

    #[test]
    fn width_percent_height_auto_image_scales_by_computed_width_not_attrs() {
        // erome.com /explore: a 250×250 thumbnail (`width`/`height` HTML
        // attrs) styled `width:100%;height:auto` inside a narrower card.
        // `height:auto` must resolve via the intrinsic ratio against the
        // CSS-computed width (176px → 176px, ratio 1:1), NOT the raw 250px
        // attribute value — the oversized box (250px = 16 rows) buried the
        // album title/username text painted below it (the atomic-image paint
        // rule lets a surviving image claim its whole box, even cells a
        // later sibling legitimately owns).
        let out = lay(
            r#"<body style="margin:0"><div style="width:176px">
               <img src="i.jpg" width="250" height="250" style="width:100%;height:auto" alt="x">
               </div></body>"#,
            40,
        );
        let (_, img) = first_image(&out);
        assert_eq!(
            (img.width, img.height),
            (22, 11),
            "176px computed width, height follows the 1:1 ratio — not the raw 250px attr"
        );
    }

    #[test]
    fn author_height_auto_overrides_only_the_height_presentational_hint() {
        // 9to5linux article hero shape: the HTML dimensions provide early
        // width/height and aspect-ratio hints, while the stylesheet constrains
        // width and explicitly returns height to auto. The author `height:auto`
        // outranks only the height hint; max-width then constrains the remaining
        // width hint and the auto height follows the decoded preferred ratio
        // (the attribute ratio is the pre-decode fallback).
        // Treating explicit auto as "no declaration" produced 40×50 cells:
        // width was clamped to the viewport but the raw 800px height survived.
        let images = img_sizes(&[("http://e.com/hero.webp", 80, 23)]);
        let out = lay_images(
            r#"<style>img { max-width:100%; height:auto }</style>
               <body style="margin:0">
                 <img src="hero.webp" width="1400" height="800">
               </body>"#,
            40,
            &images,
        );
        let (_, img) = first_image(&out);
        assert_eq!(
            (img.width, img.height),
            (40, 12),
            "the constrained width re-derives auto height through the preferred ratio"
        );
    }

    #[test]
    fn ratio_only_svg_sizes_to_the_containing_block() {
        // CSS 2.1 §10.3.2 rule 3: an <img> of a viewBox-only SVG (intrinsic
        // ratio, no intrinsic width/height) sized auto/auto takes its width
        // from the containing block — NOT the decoder's 150×150 default object
        // size (the archive.org media-icon "giant icon" bug). Here the CB is a
        // 80px div (10 cells); the decoder's fabricated natural is 19×9 cells.
        let svg = "data:image/svg+xml,%3csvg%20viewBox='0%200%20300%20300'%20xmlns='http://www.w3.org/2000/svg'%3e%3c/svg%3e";
        let mut images = HashMap::new();
        images.insert(svg.to_string(), (152u32, 144u32));
        let html = format!(
            r#"<body style="margin:0"><div style="width:80px"><img src="{svg}" alt="icon"></div></body>"#
        );
        let out = lay_images(&html, 60, &images);
        let img = out
            .rows
            .iter()
            .flat_map(|r| &r.items)
            .find(|it| it.kind == ItemKind::Image)
            .expect("image item");
        // 80px CB / 8px cell = 10 cells wide, square ratio → 80px/16 = 5 rows;
        // the 19×9-cell natural would be wrong.
        assert_eq!(
            (img.width, img.height),
            (10, 5),
            "rule 3: width = containing-block width, height from ratio"
        );
    }

    #[test]
    fn ratio_only_svg_flex_items_take_their_cross_size_through_the_view_box() {
        // CSS Flexbox 1 #algo-cross-item: an unstretched replaced flex item's
        // hypothetical cross size comes through its natural ratio. For a
        // viewBox-only SVG that is the viewBox's, not the decoder's default
        // object size: blog.google's 24px icons drew 24x12, or not at all.
        let svg = "data:image/svg+xml,%3csvg%20viewBox='0%200%2024%2024'%20xmlns='http://www.w3.org/2000/svg'%3e%3c/svg%3e";
        let images: ImageSizes = [(svg.to_string(), (300u32, 150u32))].into_iter().collect();
        for item in [
            format!("<img id=icon style='width:100%' src=\"{svg}\">"),
            format!("<i style='display:inline-flex;align-items:center'><img id=icon style='width:100%;height:100%' src=\"{svg}\"></i>"),
            "<svg id=icon style='width:100%;height:100%' viewBox='0 0 24 24'><path d='M0 0h24v24H0z'/></svg>".to_string(),
        ] {
            let dom = Dom::parse_document(&format!(
                "<body style='margin:0'><div style='display:flex;align-items:center;width:24px;height:24px'>{item}</div></body>"
            ));
            let layout = lay_out_graphical(
                &dom,
                &Url::parse("https://example.test/").unwrap(),
                Viewport::new(200., 100.),
                &[],
                &Default::default(),
                &images,
            );
            let icon = layout.boxes[&dom.get_by_id("icon").unwrap()];
            assert_eq!((icon.width, icon.height), (24., 24.), "{item}");
        }
    }

    #[test]
    fn external_ratio_only_svg_sizes_to_the_containing_block() {
        // An EXTERNAL ratio-only SVG (layout can't read its markup): the image
        // loader records its ratio by URL as it decodes it, and replaced sizing
        // reads that cache to apply rule 3. Unique URL — the cache is global.
        let url = "http://e.com/l2-ratio-only-icon-test.svg";
        crate::img::record_svg_intrinsic_metadata(
            url,
            br#"<svg viewBox="0 0 300 300" xmlns="http://www.w3.org/2000/svg"/>"#,
        );
        let mut images = HashMap::new();
        images.insert(url.to_string(), (152u32, 144u32));
        let out = lay_images(
            r#"<body style="margin:0"><div style="width:80px"><img src="l2-ratio-only-icon-test.svg" alt="v"></div></body>"#,
            60,
            &images,
        );
        let img = out
            .rows
            .iter()
            .flat_map(|r| &r.items)
            .find(|it| it.kind == ItemKind::Image)
            .expect("image item");
        assert_eq!(
            (img.width, img.height),
            (10, 5),
            "rule 3 via the external ratio-only cache"
        );
    }

    #[test]
    fn text_align_center_and_right() {
        let width = 160.0;
        let layout = lay_graphical(
            r#"<body style="margin:0"><p style="margin:0;text-align:center">mid</p><p style="margin:0;text-align:right">end</p></body>"#,
            width,
            &HashMap::new(),
        );
        let (mx, _, _) = graphical_text(&layout, "mid");
        let (ex, _, _) = graphical_text(&layout, "end");
        let style = crate::text::TextStyle::default();
        let mid_w = crate::text::shape("mid", &style).advance;
        let end_w = crate::text::shape("end", &style).advance;
        assert!((mx - (width - mid_w) / 2.0).abs() < 0.25, "mid x={mx}");
        assert!((ex - (width - end_w)).abs() < 0.25, "end x={ex}");
    }

    #[test]
    fn generated_block_boxes_align_their_lines_by_their_own_text_properties() {
        // CSS Pseudo 4 #generated-content: ::before/::after are fully
        // styleable, so their block containers' lines follow the
        // pseudo-element's text-align, text-indent and direction (CSS Text 3
        // #text-align-property), not the originating element's. Video.js
        // centers its big play glyph this way: an absolutely positioned
        // ::before inside a static inline placeholder.
        let width = 160.0;
        let layout = lay_graphical(
            r#"<style>
              div { position:relative; height:20px; margin:0 }
              #abs::before { content:"mid"; position:absolute; top:0; left:0; width:100%; text-align:center }
              #ins > span::before { content:"ins"; position:absolute; top:0; left:0; width:100%; text-align:right }
              #blk::before { content:"blk"; display:block; text-indent:10px }
              #rtl::before { content:"rtl"; display:block; direction:rtl }
            </style><body style="margin:0">
            <div id=abs></div><div id=ins><span></span></div><div id=blk></div><div id=rtl></div></body>"#,
            width,
            &HashMap::new(),
        );
        let style = crate::text::TextStyle::default();
        let w = |s: &str| crate::text::shape(s, &style).advance;
        let (mx, _, _) = graphical_text(&layout, "mid");
        assert!((mx - (width - w("mid")) / 2.0).abs() < 0.25, "mid x={mx}");
        let (ix, _, _) = graphical_text(&layout, "ins");
        assert!((ix - (width - w("ins"))).abs() < 0.25, "ins x={ix}");
        let (bx, _, _) = graphical_text(&layout, "blk");
        assert!((bx - 10.0).abs() < 0.25, "blk x={bx}");
        let (rx, _, _) = graphical_text(&layout, "rtl");
        assert!((rx - (width - w("rtl"))).abs() < 0.25, "rtl x={rx}");
    }

    #[test]
    fn legacy_center_aligns_overconstrained_descendant_blocks() {
        // WHATWG HTML Rendering §15.2/15.3.3: this is not merely inherited
        // text-align. A qualifying fixed-width descendant has its forced used
        // margin divided according to the nearest legacy alignment context.
        let html = r#"<body style="margin:0">
            <center><div id="centered" style="position:relative;left:-10px;width:100px;height:1px;margin:0"></div></center>
            <div style="text-align:center"><div id="css-only" style="width:100px;height:1px;margin:0"></div></div>
            <div align="right"><div id="right" style="width:100px;height:1px;margin:0"></div></div>
            <center><div id="excluded" align="left" style="width:100px;height:1px;margin:0"></div></center>
        </body>"#;
        let dom = Dom::parse_document(html);
        let layout = lay_graphical(html, 300.0, &HashMap::new());
        let x = |id: &str| layout.boxes[&dom.get_by_id(id).unwrap()].left;
        assert!((x("centered") - 90.0).abs() < 0.01);
        assert!((x("css-only") - 0.0).abs() < 0.01);
        assert!((x("right") - 200.0).abs() < 0.01);
        assert!((x("excluded") - 0.0).abs() < 0.01);
    }

    #[test]
    fn shrink_to_fit_boxes_size_percentage_iframes_by_the_default_object_size() {
        // css-sizing-3 §5.2.1 and HTML Rendering §15.4.1: a cyclic `80%`
        // iframe width is auto (300px) for the max-content contribution; its
        // nested document's content does not size it.
        let html = r#"<body style="margin:0"><span id=box style="display:inline-block">
            <iframe id=frame srcdoc="<p>tiny" width="80%" height="100" frameborder="0"></iframe>
            </span></body>"#;
        let dom = Dom::parse_document(html);
        let layout = lay_graphical(html, 1000.0, &HashMap::new());
        let width = |id: &str| layout.boxes[&dom.get_by_id(id).unwrap()].width;
        assert!((width("box") - 300.0).abs() < 1.0, "{}", width("box"));
        assert!((width("frame") - 240.0).abs() < 1.0, "{}", width("frame"));
    }

    #[test]
    fn embeds_are_replaced_boxes_and_objects_show_their_fallback() {
        // HTML Rendering #embedded-content-rendering-rules: an embed is a
        // replaced element whose width/height attributes map to the
        // dimension properties (#dimRendering), with the 300×150 default
        // object size. A hidden 0×0 player still yields a strut-high line
        // (CSS 2 §9.4.2). An embed with neither src nor type represents
        // nothing. HTML #the-object-element: until its resource is
        // available an object represents its fallback content; TRust never
        // fetches one, so every object shows its children, whatever the
        // data or type, instead of a blank box.
        let html = r#"<!DOCTYPE html><body style="margin:8px;font:16px/20px sans-serif">
            <style>p{margin:18px 0;height:20px}</style>
            <p id=p1></p><embed id=hidden src="a.mp3" width=0 height=0>
            <p id=p2></p><embed id=unsized src="a.mp3">
            <p id=p3></p>
            <div id=nothing><embed width=50 height=30></div>
            <div id=player><object id=obj data="a.mp3" width=0 height=0></object></div>
            <div id=sized><object id=page data="page.html" style="width:80px;height:40px;padding:5px">fallback</object></div>
            <div id=flash><object data="x.swf" type="application/x-shockwave-flash"><embed id=inner src="x.swf" width=40 height=20></object></div>
            <div id=png><object data="x.png"></object></div>
            <div id=svg><object type="image/svg+xml" data="logo.svg"><img id=logo src="logo.png" width=20 height=10></object></div>
            <div id=nodata><object>no data</object></div></body>"#;
        let dom = Dom::parse_document(html);
        let layout = lay_graphical(html, 800.0, &HashMap::new());
        let rect = |id: &str| layout.boxes[&dom.get_by_id(id).unwrap()];
        let gap = |a: &str, b: &str| rect(b).top - (rect(a).top + rect(a).height);
        assert_eq!(gap("p1", "p2"), 18.0 + 20.0 + 18.0, "the 0×0 embed's line");
        assert_eq!((rect("hidden").width, rect("hidden").height), (0.0, 0.0));
        assert_eq!(
            (rect("unsized").width, rect("unsized").height),
            (300.0, 150.0)
        );
        assert!(gap("p2", "p3") > 18.0 + 150.0 + 18.0, "{}", gap("p2", "p3"));
        assert_eq!(rect("nothing").height, 0.0, "no src and no type: no box");
        // Objects show their children: none for these two, so no box.
        assert_eq!(rect("player").height, 0.0);
        assert_eq!(rect("png").height, 0.0);
        graphical_text(&layout, "fallback");
        assert!(rect("sized").height < 25.0, "{}", rect("sized").height);
        // An unsupported plugin type falls back to the nested embed, and an
        // image object to its nested img.
        assert_eq!((rect("inner").width, rect("inner").height), (40.0, 20.0));
        assert_eq!((rect("logo").width, rect("logo").height), (20.0, 10.0));
        assert_eq!(rect("svg").height, 20.0);
        graphical_text(&layout, "no data");
    }

    #[test]
    fn inline_boxes_holding_blocks_take_no_sizing_properties() {
        // CSS 2 §§10.2/10.5 (and min/max, css-sizing-4 aspect-ratio): the
        // sizing properties do not apply to a non-replaced inline element,
        // even one split around block-level children (§9.2.1.1). A fallback
        // object's width/height attributes map to them (HTML #dimRendering),
        // so a Flash player's "get Flash" notice keeps the full width, as in
        // Chromium, instead of a 300×30 box; an author span likewise.
        let html = r#"<!DOCTYPE html><body style="margin:0;font:16px/20px sans-serif">
            <div style="width:500px"><object id=o width=300 height=30><param name=movie value=x.swf><div id=notice>Get Flash to see this player, and some more words to fill the line.</div></object></div>
            <div style="width:500px"><span id=s style="width:100px;height:30px;max-width:80px;min-height:90px;aspect-ratio:1"><div id=child>a block child of a sized span</div></span></div>
            <div style="width:500px"><object id=b width=300 height=30 style="display:block"><div>a block object keeps them</div></object></div>
            </body>"#;
        let dom = Dom::parse_document(html);
        let layout = lay_graphical(html, 800.0, &HashMap::new());
        let rect = |id: &str| layout.boxes[&dom.get_by_id(id).unwrap()];
        assert_eq!(
            dom.computed_value(dom.get_by_id("o").unwrap(), "width")
                .as_deref(),
            Some("300px")
        );
        assert_eq!((rect("notice").width, rect("notice").height), (500.0, 40.0));
        assert_eq!((rect("o").width, rect("o").height), (500.0, 40.0));
        assert_eq!((rect("child").width, rect("child").height), (500.0, 20.0));
        assert_eq!((rect("s").width, rect("s").height), (500.0, 20.0));
        // An ordinary block-level fallback object takes its hints.
        assert_eq!((rect("b").width, rect("b").height), (300.0, 30.0));
    }

    #[test]
    fn blockified_items_holding_blocks_take_their_sizing_properties() {
        // CSS Display 3 #transformations with css-flexbox-1 #flex-items and
        // css-grid-2 #grid-items: a flex or grid item's computed display is
        // blockified, so an inline element holding block children is a block
        // box there, not an inline box split around them (CSS 2 §9.2.1.1),
        // and its sizing properties apply (§10.2). YouTube's channel grid
        // (`ytd-rich-item-renderer`, default display inline, wrapping a flex
        // `div`) took its title's width instead of a third of the row.
        let html = r#"<!DOCTYPE html><body style="margin:0;font:16px/20px sans-serif">
            <div style="display:flex;flex-wrap:wrap;width:1090px;--per-row:3;--gap:16px">
                <x-item id=a style="width:calc(100%/var(--per-row) - var(--gap))"><div>a long title that is wider than nothing</div></x-item>
                <x-item id=b style="width:calc(100%/var(--per-row) - var(--gap))"><div>short</div></x-item>
                <span id=s style="width:200px;height:50px"><div>span</div></span>
                <object id=o width=300 height=30><div>fallback content of an object</div></object>
            </div>
            <div style="display:grid;grid-template-columns:400px"><span id=g style="width:150px;justify-self:start"><div>grid item</div></span></div>
            </body>"#;
        let dom = Dom::parse_document(html);
        let layout = lay_graphical(html, 1280.0, &HashMap::new());
        let rect = |id: &str| layout.boxes[&dom.get_by_id(id).unwrap()];
        let third = 1090.0 / 3.0 - 16.0;
        assert!(
            (rect("a").width - third).abs() < 0.01,
            "{}",
            rect("a").width
        );
        assert!(
            (rect("b").width - third).abs() < 0.01,
            "{}",
            rect("b").width
        );
        assert_eq!((rect("s").width, rect("s").height), (200.0, 50.0));
        assert_eq!((rect("o").width, rect("o").height), (300.0, 30.0));
        assert_eq!(rect("g").width, 150.0);
    }

    #[test]
    fn noembed_and_the_other_hidden_elements_have_no_box() {
        // HTML Rendering #hidden-elements: `area, base, basefont, datalist,
        // head, link, meta, noembed, noframes, param, rp, script, style,
        // template, title { display: none }`. An embed has a box in TRust,
        // so the noembed beside it inside an object's fallback must not show.
        let html = r#"<!DOCTYPE html><body style="margin:0;font:16px/20px sans-serif">
            <p><object><param id=p name=movie value=x.swf><embed id=e src="x.swf" width=40 height=20><noembed id=n>NOEMBED TEXT</noembed></object></p>
            <p><embed src="y.swf" width=10 height=10><noembed>NOEMBED TOP</noembed><basefont id=b></p>
            </body>"#;
        let dom = Dom::parse_document(html);
        let layout = lay_graphical(html, 800.0, &HashMap::new());
        let rect = |id: &str| layout.boxes[&dom.get_by_id(id).unwrap()];
        assert_eq!((rect("e").width, rect("e").height), (40.0, 20.0));
        for id in ["n", "p", "b"] {
            assert_eq!(
                dom.cssom_resolved_value(dom.get_by_id(id).unwrap(), "display")
                    .as_deref(),
                Some("none"),
                "{id}"
            );
        }
        assert!(
            !layout.paint.primitives.iter().any(|primitive| matches!(
                primitive,
                crate::render::Primitive::GlyphRun { shaped, .. } if shaped.text.contains("NOEMBED")
            )),
            "noembed is display:none"
        );
    }

    #[test]
    fn quirks_percentage_heights_skip_auto_height_blocks() {
        // Quirks Mode #the-percentage-height-calculation-quirk: auto-height
        // block containers are skipped up to the body, which (with the root)
        // fills the 600px viewport less its 8px margins; a definite ancestor
        // or a flex container ends the walk. Standards mode keeps `auto`.
        let body = r#"<body><div id=half style="height:50%"></div>
            <div style="border:2px solid"><div id=nested style="height:25%"></div></div>
            <div style="height:200px"><div style="padding:4px"><div id=definite style="height:50%"></div></div></div>
            <div style="display:flex"><div id=flex style="height:30%"></div></div></body>"#;
        for (doctype, half, nested, definite) in [
            ("", 292.0, 146.0, 100.0),
            ("<!DOCTYPE html>", 0.0, 0.0, 0.0),
        ] {
            let html = format!("{doctype}{body}");
            let dom = Dom::parse_document(&html);
            let layout = lay_graphical(&html, 800.0, &HashMap::new());
            let height = |id: &str| layout.boxes[&dom.get_by_id(id).unwrap()].height;
            assert!(
                (height("half") - half).abs() < 0.01,
                "{doctype}: {}",
                height("half")
            );
            assert!(
                (height("nested") - nested).abs() < 0.01,
                "{doctype}: {}",
                height("nested")
            );
            assert!(
                (height("definite") - definite).abs() < 0.01,
                "{}",
                height("definite")
            );
            assert!(height("flex").abs() < 0.01, "{}", height("flex"));
        }
        // The html/body fill quirks size only that basis (as in Gecko): the
        // boxes themselves keep their content height.
        let html = r#"<body style="margin:10px"><p style="margin:0;height:20px">x</p></body>"#;
        let dom = Dom::parse_document(html);
        let layout = lay_graphical(html, 800.0, &HashMap::new());
        let root = dom.document_element().unwrap();
        let body = dom
            .child_iter(root)
            .find(|&child| dom.tag_name(child) == Some("body"))
            .unwrap();
        assert!((layout.boxes[&body].height - 20.0).abs() < 0.01);
        assert!((layout.boxes[&root].height - 40.0).abs() < 0.01);
    }

    #[test]
    fn table_heights_are_minimums_and_tables_grow_their_rows() {
        // HTML Rendering #tables-2 maps the height attributes; CSS 2.2
        // §17.5.3 makes row and cell heights minimums; CSS Tables 3
        // #height-distribution-algorithm gives a taller table's extra height
        // to its auto-height rows (here in proportion, as Gecko does). The
        // expected heights were measured in LibreWolf 153.
        let body = r#"<body style="margin:0">
            <table cellspacing=0 cellpadding=0 style="width:400px"><tr><td id=a height=100>x</td><td>y</td></tr>
            <tr height=60><td id=b>z</td><td height=20><div style="height:80px"></div></td></tr></table>
            <table height=300 cellspacing=0 cellpadding=0><tr><td id=c>a</td></tr><tr><td id=d height=50>b</td></tr></table>
            <table height=200 cellspacing=0 cellpadding=0><tr><td id=e><div style="height:55px"></div></td></tr>
            <tr><td id=f><div style="height:18px"></div></td></tr></table>
            <table cellspacing=0 cellpadding=0><tr><td id=g height=100 style="padding:10px">x</td></tr></table></body>"#;
        for (doctype, padded) in [("", 100.0), ("<!DOCTYPE html>", 120.0)] {
            let html = format!("{doctype}{body}");
            let dom = Dom::parse_document(&html);
            let layout = lay_graphical(&html, 800.0, &HashMap::new());
            let height = |id: &str| layout.boxes[&dom.get_by_id(id).unwrap()].height;
            for (id, expected) in [
                ("a", 100.0),
                ("b", 80.0),
                ("c", 250.0),
                ("d", 50.0),
                ("e", 55.0 + 127.0 * 55.0 / 73.0),
                ("f", 18.0 + 127.0 * 18.0 / 73.0),
                // Quirks Mode #the-table-cell-height-box-sizing-quirk.
                ("g", padded),
            ] {
                assert!(
                    (height(id) - expected).abs() < 0.01,
                    "{doctype}{id}: {}",
                    height(id)
                );
            }
        }
    }

    #[test]
    fn quirks_mode_lines_without_text_in_the_block_ignore_its_line_height() {
        // Quirks Mode #the-blocks-ignore-line-height-quirk, in quirks and
        // limited-quirks documents: the block's strut sizes only lines with
        // text directly in it, so images stack without baseline gaps and a
        // small span sets its own line. Blank `<br>` lines remain. Heights
        // measured in LibreWolf 153.
        let body = r#"<body style="margin:0;font:16px sans-serif">
            <div id=a style="width:100px"><img width=20 height=20><br><a href=#><img width=20 height=20></a><br></div>
            <div id=b>x<br><br>y</div><div id=e>x</div>
            <div id=d style="font-size:40px;line-height:48px"><span style="font-size:10px;line-height:13px">small</span></div>
            <div id=f style="line-height:30px"><img width=20 height=20> <img width=20 height=20></div>
            <div id=g style="line-height:30px"> <img width=20 height=20> </div>"#;
        for (doctype, images, small) in [
            ("", 40.0, 13.0),
            (
                r#"<!DOCTYPE HTML PUBLIC "-//W3C//DTD HTML 4.01 Transitional//EN" "http://www.w3.org/TR/html4/loose.dtd">"#,
                40.0,
                13.0,
            ),
            ("<!DOCTYPE html>", 40.0 + 2.0 * 4.0, 48.0),
        ] {
            let html = format!("{doctype}{body}");
            let dom = Dom::parse_document(&html);
            let layout = lay_graphical(&html, 800.0, &HashMap::new());
            let height = |id: &str| layout.boxes[&dom.get_by_id(id).unwrap()].height;
            assert!(
                (height("a") - images).abs() < 3.0,
                "{doctype}: {}",
                height("a")
            );
            assert_eq!(height("d"), small, "{doctype}");
            // #the-line-height-calculation-quirk: an uncollapsed space
            // between images is text; collapsed edge spaces are not.
            assert_eq!(height("f"), 30.0, "{doctype}");
            assert_eq!(
                height("g"),
                if doctype == "<!DOCTYPE html>" {
                    30.0
                } else {
                    20.0
                }
            );
            assert_eq!(
                height("b"),
                3.0 * height("e"),
                "{doctype}: blank lines remain"
            );
        }
    }

    #[test]
    fn aligned_table_floats_preserve_width_and_leave_room_for_centered_table() {
        for doctype in ["", "<!doctype html>"] {
            let html = format!(
                r#"{doctype}<body style="margin:0">
                <table id=r align=Right width=8 height=1000 cellspacing=0 cellpadding=0><tr><td></td></tr></table>
                <table id=l align=LEFT width=8 height=1000 cellspacing=0 cellpadding=0><tr><td></td></tr></table>
                <table id=c align=center width=95%><tr><td>Content</td></tr></table>
                <table id=o align=left width=8 style="float:none;width:100px"><tr><td></td></tr></table>"#
            );
            let dom = Dom::parse_document(&html);
            let layout = lay_graphical(&html, 800.0, &HashMap::new());
            let rect = |id: &str| &layout.boxes[&dom.get_by_id(id).unwrap()];
            for (id, left, width) in [("r", 792., 8.), ("l", 0., 8.), ("c", 20., 760.)] {
                assert_eq!(rect(id).top, 0., "{doctype} {id}");
                assert_eq!(rect(id).left, left, "{doctype} {id}");
                assert_eq!(rect(id).width, width, "{doctype} {id}");
            }
            assert_eq!(rect("o").width, 100.);
            assert_eq!(
                dom.computed_style(dom.get_by_id("o").unwrap(), "float")
                    .as_deref(),
                Some("none")
            );
        }
    }

    #[test]
    fn quirks_mode_trims_cell_margins_and_resets_table_fonts() {
        // HTML Rendering #margin-collapsing-quirks and #tables-2, in quirks
        // mode only: a paragraph filling a cell loses its UA margins, the
        // body's first heading its top margin; a table does not inherit the
        // body's line-height or the alignment of a <center> around it.
        let body = r#"<body style="margin:0;font:16px/30px sans-serif"><h1 id=h style="font-size:20px">H</h1>
            <table cellspacing=0 cellpadding=0><tr><td id=a><p><span style="display:inline-block;height:50px;width:10px"></span></p></td>
            <td id=b><p id=x>x</p><p>y</p></td></tr></table>
            <center><table width=300 border=0 cellspacing=0 cellpadding=0><tr><td><span id=c>c</span></td></tr></table></center>
            <table width=300 align=center cellspacing=0 cellpadding=0><tr><td><span id=d>d</span></td></tr></table>
            <div style="text-align:right"><table width=300 cellspacing=0 cellpadding=0><tr><td><span id=e>e</span></td></tr></table></div>
            <table width=300 cellspacing=0 cellpadding=0><tr><th width=150><span id=f>f</span></th><td width=150 align=center><span id=g>g</span></td></tr></table></body>"#;
        for (doctype, quirks) in [("", true), ("<!doctype html>", false)] {
            let html = format!("{doctype}{body}");
            let dom = Dom::parse_document(&html);
            let layout = lay_graphical(&html, 700.0, &HashMap::new());
            let rect = |id: &str| &layout.boxes[&dom.get_by_id(id).unwrap()];
            if quirks {
                assert_eq!(rect("h").top, 0.0);
                // Gecko and Blink: 54 (the strut's descent at 16px).
                assert!(rect("a").height < 56.0, "p margins trimmed in a cell");
                assert!(
                    rect("x").height < 25.0,
                    "line-height:normal inside the table"
                );
                assert!(rect("c").left < 210.0, "<center> does not center cell text");
            } else {
                assert!(rect("h").top > 10.0);
                assert!(rect("a").height > 80.0);
                assert_eq!(rect("x").height, 30.0);
            }
            assert!(
                (200.0..210.0).contains(&rect("d").left),
                "{doctype}: align=center centers the table, not its text: {}",
                rect("d").left
            );
            // text-align aligns the table's text, not the table, and only
            // outside quirks mode (Gecko and Blink agree).
            let e = rect("e").left;
            assert!(
                if quirks {
                    e < 10.0
                } else {
                    (280.0..300.0).contains(&e)
                },
                "{e}"
            );
            assert!(
                (65.0..75.0).contains(&rect("f").left),
                "th centers its text"
            );
            assert!((215.0..225.0).contains(&rect("g").left), "td align=center");
        }
    }

    #[test]
    fn a_lone_br_is_an_empty_flex_or_grid_item() {
        // As in Gecko and Blink, a `<br>` with no text beside it becomes an
        // empty item: it takes no line in a column but does take a grid cell
        // and flex gaps. Next to text it breaks that text's anonymous item.
        let html = r#"<!doctype html><body style="margin:0;line-height:19px">
            <div style="display:flex;flex-direction:column"><div id=a style="height:20px"></div><br><br><div id=b style="height:20px"></div></div>
            <div style="display:grid;grid-template-columns:50px 50px 50px"><div style="height:20px"></div><br><div id=c style="height:20px"></div></div>
            <div style="display:flex;gap:10px"><div style="width:50px;height:20px"></div><br><div id=d style="width:50px;height:20px"></div></div>
            <div id=e style="display:flex">text<br>more</div></body>"#;
        let dom = Dom::parse_document(html);
        let layout = lay_graphical(html, 800.0, &HashMap::new());
        let rect = |id: &str| &layout.boxes[&dom.get_by_id(id).unwrap()];
        assert_eq!(rect("b").top - rect("a").top, 20.0);
        assert_eq!(rect("c").left, 100.0);
        assert_eq!(rect("d").left, 70.0);
        assert_eq!(rect("e").height, 38.0, "text<br>more keeps two lines");
    }

    #[test]
    fn words_continue_across_inline_box_boundaries() {
        // CSS Text 3 #line-breaking: an inline box boundary is not itself a
        // soft wrap opportunity. A word split across elements, or a link and
        // its following period, wraps as one unit; a hyphen still breaks.
        let html = r#"<!doctype html><body style="margin:0;font:10px/10px monospace">
            <p style="margin:0;width:70px">aaa bbb <span id=a>ccc</span><b id=b>ddd</b></p>
            <p style="margin:0;width:70px">aaa bbb <a id=c href=#>ccc</a><i id=d>.</i></p>
            <p style="margin:0;width:70px">aaa bbb <span id=e>cc-</span><b id=f>ddd</b></p>
            <p style="margin:0;width:70px">aaa bbb <span id=g>ccc</span> <b id=h>ddd</b></p></body>"#;
        let dom = Dom::parse_document(html);
        let layout = lay_graphical(html, 800.0, &HashMap::new());
        let line = |id: &str| {
            let b = &layout.boxes[&dom.get_by_id(id).unwrap()];
            let p = dom.parent_flat(dom.get_by_id(id).unwrap()).unwrap();
            ((b.top - layout.boxes[&p].top) / 10.0).round() as i32
        };
        assert_eq!((line("a"), line("b")), (1, 1), "a split word moves whole");
        assert_eq!(
            (line("c"), line("d")),
            (1, 1),
            "the period stays with its link"
        );
        assert_eq!((line("e"), line("f")), (0, 1), "a hyphen allows the break");
        assert_eq!((line("g"), line("h")), (0, 1), "a space allows the break");
    }

    #[test]
    fn a_fixed_cell_width_is_its_columns_preferred_width() {
        // In automatic table layout a cell's or column's fixed width replaces
        // the column's max-content preference, though never below its
        // min-content, and the column's other cells then wrap to it, as in
        // Gecko and Blink. Widths measured in LibreWolf 153.
        let html = r#"<!doctype html><body style="margin:0;font:16px sans-serif">
            <table cellspacing=0 cellpadding=0><tr><td id=a width=100>long long long long text here</td><td>x</td></tr></table>
            <table cellspacing=0 cellpadding=0><tr><td id=b width=100>short</td></tr><tr><td id=c>a much longer line of text in row two</td></tr></table>
            <table cellspacing=0 cellpadding=0><col width=100><tr><td id=d>col element long long long text</td></tr></table>
            <table cellspacing=0 cellpadding=0><tr><td id=e width=50>Unbreakablewordthatislong</td></tr></table>"#;
        let dom = Dom::parse_document(html);
        let layout = lay_graphical(html, 800.0, &HashMap::new());
        let width = |id: &str| layout.boxes[&dom.get_by_id(id).unwrap()].width;
        for id in ["a", "b", "c", "d"] {
            assert_eq!(width(id), 100.0, "{id}");
        }
        assert!(width("e") > 150.0, "min-content still wins: {}", width("e"));
    }

    #[test]
    fn table_column_preferences_and_later_fixed_cells_preserve_span_geometry() {
        // CSS Tables 3 #computing-column-measures: columns and single-span
        // cells contribute before the spanning cell's percentage. A later
        // fixed cell must still constrain its column's max-content sizing.
        let html = r#"<!doctype html><style>body{margin:0}table{width:500px;border-spacing:0}td{padding:0;font:10px monospace}</style>
            <table id=a><col width="25%"><col width="100"><col>
            <tr><td id=a0>alpha beta gamma delta</td><td id=a1>red blue green</td><td id=a2>last column words</td></tr>
            <tr><td style="width:80px">short</td><td>x</td><td>y</td></tr>
            <tr><td id=as colspan=2 width="70%">long spanning item here</td><td>z</td></tr></table>
            <table id=b><tr><td width="25%" id=b0>alpha beta gamma delta</td><td width="100" id=b1>red blue green</td><td id=b2>last column words</td></tr>
            <tr><td style="width:80px">short</td><td>x</td><td>y</td></tr>
            <tr><td id=bs colspan=2 width="70%">long spanning item here</td><td>z</td></tr></table>"#;
        let dom = Dom::parse_document(html);
        let layout = lay_graphical(html, 800.0, &HashMap::new());
        for (a, b) in [("a0", "b0"), ("a1", "b1"), ("a2", "b2"), ("as", "bs")] {
            let first = layout.boxes[&dom.get_by_id(a).unwrap()];
            let second = layout.boxes[&dom.get_by_id(b).unwrap()];
            assert!(first.width > 0.0, "{a}");
            assert!(
                (first.width - second.width).abs() < 0.01,
                "{a}: {}, {b}: {}",
                first.width,
                second.width
            );
        }
    }

    #[test]
    fn content_of_a_cell_taller_than_it_is_vertically_aligned() {
        // CSS 2.2 §17.5.3/§17.5.4: a cell's 'height' makes the cell taller,
        // and its content is aligned in the extra space (middle by default).
        let html = r#"<body style="margin:0"><table cellspacing=0 cellpadding=0><tr>
            <td height=100><div id=middle style="height:20px"></div></td>
            <td height=100 valign=bottom><div id=bottom style="height:20px"></div></td>
            <td height=100 valign=top><div id=top style="height:20px"></div></td></tr></table></body>"#;
        let dom = Dom::parse_document(html);
        let layout = lay_graphical(html, 800.0, &HashMap::new());
        let y = |id: &str| layout.boxes[&dom.get_by_id(id).unwrap()].top;
        assert_eq!((y("top"), y("middle"), y("bottom")), (0.0, 40.0, 80.0));
    }

    #[test]
    fn absolutely_positioned_boxes_transfer_height_through_aspect_ratio() {
        // CSS Sizing 4 #aspect-ratio-automatic: auto width, definite height
        // and a preferred aspect ratio give a ratio-determined width, in the
        // box-sizing box; measured against LibreWolf 153.
        let html = r#"<body style="margin:0"><div style="position:relative;height:200px">
            <div id=e style="position:absolute;top:10px;left:10px;height:100px;aspect-ratio:2/1"></div>
            <div id=g style="position:absolute;top:0;left:120px;height:40px;aspect-ratio:1/1;padding:5px;box-sizing:border-box"></div>
            <div id=c style="position:absolute;top:0;left:0;height:30px;aspect-ratio:1/1;padding:0 5px"></div></div></body>"#;
        let dom = Dom::parse_document(html);
        let layout = lay_graphical(html, 800.0, &HashMap::new());
        let width = |id: &str| layout.boxes[&dom.get_by_id(id).unwrap()].width;
        assert!((width("e") - 200.0).abs() < 0.01, "{}", width("e"));
        assert!((width("g") - 40.0).abs() < 0.01, "{}", width("g"));
        // content-box: the 30px content height gives 30px of content width.
        assert!((width("c") - 40.0).abs() < 0.01, "{}", width("c"));
    }

    #[test]
    fn inline_blocks_and_floats_transfer_height_through_aspect_ratio() {
        // CSS Sizing 4 #aspect-ratio-automatic: an auto-width inline-block or
        // float with a definite height and a preferred ratio sizes like a
        // replaced element with that ratio (CSS 2 §10.3.10/§10.3.6 → §10.3.2),
        // in the box-sizing box, then min/max apply; a shrink-to-fit parent
        // measures the same width. Generated ::before icons are the common
        // case. Gecko and Blink agree on every width.
        let html = r#"<!DOCTYPE html><body style="margin:0;font:16px/20px sans-serif">
            <style>.ib{display:inline-block;height:15px;aspect-ratio:1/1}
            #c::before{display:inline-block;height:15px;aspect-ratio:1/1;content:"";
                background:blue}</style>
            <p>a<span class=ib id=a></span>b</p>
            <p>c<span class=ib id=b style="aspect-ratio:2/1"></span>d</p>
            <p id=c>e</p>
            <p><span id=d style="float:left;height:15px;aspect-ratio:1/1"></span>f</p>
            <div id=w style="float:left;clear:left"><span class=ib></span></div>
            <div style="float:left;clear:left"><span class=ib id=bb
                style="padding:0 5px;box-sizing:border-box;aspect-ratio:2/1"></span></div>
            <div style="float:left;clear:left"><span class=ib id=mx style="max-width:8px"></span></div>
            <div style="float:left;clear:left"><span class=ib id=txt style="height:5px">wide text</span></div>
            <div id=blk style="clear:left;height:50px;aspect-ratio:2/1;margin:auto"></div>
            </body>"#;
        let dom = Dom::parse_document(html);
        let layout = lay_graphical(html, 800.0, &HashMap::new());
        let width = |id: &str| layout.boxes[&dom.get_by_id(id).unwrap()].width;
        for (id, expected) in [
            ("a", 15.0),
            ("b", 30.0),
            ("d", 15.0),
            ("w", 15.0),
            ("bb", 30.0),
            ("mx", 8.0),
            // A block-level box is sized the same way (CSS 2 §10.3.4 →
            // §10.3.2), its auto margins then centering it.
            ("blk", 100.0),
        ] {
            assert!((width(id) - expected).abs() < 0.01, "{id}: {}", width(id));
        }
        assert_eq!(layout.boxes[&dom.get_by_id("blk").unwrap()].left, 350.0);
        // #aspect-ratio-minimum: content wider than the ratio still fits.
        assert!(width("txt") > 30.0, "{}", width("txt"));
        use crate::render::{PaintBrush, PaintColor, PaintShape, Primitive};
        let mut blue_squares = layout
            .paint
            .primitives
            .iter()
            .filter_map(|command| match command {
                Primitive::Fill {
                    shape: PaintShape::Rect(rect),
                    brush: PaintBrush::Solid(PaintColor::Rgba(0, 0, 255, 255)),
                } => Some(*rect),
                _ => None,
            });
        let square = blue_squares.next().expect("generated blue square");
        assert!(blue_squares.next().is_none());
        assert_eq!((square.width, square.height), (15.0, 15.0));
        let frame = crate::render::headless::render_paint(
            &layout.paint,
            crate::core::CssSize::new(800.0, 600.0),
        )
        .unwrap();
        let overlap = |start: f32, size: f32, pixel: u32| {
            let start = f64::from(start);
            let pixel = f64::from(pixel);
            ((start + f64::from(size)).min(pixel + 1.0) - start.max(pixel)).max(0.0)
        };
        // Compositing 1 #simplealphacompositing: opaque blue on white keeps
        // blue and alpha at 255. Red and green show the uncovered fraction.
        // A single rounded 8-bit channel contributes at most half a unit
        // of error per partially covered pixel. Fully covered pixels are exact.
        let mut blue_coverage = 0.0;
        let mut rounding_budget = 0.0;
        for (index, &[r, g, b, a]) in frame.pixels.as_chunks::<4>().0.iter().enumerate() {
            let [x, y] = [
                index as u32 % frame.size.width,
                index as u32 / frame.size.width,
            ];
            let coverage = overlap(square.x, square.width, x) * overlap(square.y, square.height, y);
            if coverage == 0.0 {
                assert_eq!(r, b, "unexpected blue at {x},{y}");
                continue;
            }
            assert_eq!((r, b, a), (g, 255, 255), "{x},{y}");
            let channel_error = (f64::from(r) - 255.0 * (1.0 - coverage)).abs();
            assert!(channel_error <= 0.5, "{x},{y}: {channel_error}");
            blue_coverage += f64::from(b - r);
            if coverage < 1.0 {
                rounding_budget += 0.5;
            }
        }
        assert!((blue_coverage - 225.0 * 255.0).abs() <= rounding_budget);
    }

    #[test]
    fn aspect_ratio_transfers_min_and_max_heights_to_auto_widths() {
        // CSS Sizing 4 #aspect-ratio-automatic sizes an auto width like a
        // replaced element's (CSS 2 §10.3.2 from the used, min/max-clamped
        // height), and #aspect-ratio-size-transfers carries definite
        // min/max heights through the ratio to an indefinite min/max width:
        // a transferred maximum also caps the automatic minimum
        // (#aspect-ratio-minimum). Chromium gives every size below.
        let html = r#"<!DOCTYPE html><body style="margin:0;font:13px/16px sans-serif">
            <p><span id=a style="display:inline-block;height:80px;max-height:40px;aspect-ratio:1"></span></p>
            <p><span id=b style="display:inline-block;height:20px;min-height:40px;aspect-ratio:2"></span></p>
            <p><span id=c style="display:inline-block;min-height:50px;aspect-ratio:1"></span></p>
            <p><span id=d style="display:inline-block;max-height:20px;aspect-ratio:1">some wide text here</span></p>
            <div id=e style="aspect-ratio:2;max-height:50px">block</div>
            <div id=f style="aspect-ratio:2;height:100px;max-height:50px">block</div>
            <div><span id=g style="float:left;height:80px;max-height:30px;aspect-ratio:1"></span></div>
            <div style="clear:both;float:left"><span id=h style="display:inline-block;min-height:50px;aspect-ratio:1"></span></div>
            <p style="clear:both"><span id=i style="display:inline-block;height:20px;min-height:40px;min-width:10px;aspect-ratio:2"></span></p>
            </body>"#;
        let dom = Dom::parse_document(html);
        let layout = lay_graphical(html, 800.0, &HashMap::new());
        let size = |id: &str| {
            let rect = layout.boxes[&dom.get_by_id(id).unwrap()];
            (rect.width, rect.height)
        };
        for (id, expected) in [
            ("a", (40.0, 40.0)),
            ("b", (80.0, 40.0)),
            ("c", (50.0, 50.0)),
            ("d", (20.0, 20.0)),
            ("e", (100.0, 50.0)),
            ("f", (100.0, 50.0)),
            ("h", (50.0, 50.0)),
            ("i", (80.0, 40.0)),
        ] {
            assert_eq!(size(id), expected, "{id}");
        }
        // A float's auto width comes from its used height the same way.
        assert_eq!(size("g"), (30.0, 30.0));
        // The shrink-to-fit parent measures the transferred minimum.
        let parent = dom.parent_flat(dom.get_by_id("h").unwrap()).unwrap();
        assert_eq!(layout.boxes[&parent].width, 50.0);
    }

    #[test]
    fn floats_obey_min_and_max_heights() {
        // CSS 2 §10.7: min-height and max-height apply to floats, clamping a
        // definite height and an automatic (content) one alike.
        let html = r#"<!DOCTYPE html><body style="margin:0;font:16px/20px sans-serif">
            <div id=a style="float:left;width:50px;height:80px;max-height:30px"></div>
            <div id=b style="float:left;width:50px;height:20px;min-height:40px"></div>
            <div id=c style="float:left;width:50px;min-height:40px"></div>
            <div id=d style="float:left;width:50px;max-height:30px">one<br>two<br>three</div>
            </body>"#;
        let dom = Dom::parse_document(html);
        let layout = lay_graphical(html, 800.0, &HashMap::new());
        let height = |id: &str| layout.boxes[&dom.get_by_id(id).unwrap()].height;
        for (id, expected) in [("a", 30.0), ("b", 40.0), ("c", 40.0), ("d", 30.0)] {
            assert_eq!(height(id), expected, "{id}");
        }
    }

    #[test]
    fn percentage_heights_transfer_through_aspect_ratio_into_shrink_to_fit_parents() {
        // css-sizing-4 #aspect-ratio-size-transfers (its first example): a
        // percentage height that resolves against a shrink-to-fit parent's
        // definite height sizes the child's auto width through its ratio,
        // in the parent's intrinsic size contribution and final layout
        // alike. Against an auto-height parent it behaves as auto (CSS 2
        // §10.5), so the ratio then gives the height from the width.
        let html = r#"<!DOCTYPE html><body style="margin:0;font:13px/16px sans-serif">
            <p><span id=a style="display:inline-block;height:60px"><span style="display:block;height:50%;aspect-ratio:2"></span></span>|</p>
            <div id=b style="float:left;height:100px"><div style="height:100%;aspect-ratio:1">content</div></div>
            <div id=c style="float:left;clear:left"><div id=ci style="height:100%;aspect-ratio:1">content</div></div>
            <div id=d style="float:left;clear:left;height:80px;max-height:40px"><div style="height:100%;aspect-ratio:1"></div></div>
            <div id=e style="float:left;clear:left;height:60px;box-sizing:border-box;padding:10px"><div style="height:50%;aspect-ratio:2"></div></div>
            <p style="clear:both"><span id=f style="display:inline-block;height:40px"><span style="display:inline-block;height:100%;aspect-ratio:1"></span></span>|</p>
            </body>"#;
        let dom = Dom::parse_document(html);
        let layout = lay_graphical(html, 800.0, &HashMap::new());
        let size = |id: &str| {
            let rect = layout.boxes[&dom.get_by_id(id).unwrap()];
            (rect.width, rect.height)
        };
        for (id, expected) in [
            ("a", (60.0, 60.0)),
            ("b", (100.0, 100.0)),
            ("d", (40.0, 40.0)),
            ("e", (60.0, 60.0)),
            ("f", (40.0, 40.0)),
        ] {
            assert_eq!(size(id), expected, "{id}");
        }
        let (width, height) = size("c");
        assert!(width > 30.0 && width < 80.0, "{width}");
        assert_eq!(height, width, "the content width through the ratio");
        assert_eq!(size("ci"), (width, width));
    }

    #[test]
    fn image_dimension_attributes_accept_percentages() {
        // HTML #maps-to-the-dimension-property: width="25%" is 25% of the
        // containing block; a percentage height against an auto-height
        // block behaves as auto (the natural ratio then applies), and only
        // pixel pairs form an aspect ratio. Measured against LibreWolf 153.
        let html = r#"<!DOCTYPE html><body style="margin:0"><div style="width:400px">
            <img id=a src="http://e.com/r.png" width="25%"><br>
            <img id=b src="http://e.com/r.png" width="50%" height="10"><br>
            <img id=c src="http://e.com/r.png" width=" 30.5px"><br>
            <img id=d src="http://e.com/r.png" width="60" height="60%"></div></body>"#;
        let dom = Dom::parse_document(html);
        let images: ImageSizes = [("http://e.com/r.png".to_string(), (40, 20))]
            .into_iter()
            .collect();
        let layout = lay_graphical(html, 600.0, &images);
        let size = |id: &str| {
            let rect = layout.boxes[&dom.get_by_id(id).unwrap()];
            (rect.width, rect.height)
        };
        assert_eq!(size("a"), (100.0, 50.0));
        assert_eq!(size("b"), (200.0, 10.0));
        assert_eq!(size("c"), (30.5, 15.25));
        assert_eq!(size("d"), (60.0, 30.0));
    }

    #[test]
    fn line_heights_below_the_content_area_use_negative_leading() {
        // CSS 2.2 §10.8.1: with line-height smaller than the font's ascent +
        // descent, the half-leading is negative and each line box is still
        // exactly line-height tall (LibreWolf: 26px and 2 x 10px).
        let html = r#"<!DOCTYPE html><body style="margin:0">
            <div id=one style="font:64px/26px sans-serif">abc</div>
            <div id=two style="font:20px/10px sans-serif;width:60px">Xg Xg Xg Xg</div>
            <div id=zero style="font:40px/0 sans-serif">Xg</div></body>"#;
        let dom = Dom::parse_document(html);
        let layout = lay_graphical(html, 800.0, &HashMap::new());
        let height = |id: &str| layout.boxes[&dom.get_by_id(id).unwrap()].height;
        assert!((height("one") - 26.0).abs() < 0.01, "{}", height("one"));
        assert!((height("two") - 20.0).abs() < 0.01, "{}", height("two"));
        assert!(height("zero").abs() < 0.01, "{}", height("zero"));
    }

    #[test]
    fn framesets_split_the_viewport_by_cols_and_rows() {
        // HTML Rendering #frames-and-framesets: absolute, percentage and
        // relative (`*`) dimensions split the viewport row by row; a nested
        // frameset splits its own rectangle and noframes is not rendered.
        let html = r#"<frameset cols="100,*" rows="50%,*"><frame id=a><frame id=b>
            <frameset id=n rows="1*,3*"><frame id=c><frame id=d></frameset>
            <noframes id=no>no frames</noframes></frameset>"#;
        let dom = Dom::parse_document(html);
        let layout = lay_graphical(html, 800.0, &HashMap::new());
        let rect = |id: &str| {
            let r = layout.boxes[&dom.get_by_id(id).unwrap()];
            (r.left, r.top, r.width, r.height)
        };
        assert_eq!(rect("a"), (0.0, 0.0, 100.0, 300.0));
        assert_eq!(rect("b"), (100.0, 0.0, 700.0, 300.0));
        assert_eq!(rect("n"), (0.0, 300.0, 100.0, 300.0));
        assert_eq!(rect("c"), (0.0, 300.0, 100.0, 75.0));
        assert_eq!(rect("d"), (0.0, 375.0, 100.0, 225.0));
        assert!(!layout.boxes.contains_key(&dom.get_by_id("no").unwrap()));
    }

    #[test]
    fn text_align_last_aligns_the_last_and_forced_lines() {
        // CSS Text 3 #text-align-last-property: it aligns the last line and
        // lines before a forced break; `auto` follows text-align, except
        // that justified text ends start-aligned.
        let html = r#"<!doctype html><body style="margin:0;font:16px/20px sans-serif">
            <div style="width:400px;text-align-last:justify"><span id=a style="display:inline-block;width:40px;height:10px"></span>
            <span id=b style="display:inline-block;width:40px;height:10px"></span></div>
            <div style="width:300px;text-align:center;text-align-last:right"><span id=c>alpha</span><br><span id=d>beta</span></div>
            <div style="width:300px;text-align:justify"><span id=e>x</span></div></body>"#;
        let dom = Dom::parse_document(html);
        let layout = lay_graphical(html, 500.0, &HashMap::new());
        let rect = |id: &str| layout.boxes[&dom.get_by_id(id).unwrap()];
        assert_eq!(rect("a").left, 0.0);
        assert_eq!(
            rect("b").left + rect("b").width,
            400.0,
            "justified to the end"
        );
        assert_eq!(
            rect("c").left + rect("c").width,
            300.0,
            "before a forced break"
        );
        assert_eq!(rect("d").left + rect("d").width, 300.0, "the last line");
        assert_eq!(rect("e").left, 0.0);
    }

    #[test]
    fn a_table_height_is_a_minimum() {
        // CSS 2 §17.5.3: a table's 'height' is treated as a minimum; rows
        // and captions that need more make it taller (Gecko and Blink: 319
        // and 300), and the content below starts after them.
        let html = r#"<!doctype html><body style="margin:0">
            <table id=a height=100 cellspacing=0 cellpadding=0><tr><td>x</td></tr><tr><td><div style="height:300px;width:20px"></div></td></tr></table>
            <table id=b style="height:100px" cellspacing=0 cellpadding=0><tr><td><div style="height:300px;width:20px"></div></td></tr></table>
            <div id=after>after</div></body>"#;
        let dom = Dom::parse_document(html);
        let layout = lay_graphical(html, 400.0, &HashMap::new());
        let rect = |id: &str| layout.boxes[&dom.get_by_id(id).unwrap()];
        assert!(rect("a").height > 300.0, "{}", rect("a").height);
        assert_eq!(rect("b").height, 300.0);
        assert_eq!(rect("after").top, rect("b").top + 300.0);
    }

    #[test]
    fn a_declared_cell_width_is_no_minimum() {
        // CSS Tables 3 #outer-min-content: a cell's declared width is its
        // preference, not its minimum, so an 800px table whose cells declare
        // 20 + 780px and hold a 435px block shrinks the declared ones
        // (Gecko and Blink: 800, the middle column 354).
        let html = r#"<body style="margin:0"><table id=t width=800 border=0 cellspacing=0 cellpadding=0><tr><td width=20>a</td>
            <td width=780 id=b><div style="width:300px;height:10px"></div></td><td id=c><div style="width:435px;height:10px"></div></td></tr></table></body>"#;
        let dom = Dom::parse_document(html);
        let layout = lay_graphical(html, 1024.0, &HashMap::new());
        let rect = |id: &str| layout.boxes[&dom.get_by_id(id).unwrap()];
        assert_eq!(rect("t").width, 800.0);
        assert_eq!(rect("c").width, 435.0);
        assert!((rect("b").width - 354.0).abs() < 3.0, "{}", rect("b").width);
    }

    #[test]
    fn flex_children_with_auto_insets_align_as_the_sole_flex_item() {
        // CSS Flexbox 1 #abspos-items and CSS Position 3 #staticpos-rect:
        // an absolutely positioned child of a flex container with auto
        // insets takes the static position of a sole flex item: its margin
        // box aligns in the container's content box by justify-content on
        // the main axis and its align-self on the cross axis, both flipped
        // for reversed axes. Values match Blink.
        let cases = [
            (
                "a",
                "justify-content:center;align-items:center",
                "",
                250.0,
                35.0,
            ),
            ("b", "flex-direction:row-reverse", "", 500.0, 0.0),
            (
                "c",
                "flex-direction:column;justify-content:center;align-items:flex-end",
                "",
                500.0,
                35.0,
            ),
            ("d", "flex-direction:column-reverse", "", 0.0, 70.0),
            ("e", "align-items:center", "align-self:flex-end", 0.0, 70.0),
            ("f", "flex-wrap:wrap-reverse", "", 0.0, 70.0),
            ("g", "justify-content:space-around", "", 250.0, 0.0),
            (
                "h",
                "justify-content:center;padding:10px 30px",
                "margin:5px 20px",
                250.0,
                15.0,
            ),
            (
                "i",
                "justify-content:center;align-items:center",
                "left:5px;top:6px",
                5.0,
                6.0,
            ),
            (
                "j",
                "justify-content:center;width:100px",
                "width:300px",
                -100.0,
                0.0,
            ),
        ];
        let body: String = cases
            .iter()
            .map(|(id, flex, child, _, _)| {
                format!(r#"<div class=f style="{flex}"><div class=c id={id} style="{child}"></div></div>"#)
            })
            .collect();
        let html = format!(
            r#"<!doctype html><style>*{{box-sizing:border-box}}body{{margin:0}}
            .f{{display:flex;position:relative;height:100px;width:600px}}
            .c{{position:absolute;width:100px;height:30px}}</style>{body}"#
        );
        let dom = Dom::parse_document(&html);
        let layout = lay_graphical(&html, 1024.0, &HashMap::new());
        for (id, _, _, x, y) in cases {
            let node = dom.get_by_id(id).unwrap();
            let parent = dom.node(node).parent.unwrap();
            let (rect, container) = (layout.boxes[&node], layout.boxes[&parent]);
            assert_eq!(
                (rect.left - container.left, rect.top - container.top),
                (x, y),
                "{id}"
            );
        }
    }

    #[test]
    fn reversed_flex_items_keep_physical_margins_and_writing_mode_alignment() {
        // CSS Flexbox 1 #flex-direction-property: a reversed container swaps
        // main-start and main-end, not an item's margins, so a negative
        // bottom margin still overlaps the container's bottom edge
        // (uuupah.neocities.org's column-reverse page). CSS Box Alignment 3
        // #positional-values: `start`/`end` (and `left`/`right` in a row)
        // name the container's own edges, unlike `flex-start`/`flex-end`.
        let html = r#"<!doctype html><style>body{margin:0}
            .f{display:flex;width:300px;height:200px}.i{width:50px;height:30px}</style>
            <div style="display:flex;flex-direction:column-reverse;width:200px">
              <div id=a style="height:50px;margin-bottom:-20px"></div><div id=b style="height:30px"></div></div>
            <div class=f style="flex-direction:row-reverse"><div class=i id=c style="margin:0 30px 0 10px"></div></div>
            <div class=f style="flex-direction:column-reverse;justify-content:start"><div class=i id=d></div></div>
            <div class=f style="flex-direction:column-reverse;justify-content:flex-start"><div class=i id=e></div></div>
            <div class=f style="flex-direction:column-reverse;justify-content:end"><div class=i id=g></div></div>
            <div class=f style="flex-direction:row-reverse;justify-content:left"><div class=i id=h></div></div>
            <div class=f style="flex-direction:row-reverse;justify-content:right"><div class=i id=j></div></div>
            <div class=f style="flex-direction:column;justify-content:right"><div class=i id=k></div></div>"#;
        let dom = Dom::parse_document(html);
        let layout = lay_graphical(html, 1024.0, &HashMap::new());
        let offset = |id: &str| {
            let node = dom.get_by_id(id).unwrap();
            let parent = dom.node(node).parent.unwrap();
            let (rect, container) = (layout.boxes[&node], layout.boxes[&parent]);
            (rect.left - container.left, rect.top - container.top)
        };
        assert_eq!(offset("a"), (0.0, 30.0));
        assert_eq!(offset("b"), (0.0, 0.0));
        assert_eq!(offset("c"), (220.0, 0.0));
        assert_eq!(offset("d"), (0.0, 0.0));
        assert_eq!(offset("e"), (0.0, 170.0));
        assert_eq!(offset("g"), (0.0, 170.0));
        assert_eq!(offset("h"), (0.0, 0.0));
        assert_eq!(offset("j"), (250.0, 0.0));
        assert_eq!(offset("k"), (0.0, 0.0));
    }

    #[test]
    fn leading_floats_sit_below_a_margin_collapsing_through_their_parent() {
        // CSS 2 §8.3.1: a parent's top margin collapses with its first in-flow
        // child's through the empty anonymous block holding preceding floats,
        // so the parent's content edge, and those floats, lie below the
        // child's margin. A border or a formatting-context root separates
        // them, as does earlier content. Values match Blink and Gecko.
        let html = r#"<!doctype html><style>body{margin:0;font:16px/20px sans-serif}
            .f{float:left;width:50px;height:30px}p{margin:16px 0}section{width:400px;margin-bottom:60px}</style>
            <section id=s1><div class=f id=f1></div><p id=p1>plain parent</p></section>
            <section id=s2 style="border-top:2px solid"><div class=f id=f2></div><p id=p2>bordered</p></section>
            <section id=s3 style="overflow:hidden"><div class=f id=f3></div><p id=p3>bfc</p></section>
            <section id=s4><p>first</p><div class=f id=f4></div><p id=p4>after content</p></section>
            <section id=s5><div style="height:10px"></div><div class=f id=f5></div><p id=p5 style="margin-top:30px">after a box</p></section>"#;
        let dom = Dom::parse_document(html);
        let layout = lay_graphical(html, 800.0, &HashMap::new());
        let top = |id: &str| layout.boxes[&dom.get_by_id(id).unwrap()].top;
        for (section, float, paragraph, expected) in [
            ("s1", "f1", "p1", (16.0, 0.0, 0.0)),
            ("s2", "f2", "p2", (96.0, 2.0, 18.0)),
            ("s3", "f3", "p3", (194.0, 0.0, 16.0)),
            ("s4", "f4", "p4", (306.0, 36.0, 36.0)),
            // After earlier content, the float-only box sits where it would
            // with a non-zero bottom border: above the next child's margin.
            ("s5", "f5", "p5", (422.0, 10.0, 40.0)),
        ] {
            let base = top(section);
            assert_eq!(
                (base, top(float) - base, top(paragraph) - base),
                expected,
                "{section}"
            );
        }
    }

    #[test]
    fn a_line_too_short_beside_floats_moves_below_them() {
        // CSS 2 §9.5: a line box shortened by floats so far that none of its
        // content fits moves down until some fits or no floats remain. "All"
        // fits a 25px gap between two floats; "good? Great!" does not, so its
        // line starts below them (Gecko and Blink), instead of overflowing
        // the gap one word per line.
        let html = r#"<!doctype html><body style="margin:0;font:16px/20px sans-serif">
            <div style="width:500px"><div style="height:60px;width:200px;float:left"></div>
            <div style="height:60px;width:275px;float:right"></div>
            <p id=p style="margin:0">All good? Great!</p></div>"#;
        let dom = Dom::parse_document(html);
        let layout = lay_graphical(html, 800.0, &HashMap::new());
        let p = layout.boxes[&dom.get_by_id("p").unwrap()];
        assert_eq!((p.top, p.height), (0.0, 80.0));
    }

    #[test]
    fn a_word_continued_by_punctuation_in_another_element_does_not_wrap() {
        // CSS Text 3 #line-breaking: an inline box boundary is no break
        // opportunity, and UAX #14 LB13 forbids one before a full stop. A
        // word continued by an element starting with "." overflows a narrow
        // box with it, as in Gecko and Blink, instead of wrapping alone.
        let html = r#"<!doctype html><style>body{margin:0;font:20px/30px sans-serif}
            div{width:60px}</style>
            <div id=a>abcdefg<i>.xyz</i></div>
            <div id=b>abcdefg<i style="margin-left:-5px">.xyz</i></div>
            <div id=c>abc<span style="font-size:10px">.xyz</span></div>
            <div id=d>abcdefg <i>.xyz</i></div>"#;
        let dom = Dom::parse_document(html);
        let layout = lay_graphical(html, 800.0, &HashMap::new());
        let height = |id: &str| layout.boxes[&dom.get_by_id(id).unwrap()].height;
        for id in ["a", "b"] {
            assert_eq!(height(id), 30.0, "{id}");
        }
        assert!(height("c") < 45.0, "one line: {}", height("c"));
        assert_eq!(height("d"), 60.0, "a space still lets it wrap");
    }

    #[test]
    fn multicol_moves_whole_blocks_into_balanced_columns() {
        // CSS Multi-column 1 #cf balances columns using the content's break
        // opportunities (CSS Fragmentation 3 #possible-breaks). Blocks that
        // fit in a column move whole, keeping their boxes, and each column
        // starts at its first block's top. Matches Gecko and Blink.
        let html = r#"<!doctype html><style>body{margin:0}
            .m{column-count:2;column-gap:20px;width:420px}
            .m div{height:30px;border-top:3px solid teal;background:pink}</style>
            <div class=m id=m><div id=a></div><div id=b></div><div id=c></div><div id=d></div><div id=e></div></div>"#;
        let dom = Dom::parse_document(html);
        let layout = lay_graphical(html, 800.0, &HashMap::new());
        let rect = |id: &str| layout.boxes[&dom.get_by_id(id).unwrap()];
        for (id, x, y) in [
            ("a", 0.0, 0.0),
            ("b", 0.0, 33.0),
            ("c", 0.0, 66.0),
            ("d", 220.0, 0.0),
            ("e", 220.0, 33.0),
        ] {
            let r = rect(id);
            assert_eq!(
                (r.left, r.top, r.width, r.height),
                (x, y, 200.0, 33.0),
                "{id}"
            );
        }
        assert_eq!(rect("m").height, 99.0);
    }

    #[test]
    fn multicol_honours_break_controls() {
        // CSS Fragmentation 3 #breaking-controls in a multi-column flow:
        // break-inside:avoid keeps a card in one column (the masonry idiom),
        // a forced break-before:column starts a column, break-after:avoid
        // removes a class A break, page breaks do nothing in continuous
        // media, and widows/orphans restrict class B breaks.
        let cards = |card: &str, extra: &str| {
            format!(
                "<!doctype html><style>body{{margin:0}}\
                 .m{{column-count:2;column-gap:20px;width:420px}}\
                 .m>div div{{height:20px}} {extra}</style><div class=m id=m>\
                 <div id=a{card}><div></div><div></div></div>\
                 <div id=b{card}><div id=b1></div><div id=b2></div></div>\
                 <div id=c{card}><div></div><div></div></div></div>"
            )
        };
        let left = |html: &str, id: &str| {
            let dom = Dom::parse_document(html);
            let layout = lay_graphical(html, 800.0, &HashMap::new());
            let r = layout.boxes[&dom.get_by_id(id).unwrap()];
            (r.left, r.top)
        };
        // (Line pieces sit a fraction below their line top: compare columns.)
        // Without controls the middle card splits across the columns.
        let html = cards("", "");
        assert_eq!(left(&html, "b1"), (0.0, 40.0));
        assert_eq!(left(&html, "b2"), (220.0, 0.0));
        // break-inside: avoid keeps each card whole.
        let html = cards(" style='break-inside:avoid'", "");
        assert_eq!(left(&html, "b1").0, left(&html, "b2").0);
        // The legacy page-break-inside shorthand sets break-inside.
        let html = cards(" style='page-break-inside:avoid'", "");
        assert_eq!(left(&html, "b1").0, left(&html, "b2").0);
        // A forced column break before the last card.
        let html = cards("", "#c{break-before:column}");
        assert_eq!(left(&html, "c"), (220.0, 0.0));
        assert_eq!(left(&html, "b2"), (0.0, 60.0));
        // A page break has no effect in a continuous multicol.
        let html = cards("", "#c{break-before:page}");
        assert_eq!(left(&html, "b2"), (220.0, 0.0));
        // Forced breaks propagate from a first child to its container.
        let html = cards("", "#c>div:first-child{break-before:always}");
        assert_eq!(left(&html, "c"), (220.0, 0.0));
        // widows:3 leaves no allowed break inside a four-line paragraph.
        let lines = |extra: &str| {
            format!(
                "<!doctype html><style>body{{margin:0}}\
                 .m{{column-count:2;column-gap:20px;width:420px;font:16px/20px monospace}}\
                 {extra}</style><div class=m><p style='margin:0'>\
                 <span id=l1>aaaa</span><br><span>bbbb</span><br><span>cccc</span><br>\
                 <span id=l4>dddd</span></p></div>"
            )
        };
        assert_eq!(left(&lines(""), "l4").0, 220.0);
        assert_eq!(left(&lines(".m{widows:3}"), "l4").0, 0.0);
    }

    #[test]
    fn constrained_multicol_fills_overflow_columns() {
        // css-multicol-1 #cf and #overflow-columns: a definite height is the
        // column height; column-fill:auto fills columns sequentially and
        // content beyond `column-count` columns continues in overflow
        // columns in the inline direction.
        let html = |fill: &str| {
            format!(
                "<!doctype html><style>body{{margin:0}}\
                 .m{{column-count:2;column-gap:20px;width:420px;height:40px;column-fill:{fill}}}\
                 .m div{{height:20px}}</style><div class=m id=m><div id=a></div><div id=b></div>\
                 <div id=c></div><div id=d></div><div id=e></div></div>"
            )
        };
        let rect = |html: &str, id: &str| {
            let dom = Dom::parse_document(html);
            let layout = lay_graphical(html, 800.0, &HashMap::new());
            let r = layout.boxes[&dom.get_by_id(id).unwrap()];
            (r.left, r.top)
        };
        let auto = html("auto");
        assert_eq!(rect(&auto, "b"), (0.0, 20.0));
        assert_eq!(rect(&auto, "c"), (220.0, 0.0));
        assert_eq!(rect(&auto, "e"), (440.0, 0.0), "an overflow column");
        assert_eq!(rect(&auto, "m").1, 0.0);
        // Balancing cannot exceed the height either.
        let balance = html("balance");
        assert_eq!(rect(&balance, "e"), (440.0, 0.0));
        // A flex item (an independently laid box) is a multicol container
        // too.
        let item = "<!doctype html><style>body{margin:0}</style><div style='display:flex'>\
                    <div style='column-count:2;column-gap:0;width:200px'>\
                    <div id=a style='height:20px'></div><div id=b style='height:20px'></div>\
                    </div></div>";
        assert_eq!(rect(item, "b"), (100.0, 0.0));
    }

    #[test]
    fn collapsed_table_tracks_give_up_their_space() {
        // CSS 2.2 §17.5.5 / CSS Tables 3 #visible-track: a collapsed row or
        // column (or group) is removed with its spacing; the remaining
        // tracks keep their sizes.
        let html = "<!doctype html><style>body{margin:0}table{border-spacing:2px}\
                    td{padding:0;width:30px;height:20px}</style><table id=t>\
                    <colgroup><col><col id=mid><col></colgroup>\
                    <tr><td id=a>a</td><td>b</td><td id=c>c</td></tr>\
                    <tr id=r2><td>d</td><td>e</td><td>f</td></tr>\
                    <tr><td id=g>g</td><td>h</td><td>i</td></tr></table>";
        let rects = |extra: &str| {
            let html = html.replace("</style>", &format!("{extra}</style>"));
            let dom = Dom::parse_document(&html);
            let layout = lay_graphical(&html, 800.0, &HashMap::new());
            ["t", "c", "g"].map(|id| {
                let r = layout.boxes[&dom.get_by_id(id).unwrap()];
                (r.left, r.top, r.width, r.height)
            })
        };
        let [table, c, g] = rects("");
        assert_eq!((c.0, g.1), (66.0, 46.0));
        assert_eq!((table.2, table.3), (98.0, 68.0));
        let [table, c, g] = rects("#r2{visibility:collapse}");
        assert_eq!(g.1, 24.0, "the third row moves up");
        assert_eq!(table.3, 46.0);
        assert_eq!(c.0, 66.0);
        let [table, c, _] = rects("#mid{visibility:collapse}");
        assert_eq!(c.0, 34.0, "the third column moves left");
        assert_eq!(table.2, 66.0);
    }

    #[test]
    fn local_background_layers_scroll_with_the_contents() {
        // CSS Backgrounds 3 #background-attachment: `local` positions and
        // paints a scroll container's layer over its scrollable overflow
        // area, inside its scroll; `scroll` stays with the scrollport.
        let gradient = |attachment: &str| {
            let html = format!(
                "<!doctype html><style>body{{margin:0}}</style>\
                 <div id=s style='overflow:auto;width:100px;height:50px;\
                 background:linear-gradient(red,blue) {attachment}'><div style='height:200px'></div></div>"
            );
            let dom = Dom::parse_document(&html);
            let layout = lay_graphical(&html, 800.0, &HashMap::new());
            let node = dom.get_by_id("s").unwrap();
            let mut scrolled = false;
            let mut found = None;
            for command in &layout.paint.primitives {
                match command {
                    crate::render::DisplayCommand::BeginScroll(id) if *id == node => {
                        scrolled = true
                    }
                    crate::render::DisplayCommand::EndScroll => scrolled = false,
                    crate::render::DisplayCommand::Fill {
                        brush: crate::render::PaintBrush::LinearGradient { start, end, .. },
                        ..
                    } if found.is_none() => found = Some((scrolled, end.y - start.y)),
                    _ => {}
                }
            }
            found.expect("a gradient layer")
        };
        let (scrolled, length) = gradient("local");
        assert!(scrolled, "a local layer paints inside the scroll");
        assert!((length - 200.0).abs() < 0.5, "{length}");
        let (scrolled, length) = gradient("scroll");
        assert!(!scrolled);
        assert!((length - 50.0).abs() < 0.5, "{length}");
    }

    #[test]
    fn overflow_positions_choose_safe_or_unsafe_alignment() {
        // CSS Box Alignment 3 #overflow-values: `safe` aligns an overflowing
        // subject as `start`; `unsafe` honors the position; the keywords
        // never discard the alignment itself.
        let left = |container: &str, item: &str| {
            let html = format!(
                "<!doctype html><style>body{{margin:0}}</style>\
                 <div style='display:flex;width:100px;height:50px;{container}'>\
                 <div id=i style='flex:none;width:160px;height:80px;{item}'></div></div>"
            );
            let dom = Dom::parse_document(&html);
            let layout = lay_graphical(&html, 800.0, &HashMap::new());
            let r = layout.boxes[&dom.get_by_id("i").unwrap()];
            (r.left, r.top)
        };
        assert_eq!(left("justify-content:center", "").0, -30.0);
        assert_eq!(left("justify-content:unsafe center", "").0, -30.0);
        assert_eq!(left("justify-content:safe center", "").0, 0.0);
        assert_eq!(left("justify-content:safe end", "").0, 0.0);
        assert_eq!(left("align-items:center", "").1, -15.0);
        assert_eq!(left("align-items:safe center", "").1, 0.0);
        assert_eq!(left("align-items:unsafe end", "").1, -30.0);
        assert_eq!(left("", "align-self:safe end").1, 0.0);
        // Fitting subjects align as their position says.
        let fit = |container: &str| {
            let html = format!(
                "<!doctype html><style>body{{margin:0}}</style>\
                 <div style='display:flex;width:100px;height:50px;{container}'>\
                 <div id=i style='flex:none;width:20px;height:10px'></div></div>"
            );
            let dom = Dom::parse_document(&html);
            let layout = lay_graphical(&html, 800.0, &HashMap::new());
            let r = layout.boxes[&dom.get_by_id("i").unwrap()];
            (r.left, r.top)
        };
        assert_eq!(
            fit("justify-content:safe center;align-items:safe end"),
            (40.0, 40.0)
        );
        // Grid content distribution.
        let grid = |content: &str| {
            let html = format!(
                "<!doctype html><style>body{{margin:0}}</style>\
                 <div style='display:grid;width:100px;grid-template-columns:160px;justify-content:{content}'>\
                 <div id=i style='height:10px'></div></div>"
            );
            let dom = Dom::parse_document(&html);
            let layout = lay_graphical(&html, 800.0, &HashMap::new());
            layout.boxes[&dom.get_by_id("i").unwrap()].left
        };
        assert_eq!(grid("safe center"), 0.0);
        assert_eq!(grid("safe end"), 0.0);
    }

    #[test]
    fn containment_types_apply_their_layout_effects() {
        // CSS Containment 2 #containment-layout, #containment-paint and
        // #containment-size.
        let rects = |html: &str, ids: &[&str]| {
            let dom = Dom::parse_document(html);
            let layout = lay_graphical(html, 800.0, &HashMap::new());
            ids.iter()
                .map(|id| {
                    let r = layout.boxes[&dom.get_by_id(id).unwrap()];
                    (r.left, r.top, r.width, r.height)
                })
                .collect::<Vec<_>>()
        };
        // Layout and paint containment: containing blocks for absolute and
        // fixed descendants, and independent formatting contexts.
        for contain in ["layout", "paint", "content", "strict"] {
            let html = format!(
                "<!doctype html><style>body{{margin:0}}</style>\
                 <div id=box style='contain:{contain};margin:20px 0 0 30px;width:100px;height:100px'>\
                 <div id=a style='position:absolute;left:5px;top:5px;width:10px;height:10px'></div>\
                 <div id=f style='position:fixed;right:0;bottom:0;width:10px;height:10px'></div></div>"
            );
            assert_eq!(
                rects(&html, &["a", "f"]),
                [(35.0, 25.0, 10.0, 10.0), (120.0, 110.0, 10.0, 10.0)],
                "contain:{contain}"
            );
        }
        let floats = "<!doctype html><style>body{margin:0}</style>\
                      <div id=box style='contain:layout'><div style='float:left;width:10px;height:50px'></div></div>\
                      <p id=p style='margin:0;height:5px'></p>";
        assert_eq!(rects(floats, &["box", "p"])[1].1, 50.0);
        // Size containment sizes the box as if empty; inline-size only in
        // the inline axis.
        let sized = |contain: &str| {
            format!(
                "<!doctype html><style>body{{margin:0}}</style>\
                 <div id=s style='contain:{contain};display:inline-block'>\
                 <div style='width:100px;height:50px'></div></div>"
            )
        };
        assert_eq!(
            rects(&sized("size"), &["s"])[0].2..=rects(&sized("size"), &["s"])[0].3,
            0.0..=0.0
        );
        let inline = rects(&sized("inline-size"), &["s"])[0];
        assert_eq!((inline.2, inline.3), (0.0, 50.0));
        // A size-contained image has no natural size or ratio; its
        // aspect-ratio and width still size it.
        let mut images = HashMap::new();
        images.insert(String::from("http://e.com/i.png"), (300u32, 100u32));
        let image = |style: &str| {
            let html = format!(
                "<!doctype html><style>body{{margin:0}}</style>\
                 <img id=i src=i.png style='{style}'>"
            );
            let dom = Dom::parse_document(&html);
            let layout = lay_graphical(&html, 800.0, &images);
            let r = layout.boxes[&dom.get_by_id("i").unwrap()];
            (r.width, r.height)
        };
        assert_eq!(image(""), (300.0, 100.0));
        assert_eq!(image("contain:size"), (0.0, 0.0));
        assert_eq!(image("contain:size;width:100px"), (100.0, 0.0));
        assert_eq!(
            image("contain:size;width:100px;aspect-ratio:1/1"),
            (100.0, 100.0)
        );
        // Not for non-atomic inline boxes or internal table boxes.
        let inline_box = "<!doctype html><style>body{margin:0}</style>\
                          <span style='contain:layout'><div id=a style='position:absolute;left:5px;top:5px;width:1px;height:1px'></div></span>";
        assert_eq!(rects(inline_box, &["a"])[0].0, 5.0);
    }

    #[test]
    fn size_contained_images_keep_dimension_attribute_ratio() {
        let html = r#"<!doctype html><style>
            body { margin:0 }
            img { height:auto; max-width:100%; contain-intrinsic-size:3000px 1500px }
        </style>
        <img id=photo loading=lazy sizes="auto, 100vw" width=550 height=671 src=i.png>
        <img id=block style="display:block" sizes=auto width=550 height=671 src=i.png>
        <div style="display:flex;align-items:start">
            <img id=flex sizes=auto width=550 height=671 src=i.png>
        </div>
        <div style="display:grid;align-items:start">
            <img id=grid sizes=auto width=550 height=671 src=i.png>
        </div>
        <picture><source width=400 height=300 srcset=i.png>
            <img id=selected sizes=auto width=100 height=200 src=fallback.png>
        </picture>
        <img id=override sizes=auto width=200 height=300 src=i.png style="aspect-ratio:2/1">
        <img id=reset sizes=auto width=200 height=300 src=i.png style="aspect-ratio:auto">
        <img id=percent sizes=auto width="50%" height=300 src=i.png>"#;
        let dom = Dom::parse_document(html);
        // The decoded resource deliberately has a different natural ratio.
        for images in [
            HashMap::new(),
            HashMap::from([("http://e.com/i.png".into(), (300, 100))]),
        ] {
            let layout = lay_graphical(html, 275.0, &images);
            for (id, expected) in [
                ("photo", (275.0, 335.5)),
                ("block", (275.0, 335.5)),
                ("flex", (275.0, 335.5)),
                ("grid", (275.0, 335.5)),
                ("selected", (275.0, 206.25)),
                ("override", (200.0, 100.0)),
                ("reset", (200.0, 1500.0)),
                ("percent", (137.5, 1500.0)),
            ] {
                let r = layout.boxes[&dom.get_by_id(id).unwrap()];
                assert_eq!((r.width, r.height), expected, "{id}");
            }
        }
    }

    #[test]
    fn contain_intrinsic_size_supplies_content_sizes_to_each_layout_context() {
        let html = "<!doctype html><style>body{margin:0}\
             .contained {contain:size; width:max-content; height:max-content; \
              contain-intrinsic-size:var(--size, 16px 23px); padding:3px}\
             .child {width:100px;height:50px}</style>\
             <div id=block class=contained><div class=child></div></div>\
             <div id=flex class=contained style='display:flex'><div class=child></div></div>\
             <div id=grid class=contained style='display:grid;grid-template-columns:140px'>\
               <div class=child></div></div>\
             <div style='display:flex;align-items:start'>\
               <span id=flex-item class=contained><span class=child style='display:block'></span></span>\
             </div>\
             <div style='display:grid;place-items:start'>\
               <span id=grid-item class=contained><span class=child style='display:block'></span></span>\
             </div>\
             <div id=min class=contained style='width:100px;min-height:30px'>\
               <div class=child></div></div>\
             <div id=vertical class=contained style='writing-mode:vertical-rl;\
               contain:inline-size; contain-intrinsic-inline-size:25px'>\
               <div class=child></div></div>\
             <img id=image class=contained src=i.png style='--size:19px 11px'>\
             <img id=partial class=contained src=i.png style='contain:inline-size'>\
             <canvas id=canvas class=contained width=100 height=50></canvas>\
             <iframe id=frame class=contained style='border:0'></iframe>\
             <select id=select class=contained style='padding:0;border:0'></select>\
             <div id=columns class=contained style='columns:60px 2; column-gap:5px;\
                contain-intrinsic-width:none'></div>";
        let dom = Dom::parse_document(html);
        let images = HashMap::from([(String::from("http://e.com/i.png"), (300, 100))]);
        let layout = lay_graphical(html, 800.0, &images);
        for (id, expected) in [
            ("block", (22.0, 29.0)),
            ("flex", (22.0, 29.0)),
            ("grid", (22.0, 29.0)),
            ("flex-item", (22.0, 29.0)),
            ("grid-item", (22.0, 29.0)),
            ("min", (106.0, 36.0)),
            ("vertical", (106.0, 31.0)),
            ("image", (25.0, 17.0)),
            ("partial", (22.0, 106.0)),
            ("canvas", (22.0, 29.0)),
            ("frame", (22.0, 29.0)),
            ("select", (16.0, 23.0)),
            ("columns", (131.0, 29.0)),
        ] {
            let rect = layout
                .boxes
                .get(&dom.get_by_id(id).unwrap())
                .unwrap_or_else(|| panic!("missing border box for {id}"));
            assert_eq!((rect.width, rect.height), expected, "{id}");
        }
    }

    #[test]
    fn paint_containment_clips_its_contents() {
        let html = "<!doctype html><style>body{margin:0}</style>\
                    <div style='contain:paint;width:50px;height:20px;margin-left:10px'>\
                    <div style='width:100px;height:40px;background:red'></div></div>";
        let layout = lay_graphical(html, 800.0, &HashMap::new());
        let clipped = layout.paint.primitives.iter().any(|command| {
            matches!(
                command,
                crate::render::DisplayCommand::PushClip(crate::render::PaintShape::Rect(rect))
                    if (rect.x, rect.y, rect.width, rect.height) == (10.0, 0.0, 50.0, 20.0)
            )
        });
        assert!(clipped, "{:?}", layout.paint.primitives);
    }

    #[test]
    fn column_span_all_splits_multicol_lines() {
        // css-multicol-1 #column-span: content before a spanner balances in
        // its own multi-column line, the spanner spans the content width,
        // and the content after it starts a new line; a spanner nested in
        // a block of the same formatting context spans too.
        for nest in [false, true] {
            let (open, close) = if nest {
                ("<section>", "</section>")
            } else {
                ("", "")
            };
            let html = format!(
                "<!doctype html><style>body{{margin:0}}\
                 .m{{column-count:2;column-gap:20px;width:420px}}</style><div class=m id=m>{open}\
                 <div id=a style='height:40px'></div><div id=b style='height:40px'></div>\
                 <h2 id=s style='column-span:all;margin:10px 0;height:30px'>S</h2>\
                 <div id=c style='height:20px'></div><div id=d style='height:20px'></div>{close}</div>"
            );
            let dom = Dom::parse_document(&html);
            let layout = lay_graphical(&html, 800.0, &HashMap::new());
            let rect = |id: &str| {
                let r = layout.boxes[&dom.get_by_id(id).unwrap()];
                (r.left, r.top, r.width, r.height)
            };
            assert_eq!(rect("a"), (0.0, 0.0, 200.0, 40.0), "nest {nest}");
            assert_eq!(rect("b"), (220.0, 0.0, 200.0, 40.0), "nest {nest}");
            assert_eq!(rect("s"), (0.0, 50.0, 420.0, 30.0), "nest {nest}");
            assert_eq!(rect("c"), (0.0, 90.0, 200.0, 20.0), "nest {nest}");
            assert_eq!(rect("d"), (220.0, 90.0, 200.0, 20.0), "nest {nest}");
            assert_eq!(rect("m").3, 110.0, "nest {nest}");
        }
    }

    #[test]
    fn column_rules_paint_between_columns_with_content() {
        // css-multicol-1 #column-gaps-and-rules: a rule in the middle of
        // each gap between two columns that both have content, the column
        // height long.
        let html = |rule: &str, blocks: usize| {
            format!(
                "<!doctype html><style>body{{margin:0}}\
                 .m{{column-count:3;column-gap:20px;width:440px;column-rule:{rule}}}\
                 .m div{{height:30px}}</style><div class=m id=m>{}</div>",
                "<div></div>".repeat(blocks)
            )
        };
        let rules = |html: &str| {
            let layout = lay_graphical(html, 800.0, &HashMap::new());
            layout
                .paint
                .primitives
                .iter()
                .filter_map(|command| match command {
                    crate::render::DisplayCommand::Fill {
                        shape,
                        brush: crate::render::PaintBrush::Solid(color),
                    } if *color == crate::render::PaintColor::Rgba(255, 0, 0, 255) => {
                        let points: Vec<crate::core::CssPoint> = match shape {
                            crate::render::PaintShape::Rect(rect) => vec![
                                crate::core::CssPoint::new(rect.x, rect.y),
                                crate::core::CssPoint::new(
                                    rect.x + rect.width,
                                    rect.y + rect.height,
                                ),
                            ],
                            crate::render::PaintShape::Path(elements) => elements
                                .iter()
                                .flat_map(|element| match element {
                                    crate::render::PathElement::MoveTo(p)
                                    | crate::render::PathElement::LineTo(p) => vec![*p],
                                    crate::render::PathElement::CurveTo(a, b, c) => {
                                        vec![*a, *b, *c]
                                    }
                                    _ => Vec::new(),
                                })
                                .collect(),
                            _ => Vec::new(),
                        };
                        let x0 = points.iter().map(|p| p.x).fold(f32::INFINITY, f32::min);
                        let y0 = points.iter().map(|p| p.y).fold(f32::INFINITY, f32::min);
                        let x1 = points.iter().map(|p| p.x).fold(f32::NEG_INFINITY, f32::max);
                        let y1 = points.iter().map(|p| p.y).fold(f32::NEG_INFINITY, f32::max);
                        Some((x0, y0, x1 - x0, y1 - y0))
                    }
                    _ => None,
                })
                .collect::<Vec<_>>()
        };
        let three = rules(&html("4px solid red", 3));
        // Columns are 133⅓px wide: the rules center at 143⅓ and 296⅔.
        assert_eq!(three.len(), 2, "{three:?}");
        for ((x, y, w, h), center) in three.iter().zip([143.333_33, 296.666_66]) {
            assert!((x + w / 2.0 - center).abs() < 0.01, "{three:?}");
            assert_eq!((*y, *w, *h), (0.0, 4.0, 30.0));
        }
        // Only two columns have content: one rule.
        assert_eq!(rules(&html("4px solid red", 2)).len(), 1);
        // Each multi-column line has its own rules, its column height long.
        let spanned = html("4px solid red", 3).replace(
            "</div></div>",
            "</div><h2 style='column-span:all;margin:0;height:10px'></h2>\
             <div></div><div></div><div></div></div>",
        );
        let lines = rules(&spanned);
        assert_eq!(lines.len(), 4, "{lines:?}");
        assert_eq!((lines[2].1, lines[2].3), (40.0, 30.0), "{lines:?}");
        assert!(rules(&html("4px none red", 3)).is_empty());
        let dom = Dom::parse_document(&html("thin dotted red", 3));
        let m = dom.get_by_id("m").unwrap();
        assert_eq!(
            dom.computed_value_resolved(m, "column-rule-width")
                .as_deref(),
            Some("thin")
        );
        assert_eq!(
            dom.computed_value_resolved(m, "column-rule-style")
                .as_deref(),
            Some("dotted")
        );
    }

    #[test]
    fn metadata_elements_render_when_authors_display_them() {
        // HTML Rendering #hidden-elements hides title, style and the other
        // metadata elements with an ordinary UA display:none rule, so an
        // author display value shows them (Gecko and Blink render a body
        // <title> styled display:block as a heading).
        let html = r#"<!doctype html><style>body{margin:0;font:20px/30px sans-serif}
            title{display:block}</style><div><title id=t>ama directory</title></div>
            <style id=s>.x{}</style><p id=p style="margin:0">after</p>"#;
        let dom = Dom::parse_document(html);
        let layout = lay_graphical(html, 800.0, &HashMap::new());
        let rect = |id: &str| layout.boxes.get(&dom.get_by_id(id).unwrap()).copied();
        assert_eq!(rect("t").map(|r| (r.top, r.height)), Some((0.0, 30.0)));
        assert!(rect("s").is_none_or(|r| r.height == 0.0));
        assert_eq!(rect("p").map(|r| r.top), Some(30.0));
    }

    #[test]
    fn table_columns_interpolate_between_sizing_guesses() {
        // CSS Tables 3 #width-distribution-algorithm: a constrained column
        // keeps its specified width (its max-content) until the table is
        // narrower than the min-content-specified guess; the excess goes to
        // the auto column. #outer-max-content adds the cell's padding and
        // border to its content-box width. Values match Blink.
        let text = "All of the source code for my programs are completely available to view and \
                    learn from. In a utilitarian world of fast solutions, I want to inspire people.";
        let html = format!(
            r#"<!doctype html><body style="margin:0;font:16px sans-serif">
            <table style="width:600px" border=1><tr><td id=a style="width:150px">Latest Project: x</td>
            <td id=b>{text}</td></tr></table>
            <table style="width:600px" border=1><tr><td id=c style="width:150px">a</td><td id=d>short</td></tr></table>"#
        );
        let dom = Dom::parse_document(&html);
        let layout = lay_graphical(&html, 800.0, &HashMap::new());
        let width = |id: &str| layout.boxes[&dom.get_by_id(id).unwrap()].width;
        for (id, expected) in [("a", 154.0), ("b", 438.0), ("c", 154.0), ("d", 438.0)] {
            assert!((width(id) - expected).abs() < 0.5, "{id}: {}", width(id));
        }
    }

    #[test]
    fn spanning_cells_give_their_columns_percentage_widths() {
        // CSS Tables 3 #computing-column-measures: a spanning cell's
        // percentage width is shared by its columns that have none, equally
        // when they have no non-spanning content. Five `colspan=2 width=20%`
        // cells are equal; a `colspan=4 width=40%` cell below is two of them
        // (Blink: 157-159px and 318px in this 800px table).
        let html = r#"<!doctype html><body style="margin:0;font:16px sans-serif">
            <table id=t width=800><tr><td id=a colspan=2 width=20%>a</td><td id=b colspan=2 width=20%>b</td>
            <td id=c colspan=2 width=20%>c</td><td id=d colspan=2 width=20%>d</td><td id=e colspan=2 width=20%>e</td></tr>
            <tr><td colspan=3 width=30%>x</td><td id=y colspan=4 width=40%>y</td><td colspan=3 width=30%>z</td></tr></table>"#;
        let dom = Dom::parse_document(html);
        let layout = lay_graphical(html, 1000.0, &HashMap::new());
        let width = |id: &str| layout.boxes[&dom.get_by_id(id).unwrap()].width;
        for id in ["a", "b", "c", "d", "e"] {
            assert!((width(id) - 158.0).abs() < 2.5, "{id}: {}", width(id));
        }
        assert!((width("y") - 318.0).abs() < 2.5, "{}", width("y"));
    }

    #[test]
    fn percentage_columns_widen_auto_width_tables() {
        // CSS Tables 3 #computing-column-measures: a column's intrinsic
        // percentage width can override its max-content width, so an auto
        // table widens until each percentage column gets its share (as
        // Gecko and Blink do), never beyond its containing block.
        // `half`: the 50% column's 100px max-content asks for a 200px table.
        // `rest`: the 25% column leaves 75% to a 150px column, so 200px.
        // `full`: Bootstrap 3's input group, whose 1% addon stretches the
        // table to the 400px band, and whose floated `display:table-cell`
        // field is blockified (CSS Display 3 #transformations) into an
        // anonymous cell that takes the rest.
        let html = r#"<!doctype html><body style="margin:0;width:400px">
            <div id=half style="display:table"><div style="display:table-cell;width:50%"><div style="width:100px;height:1px"></div></div><div style="display:table-cell"></div></div>
            <div id=rest style="display:table"><div style="display:table-cell;width:25%"></div><div style="display:table-cell"><div style="width:150px;height:1px"></div></div></div>
            <div id=full style="display:table"><span id=addon style="display:table-cell;width:1%;padding:0 10px;white-space:nowrap">S</span><input id=field style="display:table-cell;float:left;width:100%;box-sizing:border-box"><span style="display:none">x</span></div>
            <div id=shrink style="float:left"><div id=inner style="display:table"><div style="display:table-cell;width:50%"><div style="width:30px;height:1px"></div></div></div></div>
            </body>"#;
        let dom = Dom::parse_document(html);
        let layout = lay_graphical(html, 800.0, &HashMap::new());
        let rect = |id: &str| layout.boxes[&dom.get_by_id(id).unwrap()];
        assert!(
            (rect("half").width - 200.0).abs() < 0.5,
            "{}",
            rect("half").width
        );
        assert!(
            (rect("rest").width - 200.0).abs() < 0.5,
            "{}",
            rect("rest").width
        );
        assert!(
            (rect("full").width - 400.0).abs() < 0.5,
            "{}",
            rect("full").width
        );
        let addon = rect("addon");
        let field = rect("field");
        assert!(addon.width < 40.0, "{}", addon.width);
        assert!((field.left - (addon.left + addon.width)).abs() < 0.5);
        assert!((field.left + field.width - 400.0).abs() < 0.5, "{field:?}");
        // A table's max-content contribution to a shrink-to-fit ancestor is
        // not widened; it then fills the width that ancestor got.
        assert!(
            (rect("shrink").width - 30.0).abs() < 0.5,
            "{}",
            rect("shrink").width
        );
        assert!(
            (rect("inner").width - 30.0).abs() < 0.5,
            "{}",
            rect("inner").width
        );
    }

    #[test]
    fn image_button_inputs_render_their_image() {
        // HTML Rendering #images-3 renders an input in the Image Button state
        // like an img: its width and height attributes size the replaced box
        // (Gecko and Blink), rather than a "Submit" push button.
        let html = r#"<!doctype html><body style="margin:0"><form>
            <input id=i type=image src="go.png" width=35 height=24></form>"#;
        let dom = Dom::parse_document(html);
        let layout = lay_graphical(html, 800.0, &HashMap::new());
        let input = dom.get_by_id("i").unwrap();
        let rect = layout.boxes[&input];
        assert_eq!((rect.width, rect.height), (35.0, 24.0));
        // The picture still submits its form.
        assert!(layout.paint.primitives.iter().any(|primitive| matches!(
            primitive,
            crate::render::DisplayCommand::HitRegion(region)
                if region.node == input
                    && matches!(region.link, Some(crate::doc::Link::Form { .. }))
        )));
    }

    #[test]
    fn a_tables_width_attribute_uses_html_dimension_parsing() {
        // HTML Rendering #tables-2 maps the width attribute with the rules
        // for parsing non-zero dimension values, which read leading digits:
        // `width="450px;"` is 450 pixels in Gecko and Blink, not auto.
        let html = r#"<!doctype html><body style="margin:0">
            <table id=a width="450px;" border=0 cellspacing=0><tr><td>a</td></tr></table>
            <table id=b width=" 60%junk" border=0 cellspacing=0><tr><td>b</td></tr></table>
            <table id=c width="0" border=0 cellspacing=0><tr><td>c</td></tr></table>"#;
        let dom = Dom::parse_document(html);
        let layout = lay_graphical(html, 1000.0, &HashMap::new());
        let width = |id: &str| layout.boxes[&dom.get_by_id(id).unwrap()].width;
        assert_eq!(width("a"), 450.0);
        assert_eq!(width("b"), 600.0);
        assert!(width("c") < 50.0, "zero is ignored: {}", width("c"));
    }

    #[test]
    fn a_tables_width_attribute_includes_its_border() {
        // HTML Rendering #tables-2: `table { box-sizing: border-box }`, so
        // the width attribute, mapped to 'width', sets the border box.
        let html = r#"<!doctype html><body style="margin:0">
            <table id=a width=80% style="border:6px solid"><tr><td>a</td></tr></table>
            <table id=b width=300 border=5 cellpadding=0><tr><td>b</td></tr></table>"#;
        let dom = Dom::parse_document(html);
        let layout = lay_graphical(html, 1000.0, &HashMap::new());
        let width = |id: &str| layout.boxes[&dom.get_by_id(id).unwrap()].width;
        assert_eq!(width("a"), 800.0);
        assert_eq!(width("b"), 300.0);
    }

    #[test]
    fn spanning_cells_distribute_widths_by_column_measures() {
        // CSS Tables 3 #computing-column-measures: a spanning cell's
        // min-content first fills its columns' min-to-max gaps in proportion
        // to them, then grows them in proportion to max-content, as does its
        // max-content. Gecko and Blink agree on each width below. Equal
        // shares made a 400px span widen a 200px image column to 245px.
        let html = r#"<!doctype html><body style="margin:0">
            <table border=0 cellspacing=0 cellpadding=0><tr><td colspan=2><div style="width:400px;height:10px"></div></td></tr>
            <tr><td width=200 id=a><div style="width:200px;height:10px"></div></td><td width=200 id=b>aa bb cc dd ee ff gg hh ii jj kk ll mm nn oo pp qq</td></tr></table>
            <table border=0 cellspacing=0 cellpadding=0><tr><td colspan=2><div style="width:600px;height:10px"></div></td></tr>
            <tr><td id=c><div style="width:100px;height:10px"></div></td><td id=d><div style="width:300px;height:10px"></div></td></tr></table>
            <table border=0 cellspacing=0 cellpadding=0 style="width:10px"><tr><td colspan=2><div style="width:400px;height:10px"></div></td></tr>
            <tr><td id=e><div style="width:100px;height:10px"></div></td><td id=f>aaaaaaaaaa bbbbbbbbbbb ccccccccc dddddddd eeeeeeeeee</td></tr></table></body>"#;
        let dom = Dom::parse_document(html);
        let layout = lay_graphical(html, 1024.0, &HashMap::new());
        let width = |id: &str| layout.boxes[&dom.get_by_id(id).unwrap()].width;
        for (id, expected) in [
            ("a", 200.0),
            ("b", 200.0),
            ("c", 150.0),
            ("d", 450.0),
            ("e", 100.0),
            ("f", 300.0),
        ] {
            assert!((width(id) - expected).abs() < 0.5, "{id}: {}", width(id));
        }
    }

    #[test]
    fn a_nested_table_contributes_at_least_its_minimum_width() {
        // CSS 2 §17.5.2.2 / CSS Tables 3: a table's used width is the
        // larger of its declared width (CSS or HTML attribute) and its
        // minimum content width, and its cell must make room for that.
        // LibreWolf and Chromium: 310 and 320.
        let html = r#"<!doctype html><body style="margin:0">
            <table id=a width=100 cellpadding=5 cellspacing=0 border=0><tr><td><table id=ai width=300 cellspacing=0 border=0><tr><td><div style="width:50px;height:5px"></div></td></tr></table></td></tr></table>
            <table id=b style="width:100px" cellpadding=5 cellspacing=0 border=0><tr><td><table style="width:100px" cellpadding=5 cellspacing=0 border=0><tr><td><div style="width:300px;height:5px"></div></td></tr></table></td></tr></table></body>"#;
        let dom = Dom::parse_document(html);
        let layout = lay_graphical(html, 800.0, &HashMap::new());
        let width = |id: &str| layout.boxes[&dom.get_by_id(id).unwrap()].width;
        assert_eq!(width("ai"), 300.0);
        assert_eq!(width("a"), 310.0);
        assert_eq!(width("b"), 320.0);
    }

    #[test]
    fn a_float_that_does_not_fit_goes_below_the_line_box() {
        // CSS 2 §9.5: a float with no room beside the current line moves
        // below it, so below the baseline-aligned line box (here the strut's
        // descent under a 30px inline-block), not the tallest piece.
        let html = r#"<!doctype html><body style="margin:0;font:16px/24px sans-serif"><div style="width:400px">
            <span id=a style="display:inline-block;width:400px;height:30px"></span><div id=f style="float:left;width:100px;height:10px"></div></div></body>"#;
        let dom = Dom::parse_document(html);
        let layout = lay_graphical(html, 500.0, &HashMap::new());
        let rect = |id: &str| layout.boxes[&dom.get_by_id(id).unwrap()];
        let gap = rect("f").top - (rect("a").top + rect("a").height);
        assert!((6.0..8.0).contains(&gap), "{gap}");
    }

    #[test]
    fn a_block_level_static_position_ignores_floats() {
        // CSS Position 3 #staticpos-rect: the hypothetical static box of a
        // block-level element ignores floats as block boxes do (CSS 2
        // §9.5), and absolute positioning makes `float` compute to none.
        let html = r#"<!doctype html><body style="margin:0"><div style="float:left;width:200px;height:50px"></div>
            <div id=f style="position:absolute;width:10px;height:10px"></div>
            <div id=g style="position:absolute;float:left;top:150px;width:10px;height:10px"></div>
            <span id=i style="position:absolute;width:10px;height:10px"></span>x</body>"#;
        let dom = Dom::parse_document(html);
        let layout = lay_graphical(html, 400.0, &HashMap::new());
        let left = |id: &str| layout.boxes[&dom.get_by_id(id).unwrap()].left;
        assert_eq!(left("f"), 0.0);
        assert_eq!(left("g"), 0.0);
        assert_eq!(left("i"), 200.0, "an inline-level one stays on the line");
        let g = dom.get_by_id("g").unwrap();
        assert_eq!(dom.computed_value(g, "float").as_deref(), Some("none"));
    }

    #[test]
    fn relative_offsets_do_not_move_an_inline_block_baseline() {
        // CSS 2 §10.8.1: an inline-block's baseline is its last line box's
        // in normal flow; relative offsets are visual (CSS Position 3 §3.4).
        let html = r#"<!doctype html><body style="margin:0;font:16px/20px sans-serif"><div style="padding-top:60px">
            <span id=a style="display:inline-block"><div style="position:relative;bottom:30px">up</div></span>
            <span id=b style="display:inline-block">plain</span>
            <span id=c style="display:inline-block"><p style="margin:0;position:relative;top:10px">down</p></span></div></body>"#;
        let dom = Dom::parse_document(html);
        let layout = lay_graphical(html, 400.0, &HashMap::new());
        let top = |id: &str| layout.boxes[&dom.get_by_id(id).unwrap()].top;
        assert_eq!([top("a"), top("b"), top("c")], [60.0; 3]);
    }

    #[test]
    fn nobr_and_xmp_take_their_ua_white_space() {
        // HTML Rendering #phrasing-content-3 `nobr { white-space: nowrap }`
        // and #flow-content-3 `xmp { white-space: pre }`.
        let html = r#"<!doctype html><body style="margin:0;font:16px/20px sans-serif">
            <div id=n style="width:15px"><nobr><span style="display:inline-block;width:40px;height:10px"></span><span
            style="display:inline-block;width:40px;height:10px"></span> words here</nobr></div>
            <xmp id=x>a
b</xmp></body>"#;
        let dom = Dom::parse_document(html);
        let layout = lay_graphical(html, 400.0, &HashMap::new());
        let height = |id: &str| layout.boxes[&dom.get_by_id(id).unwrap()].height;
        assert_eq!(height("n"), 20.0, "one unbroken line");
        assert_eq!(height("x"), 40.0, "the newline is preserved");
    }

    #[test]
    fn a_body_whose_overflow_went_to_the_viewport_collapses_margins() {
        // CSS Overflow 3 #overflow-propagation: the body's used overflow is
        // then `visible`, so it is no formatting context and its margin
        // collapses with its first child's. Not so once html has overflow.
        for (html_style, p_top) in [("", 16.0), ("html{overflow:auto}", 24.0)] {
            let html = format!(
                "<!doctype html><style>{html_style}body{{overflow-x:hidden}}</style><p id=p>x</p>"
            );
            let dom = Dom::parse_document(&html);
            let layout = lay_graphical(&html, 400.0, &HashMap::new());
            assert_eq!(
                layout.boxes[&dom.get_by_id("p").unwrap()].top,
                p_top,
                "{html_style}"
            );
        }
    }

    #[test]
    fn a_serialized_frameset_keeps_its_frames() {
        // A static page reflows from its presentation snapshot, where frames
        // are `<div>` wrappers. The HTML parser drops a `<div>` inside a
        // `<frameset>`, so the snapshot writes framesets as grid boxes.
        let mut dom = Dom::parse_document(
            r#"<frameset cols="100,*"><frame id=a><frameset rows="1*,3*"><frame id=b><frame id=c></frameset></frameset>"#,
        );
        for id in ["a", "b", "c"] {
            let frame = dom.get_by_id(id).unwrap();
            let markup = format!("<body><p id={id}p>{id}</p></body>");
            dom.install_frame_document(frame, &markup, "https://frame.test/")
                .unwrap();
        }
        let snapshots = [
            dom.serialize(crate::dom::DOCUMENT),
            dom.serialize_live(crate::dom::DOCUMENT, &Default::default()),
        ];
        for html in snapshots {
            let snapshot = Dom::parse_document(&html);
            let layout = lay_graphical(&html, 800.0, &HashMap::new());
            let rect = |id: &str| {
                let r = layout.boxes[&snapshot.get_by_id(id).unwrap()];
                (r.left, r.top)
            };
            let (a, b, c) = (rect("ap"), rect("bp"), rect("cp"));
            assert_eq!(b.0, a.0 + 100.0, "{html}");
            assert_eq!((c.0, c.1), (b.0, b.1 + 150.0), "{html}");
        }
    }

    #[test]
    fn textareas_are_monospace_and_rows_lines_tall() {
        // HTML Rendering #the-textarea-element-2: the effective height is
        // `rows` lines (default 2); engines' UA sheets make it monospace.
        let html = r#"<body style="margin:0"><form><textarea id=two>x</textarea>
            <textarea id=five rows=5>x</textarea><textarea id=zero rows=0>x</textarea></form></body>"#;
        let dom = Dom::parse_document(html);
        let layout = lay_graphical(html, 800.0, &HashMap::new());
        let height = |id: &str| layout.boxes[&dom.get_by_id(id).unwrap()].height;
        assert_eq!(dom.font_px(dom.get_by_id("two").unwrap()), 13.0);
        assert!(
            (height("five") / height("two") - 2.5).abs() < 0.01,
            "{} {}",
            height("five"),
            height("two")
        );
        assert!((height("zero") - height("two")).abs() < 0.01);
    }

    #[test]
    fn textarea_values_break_into_lines_inside_the_control() {
        // HTML Rendering #form-controls (`textarea { white-space: pre-wrap }`)
        // and #the-textarea-element-2: preserved newlines force breaks, a
        // long line soft-wraps at the content width, `wrap=off` maps to
        // `white-space: pre`, and the text starts at the content-box top for
        // an inline or a blockified textarea alike.
        let style = "font:12px/15px monospace;padding:4px;border:1px solid;margin:0";
        let html = format!(
            "<body style=margin:0><form>\
             <textarea id=a cols=20 rows=5 style='{style}'>line one\nline two\nline three</textarea>\
             <textarea id=b cols=20 rows=5 style='{style}'>a long single line that must soft wrap inside the box</textarea>\
             <textarea id=c cols=20 rows=5 wrap=OFF style='{style}'>a long single line that must not wrap\nsecond</textarea>\
             <textarea id=d cols=20 rows=3 style='{style};display:block'>block one\nblock two\nblock three</textarea>\
             </form></body>"
        );
        let dom = Dom::parse_document(&html);
        let layout = lay_graphical(&html, 800.0, &HashMap::new());
        let runs = |id: &str| {
            let node = dom.get_by_id(id).unwrap();
            let bounds = layout.boxes[&node];
            let runs: Vec<(f32, f32, String)> = layout
                .paint
                .primitives
                .iter()
                .filter_map(|primitive| match primitive {
                    crate::render::Primitive::GlyphRun {
                        node: run_node,
                        origin,
                        shaped,
                        ..
                    } if *run_node == node => Some((
                        origin.x - bounds.left as f32,
                        origin.y - bounds.top as f32,
                        shaped.text.trim_end().to_string(),
                    )),
                    _ => None,
                })
                .collect();
            runs
        };
        let texts = |id: &str| runs(id).into_iter().map(|run| run.2).collect::<Vec<_>>();
        let tops = |id: &str| runs(id).into_iter().map(|run| run.1).collect::<Vec<_>>();
        assert_eq!(texts("a"), ["line one", "line two", "line three"]);
        assert_eq!(tops("a"), [5.0, 20.0, 35.0], "content top, then 15px lines");
        assert!(runs("a").iter().all(|run| run.0 == 5.0));
        assert_eq!(
            texts("b"),
            [
                "a long single line",
                "that must soft wrap",
                "inside the box"
            ]
        );
        assert_eq!(
            texts("c"),
            ["a long single line that must not wrap", "second"]
        );
        assert_eq!(texts("d"), ["block one", "block two", "block three"]);
        assert_eq!(tops("d"), [5.0, 20.0, 35.0]);
        // A blockified textarea is still `rows` lines tall.
        let d = layout.boxes[&dom.get_by_id("d").unwrap()];
        assert!(
            (d.height - (3.0 * 15.0 + 10.0)).abs() < 0.01,
            "{}",
            d.height
        );
        // Overflowing lines clip at the scrollport (the padding box), as in
        // Gecko and Blink, not at the content edge.
        let a_box = layout.boxes[&dom.get_by_id("a").unwrap()];
        let clip = layout
            .paint
            .primitives
            .iter()
            .find_map(|primitive| match primitive {
                crate::render::Primitive::GlyphRun { node, clip, .. }
                    if *node == dom.get_by_id("a").unwrap() =>
                {
                    *clip
                }
                _ => None,
            })
            .unwrap();
        assert_eq!(
            (
                clip.x - a_box.left as f32,
                clip.y - a_box.top as f32,
                clip.height
            ),
            (1.0, 1.0, a_box.height as f32 - 2.0)
        );
        let a = dom.get_by_id("a").unwrap();
        assert_eq!(
            dom.cssom_resolved_value(a, "white-space").as_deref(),
            Some("pre-wrap")
        );
        assert_eq!(
            dom.cssom_resolved_value(a, "overflow-wrap").as_deref(),
            Some("break-word")
        );
        assert_eq!(
            dom.cssom_resolved_value(dom.get_by_id("c").unwrap(), "white-space")
                .as_deref(),
            Some("pre")
        );
    }

    #[test]
    fn textarea_paints_only_the_lines_that_reach_its_scrollport() {
        // HTML Rendering #the-textarea-element-2 / CSS Overflow 3: a long
        // value scrolls inside the control's scrollport. At its initial
        // position, lines below the scrollport are neither
        // laid nor painted, so a long value costs what the control shows,
        // and the visible lines are those of the whole value.
        let style = "font:12px/15px monospace;padding:4px;border:1px solid;margin:0";
        let value: String = (0..4000).map(|line| format!("line {line}\n")).collect();
        let words = "word ".repeat(4000);
        let html = format!(
            "<body style=margin:0><form>\
             <textarea id=a cols=20 rows=3 style='{style}'>{value}</textarea>\
             <textarea id=b cols=20 rows=3 style='{style};display:block'>{value}</textarea>\
             <textarea id=c cols=20 rows=3 style='{style};white-space:normal'>{value}</textarea>\
             <textarea id=d cols=20 rows=3 style='{style}'>{words}</textarea>\
             </form></body>"
        );
        let dom = Dom::parse_document(&html);
        let layout = lay_graphical(&html, 800.0, &HashMap::new());
        let runs = |id: &str| {
            let node = dom.get_by_id(id).unwrap();
            let bounds = layout.boxes[&node];
            layout
                .paint
                .primitives
                .iter()
                .filter_map(|primitive| match primitive {
                    crate::render::Primitive::GlyphRun {
                        node: run_node,
                        origin,
                        shaped,
                        ..
                    } if *run_node == node => Some((
                        origin.y - bounds.top as f32,
                        shaped.text.trim_end().to_string(),
                    )),
                    _ => None,
                })
                .collect::<Vec<_>>()
        };
        for id in ["a", "b"] {
            let runs = runs(id);
            let texts: Vec<_> = runs.iter().map(|run| run.1.as_str()).collect();
            // 45px of content and 4px of padding show four lines; the next
            // one starts within an em of slack for overflowing glyphs.
            assert_eq!(
                texts,
                ["line 0", "line 1", "line 2", "line 3", "line 4"],
                "{id}"
            );
            assert_eq!(runs[3].0, 50.0, "{id}");
        }
        // Collapsed newlines make one wrapped paragraph; its painted lines
        // are bounded the same way.
        let c = runs("c");
        assert_eq!(c[0].1, "line 0 line 1 line 2");
        assert_eq!(c.len(), 5);
        let d = runs("d");
        assert_eq!(d[0].1, "word word word word");
        assert_eq!(d.len(), 5);
    }

    #[test]
    fn single_line_input_scroll_only_translates_glyphs_in_inline_block_and_flex() {
        use crate::render::DisplayCommand;
        let value = "abcd".repeat(50);
        let mut dom = Dom::parse_document(&format!(
            r#"<!doctype html>
            <style>input{{width:90px; font:16px monospace; padding:4px; border:2px solid}}</style>
            <input id=inline value="{value}">
            <input id=block style=display:block value="{value}">
            <div style=display:flex><input id=flex value="{value}"></div>"#
        ));
        let nodes = ["inline", "block", "flex"].map(|id| dom.get_by_id(id).unwrap());
        let base = Url::parse("https://example.test/").unwrap();
        let lay = |dom: &Dom| {
            let (forms, controls) = crate::http::extract_forms_arena(dom, &base, None);
            lay_out_graphical(
                dom,
                &base,
                Viewport::new(800., 600.),
                &forms,
                &controls,
                &HashMap::new(),
            )
        };
        let before = lay(&dom);
        for node in nodes {
            assert!(dom.set_scroll_pos(node, 0., 33., false));
        }
        let scrolled = lay(&dom);
        for node in nodes {
            assert_eq!(before.boxes[&node], scrolled.boxes[&node]);
            let commands = &scrolled.paint.primitives;
            let start = commands
                .iter()
                .position(|cmd| matches!(cmd, DisplayCommand::BeginScroll(id) if *id==node))
                .expect("input scroll");
            assert!(matches!(commands[start - 1], DisplayCommand::PushClip(_)));
            let run = &commands[start + 1..];
            let end = run
                .iter()
                .position(|cmd| matches!(cmd, DisplayCommand::EndScroll))
                .unwrap();
            assert!(run[..end].iter().any(|cmd|matches!(cmd,DisplayCommand::GlyphRun{node:id,shaped,..} if *id==node && shaped.text==value)));
            assert!(
                !run[..end]
                    .iter()
                    .any(|cmd| matches!(cmd,DisplayCommand::HitRegion(hit) if hit.node==node))
            );
            for layout in [&before, &scrolled] {
                let bounds = layout.boxes[&node];
                let x = bounds.left as f32;
                let y = (bounds.top + bounds.height / 2.) as f32;
                let width = bounds.width as f32;
                for (offset, inside) in [(1., true), (width - 2., true), (width + 12., false)] {
                    let hits = crate::render::page_element_hits_at(
                        &layout.paint,
                        crate::core::CssSize::new(800., 600.),
                        crate::core::CssPoint::default(),
                        crate::core::CssPoint::new(x + offset, y),
                    );
                    assert_eq!(
                        hits.iter().any(|hit| hit.node == node),
                        inside,
                        "{node} at {offset}: {hits:?}"
                    );
                }
            }
            assert!(
                !run[..end]
                    .iter()
                    .any(|cmd| matches!(cmd, DisplayCommand::FillRect { .. }))
            );
        }
    }

    #[test]
    fn textarea_scroll_moves_only_the_laid_value_in_each_formatting_context() {
        // HTML #the-textarea-element-2 and CSS Overflow 3 #scrolling: the
        // control scrolls its value independently of its outer box and
        // any enclosing scrollport, including after CSS Display blockification.
        let style = "font:16px/20px monospace;width:180px;height:40px;padding:4px;\
                     border:1px solid;margin:0;overflow:auto";
        let value = "first\nsecond\nthird\nfourth\nfifth\nlast\n";
        let html = format!(
            "<!doctype html><body style=margin:0><div id=outer style='height:70px;overflow:auto'>\
             <textarea id=inline style='{style}'>{value}</textarea>\
             <textarea id=block style='{style};display:block'>{value}</textarea>\
             <div style=display:flex><textarea id=flex style='{style}'>{value}</textarea></div>\
             <div style=display:grid><textarea id=grid style='{style}'>{value}</textarea></div>\
             </div>"
        );
        let mut dom = Dom::parse_document(&html);
        let outer = dom.get_by_id("outer").unwrap();
        let nodes = ["inline", "block", "flex", "grid"].map(|id| dom.get_by_id(id).unwrap());
        let base = Url::parse("https://example.test/").unwrap();
        let lay = |dom: &Dom| {
            let (forms, controls) = crate::http::extract_forms_arena(dom, &base, None);
            lay_out_graphical(
                dom,
                &base,
                Viewport::new(800.0, 600.0),
                &forms,
                &controls,
                &HashMap::new(),
            )
        };
        let before = lay(&dom);
        for node in nodes {
            assert!(dom.set_scroll_pos(node, 1000.0, 0.0, false));
        }
        let scrolled = lay(&dom);
        use crate::render::DisplayCommand;
        assert!(scrolled.paint.primitives.iter().any(|command| {
            matches!(command, DisplayCommand::BeginScroll(node) if *node == outer)
        }));
        for node in nodes {
            assert_eq!(before.boxes[&node], scrolled.boxes[&node]);
            let edit = rich_editor_presentation(&dom, &base, &scrolled, node).unwrap();
            // Six text rows and the empty row after the final newline.
            assert_eq!(edit.textarea.unwrap().scroll.y, 100.0);
            assert!(scrolled.paint.primitives.iter().any(|command| {
                matches!(command, DisplayCommand::GlyphRun { node: owner, origin, shaped, .. }
                    if *owner == node && shaped.text == "last"
                        && origin.y == scrolled.boxes[&node].top as f32 + 5.0)
            }));
            assert!(!scrolled.paint.primitives.iter().any(|command| {
                matches!(command, DisplayCommand::BeginScroll(owner) if *owner == node)
                    || matches!(command, DisplayCommand::GlyphRun { node: owner, shaped, .. }
                        if *owner == node && shaped.text == "first")
            }));
        }
        assert!(dom.set_scroll_pos(nodes[0], 0.0, 0.0, false));
        assert!(dom.set_textarea_raw_value(nodes[1], Some("short")));
        assert!(dom.set_textarea_raw_value(nodes[2], Some("")));
        let back = lay(&dom);
        for node in nodes.into_iter().take(3) {
            let edit = rich_editor_presentation(&dom, &base, &back, node).unwrap();
            assert_eq!(edit.textarea.unwrap().scroll.y, 0.0);
        }
    }

    #[test]
    fn document_text_and_native_widgets_use_their_own_line_metrics() {
        let dom = Dom::parse_document(
            "<!doctype html><section id=parent style='font-size:15.75px;line-height:1.125'>\
             <span id=ordinary>Text</span><span id=editable contenteditable>Text</span>\
             <textarea id=area style='appearance:none'>Text</textarea>\
             <input id=field type=text value='Text'></section>",
        );
        let base = Url::parse("https://example.test/").unwrap();
        let parent = style::InlineStyle::derive(
            &dom,
            dom.get_by_id("parent").unwrap(),
            &style::InlineStyle::root(),
            &base,
        );
        for (id, css_metrics) in [
            ("ordinary", true),
            ("editable", true),
            ("area", false),
            ("field", false),
        ] {
            let style =
                style::InlineStyle::derive(&dom, dom.get_by_id(id).unwrap(), &parent, &base);
            assert_eq!(style.text_style().css_line_metrics, css_metrics, "{id}");
        }
    }

    #[test]
    fn textarea_native_caret_uses_the_painted_word_breaks() {
        // CSS Text 3 #overflow-wrap-property: a long unbroken token wraps
        // when allowed by the widget's line-breaking rules. The native
        // editor caret must follow the painted wraps, including after restyle.
        let value = "x".repeat(23);
        let base = Url::parse("https://example.test/").unwrap();
        for (attribute, overflow, wraps) in [
            ("", "break-word", true),
            ("", "normal", false),
            ("wrap=off", "break-word", false),
        ] {
            let html = format!(
                "<!doctype html><textarea id=a {attribute} style='width:80px;height:40px;\
                 padding:0;border:0;font:16px/20px monospace;overflow-wrap:{overflow}'>{value}</textarea>"
            );
            let dom = Dom::parse_document(&html);
            let node = dom.get_by_id("a").unwrap();
            let layout = lay_graphical(&html, 800.0, &HashMap::new());
            let presentation = rich_editor_presentation(&dom, &base, &layout, node).unwrap();
            let last_line_y = layout
                .paint
                .primitives
                .iter()
                .filter_map(|command| match command {
                    crate::render::DisplayCommand::GlyphRun {
                        node: owner,
                        origin,
                        ..
                    } if *owner == node => {
                        Some(origin.y - layout.boxes[&node].top as f32 - presentation.origin.y)
                    }
                    _ => None,
                })
                .reduce(f32::max)
                .unwrap();
            assert_eq!(last_line_y >= 20.0, wraps, "{attribute} {overflow}");
            let mut editor = crate::text::TextEditor::new(
                &value,
                &crate::text::TextStyle::default(),
                presentation.width,
                true,
            );
            editor.set_line_breaks(presentation.width, presentation.textarea.unwrap().breaks);
            editor.set_style(&presentation.style);
            let (_, caret, _) = editor.geometry();
            let caret = caret.unwrap();
            assert!(
                (last_line_y..last_line_y + 20.0).contains(&caret.y),
                "{attribute} {overflow}: caret {caret:?} on a different row from {last_line_y}"
            );
        }
    }

    #[test]
    fn ua_white_space_rules_set_the_element_longhands_over_inheritance() {
        // HTML Rendering #form-controls (`textarea { white-space: pre-wrap }`),
        // #the-textarea-element-2 (`wrap=off` hints `white-space: pre`),
        // #flow-content-3 (`pre { white-space: pre }`) and #phrasing-content-3
        // (`nobr { white-space: nowrap }`) set the shorthand on the element
        // itself, so its longhands (CSS Text 4 #white-space-property) are not
        // inherited from a nowrap or preserving ancestor.
        let style = "font:12px/15px monospace;padding:0;border:0;margin:0";
        let html = format!(
            "<body style=margin:0><form>\
             <div style=white-space:nowrap><textarea id=a cols=10 rows=3 style='{style}'>long text that wraps</textarea></div>\
             <table><tr><td style=white-space:nowrap><textarea id=b cols=10 rows=3 style='{style}'>long text that wraps</textarea></td></tr></table>\
             <div style=white-space:nowrap><textarea id=c cols=10 rows=3 wrap=off style='{style}'>a  b\nc</textarea></div>\
             <textarea id=d style='white-space:normal'>x</textarea>\
             <textarea id=e wrap=off style='text-wrap-mode:wrap'>x</textarea>\
             </form>\
             <div style=white-space:pre-wrap><pre id=f>x</pre></div>\
             <pre><nobr id=g>x</nobr></pre></body>"
        );
        let dom = Dom::parse_document(&html);
        let resolved = |id: &str| {
            dom.cssom_resolved_value(dom.get_by_id(id).unwrap(), "white-space")
                .unwrap()
        };
        for (id, expected) in [
            ("a", "pre-wrap"),
            ("b", "pre-wrap"),
            ("c", "pre"),
            ("d", "normal"),
            ("e", "pre-wrap"),
            ("f", "pre"),
            ("g", "nowrap"),
        ] {
            assert_eq!(resolved(id), expected, "{id}");
        }
        let layout = lay_graphical(&html, 800.0, &HashMap::new());
        let texts = |id: &str| {
            let node = dom.get_by_id(id).unwrap();
            layout
                .paint
                .primitives
                .iter()
                .filter_map(|primitive| match primitive {
                    crate::render::Primitive::GlyphRun {
                        node: run_node,
                        shaped,
                        ..
                    } if *run_node == node => Some(shaped.text.trim_end().to_string()),
                    _ => None,
                })
                .collect::<Vec<_>>()
        };
        assert_eq!(texts("a"), ["long text", "that wraps"]);
        assert_eq!(texts("b"), ["long text", "that wraps"]);
        assert_eq!(texts("c"), ["a  b", "c"]);
    }

    #[test]
    fn control_text_hit_regions_stay_inside_the_painted_control() {
        // CSS Overflow 3 #overflow-control: a textarea's overflowing lines
        // are clipped to its scrollport, and an input's long value to its
        // content box. Their hit targets must be clipped the same way, or a
        // line drawn nowhere steals the clicks of the content below it.
        let html = "<body style=margin:0>\
             <textarea id=a rows=2 cols=20 style='font:13px/16px monospace;padding:4px;\
             border:1px solid;margin:0;vertical-align:top'>1\n2\n3\n4\n5\n6\n7\n8</textarea>\
             <div style=height:100px>below</div>\
             <input id=b style='font:13px monospace;width:60px;padding:0;border:1px solid;\
             margin:0' value='a value far wider than the input box'>\
             <span>right</span></body>";
        let dom = Dom::parse_document(html);
        let layout = lay_graphical(html, 800.0, &HashMap::new());
        for id in ["a", "b"] {
            let node = dom.get_by_id(id).unwrap();
            let bounds = layout.boxes[&node];
            let hits: Vec<_> = layout
                .paint
                .primitives
                .iter()
                .filter_map(|primitive| match primitive {
                    crate::render::DisplayCommand::HitRegion(region) if region.node == node => {
                        Some(region.rect)
                    }
                    _ => None,
                })
                .collect();
            assert!(!hits.is_empty(), "{id}");
            for rect in hits {
                assert!(
                    rect.x >= bounds.left as f32
                        && rect.y >= bounds.top as f32
                        && rect.x + rect.width <= (bounds.left + bounds.width) as f32
                        && rect.y + rect.height <= (bounds.top + bounds.height) as f32,
                    "{id}: {rect:?} escapes {bounds:?}"
                );
            }
        }
    }

    #[test]
    fn textarea_scrolling_area_holds_its_whole_value() {
        // HTML Rendering #the-textarea-element-2 and CSS Overflow 3
        // #scrollable: a textarea's value scrolls inside its padding box, so
        // CSSOM View #dom-element-scrollheight reports every line box plus
        // the block-end padding. That holds for inline-level and blockified
        // controls, and for a value longer than the lines paint lays. A
        // placeholder is a hint, not scrollable content. Auto-growing
        // composers size the control from this value.
        let style = "font:16px/20px monospace;padding:4px;border:1px solid;margin:0;width:200px";
        let long = (0..200)
            .map(|n| n.to_string())
            .collect::<Vec<_>>()
            .join("\n");
        let html = format!(
            "<body style=margin:0><form>\
             <textarea id=a rows=2 style='{style}'>1\n2\n3\n4\n5</textarea>\
             <textarea id=b rows=2 style='{style};display:block'>1\n2\n3\n4\n5</textarea>\
             <textarea id=c rows=2 style='{style};display:block'>{long}</textarea>\
             <textarea id=d rows=2 style='{style}' placeholder='one\ntwo\nthree'></textarea>\
             <textarea id=e rows=2 style='{style};display:block'>x</textarea>\
             </form></body>"
        );
        let dom = Dom::parse_document(&html);
        let base = Url::parse("http://e.com/").unwrap();
        let (forms, controls) = crate::http::extract_forms_arena(&dom, &base, None);
        let (boxes, _, scrolling) = measure_boxes_css(
            &dom,
            &base,
            Viewport::new(800.0, 600.0),
            &forms,
            &controls,
            &HashMap::new(),
        );
        let node = |id: &str| dom.get_by_id(id).unwrap();
        // The padding box: the border box less its 1px borders.
        let client = |id: &str| boxes[&node(id)].height - 2.0;
        let scroll = |id: &str| scrolling.get(&node(id)).map_or(0.0, |area| area.height);
        for id in ["a", "b"] {
            assert!((client(id) - 48.0).abs() < 0.5, "{id}: {}", client(id));
            assert!((scroll(id) - 108.0).abs() < 0.5, "{id}: {}", scroll(id));
        }
        assert!((scroll("c") - 4008.0).abs() < 0.5, "{}", scroll("c"));
        for id in ["d", "e"] {
            assert!(
                (scroll(id) - client(id)).abs() < 0.5,
                "{id}: {} {}",
                scroll(id),
                client(id)
            );
        }
    }

    #[test]
    fn textarea_editing_origin_is_the_content_box_whatever_its_first_line() {
        // HTML Rendering #the-textarea-element-2: the value starts at the top
        // of the content box. A leading blank line paints no glyph run, and
        // centred or indented text starts away from the content edge, but the
        // editor lays its own text from the content box's top-left corner.
        let style = "font:12px/15px monospace;padding:4px;border:1px solid;margin:0";
        let html = format!(
            "<body style=margin:0><form>\
             <textarea id=a cols=20 rows=3 style='{style}'>\n\nthird line text</textarea>\
             <textarea id=b cols=20 rows=3 style='{style};display:block'>\n\nblock</textarea>\
             <textarea id=c cols=20 rows=3 style='{style};text-align:center;text-indent:9px'>mid</textarea>\
             </form></body>"
        );
        let dom = Dom::parse_document(&html);
        let base = Url::parse("http://e.com/").unwrap();
        let layout = lay_graphical(&html, 800.0, &HashMap::new());
        for id in ["a", "b", "c"] {
            let node = dom.get_by_id(id).unwrap();
            let bounds = layout.boxes[&node];
            let presentation = rich_editor_presentation(&dom, &base, &layout, node).unwrap();
            assert_eq!(
                (presentation.origin.x, presentation.origin.y),
                (5.0, 5.0),
                "{id} at {bounds:?}"
            );
            assert_eq!(presentation.width, bounds.width as f32 - 10.0, "{id}");
        }
        assert_eq!(
            dom.text_content(dom.get_by_id("a").unwrap()),
            "\nthird line text"
        );
    }

    #[test]
    fn long_control_values_do_not_widen_shrink_to_fit_ancestors() {
        // CSS Sizing 3 #intrinsic-sizes: an auto-width text control keeps its
        // cols-based width as its min-content contribution (only the sizing
        // keywords are value-based), so a long textarea value cannot push a
        // 1fr grid column past the container. #min-content-zero still lets a
        // percentage-width control compress.
        let html = |value: &str| {
            format!(
                r#"<body style="margin:0"><div style="display:grid;grid-template-columns:1fr 250px;width:600px">
                <div id=main style="display:flex"><div style="flex:1"><span id=wrap style="display:inline-block">
                <textarea readonly rows=2 cols=20 style="display:block">{value}</textarea></span></div></div>
                <div id=side>side</div></div>
                <div style="display:flex;width:100px"><div id=group style="display:flex">
                <input id=pct style="width:100%;min-width:0"></div></div></body>"#
            )
        };
        let short = Dom::parse_document(&html("short"));
        let long_value = "&lt;a href=\"ginder.neocities.org\"&gt;&lt;img src=\"button link, please don't hotlink\" alt=\"Ginder Button\"&gt;&lt;/a&gt;";
        let long = Dom::parse_document(&html(long_value));
        let base = Url::parse("http://e.com/").unwrap();
        let lay = |dom: &Dom| {
            let (forms, controls) = crate::http::extract_forms_arena(dom, &base, None);
            lay_out_graphical(
                dom,
                &base,
                Viewport::new(800.0, 600.0),
                &forms,
                &controls,
                &HashMap::new(),
            )
        };
        let (short_layout, long_layout) = (lay(&short), lay(&long));
        let width = |dom: &Dom, layout: &GraphicalLayout, id: &str| {
            layout.boxes[&dom.get_by_id(id).unwrap()].width
        };
        assert!(
            (width(&long, &long_layout, "wrap") - width(&short, &short_layout, "wrap")).abs()
                < 0.01
        );
        assert!((width(&long, &long_layout, "main") - 350.0).abs() < 0.01);
        assert!((width(&long, &long_layout, "side") - 250.0).abs() < 0.01);
        assert!(width(&long, &long_layout, "group") <= 100.0);
    }

    #[test]
    fn grid_item_percentage_heights_resolve_against_the_grid_area() {
        // CSS Grid 1 §6.6: a percentage height is of the item's grid area,
        // not the grid container; in an auto row it behaves as auto while
        // the row is sized, then resolves against the sized row.
        let html = r#"<!DOCTYPE html><body style="margin:0">
            <div style="display:grid;grid-template-rows:100px 200px;height:400px;width:100px">
            <div></div><div id=fixed style="height:50%"></div></div>
            <div style="display:grid;grid-template-columns:50px 50px;width:100px">
            <div id=auto style="height:50%">a</div><div style="height:100px"></div></div></body>"#;
        let dom = Dom::parse_document(html);
        let layout = lay_graphical(html, 800.0, &HashMap::new());
        let rect = |id: &str| {
            let r = layout.boxes[&dom.get_by_id(id).unwrap()];
            (r.top, r.height)
        };
        assert_eq!(rect("fixed"), (100.0, 100.0));
        assert_eq!(rect("auto"), (400.0, 50.0));
    }

    #[test]
    fn grid_second_pass_uses_resolved_rows_and_distributed_gaps() {
        let html = r#"<!doctype html><body style="margin:0">
            <div id="auto" style="display:grid;width:500px;grid-template-columns:max-content 20px">
              <div id="ratio" style="height:100%;aspect-ratio:2"></div><div style="height:80px"></div>
            </div>
            <div id="aligned" style="display:grid;width:500px;height:200px;grid-template-columns:max-content 20px;grid-template-rows:40px 40px;gap:10px;align-content:space-between">
              <div style="grid-row:1/3;height:100%;aspect-ratio:2"></div><div></div>
            </div></body>"#;
        let dom = Dom::parse_document(html);
        let layout = lay_graphical(html, 800., &HashMap::new());
        assert_eq!(
            layout.grid_tracks[&dom.get_by_id("auto").unwrap()].0,
            [160., 20.]
        );
        assert_eq!(
            layout.grid_tracks[&dom.get_by_id("aligned").unwrap()].0,
            [400., 20.]
        );
        assert_eq!(layout.boxes[&dom.get_by_id("ratio").unwrap()].width, 160.);
    }

    #[test]
    fn grid_orthogonal_contributions_use_the_available_row_height() {
        let html = r#"<!doctype html><body style="margin:0;font:20px/20px monospace">
            <div id="fixed" style="display:grid;width:500px;grid-template-columns:max-content;grid-template-rows:30px">
              <div style="writing-mode:vertical-rl">A A A A</div>
            </div>
            <div id="auto" style="display:grid;width:500px;grid-template-columns:max-content 20px">
              <div style="writing-mode:vertical-rl;height:100%">A A A A</div><div style="height:30px"></div>
            </div>
            <div id="flexible" style="display:grid;width:500px;height:30px;grid-template-columns:max-content 20px;grid-template-rows:minmax(0,1fr)">
              <div style="writing-mode:vertical-rl;height:100%">A A A A</div><div></div>
            </div></body>"#;
        let dom = Dom::parse_document(html);
        let layout = lay_graphical(html, 800., &HashMap::new());
        let fixed = &layout.grid_tracks[&dom.get_by_id("fixed").unwrap()].0;
        let auto = &layout.grid_tracks[&dom.get_by_id("auto").unwrap()].0;
        assert_eq!(fixed, &[80.]);
        // An auto row grows to the vertical item's original inline size.
        assert_eq!(auto, &[20., 20.]);
        // A flexible row has no definite maximum in step 1, but supplies
        // a 30px inline constraint during the second column-sizing pass.
        assert_eq!(
            layout.grid_tracks[&dom.get_by_id("flexible").unwrap()].0,
            [80., 20.]
        );
    }

    #[test]
    fn grid_items_and_rows_honor_min_heights() {
        // CSS 2.2 §10.7: a centered grid item keeps its min-height; CSS Grid
        // §12.1/§11.8: an auto row stretches into the container's definite
        // min-height (border-box 400px minus 110px of padding).
        let html = r#"<style>*{box-sizing:border-box;margin:0}
            .hero{min-height:400px;display:grid;grid-template-columns:1fr 1fr;align-items:center;padding:50px 0 60px;width:800px}
            #copy{height:100px}#box{min-height:220px;display:flex}#box div{height:80px}</style>
            <section class=hero><div id=copy></div><div id=box><div></div></div></section>"#;
        let dom = Dom::parse_document(html);
        let layout = lay_graphical(html, 800.0, &HashMap::new());
        let rect = |id: &str| layout.boxes[&dom.get_by_id(id).unwrap()];
        assert!(
            (rect("box").height - 220.0).abs() < 0.01,
            "{:?}",
            rect("box")
        );
        assert!((rect("box").top - 85.0).abs() < 0.01, "{:?}", rect("box"));
        assert!(
            (rect("copy").top - 145.0).abs() < 0.01,
            "{:?}",
            rect("copy")
        );
    }

    #[test]
    fn shrink_to_fit_text_stays_on_the_line_it_was_measured_on() {
        // A max-content box must hold its own text on one line: the wrap
        // decision compares end positions, so the different summation order
        // of the intrinsic probe cannot push the last word over by a hair
        // (letter-spaced flex/inline-block labels wrapped their last word).
        for spacing in ["1.54px", ".14em", "0.7px"] {
            let html = format!(
                r#"<body style="margin:0"><div style="font:11px monospace;letter-spacing:{spacing}">
                <span style="display:inline-block">Independent web archive / 001</span></div>
                <div style="display:flex;font:11px monospace;letter-spacing:{spacing}">Independent web archive / 001</div></body>"#
            );
            let layout = lay_graphical(&html, 800.0, &HashMap::new());
            let runs = layout
                .paint
                .primitives
                .iter()
                .filter(|command| matches!(command, crate::render::DisplayCommand::GlyphRun { .. }))
                .count();
            assert_eq!(runs, 2, "letter-spacing:{spacing}");
        }
    }

    #[test]
    fn legacy_text_align_keywords_align_descendant_blocks() {
        // The -webkit-/-moz- keywords expose HTML's descendant alignment to
        // CSS; a plain text-align on an intermediate element ends it.
        let html = r#"<body style="margin:0">
            <div style="text-align:-webkit-center"><div id="center" style="width:100px;height:1px"></div></div>
            <div style="text-align:-moz-right"><div id="right" style="width:100px;height:1px"></div></div>
            <div style="text-align:-webkit-center"><div style="text-align:left">
                <div id="reset" style="width:100px;height:1px"></div></div></div>
        </body>"#;
        let dom = Dom::parse_document(html);
        let layout = lay_graphical(html, 300.0, &HashMap::new());
        let x = |id: &str| layout.boxes[&dom.get_by_id(id).unwrap()].left;
        assert!((x("center") - 100.0).abs() < 0.01);
        assert!((x("right") - 200.0).abs() < 0.01);
        assert!((x("reset") - 0.0).abs() < 0.01);
    }

    #[test]
    fn inline_level_static_positions_follow_line_alignment() {
        // CSS 2.2 §10.3.7: an originally inline-level absolute box's static
        // position is its hypothetical box on the aligned line, even a line
        // without in-flow content; a block-level one starts at the edge.
        let html = r#"<body style="margin:0">
            <div style="text-align:center;height:20px"><span id="alone" style="position:absolute;width:10px;height:5px"></span></div>
            <div style="text-align:right;height:20px">ab<span id="after" style="position:absolute;width:10px;height:5px"></span></div>
            <div style="text-align:center;height:20px"><div id="block" style="position:absolute;width:10px;height:5px"></div></div>
        </body>"#;
        let dom = Dom::parse_document(html);
        let layout = lay_graphical(html, 300.0, &HashMap::new());
        let x = |id: &str| layout.boxes[&dom.get_by_id(id).unwrap()].left;
        assert!((x("alone") - 150.0).abs() < 0.01, "{}", x("alone"));
        assert!((x("after") - 300.0).abs() < 0.01, "{}", x("after"));
        assert!((x("block") - 0.0).abs() < 0.01, "{}", x("block"));
    }

    #[test]
    fn relative_positioning_visually_offsets_a_float_without_moving_its_shelf() {
        // CSS Positioned Layout 3 §2/§3.3: relative positioning moves the
        // rendered float, but does not change where later floats see its
        // original margin box. The second float is too wide to sit beside the
        // first, so its shelf remains y=40 rather than following the -10px
        // visual shift to y=30.
        let html = r#"<body style="margin:0"><div style="width:200px">
            <div id="first" style="float:left;position:relative;left:5px;top:-10px;width:100px;height:40px"></div>
            <div id="second" style="float:left;width:150px;height:10px"></div>
        </div></body>"#;
        let dom = Dom::parse_document(html);
        let layout = lay_graphical(html, 200.0, &HashMap::new());
        let rect = |id: &str| layout.boxes[&dom.get_by_id(id).unwrap()];
        assert!((rect("first").left - 5.0).abs() < 0.01);
        assert!((rect("first").top + 10.0).abs() < 0.01);
        assert!((rect("second").left - 0.0).abs() < 0.01);
        assert!((rect("second").top - 40.0).abs() < 0.01);
    }

    #[test]
    fn text_indent_and_justification_use_fractional_css_geometry() {
        let indent = lay_graphical(
            r#"<body style="margin:0"><p style="margin:0;text-indent:20.5px">indented</p></body>"#,
            200.0,
            &HashMap::new(),
        );
        let (x, _, _) = graphical_text(&indent, "indented");
        assert!((x - 20.5).abs() < 0.01);

        let justified = lay_graphical(
            r#"<body style="margin:0"><p style="margin:0;text-align:justify">aa bb cc dd ee ff gg hh ii jj</p></body>"#,
            100.5,
            &HashMap::new(),
        );
        assert!(justified.paint.lines.len() > 1);
        for line in justified
            .paint
            .lines
            .iter()
            .take(justified.paint.lines.len() - 1)
        {
            assert!((line.rect.width - 100.5).abs() < 0.02, "{line:?}");
        }
    }

    #[test]
    fn terminal_adapter_preserves_justified_words_within_its_cell_band() {
        let out = lay(
            r#"<body style="margin:0"><p style="margin:0;text-align:justify">aa bb cc dd ee ff gg hh ii jj kk zz</p></body>"#,
            10,
        );
        // Canonical justification is verified above in fractional CSS pixels.
        // The terminal adapter deliberately rounds proportional stretched gaps;
        // it must preserve every word and stay inside its 10-cell band.
        let words: Vec<_> = out
            .rows
            .iter()
            .flat_map(|row| {
                row_text(row)
                    .split_whitespace()
                    .map(str::to_owned)
                    .collect::<Vec<_>>()
            })
            .collect();
        assert_eq!(
            words,
            [
                "aa", "bb", "cc", "dd", "ee", "ff", "gg", "hh", "ii", "jj", "kk", "zz"
            ]
        );
        assert!(
            out.rows
                .iter()
                .all(|row| display_width(row_text(row).trim_end()) <= 10)
        );
    }

    #[test]
    fn visibility_hidden_lays_out_but_paints_blank() {
        let out = lay(
            r#"<body style="margin:0"><p style="margin:0;visibility:hidden">ghost</p><p style="margin:0">real</p></body>"#,
            40,
        );
        let (rg, ghost) = find(&out, "ghost");
        assert!(ghost.invisible);
        assert_eq!(rg, 0, "hidden box still occupies its row");
        let (rr, real) = find(&out, "real");
        assert!(!real.invisible);
        assert_eq!(rr, 1);
    }

    #[test]
    fn display_none_generates_nothing() {
        let out = lay(
            r#"<body style="margin:0"><p style="display:none">gone</p><p style="margin:0">kept</p></body>"#,
            40,
        );
        assert!(
            !out.rows
                .iter()
                .flat_map(|r| &r.items)
                .any(|i| i.text.contains("gone")),
            "display:none subtree renders nothing"
        );
        let (r, _) = find(&out, "kept");
        assert_eq!(r, 0);
    }

    #[test]
    fn anchor_rows_map_ids_to_first_rows() {
        let out = lay(
            r#"<body style="margin:0"><p style="margin:0">top</p><h2 id="sec" style="margin:16px 0">Section</h2><a name="legacy"></a></body>"#,
            40,
        );
        let (r, _) = find(&out, "Section");
        assert_eq!(out.anchor_rows.get("sec"), Some(&r));
        assert!(out.anchor_rows.contains_key("legacy"));
    }

    #[test]
    fn overlong_word_overflows_and_clips_at_viewport() {
        let out = lay(
            r#"<body style="margin:0"><p style="margin:0">aaaaaaaaaaaaaaaaaaaa</p></body>"#,
            10,
        );
        // 20-cell word at 10-cell viewport: clipped at the right edge (what a
        // browser shows before you scroll right), never force-broken.
        assert_eq!(row_text(&out.rows[0]), "aaaaaaaaaa");
        assert_eq!(out.rows.len(), 1);
    }

    #[test]
    fn ruby_annotation_position_and_size_preserve_the_surrounding_baseline() {
        let html = r#"<!doctype html><style>
        body{margin:0;font:20px/24px monospace}
        #under{ruby-position:under}
        #s{display:ruby}#reading{display:ruby-text;font-size:10px;line-height:1}
        </style>
        <div><ruby><span id=base>Ab</span><rp>(</rp><rt id=note>Read</rt><rp>)</rp></ruby><span id=after>after</span></div>
        <div><ruby id=under><span id=b>X</span><rt id=r>y</rt></ruby><span id=a>after</span></div>
        <div><ruby><span id=mono>one</span><rt id=x>two</rt><rt id=y>three</rt></ruby></div>
        <div><ruby>abc<rt id=dup>abc</rt></ruby></div>
        <div><span id=s><span id=main>C</span><span id=reading>D</span></span></div>"#;
        let dom = Dom::parse_document(html);
        let layout = lay_graphical(html, 640., &HashMap::new());
        let r = |id| layout.boxes[&dom.get_by_id(id).unwrap()];
        assert_eq!(
            dom.cssom_resolved_value(dom.get_by_id("note").unwrap(), "font-size")
                .as_deref(),
            Some("10px")
        );
        assert!(r("base").top > r("note").top && r("base").height > r("note").height);
        assert_eq!(r("after").top, r("base").top);
        assert!(r("b").top < r("r").top);
        assert_eq!(r("a").top, r("b").top);
        assert!(r("x").top < r("mono").top && r("y").top > r("mono").top);
        assert!(!layout.boxes.contains_key(&dom.get_by_id("dup").unwrap()));
        assert!(r("main").top > r("reading").top);
    }

    #[test]
    fn mathml_terminal_fraction_and_root_have_separate_rules_and_text() {
        let out = lay_with_cells(
            r#"<!doctype html><body style="margin:0">
         <div><math><mfrac><mn>123</mn><mn>456</mn></mfrac></math></div>
         <div><math><msqrt><mn>789</mn></msqrt></math></div>"#,
            60,
            8.,
            16.,
        );
        let rows = painted_rows(&out);
        let at = |word: &str| {
            rows.iter()
                .position(|(_, s)| s.contains(word))
                .unwrap_or_else(|| panic!("{word} in {rows:?}"))
        };
        assert!(at("123") < at("─") && at("─") < at("456"));
        assert!(at("456") < at("√") && at("456") < at("789"));
    }

    #[test]
    fn mathml_and_html_table_cells_align_baselines_in_physical_rtl_columns() {
        let html = r#"<!doctype html>
            <math><mtable dir=rtl><mtr>
                <mtd><mspace id=x width="10px" height="40px" depth="0px"/></mtd>
                <mtd><mspace id=y width="10px" height="0px" depth="40px"/></mtd>
            </mtr></mtable></math>
            <table dir=rtl style="border-collapse:collapse"><col style="width:100px"><col style="width:40px">
              <tr style="vertical-align:baseline">
              <td id=a><img id=i width=10 height=30></td><td id=b><img id=j width=10 height=10></td>
              </tr><tr><td id=c colspan=2>span</td></tr>
            </table>
            <math><mrow id=held style="contain:size;contain-intrinsic-inline-size:111px"><mn>2</mn></mrow></math>"#;
        let dom = Dom::parse_document(html);
        let layout = lay_graphical(html, 640., &HashMap::new());
        let r = |id| layout.boxes[&dom.get_by_id(id).unwrap()];
        assert!(r("x").left > r("y").left);
        assert!((r("x").top + 40. - r("y").top).abs() < 0.1);
        assert!(r("a").left > r("b").left && r("a").width > r("b").width);
        assert!((r("i").top + 30. - r("j").top - 10.).abs() < 0.1);
        assert!((r("c").left - r("b").left).abs() < 0.1);
        assert_eq!(r("held").width, 111.);
    }

    #[test]
    fn ruby_terminal_separates_readings_and_hides_fallback_delimiters() {
        let out = lay_with_cells(
            "<!doctype html><body style='margin:0'>\
        <ruby>AB<rp>(</rp><rt>ab</rt><rp>)</rp>CD<rt>cd</rt></ruby>\
        <div><ruby style='ruby-position:under'>EF<rt>ef</rt></ruby></div>",
            60,
            8.,
            16.,
        );
        let rows = painted_rows(&out);
        let text = rows.iter().map(|(_, s)| s.as_str()).collect::<Vec<_>>();
        assert_eq!(text, ["abcd", "ABCD", "EF", "ef"], "{rows:?}");
    }

    #[test]
    fn wbr_opportunity_uses_its_own_wrap_mode_across_runs_and_intrinsic_probes() {
        let html = r#"<!doctype html><style>
        body{margin:0;font:16px/20px monospace} div{width:6ch}
        #keep{word-break:keep-all}#none{white-space:nowrap}
        #pre{white-space:pre}#preserve{white-space:pre-wrap}#spaces{white-space:break-spaces}
        #min{width:min-content}#max{width:max-content}
        </style><div id=plain>aaaaabbbbb</div><div id=split>aaaaa<wbr>bbbbb</div>
        <div id=none>aaaaa<wbr>bbbbb</div><div id=pre>aaaaa<wbr>bbbbb</div>
        <div id=preserve>aaaaa<wbr>bbbbb</div><div id=spaces>aaaaa<wbr>bbbbb</div>
        <div id=legacy><nobr>aaaaa<i><wbr></i>bbbbb</nobr></div>
        <div id=keep>a<b>aaaa</b><wbr><b>bbbb</b>b</div>
        <div id=override>aaaaa<wbr style='white-space:nowrap'>bbbbb</div>
        <div id=hidden>aaaaa<wbr hidden>bbbbb</div>
        <div id=min>aaaaa<wbr>bbbbb</div><div id=max>aaaaa<wbr>bbbbb</div>
        <div id=empty><wbr><wbr></div><div id=edges><wbr>ab<wbr><wbr>c<wbr></div>
        <div id=rtl dir=rtl>אבגדה<wbr>וזחטי</div>"#;
        let dom = Dom::parse_document(html);
        let layout = lay_graphical(html, 640., &HashMap::new());
        let rect = |id| layout.boxes[&dom.get_by_id(id).unwrap()];
        for id in [
            "split", "preserve", "spaces", "legacy", "keep", "min", "rtl",
        ] {
            assert_eq!(rect(id).height, 40., "{id}");
        }
        for id in ["plain", "none", "pre", "override", "hidden", "max", "edges"] {
            assert_eq!(rect(id).height, 20., "{id}");
        }
        assert_eq!(rect("empty").height, 0.);
        assert!((rect("min").width * 2. - rect("max").width).abs() < 1.);
    }

    #[test]
    fn wbr_keeps_text_and_only_splits_overflow_in_cells() {
        let html = "<!doctype html><body style='margin:0'>abcdef<wbr><span>ghijkl</span>";
        let narrow = lay(html, 10);
        assert_eq!(row_text(&narrow.rows[0]), "abcdef");
        assert_eq!(row_text(&narrow.rows[1]), "ghijkl");
        let wide = lay(html, 30);
        assert_eq!(row_text(&wide.rows[0]), "abcdefghijkl");
        assert_eq!(wide.rows.len(), 1);
    }

    #[test]
    fn nowrap_does_not_wrap() {
        let out = lay(
            r#"<body style="margin:0"><p style="margin:0;white-space:nowrap">aaa bbb ccc ddd eee</p></body>"#,
            10,
        );
        let non_empty = out.rows.iter().filter(|r| !r.items.is_empty()).count();
        assert_eq!(non_empty, 1);
    }

    #[test]
    fn cjk_wraps_between_ideographs() {
        // 10 cols (the engine's minimum content width) = 5 wide glyphs.
        let out = lay(
            r#"<body style="margin:0"><p style="margin:0">日本語のテキスト</p></body>"#,
            10,
        );
        assert_eq!(row_text(&out.rows[0]), "日本語のテ");
        assert_eq!(row_text(&out.rows[1]), "キスト");
    }

    #[test]
    fn graphical_decoration_shorthand_paints_separate_color_and_bold_headings() {
        let html = r#"<style>h2 { font-family:monospace; font-size:20px;
            color:black; text-decoration:rgb(161, 47, 255) underline }</style>
            <h2>Heading</h2><p><strong>Winner</strong></p>"#;
        let layout = lay_graphical(html, 640., &HashMap::new());
        let (shaped, color, decoration) = layout
            .paint
            .primitives
            .iter()
            .find_map(|command| match command {
                crate::render::DisplayCommand::GlyphRun {
                    shaped,
                    color,
                    decoration,
                    ..
                } if shaped.text == "Heading" => Some((shaped, color, decoration)),
                _ => None,
            })
            .unwrap();
        assert!(shaped.underline);
        assert_eq!(*color, crate::render::PaintColor::Rgba(0, 0, 0, 255));
        assert_eq!(
            decoration.color,
            crate::render::PaintColor::Rgba(161, 47, 255, 255)
        );
        let expected = crate::text::shape(
            "Heading",
            &crate::text::TextStyle {
                family: "monospace".into(),
                size: 20.,
                weight: 700.,
                css_line_metrics: true,
                ..Default::default()
            },
        );
        assert_eq!(
            shaped.runs, expected.runs,
            "heading must use the bold font face"
        );
        let terminal = lay(html, 80);
        assert!(find(&terminal, "Heading").1.emph.bold);
        assert!(find(&terminal, "Winner").1.emph.bold);
    }

    #[test]
    fn graphical_propagated_decoration_retains_originating_color() {
        for (color, decoration, expected) in [
            (
                "color:rgb(161, 47, 255);",
                "underline rgb(161, 47, 255)",
                crate::render::PaintColor::Rgba(161, 47, 255, 255),
            ),
            (
                "color:rgb(161, 47, 255);",
                "underline",
                crate::render::PaintColor::Rgba(161, 47, 255, 255),
            ),
            ("", "underline", crate::render::CANVAS_TEXT),
        ] {
            let layout = lay_graphical(
                &format!(
                    r#"<div style='{color}text-decoration:{decoration}'>
                <span style='color:green;text-decoration-color:red'>Nested</span></div>"#
                ),
                640.,
                &HashMap::new(),
            );
            let paint = layout
                .paint
                .primitives
                .iter()
                .find_map(|command| match command {
                    crate::render::DisplayCommand::GlyphRun {
                        shaped, decoration, ..
                    } if shaped.text == "Nested" => Some(decoration),
                    _ => None,
                })
                .unwrap();
            assert_eq!(paint.color, expected);
        }
    }

    #[test]
    fn graphical_native_disclosure_keeps_text_color_and_click_target() {
        let mut dom = Dom::parse_document(
            "<p>Plain</p><details><summary id=s><span>Caption</span></summary></details><a href='/next'>Link</a>",
        );
        let summary = dom.get_by_id("s").unwrap();
        dom.set_render_clickables(std::collections::HashSet::from([summary]), true);
        let base = Url::parse("https://example.test/").unwrap();
        let layout = lay_out_graphical(
            &dom,
            &base,
            Viewport::new(640., 480.),
            &[],
            &HashMap::new(),
            &HashMap::new(),
        );
        let run = |text| {
            layout
                .paint
                .primitives
                .iter()
                .find_map(|command| match command {
                    crate::render::DisplayCommand::GlyphRun {
                        shaped,
                        color,
                        link,
                        ..
                    } if shaped.text == text => Some((color, link)),
                    _ => None,
                })
                .unwrap()
        };
        assert_eq!(run("Caption").0, run("Plain").0);
        assert!(
            matches!(run("Caption").1, Some(crate::doc::Link::JsClick { node, .. }) if *node == summary)
        );
        assert_eq!(
            *run("Link").0,
            crate::render::PaintColor::Rgba(0, 0, 238, 255)
        );
    }

    #[test]
    fn details_summary_marker_tracks_open_in_both_renderers() {
        for (open, marker, visible) in [("", "▸", false), ("open", "▾", true)] {
            let html = format!("<details {open}><summary>Caption</summary><p>Secret</p></details>");
            let graphical = lay_graphical(&html, 640., &HashMap::new());
            let text: String = graphical
                .paint
                .primitives
                .iter()
                .filter_map(|command| match command {
                    crate::render::DisplayCommand::GlyphRun { shaped, .. } => {
                        Some(shaped.text.as_str())
                    }
                    _ => None,
                })
                .collect();
            assert!(text.contains(marker), "{text}");
            assert_eq!(text.contains("Secret"), visible);
            let terminal = lay(&html, 80);
            let text: String = terminal
                .rows
                .iter()
                .flat_map(|row| &row.items)
                .map(|item| item.text.as_str())
                .collect();
            assert!(text.contains(marker), "{text}");
            assert_eq!(text.contains("Secret"), visible);
        }
    }

    #[test]
    fn marker_pseudo_elements_fill_and_style_list_markers() {
        // CSS Lists 3 #content-property: ::marker `content` other than
        // `normal` replaces the list-style marker, even under
        // `list-style-type: none`, and `none` generates no marker.
        // #marker-properties: its inherited text properties, such as color
        // and font-size, style the marker text in both positions.
        let html = r#"<!doctype html><body style="margin:0;font:16px/20px sans-serif;color:black">
            <style>.s{list-style-type:none} .s li::marker{content:"\2606  "}
            .r li::marker{color:rgb(200, 0, 0);font-size:32px}
            .n li::marker{content:none} .i{list-style-position:inside}
            .i li::marker{content:">> "} summary::marker{content:"+ ";color:rgb(0, 0, 200)}</style>
            <ul class=s><li>star</li></ul><ol class=r><li>red</li></ol><ul class=n><li>none</li></ul>
            <ul class=i><li>inside</li></ul><details><summary>sum</summary></details></body>"#;
        let graphical = lay_graphical(html, 640., &HashMap::new());
        let runs: Vec<_> = graphical
            .paint
            .primitives
            .iter()
            .filter_map(|command| match command {
                crate::render::DisplayCommand::GlyphRun { shaped, color, .. } => Some((
                    shaped.text.clone(),
                    *color,
                    shaped.runs.first().map_or(0.0, |run| run.font_size),
                )),
                _ => None,
            })
            .collect();
        let run = |text: &str| {
            runs.iter()
                .find(|run| run.0.starts_with(text))
                .unwrap_or_else(|| panic!("{text}: {runs:?}"))
        };
        let black = crate::render::PaintColor::Rgba(0, 0, 0, 255);
        assert_eq!(run("\u{2606} ").1, black);
        let red = run("1. ");
        assert_eq!(
            (red.1, red.2),
            (crate::render::PaintColor::Rgba(200, 0, 0, 255), 32.0)
        );
        assert_eq!(run("red").2, 16.0, "the item's own text keeps its style");
        assert_eq!(run(">>").1, black);
        assert_eq!(run("+").1, crate::render::PaintColor::Rgba(0, 0, 200, 255));
        assert!(
            !runs.iter().any(|run| run.0.contains(['•', '▸'])),
            "{runs:?}"
        );
        let terminal = lay(html, 80);
        let text: String = terminal
            .rows
            .iter()
            .flat_map(|row| &row.items)
            .map(|item| item.text.as_str())
            .collect();
        for marker in ["\u{2606}", "1.", ">>", "+"] {
            assert!(text.contains(marker), "{marker}: {text}");
        }
        assert!(!text.contains(['•', '▸']), "{text}");
    }

    #[test]
    fn an_empty_marker_leaves_an_image_summary_one_line() {
        // CSS Lists 3 #content-property: `summary::marker { content: "" }`
        // empties the disclosure marker, so no triangle paints and a
        // full-width image summary is one line, as in Blink and Gecko
        // (linwood.neocities.org's signpost navigation).
        let html = r#"<!doctype html><body style="margin:0;font:16px/20px sans-serif">
            <style>summary::marker{content:""} img{width:100%}</style>
            <details><summary id=s><img src="sign.png" alt="sign"></summary><p>x</p></details></body>"#;
        let images = HashMap::from([("http://e.com/sign.png".to_string(), (300u32, 60u32))]);
        let dom = Dom::parse_document(html);
        let layout = lay_graphical(html, 300.0, &images);
        let summary = layout.boxes[&dom.get_by_id("s").unwrap()];
        assert!(
            (60.0..80.0).contains(&summary.height),
            "the image's line alone: {summary:?}"
        );
        assert!(!layout.paint.primitives.iter().any(|command| matches!(
            command,
            crate::render::DisplayCommand::GlyphRun { shaped, .. } if shaped.text.contains('▸')
        )));
        let terminal = lay_images(html, 80, &images);
        assert!(
            !terminal
                .rows
                .iter()
                .flat_map(|row| &row.items)
                .any(|item| item.text.contains('▸'))
        );
    }

    #[test]
    fn text_transform_word_context_crosses_inline_and_out_of_flow_boxes() {
        let html = "<!doctype html><body><p style='text-transform:capitalize'>he<b>llo</b>-<i>world</i> a<span style='position:absolute'></span><b>bc</b></p><p style='text-transform:lowercase'>Ο<b>Σ</b>Α</p><p lang=tr style='text-transform:uppercase'>istanbul</p>";
        let layout = lay_graphical(html, 400., &HashMap::new());
        let text: String = layout
            .paint
            .primitives
            .iter()
            .filter_map(|command| match command {
                crate::render::DisplayCommand::GlyphRun { shaped, .. } => {
                    Some(shaped.text.as_str())
                }
                _ => None,
            })
            .collect();
        assert_eq!(text.replace(' ', ""), "Hello-WorldAbcοσαİSTANBUL");
        let cells: String = lay(html, 80)
            .rows
            .iter()
            .flat_map(|r| &r.items)
            .map(|i| i.text.as_str())
            .collect();
        assert_eq!(cells.replace(' ', ""), "Hello-WorldAbcοσαİSTANBUL");
    }

    #[test]
    fn text_transform_maps_selection_to_the_original_text_node() {
        let html = "<!doctype html><p style='text-transform:uppercase'>aßb</p>";
        let layout = lay_graphical(html, 400., &HashMap::new());
        let (shaped, sources) = layout
            .paint
            .primitives
            .iter()
            .find_map(|command| match command {
                crate::render::DisplayCommand::GlyphRun {
                    shaped, selection, ..
                } if shaped.text == "ASSB" => Some((shaped, selection.spans())),
                _ => None,
            })
            .unwrap();
        let point = |byte| {
            crate::render::selection::point_in_run(&shaped.text, sources, byte)
                .unwrap()
                .offset
        };
        assert_eq!([point(0), point(1), point(3), point(4)], [0, 1, 2, 3]);
        assert_eq!(sources.len(), 3);
        let selection = crate::render::selection::PageSelection::Painted {
            anchor: crate::core::TextPoint {
                node: sources[0].node,
                offset: 0,
            },
            focus: crate::core::TextPoint {
                node: sources[0].node,
                offset: 3,
            },
        };
        assert_eq!(
            crate::render::selection::selected_page_text(&layout.paint, &selection),
            "aßb"
        );
    }

    #[test]
    fn text_transform_preserves_collapsible_spaces_and_math_node_boundaries() {
        let html = "<!doctype html><p style='text-transform:full-width'>a   b</p><p style='text-transform:full-width;white-space:pre'>a  b</p><p style='text-transform:math-auto'><span>x</span><span>xy</span></p>";
        let layout = lay_graphical(html, 400., &HashMap::new());
        let text: String = layout
            .paint
            .primitives
            .iter()
            .filter_map(|command| match command {
                crate::render::DisplayCommand::GlyphRun { shaped, .. } => {
                    Some(shaped.text.as_str())
                }
                _ => None,
            })
            .collect();
        assert_eq!(text, "ａ ｂａ　　ｂ𝑥xy");
    }

    #[test]
    fn list_markers_are_not_text_transformed_by_their_items() {
        // CSS Lists 3 #marker-properties: the UA style sheet gives ::marker
        // `text-transform: none`, which an author ::marker rule may override.
        // Blink and Gecko both keep this inside marker `a.`.
        let text = |rule: &str| {
            let html = format!(
                r#"<style>{rule}</style><ol style="list-style:lower-alpha inside;text-transform:uppercase"><li>item</li></ol>"#
            );
            let painted: String = lay_graphical(&html, 400., &HashMap::new())
                .paint
                .primitives
                .iter()
                .filter_map(|command| match command {
                    crate::render::DisplayCommand::GlyphRun { shaped, .. } => {
                        Some(shaped.text.clone())
                    }
                    _ => None,
                })
                .collect();
            let cells: String = lay(&html, 80)
                .rows
                .iter()
                .flat_map(|row| &row.items)
                .map(|item| item.text.clone())
                .collect();
            (painted, cells)
        };
        let (painted, cells) = text("");
        assert!(
            painted.contains("a.") && painted.contains("ITEM"),
            "{painted}"
        );
        assert!(cells.contains("a.") && cells.contains("ITEM"), "{cells}");
        let (painted, cells) = text("li::marker{text-transform:uppercase}");
        assert!(
            painted.contains("A.") && cells.contains("A."),
            "{painted} {cells}"
        );
    }

    #[test]
    fn details_closed_shows_only_summary() {
        let out = lay(
            r#"<body style="margin:0"><details><summary>more</summary><p>secret</p></details></body>"#,
            40,
        );
        find(&out, "more");
        assert!(
            !out.rows
                .iter()
                .flat_map(|r| &r.items)
                .any(|i| i.text.contains("secret")),
            "closed details hides non-summary children"
        );
    }

    #[test]
    fn definite_height_reserves_rows() {
        let out = lay(
            r#"<body style="margin:0"><div style="height:64px"></div><p style="margin:0">below</p></body>"#,
            40,
        );
        let (r, _) = find(&out, "below");
        assert_eq!(r, 4, "64px = 4 rows reserved by the empty box");
    }

    // ---- the P1 gate: replaced elements (image-heavy pages) ----

    fn lay_with_forms(html: &str, cols: usize, images: &ImageSizes) -> Output {
        let dom = Dom::parse_document(html);
        let base = Url::parse("http://e.com/").unwrap();
        let (forms, controls) = crate::http::extract_forms_arena(&dom, &base, None);
        lay_out_document(
            &dom,
            &base,
            TerminalViewport::new(cols, 24, 8.0, 16.0),
            &forms,
            &controls,
            images,
            &HashMap::new(),
        )
    }

    fn img_sizes(pairs: &[(&str, u16, u16)]) -> ImageSizes {
        pairs
            .iter()
            .map(|&(u, w, h)| (u.to_string(), (u32::from(w) * 8, u32::from(h) * 16)))
            .collect()
    }

    fn first_image(out: &Output) -> (usize, &Item) {
        for (r, row) in out.rows.iter().enumerate() {
            for it in &row.items {
                if it.kind == ItemKind::Image {
                    return (r, it);
                }
            }
        }
        panic!("no image item");
    }

    #[test]
    fn max_width_100pct_downscales_preserving_ratio() {
        // Decoded 100×20 cells = 800×320px, 40-col (320px) viewport,
        // `max-width:100%`: the §10.4 table scales to 320×128px = 40×8.
        let images = img_sizes(&[("http://e.com/big.png", 100, 20)]);
        let out = lay_images(
            r#"<body style="margin:0"><img src="big.png" style="max-width:100%" alt="x"></body>"#,
            40,
            &images,
        );
        let (_, img) = first_image(&out);
        assert_eq!((img.width, img.height), (40, 8));
        assert_eq!(img.image.as_deref(), Some("http://e.com/big.png"));
    }

    #[test]
    fn object_fit_cover_sets_crop() {
        let images = img_sizes(&[("http://e.com/i.png", 20, 5)]);
        let out = lay_images(
            r#"<body style="margin:0"><img src="i.png" style="width:80px;height:80px;object-fit:cover"></body>"#,
            40,
            &images,
        );
        let (_, img) = first_image(&out);
        assert_eq!((img.width, img.height), (10, 5));
        assert!(img.crop, "cover fills the box and crops overflow");
        // The visible box is the centered part of the 160×80px (20×5 cell)
        // cover object.
        assert_eq!(
            img.image_clip,
            Some(ImageClip {
                source_width: 20,
                source_height: 5,
                col: 5,
                row: 0,
                width: 10,
                height: 5,
            })
        );
    }

    /// Painted lines as (text, left, right), top to bottom.
    fn painted_lines(layout: &GraphicalLayout) -> Vec<(String, f32, f32)> {
        let mut lines: Vec<(f32, String, f32, f32)> = Vec::new();
        for primitive in &layout.paint.primitives {
            if let crate::render::Primitive::GlyphRun { origin, shaped, .. } = primitive {
                match lines
                    .iter_mut()
                    .find(|line| (line.0 - origin.y).abs() < 1.0)
                {
                    Some(line) => {
                        line.1.push_str(&shaped.text);
                        line.2 = line.2.min(origin.x);
                        line.3 = line.3.max(origin.x + shaped.advance);
                    }
                    None => lines.push((
                        origin.y,
                        shaped.text.clone(),
                        origin.x,
                        origin.x + shaped.advance,
                    )),
                }
            }
        }
        lines.sort_by(|a, b| a.0.total_cmp(&b.0));
        lines
            .into_iter()
            .map(|(_, text, left, right)| (text.trim().to_string(), left, right))
            .collect()
    }

    /// CSS Text 3 #valdef-text-align-start: `start` and `end` are the line's
    /// start and end edges for the block's direction, and justified text's
    /// last line is start-aligned.
    #[test]
    fn text_align_start_and_end_follow_direction() {
        let lines = |style: &str| {
            painted_lines(&lay_graphical(
                &format!(
                    "<style>body{{margin:0;font:20px/24px monospace}}\
                     p{{margin:0;width:300px;{style}}}</style><p>abc</p>"
                ),
                800.0,
                &ImageSizes::new(),
            ))
        };
        let right = |style: &str| lines(style)[0].2;
        let left = |style: &str| lines(style)[0].1;
        assert!(left("direction:ltr;text-align:start") < 1.0);
        assert!((right("direction:rtl;text-align:start") - 300.0).abs() < 1.0);
        assert!(left("direction:rtl;text-align:end") < 1.0);
        assert!((right("direction:ltr;text-align:end") - 300.0).abs() < 1.0);
        assert!((right("direction:rtl;text-align:justify") - 300.0).abs() < 1.0);
        // HTML Rendering #bidi-rendering maps `dir` to `direction`.
        let rtl = painted_lines(&lay_graphical(
            "<style>body{margin:0;font:20px/24px monospace}p{margin:0;width:300px}</style>\
             <p dir=rtl>abc</p>",
            800.0,
            &ImageSizes::new(),
        ));
        assert!((rtl[0].2 - 300.0).abs() < 1.0, "{rtl:?}");
    }

    /// CSS 2.2 #propdef-vertical-align: `text-top`/`text-bottom` align with
    /// the parent's content area (its font's ascent and descent), not the
    /// line box; a percentage raises by a share of the element's own
    /// `line-height`.
    #[test]
    fn vertical_align_text_edges_and_percentages() {
        let html = "<style>body{margin:0;font:20px/60px monospace}\
            i{display:inline-block;width:10px;height:10px;line-height:40px}</style>\
            <p style='margin:0'>Text<i id=tt style='vertical-align:text-top'></i>\
            <i id=tb style='vertical-align:text-bottom'></i>\
            <i id=base></i><i id=pct style='vertical-align:50%'></i>\
            <i id=top style='vertical-align:top'></i></p>";
        let dom = Dom::parse_document(html);
        let layout = lay_out_graphical(
            &dom,
            &Url::parse("http://e.com/").unwrap(),
            Viewport::new(400.0, 300.0),
            &[],
            &Default::default(),
            &ImageSizes::new(),
        );
        let (content_top, content_bottom) = layout
            .paint
            .primitives
            .iter()
            .find_map(|primitive| match primitive {
                crate::render::Primitive::GlyphRun { origin, shaped, .. }
                    if shaped.text.contains("Text") =>
                {
                    let baseline = origin.y + shaped.baseline;
                    Some((baseline - shaped.ascent, baseline + shaped.descent))
                }
                _ => None,
            })
            .expect("text");
        let rect = |id: &str| layout.boxes[&dom.get_by_id(id).unwrap()];
        assert!((rect("tt").top as f32 - content_top).abs() < 0.01);
        let tb = rect("tb");
        assert!(((tb.top + tb.height) as f32 - content_bottom).abs() < 0.01);
        // An empty inline-block's baseline is its bottom edge; 50% of its
        // 40px line-height raises it 20px.
        assert!((rect("base").top - rect("pct").top - 20.0).abs() < 0.01);
        // `top` aligns with the line box instead, above the content area.
        assert!(rect("top").top < rect("tt").top);
    }

    /// CSS Text 4 #text-wrap-style: `balance` evens out the remaining space
    /// in each line box without changing the number of line boxes.
    #[test]
    fn text_wrap_balance_evens_line_lengths_keeping_the_line_count() {
        let html = |style: &str| {
            format!(
                "<style>body{{margin:0;font:20px/24px monospace}}\
                 h1{{margin:0;font:inherit;width:300px;{style}}}</style>\
                 <h1>aaaa bbbb cccc dddd eeee ffff gggg hhhh iiii jjjj kkkk</h1>"
            )
        };
        let lines =
            |style: &str| painted_lines(&lay_graphical(&html(style), 800.0, &ImageSizes::new()));
        let auto = lines("");
        assert_eq!(auto.len(), 3, "{auto:?}");
        for style in ["text-wrap:balance", "text-wrap-style:balance"] {
            let balanced = lines(style);
            assert_eq!(balanced.len(), auto.len(), "{style}: {balanced:?}");
            let widths: Vec<f32> = balanced.iter().map(|(_, l, r)| r - l).collect();
            let spread = widths.iter().copied().fold(0.0f32, f32::max)
                - widths.iter().copied().fold(f32::INFINITY, f32::min);
            let auto_widths: Vec<f32> = auto.iter().map(|(_, l, r)| r - l).collect();
            let auto_spread = auto_widths.iter().copied().fold(0.0f32, f32::max)
                - auto_widths.iter().copied().fold(f32::INFINITY, f32::min);
            assert!(
                spread < auto_spread,
                "{style}: {widths:?} vs {auto_widths:?}"
            );
            // Eleven five-cell words (24px each, five to a 300px line) over
            // three lines: four, four and three instead of five, five, one.
            assert_eq!(
                balanced
                    .iter()
                    .map(|(t, ..)| t.split(' ').count())
                    .collect::<Vec<_>>(),
                [4, 4, 3],
                "{balanced:?}"
            );
        }
        // Alignment still uses the full line box.
        let centered = lines("text-wrap:balance;text-align:center");
        let (_, left, right) = &centered[1];
        assert!(((left + right) / 2.0 - 150.0).abs() < 1.0, "{centered:?}");
        // `auto` and `stable` keep greedy breaking.
        assert_eq!(lines("text-wrap-style:stable"), auto);
    }

    #[test]
    fn text_wrap_balance_leaves_long_and_single_line_text_alone() {
        let lines = |text: &str| {
            painted_lines(&lay_graphical(
                &format!(
                    "<style>body{{margin:0;font:20px/24px monospace}}\
                     p{{margin:0;width:300px;text-wrap:balance}}</style><p>{text}</p>"
                ),
                800.0,
                &ImageSizes::new(),
            ))
        };
        assert_eq!(lines("aaaa bbbb").len(), 1);
        // More than ten lines may be treated as `auto`: greedy lines fill.
        let long = lines(&"aaaa bbbb ".repeat(40));
        assert!(long.len() > 10);
        assert_eq!(long[0].0.split(' ').count(), 5, "{:?}", long[0]);
    }

    /// `pretty` and `avoid-short-last-line` avoid a short last line by
    /// evening out the last two lines; earlier lines keep their breaks.
    #[test]
    fn text_wrap_pretty_avoids_a_short_last_line() {
        let html = |style: &str| {
            format!(
                "<style>body{{margin:0;font:20px/24px monospace}}\
                 p{{margin:0;width:300px;{style}}}</style>\
                 <p>aaaa bbbb cccc dddd eeee ffff gggg hhhh iiii jjjj z</p>"
            )
        };
        let lines =
            |style: &str| painted_lines(&lay_graphical(&html(style), 800.0, &ImageSizes::new()));
        let auto = lines("");
        assert_eq!(auto.last().unwrap().0, "z", "{auto:?}");
        for style in ["text-wrap:pretty", "text-wrap-style:avoid-short-last-line"] {
            let pretty = lines(style);
            assert_eq!(pretty.len(), auto.len(), "{style}");
            assert_eq!(pretty[0], auto[0], "{style}: earlier lines are kept");
            // The two last lines even out: "ffff gggg hhhh" / "iiii jjjj z".
            assert_eq!(pretty[2].0, "iiii jjjj z", "{style}: {pretty:?}");
        }
        // A last line that is not short is left alone.
        let fine = painted_lines(&lay_graphical(
            &html("text-wrap:pretty").replace(" z<", " kkkk llll<"),
            800.0,
            &ImageSizes::new(),
        ));
        assert_eq!(fine.last().unwrap().0, "kkkk llll", "{fine:?}");
    }

    #[test]
    fn object_position_selects_the_visible_part_of_a_terminal_cover_image() {
        let images = img_sizes(&[("http://e.com/i.png", 20, 5)]);
        for (position, col) in [("left", 0), ("right", 10), ("25%", 3)] {
            let out = lay_images(
                &format!(
                    r#"<body style="margin:0"><img src="i.png" style="width:80px;height:80px;object-fit:cover;object-position:{position}"></body>"#
                ),
                40,
                &images,
            );
            let (_, img) = first_image(&out);
            assert_eq!((img.col, img.width, img.height), (0, 10, 5), "{position}");
            assert_eq!(img.image_clip.map(|clip| clip.col), Some(col), "{position}");
        }
        // `object-fit: none` crops the natural-size object instead of
        // scaling it down.
        let out = lay_images(
            r#"<body style="margin:0"><img src="i.png" style="width:80px;height:80px;object-fit:none;object-position:right bottom"></body>"#,
            40,
            &images,
        );
        let (_, img) = first_image(&out);
        assert_eq!((img.width, img.height), (10, 5));
        assert_eq!(
            img.image_clip,
            Some(ImageClip {
                source_width: 20,
                source_height: 5,
                col: 10,
                row: 0,
                width: 10,
                height: 5,
            })
        );
    }

    #[test]
    fn graphical_object_position_paints_the_object_clipped_to_the_content_box() {
        let images: ImageSizes =
            std::collections::HashMap::from([("http://e.com/i.png".into(), (200, 100))]);
        let layout = lay_graphical(
            r#"<body style="margin:0"><img src="i.png" style="display:block;margin:10px;width:100px;height:100px;object-fit:cover;object-position:right top"></body>"#,
            400.0,
            &images,
        );
        let (rect, clip, fit) = layout
            .paint
            .primitives
            .iter()
            .find_map(|command| match command {
                crate::render::DisplayCommand::Image {
                    rect, clip, fit, ..
                } => Some((*rect, *clip, *fit)),
                _ => None,
            })
            .expect("image");
        assert_eq!(fit, crate::render::ImageFit::Fill);
        assert_eq!(
            (rect.x, rect.y, rect.width, rect.height),
            (-90.0, 10.0, 200.0, 100.0)
        );
        let clip = clip.expect("the content box clips the object");
        assert_eq!(
            (clip.x, clip.y, clip.width, clip.height),
            (10.0, 10.0, 100.0, 100.0)
        );
    }

    #[test]
    fn object_fit_contain_letterboxes_centered() {
        // Natural 10×3 cells (80×48px) in an 80×144px box: contain keeps the
        // natural rect, centered 48px (3 rows) below the box top; the BOX
        // (10 cells × 9 rows) is what the flow reserves.
        let images = img_sizes(&[("http://e.com/i.png", 10, 3)]);
        let out = lay_images(
            r#"<body style="margin:0"><img src="i.png" style="width:80px;height:144px;object-fit:contain"><p style="margin:0">after</p></body>"#,
            40,
            &images,
        );
        let (r, img) = first_image(&out);
        assert_eq!(r, 3, "paint rect centered: (9-3)/2 rows below box top");
        assert_eq!((img.width, img.height), (10, 3));
        assert!(!img.crop);
        let (after, _) = find(&out, "after");
        assert_eq!(after, 9, "the flow advanced by the full 9-row box");
    }

    #[test]
    fn pct_height_resolves_against_definite_cb() {
        // CB height 160px; img height:50% = 80px = 5 rows; natural ratio
        // 80:160 px (1:2) gives width 40px = 5 cells.
        let images = img_sizes(&[("http://e.com/i.png", 10, 10)]);
        let out = lay_images(
            r#"<body style="margin:0"><div style="height:160px"><img src="i.png" style="height:50%"></div></body>"#,
            40,
            &images,
        );
        let (_, img) = first_image(&out);
        assert_eq!((img.width, img.height), (5, 5));
    }

    #[test]
    fn replaced_images_honor_border_box_sizing_and_intrinsic_limits() {
        // css-sizing-3 #box-sizing: border-box lengths and percentages of
        // the sizing properties size the border box, the content box being
        // the rest, on inline, block-level and absolutely positioned images
        // alike. #sizing-values: an intrinsic keyword in min/max-width is
        // the image's natural (ratio-derived) content width. Gecko and Blink
        // agree on every box below (216x270 image in a 250px block).
        let images: ImageSizes = [("http://e.com/p.png".to_string(), (216, 270))].into();
        let html = r#"<!DOCTYPE html><body style="margin:0;line-height:0">
            <style>div{width:250px} .pad{box-sizing:border-box;padding:0 16px}</style>
            <div><img id=a class=pad src=p.png style="width:200px"></div>
            <div><img id=b src=p.png style="width:100%;max-width:fit-content"></div>
            <div><img id=c class=pad src=p.png width=216 height=270
                style="height:auto;max-width:fit-content;width:100%"></div>
            <div><img id=d class=pad src=p.png style="display:block;width:200px"></div>
            <div><img id=e class=pad src=p.png style="display:block;width:100%"></div>
            <div><img id=f src=p.png style="box-sizing:border-box;padding:16px 0;height:200px"></div>
            <div><img id=g src=p.png style="box-sizing:border-box;border:8px solid;width:200px"></div>
            <div><img id=h src=p.png style="width:100px;min-width:fit-content"></div>
            <div><img id=i class=pad src=p.png style="display:block;max-width:150px"></div>
            <div style="position:relative;height:300px">
                <img id=j class=pad src=p.png style="position:absolute;width:200px"></div>
            </body>"#;
        let dom = Dom::parse_document(html);
        let layout = lay_graphical(html, 800.0, &images);
        // CSSOM View measures border boxes, of block-level and inline images
        // alike (an inline image's padding rides the line beside its piece).
        let check = |id: &str, (width, height): (f64, f64), why: &str| {
            let rect = layout.boxes[&dom.get_by_id(id).unwrap()];
            assert!(
                (rect.width - width).abs() < 0.01 && (rect.height - height).abs() < 0.01,
                "{id}: {}x{} for {width}x{height} {why}",
                rect.width,
                rect.height
            );
        };
        check("a", (200.0, 210.0), "a 200px border box");
        check("b", (216.0, 270.0), "fit-content is the natural width");
        check("c", (248.0, 270.0), "a 248px border box");
        check("d", (200.0, 210.0), "");
        check("e", (250.0, 272.5), "");
        check("f", (134.4, 200.0), "a 200px-high border box");
        check("g", (200.0, 246.0), "a 200x246 border box");
        check("h", (216.0, 270.0), "");
        check("i", (150.0, 147.5), "");
        check("j", (200.0, 210.0), "");
    }

    #[test]
    fn sourceless_images_with_alt_render_their_text_inline() {
        // HTML Rendering #images-3: an img with no src and a non-empty alt
        // represents the text and is not expected to change, so outside
        // quirks mode it is a non-replaced phrasing element holding the
        // text, whatever its dimension attributes or aspect ratio. In quirks
        // mode an img that already has both dimensions stays replaced.
        let body = r#"<body style="margin:0;font:16px/19px sans-serif">
            <div id=a style="display:flex;width:250px"><img id=ia width=125 height=125
                alt="Album Cover" style="width:auto;height:auto"><span>text</span></div>
            <div id=d><img id=id width=125 height=125 alt="Album Cover"></div>
            <div id=e><img id=ie alt="Album Cover" style="aspect-ratio:1/1"></div>
            <div id=n><img id=in width=30 height=20 alt=""></div></body>"#;
        for (doctype, quirks) in [("<!DOCTYPE html>", false), ("", true)] {
            let html = format!("{doctype}{body}");
            let dom = Dom::parse_document(&html);
            let layout = lay_graphical(&html, 800.0, &HashMap::new());
            let rect = |id: &str| layout.boxes[&dom.get_by_id(id).unwrap()];
            for id in ["a", "e"] {
                assert!(rect(id).height < 25.0, "{id} {quirks}: {}", rect(id).height);
            }
            assert!(rect("ia").width < 125.0, "{quirks}");
            if quirks {
                assert_eq!((rect("id").width, rect("id").height), (125.0, 125.0));
            } else {
                assert!(rect("d").height < 25.0, "{}", rect("d").height);
            }
            // An empty alt represents nothing: a replaced box of its size.
            assert_eq!((rect("in").width, rect("in").height), (30.0, 20.0));
            graphical_text(&layout, "Album Cover");
        }
    }

    #[test]
    fn sourceless_images_with_alt_and_a_box_display_hold_the_text_in_that_box() {
        // HTML Rendering #images-3: such an img is a non-replaced element,
        // so with `display:inline-block` (a common reset), a block-level
        // display or a float it is a box of that display holding the text,
        // which exports its line's baseline (CSS 2 §10.8.1). #dimRendering
        // still maps the width/height attributes to its dimension properties
        // and their pair to `aspect-ratio: auto w / h`, below author styles.
        let html = r#"<!DOCTYPE html><style>img{display:inline-block}</style>
            <body style="margin:0;font:16px/20px sans-serif">
            <p>x <img id=a alt="Album Cover" width=125 height=60>|after</p>
            <p><img id=b alt="Logo" style="width:100px;height:40px"></p>
            <p><img id=c alt="Auto" width=125 height=60 style="height:auto"></p>
            <p><img id=d alt="Ratio" style="height:40px;aspect-ratio:2"></p>
            <p><img id=e alt="Wide" width=125 height=60 style="width:200px;height:auto"></p>
            <p><img id=f alt="Block" width=125 height=60 style="display:block"></p>
            <div><img id=g alt="Float" width=100 height=50 style="float:left"></div>
            <p style="clear:both"><img id=h alt="Inline" width=125 height=60 style="display:inline"></p>
            </body>"#;
        let dom = Dom::parse_document(html);
        let layout = lay_graphical(html, 800.0, &HashMap::new());
        let size = |id: &str| {
            let rect = layout.boxes[&dom.get_by_id(id).unwrap()];
            (rect.width, rect.height)
        };
        for (id, expected) in [
            ("a", (125.0, 60.0)),
            ("b", (100.0, 40.0)),
            ("c", (125.0, 60.0)),
            ("d", (80.0, 40.0)),
            ("e", (200.0, 96.0)),
            ("f", (125.0, 60.0)),
            ("g", (100.0, 50.0)),
        ] {
            assert_eq!(size(id), expected, "{id}");
        }
        // A non-replaced inline box takes no dimension properties.
        assert!(size("h").1 < 25.0, "{:?}", size("h"));
        let a = layout.boxes[&dom.get_by_id("a").unwrap()];
        let (x, y, _) = graphical_text(&layout, "Album Cover");
        assert!(x >= a.left as f32 && y >= a.top as f32, "{x},{y} in {a:?}");
        assert_eq!(y, graphical_text(&layout, "|after").1);
    }

    #[test]
    fn undecoded_image_with_aspect_ratio_reserves_box() {
        let out = lay(
            r#"<body style="margin:0"><img src="i.png" style="width:160px;aspect-ratio:2/1" alt="x"></body>"#,
            40,
        );
        let (_, img) = first_image(&out);
        assert_eq!((img.width, img.height), (20, 5), "160×80px from the ratio");
        assert_eq!(img.image, None, "reserved, not yet decoded");
    }

    #[test]
    fn thumbnail_row_wraps_into_grid() {
        // The image-heavy gate: six 10×4 thumbnails at 40 cols pack four to
        // a line and wrap, exactly like a browser's inline image run.
        let images = img_sizes(&[("http://e.com/t.png", 10, 4)]);
        let html = r#"<body style="margin:0"><p style="margin:0"><img src="t.png"><img src="t.png"><img src="t.png"><img src="t.png"><img src="t.png"><img src="t.png"></p></body>"#;
        let out = lay_images(html, 40, &images);
        let row0: Vec<u16> = out.rows[0].items.iter().map(|i| i.col).collect();
        assert_eq!(row0, vec![0, 10, 20, 30]);
        let row4: Vec<u16> = out.rows[4].items.iter().map(|i| i.col).collect();
        assert_eq!(row4, vec![0, 10], "fifth and sixth wrap to the next strip");
    }

    #[test]
    fn text_input_size_attr_sets_replaced_box_not_glyph_padding() {
        let layout = lay_graphical(
            r#"<body style="margin:0"><form action="/s"><input id="q" name="q" placeholder="q" size="10"><input id="r" name="r" placeholder="r"></form></body>"#,
            640.0,
            &HashMap::new(),
        );
        let q_glyph = layout
            .paint
            .primitives
            .iter()
            .find_map(|primitive| match primitive {
                crate::render::Primitive::GlyphRun { shaped, .. }
                    if shaped.text.starts_with('q') =>
                {
                    Some(shaped)
                }
                _ => None,
            })
            .expect("q widget");
        assert_eq!(q_glyph.text, "q");
        let dom = Dom::parse_document(
            r#"<body style="margin:0"><form action="/s"><input id="q" name="q" placeholder="q" size="10"><input id="r" name="r" placeholder="r"></form></body>"#,
        );
        let q = dom.get_by_id("q").unwrap();
        let r = dom.get_by_id("r").unwrap();
        let base = Url::parse("http://e.com/").unwrap();
        let (forms, controls) = crate::http::extract_forms_arena(&dom, &base, None);
        let layout = lay_out_graphical(
            &dom,
            &base,
            Viewport::new(640.0, 300.0),
            &forms,
            &controls,
            &HashMap::new(),
        );
        let q_box = layout.boxes.get(&q).expect("q control box");
        let r_box = layout.boxes.get(&r).expect("r control box");
        assert!(
            q_box.width > f64::from(q_glyph.advance),
            "{q_box:?} {q_glyph:?}"
        );
        assert!(r_box.width > q_box.width, "{q_box:?} {r_box:?}");
    }

    #[test]
    fn placeholder_text_paints_with_its_pseudo_element_style() {
        // CSS Pseudo 4 #placeholder-pseudo: a control presenting its
        // placeholder (HTML #attr-input-placeholder) paints it in the
        // ::placeholder style, whose legacy aliases also apply; the control's
        // own box and line remain. The UA color is the control's color at
        // 54% alpha, and only the types the attribute applies to show it.
        use crate::render::{PaintColor, Primitive};
        let html = r#"<!doctype html><style>body{margin:0;font:16px sans-serif}
            input,textarea{display:block;width:300px;font:16px sans-serif;color:#000;
            padding:0;border:0;background:none}
            #a::placeholder{color:rgb(0,128,0);font-size:24px;text-align:right;
            text-transform:uppercase}
            #b::-webkit-input-placeholder{color:red;opacity:.5}
            #c::placeholder{visibility:hidden}
            #ta::-moz-placeholder{color:rgb(128,0,128)}
            </style><input id=plain placeholder=plain><input id=a placeholder=big>
            <input id=b placeholder=faded><input id=c placeholder=hidden>
            <input id=v placeholder=hint value=typed><input id=pw type=password placeholder=secret>
            <input id=n type=number placeholder=count><input id=d type=date placeholder=never>
            <textarea id=ta placeholder=area></textarea>"#;
        let layout = lay_graphical(html, 640.0, &HashMap::new());
        let primitives = &layout.paint.primitives;
        let run = |text: &str| {
            primitives
                .iter()
                .enumerate()
                .find_map(|(index, p)| match p {
                    Primitive::GlyphRun {
                        shaped,
                        color,
                        origin,
                        ..
                    } if shaped.text == text => Some((index, *color, *origin, shaped)),
                    _ => None,
                })
        };
        let (_, color, _, plain) = run("plain").expect("UA placeholder");
        assert!(
            matches!(color, PaintColor::Rgba(0, 0, 0, 137..=138)),
            "{color:?}"
        );
        let (_, color, origin, big) = run("BIG").expect("transformed placeholder");
        assert_eq!(color, PaintColor::Rgba(0, 128, 0, 255));
        assert_eq!(big.runs[0].font_size, 24.0);
        assert!(
            (origin.x + big.advance - 300.0).abs() < 0.5,
            "right-aligned: {origin:?} {}",
            big.advance
        );
        assert_eq!(
            big.line_height, plain.line_height,
            "centered on the control's own line"
        );
        let dom = Dom::parse_document(html);
        let height = |id: &str| layout.boxes[&dom.get_by_id(id).unwrap()].height;
        assert_eq!(height("a"), height("plain"), "the control keeps its size");
        let (index, color, _, _) = run("faded").expect("aliased placeholder");
        assert_eq!(color, PaintColor::Rgba(255, 0, 0, 255));
        assert!(
            matches!(&primitives[index - 1], Primitive::PushLayer(layer) if layer.opacity == 0.5)
                && matches!(
                    primitives[index + 1..]
                        .iter()
                        .find(|p| !matches!(p, Primitive::HitRegion(_))),
                    Some(Primitive::PopLayer)
                ),
            "opacity groups the placeholder text"
        );
        assert!(run("hidden").is_none(), "visibility: hidden");
        assert_eq!(run("typed").unwrap().1, PaintColor::Rgba(0, 0, 0, 255));
        assert!(run("hint").is_none());
        assert!(run("secret").is_some() && run("count").is_some());
        assert!(run("never").is_none(), "date inputs have no placeholder");
        assert_eq!(run("area").unwrap().1, PaintColor::Rgba(128, 0, 128, 255));

        // Terminal cells carry no CSS color; a placeholder that paints
        // nothing leaves its widget blank.
        let out = lay_with_forms(
            r#"<style>#c::placeholder{visibility:hidden}</style><form>
            <input id=c name=c placeholder=hidden><input name=d placeholder=shown></form>"#,
            80,
            &HashMap::new(),
        );
        let widgets: Vec<&str> = out
            .rows
            .iter()
            .flat_map(|row| row.items.iter())
            .filter(|item| item.kind == ItemKind::Form)
            .map(|item| item.text.as_str())
            .collect();
        assert!(
            widgets[0].starts_with("[      ") && !widgets[0].contains("hidden"),
            "{widgets:?}"
        );
        assert!(widgets[1].starts_with("[shown"), "{widgets:?}");
    }

    #[test]
    fn css_width_sizes_text_input() {
        let out = lay_with_forms(
            r#"<body style="margin:0"><form action="/s"><input name="q" style="width:80px"></form></body>"#,
            80,
            &HashMap::new(),
        );
        let q = out
            .rows
            .iter()
            .flat_map(|r| &r.items)
            .find(|i| i.kind == ItemKind::Form)
            .expect("widget");
        assert!(
            (10..=20).contains(&display_width(&q.text)),
            "80 CSS px is adapted to a coherent terminal label"
        );
    }

    #[test]
    fn graphical_controls_do_not_paint_terminal_widget_syntax() {
        // WHATWG HTML form rendering + implicit submission: an input paints
        // its value/placeholder inside its CSS-sized box. A form without an
        // authored submit button does not gain one merely because Enter can
        // submit it. Brackets remain a terminal-only affordance.
        let html = r#"<body style="margin:0"><form action="/results" style="display:flex;width:320px">
            <input name="search_query" placeholder="Suchen" style="width:100%">
        </form></body>"#;
        let graphics = lay_graphical(html, 400.0, &HashMap::new());
        let painted: Vec<_> = graphics
            .paint
            .primitives
            .iter()
            .filter_map(|primitive| match primitive {
                crate::render::Primitive::GlyphRun { shaped, .. } => Some(shaped.text.as_str()),
                _ => None,
            })
            .collect();
        assert!(painted.iter().any(|text| text.starts_with("Suchen")));
        assert!(
            painted
                .iter()
                .all(|text| !text.contains('[') && !text.contains(']') && !text.contains("Submit")),
            "graphical paint leaked terminal/synthetic content: {painted:?}"
        );

        let terminal = lay_with_forms(html, 60, &HashMap::new());
        let terminal = terminal_text(&terminal);
        assert!(
            terminal.contains("[Suchen"),
            "terminal affordance retained: {terminal:?}"
        );
        assert!(
            !terminal.contains("Submit"),
            "no synthetic submit: {terminal:?}"
        );
    }

    #[test]
    fn graphical_text_control_uses_css_box_not_placeholder_and_hits_full_box() {
        // HTML Rendering §15.5.6 + CSS UI 4 §7.2: a normal one-line field
        // is a replaced inline-block. Its placeholder scrolls/clips inside the
        // used CSS box; authored background/padding paint on that whole box,
        // and activation is not limited to the glyph ink.
        let dom = Dom::parse_document(
            r#"<body style="margin:0"><form action="/s" style="width:280px">
               <input id=q name=q placeholder="a placeholder much wider than the declared field and its containing form"
                 style="box-sizing:border-box;width:100%;padding:7px 10px;background:#123456;border:0">
               </form></body>"#,
        );
        let base = Url::parse("http://e.com/").unwrap();
        let (forms, controls) = crate::http::extract_forms_arena(&dom, &base, None);
        let q = dom.get_by_id("q").unwrap();
        let layout = lay_out_graphical(
            &dom,
            &base,
            Viewport::new(500.0, 300.0),
            &forms,
            &controls,
            &HashMap::new(),
        );
        let geometry = layout.boxes.get(&q).expect("input geometry");
        assert!((geometry.width - 280.0).abs() < 0.1, "{geometry:?}");
        assert!(
            geometry.height > 20.0,
            "padding contributes to height: {geometry:?}"
        );

        let shape_rect = |shape: &crate::render::PaintShape| match shape {
            crate::render::PaintShape::Rect(rect)
            | crate::render::PaintShape::RoundedRect { rect, .. } => Some(*rect),
            crate::render::PaintShape::Path(_)
            | crate::render::PaintShape::Polygon { .. }
            | crate::render::PaintShape::Geometry(_) => None,
        };
        let painted = layout
            .paint
            .primitives
            .iter()
            .find_map(|primitive| match primitive {
                crate::render::DisplayCommand::Fill {
                    shape,
                    brush:
                        crate::render::PaintBrush::Solid(crate::render::PaintColor::Rgba(
                            0x12,
                            0x34,
                            0x56,
                            0xff,
                        )),
                } => shape_rect(shape),
                _ => None,
            });
        let painted = painted.expect("authored input background fill");
        assert!((painted.width - 280.0).abs() < 0.1, "{painted:?}");
        let hit = layout
            .paint
            .primitives
            .iter()
            .find_map(|primitive| match primitive {
                crate::render::DisplayCommand::HitRegion(region)
                    if region.node == q
                        && matches!(region.link, Some(crate::doc::Link::Form { .. })) =>
                {
                    Some(region.rect)
                }
                _ => None,
            });
        let hit = hit.expect("full form activation region");
        assert!((hit.width - 280.0).abs() < 0.1, "{hit:?}");
    }

    #[test]
    fn auto_width_control_uses_its_own_computed_font() {
        let dom = Dom::parse_document(
            r#"<body style="margin:0"><form style="font-size:40px">
               <input id=s type=submit value="Go"
                 style="font-size:10px;padding:0;border:0">
               </form></body>"#,
        );
        let base = Url::parse("http://e.com/").unwrap();
        let (forms, controls) = crate::http::extract_forms_arena(&dom, &base, None);
        let submit = dom.get_by_id("s").unwrap();
        let layout = lay_out_graphical(
            &dom,
            &base,
            Viewport::new(500.0, 300.0),
            &forms,
            &controls,
            &HashMap::new(),
        );
        let geometry = layout.boxes.get(&submit).expect("submit geometry");
        assert!(
            geometry.width < 30.0,
            "control must not inherit the surrounding 40px label metrics: {geometry:?}"
        );
    }

    #[test]
    fn button_ua_border_box_keeps_its_authored_width() {
        // WHATWG HTML Rendering §15.5.6: button controls use
        // `box-sizing: border-box` in the UA style sheet. Padding and borders
        // therefore fit inside an authored width instead of enlarging the
        // control (as happened to Archive's compact sort-direction button).
        let dom = Dom::parse_document(
            r#"<body style="margin:0"><button id=sort type=button
               style="width:30px;padding:7px 8px;border:1px solid">↕</button></body>"#,
        );
        let base = Url::parse("http://e.com/").unwrap();
        let (forms, controls) = crate::http::extract_forms_arena(&dom, &base, None);
        let sort = dom.get_by_id("sort").unwrap();
        let layout = lay_out_graphical(
            &dom,
            &base,
            Viewport::new(500.0, 200.0),
            &forms,
            &controls,
            &HashMap::new(),
        );
        let geometry = layout.boxes.get(&sort).expect("button geometry");
        assert!((geometry.width - 30.0).abs() < 0.1, "{geometry:?}");
    }

    #[test]
    fn base_checkable_mark_is_the_middle_child_and_unchecked_reserves_its_box() {
        let html = r#"<!DOCTYPE html><style>
        input {appearance:base;width:100px;height:40px;line-height:1}
        input::before {content:"L"}
        input::checkmark {content:"M"}
        input::after {content:"R"}
        </style><input id=c type=checkbox checked><input id=d type=checkbox>"#;
        let dom = Dom::parse_document(html);
        let layout = lay_graphical(html, 400., &ImageSizes::new());
        for name in ["c", "d"] {
            let rect = layout.boxes[&dom.get_by_id(name).unwrap()];
            assert_eq!((rect.width, rect.height), (100., 40.));
        }
        let text = layout
            .paint
            .primitives
            .iter()
            .filter_map(|primitive| match primitive {
                crate::render::Primitive::GlyphRun { shaped, .. } => Some(shaped.text.as_str()),
                _ => None,
            })
            .collect::<String>();
        assert_eq!(text, "LMRLR");
        let [l, m, r] = ["L", "M", "R"].map(|glyph| graphical_text(&layout, glyph).0);
        assert!(l < m && m < r);
    }

    #[test]
    fn file_selector_button_and_selection_text_are_separate_inline_boxes() {
        let mut dom = Dom::parse_document(
            r#"<!doctype html><style>
        input{field-sizing:content}
        input::file-selector-button {background:green;color:white;width:122px;height:36px}
        input.disappear::file-selector-button {display:none}
        </style><input id=f type=file>"#,
        );
        let file = dom.get_by_id("f").unwrap();
        dom.set_input_files(file, vec!["plan.txt".into()]);
        let base = Url::parse("http://e.com/").unwrap();
        let layout = |dom: &Dom| {
            let (forms, controls) = crate::http::extract_forms_arena(dom, &base, None);
            lay_out_graphical(
                dom,
                &base,
                Viewport::new(680., 380.),
                &forms,
                &controls,
                &ImageSizes::new(),
            )
        };
        let before = layout(&dom);
        let filename = graphical_text(&before, "plan.txt").0;
        let button = graphical_text(&before, crate::doc::FILE_BUTTON_LABEL).0;
        assert!(filename < button);
        assert!(before.boxes[&file].height >= 36.);
        dom.set_attr(file, "class", "disappear");
        let after = layout(&dom);
        graphical_text(&after, "plan.txt");
        assert!(after.paint.primitives.iter().all(|p|!matches!(p,
            crate::render::Primitive::GlyphRun{shaped,..} if shaped.text.contains(crate::doc::FILE_BUTTON_LABEL))));
        assert!(after.boxes[&file].width + 120. <= before.boxes[&file].width);
    }

    #[test]
    fn custom_select_picker_generates_children_without_replacing_the_button() {
        let mut dom = Dom::parse_document(
            r#"<!doctype html><style>
            select,::picker(select){appearance:base}
            select::picker(select)::before {content:"Start";display:block}
            select::picker(select)::after {content:"Finish";display:block}
            select::picker(select)::placeholder {color:red}
            </style><select id=s><option>Item</select>"#,
        );
        let id = dom.get_by_id("s").unwrap();
        dom.set_picker_open(id, true);
        let base = Url::parse("http://e.com/").unwrap();
        let (forms, controls) = crate::http::extract_forms_arena(&dom, &base, None);
        let layout = lay_out_graphical(
            &dom,
            &base,
            Viewport::new(520., 460.),
            &forms,
            &controls,
            &ImageSizes::new(),
        );
        let layer = layout
            .paint
            .top_layer
            .iter()
            .flat_map(|layer| &layer.primitives)
            .filter_map(|p| match p {
                crate::render::Primitive::GlyphRun { shaped, .. } => Some(shaped.text.as_str()),
                _ => None,
            })
            .collect::<String>();
        assert!(
            layer.starts_with("Start") && layer.contains("Item") && layer.ends_with("Finish"),
            "{layer:?}"
        );
        graphical_text(&layout, "Item");
        assert!(!layout.paint.primitives.iter().any(|p| matches!(p,
            crate::render::Primitive::GlyphRun{shaped,..} if shaped.text.contains("Start"))));
    }

    #[test]
    fn checkbox_and_radio_have_one_native_appearance() {
        // WHATWG HTML Rendering §15.5.10: each checkable input is a single
        // widget, drawn as the largest square in its content box. A generic
        // text-control fill/stroke must not be painted around it.
        let dom = Dom::parse_document(
            r#"<body style="margin:0"><form>
               <input id=c type=checkbox><input id=r type=radio name=g>
               <input id=t type=text>
               </form></body>"#,
        );
        let base = Url::parse("http://e.com/").unwrap();
        let (forms, controls) = crate::http::extract_forms_arena(&dom, &base, None);
        let layout = lay_out_graphical(
            &dom,
            &base,
            Viewport::new(500.0, 200.0),
            &forms,
            &controls,
            &HashMap::new(),
        );
        let shape_rect = |shape: &crate::render::PaintShape| match shape {
            crate::render::PaintShape::Rect(rect)
            | crate::render::PaintShape::RoundedRect { rect, .. } => Some(*rect),
            crate::render::PaintShape::Path(_)
            | crate::render::PaintShape::Polygon { .. }
            | crate::render::PaintShape::Geometry(_) => None,
        };
        // The rectangles filled or stroked over the control's border box.
        let surfaces = |node| {
            let control = layout
                .paint
                .primitives
                .iter()
                .find_map(|command| match command {
                    crate::render::DisplayCommand::HitRegion(hit) if hit.node == node => {
                        Some(hit.rect)
                    }
                    _ => None,
                })
                .expect("checkable control box");
            let rects: Vec<_> = layout
                .paint
                .primitives
                .iter()
                .filter_map(|command| match command {
                    crate::render::DisplayCommand::Fill { shape, .. }
                    | crate::render::DisplayCommand::Stroke { shape, .. } => shape_rect(shape),
                    _ => None,
                })
                .filter(|rect| {
                    rect.x < control.x + control.width
                        && control.x < rect.x + rect.width
                        && rect.y < control.y + control.height
                        && control.y < rect.y + rect.height
                })
                .collect();
            (control, rects)
        };
        // The checkbox's own rounded square fill and stroke, nothing wider.
        let (control, rects) = surfaces(dom.get_by_id("c").unwrap());
        let side = control.width.min(control.height);
        assert_eq!(rects.len(), 2, "{rects:?}");
        assert!(
            rects
                .iter()
                .all(|rect| rect.width <= side && rect.height <= side),
            "{control:?} {rects:?}"
        );
        // A radio button's widget is circular paths only.
        let (_, rects) = surfaces(dom.get_by_id("r").unwrap());
        assert!(rects.is_empty(), "{rects:?}");
        assert!(layout.paint.primitives.iter().any(|command| matches!(
            command,
            crate::render::DisplayCommand::Fill {
                brush: crate::render::PaintBrush::Solid(crate::render::PaintColor::Rgba(
                    255, 255, 255, 255
                )),
                ..
            }
        )));
    }

    #[test]
    fn floated_control_intrinsic_width_does_not_double_count_edges() {
        let dom = Dom::parse_document(
            r#"<body style="margin:0"><form>
               <input id=s type=submit value="Go"
                 style="float:right;font-size:10px;padding:5px;text-align:center;background:#e93250;border:1px solid">
               </form></body>"#,
        );
        let base = Url::parse("http://e.com/").unwrap();
        let (forms, controls) = crate::http::extract_forms_arena(&dom, &base, None);
        let submit = dom.get_by_id("s").unwrap();
        let layout = lay_out_graphical(
            &dom,
            &base,
            Viewport::new(500.0, 300.0),
            &forms,
            &controls,
            &HashMap::new(),
        );
        let geometry = layout.boxes.get(&submit).expect("submit geometry");
        let expected = f64::from(
            crate::text::shape(
                "Go",
                &crate::text::TextStyle {
                    size: 10.0,
                    ..crate::text::TextStyle::default()
                },
            )
            .advance,
        ) + 12.0;
        assert!((geometry.width - expected).abs() < 0.1, "{geometry:?}");

        let shape_rect = |shape: &crate::render::PaintShape| match shape {
            crate::render::PaintShape::Rect(rect)
            | crate::render::PaintShape::RoundedRect { rect, .. } => Some(*rect),
            crate::render::PaintShape::Path(_)
            | crate::render::PaintShape::Polygon { .. }
            | crate::render::PaintShape::Geometry(_) => None,
        };
        let authored_surfaces: Vec<_> = layout
            .paint
            .primitives
            .iter()
            .filter_map(|primitive| match primitive {
                crate::render::DisplayCommand::Fill {
                    shape,
                    brush:
                        crate::render::PaintBrush::Solid(crate::render::PaintColor::Rgba(
                            0xe9,
                            0x32,
                            0x50,
                            0xff,
                        )),
                } => shape_rect(shape),
                _ => None,
            })
            .collect();
        assert_eq!(
            authored_surfaces.len(),
            1,
            "blockification must not paint a nested control surface: {authored_surfaces:?}"
        );
        assert!(
            (authored_surfaces[0].width - geometry.width as f32).abs() < 0.1,
            "authored background and used border box diverged: {authored_surfaces:?} {geometry:?}"
        );
        let full_hit = layout.paint.primitives.iter().any(|primitive| {
            matches!(primitive,
                crate::render::DisplayCommand::HitRegion(region)
                    if region.node == submit
                        && (region.rect.width - geometry.width as f32).abs() < 0.1)
        });
        assert!(full_hit, "the complete floated control must be activatable");
    }

    #[test]
    fn fixed_boxes_in_a_frame_use_the_frames_viewport() {
        // CSS Position 3 #fixed-cb: a fixed box's containing block is its
        // document's viewport; for a child navigable that is the iframe's
        // content box, not the top-level viewport.
        let mut dom = Dom::parse_document(
            r#"<body style="margin:0"><div style="padding:30px 0 0 50px">
               <iframe id=f style="width:120px;height:80px;border:0"></iframe></div></body>"#,
        );
        let frame = dom.get_by_id("f").unwrap();
        dom.install_frame_document(
            frame,
            r#"<body style="margin:0"><div id=fx style="position:fixed;top:0;left:0;width:100%;height:100%">log</div></body>"#,
            "https://frame.test/log",
        )
        .unwrap();
        let base = Url::parse("https://page.test/").unwrap();
        let layout = lay_out_graphical(
            &dom,
            &base,
            Viewport::new(400.0, 300.0),
            &[],
            &HashMap::new(),
            &HashMap::new(),
        );
        let fixed = layout.boxes[&dom.get_by_id("fx").unwrap()];
        assert_eq!((fixed.width, fixed.height), (120.0, 80.0), "{fixed:?}");
    }

    #[test]
    fn nowrap_content_may_wrap_at_a_preceding_normal_space() {
        // CSS Text 3 #line-breaking: the box containing a space controls the
        // soft wrap opportunity there. A space kept from normal text before
        // `<nobr>` content still lets that content start the next line.
        let html = r#"<!doctype html><body style="margin:0;font:16px/20px sans-serif">
            <div id=a style="width:150px">label text <nobr>unbreakable nowrap words</nobr></div>
            <div id=b style="width:150px">label text <nobr><input size=12></nobr></div>"#;
        let dom = Dom::parse_document(html);
        let layout = lay_graphical(html, 800.0, &HashMap::new());
        let height = |id: &str| layout.boxes[&dom.get_by_id(id).unwrap()].height;
        assert_eq!(height("a"), 40.0);
        assert!(height("b") > 30.0, "{}", height("b"));
    }

    #[test]
    fn iframe_keeps_replaced_viewport_size_and_clips_nested_document() {
        // HTML Rendering §15.2/§15.4.1: a child navigable is sized to the
        // iframe content box and the iframe remains a replaced element. Its
        // document must not become an unconstrained parent-document sibling.
        let mut dom = Dom::parse_document(
            r#"<body style="margin:0;background:white"><div style="width:400px">
               <iframe id=f style="width:50%;height:74px;border:0"></iframe><span>after</span>
               </div></body>"#,
        );
        let frame = dom.get_by_id("f").unwrap();
        dom.install_frame_document(
            frame,
            r#"<body style="margin:0"><div style="position:relative;width:300px;height:74px;background:lime">
               <span id=inside style="position:absolute;right:0;bottom:0">nested viewport content</span>
               </div></body>"#,
            "https://frame.test/widget",
        )
        .unwrap();
        let base = Url::parse("https://page.test/").unwrap();
        let layout = lay_out_graphical(
            &dom,
            &base,
            Viewport::new(400.0, 300.0),
            &[],
            &HashMap::new(),
            &HashMap::new(),
        );
        let geometry = layout.boxes.get(&frame).expect("iframe geometry");
        assert!((geometry.width - 200.0).abs() < 0.1, "{geometry:?}");
        assert!((geometry.height - 74.0).abs() < 0.1, "{geometry:?}");
        // Check the composited viewport, rather than requiring a clip baked
        // into each glyph (which would incorrectly move when it scrolls).
        let raster = crate::render::headless::render_paint(
            &layout.paint,
            crate::core::CssSize::new(400., 300.),
        )
        .unwrap();
        let at = |x: usize, y: usize| &raster.pixels[(y * 400 + x) * 4..(y * 400 + x) * 4 + 3];
        assert_eq!(at(190, 10), [0, 255, 0]);
        assert_eq!(
            at(210, 10),
            [255, 255, 255],
            "child canvas must end at the viewport edge"
        );
        assert_eq!(
            at(190, 85),
            [255, 255, 255],
            "child canvas must end at the viewport bottom"
        );
    }

    #[test]
    fn iframe_percentage_attributes_size_live_and_serialized_viewports() {
        // HTML #dimRendering / #rules-for-parsing-dimension-values: an iframe's
        // percentage hint resolves against its containing block. Child content
        // and CSSOM geometry must see the same viewport as either frontend.
        let mut dom = Dom::parse_document(
            r#"<body style="margin:0"><div style="width:512px;height:400px">
            <iframe id=f width="75%" height="50%" style="border:0"></iframe></div></body>"#,
        );
        let frame = dom.get_by_id("f").unwrap();
        dom.install_frame_document(frame,
            r#"<body style="margin:0"><div id=track style="width:100%;height:40px;background:blue"></div></body>"#,
            "https://frame.test/widget").unwrap();
        let base = Url::parse("https://page.test/").unwrap();
        for (style, expected) in [
            ("border:0", (384., 200.)),
            ("border:0;width:auto;height:auto", (300., 150.)),
        ] {
            dom.set_attr(frame, "style", style);
            let snapshot = Dom::parse_document(&dom.serialize(crate::dom::DOCUMENT));
            for tree in [&dom, &snapshot] {
                let frame = tree
                    .get_by_id("f")
                    .or_else(|| {
                        tree.descendants(crate::dom::DOCUMENT)
                            .find(|&node| tree.attr(node, "data-trust-frame").is_some())
                    })
                    .unwrap();
                let layout = lay_out_graphical(
                    tree,
                    &base,
                    Viewport::new(800., 600.),
                    &[],
                    &HashMap::new(),
                    &HashMap::new(),
                );
                let geometry = &layout.boxes[&frame];
                assert!((geometry.width - expected.0).abs() < 0.1, "{geometry:?}");
                assert!((geometry.height - expected.1).abs() < 0.1, "{geometry:?}");
                let track = tree.get_by_id("track").unwrap();
                assert!((layout.boxes[&track].width - expected.0).abs() < 0.1);
            }
        }
    }

    #[test]
    fn serialized_frame_keeps_fixed_viewport_and_flex_body_alignment() {
        // The resident page actor serializes its live DOM before the native
        // frontend reparses and lays it out. That adapter must preserve the
        // same two-box model as `Tree::frame`: a positioned replaced viewport
        // containing the child document's BODY formatting context.
        let mut resident = Dom::parse_document(
            r#"<body style="margin:0"><iframe id=f
               style="position:fixed;inset:0;width:100%;height:100%;border:0"></iframe>
               <p id=after style="margin:0">after</p></body>"#,
        );
        let frame = resident.get_by_id("f").unwrap();
        resident
            .install_frame_document(
                frame,
                r#"<body style="display:flex;flex-direction:column;align-items:center;
                   min-height:100vh;margin:0"><main id=shell style="width:400px">
                   centered shell</main></body>"#,
                "https://frame.test/",
            )
            .unwrap();

        let html = resident.serialize_live(crate::dom::DOCUMENT, &std::collections::HashSet::new());
        let snapshot = Dom::parse_document(&html);
        let shell = snapshot.get_by_id("shell").unwrap();
        let after = snapshot.get_by_id("after").unwrap();
        let base = Url::parse("https://page.test/").unwrap();
        let layout = lay_out_graphical(
            &snapshot,
            &base,
            Viewport::new(800.0, 600.0),
            &[],
            &HashMap::new(),
            &HashMap::new(),
        );
        let shell = layout.boxes.get(&shell).expect("centered child shell");
        assert!((shell.left - 200.0).abs() < 0.1, "{shell:?}\n{html}");
        let after = layout.boxes.get(&after).expect("parent flow sibling");
        assert!(
            after.top < 1.0,
            "a fixed iframe must not consume space in parent flow: {after:?}\n{html}"
        );
    }

    #[test]
    fn document_root_seals_child_margins_and_applies_its_own_once() {
        // CSS Display #root, CSS2 #collapsing-margins and #root-height.
        for margin in [13., 0., -13.] {
            let html = format!(
                r#"<!doctype html><html id=root style="margin:{margin}px 0">
                <body style="margin:0"><div id=child style="margin:29px 0 31px;height:20px"></div></body></html>"#
            );
            let (dom, boxes) = measure(&html, 80, 24);
            let root = rect(&dom, &boxes, "root");
            let child = rect(&dom, &boxes, "child");
            assert_eq!(root.top, margin, "root margin is not doubled or clamped");
            assert_eq!(child.top, margin + 29., "child margin stays inside root");
            assert_eq!(root.height, 80., "both child margins stay inside root");
        }
        for context in ["display:flow-root", "overflow:hidden"] {
            let (dom, boxes) = measure(
                &format!(
                    r#"<body style="margin:0"><div id=context style="{context}">
                <div style="height:20px;margin:10px 0 30px"></div></div><div id=after style="height:5px"></div>"#
                ),
                80,
                24,
            );
            assert_eq!(rect(&dom, &boxes, "context").height, 60.);
            assert_eq!(rect(&dom, &boxes, "after").top, 60.);
        }
    }

    #[test]
    fn nested_document_retains_root_box_in_canonical_and_serialized_layout() {
        let mut resident = Dom::parse_document(
            r#"<!doctype html><body style="margin:0"><iframe id=f
            style="display:block;width:300px;height:150px;border:0"></iframe>"#,
        );
        let frame = resident.get_by_id("f").unwrap();
        resident
            .install_frame_document(
                frame,
                r#"<!doctype html><html style="margin:13px 17px;padding:7px;border:5px solid">
            <body style="margin:19px 23px;padding:11px;border:3px solid"><div id=child
            style="width:40px;height:20px;margin:29px 0 0 31px"></div></body></html>"#,
                "https://child.test/",
            )
            .unwrap();
        let static_snapshot = Dom::parse_document(&resident.serialize(crate::dom::DOCUMENT));
        let live_snapshot = Dom::parse_document(
            &resident.serialize_live(crate::dom::DOCUMENT, &Default::default()),
        );
        for dom in [&resident, &static_snapshot, &live_snapshot] {
            let layout = lay_out_graphical(
                dom,
                &Url::parse("https://parent.test/").unwrap(),
                Viewport::new(800., 600.),
                &[],
                &Default::default(),
                &Default::default(),
            );
            let root = dom
                .frame_root(frame)
                .or_else(|| {
                    dom.descendants(crate::dom::DOCUMENT)
                        .find(|&id| dom.attr(id, "data-trust-frame-root").is_some())
                })
                .unwrap();
            let root = layout.boxes[&root];
            let child = layout.boxes[&dom.get_by_id("child").unwrap()];
            assert_eq!((root.left, root.top), (17., 13.));
            assert_eq!(
                (child.left, child.top, child.width, child.height),
                (97., 87., 40., 20.)
            );
        }
    }

    #[test]
    fn canonical_frame_keeps_child_body_flex_formatting_context() {
        // This exercises Tree::frame directly, before the resident DOM is
        // serialized for another presentation arena. CSS Display 3 §2 makes
        // BODY's inner display type authoritative for its children in either
        // frontend path.
        let mut dom = Dom::parse_document(
            r#"<body style="margin:0"><iframe id=f
               style="width:800px;height:300px;border:0"></iframe></body>"#,
        );
        let frame = dom.get_by_id("f").unwrap();
        dom.install_frame_document(
            frame,
            r#"<body style="display:flex;flex-direction:column;align-items:center;margin:0">
               <main id=shell style="width:400px">centered shell</main></body>"#,
            "https://frame.test/",
        )
        .unwrap();
        let shell = dom.get_by_id("shell").unwrap();
        let base = Url::parse("https://page.test/").unwrap();
        let layout = lay_out_graphical(
            &dom,
            &base,
            Viewport::new(800.0, 600.0),
            &[],
            &HashMap::new(),
            &HashMap::new(),
        );
        let shell = layout.boxes.get(&shell).expect("centered child shell");
        assert!((shell.left - 200.0).abs() < 0.1, "{shell:?}");
    }

    #[test]
    fn iframe_content_navigable_is_an_independent_scrollport() {
        // HTML iframe content is a child navigable with its own viewport. CSS
        // Overflow 3 §2.3 makes overflowing content independently scrollable
        // within that viewport instead of extending the parent document.
        let mut dom = Dom::parse_document(
            r#"<style>iframe{width:200px;height:100px;overflow:scroll}</style>
               <body style="margin:0"><iframe id=f></iframe></body>"#,
        );
        let frame = dom.get_by_id("f").unwrap();
        dom.install_frame_document(
            frame,
            r#"<body style="margin:0"><div style="height:400px">child</div></body>"#,
            "https://frame.test/",
        )
        .unwrap();
        let base = Url::parse("https://page.test/").unwrap();
        let layout = lay_out_graphical(
            &dom,
            &base,
            Viewport::new(400.0, 300.0),
            &[],
            &HashMap::new(),
            &HashMap::new(),
        );
        let scroll = layout
            .paint
            .scroll_containers
            .iter()
            .find(|scroll| scroll.node == frame)
            .expect("iframe viewport is a scroll container");
        assert_eq!(scroll.viewport.width, 200.0);
        assert_eq!(scroll.viewport.height, 100.0);
        assert!(scroll.content.height >= 400.0, "{scroll:?}");
        assert!(scroll.vertical);
    }

    #[test]
    fn iframe_border_and_padding_do_not_create_child_scroll_overflow() {
        // HTML #the-page / CSS Overflow 3 #scrollable-overflow-calculation:
        // an embedding element's edges are outside the child Document.
        let mut dom = Dom::parse_document(
            r#"<body style="margin:0"><iframe id=f style="position:absolute;left:30px;top:40px;width:100px;height:60px;border:3px solid;padding:7px 11px"></iframe>"#,
        );
        let frame = dom.get_by_id("f").unwrap();
        dom.install_frame_document(frame, "<body style='margin:0'>", "https://frame.test/")
            .unwrap();
        let layout = lay_out_graphical(
            &dom,
            &Url::parse("https://page.test/").unwrap(),
            Viewport::new(400.0, 300.0),
            &[],
            &HashMap::new(),
            &HashMap::new(),
        );
        let scroll = layout
            .paint
            .scroll_containers
            .iter()
            .find(|scroll| scroll.node == frame)
            .unwrap();
        assert_eq!(
            scroll.viewport,
            crate::render::CssRect::new(44.0, 50.0, 100.0, 60.0)
        );
        assert_eq!(scroll.content, crate::core::CssSize::new(100.0, 60.0));
        assert!(!scroll.horizontal && !scroll.vertical, "{scroll:?}");
    }

    #[test]
    fn iframe_canvas_background_covers_the_complete_scrolling_area() {
        // CSS Backgrounds 3 §§2.11.1–2: the nested document's BODY
        // background is propagated to its canvas and the painting area covers
        // the complete canvas. It must not end after the BODY's 100%-of-
        // viewport box when descendants extend the child viewport's scrolling
        // area (the midosuji.neocities.org iframe regression).
        let mut dom = Dom::parse_document(
            r#"<style>iframe{width:120px;height:60px;overflow:scroll}</style>
               <body style="margin:0;background:#ff00ff"><iframe id=f></iframe></body>"#,
        );
        let frame = dom.get_by_id("f").unwrap();
        dom.install_frame_document(
            frame,
            r#"<html style="height:100%;background:transparent"><body style="height:100%;margin:0;background:#123456"><div id=tail style="height:240px">tail</div></body></html>"#,
            "https://frame.test/",
        )
        .unwrap();
        let base = Url::parse("https://page.test/").unwrap();
        let layout = lay_out_graphical(
            &dom,
            &base,
            Viewport::new(320.0, 200.0),
            &[],
            &HashMap::new(),
            &HashMap::new(),
        );
        let scroll = layout
            .paint
            .scroll_containers
            .iter()
            .find(|scroll| scroll.node == frame)
            .expect("iframe viewport scroll metadata");
        assert!(scroll.content.height >= 240.0, "{scroll:?}");

        let mut frame_scroll_depth = 0usize;
        let mut canvas = None;
        let mut nested_color_fills = 0usize;
        for command in &layout.paint.primitives {
            match command {
                crate::render::DisplayCommand::BeginScroll(node) if *node == frame => {
                    frame_scroll_depth += 1;
                }
                crate::render::DisplayCommand::EndScroll if frame_scroll_depth > 0 => {
                    frame_scroll_depth -= 1;
                }
                crate::render::DisplayCommand::Fill {
                    shape: crate::render::PaintShape::Rect(rect),
                    brush:
                        crate::render::PaintBrush::Solid(crate::render::PaintColor::Rgba(
                            18,
                            52,
                            86,
                            255,
                        )),
                } => {
                    nested_color_fills += 1;
                    if frame_scroll_depth > 0 {
                        canvas = Some(*rect);
                    }
                }
                _ => {}
            }
        }
        let canvas = canvas.expect("nested canvas fill inside iframe scroll scope");
        assert_eq!(
            nested_color_fills, 1,
            "the propagated BODY background must not repaint on its finite box"
        );
        assert!((canvas.x - scroll.viewport.x).abs() < 0.01, "{canvas:?}");
        assert!((canvas.y - scroll.viewport.y).abs() < 0.01, "{canvas:?}");
        assert!(
            canvas.height >= scroll.content.height,
            "canvas must cover the full scrolling area: {canvas:?} {scroll:?}"
        );
        let max_scroll = (scroll.content.height - scroll.viewport.height).max(0.0);
        assert!(
            canvas.y + canvas.height - max_scroll >= scroll.viewport.y + scroll.viewport.height,
            "canvas must still cover the scrollport at its maximum offset"
        );
    }

    #[test]
    fn indefinite_percentage_iframe_height_uses_replaced_fallback() {
        // CSS Sizing 3 §§3.2.1 and 5.1: the percentage cannot resolve against
        // this content-sized containing block, so it behaves as auto; an
        // iframe has no natural dimensions and uses the 300x150 fallback.
        // (A quirks document would resolve it against the viewport.)
        let mut dom = Dom::parse_document(
            r#"<!DOCTYPE html><body style="margin:0"><div style="width:200px">
               <iframe id=f style="width:100%;height:100%;overflow:scroll"></iframe>
               </div></body>"#,
        );
        let frame = dom.get_by_id("f").unwrap();
        dom.install_frame_document(
            frame,
            r#"<body style="margin:0"><div style="height:400px">child</div></body>"#,
            "https://frame.test/",
        )
        .unwrap();
        let base = Url::parse("https://page.test/").unwrap();
        let layout = lay_out_graphical(
            &dom,
            &base,
            Viewport::new(400.0, 300.0),
            &[],
            &HashMap::new(),
            &HashMap::new(),
        );
        let geometry = layout.boxes.get(&frame).expect("iframe geometry");
        assert!((geometry.height - 150.0).abs() < 0.1, "{geometry:?}");
        let scroll = layout
            .paint
            .scroll_containers
            .iter()
            .find(|scroll| scroll.node == frame)
            .expect("iframe viewport is independently scrollable");
        assert!((scroll.viewport.height - 150.0).abs() < 0.1, "{scroll:?}");
        assert!(scroll.content.height >= 400.0, "{scroll:?}");
    }

    #[test]
    fn fixed_subtree_retains_nested_scroll_container_metadata() {
        // CSS Position 3 §2 changes the fixed box's placement, not the CSS
        // Overflow 3 scroll-container status of its descendants. Graphical
        // fixed fragments are retained separately from normal flow, so their
        // scrollports must be collected explicitly for wheel hit testing.
        let layout = lay_graphical(
            r#"<body style="margin:0"><div style="position:fixed;inset:0">
               <div id=scroller style="width:200px;height:100px;overflow:auto">
               <div style="height:400px">child</div></div></div></body>"#,
            400.0,
            &HashMap::new(),
        );
        let scroller = layout
            .paint
            .scroll_containers
            .iter()
            .find(|scroll| scroll.viewport.width == 200.0 && scroll.viewport.height == 100.0)
            .expect("scrollport inside a fixed layer remains interactive");
        assert!(scroller.content.height >= 400.0, "{scroller:?}");
        assert!(scroller.vertical);
    }

    #[test]
    fn css_outline_paints_without_changing_control_layout() {
        // CSS UI 4 §3: outlines are drawn over/around the box, contribute only
        // to ink overflow, and must not consume layout space. The graphical
        // path retains the authored color; the terminal adapter expresses the
        // same paint-only decoration as box-drawing chrome even when ordinary
        // CSS borders are disabled.
        let html = r#"<body style="margin:0"><input name="q" value="text"
            style="width:80px;outline:2px solid #ff0000;outline-offset:2px"></body>"#;
        let graphics = lay_graphical(html, 320.0, &HashMap::new());
        // A solid outline is the filled band between its outer edge and the
        // border box grown by the offset.
        assert!(graphics.paint.primitives.iter().any(|primitive| matches!(
            primitive,
            crate::render::DisplayCommand::Fill {
                shape: crate::render::PaintShape::Path(_),
                brush: crate::render::PaintBrush::Solid(crate::render::PaintColor::Rgba(
                    255, 0, 0, 255
                )),
            }
        )));
        let terminal = lay_with_forms(html, 40, &HashMap::new());
        assert!(
            terminal
                .rows
                .iter()
                .flat_map(|row| row.items.iter())
                .any(|item| item.kind == ItemKind::Border),
            "outline should remain visible in the terminal adapter"
        );
    }

    #[test]
    fn percentage_control_width_is_auto_during_intrinsic_contribution() {
        // CSS Sizing 3 §5.2.1: a percentage size that is cyclic against an
        // intrinsically-sized grid track behaves as auto for the contribution.
        // Resolving 100% against the max-content probe's 10,000,000px sentinel
        // used to materialize about 2.6 million padding spaces and shape them.
        let dom =
            Dom::parse_document(r#"<form action="/s"><input name="q" style="width:100%"></form>"#);
        let base = Url::parse("http://e.com/").unwrap();
        let (forms, controls) = crate::http::extract_forms_arena(&dom, &base, None);
        let (&node, &(form, field)) = controls.iter().next().expect("input control");
        let label = inline::control_label(
            &dom,
            node,
            &forms[form].fields[field],
            inline::ControlWidthBasis::Intrinsic,
            10_000_000.0,
            &style::InlineStyle::root(),
            value::Vp { w: 640.0, h: 480.0 },
        );
        assert!(!label.starts_with('['));
        assert!(!label.ends_with(']'));
        assert!(
            label.len() < 128,
            "intrinsic percentage width must use the finite UA/size fallback, got {} bytes",
            label.len()
        );
    }

    #[test]
    fn inline_controls_contribute_cyclic_percentages_at_the_correct_basis() {
        // CSS Sizing 3 #cyclic-percentage-contribution and #min-content-zero.
        let dom = Dom::parse_document(
            r#"<!doctype html><style>
            body { margin:0; font:16px/22px monospace }
            div { width:min-content }
            .max-content { width:max-content }
            input { font:inherit; margin:0; border:0; padding:0; box-sizing:content-box }
            </style>
            <div id=width><input type=search size=20 style="width:calc(50% + 18px);
                padding:0 calc(2px + 10%); margin:0 calc(3px + 10%)"></div>
            <div id=max-width><input size=20 style="max-width:calc(50% + 24px)"></div>
            <div id=min-width><input size=20 style="width:100%; max-width:100%;
                min-width:calc(50% + 16px)"></div>
            <div id=button><input type=button value="A button label" style="width:25%"></div>
            <div id=button-auto><input type=button value="A button label"></div>
            <div id=preferred class=max-content><input size=20 style="width:calc(50% + 18px)"></div>
            <div id=preferred-auto class=max-content><input size=20></div>"#,
        );
        let base = Url::parse("https://example.test/").unwrap();
        let (forms, controls) = crate::http::extract_forms_arena(&dom, &base, None);
        let layout = lay_out_graphical(
            &dom,
            &base,
            Viewport::new(640., 480.),
            &forms,
            &controls,
            &HashMap::new(),
        );
        let width = |id| rect(&dom, &layout.boxes, id).width;
        assert_eq!(width("width"), 18. + 2. * (2. + 3.));
        assert_eq!(width("max-width"), 24.);
        assert_eq!(width("min-width"), 16.);
        assert!(width("button-auto") > 0.);
        assert_eq!(width("button"), width("button-auto"));
        assert!(width("preferred-auto") > 18.);
        assert_eq!(width("preferred"), width("preferred-auto"));
    }

    #[test]
    fn select_base_appearance_list_lays_out_real_options_and_group_labels() {
        let dom = Dom::parse_document(
            r#"<!doctype html>
            <style>select{appearance:base-select; width:200px;line-height:20px}option::checkmark {content:"Mark" / ""}</style>
            <select id=s multiple size=8>
              <option id=a label="Label" selected><span id=hidden>Hidden</span>
              <optgroup label="Group" id=g>
                <option id=b><b id=rich>Rich</b>
              </optgroup>
              <optgroup label="Ignored"><legend id=h>Legend</legend><option id=c>End</option></optgroup>
            </select>"#,
        );
        let base = Url::parse("http://e.com/").unwrap();
        let (forms, controls) = crate::http::extract_forms_arena(&dom, &base, None);
        let layout = lay_out_graphical(
            &dom,
            &base,
            Viewport::new(600., 400.),
            &forms,
            &controls,
            &ImageSizes::new(),
        );
        let rect = |id: &str| layout.boxes[&dom.get_by_id(id).unwrap()];
        assert_eq!(rect("s").width, 200.);
        assert_eq!(rect("s").height, 192.);
        assert_eq!(rect("a").width, 198.);
        assert!(rect("a").height >= 24.);
        assert_eq!(rect("a").top + rect("a").height, rect("g").top);
        assert!(rect("b").top > rect("g").top && rect("b").width == rect("g").width);
        assert!(rect("rich").width > 0. && rect("h").top < rect("c").top);
        assert!(!layout.boxes.contains_key(&dom.get_by_id("hidden").unwrap()));
        let text = layout
            .paint
            .primitives
            .iter()
            .filter_map(|p| match p {
                crate::render::Primitive::GlyphRun { shaped, .. } => Some(shaped.text.as_str()),
                _ => None,
            })
            .collect::<String>();
        for expected in ["Label", "Group", "Rich", "Legend", "End"] {
            assert!(text.contains(expected), "{text:?} missing {expected}");
        }
        assert_eq!(text.matches("Mark").count(), 1, "{text:?}");
        assert!(!text.contains("Hidden") && !text.contains("Ignored"));
    }

    #[test]
    fn custom_select_popup_scroll_is_independent_of_its_button() {
        use crate::core::{CssPoint, CssSize};
        let mut dom = Dom::parse_document(
            r#"<!doctype html><style>
            select,::picker(select){appearance:base-select}
            select{position:absolute;left:8px;top:920px;width:150px;height:40px;overflow:auto}
            ::picker(select){border:0;max-height:80px;overscroll-behavior-y:contain}
            option{height:40px}
            </style>
            <select id=s><option id=first>A<option>B<option>C<option>D<option id=last>E</select>"#,
        );
        let s = dom.get_by_id("s").unwrap();
        let first = dom.get_by_id("first").unwrap();
        let last = dom.get_by_id("last").unwrap();
        dom.set_picker_open(s, true);
        dom.set_select_anchor_shift(s, CssPoint::new(0., -900.));
        let base = Url::parse("https://example.test/").unwrap();
        let (forms, controls) = crate::http::extract_forms_arena(&dom, &base, None);
        let vp = Viewport::new(480., 300.);
        let layout =
            measure_retained_layout(&dom, &base, vp, &forms, &controls, &ImageSizes::new());
        let fragments = layout.fragments.expect("complete layout");
        let offset = fragments
            .select_popup_scroll(&dom, s, CssPoint::default(), Some(last))
            .unwrap();
        assert_eq!((offset.x, offset.y), (0., 120.));
        assert_eq!(
            fragments.select_popup_scroll(&dom, s, offset, Some(first)),
            Some(CssPoint::default())
        );
        assert_eq!(
            fragments.select_popup_scroll(&dom, s, CssPoint::new(100., 1000.), None),
            Some(offset)
        );
        assert!(dom.set_select_popup_offset(s, offset, true));
        assert_eq!(dom.scroll_metric(s, 0), Some(0.));
        assert_eq!(fragments.scroll_placement(&dom, s).0, CssPoint::default());
        assert_eq!(
            fragments.scroll_placement(&dom, last),
            (CssPoint::new(0., -120.), true)
        );
        let paint = lay_out_graphical(&dom, &base, vp, &forms, &controls, &ImageSizes::new()).paint;
        let port = paint
            .scroll_containers
            .iter()
            .find(|port| port.node == crate::render::picker_scroll_key(s))
            .unwrap();
        assert!(port.fixed && port.vertical);
        assert_eq!(port.contain_overscroll, [false, true]);
        assert!(port.ancestors.is_empty());
        assert!(
            paint
                .scroll_containers
                .iter()
                .any(|p| p.node == s && p.offset == CssPoint::default())
        );
        assert_eq!(port.viewport.y, 60.);
        assert_eq!(port.offset, offset);
        let hits = crate::render::page_element_hits_at(
            &paint,
            CssSize::new(480., 300.),
            CssPoint::new(0., 900.),
            CssPoint::new(62., 120.),
        );
        assert!(hits.iter().any(|target| target.node == last), "{hits:?}");
        dom.set_picker_open(s, false);
        assert_eq!(dom.select_popup_offset(s), None);
        dom.set_picker_open(s, true);
        assert_eq!(dom.select_popup_offset(s), Some(CssPoint::default()));
    }

    #[test]
    fn custom_select_top_layer_survives_clipping_and_changes_sides() {
        for y in [10., 250.] {
            let mut dom = Dom::parse_document(&format!(
                r#"<!doctype html>
                <style>select,::picker(select) {{ appearance:base-select }}
                select {{ width:160px;height:36px }} ::picker(select) {{ border:1px solid red }}
                option {{height:32px}}</style>
                <div style="position:absolute;left:40px;top:{y}px;width:180px;height:36px;overflow:hidden">
                <select id=s><option id=a>First<option id=b>Second</select></div>"#
            ));
            let base = Url::parse("http://e.com/").unwrap();
            let (forms, controls) = crate::http::extract_forms_arena(&dom, &base, None);
            let select = dom.get_by_id("s").unwrap();
            let first = dom.get_by_id("a").unwrap();
            let last = dom.get_by_id("b").unwrap();
            assert!(!dom.element_can_focus(last));
            dom.set_picker_open(select, true);
            assert!(!dom.in_top_layer(select));
            assert!(dom.element_can_focus(last));
            let layout = lay_out_graphical(
                &dom,
                &base,
                Viewport::new(480., 300.),
                &forms,
                &controls,
                &ImageSizes::new(),
            );
            let [origin, a, b] = [select, first, last].map(|node| layout.boxes[&node]);
            assert_eq!(a.left, origin.left + 1.);
            assert_eq!(a.width, origin.width - 2.);
            assert_eq!(a.top + a.height, b.top);
            if y < 100. {
                assert_eq!(a.top, origin.top + origin.height + 1.);
            } else {
                assert_eq!(b.top + b.height, origin.top - 1.);
            }
            assert_eq!(inline::select_indicator_side(&dom, select), None);
            let hits = crate::render::page_element_hits_at(
                &layout.paint,
                crate::core::CssSize::new(480., 300.),
                Default::default(),
                crate::core::CssPoint::new(
                    (b.left + b.width / 2.) as f32,
                    (b.top + b.height / 2.) as f32,
                ),
            );
            assert!(
                hits.iter().any(|hit| hit.node == last),
                "missing top-layer option {last}: {hits:?}"
            );
            let second_label = |p: &crate::render::Primitive| {
                matches!(p,crate::render::Primitive::GlyphRun {shaped,..}
                if shaped.text.contains("Second"))
            };
            assert!(
                layout
                    .paint
                    .top_layer
                    .iter()
                    .flat_map(|layer| &layer.primitives)
                    .any(second_label)
            );
            assert!(!layout.paint.primitives.iter().any(second_label));
            dom.set_picker_open(select, false);
            let closed = lay_out_graphical(
                &dom,
                &base,
                Viewport::new(480., 300.),
                &forms,
                &controls,
                &ImageSizes::new(),
            );
            assert!(!closed.boxes.contains_key(&last));
            assert!(closed.paint.top_layer.is_empty());
        }
    }

    #[test]
    fn select_base_appearance_closed_menu_paints_selected_or_custom_button() {
        let layout = lay_graphical(
            r#"<!doctype html><style>select {appearance:base}
                ::picker(select) {appearance:base}
                select::after {content:"After"}
                select::picker-icon {content:"Icon"}
                </style><select><option>Skip<option selected label=Fallback>Body</select>
                <select><button>Head<selectedcontent></selectedcontent></button>
                    <option selected label="Wrong"><i>Clone</i></option><option>Other</option></select>"#,
            720.,
            &ImageSizes::new(),
        );
        let text = layout
            .paint
            .primitives
            .iter()
            .filter_map(|p| match p {
                crate::render::Primitive::GlyphRun { shaped, .. } => Some(shaped.text.as_str()),
                _ => None,
            })
            .collect::<String>();
        assert!(
            text.contains("Fallback") && text.contains("Clone") && text.contains("Head"),
            "{text:?}"
        );
        assert_eq!(text.matches("Icon").count(), 2, "{text:?}");
        assert_eq!(text.matches("After").count(), 2, "{text:?}");
        for unexpected in ["Skip", "Body", "Wrong", "Other"] {
            assert!(!text.contains(unexpected), "{text:?}");
        }
        assert!(graphical_text(&layout, "After").0 < graphical_text(&layout, "Icon").0);
    }

    #[test]
    fn formless_icon_button_paints_its_sized_svg_child() {
        // WHATWG HTML §4.10.6/Rendering §15.5.3: a <button> is labeled by
        // its contents, whose child boxes form the anonymous button content
        // box. This is the archive.org search-control shape: a formless live
        // type=button containing only a ratio-only SVG image. Treating it as
        // a synthetic form control discarded the <img> and emitted
        // "[ Button ]"; the authored 18px square must paint and retain the
        // live click-marker link instead.
        let svg = "data:image/svg+xml,%3csvg%20viewBox='0%200%20100%20100'%20xmlns='http://www.w3.org/2000/svg'%3e%3cpath%20d='M0%200h100v100H0z'/%3e%3c/svg%3e";
        let html = format!(
            r#"<body style="margin:0"><a href="x-trust-js:42:"><button type="button" aria-label="Search" style="display:flex"><img src="{svg}" alt="" style="width:18px;height:18px"></button></a></body>"#
        );
        let mut images = ImageSizes::new();
        images.insert(svg.to_string(), (150, 150));
        let out = lay_graphical(&html, 320.0, &images);
        assert!(
            !out.paint.primitives.iter().any(|primitive| matches!(
                primitive,
                crate::render::Primitive::GlyphRun { shaped, .. }
                    if shaped.text.contains("[ Button ]")
            )),
            "the button's children, not a synthetic label, are its content"
        );
        let (rect, link) = out
            .paint
            .primitives
            .iter()
            .find_map(|primitive| match primitive {
                crate::render::Primitive::Image { rect, link, .. } => Some((*rect, link)),
                _ => None,
            })
            .expect("the button's SVG image paints");
        assert_eq!(
            (rect.width, rect.height),
            (18.0, 18.0),
            "desktop geometry keeps the authored CSS size, not the SVG default object size"
        );
        assert!(
            matches!(link, Some(crate::doc::Link::JsClick { node: 42, .. })),
            "the painted icon inherits the living button's activation link"
        );
    }

    #[test]
    fn video_direct_source_renders_quality_label() {
        let out = lay(
            r#"<body style="margin:0"><video><source src="clip.mp4" res="720" label="HD"></video></body>"#,
            60,
        );
        let (_, it) = find(&out, "▶ Video · 720p HD");
        assert!(
            matches!(&it.link, Some(crate::doc::Link::Media(u)) if u.as_str().ends_with("clip.mp4"))
        );
    }

    #[test]
    fn audio_with_src_renders_audio_label() {
        let out = lay(
            r#"<body style="margin:0"><audio src="a.mp3"></audio></body>"#,
            60,
        );
        let (_, it) = find(&out, "♪ Audio");
        assert!(
            matches!(&it.link, Some(crate::doc::Link::Media(u)) if u.as_str().ends_with("a.mp3"))
        );
    }

    #[test]
    fn sourceless_video_targets_enclosing_card_link() {
        let out = lay(
            r#"<body style="margin:0"><a href="/watch/1"><video></video></a></body>"#,
            60,
        );
        let (_, it) = find(&out, "▶ Watch in mpv");
        assert!(
            matches!(&it.link, Some(crate::doc::Link::Media(u)) if u.path() == "/watch/1"),
            "the card's anchor names the playable page"
        );
    }

    #[test]
    fn sourceless_video_targets_a_live_anchors_preserved_href() {
        let out = lay(
            r#"<body style="margin:0"><a href="x-trust-js:42:/channel"><video></video></a></body>"#,
            60,
        );
        let (_, it) = find(&out, "▶ Watch in mpv");
        assert!(
            matches!(&it.link, Some(crate::doc::Link::Media(u)) if u.path() == "/channel"),
            "a live-page preview keeps the anchor URL for mpv instead of running its player"
        );
    }

    #[test]
    fn sourceless_video_uses_associated_schema_video_object() {
        let images = img_sizes(&[("http://e.com/frame.jpg", 16, 9)]);
        let out = lay_images(
            r#"<body style="margin:0"><article>
                 <div><video poster="frame.jpg"></video><button>Play</button></div>
                 <div itemprop="video" itemscope itemtype="https://schema.org/VideoObject">
                   <meta itemprop="name" content="A clip">
                   <meta itemprop="contentUrl" content="https://cdn.e.com/clip.mp4?quality=1080">
                   <meta itemprop="thumbnailUrl" content="frame.jpg">
                 </div>
               </article></body>"#,
            60,
            &images,
        );
        let (_, poster) = first_image(&out);
        assert!(
            matches!(&poster.link, Some(crate::doc::Link::Media(u)) if u.as_str() == "https://cdn.e.com/clip.mp4?quality=1080"),
            "Schema.org contentUrl is the actual media bytes"
        );
    }

    #[test]
    fn duplicated_custom_player_poster_keeps_the_media_link() {
        let images = img_sizes(&[("http://e.com/frame.jpg", 16, 9)]);
        let out = lay_images(
            r#"<body style="margin:0"><article>
                 <div style="position:relative;overflow:hidden;width:128px;height:72px">
                   <video poster="frame.jpg"></video>
                   <img src="frame.jpg" alt="" style="position:absolute;inset:0;width:100%;height:100%">
                 </div>
                 <div itemprop="video" itemscope itemtype="https://schema.org/VideoObject">
                   <meta itemprop="contentUrl" content="https://cdn.e.com/clip.mp4">
                 </div>
               </article></body>"#,
            60,
            &images,
        );
        let posters: Vec<_> = out
            .rows
            .iter()
            .flat_map(|r| &r.items)
            .filter(|i| i.image.as_deref() == Some("http://e.com/frame.jpg"))
            .collect();
        assert!(!posters.is_empty(), "the custom poster paints");
        assert!(
            posters.iter().all(|i| {
                matches!(&i.link, Some(crate::doc::Link::Media(u)) if u.as_str() == "https://cdn.e.com/clip.mp4")
            }),
            "{posters:#?}"
        );
    }

    #[test]
    fn repeated_schema_video_cards_keep_their_own_targets() {
        let out = lay(
            r#"<body style="margin:0">
                 <article><video></video><div itemprop="video" itemscope itemtype="http://schema.org/VideoObject"><link itemprop="contentUrl" href="/one.mp4"></div></article>
                 <article><video></video><div itemprop="video" itemscope itemtype="https://schema.org/VideoObject"><link itemprop="contentUrl" href="/two.mp4"></div></article>
               </body>"#,
            60,
        );
        let targets: Vec<_> = out
            .rows
            .iter()
            .flat_map(|r| &r.items)
            .filter_map(|i| match &i.link {
                Some(crate::doc::Link::Media(u)) => Some(u.path().to_string()),
                _ => None,
            })
            .collect();
        assert_eq!(targets, ["/one.mp4", "/two.mp4"]);
    }

    #[test]
    fn schema_media_microdata_honors_itemref_and_nested_item_scope() {
        let out = lay(
            r#"<body style="margin:0">
                 <video></video>
                 <div itemscope itemtype="https://schema.org/VideoObject" itemref="media-details">
                   <div itemprop="encoding" itemscope itemtype="https://schema.org/MediaObject">
                     <meta itemprop="contentUrl" content="/nested-decoy.mp4">
                   </div>
                 </div>
                 <div id="media-details"><meta itemprop="name contentUrl" content="/referred.mp4"></div>
               </body>"#,
            60,
        );
        let (_, it) = find(&out, "▶ Video");
        assert!(
            matches!(&it.link, Some(crate::doc::Link::Media(u)) if u.path() == "/referred.mp4"),
            "HTML's itemref target participates, while a nested item stops the property walk"
        );
    }

    #[test]
    fn every_sourceless_video_is_an_external_player_activation() {
        let out = lay(r#"<body style="margin:0"><video></video></body>"#, 60);
        let (_, it) = find(&out, "▶ Watch in mpv");
        assert!(matches!(
            &it.link,
            Some(crate::doc::Link::Media(url)) if url.as_str() == "http://e.com/"
        ));
    }

    #[test]
    fn custom_player_video_box_remains_an_mpv_hit_surface() {
        let out = lay(
            r#"<body style="margin:0"><div style="position:relative;width:320px;height:160px">
                 <video style="position:absolute;inset:0;width:100%;height:100%"></video>
                 <a href="x-trust-js:42:" style="position:absolute;inset:0;z-index:1">Play</a>
               </div></body>"#,
            60,
        );
        let (row, hit) = out
            .rows
            .iter()
            .enumerate()
            .flat_map(|(row, r)| r.hits.iter().map(move |hit| (row, hit)))
            .find(|(row, hit)| {
                matches!(
                    out.rows[*row].items[hit.item].link,
                    Some(crate::doc::Link::Media(_))
                )
            })
            .expect("video box media surface");
        assert_eq!((hit.col, hit.width, hit.height), (0, 40, 10));
        assert!(matches!(
            &out.rows[row].items[hit.item].link,
            Some(crate::doc::Link::Media(url)) if url.as_str() == "http://e.com/"
        ));
    }

    #[test]
    fn og_video_page_gets_page_level_fallback() {
        let out = lay(
            r#"<html><head><meta property="og:video" content="https://cdn.e.com/v.m3u8"></head><body style="margin:0"><p style="margin:0">a watch page</p></body></html>"#,
            60,
        );
        let (_, it) = find(&out, "▶ Watch in mpv");
        assert!(
            matches!(&it.link, Some(crate::doc::Link::Media(u)) if u.as_str() == "http://e.com/"),
            "the page itself is the yt-dlp target"
        );
    }

    #[test]
    fn video_poster_thumbnail_is_the_link() {
        let images = img_sizes(&[("http://e.com/p.jpg", 8, 4)]);
        let out = lay_images(
            r#"<body style="margin:0"><video src="clip.mp4" poster="p.jpg"></video></body>"#,
            60,
            &images,
        );
        let (_, img) = first_image(&out);
        assert_eq!(img.image.as_deref(), Some("http://e.com/p.jpg"));
        assert!(
            matches!(&img.link, Some(crate::doc::Link::Media(u)) if u.as_str().ends_with("clip.mp4"))
        );
        let (control_row, control) = find(&out, "▶");
        assert_eq!(control.kind, ItemKind::MediaControl);
        assert_eq!(
            control_row,
            first_image(&out).0,
            "the button overlays the poster; no extra layout row"
        );
    }

    #[test]
    fn suppressed_out_of_flow_video_renders_nothing() {
        let out = lay(
            r#"<body style="margin:0"><p style="margin:0">cap</p><video src="t.mp4" style="opacity:0;position:absolute"></video></body>"#,
            60,
        );
        assert_eq!(
            out.rows.iter().filter(|r| !r.items.is_empty()).count(),
            1,
            "the lingering opacity:0 abspos microtrailer adds no row"
        );
    }

    #[test]
    fn media_wrapper_preserves_authored_siblings_and_paint_order() {
        // CSS Display 3 #box-tree and CSS2 Appendix E: a zero-content-height
        // aspect-ratio wrapper does not authorize deleting author overlays.
        // The poster retains its paint/geometry; native UI is independent.
        let html = r#"<body style="margin:0"><div style="height:0;padding-top:56.25%;position:relative;background-color:#000">
            <video id=media src="clip.mp4" style="position:absolute;width:100%;height:100%;top:0;left:0"></video>
            <div id=poster style="position:absolute;top:0;left:0;width:100%;height:100%;background-color:#000">Poster</div>
            </div></body>"#;
        let out = lay(html, 60);
        find(&out, "Poster");
        let (_, control) = find(&out, "▶ Video");
        assert_eq!(control.kind, ItemKind::MediaControl);
        assert!(matches!(control.link, Some(crate::doc::Link::Media(_))));
        let (dom, boxes) = measure(html, 60, 24);
        let media = rect(&dom, &boxes, "media");
        let poster = rect(&dom, &boxes, "poster");
        assert_eq!(
            (media.left, media.top, media.width, media.height),
            (poster.left, poster.top, poster.width, poster.height)
        );
        assert!(media.width > 0. && media.height > 0.);
    }

    #[test]
    fn media_siblings_preserve_their_in_flow_content() {
        // Replaced out-of-flow media does not alter its siblings' box generation.
        let out = lay(
            r#"<body style="margin:0"><div style="position:relative">
                 <p style="margin:0">cap</p>
                 <video src="t.mp4" style="position:absolute"></video>
               </div></body>"#,
            60,
        );
        find(&out, "cap");
    }

    // ---- the P2 gate: flexbox (the old engine's minefield, §9 as written) ----

    #[test]
    fn flex_row_places_items_side_by_side() {
        let out = lay(
            r#"<body style="margin:0"><div style="display:flex">
                <div style="width:80px">aa<br>bb<br>cc</div>
                <div style="width:80px">dd</div>
               </div><p style="margin:0">after</p></body>"#,
            80,
        );
        let (ra, a) = find(&out, "aa");
        assert_eq!((ra, a.col), (0, 0));
        let (rd, d) = find(&out, "dd");
        assert_eq!((rd, d.col), (0, 10), "second item beside the first");
        let (raf, _) = find(&out, "after");
        assert_eq!(raf, 3, "container height = tallest item (3 lines)");
    }

    /// CSS 2 §9.2.1.1: an inline box holding a block is broken around it.
    /// Its first part stays on the line before (with the start border), the
    /// block is a sibling of the anonymous blocks around the parts, and the
    /// last part (with the end border) starts the line after.
    #[test]
    fn inline_boxes_split_around_their_block_children() {
        let html = r#"<body style="margin:0;font:16px/20px monospace">
            <div id=p style="width:300px">Hello <span id=s style="border:0 solid;border-width:0 4px;padding:0 6px;color:rgb(1,2,3)">world<div id=d style="height:30px">block</div><div id=e style="height:10px"></div> <i>more</i></span> end</div>
            <div id=rel>x<span style="position:relative;top:7px"><div id=moved style="height:5px"></div></span></div>
            <div><a href="/to" id=a><div id=linked>link block</div></a></div></body>"#;
        let dom = Dom::parse_document(html);
        let base = Url::parse("http://e.com/").unwrap();
        let (boxes, _, _) = measure_boxes_css(
            &dom,
            &base,
            Viewport::new(800.0, 600.0),
            &[],
            &ControlMap::new(),
            &HashMap::new(),
        );
        let r = |id: &str| boxes[&dom.get_by_id(id).unwrap()];
        // "world" shares the first line with "Hello": the block starts below
        // that single 20px line, full width, and both blocks stack.
        assert_eq!((r("d").top, r("d").width), (20.0, 300.0));
        assert_eq!(r("e").top, 50.0);
        // The paragraph: one line, the blocks, then "more end" on one line.
        assert_eq!(r("p").height, 80.0);
        // The split inline's fragments span from its first part to its last.
        // (Inline box fragments cover their font's content area.)
        let span = r("s");
        assert!(span.top < 1.0 && span.top + span.height > 78.0, "{span:?}");
        // A relative offset on the inline moves its blocks too.
        assert_eq!(r("moved").top - r("rel").top, 20.0 + 7.0);
        // The graphical paint keeps the start edge on the first part and the
        // end edge on the last: "world" follows "Hello " and the 4px border
        // and 6px padding; "more" begins at the line start.
        let layout = lay_graphical(html, 800.0, &HashMap::new());
        let (world_x, world_y, _) = graphical_text(&layout, "world");
        let (hello_x, hello_y, _) = graphical_text(&layout, "Hello");
        assert_eq!(world_y, hello_y);
        assert!(
            (world_x - (hello_x + 6.0 * 9.6 + 10.0)).abs() < 1.0,
            "{hello_x} {world_x}"
        );
        let (more_x, more_y, _) = graphical_text(&layout, "more");
        assert!(more_x < 1.0 && more_y > world_y + 40.0, "{more_x} {more_y}");
        // The block inherits the inline context: it is part of the link.
        let out = lay(html, 80);
        let (_, linked) = find(&out, "link block");
        assert!(linked.link.is_some(), "{linked:?}");
    }

    /// CSS 2 §9.2.1.1: the parts of a split inline box keep only their
    /// outer edges — the first is open at its end, the last at its start.
    #[test]
    fn split_inline_parts_are_open_on_their_inner_sides() {
        let html = r#"<body style="margin:0;font:16px/20px monospace">
            <div style="width:300px">a <span id=s style="border:2px solid;padding:0 4px">b<div>x</div>c</span></div>
            <div style="width:300px"><span id=t><div>y</div>z</span></div></body>"#;
        let dom = Dom::parse_document(html);
        let base = Url::parse("http://e.com/").unwrap();
        fn collect(frag: &flow::Frag, out: &mut Vec<std::sync::Arc<flow::LineFrag>>) {
            if let flow::FragKind::Line(line) = &frag.kind {
                out.push(line.clone());
            }
            for child in &frag.children {
                collect(child, out);
            }
        }
        let lines = session::with_layout(
            &dom,
            &base,
            Viewport::new(400.0, 600.0),
            &[],
            &Default::default(),
            &Default::default(),
            |layout| {
                let mut out = Vec::new();
                collect(&layout.expect("layout").root, &mut out);
                out
            },
        );
        let edges = |node: NodeId| {
            lines
                .iter()
                .flat_map(|line| {
                    inline::line_box_fragments(line.pieces.iter(), &line.empty_boxes, |entry| {
                        entry.key == (node, None)
                    })
                })
                .map(|fragment| (fragment.left_edge, fragment.right_edge))
                .collect::<Vec<_>>()
        };
        let s = dom.get_by_id("s").unwrap();
        assert_eq!(edges(s), [(true, false), (false, true)]);
        // `t` starts with its block: its last part alone has the end edge.
        let t = dom.get_by_id("t").unwrap();
        assert_eq!(edges(t), [(false, true)]);
    }

    #[test]
    fn inline_blocks_sit_side_by_side_on_one_line() {
        // CSS-Display-3 §2.5: an atomic inline box flows on its parent's line at
        // its used width (not block-stacked, not transparent). 80px = 10 cells.
        let out = lay(
            r#"<body style="margin:0"><span style="display:inline-block;width:80px">AAA</span><span style="display:inline-block;width:80px">BBB</span><span style="display:inline-block;width:80px">CCC</span></body>"#,
            80,
        );
        let (ra, a) = find(&out, "AAA");
        let (rb, b) = find(&out, "BBB");
        let (rc, c) = find(&out, "CCC");
        assert_eq!((ra, a.col), (0, 0));
        assert_eq!((rb, b.col), (0, 10), "second box beside the first");
        assert_eq!((rc, c.col), (0, 20), "third box beside the second");
    }

    #[test]
    fn a_multi_row_inline_block_lays_beside_its_sibling() {
        // The media-button shape: an inline-block whose content is icon-over-
        // count (2 rows). Its box occupies both rows on the line, and the next
        // box sits to its RIGHT (not below). 48px = 6 cells.
        let out = lay(
            r#"<body style="margin:0"><a style="display:inline-block;width:48px"><div>ICON</div><div>ONE</div></a><a style="display:inline-block;width:48px"><div>PICT</div><div>TWO</div></a></body>"#,
            80,
        );
        let (ri, icon) = find(&out, "ICON");
        let (ro, one) = find(&out, "ONE");
        let (rp, pict) = find(&out, "PICT");
        assert_eq!((ri, icon.col), (0, 0), "first box's icon at the top-left");
        assert_eq!((ro, one.col), (1, 0), "its count on the second row");
        assert_eq!(
            (rp, pict.col),
            (0, 6),
            "the second box sits to the right, not stacked below"
        );
    }

    #[test]
    fn atomic_inline_boxes_honor_height_constraints() {
        for display in ["inline-block", "inline-flex", "inline-grid"] {
            for (constraint, expected) in [
                ("min-height:44px", 44.),
                ("height:10px;min-height:44px;max-height:30px", 44.),
                ("height:100px;max-height:44px", 44.),
            ] {
                let html = format!(
                    "<style>body{{margin:0}}#b{{display:{display};box-sizing:border-box;width:120px;padding:4px;border:1px solid;{constraint}}}</style><div><button id=b>Log in</button></div>"
                );
                let (dom, boxes) = measure(&html, 100, 40);
                let b = rect(&dom, &boxes, "b");
                assert!(
                    (b.height - expected).abs() < 0.01,
                    "{display}, {constraint}: {b:?}"
                );
            }
        }
    }

    #[test]
    fn inline_flex_items_flow_horizontally() {
        // `inline-flex` is an atomic inline box too (flex internally, inline on
        // the line). 40px = 5 cells.
        let out = lay(
            r#"<body style="margin:0"><nav><a style="display:inline-flex;width:40px">Home</a><a style="display:inline-flex;width:40px">News</a></nav></body>"#,
            80,
        );
        let (rh, h) = find(&out, "Home");
        let (rn, n) = find(&out, "News");
        assert_eq!((rh, h.col), (0, 0));
        assert_eq!((rn, n.col), (0, 5), "inline-flex boxes flow on one line");
    }

    #[test]
    fn auto_width_inline_block_shrinks_to_fit() {
        // No explicit width → shrink-to-fit (§10.3.9): the box is as wide as its
        // content, so the next box abuts it. "Hi" = 2 cells.
        let out = lay(
            r#"<body style="margin:0"><span style="display:inline-block">Hi</span><span style="display:inline-block">There</span></body>"#,
            80,
        );
        let (rh, h) = find(&out, "Hi");
        let (rt, t) = find(&out, "There");
        assert_eq!((rh, h.col), (0, 0));
        assert_eq!(
            (rt, t.col),
            (0, 2),
            "shrink-to-fit: next box abuts at col 2"
        );
    }

    #[test]
    fn an_inline_block_that_overflows_wraps_to_the_next_line() {
        // Two 80px (10-cell) boxes don't both fit in a 12-cell line, so the
        // second wraps (it is unbreakable — placed whole on the next line).
        let out = lay(
            r#"<body style="margin:0"><span style="display:inline-block;width:80px">AAA</span><span style="display:inline-block;width:80px">BBB</span></body>"#,
            12,
        );
        let (ra, a) = find(&out, "AAA");
        let (rb, b) = find(&out, "BBB");
        assert_eq!((ra, a.col), (0, 0));
        assert!(rb > ra, "the second box wraps to the next line");
        assert_eq!(b.col, 0, "and starts at the line's left edge");
    }

    #[test]
    fn atomic_inline_wrapping_uses_the_surrounding_white_space() {
        // CSS Text 3 #white-space-property / #line-breaking-scope: the
        // surrounding line controls wrapping between atomic inline boxes;
        // each box's own white-space controls its independent contents.
        for display in ["inline-block", "inline-flex", "inline-grid", "inline-table"] {
            for (white_space, wraps) in [
                ("normal", true),
                ("nowrap", false),
                ("pre", false),
                ("pre-wrap", true),
                ("pre-line", true),
                ("break-spaces", true),
                ("normal;text-wrap-mode:nowrap", false),
                ("nowrap;text-wrap-mode:wrap", true),
            ] {
                let inner = if wraps { "nowrap" } else { "normal" };
                let html = format!(
                    "<style>body{{margin:0}}#line{{width:80px;line-height:0;white-space:{white_space}}}
                     .box{{display:{display};width:80px;height:32px;white-space:{inner};font:16px/16px sans-serif}}
                     </style><div id=line><span><span id=a class=box>A</span><span id=b class=box>B</span></span></div><div id=after>After</div>"
                );
                let (dom, boxes) = measure(&html, 80, 40);
                let a = rect(&dom, &boxes, "a");
                let b = rect(&dom, &boxes, "b");
                let after = rect(&dom, &boxes, "after");
                assert_eq!(
                    b.top > a.top,
                    wraps,
                    "{display}, {white_space}: {a:?}, {b:?}"
                );
                assert_eq!(b.left, if wraps { a.left } else { a.left + a.width });
                assert_eq!(after.top, if wraps { 64.0 } else { 32.0 });
            }
        }
    }

    #[test]
    fn atomic_inline_nowrap_keeps_forced_breaks_and_inner_text_wrapping() {
        for (white_space, separator) in [("nowrap", "<br>"), ("pre", "<br>"), ("pre", "\n")] {
            let html = format!(
                "<style>body{{margin:0}}#line{{width:80px;line-height:0;white-space:{white_space}}}
                 .box{{display:inline-block;width:80px;white-space:normal;font:16px/16px monospace}}
                 </style><div id=line><span id=a class=box><span id=text>hello world</span></span><span id=b class=box>B</span>{separator}<span id=c class=box>C</span></div>"
            );
            let (dom, boxes) = measure(&html, 80, 40);
            let a = rect(&dom, &boxes, "a");
            let b = rect(&dom, &boxes, "b");
            let c = rect(&dom, &boxes, "c");
            assert_eq!(a.height, 32.0, "the slide's own normal text still wraps");
            assert_eq!(b.left, 80.0, "the next slide stays on the surrounding line");
            assert_eq!(c.left, 0.0, "a forced break starts a new line");
            assert!(c.top >= a.top + a.height && c.top > b.top);
        }
    }

    #[test]
    fn atomic_inline_nowrap_also_applies_to_replaced_images() {
        for (white_space, wraps) in [("nowrap", false), ("pre", false), ("normal", true)] {
            let inner = if wraps { "nowrap" } else { "normal" };
            let html = format!(
                "<style>body{{margin:0}}#line{{width:80px;line-height:0;white-space:{white_space}}}
                 img{{width:80px;height:32px;vertical-align:top;white-space:{inner}}}
                 </style><div id=line><img id=a src=a.png><img id=b src=b.png></div><div id=after>After</div>"
            );
            let (dom, boxes) = measure(&html, 80, 40);
            let a = rect(&dom, &boxes, "a");
            let b = rect(&dom, &boxes, "b");
            assert_eq!(b.top > a.top, wraps, "{white_space}: {a:?}, {b:?}");
            assert_eq!(b.left, if wraps { 0.0 } else { 80.0 });
            assert_eq!(
                rect(&dom, &boxes, "after").top,
                if wraps { 64.0 } else { 32.0 }
            );
        }
    }

    #[test]
    fn atomic_inline_nowrap_carousel_reserves_one_slide_height_in_both_frontends() {
        for (active, label, translation) in [
            ("first", "First", "0px"),
            ("second", "Second", "-320px"),
            ("third", "Third", "-200%"),
        ] {
            let html = format!(
                r#"<style>
                body {{ margin:0 }}
                #mask {{ width:320px; white-space:nowrap; line-height:0; overflow:hidden }}
                .slide {{ display:inline-block; width:100%; height:96px; white-space:normal; font:16px/16px sans-serif; visibility:hidden }}
                #{active} {{ visibility:visible; transform:translateX({translation}) }}
                </style><div id=mask><div class=slide id=first>First</div><div class=slide id=second>Second</div><div class=slide id=third>Third</div></div><div id=after>After</div>"#
            );
            let out = lay(&html, 80);
            let (row, _) = find(&out, "After");
            assert_eq!(row, 6, "terminal content follows one 96px slide");
            let (row, item) = find(&out, label);
            assert_eq!(
                (row, item.col),
                (0, 0),
                "the active slide occupies the mask"
            );
            let graphical = lay_graphical(&html, 640.0, &HashMap::new());
            let (_, y, _) = graphical_text(&graphical, "After");
            assert!(
                (96.0..128.0).contains(&y),
                "desktop content follows one slide: {y}"
            );
            let (x, y, _) = graphical_text(&graphical, label);
            assert!(
                x.abs() < 0.01 && (0.0..32.0).contains(&y),
                "active slide: {x}, {y}"
            );
            let dom = Dom::parse_document(&html);
            assert_eq!(rect(&dom, &graphical.boxes, "mask").height, 96.0);
            assert_eq!(rect(&dom, &graphical.boxes, "after").top, 96.0);
            assert_eq!(rect(&dom, &graphical.boxes, active).left, 0.0);
        }
    }

    #[test]
    fn atomic_inline_visual_offsets_preserve_line_placement() {
        // Transforms and relative positioning shift the box and descendants
        // (including CSSOM View bounds), while its siblings keep flowing from
        // the unshifted margin box. Percentage translations use the box size.
        for display in ["inline-block", "inline-flex", "inline-grid"] {
            let html = format!(
                "<style>body{{margin:0}}#line{{line-height:0}}
                 .box{{display:{display};width:80px;height:32px;font:16px/16px sans-serif}}
                 #a{{position:relative;left:8px;top:16px;transform:translate(50%,25%)}}
                 </style><div id=line><span id=a class=box><span id=child>AAA</span></span><span id=b class=box><span id=reference>BBB</span></span></div><div id=after>After</div>"
            );
            let (dom, boxes) = measure(&html, 80, 40);
            let a = rect(&dom, &boxes, "a");
            let child = rect(&dom, &boxes, "child");
            let b = rect(&dom, &boxes, "b");
            assert_eq!((a.left, a.top), (48.0, 24.0), "{display}: {a:?}");
            // The inline child's border area is its content area, which a
            // 16px line can be shorter than; it moves with its box.
            let reference = rect(&dom, &boxes, "reference");
            assert_eq!(child.left, 48.0);
            assert_eq!(child.top - reference.top, 24.0);
            assert_eq!((b.left, b.top), (80.0, 0.0));
            assert_eq!(rect(&dom, &boxes, "after").top, 32.0);
        }
    }

    #[test]
    fn atomic_inline_boxes_use_their_own_vertical_alignment() {
        for display in ["inline-block", "inline-flex", "inline-grid", "inline-table"] {
            for (alignment, short_top) in [("top", 0.0), ("bottom", 32.0)] {
                let html = format!(
                    "<style>body{{margin:0}}#line{{width:80px;white-space:nowrap;font:16px/24px sans-serif}}
                     .box{{display:{display};width:80px;height:64px;white-space:normal;vertical-align:{alignment}}}
                     #short{{height:32px}}
                     </style><div id=line><span id=tall class=box>Tall</span><span id=short class=box>Short</span></div><div id=after>After</div>"
                );
                let (dom, boxes) = measure(&html, 80, 40);
                assert_eq!(
                    rect(&dom, &boxes, "tall").top,
                    0.0,
                    "{display}, {alignment}"
                );
                assert_eq!(
                    rect(&dom, &boxes, "short").top,
                    short_top,
                    "{display}, {alignment}"
                );
                assert_eq!(rect(&dom, &boxes, "short").left, 80.0);
                assert_eq!(rect(&dom, &boxes, "after").top, 64.0);
            }
        }
    }

    #[test]
    fn a_button_wrapped_in_a_click_marker_anchor_stays_clickable() {
        // The live serializer wraps clickables (a `<button>` with a JS click
        // listener) in `<a href="x-trust-js:<id>:<href>">` so the terminal can
        // follow them (Link::JsClick). `<button>` defaults to `display:
        // inline-block` (CSS-Display-3 §2.5), which layout2 lays as an ATOMIC
        // inline box (`Inline::AtomBox`) — its own independent formatting
        // context, pre-laid and spliced onto the line as one opaque unit. The
        // pre-lay pass used to run with the ANCHOR'S ancestor context
        // discarded (the enclosing `<a>`'s derived link/emphasis never
        // reached the atom box's own content), so a wrapped button's label
        // rendered as plain, unlinked text — the reported regression: cookie-
        // banner "Accept"/"Customize"/"Reject" buttons stopped being
        // clickable.
        let out = lay(
            r#"<body style="margin:0"><a href="x-trust-js:501:#"><button type="button">Accept</button></a></body>"#,
            40,
        );
        let (_, it) = find(&out, "Accept");
        assert!(
            matches!(&it.link, Some(crate::doc::Link::JsClick { node: 501, .. })),
            "the button's label keeps the wrapping anchor's click-marker link: {:?}",
            it.link
        );
    }

    #[test]
    fn a_direct_live_button_stays_the_flex_item_and_click_target() {
        // CSS Flexbox §4: every in-flow CHILD is the flex item.  The live
        // serializer must not invent an anchor parent around a native button:
        // doing so makes the anchor stretch to the 40px line while the nested
        // button keeps its intrinsic height.  The marker supplies activation
        // without introducing another CSS box.
        let html = r#"<body style="margin:0"><div style="display:flex;width:320px;height:40px">
            <div style="flex:1">query</div>
            <button id="search" data-trust-click="x-trust-js:42:" data-trust-node="42" style="box-sizing:border-box;width:64px;padding:0;border:0"><span aria-hidden="true" data-trust-ua-icon="" style="display:inline-block;width:24px;height:24px;font-size:30px;font-family:sans-serif;line-height:24px;text-align:center">⌕</span></button>
        </div></body>"#;
        let dom = Dom::parse_document(html);
        let button = dom.get_by_id("search").expect("search button");
        let base = Url::parse("http://e.com/").unwrap();
        let (forms, controls) = crate::http::extract_forms_arena(&dom, &base, None);
        let graphics = lay_out_graphical(
            &dom,
            &base,
            Viewport::new(320.0, 600.0),
            &forms,
            &controls,
            &HashMap::new(),
        );
        let rect = graphics.boxes.get(&button).expect("button box");
        assert_eq!(rect.height, 40.0, "auto cross-size stretches to the line");
        let (origin, shaped) = graphics
            .paint
            .primitives
            .iter()
            .find_map(|primitive| match primitive {
                crate::render::Primitive::GlyphRun {
                    origin,
                    shaped,
                    link,
                    ..
                } if shaped.text.contains('⌕')
                    && matches!(link, Some(crate::doc::Link::JsClick { node: 42, .. })) =>
                {
                    Some((*origin, shaped))
                }
                _ => None,
            })
            .expect("the pictogram paints with the live activation target");
        assert!(
            ((origin.x + shaped.advance / 2.0) as f64 - (rect.left + rect.width / 2.0)).abs() < 0.1,
            "HTML button content is centered horizontally"
        );
        assert!(
            ((origin.y + shaped.line_height / 2.0) as f64 - (rect.top + rect.height / 2.0)).abs()
                < 0.1,
            "HTML button content is centered vertically after flex stretch"
        );

        let terminal = lay(html, 40);
        let (_, item) = find(&terminal, "⌕");
        assert!(matches!(
            item.link,
            Some(crate::doc::Link::JsClick { node: 42, .. })
        ));
    }

    #[test]
    fn overflowing_button_content_stays_at_the_start_edges() {
        // WHATWG HTML Rendering §15.5.3 centers the anonymous button content
        // box on an axis only when it does not overflow on that axis.
        let html = r#"<body style="margin:0"><button id="button" style="box-sizing:border-box;width:40px;height:40px;padding:0;border:0"><span id="content" style="display:inline-block;width:80px;height:60px">wide</span></button></body>"#;
        let dom = Dom::parse_document(html);
        let button = dom.get_by_id("button").expect("button");
        let content = dom.get_by_id("content").expect("content");
        let base = Url::parse("http://e.com/").unwrap();
        let (forms, controls) = crate::http::extract_forms_arena(&dom, &base, None);
        let graphics = lay_out_graphical(
            &dom,
            &base,
            Viewport::new(320.0, 600.0),
            &forms,
            &controls,
            &HashMap::new(),
        );
        let button = graphics.boxes.get(&button).expect("button box");
        let content = graphics.boxes.get(&content).expect("content box");
        assert_eq!(
            content.left, button.left,
            "horizontal overflow starts inline-start"
        );
        assert_eq!(
            content.top, button.top,
            "vertical overflow starts block-start"
        );
    }

    #[test]
    fn block_button_uses_the_same_anonymous_content_alignment() {
        // A non-inline, non-flex/grid button behaves as `flow-root`, but HTML's
        // anonymous button content box still centers its child boxes.
        let html = r#"<body style="margin:0"><button id="button" style="display:block;box-sizing:border-box;width:100px;height:40px;padding:0;border:0"><span id="content" style="display:inline-block;width:20px;height:10px"></span></button></body>"#;
        let dom = Dom::parse_document(html);
        let button = dom.get_by_id("button").expect("button");
        let content = dom.get_by_id("content").expect("content");
        let base = Url::parse("http://e.com/").unwrap();
        let (forms, controls) = crate::http::extract_forms_arena(&dom, &base, None);
        let graphics = lay_out_graphical(
            &dom,
            &base,
            Viewport::new(320.0, 600.0),
            &forms,
            &controls,
            &HashMap::new(),
        );
        let button = graphics.boxes.get(&button).expect("button box");
        let content = graphics.boxes.get(&content).expect("content box");
        assert_eq!(
            content.left + content.width / 2.0,
            button.left + button.width / 2.0
        );
        assert_eq!(
            content.top + content.height / 2.0,
            button.top + button.height / 2.0
        );
    }

    #[test]
    fn flex_grow_distributes_by_factor() {
        let out = lay(
            r#"<body style="margin:0"><div style="display:flex">
                <div style="flex:1">a</div><div style="flex:3">b</div>
               </div></body>"#,
            80,
        );
        let (_, b) = find(&out, "b");
        assert_eq!(b.col, 20, "1:3 split of 640px → second item at 160px");
    }

    #[test]
    fn terminal_flex_nav_does_not_reflow_at_overflow_visible_item_edges() {
        // CSS Overflow 3 §3.1: `overflow:visible` renders content outside a
        // box instead of clipping it. The fixed-cell adapter must therefore
        // not reinterpret flex-item edges (which need not fall on cell
        // boundaries: 32px gaps at a 10px cell) as new wrapping boundaries.
        // The labels fit their items in the terminal's cell font, as in
        // Steam's store nav.
        let out = lay_with_cells(
            r#"<body style="margin:0"><nav style="display:flex;width:850px;gap:32px;font-size:14px">
                <a>Browse</a><a>Recommendations</a><a>Categories</a>
                <a>Hardware</a><a>Ways to Play</a><a>Special Sections</a>
               </nav></body>"#,
            85,
            10.0,
            18.0,
        );
        let painted = out.rows.iter().map(row_text).collect::<Vec<_>>().join("\n");
        for label in [
            "Browse",
            "Recommendations",
            "Categories",
            "Hardware",
            "Ways to Play",
        ] {
            assert!(
                painted.contains(label),
                "terminal adaptation must preserve {label:?} as one line: {painted:?}"
            );
        }
    }

    #[test]
    fn terminal_reflows_inside_the_inline_formatting_context_band() {
        // CSS Inline 3 §2.1: a block container's content edges form the
        // containing block for its line boxes. The terminal adapter must use
        // that retained band, not the viewport edge. This is the essential
        // geometry of rubymaelstrom.com: a centered 65vw body with padding.
        let text = "One proportional line can contain substantially more terminal cells than its shaped CSS width, but every adapted continuation must remain inside this centered content box instead of escaping across the right margin.";
        let html = format!(
            r#"<body style="box-sizing:border-box;margin:0 17.5vw;width:65vw;padding:20px;font-size:15px">
                 <p style="margin:0">{text}</p>
               </body>"#
        );
        let out = lay_with_cells(&html, 100, 10.0, 20.0);
        let content_right = 81u16; // ceil((17.5vw + 65vw - 20px) / 10px)
        for item in out.rows.iter().flat_map(|row| &row.items) {
            assert!(
                item.col.saturating_add(item.width) <= content_right,
                "adapted text escaped the line-box band: {item:?}"
            );
        }
        let painted_words = out
            .rows
            .iter()
            .flat_map(|row| &row.items)
            .flat_map(|item| item.text.split_whitespace())
            .collect::<Vec<_>>();
        assert_eq!(
            painted_words,
            text.split_whitespace().collect::<Vec<_>>(),
            "terminal reflow must preserve the canonical word sequence"
        );
    }

    #[test]
    fn terminal_reflow_preserves_soft_line_carries_before_the_next_block() {
        // Exact structural reduction of rubymaelstrom.com/200226.html. Long
        // proportional lines reflow into a centered fixed-cell band, including
        // a styled inline in the following paragraph. No continuation may be
        // overwritten by the next block or reordered at a canonical soft-line
        // handoff.
        let first = "I've always found it to be a lot of fun when there are books in video games. Finding books that I could actually read in the Elder Scrolls, books and newspapers on merchants in Everquest, or player-written books left in libraries private and public in Ultima Online, have always been things which brought me joy over the years. There's lots of more convenient ways to read a book than in a tiny window inside of a video game, but reading them in that context gives the world more life than it had before. It makes it feel like there's actually people occupying the environment, or at the very least that somebody cared enough about the setting to write something down about it for me to find.";
        let second_before = "Second Life isn't";
        let second_after = "a video game, but books in Second Life occupy a similar space in my head as books in games do. In Second Life, everything is intentional. If a book is there, somebody put it there for you to read. There have been people taking the time to either write or copy over writing into Second Life ever since it began in 2003, and of course there are plenty doing so to this very day. There are writers groups, libraries, bookstores, museums, exhibitions, etc. Heck, I found a Linden area from the mid-2000's the other day where someone had attempted to keep an in-world log of every single patch note for Second Life since the beginning. Is that a great work of literature? No. Is it neat to find and adds more of that \"flavor\" to the world like I was talking about before? Very much yes.";
        let html = format!(
            r#"<body style="box-sizing:border-box;margin:0 17.5vw;width:65vw;padding:20px;font-family:sans-serif;font-size:15px">
                 <p>{first}</p>
                 <p>{second_before} <i>exactly</i> {second_after}</p>
               </body>"#
        );
        let out = lay_with_cells(&html, 98, 10.0, 20.0);
        let painted_words = out
            .rows
            .iter()
            .flat_map(|row| &row.items)
            .flat_map(|item| item.text.split_whitespace())
            .collect::<Vec<_>>();
        let expected = format!("{first} {second_before} exactly {second_after}");
        assert_eq!(
            painted_words,
            expected.split_whitespace().collect::<Vec<_>>(),
            "terminal reflow must preserve every word across lines and blocks"
        );
    }

    #[test]
    fn terminal_clip_preserves_a_fitting_run_before_later_overflow() {
        // CSS Overflow 3 §5.1 clips at the character/glyph level. A later
        // run can make the line overflow without changing the fact that an
        // earlier run is wholly inside the clip. With the box starting at a
        // half-cell offset, deciding preservation for the whole line used to
        // turn the fitting "Browse" into "Brows" after terminal quantization.
        let out = lay_with_cells(
            r#"<body style="margin:0;font:14px/20px Arial,sans-serif">
                 <div style="margin-left:5px;width:54px;overflow:hidden;white-space:nowrap">
                   <span>Browse</span><span> trailing overflow</span>
                 </div>
               </body>"#,
            20,
            10.0,
            20.0,
        );
        let painted = out.rows.iter().map(row_text).collect::<Vec<_>>().join("\n");
        assert!(
            painted.contains("Browse"),
            "a canonically fitting run must not inherit later line overflow: {painted:?}"
        );
    }

    #[test]
    fn terminal_fixed_nav_preserves_every_label_character() {
        let html = r#"<body style="margin:0;font:14px/20px Arial,sans-serif">
                 <nav style="position:fixed;left:42px;top:40px;display:flex;gap:18px">
                   <a style="width:60px;overflow:hidden;white-space:nowrap">Browse</a>
                   <a style="width:150px;overflow:hidden;white-space:nowrap">Recommendations</a>
                   <a style="width:100px;overflow:hidden;white-space:nowrap">Categories</a>
                   <a style="width:80px;overflow:hidden;white-space:nowrap">Hardware</a>
                 </nav>
               </body>"#;
        // Each item is exactly as wide as its label in the 10px cell font.
        // A viewport rebuild follows the same path as the user's reliable
        // resize reproduction. Repeat the original width after narrower and
        // wider layouts so no later pass may turn an intact label into a
        // character-count-clipped spelling.
        for columns in [60, 114, 180, 114] {
            let out = lay_with_cells(html, columns, 10.0, 20.0);
            let painted = out
                .fixed
                .iter()
                .flat_map(|fixed| fixed.rows.iter())
                .map(row_text)
                .collect::<Vec<_>>()
                .join("\n");
            for label in ["Browse", "Recommendations", "Categories", "Hardware"] {
                assert!(
                    painted.contains(label),
                    "fixed-layer adaptation at {columns} columns omitted characters from {label:?}: {painted:?}"
                );
            }
        }
    }

    #[test]
    fn terminal_collision_recovery_cannot_cross_independent_css_bands() {
        fn item(col: u16, width: u16, text: &str, image: Option<&str>, band: (u16, u16)) -> Item {
            Item {
                col,
                width,
                height: 1,
                text: text.to_owned(),
                kind: if image.is_some() {
                    ItemKind::Image
                } else {
                    ItemKind::Text
                },
                image: image.map(str::to_owned),
                emph: Emphasis::default(),
                node: NO_NODE,
                link: None,
                crop: false,
                pixelated: false,
                invisible: false,
                terminal_band: Some(band),
                image_clip: None,
            }
        }

        // Reduction of DistroWatch's three table cells. Proportional layout
        // put the sponsor at col 9, but an unrelated left-cell line that
        // quantized onto the same row occupied through col 35. The old global
        // cursor moved the 18-cell image to col 35, across the left cell's
        // right edge at 44 and into the middle article. Center text could then
        // similarly run directly into the right rankings cell.
        let row = Row {
            items: vec![
                item(1, 34, "left headline expansion", None, (0, 44)),
                item(9, 18, "", Some("https://e.test/3cx.png"), (0, 44)),
                item(44, 55, "middle article", None, (44, 103)),
                item(103, 20, "right rankings", None, (103, 130)),
            ],
            hits: Vec::new(),
        };
        let placed = crate::layout2::visual_columns(&row, &[], 0);
        let at = |index| {
            placed
                .iter()
                .find(|(item, ..)| *item == index)
                .map(|(_, col, width, _)| (*col, *width))
                .unwrap()
        };
        assert!(
            placed.iter().all(|(item, ..)| *item != 1),
            "an irreconcilable atomic overlap is omitted instead of overwriting text or crossing its panel"
        );
        assert_eq!(at(2), (44, 55), "the middle cell keeps its own origin");
        assert_eq!(at(3), (103, 20), "the right cell keeps its own origin");
        for (index, col, width, _) in placed {
            if let Some((left, right)) = row.items[index].terminal_band {
                assert!(col >= left && col + width <= right);
            }
        }
    }

    #[test]
    fn terminal_table_cell_expansion_pushes_later_content_within_that_cell() {
        let mut images = ImageSizes::new();
        images.insert("http://e.com/sponsor.png".to_owned(), (160, 80));
        let out = lay_images(
            r#"<body style="margin:0;font:13px/16px Arial,sans-serif">
               <table style="width:100%;table-layout:fixed"><tr>
                 <td style="width:34%;vertical-align:top">
                   <table style="width:88%"><tr><td>iiii iiii iiii iiii iiii iiii iiii iiii iiii iiii iiii iiii iiii iiii iiii iiii iiii iiii iiii iiii iiii iiii iiii iiii iiii iiii iiii iiii iiii iiii iiii iiii iiii iiii iiii iiii iiii iiii iiii iiii iiii iiii iiii iiii iiii iiii iiii iiii iiii iiii iiii iiii iiii iiii iiii iiii iiii iiii iiii iiii iiii iiii iiii iiii iiii iiii iiii iiii iiii iiii</td></tr></table>
                   <table style="width:100%"><tr><td style="text-align:center"><img src="/sponsor.png"></td></tr></table>
                   <table style="width:100%"><tr><td>First sponsor link must follow the full image box</td></tr></table>
                 </td>
                 <td style="width:46%;vertical-align:top">middle article text remains in the middle panel</td>
                 <td style="width:20%;vertical-align:top">right rankings</td>
               </tr></table></body>"#,
            100,
            &images,
        );
        let image_row = out
            .rows
            .iter()
            .position(|row| row.items.iter().any(|item| item.image.is_some()))
            .expect("decoded sponsor image");
        let last_headline_row = out
            .rows
            .iter()
            .enumerate()
            .filter(|(_, row)| row.items.iter().any(|item| item.text.contains("iiii")))
            .map(|(row, _)| row)
            .max()
            .expect("headline text");
        assert!(
            image_row > last_headline_row,
            "the later sponsor block must follow expanded left-cell text: headline row {last_headline_row}, image row {image_row}"
        );
        let image = out.rows[image_row]
            .items
            .iter()
            .find(|item| item.image.is_some())
            .unwrap();
        let image_end = image_row + usize::from(image.height);
        let first_link_row = out
            .rows
            .iter()
            .enumerate()
            .find(|(_, row)| row.items.iter().any(|item| item.text.contains("First")))
            .map(|(row, _)| row)
            .expect("following sponsor link");
        assert!(
            first_link_row >= image_end,
            "the following table must start after every painted image row: image {image_row}..{image_end}, link row {first_link_row}"
        );
        let (left, right) = image.terminal_band.expect("table-cell band");
        assert!(image.col >= left && image.col + image.width <= right);
    }

    #[test]
    fn terminal_atomic_inline_and_following_text_keep_their_characters() {
        // Steam's global action row combines an inline-block install button
        // with following sign-in/language text. Their canonical boxes do not
        // overlap, but independently-rounded terminal runs can share a cell:
        // here the button ends half-way through a 10px cell.
        let out = lay_with_cells(
            r#"<body style="margin:0"><div style="width:350px;font:12px/24px Arial,sans-serif">
                 <a style="display:inline-block;position:relative;z-index:0;width:165px"><span style="display:block;padding-left:35px">Install Steam</span></a><a>Sign in</a> | <a>language</a>
               </div></body>"#,
            40,
            10.0,
            18.0,
        );
        let rows = out.rows.iter().map(row_text).collect::<Vec<_>>();
        let painted = rows.join("\n");
        for label in ["Install Steam", "Sign in", "language"] {
            assert!(
                painted.contains(label),
                "nested inline adaptation must preserve {label:?}: {painted:?}"
            );
        }
        assert!(
            rows.iter().any(|row| {
                row.contains("Install Steam") && row.contains("Sign in") && row.contains("language")
            }),
            "an atomic paint context and its following CSS line must adapt together: {painted:?}"
        );
    }

    #[test]
    fn terminal_preserves_a_canonically_fitting_run_across_a_real_clip() {
        // A run can exactly fit its CSS overflow clip. The clip must
        // distinguish canonical overflow from quantization at its edge;
        // truncating by one cell produces the widespread `Security` ->
        // `Securit` failure.
        let out = lay_with_cells(
            r#"<body style="margin:0;font:12px/20px monospace">
                 <nav style="display:flex;gap:40px">
                   <span style="display:block;width:80px;overflow:hidden;white-space:nowrap">Security</span>
                   <span style="display:block;width:180px;overflow:hidden;white-space:nowrap">Apache-2.0 License</span>
                 </nav>
               </body>"#,
            40,
            10.0,
            20.0,
        );
        let painted = out.rows.iter().map(row_text).collect::<Vec<_>>().join("\n");
        for label in ["Security", "Apache-2.0 License"] {
            assert!(
                painted.contains(label),
                "a run that fits canonically must survive terminal clipping: {label:?} in {painted:?}"
            );
        }
    }

    #[test]
    fn flex_grow_freezes_at_max_width_and_redistributes() {
        let out = lay(
            r#"<body style="margin:0"><div style="display:flex">
                <div style="flex:1;max-width:160px">a</div><div style="flex:1">b</div>
               </div></body>"#,
            80,
        );
        let (_, b) = find(&out, "b");
        assert_eq!(b.col, 20, "a frozen at 160px; b takes the remaining 480px");
    }

    #[test]
    fn flex_shrink_floors_at_min_content() {
        // The §4.5 automatic minimum: a shrinking item can't compress below
        // its longest word (the class of bug that collapsed Steam's QR pane
        // in the old engine).
        let out = lay(
            r#"<body style="margin:0"><div style="display:flex;width:160px">
                <div style="width:320px">verylongword</div><div style="width:320px">x</div>
               </div></body>"#,
            80,
        );
        let (r, w) = find(&out, "verylongword");
        assert_eq!((r, w.col), (0, 0), "min-content floor keeps the word whole");
        let (_, x) = find(&out, "x");
        assert!(
            x.col > 0,
            "the neighbor starts after the proportional min-content word"
        );
    }

    #[test]
    fn flex_item_min_width_max_content_prevents_slide_shrinking() {
        // CSS Sizing 3 §3.2 + Flexbox §9.2: the hypothetical main size is
        // clamped by the USED min-width. `max-content` therefore keeps each
        // carousel slide at its 240px intrinsic width even when the scroll
        // container is narrower than all slides combined.
        let out = lay(
            r#"<body style="margin:0"><div style="display:flex;width:320px;overflow-x:scroll">
                <div style="min-width:max-content"><div style="width:240px">one</div></div>
                <div style="min-width:max-content"><div style="width:240px">two</div></div>
                <div style="min-width:max-content"><div style="width:240px">three</div></div>
               </div></body>"#,
            80,
        );
        let (_, one) = find(&out, "one");
        let (_, two) = find(&out, "two");
        let (_, three) = find(&out, "three");
        assert_eq!(one.col, 0);
        assert_eq!(two.col, 30, "the second 240px slide must not shrink");
        assert_eq!(three.col, 60, "overflow retains the third full-width slide");
        assert_eq!(out.carousels.len(), 1, "overflow creates one scroll region");
    }

    #[test]
    fn flex_basis_zero_non_growing_item_keeps_content_minimum() {
        // `flex: 0 1 0px`: base 0, but the hypothetical main size clamps to
        // the §4.5 content minimum — the item shows its content.
        let out = lay(
            r#"<body style="margin:0"><div style="display:flex">
                <div style="flex:0 1 0px">QRCODE</div><div style="flex:1">rest</div>
               </div></body>"#,
            80,
        );
        let (_, q) = find(&out, "QRCODE");
        assert_eq!(q.col, 0);
        assert_eq!(display_width(&q.text), 6, "not collapsed to zero");
        let (_, rest) = find(&out, "rest");
        assert!(
            rest.col >= display_width(&q.text) as u16,
            "flexible neighbor starts after it"
        );
    }

    #[test]
    fn justify_content_center_and_space_between() {
        let out = lay(
            r#"<body style="margin:0">
               <div style="display:flex;justify-content:center"><div style="width:160px">mid</div></div>
               <div style="display:flex;justify-content:space-between">
                 <div style="width:80px">l</div><div style="width:80px">r</div>
               </div></body>"#,
            80,
        );
        let (_, mid) = find(&out, "mid");
        assert_eq!(mid.col, 30, "(640−160)/2 = 240px");
        let (_, l) = find(&out, "l");
        let (_, r) = find(&out, "r");
        assert_eq!(l.col, 0);
        assert_eq!(r.col, 70, "pushed to the far edge");
    }

    #[test]
    fn align_items_center_offsets_shorter_item() {
        let out = lay(
            r#"<body style="margin:0"><div style="display:flex;align-items:center">
                <div style="width:80px">a<br>b<br>c</div><div style="width:80px">mid</div>
               </div></body>"#,
            80,
        );
        let (r, _) = find(&out, "mid");
        assert_eq!(r, 1, "one-line item centers against the 3-line one");
    }

    #[test]
    fn row_flex_hypothetical_cross_size_honors_item_max_height() {
        // Flexbox §9.4 obtains the hypothetical cross size through ordinary
        // block layout, including CSS Sizing 3's max-height constraint.
        let layout = lay_graphical(
            r#"<body style="margin:0"><div id="row" style="display:flex;width:200px"><div id="item" style="max-height:100px;overflow:hidden"><div style="height:300px"></div></div></div><div id="after" style="height:10px"></div></body>"#,
            320.0,
            &HashMap::new(),
        );
        let dom = Dom::parse_document(
            r#"<body style="margin:0"><div id="row" style="display:flex;width:200px"><div id="item" style="max-height:100px;overflow:hidden"><div style="height:300px"></div></div></div><div id="after" style="height:10px"></div></body>"#,
        );
        assert_eq!(layout.boxes[&node_by_id(&dom, "item")].height, 100.0);
        assert_eq!(layout.boxes[&node_by_id(&dom, "row")].height, 100.0);
        assert_eq!(layout.boxes[&node_by_id(&dom, "after")].top, 100.0);
    }

    #[test]
    fn auto_height_column_uses_max_clamped_item_contributions() {
        // Flexbox §§9.2 and 9.4: a max-height on an item constrains both that
        // item and the intrinsic automatic main size of its column container.
        let html = r#"<body style="margin:0"><div id="col" style="display:flex;flex-direction:column"><div id="bounded" style="max-height:100px;overflow:auto"><div style="height:300px"></div></div><div style="height:20px"></div></div><div id="after" style="height:10px"></div></body>"#;
        let dom = Dom::parse_document(html);
        let layout = lay_graphical(html, 320.0, &HashMap::new());
        assert_eq!(layout.boxes[&node_by_id(&dom, "bounded")].height, 100.0);
        assert_eq!(layout.boxes[&node_by_id(&dom, "col")].height, 120.0);
        assert_eq!(layout.boxes[&node_by_id(&dom, "after")].top, 120.0);
    }

    #[test]
    fn overflowing_flex_item_center_alignment_remains_unsafe_by_default() {
        // CSS Box Alignment 3 §4.4.1.3: unspecified overflow alignment on a
        // flex item is unsafe, so negative free space remains equally split.
        let html = r#"<body style="margin:0"><div id="row" style="display:flex;align-items:center;width:100px;height:100px"><div id="item" style="width:20px;height:200px"></div></div></body>"#;
        let dom = Dom::parse_document(html);
        let layout = lay_graphical(html, 320.0, &HashMap::new());
        assert_eq!(layout.boxes[&node_by_id(&dom, "item")].top, -50.0);
    }

    #[test]
    fn grid_intrinsic_sizes_include_tracks_gutters_and_flex_constraints() {
        for (width, columns, gap, expected) in [
            ("max-content", "50px 70px", "10px", 130.),
            ("min-content", "50px 70px", "10px", 130.),
            ("max-content", "1fr 1fr", "10px", 150.),
            ("min-content", "1fr 1fr", "10px", 130.),
            ("max-content", "auto auto", "10%", 120.),
        ] {
            let html = format!(
                "<body style='margin:0'><div id=g style='display:grid;width:{width};grid-template-columns:{columns};gap:{gap}'><div style='width:50px'></div><div style='width:70px'></div></div></body>"
            );
            let dom = Dom::parse_document(&html);
            let layout = lay_graphical(&html, 500., &HashMap::new());
            assert!(
                (layout.boxes[&dom.get_by_id("g").unwrap()].width - expected).abs() < 0.1,
                "{width} {columns} {gap}: {:?}",
                layout.boxes
            );
        }
    }

    #[test]
    fn grid_baseline_alignment_uses_first_and_last_line_groups() {
        for alignment in ["first baseline", "last baseline"] {
            let layout = lay_graphical(
                &format!(
                    "<body style='margin:0'><div style='display:grid;grid-template-columns:100px 100px;align-items:{alignment}'><div style='font-size:12px;line-height:18px'>small<br>end</div><div style='font-size:28px;line-height:36px'>BIG</div></div></body>"
                ),
                300.,
                &HashMap::new(),
            );
            assert_eq!(layout.paint.lines.len(), 3);
            let small =
                layout.paint.lines[if alignment == "first baseline" { 0 } else { 1 }].baseline;
            let big = layout.paint.lines[2].baseline;
            assert!((small - big).abs() < 0.01, "{alignment}: {small} vs {big}");
        }
    }

    #[test]
    fn flex_baseline_alignment_uses_typographic_baselines() {
        let layout = lay_graphical(
            r#"<body style="margin:0"><div style="display:flex;align-items:baseline"><div style="font-size:12px">small</div><div style="font-size:28px;font-style:italic">BIG</div></div></body>"#,
            320.0,
            &HashMap::new(),
        );
        assert_eq!(layout.paint.lines.len(), 2);
        let a = layout.paint.lines[0].baseline;
        let b = layout.paint.lines[1].baseline;
        assert!((a - b).abs() < 0.01, "flex baselines differ: {a} vs {b}");
    }

    #[test]
    fn main_axis_auto_margin_pushes_to_the_end() {
        // The nav idiom: `margin-left:auto` absorbs the free space (§9.5 —
        // auto margins eat it BEFORE justify-content sees any).
        let out = lay(
            r#"<body style="margin:0"><div style="display:flex">
                <div>logo</div><div style="margin-left:auto">login</div>
               </div></body>"#,
            80,
        );
        let (_, login) = find(&out, "login");
        assert_eq!(login.col, 75, "80 − 5 cells");
    }

    #[test]
    fn order_reorders_items() {
        let out = lay(
            r#"<body style="margin:0"><div style="display:flex">
                <div style="order:2;width:80px">second</div><div style="order:1;width:80px">first</div>
               </div></body>"#,
            80,
        );
        let (_, f) = find(&out, "first");
        let (_, s) = find(&out, "second");
        assert_eq!(f.col, 0);
        assert_eq!(s.col, 10);
    }

    #[test]
    fn row_reverse_mirrors_main_axis() {
        let out = lay(
            r#"<body style="margin:0"><div style="display:flex;flex-direction:row-reverse">
                <div style="width:80px">one</div><div style="width:80px">two</div>
               </div></body>"#,
            80,
        );
        let (_, one) = find(&out, "one");
        assert_eq!(one.col, 70, "first item lands at the right edge");
        let (_, two) = find(&out, "two");
        assert_eq!(two.col, 60);
    }

    #[test]
    fn flex_wrap_breaks_lines_and_honors_gaps() {
        let out = lay(
            r#"<body style="margin:0"><div style="display:flex;flex-wrap:wrap;gap:16px">
                <div style="width:240px">a</div><div style="width:240px">b</div><div style="width:240px">c</div>
               </div></body>"#,
            80,
        );
        let (ra, a) = find(&out, "a");
        let (rb, b) = find(&out, "b");
        let (rc, c) = find(&out, "c");
        assert_eq!((ra, a.col), (0, 0));
        assert_eq!((rb, b.col), (0, 32), "240px + 16px gap = 32 cells");
        assert_eq!((rc, c.col), (2, 0), "wrapped; 16px row-gap = 1 blank row");
    }

    /// CSS Flexbox 1 #visibility-collapse and #algo-visibility: a collapsed
    /// item leaves the main axis (with its gutter) but its strut keeps the
    /// line's cross size; it is not rendered.
    #[test]
    fn collapsed_flex_items_keep_their_strut_and_leave_the_main_axis() {
        let html = r#"<body style="margin:0">
            <div id=row style="display:flex;width:300px;gap:10px;align-items:flex-start">
              <div id=a style="width:50px;height:20px"></div>
              <div id=b style="width:60px;height:80px;visibility:collapse"></div>
              <div id=c style="width:70px;height:30px"></div></div>
            <div id=col style="display:inline-flex;flex-direction:column">
              <div id=d style="width:40px;height:10px"></div>
              <div id=e style="width:120px;height:50px;visibility:collapse"></div></div>
            <div id=wrap style="display:flex;flex-wrap:wrap;width:100px">
              <div id=f style="width:60px;height:10px"></div>
              <div id=g style="width:60px;height:40px;visibility:collapse"></div>
              <div id=h style="width:60px;height:10px"></div></div></body>"#;
        let dom = Dom::parse_document(html);
        let base = Url::parse("http://e.com/").unwrap();
        let (boxes, _, _) = measure_boxes_css(
            &dom,
            &base,
            Viewport::new(800.0, 600.0),
            &[],
            &ControlMap::new(),
            &HashMap::new(),
        );
        let r = |id: &str| boxes[&dom.get_by_id(id).unwrap()];
        // The strut: the line keeps the collapsed item's 80px cross size.
        assert_eq!(r("row").height, 80.0);
        // `c` follows `a` and one gutter, as if `b` were display:none.
        assert_eq!((r("a").left, r("c").left), (0.0, 60.0));
        assert_eq!(r("b").width, 0.0);
        // A column's cross size (its width) keeps the collapsed item's.
        assert_eq!((r("col").width, r("col").height), (120.0, 10.0));
        // Wrapping is redone with the collapsed item at zero main size: `g`
        // joins the first line and its 40px strut sizes that line, so `h`
        // wraps below it.
        assert_eq!(r("wrap").height, 50.0);
        assert_eq!(r("h").top - r("wrap").top, 40.0);
        // Collapsed items are removed from rendering.
        let layout = lay_graphical(
            "<div style='display:flex'><span>shown</span>\
             <span style='visibility:collapse'><b style='visibility:visible'>gone</b></span></div>",
            800.0,
            &HashMap::new(),
        );
        let glyphs = |needle: &str| {
            layout.paint.primitives.iter().any(|p| {
                matches!(p, crate::render::Primitive::GlyphRun { shaped, .. }
                    if shaped.text.contains(needle))
            })
        };
        assert!(glyphs("shown") && !glyphs("gone"));
    }

    #[test]
    fn flex_calc_basis_wraps_two_items_per_line() {
        // Flexbox §§7.1/9.3: each `calc(50% - 5px)` basis plus the 10px
        // gap fits exactly twice in a 220px line. This is Steam's 2x2 hero
        // screenshot grid; losing the calc basis turns it into four tiny
        // equally-grown items on one line.
        let dom = Dom::parse_document(
            r#"<body style="margin:0"><div style="display:flex;flex-wrap:wrap;gap:10px;width:220px">
               <div id=a style="flex:1 1 calc(50% - 5px);height:20px"></div>
               <div id=b style="flex:1 1 calc(50% - 5px);height:20px"></div>
               <div id=c style="flex:1 1 calc(50% - 5px);height:20px"></div>
               <div id=d style="flex:1 1 calc(50% - 5px);height:20px"></div>
               </div></body>"#,
        );
        let base = Url::parse("http://e.com/").unwrap();
        let layout = lay_out_graphical(
            &dom,
            &base,
            Viewport::new(400.0, 300.0),
            &[],
            &HashMap::new(),
            &HashMap::new(),
        );
        let box_of = |id| layout.boxes[&dom.get_by_id(id).unwrap()];
        let (a, b, c, d) = (box_of("a"), box_of("b"), box_of("c"), box_of("d"));
        assert!((a.width - 105.0).abs() < 0.1, "{a:?}");
        assert!((b.left - 115.0).abs() < 0.1, "{b:?}");
        assert!((c.top - 30.0).abs() < 0.1, "{c:?}");
        assert!((d.left - 115.0).abs() < 0.1, "{d:?}");
    }

    #[test]
    fn column_with_definite_height_grows_items() {
        let out = lay(
            r#"<body style="margin:0"><div style="display:flex;flex-direction:column;height:320px">
                <div style="flex:1">top</div><div style="flex:1">bottom</div>
               </div></body>"#,
            80,
        );
        let (rt, _) = find(&out, "top");
        let (rb, _) = find(&out, "bottom");
        assert_eq!(rt, 0);
        assert_eq!(rb, 10, "two 160px halves of the 320px column");
    }

    #[test]
    fn definite_column_lays_out_content_at_the_used_main_size() {
        // Flexbox 1 #algo-main-item, #algo-cross-item, and #definite-sizes.
        // The basis and main-axis limits are known before laying either
        // subtree. Percentage heights and abspos geometry still use the
        // resolved sizes after flexing.
        let dom = Dom::parse_document(
            r#"<!doctype html><body style="margin:0">
            <div style="height:200px;width:300px;display:flex;flex-direction:column">
              <div id="item" style="flex:1 1 25%;overflow:auto;position:relative;padding-left:1.25px;padding-right:2.75px">
                <div id="half" style="height:50%"></div>
                <div id="abs" style="position:absolute;top:25%;width:10px;height:20px"></div>
              </div>
              <div id="tail" style="flex:0 0 40px;min-height:0">End</div>
            </div>"#,
        );
        let base = Url::parse("http://example.com/").unwrap();
        let (layout, work) = diagnostics::measure(|| {
            lay_out_graphical(
                &dom,
                &base,
                Viewport::new(400.0, 300.0),
                &[],
                &HashMap::new(),
                &HashMap::new(),
            )
        });
        let box_of = |id| layout.boxes[&dom.get_by_id(id).unwrap()];
        assert_eq!(
            (box_of("item").width, box_of("item").height),
            (300.0, 160.0)
        );
        assert_eq!(box_of("half").height, 80.0);
        assert_eq!(box_of("abs").top, 40.0);
        assert_eq!((box_of("tail").top, box_of("tail").height), (160.0, 40.0));
        assert_eq!(work.samples[diagnostics::Op::ItemCompute as usize].calls, 3);
    }

    #[test]
    fn column_align_items_center_centers_fixed_width_item() {
        // The Steam-login-card shape: a bounded card centered in a column.
        let out = lay(
            r#"<body style="margin:0"><div style="display:flex;flex-direction:column;align-items:center">
                <div style="width:160px">card</div>
               </div></body>"#,
            80,
        );
        let (_, card) = find(&out, "card");
        assert_eq!(card.col, 30, "(640−160)/2 = 240px = col 30");
    }

    #[test]
    fn column_stretch_fills_and_pct_child_resolves() {
        // Stretch (the default) gives the item the full cross size; a
        // percentage child resolves against the item's USED width — the
        // grown-flex-base percentage class of bug.
        let out = lay(
            r#"<body style="margin:0"><div style="display:flex">
                <div style="flex:1"><div style="width:50%">aaaa bbbb cccc</div></div>
                <div style="flex:1">right</div>
               </div></body>"#,
            80,
        );
        // Item = 320px; child 50% = 160px = 20 cells: the text wraps there.
        let (r1, t) = find(&out, "aaaa bbbb cccc");
        assert_eq!((r1, t.col), (0, 0));
        assert!(display_width(&t.text) <= 20, "wrapped at the child's 160px");
        let (_, right) = find(&out, "right");
        assert_eq!(right.col, 40, "sibling at the flexed 320px boundary");
    }

    #[test]
    fn overflow_hidden_zeroes_the_automatic_minimum() {
        // §4.5: a scroll container's automatic minimum is zero — the
        // standards answer to the `min-width:0` hack.
        let out = lay(
            r#"<body style="margin:0"><div style="display:flex;width:160px">
                <div style="flex:1;overflow:hidden">unshrinkablelongword</div>
                <div style="flex:1">x</div>
               </div></body>"#,
            80,
        );
        let (_, x) = find(&out, "x");
        assert_eq!(x.col, 10, "equal halves — no min-content floor applies");
    }

    #[test]
    fn overflow_clip_keeps_the_content_based_automatic_minimum() {
        // Flexbox §4.5 keys the automatic minimum on CSS Overflow's
        // scrollable/non-scrollable values. `clip` is non-scrollable, unlike
        // `hidden`, so the long word retains its min-content floor.
        let out = lay(
            r#"<body style="margin:0"><div style="display:flex;width:160px">
                <div style="flex:1;overflow:clip">unshrinkablelongword</div>
                <div style="flex:1">x</div>
               </div></body>"#,
            80,
        );
        let (_, x) = find(&out, "x");
        assert!(
            x.col > 10,
            "clip preserves the first item's min-content floor: col {}",
            x.col
        );
    }

    #[test]
    fn nested_flex_tower_lays_out() {
        let out = lay(
            r#"<body style="margin:0"><div style="display:flex;flex-direction:column">
                <div style="display:flex"><div style="width:80px">a1</div><div style="width:80px">a2</div></div>
                <div style="display:flex"><div style="width:80px">b1</div><div style="width:80px">b2</div></div>
               </div></body>"#,
            80,
        );
        let (r, a2) = find(&out, "a2");
        assert_eq!((r, a2.col), (0, 10));
        let (r2, b2) = find(&out, "b2");
        assert_eq!((r2, b2.col), (1, 10));
    }

    #[test]
    fn deep_unchanged_stretch_chain_lays_out_once_per_level() {
        // Flexbox §9.4 step 5 redoes an item's descendant layout only when
        // its used cross size changed from its hypothetical cross size. A
        // one-child auto-height row has no such change. Unconditionally doing
        // the stretch pass made each level lay the entire child subtree twice,
        // so this ordinary generated-markup shape grew as 2^N (Instagram's
        // logged-out shell contains a much larger version of the same shape).
        let mut html = String::from(r#"<body style="margin:0">"#);
        for _ in 0..32 {
            html.push_str(r#"<div style="display:flex">"#);
        }
        html.push_str("leaf");
        for _ in 0..32 {
            html.push_str("</div>");
        }
        html.push_str("</body>");

        let out = lay(&html, 80);
        let (row, leaf) = find(&out, "leaf");
        assert_eq!((row, leaf.col), (0, 0));
    }

    #[test]
    fn deep_auto_column_chain_lays_out_once_per_level() {
        // Flexbox §§9.4 and 9.8: resolving an auto-height column item to its
        // unchanged natural main size does not make that size definite. Its
        // first layout is therefore already the required hypothetical-cross-
        // size layout. Repeating the whole subtree at every ancestor grows as
        // 2^N; real SSR component trees commonly contain this shape.
        let mut html = String::from(r#"<body style="margin:0">"#);
        for _ in 0..32 {
            html.push_str(r#"<div style="display:flex;flex-direction:column">"#);
        }
        html.push_str("leaf");
        for _ in 0..32 {
            html.push_str("</div>");
        }
        html.push_str("</body>");

        let out = lay(&html, 80);
        let (row, leaf) = find(&out, "leaf");
        assert_eq!((row, leaf.col), (0, 0));
    }

    #[test]
    fn anonymous_text_becomes_an_item() {
        let out = lay(
            r#"<body style="margin:0"><div style="display:flex"><div style="width:80px">a</div>loose<div style="width:80px">b</div></div></body>"#,
            80,
        );
        let (_, loose) = find(&out, "loose");
        assert_eq!(loose.col, 10, "text run wraps into an anonymous item");
        let (_, b) = find(&out, "b");
        assert_eq!(b.col, 15, "after the 5-cell anonymous item");
    }

    #[test]
    fn templateless_grid_stacks_one_column() {
        // A grid with no template is a single implicit column, one row per
        // item — exactly what a browser renders (the old engine's
        // shelf-pack fallback is gone; real templates now do the packing).
        let out = lay(
            r#"<body style="margin:0"><div style="display:grid">
                <div style="width:240px">t1</div><div>t2</div><div>t3</div>
               </div></body>"#,
            80,
        );
        let (r1, t1) = find(&out, "t1");
        let (r2, _) = find(&out, "t2");
        let (r3, _) = find(&out, "t3");
        assert_eq!((r1, t1.col), (0, 0));
        assert_eq!(r2, 1);
        assert_eq!(r3, 2);
    }

    #[test]
    fn flexed_image_item_scales_through_its_ratio() {
        // A replaced flex item flexed wider keeps its aspect through the
        // §9.4 replaced hypothetical cross size.
        // Natural 20×5 cells = 160×80px (2:1).
        let mut images = HashMap::new();
        images.insert("http://e.com/i.png".to_string(), (160u32, 80u32));
        let out = lay_images(
            r#"<body style="margin:0"><div style="display:flex"><img src="i.png" style="flex:1"></div></body>"#,
            40,
            &images,
        );
        let (_, img) = first_image(&out);
        assert_eq!(
            (img.width, img.height),
            (40, 10),
            "320px wide → 160px tall (2:1)"
        );
    }

    #[test]
    fn cyclic_percentage_max_width_compresses_images_in_flex_items() {
        // css-sizing-3 §5.2.1: a cyclic percentage in a replaced element's
        // max-width resolves against zero for its min-content contribution.
        // Thus `max-width:100%` makes these natural 616px images compressible;
        // the flex items' automatic minimums do not pin them at 616px.
        let images = img_sizes(&[("http://e.com/tile.png", 77, 22)]);
        let out = lay_images(
            r#"<body style="margin:0"><div style="display:flex;width:1520px;column-gap:16px">
                <a style="display:block;flex:1 1 0"><div><img src="tile.png" style="display:block;max-width:100%"></div></a>
                <a style="display:block;flex:1 1 0"><div><img src="tile.png" style="display:block;max-width:100%"></div></a>
                <a style="display:block;flex:1 1 0"><div><img src="tile.png" style="display:block;max-width:100%"></div></a>
               </div></body>"#,
            240,
            &images,
        );
        let boxes: Vec<(u16, u16)> = out
            .rows
            .iter()
            .flat_map(|row| &row.items)
            .filter(|item| item.kind == ItemKind::Image)
            .map(|item| (item.col, item.width))
            .collect();
        assert_eq!(
            boxes,
            vec![(0, 62), (64, 62), (128, 62)],
            "three flex:1 items share 1520px minus two 16px gaps equally"
        );
    }

    // ---- the P3 gate: grid (real tracks + placement on real widths) ----

    #[test]
    fn github_layout_shape_lays_side_by_side() {
        // The GitHub `Layout` gate: an auto sidebar beside a flexible
        // minmax(0, calc(100% − 296px)) main, placed by line numbers. The
        // §11.8 stretch hands the auto track the leftover — the sidebar
        // comes out exactly 296px, the design's intent.
        let out = lay(
            r#"<body style="margin:0"><div style="display:grid;grid-template-columns:auto minmax(0, calc(100% - 296px))">
                <div style="grid-column:1">nav</div>
                <div style="grid-column:2">main content</div>
               </div></body>"#,
            80,
        );
        let (_, nav) = find(&out, "nav");
        assert_eq!(nav.col, 0);
        let (r, main) = find(&out, "main content");
        assert_eq!((r, main.col), (0, 37), "296px = col 37");
    }

    #[test]
    fn archive_org_minmax_tile_grid() {
        // repeat(auto-fill, minmax(16rem, 1fr)) at 640px: two 256px minimums
        // fit; fr grows each to 320px.
        let out = lay(
            r#"<body style="margin:0"><div style="display:grid;grid-template-columns:repeat(auto-fill, minmax(16rem, 1fr))">
                <div>tile one</div><div>tile two</div><div>tile three</div>
               </div></body>"#,
            80,
        );
        let (r1, t1) = find(&out, "tile one");
        let (r2, t2) = find(&out, "tile two");
        let (r3, t3) = find(&out, "tile three");
        assert_eq!((r1, t1.col), (0, 0));
        assert_eq!((r2, t2.col), (0, 40), "second 320px track");
        assert_eq!((r3, t3.col), (1, 0), "wraps to the second grid row");
    }

    #[test]
    fn grid_used_track_sizes_are_captured_for_getcomputedstyle() {
        // The CSSOM resolved value of `grid-template-columns` is the USED track
        // list in px (a grid-measuring library counts
        // `getComputedStyle(el).gridTemplateColumns.split(' ')`), NOT the
        // declared `repeat(auto-fill, …)`. `repeat(auto-fill, minmax(80px, 1fr))`
        // at 640px = 8 tracks of 80px (the JavaScript prelude serializes them
        // to "80px 80px …").
        // The grid is EMPTY on purpose: a virtualized feed reads its resolved
        // columns BEFORE it has any cells (archive.org's infinite-scroller), and
        // a browser still sizes an empty grid's template.
        let dom = Dom::parse_document(
            r#"<body style="margin:0"><div id="g" style="display:grid;grid-template-columns:repeat(auto-fill, minmax(80px, 1fr))"></div></body>"#,
        );
        let base = Url::parse("http://e.com/").unwrap();
        let (_, tracks) = measure_boxes_terminal(
            &dom,
            &base,
            (80, 24),
            &[],
            &HashMap::new(),
            (8, 16),
            &HashMap::new(),
        );
        let g = dom.get_by_id("g").unwrap();
        let (cols, _rows) = tracks.get(&g).expect("the grid's used tracks are recorded");
        assert_eq!(cols.len(), 8, "640px / 80px = 8 auto-fill columns");
        assert!(
            cols.iter().all(|&w| (w - 80.0).abs() < 0.5),
            "each 1fr track resolves to 80px: {cols:?}"
        );
    }

    #[test]
    fn danbooru_auto_fill_gap_grid() {
        // repeat(auto-fill, minmax(80px, 1fr)) with an 8px gap at 640px:
        // ⌊648/88⌋ = 7 columns; the six 8px gaps leave 592px for the fr
        // expansion (84.57px each).
        let html = r#"<body style="margin:0"><div style="display:grid;gap:8px;grid-template-columns:repeat(auto-fill, minmax(80px, 1fr))">
            <div>p1</div><div>p2</div><div>p3</div><div>p4</div><div>p5</div><div>p6</div><div>p7</div><div>p8</div>
           </div></body>"#;
        let out = lay(html, 80);
        let rows0: Vec<u16> = out.rows[0].items.iter().map(|i| i.col).collect();
        assert_eq!(rows0.len(), 7, "seven thumbnails on the first grid row");
        let (r8, p8) = find(&out, "p8");
        // The 8px row-gap lands the second grid row at y = 24px, which
        // edge-snaps to doc row 2 (a full blank gap row).
        assert_eq!((r8, p8.col), (2, 0), "eighth wraps");
    }

    #[test]
    fn fixed_fr_tracks_and_gaps_position_exactly() {
        // 96px 1fr 2fr with 16px gaps at 640px: 608px of track space,
        // 512px flexed 1:2 → columns at 0 / 112px / 298.67px.
        let out = lay(
            r#"<body style="margin:0"><div style="display:grid;grid-template-columns:96px 1fr 2fr;gap:16px">
                <div>a</div><div>b</div><div>c</div>
               </div></body>"#,
            80,
        );
        let (_, a) = find(&out, "a");
        let (_, b) = find(&out, "b");
        let (_, c) = find(&out, "c");
        assert_eq!((a.col, b.col, c.col), (0, 14, 37));
    }

    #[test]
    fn auto_fit_collapses_empty_tracks_for_fr() {
        // The responsive-card idiom: auto-fit + minmax(96px, 1fr) with two
        // items at 640px — four empty repetitions collapse and the two live
        // tracks split the full width.
        let out = lay(
            r#"<body style="margin:0"><div style="display:grid;grid-template-columns:repeat(auto-fit, minmax(96px, 1fr))">
                <div>left</div><div>right</div>
               </div></body>"#,
            80,
        );
        let (_, l) = find(&out, "left");
        let (_, r) = find(&out, "right");
        assert_eq!(l.col, 0);
        assert_eq!(r.col, 40, "two 320px halves, not six 96px slots");
    }

    #[test]
    fn negative_lines_and_row_placement() {
        let out = lay(
            r#"<body style="margin:0"><div style="display:grid;grid-template-columns:80px 80px 80px">
                <div style="grid-column:-2">endish</div>
                <div style="grid-column:1;grid-row:2">below</div>
               </div></body>"#,
            80,
        );
        let (r1, e) = find(&out, "endish");
        assert_eq!((r1, e.col), (0, 20), "line -2 of 4 = third track");
        let (r2, b) = find(&out, "below");
        assert_eq!((r2, b.col), (1, 0));
    }

    #[test]
    fn template_areas_place_named_items() {
        let out = lay(
            r#"<body style="margin:0"><div style='display:grid;grid-template-columns:160px 1fr;grid-template-areas:"head head" "nav main"'>
                <div style="grid-area:main">the main pane</div>
                <div style="grid-area:head">header</div>
                <div style="grid-area:nav">nav</div>
               </div></body>"#,
            80,
        );
        let (rh, h) = find(&out, "header");
        assert_eq!((rh, h.col), (0, 0));
        let (rn, n) = find(&out, "nav");
        assert_eq!((rn, n.col), (1, 0));
        let (rm, m) = find(&out, "the main pane");
        assert_eq!(
            (rm, m.col),
            (1, 20),
            "main starts after the 160px nav track"
        );
    }

    #[test]
    fn auto_flow_column_fills_down_then_across() {
        let out = lay(
            r#"<body style="margin:0"><div style="display:grid;grid-template-rows:16px 16px;grid-auto-flow:column;grid-auto-columns:80px">
                <div>one</div><div>two</div><div>three</div><div>four</div>
               </div></body>"#,
            80,
        );
        let (r1, c1) = find(&out, "one");
        let (r2, c2) = find(&out, "two");
        let (r3, c3) = find(&out, "three");
        let (r4, c4) = find(&out, "four");
        assert_eq!((r1, c1.col), (0, 0));
        assert_eq!((r2, c2.col), (1, 0));
        assert_eq!((r3, c3.col), (0, 10), "third fills the next column");
        assert_eq!((r4, c4.col), (1, 10));
    }

    #[test]
    fn dense_packing_backfills_holes() {
        let out = lay(
            r#"<body style="margin:0"><div style="display:grid;grid-template-columns:80px 80px;grid-auto-flow:row dense">
                <div style="grid-column:2">pinned</div>
                <div style="grid-column:span 2">wide</div>
                <div>filler</div>
               </div></body>"#,
            80,
        );
        let (rf, f) = find(&out, "filler");
        assert_eq!(
            (rf, f.col),
            (0, 0),
            "dense fills the hole beside the pinned item"
        );
    }

    #[test]
    fn definite_row_tracks_reserve_height() {
        let out = lay(
            r#"<body style="margin:0"><div style="display:grid;grid-template-columns:80px;grid-template-rows:64px 32px">
                <div>a</div><div>b</div>
               </div><p style="margin:0">after</p></body>"#,
            80,
        );
        let (ra, _) = find(&out, "a");
        let (rb, _) = find(&out, "b");
        let (raf, _) = find(&out, "after");
        assert_eq!(ra, 0);
        assert_eq!(rb, 4, "64px first row = 4 rows");
        assert_eq!(raf, 6, "container = 96px = 6 rows");
    }

    #[test]
    fn justify_and_align_self_position_within_areas() {
        let out = lay(
            r#"<body style="margin:0"><div style="display:grid;grid-template-columns:320px">
                <div style="width:80px;justify-self:center">mid</div>
                <div style="width:80px;justify-self:end">end</div>
               </div></body>"#,
            80,
        );
        let (_, mid) = find(&out, "mid");
        assert_eq!(mid.col, 15, "(320−80)/2 = 120px");
        let (_, end) = find(&out, "end");
        assert_eq!(end.col, 30, "320−80 = 240px");
    }

    #[test]
    fn fit_content_track_caps_at_argument() {
        let out = lay(
            r#"<body style="margin:0"><div style="display:grid;grid-template-columns:fit-content(160px) 80px">
                <div>a very long run of grid content here</div><div>side</div>
               </div></body>"#,
            80,
        );
        let (_, side) = find(&out, "side");
        assert_eq!(side.col, 20, "first track capped at 160px");
    }

    #[test]
    fn adjacent_null_grid_cells_keep_composer_columns_separate() {
        // CSS Grid 2 §7.3: `".footer."` is three cells. If it is rejected as
        // one cell, all named areas disappear and the text field can overlap
        // controls in an auto / 1fr / auto composer grid.
        let dom = Dom::parse_document(
            r#"<body style="margin:0"><form style='display:grid;width:640px;grid-template-columns:auto 1fr auto;grid-template-areas:"header header header" "leading primary trailing" ".footer."'>
                <div id=header style="grid-area:header"></div>
                <button id=leading style="grid-area:leading;width:36px">+</button>
                <textarea id=primary style="grid-area:primary;width:100%;box-sizing:border-box;min-width:0"></textarea>
                <button id=trailing style="grid-area:trailing;width:80px">voice</button>
                <div id=footer style="grid-area:footer"></div>
               </form></body>"#,
        );
        let base = Url::parse("http://e.com/").unwrap();
        let layout = lay_out_graphical(
            &dom,
            &base,
            Viewport::new(800.0, 300.0),
            &[],
            &HashMap::new(),
            &HashMap::new(),
        );
        let rect = |id| *layout.boxes.get(&dom.get_by_id(id).unwrap()).unwrap();
        let leading = rect("leading");
        let primary = rect("primary");
        let trailing = rect("trailing");
        assert!((leading.left - 0.0).abs() < 0.1, "{leading:?}");
        assert!((primary.left - 36.0).abs() < 0.1, "{primary:?}");
        assert!((trailing.left - 560.0).abs() < 0.1, "{trailing:?}");
        assert!(primary.left + primary.width <= trailing.left + 0.1);
    }

    #[test]
    fn spanning_item_grows_intrinsic_columns() {
        // A span-2 item wider than both auto tracks' single-track content
        // forces the pair to accommodate it (§11.5 spanning distribution).
        let out = lay(
            r#"<body style="margin:0"><div style="display:grid;grid-template-columns:auto auto;justify-content:start">
                <div>ab</div><div>cd</div>
                <div style="grid-column:1 / span 2">wwwwwwwwwwwwwwwwwwww</div>
               </div><p style="margin:0">after</p></body>"#,
            80,
        );
        let (_, w) = find(&out, "wwwwwwwwwwwwwwwwwwww");
        assert_eq!(display_width(&w.text), 20, "spanner fits unwrapped");
    }

    #[test]
    fn grid_items_stretch_to_row_height() {
        // Default align-items stretch: the shorter item's box fills the
        // row (visible via the following content's position).
        let out = lay(
            r#"<body style="margin:0"><div style="display:grid;grid-template-columns:160px 160px">
                <div>tall<br>tall<br>tall</div><div>short</div>
               </div><p style="margin:0">after</p></body>"#,
            80,
        );
        let (rs, s) = find(&out, "short");
        assert_eq!((rs, s.col), (0, 20));
        let (raf, _) = find(&out, "after");
        assert_eq!(raf, 3, "row height = the tall item");
    }

    #[test]
    fn stretched_grid_item_relays_definite_height_to_descendants() {
        // CSS Grid §11.6 and Box Alignment §6.2: after stretch changes an
        // auto-sized item's used block size, percentage descendants resolve
        // against that definite size. Archive-style result cards rely on the
        // inner 100%-height surface filling every equal-height grid item.
        let dom = Dom::parse_document(
            r#"<body style="margin:0"><main style="display:grid;grid-template-columns:200px 200px">
               <article id=tall><div id=tall-fill style="height:100%">a<br>b<br>c</div></article>
               <article id=short><div id=short-fill style="height:100%">x</div></article>
               </main></body>"#,
        );
        let base = Url::parse("http://e.com/").unwrap();
        let layout = lay_out_graphical(
            &dom,
            &base,
            Viewport::new(500.0, 300.0),
            &[],
            &HashMap::new(),
            &HashMap::new(),
        );
        let geometry = |id| *layout.boxes.get(&dom.get_by_id(id).unwrap()).unwrap();
        let tall = geometry("tall");
        let short = geometry("short");
        let tall_fill = geometry("tall-fill");
        let short_fill = geometry("short-fill");
        assert!(
            (tall.height - short.height).abs() < 0.1,
            "{tall:?} {short:?}"
        );
        assert!(
            (tall_fill.height - short_fill.height).abs() < 0.1,
            "stretched descendants diverged: {tall_fill:?} {short_fill:?}"
        );
        assert!((short_fill.height - short.height).abs() < 0.1);
    }
    // ---- the P4 gate: positioned + stacking + paint order + transforms ----
    // (Stacked cards paint with the top card visible, arrows land where
    // written, fixed rails pin, modals cover — Appendix E + cell compositing.)

    #[test]
    fn relative_offset_shifts_box_without_affecting_flow() {
        let out = lay(
            r#"<body style="margin:0">
               <div style="position:relative;left:16px;top:32px">moved</div>
               <div>after</div></body>"#,
            80,
        );
        let (rm, m) = find(&out, "moved");
        assert_eq!(
            (rm, m.col),
            (2, 2),
            "offset by (16px, 32px) = (2 cols, 2 rows)"
        );
        let (ra, a) = find(&out, "after");
        assert_eq!(
            (ra, a.col),
            (1, 0),
            "§9.4.3: the following box is placed as if the offset never happened"
        );
    }

    #[test]
    fn relative_negative_top_paints_over_earlier_content() {
        // §9.4.3 allows overlap; the positioned box paints in Appendix E
        // step 8, over the in-flow text — later cells win at the overlap.
        let out = lay(
            r#"<body style="margin:0"><div>AAAA</div><div style="position:relative;top:-16px">BB</div></body>"#,
            80,
        );
        assert_eq!(row_text(&out.rows[0]), "BBAA");
    }

    #[test]
    fn abspos_insets_position_against_positioned_ancestor() {
        // §10.1: the containing block is the positioned ancestor's padding
        // box; §9.3.2 insets offset from its edges.
        let out = lay(
            r#"<body style="margin:0"><div style="position:relative;height:64px">
                <div style="position:absolute;left:16px;top:32px">X</div>
               </div></body>"#,
            80,
        );
        let (r, x) = find(&out, "X");
        assert_eq!((r, x.col), (2, 2));
    }

    /// Every glyph run whose text is exactly `text`, as origins in paint order.
    fn glyph_origins(layout: &GraphicalLayout, text: &str) -> Vec<(f32, f32)> {
        layout
            .paint
            .primitives
            .iter()
            .filter_map(|primitive| match primitive {
                crate::render::Primitive::GlyphRun { origin, shaped, .. }
                    if shaped.text == text =>
                {
                    Some((origin.x, origin.y))
                }
                _ => None,
            })
            .collect()
    }

    #[track_caller]
    fn assert_near(actual: f64, expected: f64, what: &str) {
        assert!(
            (actual - expected).abs() < 0.05,
            "{what}: {actual}, expected {expected}"
        );
    }

    #[test]
    fn relatively_positioned_inline_boxes_move_after_line_layout() {
        // CSS 2 §9.4.3 / CSS Positioned Layout 3 #relpos-insets: a relatively
        // positioned inline box and its contents move after line layout, at
        // their laid size, while the content after them keeps its place.
        // Percentages refer to the containing block, the block container's
        // content box (CSS 2 §10.1 item 2); a vertical one against an auto
        // height acts as auto. Opposing insets are over-constrained: left
        // (ltr) and top win. Nested offsets add up, and the outer box spans
        // its own content at its own offset. Gecko and Blink agree on all.
        let html = r#"<!doctype html><body style="margin:0;font:16px/20px sans-serif">
            <div style="width:400px;height:100px">aa <span id=r style="position:relative;left:20px;top:10px">rel</span><span id=ra>bb</span></div>
            <div style="width:400px;height:100px">aa <span id=s>rel</span><span id=sa>bb</span></div>
            <div style="width:400px;height:100px">aa <span id=p style="position:relative;left:10%;top:50%">rel</span></div>
            <div style="width:400px">aa <span id=q style="position:relative;left:-10%;top:50%">rel</span></div>
            <div style="width:400px;height:20px">aa <span id=rb style="position:relative;right:15px;bottom:4px">rel</span></div>
            <div style="width:400px;height:20px">aa <span id=oc style="position:relative;left:5px;right:50px;top:3px;bottom:40px">rel</span></div>
            <div style="height:20px">aa <span id=o style="position:relative;left:10px">x<span id=i style="position:relative;left:5px;top:2px">y</span></span></div>
            <div style="height:20px">aa <span id=o2>x<span id=i2>y</span></span></div></body>"#;
        let dom = Dom::parse_document(html);
        let layout = lay_graphical(html, 800.0, &HashMap::new());
        let rect = |id: &str| layout.boxes[&dom.get_by_id(id).unwrap()];
        // `id`'s displacement from its unpositioned twin, whose block lies
        // `blocks` px further down.
        let moved = |id: &str, twin: &str, blocks: f64, expected: (f64, f64)| {
            let (a, b) = (rect(id), rect(twin));
            assert_near(a.width, b.width, &format!("{id} width"));
            assert_near(a.height, b.height, &format!("{id} height"));
            assert_near(a.left - b.left, expected.0, &format!("{id} dx"));
            assert_near(a.top - b.top + blocks, expected.1, &format!("{id} dy"));
        };
        moved("r", "s", 100.0, (20.0, 10.0));
        moved("ra", "sa", 100.0, (0.0, 0.0));
        moved("p", "s", -100.0, (40.0, 50.0));
        moved("q", "s", -200.0, (-40.0, 0.0));
        moved("rb", "s", -220.0, (-15.0, -4.0));
        moved("oc", "s", -240.0, (5.0, 3.0));
        moved("o", "o2", 20.0, (10.0, 0.0));
        moved("i", "i2", 20.0, (15.0, 2.0));
        // The text paints where the box is measured.
        let rel = glyph_origins(&layout, "rel");
        assert_near(f64::from(rel[0].0), rect("r").left, "painted r");
        assert_near(f64::from(rel[0].0 - rel[1].0), 20.0, "painted dx");
        assert_near(f64::from(rel[1].1 - rel[0].1), 90.0, "painted dy");
    }

    #[test]
    fn empty_inline_boxes_keep_their_line_fragments() {
        // CSS 2 §10.8: an empty inline element still generates an inline box,
        // with its edges and content area, at its place on the line: after a
        // collapsible space kept before it (the one after it collapses).
        // CSSOM View reports that fragment, as Gecko and Blink do.
        let html = r#"<!doctype html><body style="margin:0;font:16px/20px sans-serif">
            <div>text <span id=e></span> <span id=after>after</span></div>
            <div>text <span id=d style="padding:0 5px;border:1px solid"></span> <span id=after2>after</span></div></body>"#;
        let dom = Dom::parse_document(html);
        let layout = lay_graphical(html, 800.0, &HashMap::new());
        let rect = |id: &str| layout.boxes[&dom.get_by_id(id).unwrap()];
        let (e, after) = (rect("e"), rect("after"));
        assert_eq!(e.width, 0.0);
        assert_near(e.left, after.left, "empty left");
        assert_near(e.top, after.top, "empty top");
        assert_near(e.height, after.height, "empty height");
        let (d, after2) = (rect("d"), rect("after2"));
        assert_near(d.width, 12.0, "edges");
        assert_near(d.left + 12.0, after2.left, "edged left");
        assert_near(d.top + 1.0, after2.top, "edged top");
        assert_near(d.height, after2.height + 2.0, "edged height");
    }

    #[test]
    fn positioned_inline_boxes_contain_absolutely_positioned_descendants() {
        // CSS 2 §10.1 item 4 / CSS Positioned Layout 3 #absolute-cb: the
        // containing block runs from the padding edges that start the inline
        // box's first fragment to those that end its last (CSS 2 names the
        // padding boxes; Gecko and Blink use them), clamped to an empty
        // extent when the last fragment ends before the first starts. An
        // empty box still has its fragment (CSS 2 §10.8). The static position
        // moves with the box (as in Blink; Gecko leaves its vertical part).
        let html = r#"<!doctype html><body style="margin:0;font:16px/20px sans-serif">
            <style>.ab{position:absolute;width:10px;height:10px}</style>
            <div style="height:40px">aa <span id=p1 style="position:relative;padding:5px 7px;border:3px solid">ab<i id=pa class=ab style="left:0;top:0"></i><i id=pb class=ab style="right:0;bottom:0"></i></span></div>
            <div id=stb style="height:20px">aa <span id=st style="position:relative;left:30px;top:4px">x<i id=sti class=ab></i>y</span></div>
            <div style="height:20px">aa <span>x<span id=stm></span>y</span></div>
            <div style="width:80px"><span id=s1 style="position:relative;padding:0 4px;border:2px solid">one two three four five<span id=end></span><i id=sa class=ab style="left:0;top:0"></i><i id=sb class=ab style="right:0;bottom:0"></i></span></div>
            <div id=sd style="width:100px"><span style="display:inline-block;width:60px;height:10px"></span><span id=sp style="position:relative"><span style="display:inline-block;width:30px;height:10px"></span><span style="display:inline-block;width:20px;height:10px"></span><i id=a7 class=ab style="left:0;top:0;right:0;bottom:0;width:auto;height:auto"></i></span></div>
            <div style="height:20px">text <span id=e style="position:relative"><i id=ei class=ab style="left:10px;top:5px"></i></span> <span id=eref>after</span></div>
            <div style="width:400px;height:100px;text-align:center" id=zone> <span id=h style="position:relative"><i id=hi class=ab style="left:-30px;top:5px"></i></span> </div>
            <div style="margin-top:30px;height:20px">see <span id=tt style="position:relative">hover me<span id=tip style="position:absolute;bottom:100%;left:50%;width:120px;height:16px"></span></span> now</div>
            </body>"#;
        let dom = Dom::parse_document(html);
        let layout = lay_graphical(html, 800.0, &HashMap::new());
        let rect = |id: &str| layout.boxes[&dom.get_by_id(id).unwrap()];
        let (p1, pa, pb) = (rect("p1"), rect("pa"), rect("pb"));
        assert_near(pa.left, p1.left + 3.0, "pa left");
        assert_near(pa.top, p1.top + 3.0, "pa top");
        assert_near(pb.left + 10.0, p1.left + p1.width - 3.0, "pb right");
        assert_near(pb.top + 10.0, p1.top + p1.height - 3.0, "pb bottom");
        assert_near(rect("sti").left, rect("stm").left + 30.0, "static left");
        assert_near(rect("sti").top, rect("stb").top + 4.0, "static top");
        // Split across lines: the first fragment's start, the last's end.
        let (s1, sa, sb, end) = (rect("s1"), rect("sa"), rect("sb"), rect("end"));
        assert!(s1.height > 40.0, "the box must wrap: {s1:?}");
        assert_near(sa.left, 2.0, "split left");
        assert_near(sa.top, s1.top + 2.0, "split top");
        assert_near(sb.left + 10.0, end.left + 4.0, "split right");
        assert_near(sb.top + 10.0, s1.top + s1.height - 2.0, "split bottom");
        let (sp, a7) = (rect("sp"), rect("a7"));
        assert!(sp.height > 30.0, "the box must wrap: {sp:?}");
        assert_eq!((a7.left, a7.width), (60.0, 0.0));
        assert_near(a7.top, sp.top, "clamped top");
        assert_near(a7.height, sp.height, "clamped height");
        // An empty box among text, and alone on a centered line.
        let (e, eref, ei) = (rect("e"), rect("eref"), rect("ei"));
        assert_eq!(e.width, 0.0);
        assert_near(e.left, eref.left, "empty box left");
        assert_near(e.height, eref.height, "empty box content area");
        assert_near(ei.left, e.left + 10.0, "empty cb left");
        assert_near(ei.top, e.top + 5.0, "empty cb top");
        let hi = rect("hi");
        assert_near(hi.left, 170.0, "centered empty cb left");
        assert_near(hi.top, rect("zone").top + 5.0, "centered empty cb top");
        // A tooltip above its relatively positioned anchor text.
        let (tt, tip) = (rect("tt"), rect("tip"));
        assert_near(tip.top + 16.0, tt.top, "tooltip bottom");
        assert_near(tip.left, tt.left + tt.width / 2.0, "tooltip left");
    }

    #[test]
    fn normalize_css_superscripts_rise_without_growing_their_line() {
        // normalize.css sets `sub, sup { position: relative; vertical-align:
        // baseline; line-height: 0 }` with `sup { top: -0.5em }` and
        // `sub { bottom: -0.25em }`: the offsets apply after line layout
        // (CSS 2 §9.4.3), so the line box keeps its height.
        let html = r#"<!doctype html><body style="margin:0;font:16px/20px sans-serif">
            <style>sub,sup{font-size:75%;line-height:0;position:relative;vertical-align:baseline}sup{top:-0.5em}sub{bottom:-0.25em}</style>
            <div id=da>E=mc<sup id=sup>2</sup> H<sub id=sub>2</sub>O</div>
            <div id=db>E=mc<sup id=sup2 style="position:static">2</sup> H<sub id=sub2 style="position:static">2</sub>O</div></body>"#;
        let dom = Dom::parse_document(html);
        let layout = lay_graphical(html, 800.0, &HashMap::new());
        let rect = |id: &str| layout.boxes[&dom.get_by_id(id).unwrap()];
        assert_eq!(rect("da").height, rect("db").height);
        let blocks = rect("db").top - rect("da").top;
        for (id, twin, dy) in [("sup", "sup2", -6.0), ("sub", "sub2", 3.0)] {
            let (a, b) = (rect(id), rect(twin));
            assert_near(a.left, b.left, id);
            assert_near(a.top - (b.top - blocks), dy, id);
        }
        let digits = glyph_origins(&layout, "2");
        assert_eq!(digits.len(), 4);
        assert_near(
            f64::from(digits[2].1 - digits[0].1) - blocks,
            6.0,
            "painted sup",
        );
        assert_near(
            f64::from(digits[3].1 - digits[1].1) - blocks,
            -3.0,
            "painted sub",
        );
    }

    #[test]
    fn abspos_right_bottom_anchor_and_shrink_to_fit() {
        // right/bottom anchoring solves left/top through the §10.3.7/§10.6.4
        // constraint equations — which needs the real shrink-to-fit width
        // (3 cells for "END") to come out at col 37.
        let out = lay(
            r#"<body style="margin:0"><div style="position:relative;width:320px;height:64px">
                <div style="position:absolute;right:0;bottom:0">END</div>
               </div></body>"#,
            80,
        );
        let (r, e) = find(&out, "END");
        assert_eq!(r, 3);
        assert!(
            e.col >= 35,
            "right anchoring accounts for proportional text width"
        );
    }

    #[test]
    fn abspos_all_auto_lands_at_static_position() {
        // §10.3.7/§10.6.4 rule sets with everything auto: the box sits where
        // it would have flowed; being positioned it paints OVER the sibling
        // that flows into the same place.
        let out = lay(
            r#"<body style="margin:0"><p style="margin:0">one</p><div style="position:absolute">abs</div><p style="margin:0">two</p></body>"#,
            80,
        );
        let (r, a) = find(&out, "abs");
        assert_eq!((r, a.col), (1, 0), "static position: after the first <p>");
        assert_eq!(
            row_text(&out.rows[1]),
            "abs",
            "the covered sibling's cells belong to the later-painted abspos box"
        );
    }

    #[test]
    fn abspos_without_positioned_ancestor_uses_the_icb() {
        let out = lay(
            r#"<body style="margin:8px"><div style="position:absolute;left:0;top:0">corner</div><p>content</p></body>"#,
            80,
        );
        let (r, c) = find(&out, "corner");
        assert_eq!(
            (r, c.col),
            (0, 0),
            "§10.1: no positioned ancestor → the initial containing block"
        );
    }

    #[test]
    fn abspos_left_and_right_solve_the_width() {
        // §10.3.7 rule 5: width = cb − left − right; proven through the
        // right-aligned line landing at the solved content edge.
        let out = lay(
            r#"<body style="margin:0"><div style="position:relative;width:320px;height:32px">
                <div style="position:absolute;left:16px;right:16px;text-align:right">end</div>
               </div></body>"#,
            80,
        );
        let (_, e) = find(&out, "end");
        assert!(
            e.col >= 34,
            "right-aligned inside the solved 288px content box"
        );
    }

    #[test]
    fn z_index_orders_overlapping_siblings_not_tree_order() {
        // The z:5 box is FIRST in the document but paints LAST (§9.9).
        let out = lay(
            r#"<body style="margin:0"><div style="position:relative;height:16px">
                <div style="position:absolute;left:0;top:0;z-index:5">BB</div>
                <div style="position:absolute;left:0;top:0;z-index:2">AAAA</div>
               </div></body>"#,
            80,
        );
        assert_eq!(row_text(&out.rows[0]), "BBAA");
    }

    #[test]
    fn empty_overlay_anchor_exposes_its_css_box_without_painting_a_marker() {
        // Reddit's community cards use exactly this shape: an empty anchor is
        // stretched over visible sibling content. The anchor has no text item,
        // but its generated box still participates in CSS point hit testing.
        let out = lay(
            r#"<body style="margin:0"><div style="position:relative;width:160px;height:32px">
               <a href="/r/Fish/" style="position:absolute;inset:0;z-index:1"></a>
               <span>r/Fish</span>
               </div>
               <a href="/r/Fish/">same destination elsewhere</a></body>"#,
            80,
        );
        let (row_idx, title) = find(&out, "r/Fish");
        assert_eq!((row_idx, title.col), (0, 0));
        let surfaces: Vec<_> = out.rows.iter().flat_map(|row| &row.hits).collect();
        assert_eq!(
            surfaces.len(),
            1,
            "the empty anchor contributes one box even when a different painted link has the same URL"
        );
        let surface = surfaces[0];
        assert_eq!(
            (surface.col, surface.width, surface.height),
            (0, 20, 2),
            "the hit surface is the anchor's 160×32px border box"
        );
        let target = &out.rows[0].items[surface.item];
        assert_eq!(target.kind, ItemKind::HitRegion);
        assert!(target.text.is_empty(), "no synthetic glyph is painted");
        assert!(
            crate::layout2::visual_columns(&out.rows[0], &[], 0)
                .iter()
                .all(|(i, ..)| *i != surface.item),
            "the geometry-only item never enters terminal rendering"
        );
        assert!(matches!(
            target.link.as_ref(),
            Some(crate::doc::Link::Http(url)) if url.path() == "/r/Fish/"
        ));
    }

    #[test]
    fn empty_css_box_retains_enclosing_hyperlink_activation() {
        // DOM event dispatch selects the enclosing anchor's activation
        // behavior. CSS UI 4 pointer-events controls which descendant boxes
        // participate; display:contents need not give the anchor its own box.
        for (parent_style, child_style, attr, expected) in [
            ("", "", "", true),
            ("pointer-events:none", "pointer-events:auto", "", true),
            ("pointer-events:none", "", "", false),
            ("", "pointer-events:none", "", false),
            ("", "visibility:hidden", "", false),
            ("", "opacity:0", "", true),
            ("", "", "inert", false),
        ] {
            let out = lay(
                &format!(
                    r#"<body style="margin:0;font:16px/16px sans-serif">
                        <a href="/next" {attr} style="display:contents;{parent_style}">
                          <span style="display:inline-block;width:16px;height:16px;
                                       background:gray;{child_style}"></span>
                        </a></body>"#
                ),
                80,
            );
            let hits = out
                .rows
                .iter()
                .flat_map(|row| row.hits.iter().map(move |hit| &row.items[hit.item]))
                .collect::<Vec<_>>();
            assert_eq!(
                hits.len(),
                usize::from(expected),
                "parent={parent_style}, child={child_style}, attr={attr}"
            );
            for hit in hits {
                assert!(hit.text.is_empty());
                assert_eq!((hit.width, hit.height), (2, 1));
                assert!(
                    matches!(hit.link.as_ref(), Some(crate::doc::Link::Http(url))
                    if url.path() == "/next")
                );
            }
        }
    }

    #[test]
    fn an_empty_div_does_not_become_an_activation_target() {
        let out = lay(
            r#"<body style="margin:0"><div style="position:relative;width:160px;height:32px">
               <div style="position:absolute;inset:0;z-index:1"></div>
               <span>plain card</span>
               </div></body>"#,
            80,
        );
        assert!(
            out.rows.iter().all(|row| row.hits.is_empty()),
            "geometry alone is not interactive semantics"
        );
    }

    #[test]
    fn box_hit_testing_respects_pointer_events_visibility_inert_and_opacity() {
        let cases = [
            ("pointer-events:none", "", false),
            ("visibility:hidden", "", false),
            ("interactivity:inert", "", false),
            ("opacity:0", "", true),
            ("", "inert", false),
        ];
        for (style, attr, expected) in cases {
            let out = lay(
                &format!(
                    r#"<body style="margin:0"><div style="position:relative;width:80px;height:16px">
                       <a href="/go" {attr} style="position:absolute;inset:0;{style}"></a>
                       <span>card</span>
                       </div></body>"#
                ),
                40,
            );
            assert_eq!(
                out.rows.iter().any(|row| !row.hits.is_empty()),
                expected,
                "style={style:?}, attr={attr:?}"
            );
        }
    }

    #[test]
    fn overlapping_empty_anchors_keep_css_paint_order() {
        let out = lay(
            r#"<body style="margin:0"><div style="position:relative;width:80px;height:16px">
               <a href="/top" style="position:absolute;inset:0;z-index:2"></a>
               <a href="/bottom" style="position:absolute;inset:0;z-index:1"></a>
               </div></body>"#,
            40,
        );
        let row = &out.rows[0];
        assert_eq!(row.hits.len(), 2);
        let top = row.hits.iter().max_by_key(|hit| hit.order).unwrap();
        assert!(matches!(
            row.items[top.item].link.as_ref(),
            Some(crate::doc::Link::Http(url)) if url.path() == "/top"
        ));
    }

    #[test]
    fn negative_z_paints_under_in_flow_content() {
        // Appendix E step 3 (negative-z stacking contexts) precedes the
        // in-flow content steps — the page text wins the contested cells.
        let out = lay(
            r#"<body style="margin:0"><div style="position:relative">
                <div style="position:absolute;left:0;top:0;z-index:-1">XXXXXX</div>text</div></body>"#,
            80,
        );
        assert_eq!(row_text(&out.rows[0]), "textXX");
    }

    #[test]
    fn modal_background_covers_the_page_inside_its_rect() {
        // A positioned box with a background is an OPAQUE FILL: the page
        // cells under its rect are erased, its own content paints on top.
        let out = lay(
            r#"<body style="margin:0"><p style="margin:0">underneath content here</p>
               <div style="position:absolute;left:0;top:0;width:80px;height:16px;background:#000">MODAL</div></body>"#,
            80,
        );
        let (r, m) = find(&out, "MODAL");
        assert_eq!((r, m.col), (0, 0));
        let survivors: Vec<&Item> = out.rows[0]
            .items
            .iter()
            .filter(|it| it.text != "MODAL")
            .collect();
        assert_eq!(survivors.len(), 1, "one clipped remainder of the page text");
        assert_eq!(
            (survivors[0].col, survivors[0].text.as_str()),
            (10, " content here"),
            "the page text survives only past the modal's 80px (10-cell) rect"
        );
    }

    #[test]
    fn card_stack_paints_top_card_and_arrows_where_written() {
        // The Twitch-hero shape: stacked cards with backgrounds; only the
        // top card's content shows, the z:3 arrows land at the written
        // insets over it.
        let out = lay(
            r#"<body style="margin:0"><div style="position:relative;width:320px;height:48px">
                <div style="position:absolute;inset:0;background:#111">bottom card text</div>
                <div style="position:absolute;inset:0;background:#222">TOP CARD</div>
                <div style="position:absolute;left:0;top:16px;z-index:3">&lsaquo;</div>
                <div style="position:absolute;right:0;top:16px;z-index:3">&rsaquo;</div>
               </div></body>"#,
            80,
        );
        assert!(
            !out.rows
                .iter()
                .flat_map(|r| &r.items)
                .any(|i| i.text.contains("bottom")),
            "the lower card is fully covered by the top card's opaque fill"
        );
        let (rt, t) = find(&out, "TOP CARD");
        assert_eq!((rt, t.col), (0, 0));
        let (rl, l) = find(&out, "‹");
        assert_eq!((rl, l.col), (1, 0));
        let (rr, r) = find(&out, "›");
        assert_eq!((rr, r.col), (1, 39), "right:0 → 320−8px = col 39");
    }

    #[test]
    fn fixed_rails_pin_into_the_fixed_layer() {
        // The Mastodon shape: two fixed side rails leave the document flow
        // entirely and pin at their viewport positions.
        let out = lay(
            r#"<body style="margin:0">
               <div style="position:fixed;left:0;top:0;width:80px">LEFT RAIL</div>
               <div style="position:fixed;right:0;top:0;width:80px">RIGHT</div>
               <p style="margin:0">main content</p></body>"#,
            80,
        );
        let (r, m) = find(&out, "main content");
        assert_eq!((r, m.col), (0, 0), "fixed boxes take no flow space");
        assert_eq!(out.fixed.len(), 2);
        let left = &out.fixed[0];
        assert_eq!((left.col, left.row), (0, 0));
        assert!(left.rows[0].items.iter().any(|i| i.text == "LEFT RAIL"));
        let right = &out.fixed[1];
        assert_eq!(
            (right.col, right.row),
            (70, 0),
            "right:0 at 640px viewport → 560px = col 70"
        );
        assert!(right.rows[0].items.iter().any(|i| i.text == "RIGHT"));
    }

    #[test]
    fn viewport_fixed_backdrop_is_marked_below_document() {
        let out = lay(
            r#"<body style="margin:0">
               <div style="position:fixed;top:0;right:0;bottom:0;left:0;background:#123">
                 <img src="backdrop.png" alt="backdrop">
               </div>
               <div style="position:relative">main content</div></body>"#,
            80,
        );
        assert_eq!(out.fixed.len(), 1);
        assert!(
            out.fixed[0].under_document,
            "a non-interactive viewport backdrop remains pinned but cannot cover later content"
        );
    }

    #[test]
    fn fixed_zero_context_before_positioned_sibling_is_composited_under_document() {
        // The fixed shell is still viewport-pinned, but its z:0 stacking
        // context precedes the later z:0 dialog in Appendix E step 8. The
        // terminal keeps the shell in a pinned buffer while compositing that
        // buffer before the document rows, so the dialog remains visible and
        // hit-testable.
        let out = lay(
            r#"<body style="margin:0">
               <div style="position:fixed;inset:0;z-index:0;background:#111">
                 <a href="/inside">page</a>
               </div>
               <div style="position:relative;z-index:0;width:160px;height:80px;background:#eee">
                 <button>Allow</button>
               </div></body>"#,
            80,
        );
        assert_eq!(out.fixed.len(), 1);
        assert!(
            out.fixed[0].under_document,
            "a fixed z:0 shell before a later z:0 sibling follows tree order"
        );
        let text = out
            .rows
            .iter()
            .flat_map(|row| row.items.iter())
            .map(|item| item.text.as_str())
            .collect::<String>();
        assert!(
            text.contains("Allow"),
            "later dialog remains in document rows"
        );
    }

    #[test]
    fn fixed_bottom_anchors_to_the_viewport() {
        let out = lay(
            r#"<body style="margin:0"><div style="position:fixed;left:0;bottom:0">status bar</div></body>"#,
            80,
        );
        assert_eq!(out.fixed.len(), 1);
        assert_eq!(
            out.fixed[0].row, 23,
            "bottom:0 at a 24-row viewport → 384−16px = row 23"
        );
    }

    #[test]
    fn fixed_inside_transformed_ancestor_stays_in_the_document() {
        // css-transforms-1 §3: a transformed ancestor is the containing
        // block for fixed descendants — the box positions against IT and
        // scrolls with the page instead of pinning.
        let out = lay(
            r#"<body style="margin:0"><div style="transform:translateX(0px);height:32px">
                <div style="position:fixed;left:16px;top:16px">inner</div>
               </div></body>"#,
            80,
        );
        assert!(out.fixed.is_empty(), "not pinned");
        let (r, i) = find(&out, "inner");
        assert_eq!((r, i.col), (1, 2));
    }

    #[test]
    fn transform_translate_offsets_paint_not_flow() {
        let out = lay(
            r#"<body style="margin:0"><div style="transform:translate(16px, 32px)">moved</div><p style="margin:0">after</p></body>"#,
            80,
        );
        let (rm, m) = find(&out, "moved");
        assert_eq!((rm, m.col), (2, 2));
        let (ra, _) = find(&out, "after");
        assert_eq!(ra, 1, "surrounding flow is unaffected (transforms-1 §3)");
    }

    #[test]
    fn transform_translate_accepts_nested_calc_length() {
        // CSS Transforms 1 #two-d-transform-functions accepts a
        // <length-percentage>; CSS Values 4 #calc-func makes calc() valid in
        // that position. Steam's >=1400px carousel uses this exact shape to
        // move its half-transparent previous/next slides out of the focus
        // slot: translateX(calc(-756px - 40px)).
        let html = r#"<body style="margin:0">
            <div id="slide" style="position:absolute;left:800px;top:0;
                 width:756px;height:100px;opacity:.5;
                 transform:translateX(calc(-756px - 40px))">previous</div>
            </body>"#;
        let (dom, boxes) = measure(html, 200, 20);
        let slide = rect(&dom, &boxes, "slide");
        assert_eq!(slide.left, 4.0, "nested calc() translation must be applied");

        let graphical = lay_graphical(html, 1600.0, &HashMap::new());
        let (x, _, _) = graphical_text(&graphical, "previous");
        assert!((x - 4.0).abs() < 0.01, "desktop translation: {x}");
    }

    #[test]
    fn translate_property_percentage_of_own_border_box() {
        let out = lay(
            r#"<body style="margin:0"><div style="width:160px;translate:100%">x</div></body>"#,
            80,
        );
        let (_, x) = find(&out, "x");
        assert_eq!(x.col, 20, "100% of the box's own 160px = 20 cols");
    }

    #[test]
    fn sticky_rests_at_flow_position_and_hosts_abspos() {
        // css-position-3 §3.4: sticky offsets are scroll-driven — zero at
        // the initial position — and a sticky box is positioned, so it IS a
        // containing block for abspos descendants.
        let out = lay(
            r#"<body style="margin:0"><div style="position:sticky;top:0;height:32px">header
                <div style="position:absolute;right:0;top:16px">A</div>
               </div><p style="margin:0">body text</p></body>"#,
            80,
        );
        let (rh, h) = find(&out, "header");
        assert_eq!((rh, h.col), (0, 0), "no offset at rest");
        let (ra, a) = find(&out, "A");
        assert_eq!((ra, a.col), (1, 79), "right:0 of the sticky box's 640px");
        let (rb, _) = find(&out, "body text");
        assert_eq!(rb, 2);
    }

    #[test]
    fn opacity_zero_abspos_group_does_not_erase_terminal_content() {
        let out = lay(
            r#"<body style="margin:0"><p style="margin:0">cap</p><div id="transparent" style="opacity:0;position:absolute;left:0;top:0;width:80px;height:32px;background:red"><div style="background:blue">ghost</div></div></body>"#,
            80,
        );
        assert!(
            !out.rows
                .iter()
                .flat_map(|r| &r.items)
                .any(|i| i.text.contains("ghost")),
            "a paint-suppressed out-of-flow box emits no cells at all"
        );
        assert_eq!(out.rows.iter().filter(|r| !r.items.is_empty()).count(), 1);
        assert_eq!(
            row_text(&out.rows[0]),
            "cap",
            "transparent descendants must not erase underlying paint"
        );
    }

    #[test]
    fn offscreen_positioned_boxes_clip_without_losing_visible_descendants() {
        // CSS Position 3 #insets: negative insets place boxes outside the
        // viewport without removing their descendants from layout. Painting
        // clips the unreachable content instead of moving it to row/column 0.
        let html = r#"<style>body{margin:0;font:16px/16px monospace}</style>
            <div>Main</div>
            <div style="position:absolute;left:-9999px;top:0;width:100px;height:16px;background:red">
                OFFLEFT<span style="position:absolute;left:10015px;top:16px">Visible</span>
            </div>
            <div style="position:absolute;left:0;top:-9999px">OFFTOP</div>
            <div style="position:fixed;left:-9999px;top:0">OFFFIXED</div>"#;
        let out = lay(html, 80);
        let (row, main) = find(&out, "Main");
        assert_eq!((row, main.col), (0, 0));
        let (row, child) = find(&out, "Visible");
        assert_eq!((row, child.col), (1, 2));
        for text in ["OFFLEFT", "OFFTOP", "OFFFIXED"] {
            assert!(absent(&out, text), "offscreen text leaked: {text}");
        }
        assert!(
            out.fixed.is_empty(),
            "offscreen fixed text must not move into the viewport: {:?}",
            out.fixed
        );
        let graphical = lay_graphical(html, 640.0, &HashMap::new());
        let (x, _, _) = graphical_text(&graphical, "Visible");
        assert_eq!(x, 16.0, "desktop keeps the visible descendant too");
    }

    #[test]
    fn offscreen_fixed_boxes_clip_at_viewport_edges() {
        let out = lay(
            r#"<style>body{margin:0;font:16px/16px monospace}</style>
            <div style="position:fixed;left:-9999px;top:0;width:100px">
                OFFLEFT<span style="position:absolute;left:10015px;top:16px">Child</span>
            </div>
            <div style="position:fixed;left:0;top:-9999px">OFFTOP</div>
            <div style="position:fixed;left:0;top:9999px">OFFBOTTOM</div>
            <div style="position:fixed;left:9999px;top:0">OFFRIGHT</div>
            <div style="position:fixed;left:-16px;top:48px;white-space:pre">XXEdge</div>
            <div style="position:fixed;left:80px;top:-16px">
                <div>Above</div><div>Below</div>
            </div>"#,
            80,
        );
        let painted: Vec<_> = out
            .fixed
            .iter()
            .flat_map(|fixed| {
                fixed.rows.iter().enumerate().flat_map(move |(row, line)| {
                    line.items.iter().map(move |item| {
                        (
                            usize::from(fixed.row) + row,
                            fixed.col + item.col,
                            item.text.as_str(),
                        )
                    })
                })
            })
            .collect();
        assert_eq!(painted.len(), 3, "{painted:?}");
        for expected in [(1, 2, "Child"), (3, 0, "Edge"), (0, 10, "Below")] {
            assert!(painted.contains(&expected), "{expected:?}: {painted:?}");
        }
        assert!(out.fixed.iter().all(|fixed| fixed.rows.len() <= 24));
    }

    #[test]
    fn visibility_hidden_abspos_keeps_ghost_geometry() {
        let out = lay(
            r#"<body style="margin:0"><div style="position:absolute;left:0;top:16px;visibility:hidden">ghost</div><p style="margin:0">real</p></body>"#,
            80,
        );
        let (rr, real) = find(&out, "real");
        assert_eq!((rr, real.col), (0, 0));
        let (rg, g) = find(&out, "ghost");
        assert_eq!((rg, g.col), (1, 0), "visibility keeps the box");
        assert!(g.invisible, "…but paints it blank");
    }

    #[test]
    fn inline_abspos_takes_the_pen_static_position() {
        // §10.3.7: the hypothetical box of an inline-level abspos element
        // sits at the pen; painted in step 8 it covers the following text.
        let out = lay(
            r#"<body style="margin:0"><p style="margin:0">before<span style="position:absolute">tip</span>rest</p></body>"#,
            80,
        );
        let (r, t) = find(&out, "tip");
        assert_eq!((r, t.col), (0, 6));
        assert_eq!(row_text(&out.rows[0]), "beforetipt");
    }

    #[test]
    fn three_row_areas_via_stylesheet_keep_their_rows() {
        // The regression that hid behind two-row templates: a named area's
        // half-open end track must NOT gain an extra spanned row (the
        // footer landed on nav's row). Stylesheet-driven, like real pages.
        let out = lay(
            r#"<html><head><style>
              .page { display: grid; grid-template-columns: 160px 1fr;
                      grid-template-areas: "head head" "nav main" "foot foot"; }
              .h { grid-area: head; } .n { grid-area: nav; }
              .m { grid-area: main; } .f { grid-area: foot; }
            </style></head><body style="margin:0"><div class="page">
              <div class="h">HEADER</div><div class="n">NAV</div>
              <div class="m">MAINAREA</div><div class="f">FOOTER</div>
            </div></body></html>"#,
            80,
        );
        let (rh, h) = find(&out, "HEADER");
        assert_eq!((rh, h.col), (0, 0));
        let (rn, n) = find(&out, "NAV");
        assert_eq!((rn, n.col), (1, 0));
        let (rm, m) = find(&out, "MAINAREA");
        assert_eq!((rm, m.col), (1, 20));
        let (rf, f) = find(&out, "FOOTER");
        assert_eq!((rf, f.col), (2, 0), "foot spans exactly its own row");
    }

    // ---- P5a: overflow clipping (CSS Overflow L3 §2/§3) ----
    // A non-`visible` overflow value clips content to the padding box. Since
    // the engine computes real used heights, a definite-height overflow box
    // simply occupies its height and the compositor drops the overflowing
    // cells — no buffer/window (that is P5b scrolling).

    #[test]
    fn sr_only_box_clips_its_label_to_nothing() {
        // The visually-hidden idiom: a sub-cell box with overflow:hidden. Its
        // clip (the padding box) rounds to under a cell, so the overflowing
        // label paints NOTHING — a browser shows a ~1px speck; we faithfully
        // render nothing rather than a stray glyph. GEOMETRIC, not a heuristic.
        let out = lay(
            r#"<body style="margin:0"><div style="width:1px;height:1px;overflow:hidden">label</div><p style="margin:0">real</p></body>"#,
            20,
        );
        assert!(absent(&out, "label"), "sr-only label clips to nothing");
        assert_eq!(
            find(&out, "real").0,
            0,
            "the sub-cell box reserves no rows either"
        );
    }

    #[test]
    fn overflow_clip_keeps_a_mostly_visible_negative_margin_text_row() {
        // The clip begins 5px into the 16px glyph row. A graphical UA shows
        // most of the line; the cell paint boundary must not discard it merely
        // because the two independently snapped edges straddle a row boundary.
        let out = lay(
            r#"<body style="margin:0"><div style="height:9px"></div><div style="overflow:hidden"><p style="margin:-5px 0 0">mostly visible</p></div></body>"#,
            40,
        );
        assert!(
            !absent(&out, "mostly visible"),
            "11/16px of the glyph row remains inside the CSS clip"
        );
    }

    #[test]
    fn overflow_hidden_clips_content_below_the_box() {
        // A 2-row (32px) overflow:hidden box holding four 1-row lines: the two
        // lines past the box are clipped, and following content is NOT
        // overlapped by them (the whole reason clipping is load-bearing here).
        let out = lay(
            r#"<body style="margin:0"><div style="height:32px;overflow:hidden;margin:0"><p style="margin:0">L1</p><p style="margin:0">L2</p><p style="margin:0">L3</p><p style="margin:0">L4</p></div><p style="margin:0">after</p></body>"#,
            20,
        );
        assert_eq!(find(&out, "L1").0, 0);
        assert_eq!(find(&out, "L2").0, 1);
        assert!(absent(&out, "L3"), "third line is clipped below the box");
        assert!(absent(&out, "L4"), "fourth line is clipped below the box");
        assert_eq!(
            find(&out, "after").0,
            2,
            "following content follows the box, not the clipped overflow"
        );
    }

    #[test]
    fn oversized_clipped_abspos_does_not_inflate_document_height() {
        // The element-resize-detector sensor idiom (Twitch's front page, many
        // React apps): a huge (100000px) position:absolute sizing probe lives
        // inside an overflow:hidden container. A browser CLIPS it, so it adds
        // NOTHING to the document's scrollable overflow (CSS Overflow L3 §3.2).
        // Without clip-aware scrollable extent the whole page became a ~6250-row
        // blank scroll below one screen of content.
        let out = lay(
            r#"<body style="margin:0"><p style="margin:0">head</p><div style="position:relative;height:16px;margin:0"><div style="position:absolute;top:0;right:0;bottom:0;left:0;overflow:hidden;visibility:hidden"><div style="position:absolute;top:0;left:0;width:100000px;height:100000px"></div></div></div><p style="margin:0">foot</p></body>"#,
            40,
        );
        assert_eq!(find(&out, "head").0, 0);
        assert_eq!(
            find(&out, "foot").0,
            2,
            "footer follows the detector, not the clipped 100000px probe"
        );
        assert!(
            out.rows.len() < 10,
            "the clipped probe must not inflate the document height (got {} rows)",
            out.rows.len()
        );
    }

    #[test]
    fn overflow_visible_does_not_clip() {
        // The control: the same box with overflow:visible keeps all four lines
        // painting past its 2-row height (only `visible` doesn't clip).
        let out = lay(
            r#"<body style="margin:0"><div style="height:32px;overflow:visible;margin:0"><p style="margin:0">L1</p><p style="margin:0">L2</p><p style="margin:0">L3</p><p style="margin:0">L4</p></div></body>"#,
            20,
        );
        assert_eq!(find(&out, "L3").0, 2);
        assert_eq!(find(&out, "L4").0, 3);
    }

    #[test]
    fn overflow_hidden_truncates_a_wide_line() {
        // Horizontal clipping is resolved from canonical shaped clusters,
        // before the 64px box becomes terminal cells. The terminal lays text
        // out in its cell font, so exactly eight 8px glyph cells fit; the
        // ninth is clipped, not squeezed in.
        let out = lay(
            r#"<body style="margin:0"><div style="width:64px;overflow:hidden;white-space:nowrap;margin:0">abcdefghijklmnop</div></body>"#,
            40,
        );
        assert_eq!(row_text(&out.rows[0]), "abcdefgh");
    }

    #[test]
    fn overflow_hidden_keeps_text_in_an_intersected_terminal_cell() {
        // CSS Overflow 3 §3.1 clips overflow:hidden content at the padding
        // box, while §5.1 permits a character to be only partially rendered at
        // a clip edge. A 59px box reaches 3px into the eighth 8px terminal
        // cell; rounding that edge down made Steam's "Palworld" become
        // "Palworl" in terminal TRust even though the graphical text fit.
        let out = lay(
            r#"<body style="margin:0"><div style="width:59px;overflow:hidden;white-space:nowrap">Palworld</div></body>"#,
            20,
        );
        assert_eq!(row_text(&out.rows[0]), "Palworld");
    }

    #[test]
    fn overflow_hidden_preserves_a_fitting_word_at_a_fractional_internal_edge() {
        // The same case inside a page: the box starts half a terminal cell
        // in, so its right edge falls at 8.5 cells while the word fills its
        // eight cells exactly. The hidden line has no vertical reflow room,
        // so the intersected edge cell must be retained.
        let out = lay(
            r#"<body style="margin:0"><div style="margin-left:4px;width:64px;font-size:12px;overflow:hidden;white-space:nowrap">Palworld</div></body>"#,
            20,
        );
        assert!(row_text(&out.rows[0]).contains("Palworld"));
    }

    #[test]
    fn absolute_child_escapes_an_in_flow_overflow_hidden_ancestor() {
        // The abspos box's containing block is the positioned <body>, NOT the
        // in-flow overflow:hidden div between them — so that div does NOT clip
        // it (CSS Overflow L3 §3: a positioned box is clipped by its CB's clip
        // chain, which the CB-aware resolve_oof walk threads). It paints far
        // below the 1-row clip box's bottom.
        let out = lay(
            r#"<body style="margin:0;position:relative;height:200px"><div style="height:16px;overflow:hidden;margin:0"><span style="position:absolute;left:0;top:48px">escapee</span></div></body>"#,
            20,
        );
        assert_eq!(
            find(&out, "escapee").0,
            3,
            "abspos escapes the in-flow clip and paints at its CB offset (top:48px = row 3)"
        );
    }

    #[test]
    fn absolute_child_is_clipped_by_its_containing_block() {
        // Here the overflow:hidden box IS the abspos containing block
        // (position:relative), so its clip DOES apply — the child positioned
        // past the box bottom is clipped away.
        let out = lay(
            r#"<body style="margin:0"><div style="position:relative;height:16px;overflow:hidden;margin:0"><span style="position:absolute;left:0;top:48px">gone</span></div><p style="margin:0">after</p></body>"#,
            20,
        );
        assert!(
            absent(&out, "gone"),
            "abspos clipped by its own CB's overflow"
        );
        assert_eq!(find(&out, "after").0, 1, "the clip box is 1 row tall");
    }

    // ---- P5b: vertical scroll regions (CSS Overflow L3 §2/§3, CSSOM View) ----
    // A definite-height overflow-y:auto|scroll box whose content overflows is a
    // scroll container: its content goes into a separate buffer (scrollHeight),
    // the doc reserves a blank band of its clientHeight, and the renderer
    // windows the buffer over the band.

    #[test]
    fn overflow_y_auto_with_overflow_becomes_a_scroll_region() {
        let out = lay(
            r#"<body style="margin:0"><p style="margin:0">TOP</p><div style="height:48px;overflow-y:auto;margin:0"><p style="margin:0">R1</p><p style="margin:0">R2</p><p style="margin:0">R3</p><p style="margin:0">R4</p><p style="margin:0">R5</p><p style="margin:0">R6</p></div><p style="margin:0">BOTTOM</p></body>"#,
            20,
        );
        assert_eq!(out.regions.len(), 1, "one scroll region");
        let r = &out.regions[0];
        assert_eq!(r.height, 3, "clientHeight = 48px = 3 rows");
        assert!(
            r.buffer.len() >= 6,
            "six proportional line boxes survive terminal row quantization"
        );
        assert_eq!(r.voffset, 0, "scroll origin is the top (CSSOM View)");
        assert_eq!((r.start_row, r.left, r.width), (1, 0, 20), "band geometry");
        assert!(
            r.buffer
                .iter()
                .any(|row| row.items.iter().any(|i| i.text.contains("R6"))),
            "the buffer holds the full scrollable content"
        );
        assert!(
            absent(&out, "R4"),
            "region content is buffered, not in main rows"
        );
        assert_eq!(find(&out, "TOP").0, 0);
        assert_eq!(
            find(&out, "BOTTOM").0,
            4,
            "content below follows the 3-row band, not the 6-row content"
        );
    }

    #[test]
    fn overflow_y_auto_that_fits_is_not_a_region() {
        let out = lay(
            r#"<body style="margin:0"><div style="height:48px;overflow-y:auto;margin:0"><p style="margin:0">A</p><p style="margin:0">B</p></div><p style="margin:0">after</p></body>"#,
            20,
        );
        assert!(
            out.regions.is_empty(),
            "content fits (2 rows < 3): no region"
        );
        assert_eq!(find(&out, "A").0, 0);
        assert_eq!(find(&out, "B").0, 1);
        assert_eq!(
            find(&out, "after").0,
            3,
            "the definite-height box still reserves its 3 rows"
        );
    }

    #[test]
    fn implicit_auto_overflow_keeps_the_terminal_scroll_buffer() {
        // CSS Overflow 3 #overflow-control (CSSWG 81c27f686901): hidden
        // on x makes the initial visible y compute to auto, including when
        // hidden comes from a custom property. The outer clip must not erase
        // the nested scrollport's content before its buffer is extracted.
        let lines = (0..40)
            .map(|i| format!("<p style='margin:0'>ROW{i:02}</p>"))
            .collect::<String>();
        for overflow in ["overflow-x:hidden", "--ox:hidden;overflow-x:var(--ox)"] {
            let out = lay(
                &format!(
                    "<html style='overflow:hidden'><body style='margin:0'><main style='height:96px;overflow:hidden'><div style='height:96px;{overflow}'>{lines}</div></main></body></html>"
                ),
                30,
            );
            assert_eq!(out.regions.len(), 1, "{overflow}");
            let region = &out.regions[0];
            assert!(region.principal);
            assert!(region.buffer.len() > usize::from(region.height));
            assert!(
                region
                    .buffer
                    .iter()
                    .flat_map(|row| &row.items)
                    .any(|item| item.text.contains("ROW39")),
                "{overflow}"
            );
        }
    }

    #[test]
    fn main_scrollport_wrapper_with_header_is_the_terminal_page_scroller() {
        let lines = (0..40)
            .map(|i| format!("<p style='margin:0'>ROW{i:02}</p>"))
            .collect::<String>();
        let out = lay(
            &format!(
                "<html style='overflow:hidden'><body style='margin:0'><div style='height:112px;overflow:hidden'><header style='height:16px'>Navigation</header><div style='height:96px;overflow-x:hidden'><main>{lines}</main></div></div></body></html>"
            ),
            30,
        );
        assert_eq!(out.regions.len(), 1);
        assert!(out.regions[0].principal);
        assert!(out.regions[0].buffer.len() >= 40);
    }

    #[test]
    fn an_overflow_auto_box_becomes_a_region_even_under_a_locked_viewport() {
        // CSS Overflow L3 §2 makes `overflow:auto|scroll` a scroll container, so
        // the box's content rides its OWN buffer, never the flat document rows —
        // that stays true here. But when the viewport is block-LOCKED
        // (`html{overflow:hidden}`, §3.1) and this is the sole content spine of
        // the shell (`<body><div overflow:auto>`), the region is the PAGE'S own
        // scroller: the terminal presents it as "the page" (main scrollbar +
        // page keys drive it), so it is flagged `principal`.
        let out = lay(
            r#"<html style="overflow:hidden"><body style="margin:0"><div style="height:48px;overflow-y:auto;margin:0"><p style="margin:0">P1</p><p style="margin:0">P2</p><p style="margin:0">P3</p><p style="margin:0">P4</p><p style="margin:0">P5</p><p style="margin:0">P6</p></div></body></html>"#,
            20,
        );
        assert_eq!(
            out.regions.len(),
            1,
            "the overflow:auto box is its own bounded region regardless of the locked viewport"
        );
        let r = &out.regions[0];
        assert!(
            r.principal,
            "the sole scroller under a locked viewport is the principal (page) region"
        );
        assert!(
            r.buffer.len() >= 6,
            "all six proportional line boxes ride the region's own scrollable buffer"
        );
        assert!(
            r.buffer[0].items.iter().any(|i| i.text.contains("P1")),
            "the region's own buffer holds its content"
        );
        assert!(
            r.buffer
                .iter()
                .any(|row| row.items.iter().any(|i| i.text.contains("P6"))),
            "the buffer holds the full scrollable content, including what overflows the 3-row band"
        );
        assert!(
            absent(&out, "P1") && absent(&out, "P6"),
            "none of it flows into the flat document rows"
        );
    }

    #[test]
    fn overflow_auto_stays_bounded_inside_a_definite_height_overflow_hidden_shell() {
        // Twitch's front page shape: a locked-viewport app shell wraps an
        // `overflow:auto` panel in a definite-height `<main>{overflow:hidden}`
        // sized to the viewport. That inner panel stays a bounded region (its
        // content rides its own buffer, never the flat document), AND — because
        // the viewport is block-locked (§3.1) and the panel is the dominant
        // `<main>` content — it is the PRINCIPAL region: the terminal scrolls it
        // as "the page" (main scrollbar + PgUp/PgDn), user-locked across live
        // re-renders. This is what the reader means by "the main scroll".
        let mut lines = String::new();
        for i in 0..40 {
            lines += &format!(r#"<p style="margin:0">P{i:02}</p>"#);
        }
        let out = lay(
            &format!(
                r#"<html style="height:100%;overflow:hidden"><body style="height:100%;margin:0"><main style="height:100%;overflow:hidden;margin:0"><div style="height:100%;overflow-y:auto;margin:0">{lines}</div></main></body></html>"#
            ),
            20,
        );
        assert_eq!(
            out.regions.len(),
            1,
            "the overflow:auto panel is a bounded region"
        );
        let r = &out.regions[0];
        assert!(
            r.principal,
            "the <main> scroller under a locked viewport is the principal (page) region"
        );
        let content_items = r
            .buffer
            .iter()
            .flat_map(|row| &row.items)
            .filter(|item| item.text.starts_with('P'))
            .count();
        assert_eq!(content_items, 40, "the region buffer retains all 40 lines");
        assert!(
            r.buffer[0].items.iter().any(|i| i.text.contains("P00")),
            "the region's own buffer holds its content"
        );
        assert!(
            r.buffer
                .iter()
                .any(|row| row.items.iter().any(|i| i.text.contains("P39"))),
            "the buffer holds the tail too, even though it overflows the shell's viewport-sized band"
        );
        assert!(
            absent(&out, "P00") && absent(&out, "P39"),
            "content stays confined to the region's own buffer, not flowing past the shell into the document"
        );
    }

    #[test]
    fn locked_viewport_sibling_panels_stay_bounded_regions() {
        // A locked viewport (`html{overflow:hidden}` — e.g. a modal scroll-lock)
        // over a landmark-LESS document with MULTIPLE scroll panels that are
        // SIBLINGS (two columns of a flex row) must NOT make them all the
        // "principal scroller": each is one panel among many, so each is a
        // bounded inner region and its overflow can't leak into the other
        // (the humantooth.neocities.org bug — panels overwriting each other).
        let mut a = String::from("A0 ");
        for i in 1..30 {
            a += &format!("A{i}<br>");
        }
        let mut b = String::from("B0 ");
        for i in 1..30 {
            b += &format!("B{i}<br>");
        }
        let out = lay(
            &format!(
                r#"<html style="overflow:hidden"><body style="margin:0"><div style="display:flex">
<div style="flex-grow:1;height:64px;overflow-y:scroll">{a}</div>
<div style="flex-grow:1;height:64px;overflow-y:scroll">{b}</div>
</div></body></html>"#
            ),
            60,
        );
        assert_eq!(
            out.regions.len(),
            2,
            "both sibling panels are bounded regions, neither is the principal scroller"
        );
        assert!(
            out.regions.iter().all(|r| !r.principal),
            "neither column of a two-panel flex row is the page's principal scroller (each has a rendered sibling — not the sole app-shell spine)"
        );
        // Neither panel's overflowing tail leaks into the flat document rows.
        assert!(
            absent(&out, "A29") && absent(&out, "B29"),
            "each panel clips its overflow into its own buffer, not the doc"
        );
        // Each region's buffer holds ITS OWN content only (no cross-leak).
        for r in &out.regions {
            let has_a = r
                .buffer
                .iter()
                .any(|row| row.items.iter().any(|i| i.text.contains("A29")));
            let has_b = r
                .buffer
                .iter()
                .any(|row| row.items.iter().any(|i| i.text.contains("B29")));
            assert!(has_a ^ has_b, "a region holds exactly one panel's content");
        }
    }

    #[test]
    fn stretched_auto_height_flex_item_relays_for_a_nested_scroll_region() {
        // Twitch's front-page shape: a definite-height flex ROW
        // (`overflow:hidden`, locking the app shell to one screen) holds a
        // side-nav column whose OWN wrapper declares NO height at all —
        // `height:auto`, stretched to the row's cross size by the default
        // `align-items:stretch` — and INSIDE that, `.side-nav{height:100%}` →
        // `.scrollable{height:100%;overflow:auto}` must resolve against that
        // STRETCHED size. Two bugs used to defeat this: (1) stretch only
        // patched the item's own reported height post-hoc instead of
        // re-laying its subtree at the new definite height, so every
        // percentage-height descendant still saw an indefinite containing
        // block and just flowed at its full natural size; (2) even once (1)
        // was fixed, the ancestor flex row's `overflow:hidden` clip baked
        // into every descendant fragment tree-wide, capping the scrollable
        // panel's OWN overflow test at the ancestor's bound before its
        // internal overflow was ever measured. Together they made the
        // sidebar's tall content flow in place instead of becoming its own
        // scroll region — the reported bug: "Live Channels" scrolled away
        // with the rest of the page instead of staying put.
        let mut rows = String::new();
        for i in 0..40 {
            rows += &format!(r#"<div>row{i}</div>"#);
        }
        let out = lay(
            &format!(
                r#"<html style="height:100%"><body style="margin:0;height:100%">
<div style="display:flex;height:100%;overflow:hidden">
  <div><div class="side-nav" style="height:100%;width:10ch">
    <div class="scrollable" style="height:100%;overflow:auto">{rows}</div>
  </div></div>
  <div style="flex-grow:1">main</div>
</div></body></html>"#
            ),
            40,
        );
        assert_eq!(
            out.regions.len(),
            1,
            "the tall sidebar content becomes its own bounded scroll region"
        );
        assert!(
            absent(&out, "row39"),
            "the sidebar's overflow doesn't flow into the flat document rows"
        );
        let content_items = out.regions[0]
            .buffer
            .iter()
            .flat_map(|row| &row.items)
            .filter(|item| item.text.starts_with("row"))
            .count();
        assert_eq!(
            content_items, 40,
            "the region's own buffer holds every line, scrollable internally"
        );
    }

    #[test]
    fn min_height_flex_column_grows_flex_child_to_fill() {
        // The full-height app-shell shape (chatgpt.com's composer column, and
        // every `min-h-screen`/`min-h-full` layout): a definite-height block
        // holds a `flex-direction:column` container whose height comes ONLY from
        // `min-height:100%` (NOT an explicit `height`), wrapping a `flex:1` child
        // that bottom-anchors a footer with `margin-top:auto`. The flex child
        // must GROW to fill the min-height so the footer reaches the bottom.
        // Before the fix `def_ch` carried only an explicit height, so grow
        // distributed against content height (no free space): the footer sat
        // right under the header and the lower two-thirds of the shell stayed
        // blank.
        let out = lay(
            r#"<body style="margin:0">
<div style="height:320px">
  <div style="display:flex;flex-direction:column;min-height:100%">
    <div style="display:flex;flex:1;flex-direction:column">
      <div>HEADER</div>
      <div style="margin-top:auto">FOOTER</div>
    </div>
  </div>
</div></body>"#,
            20,
        );
        let (r_header, _) = find(&out, "HEADER");
        let (r_footer, _) = find(&out, "FOOTER");
        assert_eq!(r_header, 0, "header at the top of the filled column");
        // 320px shell = 20 rows; the flex:1 child fills it and margin-top:auto
        // drops the footer to the last row (304px → row 19).
        assert_eq!(
            r_footer, 19,
            "flex:1 fills the min-height column so margin-top:auto reaches the bottom"
        );
    }

    #[test]
    fn shrunk_flex_column_item_relays_for_a_nested_scroll_region() {
        // Twitch's real front-page shape (the live-session bug this models):
        // a definite-height flex COLUMN holds an undismissed cookie-consent
        // banner (`flex-shrink:0`, tall natural content) ABOVE the row that
        // carries the side-nav + main content (`height:100%`, default
        // flex-shrink:1). The banner's own content oversubscribes the
        // column, so §9.7 shrinks the row's USED main size to a fraction of
        // its 100% basis (19 rows of banner in a 24-row viewport, sole
        // shrinkable sibling ⇒ the row lands at exactly 5 rows) — CSS
        // Flexbox §9.4 step 1 ("determine the hypothetical cross size ... by
        // performing layout ... with the used main size") requires the row's
        // subtree to be laid out AGAIN at that resolved size. Before the fix,
        // only the row's own reported height was patched post-hoc; its
        // `overflow:auto` descendant still saw the stale, pre-shrink height
        // and reserved a 24-row band instead of 5 — the reported bug: the
        // sidebar rendered as if nothing above it had taken any space.
        let mut banner_lines = String::new();
        for i in 0..19 {
            banner_lines += &format!("<div>consent line {i}</div>");
        }
        let mut rows = String::new();
        for i in 0..40 {
            rows += &format!(r#"<div>row{i}</div>"#);
        }
        let out = lay(
            &format!(
                r#"<html style="height:100%"><body style="margin:0;height:100%">
<div style="display:flex;flex-direction:column;height:100%;overflow:hidden">
  <div style="flex-shrink:0">{banner_lines}</div>
  <div style="display:flex;height:100%;overflow:hidden">
    <div><div class="side-nav" style="height:100%;width:10ch">
      <div class="scrollable" style="height:100%;overflow:auto">{rows}</div>
    </div></div>
    <div style="flex-grow:1">main</div>
  </div>
</div></body></html>"#
            ),
            40,
        );
        assert_eq!(
            out.regions.len(),
            1,
            "the sidebar becomes its own bounded scroll region even though the column was shrunk"
        );
        assert!(
            (1..24).contains(&out.regions[0].height),
            "the region uses the actual post-shrink size, not the stale 24-row basis"
        );
        assert!(
            absent(&out, "row39"),
            "the sidebar's overflow doesn't flow into the flat document rows"
        );
    }

    #[test]
    fn percentage_height_column_item_shrinks_to_leave_room_for_footer() {
        // CSS Flexbox §4.5: a non-scroll flex item's automatic minimum is
        // its content-size suggestion (its min-content main size), capped by
        // the specified-size suggestion. These are separate measurements.
        // A `height:100%` details pane therefore has a 225px flex base here,
        // but only a 175px automatic minimum from its 160px image + 15px
        // title. It can shrink to 185px and leave the fixed 40px stats footer
        // inside the card. Treating the specified 225px layout as the content
        // suggestion pins the details pane at 225px and spills the footer.
        let dom = Dom::parse_document(
            r#"<body style="margin:0">
<div id="card" style="display:flex;flex-direction:column;width:220px;height:225px">
  <div id="details" style="display:flex;flex-direction:column;height:100%">
    <div style="height:160px;flex-shrink:0"></div>
    <h3 style="height:15px;margin:0"></h3>
  </div>
  <div id="stats" style="height:40px;flex-shrink:0">stats</div>
</div></body>"#,
        );
        let base = Url::parse("http://e.com/").unwrap();
        let layout = lay_out_graphical(
            &dom,
            &base,
            Viewport::new(500.0, 400.0),
            &[],
            &HashMap::new(),
            &HashMap::new(),
        );
        let card = layout.boxes.get(&node_by_id(&dom, "card")).unwrap();
        let details = layout.boxes.get(&node_by_id(&dom, "details")).unwrap();
        let stats = layout.boxes.get(&node_by_id(&dom, "stats")).unwrap();
        assert!((card.height - 225.0).abs() < 0.1, "{card:?}");
        assert!((details.height - 185.0).abs() < 0.1, "{details:?}");
        assert!((stats.top - 185.0).abs() < 0.1, "{stats:?}");
        assert!(
            stats.top + stats.height <= card.top + card.height + 0.1,
            "the stats footer must remain inside its card: {stats:?} in {card:?}"
        );
    }

    #[test]
    fn region_seeds_voffset_from_the_scroll_top_signal() {
        // The live serializer bakes data-trust-scroll-top in CSS pixels plus
        // data-trust-node; the terminal adapter quantizes the signal to rows,
        // clamps it, and emits a scroll_clip for the geometry push.
        let out = lay(
            r#"<body style="margin:0"><div data-trust-node="42" data-trust-scroll-top="32" style="height:48px;overflow-y:auto;margin:0"><p style="margin:0">S1</p><p style="margin:0">S2</p><p style="margin:0">S3</p><p style="margin:0">S4</p><p style="margin:0">S5</p><p style="margin:0">S6</p></div></body>"#,
            20,
        );
        assert_eq!(out.regions.len(), 1);
        let r = &out.regions[0];
        assert_eq!(r.voffset, 2, "CSS-pixel signal quantized to rows");
        assert!(r.voffset_from_page);
        assert_eq!(r.live_node, Some(42));
        assert_eq!(
            out.scroll_clips,
            vec![(42, 3, 20)],
            "(live node, clientHeight rows, scrollport width cells)"
        );
    }

    // ---- P5c: horizontal carousels (CSS Overflow L3 §2, CSS Scroll Snap) ----
    // An overflow-x:auto|scroll box whose content overflows to the right is a
    // horizontal scroll strip: cards stay inline in the doc rows at their strip
    // columns (the renderer windows them to the band), snap stops are the cards'
    // leading edges, and the UA emits a ‹ › control pair.

    #[test]
    fn overflow_x_auto_strip_becomes_a_carousel() {
        // A flex row of five 40px cards (200px) in an 80px scroll box: the strip
        // overflows, so it becomes a carousel windowed to the 10-col band. Cards
        // are laid at their REAL flex widths — never a guessed "N across" size.
        let out = lay(
            r#"<body style="margin:0"><div style="display:flex;overflow-x:auto;width:80px;margin:0"><div style="flex:0 0 auto;width:40px">C1</div><div style="flex:0 0 auto;width:40px">C2</div><div style="flex:0 0 auto;width:40px">C3</div><div style="flex:0 0 auto;width:40px">C4</div><div style="flex:0 0 auto;width:40px">C5</div></div></body>"#,
            40,
        );
        assert_eq!(out.carousels.len(), 1, "one carousel");
        let c = &out.carousels[0];
        assert_eq!((c.left, c.right), (0, 10), "band = 80px = 10 cols");
        assert_eq!(c.width, 25, "strip = 200px = 25 cols");
        assert_eq!(c.offset, 0, "scroll origin is the strip start");
        // No scroll-snap declared ⇒ FREE scroll, no snap positions (CSS Scroll
        // Snap 1: snapping is opt-in; we don't impose card-snap).
        assert!(
            !c.snap && c.stops.is_empty(),
            "free scroll, no imposed snap"
        );
        // Every card stays in the doc rows at its strip column (windowed at
        // render), including ones past the band's right edge.
        assert_eq!(find(&out, "C1").1.col, 0);
        assert_eq!(
            find(&out, "C5").1.col,
            20,
            "5th card at strip col 20, past the 10-col band"
        );
    }

    #[test]
    fn overflow_x_auto_with_inline_overflow_becomes_a_carousel() {
        // The scrollable overflow of an `overflow-x:auto` box can come from its
        // INLINE content (a `white-space:pre` long line), not only from wide
        // child boxes (CSS Overflow L3 §2 — line boxes contribute to the
        // scrollable overflow region). A `<pre><code>` code block is exactly
        // this shape, so it must become a horizontal scroll strip too.
        let out = lay(
            r#"<body style="margin:0"><div style="overflow-x:auto;white-space:pre;width:80px;margin:0">ABCDEFGHIJKLMNOPQRSTUVWXYZ0123456789 and the rest of this line keeps going far past the box edge</div></body>"#,
            40,
        );
        assert_eq!(
            out.carousels.len(),
            1,
            "inline (line-box) overflow forms a carousel"
        );
        let c = &out.carousels[0];
        assert_eq!((c.left, c.right), (0, 10), "band = 80px = 10 cols");
        assert!(
            c.width > c.view_width(),
            "strip ({}) wider than the band ({}) — the long line is reachable",
            c.width,
            c.view_width()
        );
    }

    #[test]
    fn carousel_snaps_only_when_the_page_declares_it() {
        // scroll-snap-type on the container + scroll-snap-align on the cards ⇒
        // snap to those positions (CSS Scroll Snap 1). Here align:start ⇒ the
        // stops are the card leading edges.
        let out = lay(
            r#"<body style="margin:0"><div data-trust-node="42" data-trust-scroll-left="40" style="display:flex;overflow-x:auto;width:80px;margin:0;scroll-snap-type:x mandatory"><div style="flex:0 0 auto;width:40px;scroll-snap-align:start">C1</div><div style="flex:0 0 auto;width:40px;scroll-snap-align:start">C2</div><div style="flex:0 0 auto;width:40px;scroll-snap-align:start">C3</div></div></body>"#,
            40,
        );
        assert_eq!(out.carousels.len(), 1);
        let c = &out.carousels[0];
        assert!(c.snap, "the page declared scroll-snap-type: x mandatory");
        assert_eq!(c.stops, vec![0, 5, 10], "card leading edges (align:start)");
        assert_eq!(c.live_node, Some(42), "live actor id round-trips");
        assert_eq!(c.offset, 5, "40 CSS px quantizes once to five cells");
    }

    #[test]
    fn carousel_injects_no_scroll_chrome() {
        // We synthesise NO prev/next controls: the page defines its own scroll
        // affordance (or relies on the UA behavioural scroll, like a scrollbar).
        // The only items on screen are the page's own — nothing we invented.
        let out = lay(
            r#"<body style="margin:0"><p style="margin:0">HDR</p><div style="display:flex;overflow-x:auto;width:80px;margin:0"><div style="flex:0 0 auto;width:40px">C1</div><div style="flex:0 0 auto;width:40px">C2</div><div style="flex:0 0 auto;width:40px">C3</div><div style="flex:0 0 auto;width:40px">C4</div><div style="flex:0 0 auto;width:40px">C5</div></div></body>"#,
            40,
        );
        assert_eq!(out.carousels.len(), 1);
        assert!(
            absent(&out, "‹") && absent(&out, "›"),
            "no synthesised chrome"
        );
    }

    #[test]
    fn scrollbar_width_none_hides_terminal_chrome_without_disabling_scroll() {
        // CSS Scrollbars Styling 1 §3: `none` displays no scrollbar, while
        // the element remains scrollable through script, wheel, and keys.
        let out = lay(
            r#"<body style="margin:0"><div style="display:flex;overflow-x:scroll;scrollbar-width:none;width:80px"><div style="flex:0 0 auto;width:80px">C1</div><div style="flex:0 0 auto;width:80px">C2</div></div></body>"#,
            40,
        );
        assert_eq!(out.carousels.len(), 1);
        let carousel = &out.carousels[0];
        assert!(carousel.hide_scrollbar, "terminal UI must not draw a rail");
        assert!(
            carousel.max_offset() > 0,
            "hiding chrome must not disable scrolling"
        );
    }

    // ---- P5-fidelity: nested scrollers (a scroll container inside another) ----

    #[test]
    fn a_region_nested_in_a_region_is_extracted_buffer_relative() {
        // An outer vertical scroll region whose content includes ANOTHER
        // vertical scroll region: the inner one is extracted into the OUTER's
        // `regions` (buffer-relative), independently scrollable within it.
        let out = lay(
            r#"<body style="margin:0"><div style="height:96px;overflow-y:auto;margin:0"><p style="margin:0">OT</p><div style="height:32px;overflow-y:auto;margin:0"><p style="margin:0">IN1</p><p style="margin:0">IN2</p><p style="margin:0">IN3</p><p style="margin:0">IN4</p></div><p style="margin:0">OB1</p><p style="margin:0">OB2</p><p style="margin:0">OB3</p><p style="margin:0">OB4</p><p style="margin:0">OB5</p></div></body>"#,
            20,
        );
        assert_eq!(out.regions.len(), 1, "one top-level (outer) region");
        let outer = &out.regions[0];
        assert_eq!(outer.height, 6, "outer clientHeight = 96px = 6 rows");
        assert!(
            outer.buffer.len() >= 8,
            "the outer buffer contains its proportional lines plus the inner band"
        );
        assert_eq!(outer.regions.len(), 1, "one region nested inside the outer");
        let inner = &outer.regions[0];
        assert_eq!(
            inner.start_row, 1,
            "inner band is buffer-relative (after OT)"
        );
        assert_eq!(inner.height, 2, "inner clientHeight = 32px = 2 rows");
        assert_eq!(
            inner.buffer.len(),
            4,
            "inner scrollHeight = 4 rows (IN1..IN4)"
        );
        assert!(
            inner
                .buffer
                .iter()
                .any(|r| r.items.iter().any(|i| i.text.contains("IN4"))),
            "inner content lives in the inner region's own buffer"
        );
        // The inner content is NOT in the outer buffer (its band is blank there).
        assert!(
            !outer
                .buffer
                .iter()
                .any(|r| r.items.iter().any(|i| i.text.contains("IN1"))),
            "the inner region's band is blank in the outer buffer"
        );
    }

    #[test]
    fn a_carousel_nested_in_a_region_is_windowed_within_it() {
        // The streaming-home idiom: a vertical feed (region) of horizontal
        // shelves (carousels). The shelf is extracted into the region's
        // `carousels` (buffer-relative) and windowed within the region's window.
        let out = lay(
            r#"<body style="margin:0"><div style="height:48px;overflow-y:auto;margin:0"><p style="margin:0">FEED-TOP</p><div style="display:flex;overflow-x:auto;width:80px;margin:0"><div style="flex:0 0 auto;width:40px">S1</div><div style="flex:0 0 auto;width:40px">S2</div><div style="flex:0 0 auto;width:40px">S3</div><div style="flex:0 0 auto;width:40px">S4</div></div><p style="margin:0">F1</p><p style="margin:0">F2</p><p style="margin:0">F3</p></div></body>"#,
            40,
        );
        assert_eq!(out.regions.len(), 1);
        let feed = &out.regions[0];
        assert_eq!(feed.carousels.len(), 1, "the shelf is nested in the feed");
        let shelf = &feed.carousels[0];
        assert_eq!(
            shelf.start, 1,
            "shelf band is buffer-relative (after FEED-TOP)"
        );
        assert!(
            shelf.width > (shelf.right - shelf.left),
            "the shelf overflows"
        );
        // The shelf cards live in the feed's buffer at their strip columns.
        assert!(
            feed.buffer
                .iter()
                .any(|r| r.items.iter().any(|i| i.text.contains("S4"))),
            "shelf cards are in the feed buffer (windowed at render)"
        );
    }

    // ---- the P6 gate: tables (CSS 2.1 §17) ----
    // The cell of a test is the nominal 8×16 px, so 1 col = 8px and a
    // width:100% table in an N-col band is N·8 px wide.

    /// The 0-based (row, col) of the item containing `text`.
    fn cell_at(out: &Output, text: &str) -> (usize, usize) {
        let (r, it) = find(out, text);
        (r, it.col as usize)
    }

    #[test]
    fn css_table_retains_positioned_children_in_anonymous_cells() {
        // CSS 2.2 §17.2.1: out-of-flow children participate in table fixup
        // as zero-size inline placeholders, not as absent content.
        let html = r#"<body style="margin:0">
          <div style="position:relative;width:320px;height:120px;background:white">
            <div style="display:table;position:absolute;left:0;top:0;width:300px;height:110px;z-index:0;border-spacing:0">
              <div style="position:absolute;left:10px;top:10px;width:280px;height:90px">
                <h2 style="display:table-cell;position:absolute;margin:0;font:18px sans-serif;color:white;z-index:5">Instructions</h2>
              </div>
              <div style="position:absolute;left:0;top:0;width:300px;height:110px;background:#00838f;z-index:-1"></div>
            </div>
          </div><p style="margin:0">After</p></body>"#;
        let graphical = lay_graphical(html, 640.0, &ImageSizes::new());
        let (x, y, _) = graphical_text(&graphical, "Instructions");
        assert!(
            (x - 10.0).abs() < 0.1 && (10.0..40.0).contains(&y),
            "{x},{y}"
        );
        let terminal = lay(html, 80);
        assert!(terminal_text(&terminal).contains("Instructions"));
        assert!(graphical_text(&graphical, "After").1 >= 120.0);
    }

    #[test]
    fn css_table_fixup_preserves_order_cells_and_text_inheritance() {
        let html = r#"<style>body {margin:0} .table {display:table;border-spacing:0}
          .row {display:table-row} .cell {display:table-cell}
          .group {display:table-row-group}</style>
          <div class=table><div class=cell>First</div><div>Second</div>
            <div class=row><div class=cell>Third</div><div class=cell>Fourth</div></div>
            <div class=group><div>Fifth</div><div class=row style="color:blue;font:24px monospace">Sixth</div></div>
            <div class=cell>Seventh</div></div>"#;
        let terminal = lay(html, 80);
        assert_eq!(
            cell_at(&terminal, "First").0,
            cell_at(&terminal, "Second").0
        );
        assert!(cell_at(&terminal, "First").1 < cell_at(&terminal, "Second").1);
        assert_eq!(
            cell_at(&terminal, "Third").0,
            cell_at(&terminal, "Fourth").0
        );
        for (a, b) in [
            ("First", "Third"),
            ("Third", "Fifth"),
            ("Fifth", "Sixth"),
            ("Sixth", "Seventh"),
        ] {
            assert!(
                cell_at(&terminal, a).0 < cell_at(&terminal, b).0,
                "{a} before {b}"
            );
        }
        let graphical = lay_graphical(html, 640.0, &ImageSizes::new());
        let sixth = graphical
            .paint
            .primitives
            .iter()
            .find_map(|command| match command {
                crate::render::DisplayCommand::GlyphRun { shaped, color, .. }
                    if shaped.text == "Sixth" =>
                {
                    Some((shaped, color))
                }
                _ => None,
            })
            .unwrap();
        assert!(sixth.0.line_height >= 24.0);
        assert_eq!(*sixth.1, crate::render::PaintColor::Rgba(0, 0, 255, 255));
    }

    #[test]
    fn table_cells_lay_side_by_side() {
        // The core of §17: cells of one row share the same grid rows in
        // distinct columns — not each `<td>` on its own line.
        let out = lay(
            "<body><table><tr><td>LeftCell</td><td>RightCell</td></tr></table></body>",
            60,
        );
        assert_eq!(
            cell_at(&out, "LeftCell").0,
            cell_at(&out, "RightCell").0,
            "both cells share a row"
        );
        assert!(
            cell_at(&out, "RightCell").1 > cell_at(&out, "LeftCell").1,
            "the second cell is to the right"
        );
    }

    #[test]
    fn table_rows_stack_and_columns_align() {
        let out = lay(
            "<body><table>\
             <tr><td>r1a</td><td>r1b</td></tr>\
             <tr><td>r2a</td><td>r2b</td></tr></table></body>",
            60,
        );
        assert!(
            cell_at(&out, "r2a").0 > cell_at(&out, "r1a").0,
            "rows stack"
        );
        assert_eq!(
            cell_at(&out, "r1a").1,
            cell_at(&out, "r2a").1,
            "col 0 aligns"
        );
        assert_eq!(
            cell_at(&out, "r1b").1,
            cell_at(&out, "r2b").1,
            "col 1 aligns"
        );
    }

    #[test]
    fn a_display_block_table_still_lays_as_a_table() {
        // Markdown CSS forces `display:block` onto a `<table>` (so a wide table
        // scrolls). The `<thead>`/`<tbody>` keep their table displays, so
        // §17.2.1 wraps them in an anonymous table and the cells STILL lay side
        // by side.
        let out = lay(
            "<body><table style=\"display:block\">\
             <thead><tr><th>Command</th><th>Effect</th></tr></thead>\
             <tbody><tr><td>website.com</td><td>opens it</td></tr></tbody></table></body>",
            60,
        );
        assert_eq!(
            cell_at(&out, "Command").0,
            cell_at(&out, "Effect").0,
            "header cells share a row"
        );
        assert!(cell_at(&out, "Effect").1 > cell_at(&out, "Command").1);
        assert_eq!(
            cell_at(&out, "Command").1,
            cell_at(&out, "website.com").1 + 2,
            "the header column aligns with the body column, th text centered"
        );
        assert!(cell_at(&out, "website.com").0 > cell_at(&out, "Command").0);
    }

    #[test]
    fn a_colspan_cell_spans_its_columns() {
        let out = lay(
            "<body><table>\
             <tr><td colspan=\"2\">Header</td></tr>\
             <tr><td>colA</td><td>colB</td></tr></table></body>",
            60,
        );
        assert!(cell_at(&out, "Header").0 < cell_at(&out, "colA").0);
        assert_eq!(
            cell_at(&out, "colA").0,
            cell_at(&out, "colB").0,
            "the two spanned cells share a row"
        );
        assert!(cell_at(&out, "colB").1 > cell_at(&out, "colA").1);
    }

    #[test]
    fn a_rowspan_cell_spans_its_rows() {
        // A top-aligned cell spanning two rows sits beside both; the second
        // row's other cell is below the first row's, in the same column.
        let out = lay(
            "<body><table>\
             <tr><td rowspan=\"2\" style=\"vertical-align:top\">Side</td><td>Top</td></tr>\
             <tr><td>Bottom</td></tr></table></body>",
            60,
        );
        assert_eq!(
            cell_at(&out, "Side").0,
            cell_at(&out, "Top").0,
            "spans from row 0"
        );
        assert!(
            cell_at(&out, "Bottom").0 > cell_at(&out, "Top").0,
            "second row is below"
        );
        assert_eq!(
            cell_at(&out, "Top").1,
            cell_at(&out, "Bottom").1,
            "Top/Bottom share the second column"
        );
        assert!(
            cell_at(&out, "Top").1 > cell_at(&out, "Side").1,
            "Side is the first column"
        );
    }

    #[test]
    fn a_nested_table_lays_out_inside_its_cell() {
        // The slackware nested-table trick: an inner table inside a cell lays
        // out within its cell's column, not collapsed.
        let out = lay(
            "<body><table><tr>\
             <td><table><tr><td>InnerL</td><td>InnerR</td></tr></table></td>\
             <td>Outer</td></tr></table></body>",
            60,
        );
        assert_eq!(cell_at(&out, "InnerL").0, cell_at(&out, "Outer").0);
        assert!(cell_at(&out, "InnerR").1 > cell_at(&out, "InnerL").1);
        assert!(cell_at(&out, "Outer").1 > cell_at(&out, "InnerR").1);
    }

    #[test]
    fn percentage_search_input_fits_its_table_column() {
        for (layout_mode, cell_width, sizing, adjacent_width) in [
            ("auto", "auto", "content-box", 52.),
            ("fixed", "100%", "content-box", 52.),
            ("fixed", "100%", "border-box", 48.),
        ] {
            // CSS Sizing 3 #replaced-percentage-min-contribution lets the
            // input shrink in automatic table layout. CSS Tables 3
            // #width-distribution-in-fixed-mode reserves the length column
            // before scaling a conflicting percentage column to fit.
            let dom = Dom::parse_document(&format!(
                r#"<!doctype html><style>
                body {{ margin:0; font:16px/22px monospace }}
                #frame {{ box-sizing:border-box; width:180px; height:35px; border:1px solid blue }}
                table {{ width:100%; border-collapse:collapse; table-layout:{layout_mode} }}
                #field {{ width:{cell_width}; padding:4px 10px 0 56px }}
                #clear {{ box-sizing:{sizing}; width:48px; height:48px; padding:4px 4px 0 0 }}
                input {{ width:100%; height:24px; border:0; padding:0; margin:0; font:inherit }}
                </style><div id=frame><table id=table><tr>
                <td id=field><input id=query type=search name=q size=20
                    placeholder="A deliberately long search hint"></td>
                <td id=clear></td></tr></table></div>"#
            ));
            let base = Url::parse("https://example.test/").unwrap();
            let (forms, controls) = crate::http::extract_forms_arena(&dom, &base, None);
            let layout = lay_out_graphical(
                &dom,
                &base,
                Viewport::new(640., 480.),
                &forms,
                &controls,
                &HashMap::new(),
            );
            let bounds = |id| rect(&dom, &layout.boxes, id);
            let (frame, table, field, query, clear) = (
                bounds("frame"),
                bounds("table"),
                bounds("field"),
                bounds("query"),
                bounds("clear"),
            );
            assert_eq!((frame.width, frame.height), (180., 35.));
            assert_eq!((table.left - frame.left, table.width), (1., 178.));
            assert_eq!(clear.width, adjacent_width, "{layout_mode}/{sizing}");
            assert_eq!(field.left, table.left);
            assert_eq!(field.width, 178. - adjacent_width);
            assert_eq!(query.left, field.left + 56.);
            assert_eq!(query.width, field.width - 66.);
            assert_eq!(query.left + query.width + 10., clear.left);
            assert_eq!(clear.left + clear.width, table.left + table.width);
        }
    }

    #[test]
    fn fixed_table_distributes_space_from_columns_and_first_row() {
        // CSS 2.2 #fixed-table-layout and CSS Tables 3
        // #width-distribution-in-fixed-mode / #distributing-width-to-columns.
        for (case, width, rows, expected) in [
            (
                "column precedence and later rows",
                200,
                r#"<col style="width:40px"><col><col>
                <tr><td id=a width=120>A</td><td id=b width=60>B</td><td id=c>C</td></tr>
                <tr><td>A</td><td>B</td><td width=500>C</td></tr>"#,
                &[40., 60., 100.][..],
            ),
            (
                "proportional reduction of percentages",
                180,
                r#"<tr><td id=a style="width:80%">A</td><td id=b style="width:40%">B</td>
                <td id=c style="width:60px">C</td></tr>"#,
                &[80., 40., 60.][..],
            ),
            (
                "lengths expand the table",
                100,
                r#"<tr><td id=a style="width:70px">A</td><td id=b style="width:60px">B</td></tr>"#,
                &[70., 60.][..],
            ),
            (
                "excess goes to length columns when no column is auto",
                200,
                r#"<tr><td id=a style="width:25px">A</td><td id=b style="width:75px">B</td>
                <td id=c style="width:25%">C</td></tr>"#,
                &[37.5, 112.5, 50.][..],
            ),
            (
                "percentage and length components distribute separately",
                200,
                r#"<tr><td id=a style="width:calc(50% + 20px)">A</td>
                <td id=b style="width:80%">B</td><td id=c style="width:50px">C</td></tr>"#,
                &[70., 80., 50.][..],
            ),
            (
                "percentage cell padding does not widen its assigned box",
                200,
                r#"<tr><td id=a style="width:5%;padding:0 20px;box-sizing:border-box">A</td>
                <td id=b style="width:60px">B</td><td id=c>C</td></tr>"#,
                &[10., 60., 130.][..],
            ),
        ] {
            let (dom, boxes) = collapsed_fixture(&format!(
                r#"<style>td {{ padding:0 }}</style>
                    <table id=table style="table-layout:fixed; border-collapse:collapse; width:{width}px">
                    {rows}</table>"#
            ));
            let table = rect(&dom, &boxes, "table");
            let mut left = table.left;
            for (id, width) in ["a", "b", "c"].into_iter().zip(expected) {
                let cell = rect(&dom, &boxes, id);
                assert!((cell.left - left).abs() < 0.01, "{case}/{id}: {cell:?}");
                assert!(
                    (cell.width - width).abs() < 0.01,
                    "{case}/{id}: {cell:?}, expected width {width}"
                );
                left += width;
            }
            assert!(
                (table.left + table.width - left).abs() < 0.01,
                "{case}: {table:?}"
            );
        }
    }

    #[test]
    fn flex_and_grid_used_width_reaches_table_columns() {
        for (container, table_style, expected_width, fixed) in [
            ("display:flex;flex-direction:column", "", 600., false),
            (
                "display:flex;flex-direction:column",
                "max-width:300px",
                300.,
                false,
            ),
            (
                "display:flex;flex-direction:column;align-items:start",
                "min-width:300px",
                300.,
                false,
            ),
            ("display:flex", "flex:1 1 0px", 600., false),
            ("display:grid", "", 600., false),
            (
                "display:flex;flex-direction:column",
                "table-layout:fixed",
                600.,
                false,
            ),
            (
                "display:flex;flex-direction:column",
                "table-layout:fixed;width:100%",
                600.,
                true,
            ),
        ] {
            let (dom, boxes) = collapsed_fixture(&format!(
                r#"<style>table{{border-spacing:0}}td{{padding:0}}</style>
                <div style="width:600px;{container}">
                <table id=table style="{table_style}"><tr><td id=a>long heading</td><td id=b>i</td></tr></table>
                </div>"#
            ));
            let table = rect(&dom, &boxes, "table");
            let a = rect(&dom, &boxes, "a");
            let b = rect(&dom, &boxes, "b");
            assert!(
                (table.width - expected_width).abs() < 0.01,
                "{container} {table_style}: {table:?}"
            );
            assert!((a.left - table.left).abs() < 0.01, "{a:?} {table:?}");
            assert!((a.left + a.width - b.left).abs() < 0.01, "{a:?} {b:?}");
            assert!(
                (a.width + b.width - expected_width).abs() < 0.01,
                "{container} {table_style}: {a:?} {b:?}"
            );
            if fixed {
                assert!((a.width - b.width).abs() < 0.01, "{a:?} {b:?}");
            } else {
                assert!(a.width > b.width + 1., "{a:?} {b:?}");
            }
        }

        for (container, table_style) in [
            ("display:flex;flex-direction:column;align-items:start", ""),
            ("display:grid;justify-items:start", ""),
            ("display:block", ""),
            (
                "position:relative;height:80px",
                "position:absolute;left:0;right:0",
            ),
        ] {
            let (dom, boxes) = collapsed_fixture(&format!(
                r#"<style>table{{border-spacing:0}}td{{padding:0}}</style>
                <div style="width:600px;{container}">
                <table id=table style="{table_style}"><tr><td id=a>long heading</td><td id=b>i</td></tr></table>
                </div>"#
            ));
            let a = rect(&dom, &boxes, "a");
            let b = rect(&dom, &boxes, "b");
            assert!(
                a.width + b.width < 300.,
                "{container} {table_style}: {a:?} {b:?}"
            );
        }
    }

    #[test]
    fn col_elements_size_their_table_columns() {
        // §17.5.2: a `<col width="10%">` of a width:100% table in a 40-col
        // (320px) band is 32px = 4 cols, so the second column starts at col 4.
        let out = lay(
            r#"<body style="margin:0"><table width="100%" cellspacing=0 cellpadding=0><colgroup><col width="10%"><col></colgroup>
                 <tr><td>a</td><td>bb</td></tr></table></body>"#,
            40,
        );
        assert_eq!(cell_at(&out, "bb").1, 4);
    }

    #[test]
    fn col_span_repeats_its_width() {
        // `<col span="2" width="25%">` covers two 25% (80px = 10-col) columns.
        let out = lay(
            r#"<body style="margin:0"><table width="100%" cellspacing=0 cellpadding=0><colgroup><col span="2" width="25%"></colgroup>
                 <tr><td>a</td><td>b</td><td>c</td></tr></table></body>"#,
            40,
        );
        assert_eq!(cell_at(&out, "b").1, 10);
        assert_eq!(cell_at(&out, "c").1, 20);
    }

    #[test]
    fn declared_cell_width_holds_on_a_widthless_table() {
        // §17.5.2.2: a declared column width raises the column's max-content, so
        // an 80px (10-col) first column holds its width even when the TABLE
        // declares none.
        let out = lay(
            r#"<body style="margin:0"><table cellspacing=0 cellpadding=0><tr><td width="80">a</td><td>b</td></tr></table></body>"#,
            40,
        );
        assert_eq!(cell_at(&out, "b").1, 10);
    }

    #[test]
    fn a_narrow_menu_sits_beside_a_wide_content_column() {
        // The slackware.com layout-table pattern: a width:10% menu cell beside
        // an auto-width content cell, both on the same rows.
        let words = "lorem ipsum dolor sit amet consectetur adipiscing elit sed do";
        let out = lay(
            &format!(
                "<body style=\"margin:0\"><table width=\"100%\"><tr valign=\"top\">\
                 <td width=\"10%\">Menu</td><td>{words}</td></tr></table></body>"
            ),
            80,
        );
        assert_eq!(
            cell_at(&out, "Menu").0,
            cell_at(&out, "lorem").0,
            "the menu sits beside the content"
        );
        assert!(
            cell_at(&out, "lorem").1 >= 8,
            "the content column starts past the narrow 10% menu"
        );
    }

    #[test]
    fn bare_cells_default_to_middle_vertical_alignment() {
        // §17.5.4 / Appendix D: `td,th { vertical-align: inherit }` +
        // `tbody { vertical-align: middle }` — a bare cell centers in its band.
        let out = lay(
            "<body><table><tr><td>l1<br>l2<br>l3</td><td>X</td></tr></table></body>",
            40,
        );
        assert_eq!(
            cell_at(&out, "X").0,
            cell_at(&out, "l2").0,
            "the undeclared cell centers"
        );
    }

    #[test]
    fn css_vertical_align_beats_the_valign_attribute() {
        // The `valign` presentational hint is an author-level rule preceding
        // all others, so an author `vertical-align` wins.
        let out = lay(
            "<body><table><tr>\
             <td>l1<br>l2<br>l3</td>\
             <td valign=\"bottom\" style=\"vertical-align:top\">X</td></tr></table></body>",
            40,
        );
        assert_eq!(
            cell_at(&out, "X").0,
            cell_at(&out, "l1").0,
            "CSS top beats the bottom hint"
        );
    }

    #[test]
    fn table_item_reserves_caption_space_before_growing_rows() {
        for (container, table_css, expected_height, cell_height) in [
            ("display:flex", "flex-grow:1", 100., 70.),
            ("display:grid;grid-template-rows:100px", "", 100., 70.),
            (
                "display:flex;flex-direction:column",
                "flex-grow:1",
                100.,
                70.,
            ),
            ("display:flex", "flex-grow:1;height:60px", 90., 60.),
            (
                "display:grid;grid-template-rows:100px",
                "height:60px",
                90.,
                60.,
            ),
            (
                "display:flex;flex-direction:column",
                "height:60px",
                90.,
                60.,
            ),
        ] {
            let (dom, boxes) = collapsed_fixture(&format!(
                r#"<style>table{{border-spacing:0}}td{{padding:0}}</style>
                   <div style="width:100px;height:100px;{container}">
                     <table id=t style="{table_css}">
                       <caption id=top style="height:10px"></caption>
                       <caption id=bottom style="height:20px;caption-side:bottom"></caption>
                       <tr><td id=cell></td></tr>
                     </table>
                   </div>"#,
            ));
            let [table, top, cell, bottom] =
                ["t", "top", "cell", "bottom"].map(|id| rect(&dom, &boxes, id));
            let context = format!("{container};{table_css}");
            assert_eq!(
                (table.width, table.height),
                (100., expected_height),
                "{context}"
            );
            assert_eq!((top.top - table.top, top.height), (0., 10.), "{context}");
            assert_eq!(
                (cell.top - table.top, cell.height),
                (10., cell_height),
                "{context}"
            );
            assert_eq!(
                (bottom.top - table.top, bottom.height),
                (cell_height + 10., 20.),
                "{context}"
            );
        }
    }

    #[test]
    fn table_item_block_limits_apply_to_the_grid_and_exclude_captions() {
        for (container, table_css, top, bottom) in [
            (
                "display:flex;height:80px",
                "min-height:60px;flex-grow:1",
                "10px",
                "20px",
            ),
            (
                "display:flex;height:100px",
                "max-height:60%;flex-grow:1",
                "10%",
                "20%",
            ),
            (
                "display:flex;flex-direction:column;height:100px",
                "min-height:60%",
                "10px",
                "20px",
            ),
            (
                "display:flex;flex-direction:column;height:110px",
                "max-height:60px;flex-grow:1",
                "10px",
                "20px",
            ),
            (
                "display:grid;height:100px;grid-template-rows:100px",
                "max-height:60%",
                "10%",
                "20%",
            ),
        ] {
            let (dom, boxes) = collapsed_fixture(&format!(
                r#"<style>table{{border-spacing:0}}td{{padding:0}}</style>
                   <div style="width:100px;{container}">
                     <table id=t style="{table_css}">
                       <caption id=top style="height:{top}"></caption>
                       <caption id=bottom style="height:{bottom};caption-side:bottom"></caption>
                       <tr><td id=cell></td></tr>
                     </table>
                     <div id=following style="height:1px"></div>
                   </div>"#,
            ));
            let [table, top, cell, bottom, following] =
                ["t", "top", "cell", "bottom", "following"].map(|id| rect(&dom, &boxes, id));
            let context = format!("{container};{table_css}");
            assert_eq!(table.height, 90., "{context}");
            assert_eq!(top.height, 10., "{context}");
            assert_eq!(cell.height, 60., "{context}");
            assert_eq!(bottom.height, 20., "{context}");
            if container.contains("flex-direction:column") {
                assert_eq!(following.top, table.top + table.height, "{context}");
            }
        }
    }

    #[test]
    fn table_caption_contains_its_float_in_the_wrapper_size() {
        let (dom, boxes) = collapsed_fixture(
            r#"<div style="display:flex;width:100px;height:100px">
                 <table style="border-spacing:0;flex-grow:1">
                   <caption id=caption><div style="float:left;width:40px;height:28px"></div></caption>
                   <tr><td id=cell style="padding:0"></td></tr></table>
               </div>"#,
        );
        let caption = rect(&dom, &boxes, "caption");
        let cell = rect(&dom, &boxes, "cell");
        assert_eq!(caption.height, 28.);
        assert_eq!(cell.top, caption.top + caption.height);
        assert_eq!((cell.width, cell.height), (100., 72.));
    }

    #[test]
    fn table_caption_minimum_contributes_to_used_grid_width() {
        for (css, expected) in [
            ("", 80.),
            // Cyclic preferred size behaves as auto for intrinsic sizing. The
            // final caption still resolves its percentage against the table.
            ("width:calc(120px + 25%)", 80.),
            ("min-width:calc(120px + 25%)", 120.),
        ] {
            let (dom, boxes) = collapsed_fixture(&format!(
                r#"<div style="display:flex;flex-direction:column;align-items:start;width:50px">
                   <table id=t style="border-spacing:0"><caption style="{css}">
                     <div style="width:80px;height:10px"></div></caption>
                   <tr><td id=cell style="padding:0;height:20px"></td></tr></table></div>"#,
            ));
            assert_eq!(rect(&dom, &boxes, "t").width, expected, "{css}");
            assert_eq!(rect(&dom, &boxes, "cell").width, expected, "{css}");
        }
    }

    #[test]
    fn physical_flex_width_does_not_grow_vertical_table_columns() {
        let (dom, boxes) = collapsed_fixture(
            r#"<style>table{writing-mode:vertical-rl;border-spacing:0;font:16px/24px monospace}
               td{padding:0}</style>
               <table><tr><td id=natural>One</td><td>Two</td></tr></table>
               <div style="display:flex;flex-direction:column;width:600px">
                 <table id=t><tr><td id=flex>One</td><td>Two</td></tr></table>
               </div>"#,
        );
        assert_eq!(rect(&dom, &boxes, "t").width, 600.);
        assert_eq!(
            rect(&dom, &boxes, "flex").width,
            rect(&dom, &boxes, "natural").width
        );
    }

    #[test]
    fn a_caption_renders_above_the_grid_and_centered() {
        // §17.4: a `table-caption` is a block box above the grid; the UA sheet
        // centers it (`caption { text-align: center }`).
        let out = lay(
            r#"<body style="margin:0"><table style="width:200px"><caption>Cap</caption>
                 <tr><td>cell</td></tr></table></body>"#,
            40,
        );
        assert!(
            cell_at(&out, "Cap").0 < cell_at(&out, "cell").0,
            "the caption is above the grid"
        );
        assert!(
            cell_at(&out, "Cap").1 >= 8,
            "the caption centers in the 200px (25-col) table, not flush left"
        );
    }

    #[test]
    fn caption_side_bottom_renders_below_the_grid() {
        let out = lay(
            r#"<body><table><caption style="caption-side:bottom">Cap</caption>
                 <tr><td>cell</td></tr></table></body>"#,
            40,
        );
        assert!(
            cell_at(&out, "Cap").0 > cell_at(&out, "cell").0,
            "the bottom caption is below the grid"
        );
    }

    #[test]
    fn an_auto_table_shrinks_and_centers_with_align_center() {
        // §17.5.2: a width:auto table shrinks to its content; `align=center`
        // centers it in a wide band (§17.4).
        let out = lay(
            r#"<body style="margin:0"><table align="center"><tr><td>Hi</td></tr></table></body>"#,
            80,
        );
        assert!(
            cell_at(&out, "Hi").1 > 20,
            "the shrunk table centers in the 80-col band, not flush left"
        );
    }

    #[test]
    fn anonymous_table_cells_include_trailing_inline_margins() {
        for margin in [8., -2.] {
            for tail in ["", "<br>"] {
                let dom = Dom::parse_document(&format!(
                    "<!doctype html><style>body{{margin:0}}#table{{display:table;border-collapse:collapse}}img{{display:inline-block;width:40px;height:40px;margin:4px {margin}px 0 4px}}#cell{{display:table-cell;width:20px}}</style><div id=table><img id=image src=icon.png>{tail}<div id=cell>text</div></div>"
                ));
                let layout = lay_out_graphical(
                    &dom,
                    &Url::parse("https://example.test/").unwrap(),
                    Viewport::new(640., 480.),
                    &[],
                    &HashMap::new(),
                    &HashMap::new(),
                );
                let image = rect(&dom, &layout.boxes, "image");
                let cell = rect(&dom, &layout.boxes, "cell");
                assert_eq!(image.left, 4.);
                assert_eq!(cell.left, 44. + margin, "{margin}/{tail}");
            }
        }
    }

    #[test]
    fn collapsed_tables_ignore_root_padding_but_retain_cell_padding() {
        for display in ["table", "inline-table"] {
            for collapse in ["collapse", "separate"] {
                let dom = Dom::parse_document(&format!(
                    r#"<!doctype html><style>body{{margin:0}}
                    #table{{display:{display};border-collapse:{collapse};border-spacing:0;padding:6px 16px}}
                    #cell{{display:table-cell;padding:3px 8px}}
                    #child{{width:40px;height:20px}}
                    </style><div id=table><div id=cell><div id=child></div></div></div>"#
                ));
                let layout = lay_out_graphical(
                    &dom,
                    &Url::parse("https://example.test/").unwrap(),
                    Viewport::new(640., 480.),
                    &[],
                    &HashMap::new(),
                    &HashMap::new(),
                );
                let table = rect(&dom, &layout.boxes, "table");
                let cell = rect(&dom, &layout.boxes, "cell");
                let child = rect(&dom, &layout.boxes, "child");
                let (x, y) = if collapse == "collapse" {
                    (0., 0.)
                } else {
                    (16., 6.)
                };
                assert_eq!(
                    (cell.left - table.left, cell.top - table.top),
                    (x, y),
                    "{display}/{collapse}"
                );
                assert_eq!((child.left - cell.left, child.top - cell.top), (8., 3.));
                assert_eq!(table.width, 56. + 2. * x);
                assert_eq!(table.height, 26. + 2. * y);
                assert_eq!(
                    dom.computed_value_resolved(node_by_id(&dom, "table"), "padding-left")
                        .as_deref(),
                    Some("16px")
                );
            }
        }
    }

    /// The graphical layout of a collapsed-border fixture, and a lookup of
    /// each element's border box relative to the `#t` table's.
    fn collapsed_fixture(html: &str) -> (Dom, HashMap<NodeId, PxRect>) {
        let dom = Dom::parse_document(&format!(
            "<!doctype html><style>body{{margin:0}}</style>{html}"
        ));
        let layout = lay_out_graphical(
            &dom,
            &Url::parse("https://example.test/").unwrap(),
            Viewport::new(640., 480.),
            &[],
            &HashMap::new(),
            &HashMap::new(),
        );
        (dom, layout.boxes)
    }

    #[test]
    fn collapsed_borders_are_halved_between_cells_and_the_table() {
        // CSS 2.2 §17.6.2, after §17.6.2.1's own example: borders are
        // centered on the grid lines, so each cell's border box holds half
        // of every collapsed border on its edges and cells abut; the table's
        // border is half its outer collapsed borders. The column's 3px border
        // beats the cells' 1px ones, the 5px cells beat that, and the table's
        // 5px border wins its outer edges. A child shows each cell's used
        // left/top border and, through its width, the left+right sum.
        let (dom, boxes) = collapsed_fixture(
            r#"<style>
            table{border-collapse:collapse;border:5px solid yellow}
            .c1{border:3px solid black}
            td{border:1px solid red;padding:0;width:20px;vertical-align:top}
            td div{height:10px}
            .five{border:5px dashed blue}.six{border:5px solid green}
            </style><table id=t><col class=c1><col><col>
            <tr><td id=a><div id=ai></div><td id=b><div id=bi></div><td id=c><div id=ci></div></tr>
            <tr><td id=d><div id=di></div><td id=e class=five><div id=ei></div>
                <td id=f class=six><div id=fi></div></tr></table>"#,
        );
        let table = *rect(&dom, &boxes, "t");
        assert_eq!((table.width, table.height), (80., 35.));
        let cell = |id: &str| {
            let cell = rect(&dom, &boxes, id);
            let inner = rect(&dom, &boxes, &format!("{id}i"));
            (
                (cell.left - table.left, cell.top - table.top),
                (cell.width, cell.height),
                (inner.left - cell.left, inner.top - cell.top, inner.width),
            )
        };
        assert_eq!(cell("a"), ((2.5, 2.5), (25., 15.), (2.5, 2.5, 21.)));
        assert_eq!(cell("b"), ((27.5, 2.5), (25., 15.), (1.5, 2.5, 23.)));
        assert_eq!(cell("c"), ((52.5, 2.5), (25., 15.), (0.5, 2.5, 22.)));
        assert_eq!(cell("d"), ((2.5, 17.5), (25., 15.), (2.5, 0.5, 20.)));
        assert_eq!(cell("e"), ((27.5, 17.5), (25., 15.), (2.5, 2.5, 20.)));
        assert_eq!(cell("f"), ((52.5, 17.5), (25., 15.), (2.5, 2.5, 20.)));
    }

    #[test]
    fn collapsed_ridge_rows_stack_like_the_reference_engines() {
        // The beedge.neocities.org links table: `table, th, tr, td { border:
        // 2px ridge }`. One shared 2px border separates rows, so 19px rows
        // with 1px cell padding are 23px apart and the table is 71px tall,
        // as in Chromium and Gecko — not 2px + 2px between cells.
        let (dom, boxes) = collapsed_fixture(
            r#"<style>table,th,tr,td{border:2px ridge;border-collapse:collapse}
            td{width:40px;height:19px}</style>
            <table id=t><tr><td id=a></td></tr><tr><td id=b></td></tr><tr><td id=c></td></tr></table>"#,
        );
        let table = *rect(&dom, &boxes, "t");
        assert_eq!(table.height, 71.);
        for (id, top) in [("a", 1.), ("b", 24.), ("c", 47.)] {
            let cell = rect(&dom, &boxes, id);
            assert_eq!((cell.left - table.left, cell.top - table.top), (1., top));
            assert_eq!((cell.width, cell.height), (44., 23.), "{id}");
        }
    }

    #[test]
    fn collapsed_table_borders_take_the_widest_outer_edges() {
        // CSS Tables 3 #conflict-resolution-for-collapsed-borders: each table
        // border is half the widest collapsed edge along that side of the
        // table, so the second row's 9px left border widens the table's left
        // border to 4.5px and moves the grid, as in Chromium and Gecko
        // (cells at x=12.5), rather than spilling into the margin from the
        // first row's 3px as CSS 2.2 §17.6.2 described.
        let (dom, boxes) = collapsed_fixture(
            r#"<style>body{margin:8px}table{border-collapse:collapse;border:3px solid black}
            td{padding:0;width:10px;height:10px}</style>
            <table id=t><tr><td id=a style="border:1px solid red"></td>
            <td id=b style="border:4px solid blue"></td></tr>
            <tr><td id=c style="border-left:9px solid green"></td><td id=d></td></tr></table>"#,
        );
        let table = *rect(&dom, &boxes, "t");
        let at = |id: &str| {
            let cell = rect(&dom, &boxes, id);
            (cell.left, cell.top)
        };
        assert_eq!((table.left, table.top), (8., 8.));
        assert_eq!((at("a"), at("c")), ((12.5, 10.), (12.5, 24.)));
        // Columns: max(1.5 + 10 + 2, 4.5 + 10 + 0), max(2 + 10 + 2, 0 + 10 + 1.5).
        assert_eq!((at("b"), at("d")), ((27., 10.), (27., 24.)));
        // Left 9/2 and right 4/2; top 4/2 and bottom 3/2.
        assert_eq!(table.width, 4.5 + 14.5 + 14. + 2.);
        assert_eq!(table.height, 2. + 14. + 13.5 + 1.5);
    }

    #[test]
    fn collapsed_hidden_borders_suppress_both_sides_of_an_edge() {
        // CSS 2.2 §17.6.2.1 rule 1: `hidden` on one cell's right border
        // removes the shared edge, so its neighbor's left border is gone too;
        // the next row's edge keeps its 2px border, 1px in each cell.
        let (dom, boxes) = collapsed_fixture(
            r#"<style>table{border-collapse:collapse}
            td{padding:0;width:10px;height:10px;border:2px solid;vertical-align:top}
            td div{height:1px}</style>
            <table id=t><tr><td id=a style="border-right:hidden"></td><td id=b><div id=bi></div></td></tr>
            <tr><td id=c></td><td id=d><div id=di></div></td></tr></table>"#,
        );
        let inset =
            |id: &str| rect(&dom, &boxes, &format!("{id}i")).left - rect(&dom, &boxes, id).left;
        assert_eq!((inset("b"), inset("d")), (0., 1.));
        let (a, b) = (rect(&dom, &boxes, "a"), rect(&dom, &boxes, "b"));
        assert_eq!(b.left, a.left + a.width);
    }

    #[test]
    fn collapsed_row_groups_and_column_groups_take_part_in_conflicts() {
        // CSS 2.2 §17.6.2.1: row groups and column groups paint no border
        // boxes in this model, but their borders compete at the grid edges
        // their own edges lie on (§17.5: in this model those are grid
        // lines): the colgroup's 6px around its two columns, the first
        // tbody's 4px around its row. Interior edges keep the cells' 1px.
        let (dom, boxes) = collapsed_fixture(
            r#"<style>table{border-collapse:collapse}
            td{padding:0;width:10px;height:10px;border:1px solid}</style>
            <table id=t><colgroup style="border:6px solid"><col><col></colgroup><col>
            <tbody style="border:4px solid"><tr><td id=a></td><td id=b></td><td id=c></td></tr></tbody>
            <tbody><tr><td id=d></td><td id=e></td><td id=f></td></tr></tbody></table>"#,
        );
        let table = *rect(&dom, &boxes, "t");
        let at = |id: &str| {
            let cell = rect(&dom, &boxes, id);
            (cell.left - table.left, cell.top - table.top)
        };
        // Left 6/2; columns 3 + 10 + 0.5, 0.5 + 10 + 3, then 3 + 10 + 4/2.
        assert_eq!(at("a"), (3., 3.));
        assert_eq!(at("b"), (16.5, 3.));
        assert_eq!(at("c"), (30., 3.));
        // Rows 3 + 10 + 4/2, then 2 + 10 + 6/2.
        assert_eq!(at("d"), (3., 18.));
        assert_eq!(
            (table.width, table.height),
            (3. + 13.5 + 13.5 + 15. + 2., 3. + 15. + 15. + 3.)
        );
    }

    #[test]
    fn collapsed_spanning_cells_take_their_widest_edge() {
        // CSS 2.2 §17.6.2.1 resolves each grid edge segment separately; a
        // cell spanning two rows holds half the widest of the collapsed
        // borders along its side (CSS Tables 3 #border-conflict-resolution-
        // algorithm: "Divide the used width of all borders by two").
        let (dom, boxes) = collapsed_fixture(
            r#"<style>table{border-collapse:collapse}
            td{padding:0;width:10px;height:10px;border:2px solid;vertical-align:top}
            td div{height:4px}</style>
            <table id=t><tr><td id=a></td><td id=s rowspan=2><div id=si></div></td></tr>
            <tr><td id=b style="border-right:10px solid"></td></tr></table>"#,
        );
        let span = rect(&dom, &boxes, "s");
        let inner = rect(&dom, &boxes, "si");
        let a = rect(&dom, &boxes, "a");
        // Left border 5 (the 10px edge beside row 2), right border 1.
        assert_eq!(inner.left - span.left, 5.);
        assert_eq!(inner.width, span.width - 5. - 1.);
        assert_eq!(span.left, a.left + a.width);
        assert_eq!(span.height, rect(&dom, &boxes, "t").height - 2.);
    }

    #[test]
    fn collapsed_top_captions_sit_outside_the_grid_border() {
        // CSS Tables 3 #drawing-table-backgrounds-and-borders: a caption is
        // outside the table grid's border. Collapsed borders straddle the
        // grid lines, so the grid's half border lies between the caption and
        // the cells, and the caption spans the table's border box.
        let (dom, boxes) = collapsed_fixture(
            r#"<style>table{border-collapse:collapse;border:6px solid}
            td{padding:0;width:20px;height:10px;border:2px solid}
            caption{height:15px}</style>
            <table id=t><caption id=cap></caption><tr><td id=a></td></tr></table>"#,
        );
        let table = *rect(&dom, &boxes, "t");
        let caption = rect(&dom, &boxes, "cap");
        let cell = rect(&dom, &boxes, "a");
        assert_eq!((caption.left, caption.top), (table.left, table.top));
        assert_eq!(caption.width, table.width);
        assert_eq!(cell.top - table.top, 15. + 3.);
        assert_eq!(table.height, 15. + 3. + 3. + 10. + 3. + 3.);
    }

    #[test]
    fn css_padding_overrides_cellpadding_per_side() {
        // HTML Rendering #tables-2: `cellpadding` is a presentational hint for
        // each padding longhand, so author CSS overrides only the sides it
        // sets; padding-bottom leaves the 8px left inset in place.
        let out = lay(
            r#"<body style="margin:0"><table cellpadding="8" cellspacing="0"><tr><td style="padding-left:0">x</td>
                <td style="padding-bottom:4px">y</td></tr></table></body>"#,
            40,
        );
        assert_eq!(cell_at(&out, "x").1, 0, "CSS padding-left wins");
        // The first cell is 16px (8px text + 8px right padding).
        assert_eq!(cell_at(&out, "y").1, 3, "8px left inset kept");
    }

    #[test]
    fn cellpadding_insets_content_and_widens_the_column() {
        // With no CSS padding, `cellpadding="8"` insets the content by 8px
        // (1 col) and the auto column reserves room for it (content stays
        // unclipped — the width fold in `cell_min_max`).
        let out = lay(
            r#"<body style="margin:0"><table cellpadding="8"><tr><td>xy</td></tr></table></body>"#,
            40,
        );
        assert_eq!(
            cell_at(&out, "xy").1,
            1,
            "content inset by the 8px cellpadding"
        );
        assert!(!absent(&out, "xy"), "the content is not squeezed away");
    }

    #[test]
    fn deeply_nested_tables_still_render_the_innermost_content() {
        // Deep nesting retains table formatting, including the adjacent cell
        // at every level. Optional memo limits may not change display types.
        let mut html = String::from("DEEPEST");
        for i in 0..40 {
            html = format!("<table><tr><td>L{i} {html}</td><td>x</td></tr></table>");
        }
        let out = lay(&format!("<body>{html}</body>"), 80);
        assert!(
            !absent(&out, "DEEPEST"),
            "the innermost content renders without a table-depth fallback"
        );
    }

    #[test]
    fn inline_table_is_an_atomic_inline_box() {
        // `inline-table` (CSS-Display-3 §2.5) rides the line as one opaque box
        // whose content is a table — two sit side by side and text follows.
        // 48px = 6 cells.
        let out = lay(
            r#"<body style="margin:0"><table style="display:inline-table;width:48px" cellspacing=0 cellpadding=0><tr><td>AA</td></tr></table><table style="display:inline-table;width:48px" cellspacing=0 cellpadding=0><tr><td>BB</td></tr></table>after</body>"#,
            80,
        );
        let (ra, a) = find(&out, "AA");
        let (rb, b) = find(&out, "BB");
        let (raf, af) = find(&out, "after");
        assert_eq!((ra, a.col), (0, 0));
        assert_eq!((rb, b.col), (0, 6), "second inline-table beside the first");
        assert_eq!((raf, af.col), (0, 12), "text flows after on the same line");
    }

    #[test]
    fn a_shadow_hosted_table_composes_its_rows() {
        // A `display:table` host renders its rows FROM the FLAT tree (HTML
        // §4.8.2): rows built into its shadow, or light rows projected through a
        // `<slot>`. Without composing, the table's row scan saw the (empty or
        // slotted-away) light children and the cell never rendered — the same
        // class as archive.org's shadow app.
        let base = Url::parse("http://e.com/").unwrap();
        let lay_dom = |dom: &Dom| {
            lay_out_document(
                dom,
                &base,
                TerminalViewport::new(80, 24, 8.0, 16.0),
                &[],
                &HashMap::new(),
                &HashMap::new(),
                &HashMap::new(),
            )
        };
        // (a) rows built directly into the host's shadow root.
        let mut dom = Dom::parse_document(
            r#"<body style="margin:0"><div id="t" style="display:table"></div></body>"#,
        );
        let host = dom.get_by_id("t").unwrap();
        let shadow = dom.attach_shadow(host);
        let row = dom.create_element("div");
        dom.set_attr(row, "style", "display:table-row");
        dom.append(shadow, row);
        let cell = dom.create_element("div");
        dom.set_attr(cell, "style", "display:table-cell");
        dom.append(row, cell);
        dom.append_text(cell, "SHADOWCELL");
        assert!(
            !absent(&lay_dom(&dom), "SHADOWCELL"),
            "a table row in the host's shadow renders"
        );
        // (b) light rows projected through a `<slot>` in the shadow.
        let mut dom = Dom::parse_document(
            r#"<body style="margin:0"><div id="t" style="display:table"><div style="display:table-row"><div style="display:table-cell">SLOTCELL</div></div></div></body>"#,
        );
        let host = dom.get_by_id("t").unwrap();
        let shadow = dom.attach_shadow(host);
        let slot = dom.create_element("slot");
        dom.append(shadow, slot);
        assert!(
            !absent(&lay_dom(&dom), "SLOTCELL"),
            "a light table row projected through a <slot> renders"
        );
    }

    #[test]
    fn manual_slot_assignment_composes_the_flat_tree() {
        // HTML #dom-slot-assign and DOM #find-slotables: a slot in a shadow
        // root with manual slot assignment renders the host children it was
        // assigned, in assignment order; reassignment relays out the host.
        let base = Url::parse("http://e.com/").unwrap();
        let lay_dom = |dom: &Dom| {
            lay_out_document(
                dom,
                &base,
                TerminalViewport::new(80, 24, 8.0, 16.0),
                &[],
                &HashMap::new(),
                &HashMap::new(),
                &HashMap::new(),
            )
        };
        let mut dom = Dom::parse_document(
            r#"<body style="margin:0"><div id="h"><span id="a">ALPHA</span> <span id="b">BETA</span></div></body>"#,
        );
        let host = dom.get_by_id("h").unwrap();
        let root = dom
            .attach_shadow_with_options(
                host,
                crate::dom::shadow::ShadowRootData {
                    manual_slot_assignment: true,
                    ..Default::default()
                },
            )
            .unwrap();
        let slot = dom.create_element("slot");
        dom.append(root, slot);
        let out = lay_dom(&dom);
        assert!(
            absent(&out, "ALPHA") && absent(&out, "BETA"),
            "nothing assigned"
        );
        let a = dom.get_by_id("a").unwrap();
        let b = dom.get_by_id("b").unwrap();
        dom.assign_slot_manually(slot, &[b, a]);
        let out = lay_dom(&dom);
        let text: String = out.rows.iter().map(row_text).collect();
        let (beta, alpha) = (text.find("BETA"), text.find("ALPHA"));
        assert!(
            beta.is_some() && alpha.is_some() && beta < alpha,
            "{text:?}"
        );
        dom.assign_slot_manually(slot, &[a]);
        let out = lay_dom(&dom);
        assert!(!absent(&out, "ALPHA") && absent(&out, "BETA"), "reassigned");
    }

    #[test]
    fn modal_auto_height_flex_chain_does_not_collapse_content() {
        let html = r#"<body style="margin:0"><div style="display:flex;align-items:center;justify-content:center;position:fixed;inset:0"><div style="display:flex;flex-direction:column;width:fit-content;max-width:calc(100% - 32px);max-height:calc(100% - 32px)"><div style="display:flex;flex-direction:column;align-items:center;height:100%;position:relative;box-sizing:border-box;max-height:inherit;min-height:inherit;overflow:auto"><div style="box-sizing:border-box;padding:16px;width:100%;display:flex;flex-direction:column;flex:1 1;overflow-y:auto;overflow-x:hidden"><div style="display:flex;flex-direction:column;min-height:0;flex-shrink:1;flex-grow:0;overflow:auto"><div style="display:block;padding:4px 0">Let us know your cookie preferences and why cookies are used.</div></div></div><div style="display:flex;flex-direction:column;width:100%;padding:16px;gap:8px"><button>Reject Optional Cookies</button><button>Accept All</button></div></div></div></div></body>"#;
        let out = lay(html, 40);
        let text = out
            .fixed
            .iter()
            .flat_map(|fixed| fixed.rows.iter())
            .flat_map(|row| row.items.iter())
            .map(|item| item.text.as_str())
            .chain(
                out.rows
                    .iter()
                    .flat_map(|row| row.items.iter())
                    .map(|item| item.text.as_str()),
            )
            .collect::<String>();
        assert!(text.contains("Let us know"), "{text:?}");
        assert!(text.contains("Accept All"), "{text:?}");
    }

    // ---- P7: JS geometry from fragments (measure::boxes) --------------------
    // Cells are the nominal 8×16 px; measured rects report the same integer
    // cell grid the paint pass stamps, × cell px.

    fn measure(html: &str, cols: usize, rows: usize) -> (Dom, HashMap<NodeId, PxRect>) {
        measure_images(html, cols, rows, &HashMap::new())
    }

    fn measure_images(
        html: &str,
        cols: usize,
        rows: usize,
        images: &ImageSizes,
    ) -> (Dom, HashMap<NodeId, PxRect>) {
        let dom = Dom::parse_document(html);
        let base = Url::parse("http://e.com/").unwrap();
        let boxes = measure_boxes_terminal(
            &dom,
            &base,
            (cols, rows),
            &[],
            &HashMap::new(),
            (8, 16),
            images,
        )
        .0;
        (dom, boxes)
    }

    fn node_by_id(dom: &Dom, id: &str) -> NodeId {
        dom.descendants(crate::dom::DOCUMENT)
            .find(|&n| dom.attr(n, "id") == Some(id))
            .unwrap_or_else(|| panic!("no element #{id}"))
    }

    fn rect<'a>(dom: &Dom, boxes: &'a HashMap<NodeId, PxRect>, id: &str) -> &'a PxRect {
        boxes
            .get(&node_by_id(dom, id))
            .unwrap_or_else(|| panic!("no measured box for #{id}"))
    }

    #[test]
    fn nested_flex_range_controls_fit_their_containing_panel() {
        // CSS Flexbox 1 §9.9.1 and §4.5: the nested flex items have
        // min-width:0, so their form-group parents must be able to shrink
        // within the single-line range container instead of retaining the
        // number control's intrinsic width as an automatic minimum.
        let html = r#"<style>
            body { margin:0 }
            #side { width:300px }
            .range-container { display:flex; align-items:center; justify-content:flex-start }
            .range-container .form-group { display:flex; margin-right:0 }
            .range-container .form-group input {
                flex:1 1 0; min-width:0; height:33px; margin:0;
                border:1px solid #aaa; border-radius:4px; font-size:16px
            }
            .range-container .form-group input[data-range-low] { margin-right:5px }
            .range-container .form-group input[data-range-high] { margin-left:5px }
            .form-group { position:relative; background-color:white }
            .form-group input { flex-grow:0; width:100%; height:48px; padding:22px 16px 6px }
            .form-group .control-label { position:absolute; top:6px; left:16px }
        </style>
        <form id="form"><div id="side"><div id="range" class="range-container">
            <div id="low-group" class="form-group"><label class="control-label">Minimum</label>
                <input id="low" type="number" min="0" data-range-low></div>
            <div id="high-group" class="form-group"><label class="control-label">Maximum</label>
                <input id="high" type="number" min="0" data-range-high></div>
        </div></div></form>"#;
        let dom = Dom::parse_document(html);
        let base = Url::parse("http://e.com/").unwrap();
        let (forms, controls) = crate::http::extract_forms_arena(&dom, &base, None);
        assert!(
            forms[0]
                .fields
                .iter()
                .all(|field| field.kind == crate::doc::FieldKind::Number)
        );
        let layout = lay_out_graphical(
            &dom,
            &base,
            Viewport::new(400.0, 600.0),
            &forms,
            &controls,
            &HashMap::new(),
        );
        let side = rect(&dom, &layout.boxes, "side");
        let range = rect(&dom, &layout.boxes, "range");
        let low_group = rect(&dom, &layout.boxes, "low-group");
        let high_group = rect(&dom, &layout.boxes, "high-group");
        let low = rect(&dom, &layout.boxes, "low");
        let high = rect(&dom, &layout.boxes, "high");
        let side_right = side.left + side.width;
        let range_right = range.left + range.width;
        assert!(
            range_right <= side_right + 0.01,
            "range container leaks past panel: range={range:?}, side={side:?}"
        );
        for (name, group, input) in [("low", low_group, low), ("high", high_group, high)] {
            assert!(
                group.left >= range.left - 0.01 && group.left + group.width <= range_right + 0.01,
                "{name} form-group is outside range: group={group:?}, range={range:?}"
            );
            assert!(
                input.left >= group.left - 0.01
                    && input.left + input.width <= group.left + group.width + 0.01,
                "{name} number input is outside form-group: input={input:?}, group={group:?}"
            );
        }
        let spin_shapes = layout
            .paint
            .primitives
            .iter()
            .filter(|primitive| {
                matches!(
                    primitive,
                    crate::render::DisplayCommand::Fill {
                        shape: crate::render::PaintShape::Polygon { points, .. },
                        ..
                    } if points.len() == 3
                )
            })
            .count();
        assert_eq!(
            spin_shapes, 4,
            "each number input paints an up/down affordance"
        );
    }

    #[test]
    fn number_spin_appearance_and_accessibility_follow_the_control() {
        let dom = Dom::parse_document(
            r#"<input id=n type=number min=2 max=8 value=4>
            <input id=plain type=number style='appearance:none'>
            <input id=readonly type=number readonly value=3>"#,
        );
        let base = Url::parse("https://example.test/").unwrap();
        let (forms, controls) = crate::http::extract_forms_arena(&dom, &base, None);
        let layout = lay_out_graphical(
            &dom,
            &base,
            Viewport::new(800.0, 600.0),
            &forms,
            &controls,
            &HashMap::new(),
        );
        let plain = dom.get_by_id("plain").unwrap();
        assert!(!dom.input_spin_buttons(plain));
        let tree = crate::accessibility::SemanticTree::for_document(
            &dom,
            &layout.boxes,
            &forms,
            &controls,
            None,
        );
        let node = tree
            .nodes
            .iter()
            .find(|n| n.dom_node == dom.get_by_id("n"))
            .unwrap();
        assert_eq!(node.role, crate::accessibility::Role::SpinButton);
        assert_eq!(
            (node.numeric_value, node.numeric_min, node.numeric_max),
            (Some(4.0), Some(2.0), Some(8.0))
        );
        assert!(
            node.actions
                .contains(&crate::accessibility::Action::Increment)
        );
        let readonly = tree
            .nodes
            .iter()
            .find(|n| n.dom_node == dom.get_by_id("readonly"))
            .unwrap();
        assert!(
            !readonly
                .actions
                .contains(&crate::accessibility::Action::Increment)
        );
        let arrows=layout.paint.primitives.iter().filter(|p| matches!(p,
            crate::render::DisplayCommand::Fill { shape:crate::render::PaintShape::Polygon{points,..},.. } if points.len()==3)).count();
        assert_eq!(arrows, 4, "appearance:none removes the two native arrows");
    }

    #[test]
    fn invalid_flex_shorthand_preserves_responsive_column_geometry() {
        // Flexbox 1 #flex-property + #flex-basis-property: dropping the whole
        // invalid override preserves `auto`, which uses the column's width.
        // Both frontends must retain the same percentage-sized border boxes.
        let html = r#"<style>
            * { box-sizing:border-box }
            body { margin:0 }
            .row { display:flex;flex-wrap:wrap }
            .row > div { flex:0 0 auto;width:100%;padding:0 12px }
            @media (min-width:768px) {
                #feed { width:75% }
                #sidebar { width:25% }
            }
            #feed { flex:0 0 75!important }
            </style><div class=row><div id=feed>Feed</div>
            <div id=sidebar>Sidebar</div></div>"#;
        let base = Url::parse("http://e.com/").unwrap();
        for width in [640.0, 1280.0, 1920.0] {
            let mut dom = Dom::parse_document(html);
            dom.set_viewport_px(width, 800.0);
            let graphical = lay_out_graphical(
                &dom,
                &base,
                Viewport::new(width, 800.0),
                &[],
                &HashMap::new(),
                &HashMap::new(),
            );
            let terminal = measure_boxes_terminal(
                &dom,
                &base,
                (width as usize / 8, 50),
                &[],
                &HashMap::new(),
                (8, 16),
                &HashMap::new(),
            )
            .0;
            let width = f64::from(width);
            for boxes in [&graphical.boxes, &terminal] {
                let feed = rect(&dom, boxes, "feed");
                let sidebar = rect(&dom, boxes, "sidebar");
                let expected = if width >= 768.0 { width * 0.75 } else { width };
                assert!((feed.width - expected).abs() < 0.1, "{width}: {feed:?}");
                if width >= 768.0 {
                    assert!((sidebar.left - expected).abs() < 0.1, "{sidebar:?}");
                    assert!((sidebar.width - width * 0.25).abs() < 0.1, "{sidebar:?}");
                    assert!((sidebar.top - feed.top).abs() < 0.1, "{sidebar:?}");
                } else {
                    assert!((sidebar.width - width).abs() < 0.1, "{sidebar:?}");
                    assert!(sidebar.top >= feed.top + feed.height, "{sidebar:?}");
                }
            }
        }
    }

    #[test]
    fn border_and_outline_widths_snap_to_device_pixels() {
        // CSS Values 4 #snap-a-length-as-a-line-width: whole device pixels
        // stay, a width under one device pixel becomes one, and any other
        // rounds toward zero.
        for (px, ratio, snapped) in [
            (6.48, 1.0, 6.0),
            (0.5, 1.0, 1.0),
            (2.7, 1.0, 2.0),
            (3.0, 1.0, 3.0),
            (0.0, 1.0, 0.0),
            (1.5, 2.0, 1.5),
            (0.3, 2.0, 0.5),
            (1.3, 1.5, 1.0 / 1.5),
            (2.9999998, 1.0, 3.0),
            // A width this small is still above zero, so it grows to one
            // device pixel rather than being taken as float noise around 0.
            (0.0004, 1.0, 1.0),
            (0.0004, 2.0, 0.5),
            (-0.0004, 1.0, -1.0),
        ] {
            assert_eq!(snap_line_width(px, ratio), snapped, "{px} at {ratio}");
        }
        // The snapped widths are the computed widths, so they size the box
        // and are what getComputedStyle reports.
        let html = r#"<body style="margin:0">
            <div id="a" style="width:100px;height:40px;border:6.48px solid blue"></div>
            <div id="b" style="font-size:21.6px;width:100px;border:0.3em solid blue"></div>
            <div id="c" style="width:100px;height:40px;border:0.5px solid blue;
                outline:2.7px solid red"></div>
            <div id="d" style="width:100px;height:40px;border:0.0004px solid blue;
                outline:0.0004px solid red"></div></body>"#;
        let (dom, boxes) = measure(html, 100, 24);
        assert_eq!(rect(&dom, &boxes, "a").width, 112.0);
        assert_eq!(rect(&dom, &boxes, "b").width, 112.0);
        assert_eq!(rect(&dom, &boxes, "c").width, 102.0);
        assert_eq!(rect(&dom, &boxes, "d").width, 102.0);
        let value = |id: &str, name: &str| {
            dom.cssom_resolved_value(dom.get_by_id(id).unwrap(), name)
                .unwrap()
        };
        assert_eq!(value("a", "border-top-width"), "6px");
        assert_eq!(value("b", "border-left-width"), "6px");
        assert_eq!(value("c", "border-bottom-width"), "1px");
        assert_eq!(value("c", "outline-width"), "2px");
        assert_eq!(value("d", "border-top-width"), "1px");
        assert_eq!(value("d", "outline-width"), "1px");
    }

    #[test]
    fn resolved_margins_padding_and_insets_are_used_values() {
        // CSSOM #resolved-values: a box's margins and padding, and a
        // positioned box's insets, expose used values. Percentages resolve
        // against the containing block layout used (CSS Box 4
        // #margin-physical: its width), a relative `auto` inset negates its
        // opposite (CSS Position 3 #relpos-insets), and an absolute one is the
        // distance to the margin box (#resolving-inset-auto). Without a box,
        // the computed value remains.
        let dom = Dom::parse_document(
            r#"<!doctype html><body style="margin:0">
            <div style="width:200px;height:100px">
              <div id="m" style="margin:10% calc(5% + 1px) 0 -10%;
                padding:calc(10% - 40px) 20% 0 1em"></div>
              <div id="r" style="position:relative;top:10%;right:calc(25% - 2px)"></div>
              <div id="s" style="position:sticky;top:10%;left:auto"></div>
              <div id="p" style="margin-left:30%;margin-right:calc(-infinity * 1%)"></div>
            </div>
            <div style="overflow:hidden;height:50px;border:3px solid">
              <div id="t" style="position:sticky;bottom:calc(20% + 1px);left:50%"></div>
            </div>
            <div style="position:relative;width:400px;height:200px;padding:8px 16px;
              border:2px solid">
              <div id="a" style="position:absolute;bottom:3px;left:2px;width:50px;
                height:20px;margin:1px 2px"></div>
              <div id="b" style="position:absolute;width:10px;height:10px;
                top:calc(50% - 8px);right:-10%"></div>
              <div id="c" style="position:absolute;width:10px;height:10px"></div>
            </div>
            <div id="n" style="display:none;position:relative;margin:10%;top:10%"></div>
            </body>"#,
        );
        let base = Url::parse("https://example.com/").unwrap();
        let layout = measure_retained_layout(
            &dom,
            &base,
            Viewport::new(800., 600.),
            &[],
            &ControlMap::new(),
            &ImageSizes::new(),
        );
        let fragments = layout.fragments.expect("complete layout");
        let value = |id: &str, name: &str| {
            let node = node_by_id(&dom, id);
            dom.cssom_used_value(node, name, Some(&fragments)).unwrap()
        };
        for (id, name, expected) in [
            ("m", "margin-top", "20px"),
            ("m", "margin-right", "11px"),
            ("m", "margin-left", "-20px"),
            ("m", "margin", "20px 11px 0px -20px"),
            ("m", "margin-inline-start", "-20px"),
            ("m", "padding-top", "0px"),
            ("m", "padding", "0px 40px 0px 16px"),
            ("r", "top", "10px"),
            ("r", "bottom", "-10px"),
            ("r", "right", "48px"),
            ("r", "left", "-48px"),
            ("r", "inset", "10px 48px -10px -48px"),
            // Single-precision layout noise does not surface (60.000004).
            ("p", "margin-left", "60px"),
            ("p", "margin-right", "-33554432px"),
            // Sticky percentages refer to the nearest scrollport (CSS
            // Position 3 #stickypos-insets), else the viewport; auto stays.
            ("s", "top", "60px"),
            ("s", "left", "auto"),
            ("t", "bottom", "11px"),
            ("t", "left", "397px"),
            // The padding box of the absolute containing block is 432×216.
            ("a", "top", "191px"),
            ("a", "bottom", "3px"),
            ("a", "left", "2px"),
            ("a", "right", "376px"),
            ("b", "top", "100px"),
            ("b", "right", "-43.2px"),
            ("b", "left", "465.2px"),
            ("b", "bottom", "106px"),
            // Both insets auto: the static position.
            ("c", "top", "8px"),
            ("c", "left", "16px"),
            ("c", "bottom", "198px"),
            ("c", "right", "406px"),
            ("n", "margin-top", "10%"),
            ("n", "top", "10%"),
        ] {
            assert_eq!(value(id, name), expected, "#{id} {name}");
        }
        // Only percentages and positioned `auto` insets need layout.
        let needs = |id: &str, name: &str| dom.cssom_needs_used_value(node_by_id(&dom, id), name);
        assert!(needs("m", "margin-top") && needs("m", "margin") && needs("m", "padding"));
        assert!(!needs("m", "margin-bottom") && !needs("m", "padding-left"));
        assert!(!needs("m", "top") && !needs("s", "left") && !needs("a", "bottom"));
        assert!(needs("s", "top"));
        assert!(needs("r", "left") && needs("a", "top") && needs("a", "inset"));
    }

    #[test]
    fn fieldset_lays_legend_first_against_original_size_and_gives_content_the_remainder() {
        for display in ["block", "inline-block", "flex", "grid"] {
            let (dom, boxes) = measure(
                &format!(
                    r#"<!doctype html>
                <style>body{{margin:0}}fieldset{{display:{display};padding:0;margin:0;border:10px solid;width:240px;height:100px}}
                legend{{width:120px;height:80%;padding:0;margin:auto}}div{{width:100%;height:100%}}</style>
                <fieldset id=outer><div id=child></div><legend id=legend></legend></fieldset>"#
                ),
                60,
                50,
            );
            let outer = rect(&dom, &boxes, "outer");
            let legend = rect(&dom, &boxes, "legend");
            let child = rect(&dom, &boxes, "child");
            assert_eq!(outer.height, 120., "{display} outer");
            assert_eq!(
                (
                    legend.left - outer.left,
                    legend.top - outer.top,
                    legend.width,
                    legend.height
                ),
                (70., 0., 120., 80.),
                "{display} legend"
            );
            assert_eq!(
                (child.top - outer.top, child.height),
                (80., 30.),
                "{display} contents"
            );
        }
    }

    #[test]
    fn fieldset_skips_out_of_flow_legends_and_hoists_the_first_eligible_child_box() {
        let (dom, boxes) = measure(
            r#"<!doctype html><style>
            body{margin:0}fieldset{border:10px solid;padding:12px;margin:0;width:200px}
            legend{padding:0;width:40px;height:6px}
        </style><fieldset id=f>
            <legend style="position:absolute"></legend>
            <legend style="display:none"></legend>
            <div style="display:contents"><legend id=l align=right>x</legend></div>
            <legend id=second></legend></fieldset>"#,
            50,
            30,
        );
        let legend = rect(&dom, &boxes, "l");
        assert_eq!((legend.left, legend.top), (182., 2.));
        assert_eq!(rect(&dom, &boxes, "second").top, 22.);
    }

    #[test]
    fn fieldset_and_button_used_display_does_not_alter_computed_display() {
        // HTML #the-fieldset-and-legend-elements and #button-layout.
        // Internal table roles generate ordinary flow roots here.
        for display in [
            "block",
            "table-row",
            "table-column",
            "table-caption",
            "ruby-text",
            "table",
        ] {
            let (dom, boxes) = measure(
                &format!(
                    r#"<!doctype html><body style="margin:0">
                <fieldset id=f style="display:{display}"><legend id=l align="rIgHt">Hi</legend></fieldset>
                <button id=b style="display:{display};width:65px;height:20px">OK</button>
                <button id=next style="display:flow">Next</button>"#
                ),
                40,
                24,
            );
            for id in ["b", "f"] {
                let node = node_by_id(&dom, id);
                assert_eq!(
                    dom.cssom_resolved_value(node, "display").as_deref(),
                    Some(display)
                );
                assert_eq!(style::display_of(&dom, node), style::Disp::Block);
            }
            assert_eq!(
                dom.cssom_resolved_value(node_by_id(&dom, "l"), "justify-self")
                    .as_deref(),
                Some("right")
            );
            assert_eq!(
                dom.cssom_resolved_value(node_by_id(&dom, "next"), "display")
                    .as_deref(),
                Some("block")
            );
            assert_eq!(rect(&dom, &boxes, "f").width, 316.0, "{display}");
            assert_eq!(rect(&dom, &boxes, "b").width, 65.0, "{display}");
        }
    }

    #[test]
    fn geometry_reports_a_blocks_own_border_box() {
        let (dom, boxes) = measure(
            r#"<body style="margin:0"><div id="a" style="height:48px">x</div><div id="b" style="height:32px">y</div></body>"#,
            40,
            24,
        );
        let a = rect(&dom, &boxes, "a");
        assert_eq!(
            (a.top, a.height),
            (0.0, 48.0),
            "first block at the top, 48px tall"
        );
        let b = rect(&dom, &boxes, "b");
        assert_eq!((b.top, b.height), (48.0, 32.0), "second block stacks below");
    }

    #[test]
    fn positioned_pseudo_overflow_follows_its_containing_block() {
        // CSS Overflow 3 #scrollable-overflow-calculation: an out-of-flow
        // overlay uses its containing block's overflow area without adding
        // the end padding reserved for in-flow content.
        let dom = Dom::parse_document(
            r#"<!doctype html><style>
            body{margin:0}
            .frame{display:grid;position:relative;box-sizing:border-box;width:100px;height:40px;padding:8px 14px}
            .frame::before{content:"";position:absolute;inset:0;border:8px solid transparent}
            .clip{width:23px;height:15px;overflow:hidden}
            #clip::after{content:"";position:absolute;top:0;left:100%;width:25px;height:10px}
            </style><div class=frame id=ordinary><div class=clip></div></div>
            <div class=frame id=escaping><div class=clip id=clip></div></div>"#,
        );
        let (_, _, scrolling_areas) = measure_boxes_css(
            &dom,
            &Url::parse("https://example.test/").unwrap(),
            Viewport::new(125.0, 160.0),
            &[],
            &HashMap::new(),
            &HashMap::new(),
        );
        let size = |id| {
            let rect = scrolling_areas[&node_by_id(&dom, id)];
            (rect.width, rect.height)
        };
        assert_eq!(size("ordinary"), (100.0, 40.0), "no duplicate end padding");
        assert_eq!(
            size("escaping"),
            (125.0, 40.0),
            "overflow reaches its containing block"
        );
        assert_eq!(
            size("clip"),
            (23.0, 15.0),
            "out-of-flow box bypasses this clip"
        );
    }

    #[test]
    fn boxless_elements_do_not_borrow_descendant_geometry() {
        // CSSOM View #dom-element-getclientrects and CSS Display 3 #box-tree:
        // display:contents preserves descendant layout, not a principal box.
        let mut dom = Dom::parse_document(
            r#"<style>
                body { margin:0 }
                #scroller { width:30px; height:10px; overflow:auto }
                #contents, #nested { display:contents }
                #child { width:50px; height:15px }
                #hidden { display:none }
            </style><div id=scroller><div id=contents><div id=nested>
                <div id=child></div>
            </div></div></div><div id=hidden><div id=hidden-child>hidden</div></div>"#,
        );
        let base = Url::parse("https://example.test/").unwrap();
        for display in ["contents", "block", "none", "contents"] {
            let contents = node_by_id(&dom, "contents");
            dom.set_attr(contents, "style", &format!("display:{display}"));
            let (boxes, _, scrolling_areas) = measure_boxes_css(
                &dom,
                &base,
                Viewport::new(320.0, 200.0),
                &[],
                &HashMap::new(),
                &HashMap::new(),
            );
            assert_eq!(boxes.contains_key(&contents), display == "block");
            for id in ["nested", "hidden", "hidden-child"] {
                assert!(
                    !boxes.contains_key(&node_by_id(&dom, id)),
                    "{display}: {id}"
                );
            }
            let child = node_by_id(&dom, "child");
            if display == "none" {
                assert!(!boxes.contains_key(&child));
            } else {
                assert_eq!((boxes[&child].width, boxes[&child].height), (50.0, 15.0));
                let scroller = node_by_id(&dom, "scroller");
                assert_eq!(scrolling_areas[&scroller].width, 50.0);
                assert_eq!(scrolling_areas[&scroller].height, 15.0);
            }
        }
    }

    #[test]
    fn clipping_and_zero_sizes_keep_cssom_boxes_without_leaking_terminal_paint() {
        // CSS Overflow 3 #overflow-properties and CSSOM View #dom-element-getclientrects.
        let html = r#"<style>body{margin:0}</style><body>
            <div id=zero style='width:40px;height:0;overflow:hidden'>
                <div id=inside style='width:80px;height:30px'>clipped</div>
            </div>
            <div id=sr style='position:absolute;left:7px;top:9px;width:1px;height:1px;overflow:hidden;clip:rect(0,0,0,0)'>secret</div>
            <img id=empty src=empty.png style='display:block;width:0;height:0'>
            <img id=inline-empty src=empty.png style='width:0;height:0'>
            <img id=fractional src=empty.png style='width:.25px;height:.5px'>
            <img id=border src=border.png style='display:block;width:0;height:20px;border:2px solid red'>
            <p style='margin:0'>visible</p>
        </body>"#;
        let (dom, boxes) = measure(html, 40, 24);
        for (id, w, h) in [
            ("zero", 40., 0.),
            ("inside", 80., 30.),
            ("sr", 1., 1.),
            ("empty", 0., 0.),
            ("inline-empty", 0., 0.),
            ("fractional", 0.25, 0.5),
            ("border", 4., 24.),
        ] {
            let r = rect(&dom, &boxes, id);
            assert_eq!((r.width, r.height), (w, h), "{id}: {r:?}");
        }
        let sr = rect(&dom, &boxes, "sr");
        assert_eq!((sr.left, sr.top), (7., 9.));
        let out = lay(html, 40);
        for hidden in ["clipped", "secret", "empty.png", "border.png"] {
            assert!(
                absent(&out, hidden),
                "paint escaped clip/zero content box: {hidden}"
            );
        }
        find(&out, "visible");
    }

    #[test]
    fn variable_display_hides_closed_popover_from_layout() {
        // CSS Variables L1 §3 + CSS Display: substitution must happen before
        // display is interpreted, so a custom-property-backed tooltip remains
        // out of the box tree until its visibility class changes.
        let (dom, boxes) = measure(
            r#"<head><style>
                .s-popover { --_state: none; display: var(--_state) }
                .s-popover.is-visible { --_state: block }
            </style></head>
            <body style="margin:0"><div id=closed class=s-popover>closed tooltip</div>
            <div id=open class="s-popover is-visible">open popover</div></body>"#,
            40,
            24,
        );
        assert!(
            !boxes.contains_key(&node_by_id(&dom, "closed")),
            "display:none removes the closed tooltip box"
        );
        assert!(
            boxes.contains_key(&node_by_id(&dom, "open")),
            "the visible state still generates a box"
        );
    }

    #[test]
    fn graphical_cssom_geometry_preserves_fractional_css_pixels() {
        let dom = Dom::parse_document(
            r#"<body style="margin:0"><div id="fractional" style="width:37.5px;height:22.25px;margin-left:3.75px"></div></body>"#,
        );
        let base = Url::parse("http://e.com/").unwrap();
        let layout = lay_out_graphical(
            &dom,
            &base,
            Viewport::new(321.25, 200.0),
            &[],
            &HashMap::new(),
            &HashMap::new(),
        );
        let rect = layout.boxes.get(&node_by_id(&dom, "fractional")).unwrap();
        assert!((rect.left - 3.75).abs() < 0.01, "{rect:?}");
        assert!((rect.width - 37.5).abs() < 0.01, "{rect:?}");
        assert!((rect.height - 22.25).abs() < 0.01, "{rect:?}");
    }

    #[test]
    fn graphical_popover_uses_the_icb_and_top_layer() {
        // HTML popovers participate in CSS Positioned Layout's top layer. An
        // absolute popover is a root sibling for containing-block and clipping
        // purposes: the positioned/overflow-hidden DOM parent must neither add
        // its offset nor clip the menu. Steam's supernav computes document-
        // space left/top before showPopover(), which exposed both mistakes.
        // The authored style overrides the UA `[popover]` inset, margin,
        // padding and border (HTML #flow-content-3) as such menus do.
        let dom = Dom::parse_document(
            r#"<body style="margin:0">
            <div style="position:relative;margin-left:300px;width:100px;height:20px;overflow:hidden">
              <div id="tip" popover="manual" data-trust-popover-open="" data-trust-top-layer="0" data-trust-hover="17"
                   style="display:block;position:absolute;left:120px;top:40px;right:auto;bottom:auto;margin:0;padding:0;border:0;width:80px;height:30px;background:red">TIP</div>
            </div>
            <div style="position:fixed;z-index:999999;left:0;top:0">ordinary overlay</div>
            <div popover="manual" data-trust-popover-open="" data-trust-top-layer="1" data-trust-hover="18"
                 style="display:block;position:fixed;left:10px;top:10px">SECOND</div>
            </body>"#,
        );
        let base = Url::parse("http://e.com/").unwrap();
        let layout = lay_out_graphical(
            &dom,
            &base,
            Viewport::new(800.0, 600.0),
            &[],
            &HashMap::new(),
            &HashMap::new(),
        );
        let tip = node_by_id(&dom, "tip");
        let tip_rect = layout.boxes.get(&tip).expect("popover box");
        assert!((tip_rect.left - 120.0).abs() < 0.01, "{tip_rect:?}");
        assert!((tip_rect.top - 40.0).abs() < 0.01, "{tip_rect:?}");
        assert_eq!(
            layout
                .paint
                .top_layer
                .iter()
                .map(|entry| entry.fixed)
                .collect::<Vec<_>>(),
            vec![true, false, true, true],
            "absolute and fixed entries retain one shared top-layer order, each \
             below its fixed ::backdrop (CSS Position 4 #backdrop)"
        );
        assert!(
            layout.paint.primitives.iter().all(|command| !matches!(
                command,
                crate::render::DisplayCommand::HitRegion(region) if region.actor == Some(17)
            )),
            "top-layer commands must not remain in document paint"
        );
        assert!(
            layout
                .paint
                .top_layer
                .iter()
                .flat_map(|entry| &entry.primitives)
                .any(|command| matches!(command,
                    crate::render::DisplayCommand::HitRegion(region) if region.actor == Some(17)
                )),
            "popover paints in the dedicated post-document layer"
        );
    }

    #[test]
    fn positioned_siblings_keep_geometry_and_paint_order_after_top_layer_extraction() {
        // CSS Position 3 #def-cb and CSS 2 Appendix E: these z-index:0
        // siblings overlap at the same coordinates but use different
        // containing blocks. A promoted sibling paints in its own layer.
        let dom = Dom::parse_document(
            r#"<style>
                body { margin: 0 }
                #host { position: relative; margin: 20px; width: 100px }
                .flow { height: 12px }
                .positioned { z-index: 0; width: 16px; height: 16px }
                .absolute { position: absolute; top: 6px; left: 8px }
                #fixed { position: fixed; top: 26px; left: 28px }
                #tip { display: block; position: absolute; inset: 40px auto auto 80px;
                       margin: 0; padding: 0; border: 0; width: 16px; height: 16px }
            </style>
            <div id="host">
                <div class="flow"></div>
                <div id="before" class="positioned absolute" data-trust-hover="17"></div>
                <div id="tip" popover="manual" data-trust-popover-open="" data-trust-top-layer="0"
                     data-trust-hover="18"></div>
                <div id="fixed" class="positioned" data-trust-hover="19"></div>
                <div id="after" class="positioned absolute" data-trust-hover="20"></div>
                <div id="following" class="flow"></div>
            </div>"#,
        );
        let base = Url::parse("http://e.com/").unwrap();
        let layout = lay_out_graphical(
            &dom,
            &base,
            Viewport::new(200.0, 100.0),
            &[],
            &HashMap::new(),
            &HashMap::new(),
        );
        let position = |id| {
            let rect = &layout.boxes[&node_by_id(&dom, id)];
            (rect.left, rect.top)
        };
        for id in ["before", "fixed", "after"] {
            assert_eq!(position(id), (28.0, 26.0), "{id}");
        }
        assert_eq!(position("tip"), (80.0, 40.0));
        assert_eq!(position("following"), (20.0, 32.0));
        let actors = |commands: &[crate::render::DisplayCommand]| {
            commands
                .iter()
                .filter_map(|command| match command {
                    crate::render::DisplayCommand::HitRegion(region) => region.actor,
                    _ => None,
                })
                .collect::<Vec<_>>()
        };
        assert_eq!(actors(&layout.paint.primitives), [17, 19, 20]);
        assert_eq!(
            actors(&layout.paint.top_layer.last().unwrap().primitives),
            [18]
        );
    }

    #[test]
    fn nested_dialog_stays_centered_after_a_static_relayout() {
        let mut live = Dom::parse_document(
            r#"<!doctype html><body style="margin:0"><iframe id=f style="display:block;width:50%;height:160px;border:0"></iframe>"#,
        );
        let frame = live.get_by_id("f").unwrap();
        live.install_frame_document(frame,r#"<!doctype html><body style="margin:0"><dialog id=d open style="width:60px;height:40px;border:0;padding:0">ok</dialog></body>"#,"https://frame.test/").unwrap();
        let id = live.get_by_id("d").unwrap();
        live.set_dialog_modal(id, true);
        let snapshot =
            Dom::parse_document(&live.serialize_live(crate::dom::DOCUMENT, &Default::default()));
        let base = Url::parse("https://top.test/").unwrap();
        for (dom, width) in [(&live, 500.), (&snapshot, 700.)] {
            let layout = lay_out_graphical(
                dom,
                &base,
                Viewport::new(width, 400.),
                &[],
                &HashMap::new(),
                &HashMap::new(),
            );
            let dialog = layout.boxes[&dom.get_by_id("d").unwrap()];
            assert!(layout.paint.top_layer.is_empty());
            assert_eq!(
                (dialog.left, dialog.top),
                (f64::from(width) * 0.25 - 30., 60.)
            );
        }
    }

    #[test]
    fn nested_dialog_and_backdrop_stay_in_the_child_viewport() {
        use crate::render::{CssRect, DisplayCommand, PaintBrush, PaintColor, PaintShape};
        // CSS Position 4 #top-styling. The nested document's top layer
        // ignores the dialog's own transformed and clipped ancestors.
        let mut dom = Dom::parse_document(
            r#"<!doctype html><body style="margin:0">
            <iframe style="display:block;width:200px;height:100px;margin-left:40px;border:3px solid"></iframe></body>"#,
        );
        let frame = dom
            .descendants(dom.document())
            .find(|&id| dom.tag_name(id) == Some("iframe"))
            .unwrap();
        dom.install_frame_document(frame,r#"<!doctype html>
            <style>dialog::backdrop{background:rgb(6,7,8)}</style>
            <body style="margin:0">
            <div style="overflow:hidden;transform:translate(80px);width:2px;height:4px">
              <dialog open data-trust-modal="" data-trust-blocking="" data-trust-top-layer="0"
                  style="margin:auto;border:0;padding:0;width:60px;height:30px;background:rgb(12,34,56)"></dialog>
            </div>
            <div style="position:fixed;inset:0;z-index:2147483647;background:rgb(77,88,99)"></div>
            </body>"#,"https://frame.test/").unwrap();
        let base = Url::parse("https://top.test/").unwrap();
        let layout = lay_out_graphical(
            &dom,
            &base,
            Viewport::new(700., 500.),
            &[],
            &HashMap::new(),
            &HashMap::new(),
        );
        assert!(
            layout.paint.top_layer.is_empty(),
            "child layers must not escape into the parent"
        );
        let fill = |color| {
            layout
                .paint
                .primitives
                .iter()
                .enumerate()
                .find_map(|(index, command)| match command {
                    DisplayCommand::Fill {
                        shape: PaintShape::Rect(r),
                        brush: PaintBrush::Solid(c),
                    } if *c == color => Some((index, *r)),
                    _ => None,
                })
                .unwrap_or_else(|| panic!("missing {color:?}"))
        };
        let (dialog, bounds) = fill(PaintColor::Rgba(12, 34, 56, 255));
        let (backdrop, covered) = fill(PaintColor::Rgba(6, 7, 8, 255));
        let (ordinary, _) = fill(PaintColor::Rgba(77, 88, 99, 255));
        assert_eq!(covered, CssRect::new(43., 3., 200., 100.));
        assert_eq!(bounds, CssRect::new(113., 38., 60., 30.));
        assert!(ordinary < backdrop && backdrop < dialog);
    }

    #[test]
    fn modal_dialog_centers_over_its_backdrop_and_the_inert_page_has_no_hit_regions() {
        use crate::render::{CssRect, DisplayCommand, PaintBrush, PaintColor, PaintShape};

        // HTML #flow-content-3 (`dialog:modal`), CSS Position 4 #top-layer and
        // #backdrop, HTML #modal-dialogs-and-inert-subtrees (local WHATWG HTML
        // c4aab9ee4477, csswg-drafts 5e83e63e7561): the modal dialog is a fixed,
        // centered root sibling painted after its viewport-sized ::backdrop,
        // whose hits target the dialog. The blocked page is inert. The
        // dialog's clip and overflow confine its own paint and contents.
        let dom = Dom::parse_document(
            r#"<html data-trust-blocked=""><style>
            dialog::backdrop { background: rgba(20, 10, 30, 0.4) }
            </style><body style="margin:0">
            <button id="out" data-trust-hover="5">outside</button>
            <dialog id="d" open data-trust-modal="" data-trust-blocking="" data-trust-top-layer="0"
                    data-trust-hover="7" style="width:200px;height:100px;padding:0;border:0;
                    overflow:hidden;clip:rect(0px,200px,100px,0px)">
              <button id="in" data-trust-hover="8">inside</button></dialog>
            </body></html>"#,
        );
        let base = Url::parse("http://e.com/").unwrap();
        let layout = lay_out_graphical(
            &dom,
            &base,
            Viewport::new(800.0, 600.0),
            &[],
            &HashMap::new(),
            &HashMap::new(),
        );
        let dialog = layout
            .boxes
            .get(&node_by_id(&dom, "d"))
            .expect("dialog box");
        assert!((dialog.left - 300.0).abs() < 0.01, "{dialog:?}");
        assert!((dialog.top - 250.0).abs() < 0.01, "{dialog:?}");
        assert_eq!(layout.paint.top_layer.len(), 2, "backdrop, then the dialog");
        let hits = |primitives: &[DisplayCommand], actor: usize| {
            primitives.iter().any(|command| {
                matches!(command,
                DisplayCommand::HitRegion(region) if region.actor == Some(actor))
            })
        };
        let backdrop = &layout.paint.top_layer[0].primitives;
        assert!(
            backdrop.iter().any(|command| matches!(command,
                DisplayCommand::Fill {
                    shape: PaintShape::Rect(rect),
                    brush: PaintBrush::Solid(PaintColor::Rgba(20, 10, 30, 102)),
                } if *rect == CssRect::new(0.0, 0.0, 800.0, 600.0))),
            "the backdrop paints its tint across the viewport"
        );
        assert!(
            backdrop.iter().all(|command| !matches!(
                command,
                DisplayCommand::PushClip(_) | DisplayCommand::BeginScroll(_)
            )),
            "the dialog's overflow and legacy clip do not apply to the backdrop"
        );
        assert!(
            backdrop.iter().any(|command| matches!(command,
                DisplayCommand::HitRegion(region)
                    if region.actor == Some(7) && region.scroll_target.is_none()
                    && region.rect.width >= 800.0 && region.rect.height >= 600.0)),
            "the ::backdrop covers the viewport and targets its dialog"
        );
        assert!(hits(&layout.paint.top_layer[1].primitives, 8));
        assert!(
            !hits(&layout.paint.primitives, 5)
                && layout
                    .paint
                    .top_layer
                    .iter()
                    .all(|entry| !hits(&entry.primitives, 5)),
            "inert content is not hit-testable"
        );
    }

    #[test]
    fn graphical_paint_replay_matches_full_layout_without_changing_geometry() {
        let mut dom = Dom::parse_document(
            r#"<body style="margin:0"><a id="link" data-trust-paint-node="42" style="color:red;background-color:#fee">paint me</a><p>stable sibling</p></body>"#,
        );
        let base = Url::parse("http://e.com/").unwrap();
        let viewport = Viewport::new(640.0, 480.0);
        let mut retained =
            lay_out_graphical(&dom, &base, viewport, &[], &HashMap::new(), &HashMap::new());
        assert_eq!(retained.paint_boundaries.len(), 1);
        assert_eq!(retained.paint_boundaries[0].actor, 42);
        let original_boxes = retained.boxes.clone();
        let link = node_by_id(&dom, "link");
        dom.set_attr(
            link,
            "style",
            "color:blue;background-color:#eef;text-decoration-color:green",
        );

        assert!(repaint_graphical(
            &mut retained,
            &dom,
            &base,
            &HashMap::new(),
            &HashMap::new(),
        ));
        let full = lay_out_graphical(&dom, &base, viewport, &[], &HashMap::new(), &HashMap::new());
        assert_eq!(retained.boxes, original_boxes);
        assert_eq!(retained.boxes, full.boxes);
        assert_eq!(retained.paint.primitives, full.paint.primitives);
        assert_eq!(retained.paint.lines, full.paint.lines);
        assert_eq!(retained.paint.image_requests, full.paint.image_requests);
        assert_eq!(retained.boundaries, full.boundaries);
    }

    #[test]
    fn table_cell_alignment_does_not_leak_into_nested_inline_baselines() {
        let mut offsets = Vec::new();
        for alignment in ["top", "middle", "bottom"] {
            let dom = Dom::parse_document(&format!(
                r#"<!doctype html><style>
            body{{margin:0}} table{{border-collapse:collapse}}td{{padding:0;vertical-align:{alignment}}}
            .line{{display:inline-block;font:18px/20px sans-serif;white-space:nowrap}}
            input{{width:40px;height:40px;padding:0;border:0;margin:0;font:inherit;transform:scale(.5)}}
            #icon{{display:inline-block}} img{{width:18px;height:18px}}
            </style><table><tr><td><div class=line><input id=control type=button value=""><span id=icon><img id=image src=icon.png></span></div></td><td><div style="height:100px;width:1px"></div></td></tr></table>"#
            ));
            let base = Url::parse("https://example.test/").unwrap();
            let (forms, controls) = crate::http::extract_forms_arena(&dom, &base, None);
            let layout = lay_out_graphical(
                &dom,
                &base,
                Viewport::new(640., 480.),
                &forms,
                &controls,
                &HashMap::new(),
            );
            let control = layout
                .paint_cache
                .as_ref()
                .unwrap()
                .fragments
                .layout_border_box(&dom, node_by_id(&dom, "control"))
                .unwrap();
            assert_eq!(
                rect(&dom, &layout.boxes, "control").width,
                control.width / 2.
            );
            let icon = rect(&dom, &layout.boxes, "icon");
            let offset = icon.top - control.top;
            assert!(
                (5. ..15.).contains(&offset),
                "{alignment}: {offset}, {control:?} {icon:?}"
            );
            offsets.push(offset);
        }
        for offset in &offsets[1..] {
            assert!((offset - offsets[0]).abs() < 0.01, "{offsets:?}");
        }
    }

    #[test]
    fn graphical_inline_replaced_transforms_preserve_flow_and_scale_hits() {
        use crate::core::{CssPoint, CssSize};
        let dom = Dom::parse_document(
            r#"<!doctype html><style>
            body { margin:0 } form { margin:0; font:16px/40px sans-serif }
            input,img { width:40px; height:40px; padding:0; border:0;
                margin:0 5px; vertical-align:top; transform:scale(.5) }
            input { background:linear-gradient(red,blue); color:transparent }
            </style><form><input id=control type=submit value=Go><img id=image src=sample.png><span id=after>after</span></form>"#,
        );
        let base = Url::parse("https://example.test/").unwrap();
        let (forms, controls) = crate::http::extract_forms_arena(&dom, &base, None);
        let layout = lay_out_graphical(
            &dom,
            &base,
            Viewport::new(640., 480.),
            &forms,
            &controls,
            &HashMap::new(),
        );
        let control = rect(&dom, &layout.boxes, "control");
        let image = rect(&dom, &layout.boxes, "image");
        assert_eq!(
            (control.left, control.top, control.width, control.height),
            (15., 10., 20., 20.)
        );
        assert_eq!(
            (image.left, image.top, image.width, image.height),
            (65., 10., 20., 20.)
        );
        assert_eq!(rect(&dom, &layout.boxes, "after").left, 100.);
        for (name, rect) in [("control", control), ("image", image)] {
            let node = node_by_id(&dom, name);
            let untransformed = layout
                .paint_cache
                .as_ref()
                .unwrap()
                .fragments
                .layout_border_box(&dom, node)
                .unwrap();
            assert_eq!(
                (
                    untransformed.left,
                    untransformed.top,
                    untransformed.width,
                    untransformed.height
                ),
                (rect.left - 10., 0., 40., 40.),
                "{name}: offset geometry ignores the transform"
            );
            let hits = crate::render::page_element_hits_at(
                &layout.paint,
                CssSize::new(640., 480.),
                CssPoint::default(),
                CssPoint::new(rect.left as f32 + 18., 28.),
            );
            let hit = hits
                .iter()
                .filter(|hit| hit.node == node)
                .max_by(|a, b| a.rect.width.total_cmp(&b.rect.width))
                .unwrap();
            assert_eq!(hit.rect.width, 20., "{name}");
            assert_eq!(hit.rect.height, 20., "{name}");
            assert_eq!(hit.rect.x, rect.left as f32, "{name}");
            assert_eq!(hit.rect.y, 10., "{name}");
        }
    }

    #[test]
    fn intrinsic_widths_resolve_inline_image_percentage_heights_against_a_definite_height() {
        // css-sizing-3 #cyclic-percentage-contribution: a percentage height
        // against a definite containing block is not cyclic, so a 200%-tall
        // 568x120 image in a 40px-tall float is 80px tall and contributes
        // 568 * 80 / 120 px (Chromium: 379), not its natural 568px.
        let mut images = HashMap::new();
        images.insert("http://e.com/i.gif".to_string(), (568u32, 120u32));
        for (style, width) in [("height:200%", 378.67), ("", 568.0)] {
            let html = format!(
                r#"<body style="margin:0"><div id=d style="height:40px;float:left"><img src="i.gif" style="{style}"></div></body>"#
            );
            let dom = Dom::parse_document(&html);
            let layout = lay_graphical(&html, 1000.0, &images);
            let d = layout.boxes[&dom.get_by_id("d").unwrap()];
            assert!((d.width - width).abs() < 0.01, "{style}: {}", d.width);
        }
        // The same through a flex item's own `height:100%` of a definite
        // 40px row (featherfae.neocities.org's banners; Chromium: 379px).
        let html = r#"<body style="margin:0"><nav style="display:flex;height:40px;justify-content:center"><div id=d style="height:100%"><img src="i.gif" height=200% style="max-width:100%"></div></nav></body>"#;
        let dom = Dom::parse_document(html);
        let layout = lay_graphical(html, 1000.0, &images);
        let d = layout.boxes[&dom.get_by_id("d").unwrap()];
        assert!((d.width - 378.67).abs() < 0.01, "flex item: {}", d.width);
    }

    #[test]
    fn intrinsic_widths_resolve_block_image_percentage_heights_against_a_definite_height() {
        // css-sizing-3 #cyclic-percentage-contribution for a block-level
        // image: its `height:100%` of a definite 400px wrapper is not cyclic,
        // so the 600x900 cover contributes 400 * 600 / 900 px, not its natural
        // width capped by the card's `max-width:340px` (ziggurat.games' slick
        // cover carousel left 73px gaps; Chromium: 282.66px floats).
        let mut images = HashMap::new();
        images.insert("http://e.com/c.png".to_string(), (600u32, 900u32));
        for display in ["block", "inline-block"] {
            for image in [
                "display:block",
                "display:block;max-width:100%",
                "float:left",
            ] {
                let html = format!(
                    r#"<body style="margin:0"><div id=s style="float:left;padding-left:16px"><a style="display:{display};width:100%;max-width:340px;height:400px"><div style="height:100%"><img src="c.png" style="height:100%;{image}"></div></a></div></body>"#
                );
                let dom = Dom::parse_document(&html);
                let layout = lay_graphical(&html, 5000.0, &images);
                let s = layout.boxes[&dom.get_by_id("s").unwrap()];
                assert!(
                    (s.width - 282.67).abs() < 0.01,
                    "{display} {image}: {}",
                    s.width
                );
            }
        }
        // A percentage of an indefinite height stays cyclic (auto): the
        // natural width, capped by the card.
        let html = r#"<body style="margin:0"><div id=s style="float:left"><a style="display:block;width:100%;max-width:340px"><img src="c.png" style="height:100%;display:block"></a></div></body>"#;
        let dom = Dom::parse_document(html);
        let layout = lay_graphical(html, 5000.0, &images);
        let s = layout.boxes[&dom.get_by_id("s").unwrap()];
        assert!((s.width - 340.0).abs() < 0.01, "indefinite: {}", s.width);
    }

    #[test]
    fn inline_replaced_images_paint_their_background_and_border() {
        // CSS 2 Appendix E step 7.2.1: each box in a line box paints its
        // background and border, then an inline-level replaced element its
        // content. shadok.neocities.org's `img.border` profile picture lost
        // its 5px black frame; display:block and opacity images kept theirs.
        let mut images = HashMap::new();
        images.insert("http://e.com/i.png".to_string(), (50u32, 50u32));
        let fills = |style: &str, color: (u8, u8, u8)| {
            let html = format!(
                r#"<body style="margin:0"><img src="i.png" style="width:100px;{style}"></body>"#
            );
            let layout = lay_graphical(&html, 400.0, &images);
            let image = layout
                .paint
                .primitives
                .iter()
                .position(|command| matches!(command, crate::render::DisplayCommand::Image { .. }))
                .expect("image");
            let fills: Vec<usize> = layout
                .paint
                .primitives
                .iter()
                .enumerate()
                .filter(|(_, command)| {
                    matches!(
                        command,
                        crate::render::DisplayCommand::Fill {
                            brush: crate::render::PaintBrush::Solid(
                                crate::render::PaintColor::Rgba(r, g, b, 255)
                            ),
                            ..
                        } if (*r, *g, *b) == color
                    )
                })
                .map(|(index, _)| index)
                .collect();
            assert!(
                fills.iter().all(|&index| index < image),
                "{style}: decorations paint under the content"
            );
            fills.len()
        };
        let inline = fills("border:5px solid red;border-radius:10px", (255, 0, 0));
        assert!(inline > 0, "the inline image's border must paint");
        assert_eq!(
            inline,
            fills(
                "display:block;border:5px solid red;border-radius:10px",
                (255, 0, 0)
            ),
            "inline and block images paint the same border once"
        );
        assert_eq!(fills("background:blue;padding:3px", (0, 0, 255)), 1);
    }

    #[test]
    fn graphical_empty_positioned_pseudo_paints_border_and_transform() {
        // CSS Pseudo 4 §4.1: content:"" still generates a fully styleable
        // box. Steam draws its discounted-price slash as an absolutely
        // positioned, skewed bottom border on precisely this kind of
        // `::before`; generated fragments have no DOM node, but must retain
        // the pseudo's own computed paint style.
        let layout = lay_graphical(
            r#"<head><style>
               #price { position:relative;display:inline-block;font-size:20px }
               #price::before { content:"";position:absolute;left:0;right:0;top:43%;
                 border-bottom:1.5px solid rgb(115,136,149);transform:skewY(-8deg) }
               </style></head><body style="margin:0"><span id=price>79.99€</span></body>"#,
            400.0,
            &HashMap::new(),
        );
        assert!(
            layout.paint.primitives.iter().any(|command| matches!(
                command,
                crate::render::DisplayCommand::Fill {
                    shape: crate::render::PaintShape::Path(path),
                    brush: crate::render::PaintBrush::Solid(
                        crate::render::PaintColor::Rgba(115, 136, 149, 255)
                    ),
                } if !path.is_empty()
            )),
            "the empty generated box must paint its authored bottom border"
        );
        assert!(
            layout.paint.primitives.iter().any(|command| matches!(
                command,
                crate::render::DisplayCommand::PushTransform(matrix)
                    if (matrix.0[1] - (-8.0f32).to_radians().tan()).abs() < 0.01
            )),
            "the generated border must retain its skew transform"
        );
    }

    #[test]
    fn graphical_paint_replay_updates_visibility_and_pointer_eligibility() {
        let mut dom = Dom::parse_document(
            r#"<body style="margin:0"><a id="link" href="/next" data-trust-hover="42" data-trust-paint-node="42" style="visibility:hidden;pointer-events:none">paint me</a></body>"#,
        );
        let base = Url::parse("http://e.com/").unwrap();
        let viewport = Viewport::new(320.0, 200.0);
        let mut retained =
            lay_out_graphical(&dom, &base, viewport, &[], &HashMap::new(), &HashMap::new());
        let link = node_by_id(&dom, "link");
        dom.set_attr(
            link,
            "style",
            "visibility:visible;pointer-events:auto;text-decoration-line:underline",
        );
        assert!(repaint_graphical(
            &mut retained,
            &dom,
            &base,
            &HashMap::new(),
            &HashMap::new(),
        ));
        let full = lay_out_graphical(&dom, &base, viewport, &[], &HashMap::new(), &HashMap::new());
        assert_eq!(retained.paint.primitives, full.paint.primitives);
        assert!(retained.paint.primitives.iter().any(|command| matches!(
            command,
            crate::render::DisplayCommand::GlyphRun { shaped, .. } if shaped.underline
        )));
        assert!(retained.paint.primitives.iter().any(|command| matches!(
            command,
            crate::render::DisplayCommand::HitRegion(region) if region.actor == Some(42)
        )));
    }

    #[test]
    fn graphical_link_descendants_keep_element_pointer_targets() {
        // Pointer Events target determination starts with the rendered hit-test
        // target, while DOM dispatch separately walks that target's event path
        // to choose an ancestor activation target. Text itself does not
        // generate an element box: glyphs target their generating element, but
        // an <img> remains its own target. In both cases the inherited link
        // still identifies the enclosing anchor's default action.
        let mut dom = Dom::parse_document(
            r#"<body style="margin:0"><a id=tile href="/details/item">
                 <img id=thumb src="data:image/gif;base64,R0lGODlhAQABAIAAAAAAAP///ywAAAAAAQABAAACAUwAOw=="
                      width=40 height=30><span id=title>VHS Movies</span>
               </a></body>"#,
        );
        let anchor = node_by_id(&dom, "tile");
        let image = node_by_id(&dom, "thumb");
        let title = node_by_id(&dom, "title");
        dom.set_render_clickables(std::collections::HashSet::from([anchor]), true);
        let base = Url::parse("https://archive.example/details/collection").unwrap();
        let layout = lay_out_graphical(
            &dom,
            &base,
            Viewport::new(320.0, 200.0),
            &[],
            &HashMap::new(),
            &HashMap::new(),
        );

        let linked_hits: Vec<_> = layout
            .paint
            .primitives
            .iter()
            .filter_map(|command| match command {
                crate::render::DisplayCommand::HitRegion(region) if region.link.is_some() => {
                    Some(region)
                }
                _ => None,
            })
            .collect();
        let text_hit = layout
            .paint
            .primitives
            .iter()
            .find_map(|command| match command {
                crate::render::DisplayCommand::HitRegion(region)
                    if region.node == title
                        && matches!(region.link,
                            Some(crate::doc::Link::JsClick { node, ref href })
                                if node == anchor && href == "/details/item") =>
                {
                    Some(region)
                }
                _ => None,
            })
            .unwrap_or_else(|| {
                panic!("linked text hit region: anchor={anchor} title={title} hits={linked_hits:?}")
            });
        assert_eq!(
            text_hit.actor,
            Some(title),
            "glyph hit testing targets the element which generated the text box"
        );

        let image_hit = layout
            .paint
            .primitives
            .iter()
            .find_map(|command| match command {
                crate::render::DisplayCommand::HitRegion(region)
                    if region.node == image
                        && matches!(region.link,
                            Some(crate::doc::Link::JsClick { node, ref href })
                                if node == anchor && href == "/details/item") =>
                {
                    Some(region)
                }
                _ => None,
            })
            .expect("linked image hit region");
        assert_eq!(image_hit.actor, Some(image));
    }

    #[test]
    fn graphical_text_shadow_retains_front_to_back_layers_without_reflow() {
        let html = r#"<body style="margin:0"><span style="color:rgb(1,2,3);
            text-shadow:rgb(255,255,255) 3px 0 0,
                        rgb(4,5,6) -2px 1px 0">outlined</span></body>"#;
        let layout = lay_graphical(html, 320.0, &HashMap::new());
        let (shaped, shadows) = layout
            .paint
            .primitives
            .iter()
            .find_map(|command| match command {
                crate::render::DisplayCommand::GlyphRun {
                    shaped, shadows, ..
                } if shaped.text == "outlined" => Some((shaped, shadows)),
                _ => None,
            })
            .expect("outlined glyph run");
        assert_eq!(shadows.len(), 2);
        assert_eq!(
            shadows[0].color,
            crate::render::PaintColor::Rgba(255, 255, 255, 255)
        );
        assert_eq!(shadows[0].offset, crate::core::CssPoint::new(3.0, 0.0));
        assert_eq!(
            shadows[1].color,
            crate::render::PaintColor::Rgba(4, 5, 6, 255)
        );
        assert_eq!(shadows[1].offset, crate::core::CssPoint::new(-2.0, 1.0));
        assert_eq!(
            shaped.advance,
            crate::text::shape("outlined", &crate::text::TextStyle::default()).advance,
            "text-shadow is ink overflow and must not alter layout"
        );
    }

    #[test]
    fn unavailable_images_without_alt_text_are_empty_replaced_boxes() {
        // HTML Rendering #images-3: an image that is loading, has no alt
        // attribute, or represents nothing is a replaced element with no
        // content (zero natural dimensions). It still sits on the baseline
        // of a line box, which takes the strut's height, as in Gecko and
        // Blink. Dimensions still apply. The quirks-mode line height
        // calculation quirk leaves such a line without a strut.
        let dom = Dom::parse_document(
            r#"<!doctype html><body style="margin:0;font:16px/20px sans-serif">
               <div id=a><img id=ia src="pending.png"></div>
               <div id=b><img id=ib src="pending.png" alt="" loading=lazy></div>
               <div id=c><img id=ic src="pending.png" width=30 height=10></div>
               <div id=d>after</div></body>"#,
        );
        let base = Url::parse("https://example.test/").unwrap();
        let layout = lay_out_graphical(
            &dom,
            &base,
            Viewport::new(800.0, 600.0),
            &[],
            &HashMap::new(),
            &HashMap::new(),
        );
        let rect = |id: &str| layout.boxes[&node_by_id(&dom, id)];
        for (block, image) in [("a", "ia"), ("b", "ib")] {
            assert!((rect(block).height - 20.0).abs() < 0.5, "{:?}", rect(block));
            let image = rect(image);
            assert_eq!((image.width, image.height), (0.0, 0.0), "{image:?}");
            assert!(
                image.top > rect(block).top + 10.0,
                "on the baseline: {image:?}"
            );
        }
        assert_eq!((rect("ic").width, rect("ic").height), (30.0, 10.0));
        assert!((rect("d").top - 60.0).abs() < 0.5, "{:?}", rect("d"));

        let quirks = Dom::parse_document(
            r#"<body style="margin:0;font:16px/20px sans-serif"><div id=a><img src="pending.png"></div></body>"#,
        );
        let layout = lay_out_graphical(
            &quirks,
            &base,
            Viewport::new(800.0, 600.0),
            &[],
            &HashMap::new(),
            &HashMap::new(),
        );
        assert_eq!(layout.boxes[&node_by_id(&quirks, "a")].height, 0.0);
    }

    #[test]
    fn horizontal_marquees_have_no_min_content_width() {
        // HTML Rendering #the-marquee-element-2 slides the contents across
        // the box; Gecko and Blink give a horizontal marquee a zero
        // min-content width and its contents' max-content width. A vertical
        // marquee keeps its contents' min-content width (as in Blink).
        let tiles = "<span style='display:inline-block;width:88px;height:31px'></span>".repeat(10);
        let dom = Dom::parse_document(&format!(
            r#"<body style="margin:0">
               <div id=min style="width:min-content"><marquee style="padding:0 5px">{tiles}</marquee></div>
               <div id=max style="width:max-content"><marquee>{tiles}</marquee></div>
               <div id=up style="width:min-content"><marquee direction=up>{tiles}</marquee></div>
               <div id=row style="display:flex;width:600px">
                 <section id=main style="width:100%;display:flex"><marquee>{tiles}</marquee></section>
                 <aside id=side style="width:100%;min-width:200px;max-width:200px">aside</aside>
               </div></body>"#
        ));
        let base = Url::parse("https://example.test/").unwrap();
        let layout = lay_out_graphical(
            &dom,
            &base,
            Viewport::new(800.0, 600.0),
            &[],
            &HashMap::new(),
            &HashMap::new(),
        );
        let rect = |id: &str| layout.boxes[&node_by_id(&dom, id)];
        assert!((rect("min").width - 10.0).abs() < 0.5, "{:?}", rect("min"));
        assert!(rect("max").width > 880.0 - 0.5, "{:?}", rect("max"));
        assert!((rect("up").width - 88.0).abs() < 0.5, "{:?}", rect("up"));
        assert!(
            (rect("main").width - 400.0).abs() < 0.5,
            "{:?}",
            rect("main")
        );
        assert!(
            (rect("side").left - 400.0).abs() < 0.5,
            "{:?}",
            rect("side")
        );
    }

    #[test]
    fn graphical_marquee_uses_html_ua_viewport_and_wraps_descendant_paint() {
        let dom = Dom::parse_document(
            r#"<body style="margin:0"><marquee id=m direction=right scrollamount=+9px
               scrolldelay=20ms loop=7x style="width:200px;overflow:visible"><span id=tile
               style="display:inline-block;background:#123456">moving</span></marquee><div
               id=after style="width:40px;height:20px;background:#654321"></div></body>"#,
        );
        let marquee = node_by_id(&dom, "m");
        assert_eq!(
            dom.effective_display(marquee).as_deref(),
            Some("inline-block")
        );
        assert_eq!(
            dom.computed_value_resolved(marquee, "overflow").as_deref(),
            Some("hidden"),
            "HTML's UA-important marquee clip beats author overflow"
        );
        let base = Url::parse("https://example.test/").unwrap();
        let layout = lay_out_graphical(
            &dom,
            &base,
            Viewport::new(320.0, 200.0),
            &[],
            &HashMap::new(),
            &HashMap::new(),
        );
        let scope = layout
            .paint
            .primitives
            .iter()
            .find_map(|command| match command {
                crate::render::DisplayCommand::BeginMarquee(scope) => Some(scope),
                _ => None,
            })
            .expect("marquee translation scope");
        assert_eq!(scope.direction, crate::render::MarqueeDirection::Right);
        assert_eq!(scope.scroll_distance, 9.0);
        assert_eq!(scope.loop_count, Some(7));
        assert_eq!(
            scope.scroll_interval_seconds, 0.06,
            "sub-60ms delay is clamped without truespeed"
        );
        assert!((scope.viewport.width - 200.0).abs() < 0.1, "{scope:?}");

        let fill = layout
            .paint
            .primitives
            .iter()
            .position(|command| {
                matches!(
                    command,
                    crate::render::DisplayCommand::Fill {
                        brush: crate::render::PaintBrush::Solid(crate::render::PaintColor::Rgba(
                            0x12, 0x34, 0x56, 0xff
                        )),
                        ..
                    }
                )
            })
            .expect("descendant box background");
        assert!(
            layout.paint.primitives[..fill]
                .iter()
                .rposition(|command| matches!(
                    command,
                    crate::render::DisplayCommand::BeginMarquee(_)
                ))
                .is_some()
                && layout.paint.primitives[fill + 1..]
                    .iter()
                    .position(|command| matches!(
                        command,
                        crate::render::DisplayCommand::EndMarquee
                    ))
                    .is_some(),
            "the marquee must translate complete descendant box paint"
        );

        let after = node_by_id(&dom, "after");
        let mut marquee_depth = 0usize;
        let mut found_after = false;
        for command in &layout.paint.primitives {
            match command {
                crate::render::DisplayCommand::BeginMarquee(_) => marquee_depth += 1,
                crate::render::DisplayCommand::EndMarquee => marquee_depth -= 1,
                crate::render::DisplayCommand::HitRegion(region) if region.node == after => {
                    assert_eq!(
                        marquee_depth, 0,
                        "a following sibling must not inherit the marquee transform or clip"
                    );
                    found_after = true;
                }
                _ => {}
            }
        }
        assert!(
            found_after,
            "following sibling must remain in the display list"
        );

        let direct = Dom::parse_document(
            r#"<body style="margin:0"><div style="width:200px"><marquee>short text</marquee><br><marquee style="width:80px">fixed</marquee></div></body>"#,
        );
        let direct_layout = lay_out_graphical(
            &direct,
            &base,
            Viewport::new(320.0, 200.0),
            &[],
            &HashMap::new(),
            &HashMap::new(),
        );
        let direct_scope = direct_layout
            .paint
            .primitives
            .iter()
            .find_map(|command| match command {
                crate::render::DisplayCommand::BeginMarquee(scope) => Some(scope),
                _ => None,
            })
            .expect("direct-text marquee translation scope");
        assert!(
            (direct_scope.viewport.width - 200.0).abs() < 0.1,
            "{direct_scope:?}"
        );
        assert!(
            direct_scope.content.width < direct_scope.viewport.width / 2.0,
            "marquee travel uses the direct text's content extent, not the full line box: {direct_scope:?}"
        );
        let authored_scope = direct_layout
            .paint
            .primitives
            .iter()
            .filter_map(|command| match command {
                crate::render::DisplayCommand::BeginMarquee(scope) => Some(scope),
                _ => None,
            })
            .find(|scope| (scope.viewport.width - 80.0).abs() < 0.1)
            .expect("an authored marquee width must still win over the auto-width behavior");
        assert!(authored_scope.content.width < authored_scope.viewport.width);
    }

    #[test]
    fn graphical_background_images_use_intrinsic_size_and_repeat() {
        let dom = Dom::parse_document(
            r#"<html style="margin:0;background-image:url('/tile.webp');background-repeat:repeat"><body style="margin:0;background:transparent"><div style="height:36px"></div></body></html>"#,
        );
        let base = Url::parse("https://example.test/").unwrap();
        let mut images = HashMap::new();
        images.insert("https://example.test/tile.webp".to_string(), (16, 12));
        let layout = lay_out_graphical(
            &dom,
            &base,
            Viewport::new(64.0, 36.0),
            &[],
            &HashMap::new(),
            &images,
        );
        let tiles = layout
            .paint
            .primitives
            .iter()
            .filter_map(|command| match command {
                crate::render::DisplayCommand::Image { rect, .. } => Some(*rect),
                _ => None,
            })
            .collect::<Vec<_>>();
        assert!(
            tiles.len() >= 12,
            "background should be tiled across the box"
        );
        assert!(
            tiles.iter().all(|rect| {
                (rect.width - 16.0).abs() < 0.01 && (rect.height - 12.0).abs() < 0.01
            })
        );
    }

    #[test]
    fn zero_percentage_height_preserves_the_svg_sizer_for_an_absolute_preview() {
        // CSS Sizing 3 #cyclic-percentage-contribution. The wrapper's
        // height depends on its contents. Its inherited percentage cannot
        // resolve yet, so the SVG viewBox supplies the preview's height.
        let dom = Dom::parse_document(
            r#"<!doctype html><style>
            * { margin:0 }
            a { display:block; --priority:0 }
            .preview { width:100%; height:calc(100% * var(--priority) / var(--priority)) }
            .frame { display:flex }
            .sizer { display:inline-flex; position:relative }
            .sizer, svg { width:inherit; height:inherit }
            svg { display:block; align-self:flex-start }
            figure { position:absolute; inset:0 }
            img { display:block; width:100%; height:100%; object-fit:cover }
            </style>
            <a><div class=preview><div class="preview frame"><div class=sizer>
            <svg viewBox="0 0 16 9"></svg>
            <figure><img id=photo src=photo.jpg></figure>
            </div></div></div></a><p id=caption>Caption</p>"#,
        );
        let base = Url::parse("https://example.test/").unwrap();
        let images = HashMap::from([("https://example.test/photo.jpg".to_string(), (640, 360))]);
        for (width, height) in [(320., 180.0_f32), (280., 157.5)] {
            let layout = lay_out_graphical(
                &dom,
                &base,
                Viewport::new(width, 600.),
                &[],
                &HashMap::new(),
                &images,
            );
            let photo = node_by_id(&dom, "photo");
            assert_eq!(layout.boxes[&photo].height, f64::from(height));
            assert_eq!(
                layout.boxes[&node_by_id(&dom, "caption")].top,
                f64::from(height)
            );
            // Image paint snaps the fractional edge to a whole pixel.
            assert!(layout.paint.primitives.iter().any(|cmd| matches!(
                cmd, crate::render::DisplayCommand::Image { node, rect, .. }
                if *node == photo && (rect.width, rect.height) == (width, height.round())
            )));
        }
    }

    #[test]
    fn non_replaced_aspect_ratio_sizes_an_overflow_clip_for_absolute_image() {
        // CSS Sizing 4 §§4.1–4.2: an automatic height is transferred from the
        // definite used width through the preferred ratio. The resulting box
        // is also the scrollport/clip for its absolutely positioned image.
        let dom = Dom::parse_document(
            r#"<body style="margin:0"><div id="frame" style="position:relative;width:320px;aspect-ratio:16/9;overflow:hidden"><img id="photo" src="photo.jpg" style="position:absolute;width:100%;height:100%;object-fit:cover"></div><p id="after" style="margin:0">after</p></body>"#,
        );
        let base = Url::parse("https://example.test/").unwrap();
        let mut images = HashMap::new();
        images.insert("https://example.test/photo.jpg".to_string(), (640, 360));
        let layout = lay_out_graphical(
            &dom,
            &base,
            Viewport::new(400.0, 600.0),
            &[],
            &HashMap::new(),
            &images,
        );
        let frame = layout.boxes.get(&node_by_id(&dom, "frame")).unwrap();
        let after = layout.boxes.get(&node_by_id(&dom, "after")).unwrap();
        assert_eq!((frame.width, frame.height), (320.0, 180.0));
        assert_eq!(after.top, 180.0);
        let (image, clip) = layout
            .paint
            .primitives
            .iter()
            .find_map(|command| match command {
                crate::render::DisplayCommand::Image {
                    node, rect, clip, ..
                } if *node == node_by_id(&dom, "photo") => Some((*rect, *clip)),
                _ => None,
            })
            .expect("photo paint command");
        assert_eq!((image.width, image.height), (320.0, 180.0));
        // Hidden overflow is a programmatic scrollport. Its clip surrounds
        // BeginScroll instead of being repeated inside the moving image.
        assert!(clip.is_none());
        let mut clips = Vec::new();
        let mut found = false;
        for command in &layout.paint.primitives {
            match command {
                crate::render::DisplayCommand::PushClip(shape) => clips.push(shape),
                crate::render::DisplayCommand::PopClip => {
                    clips.pop();
                }
                crate::render::DisplayCommand::Image { node, .. }
                    if *node == node_by_id(&dom, "photo") =>
                {
                    found = clips.iter().any(|shape| matches!(shape,
                        crate::render::PaintShape::Rect(rect) if *rect == crate::render::CssRect::new(0., 0., 320., 180.)));
                }
                _ => {}
            }
        }
        assert!(
            found,
            "the image must retain the stationary 320x180 scrollport clip"
        );
    }

    #[test]
    fn non_replaced_aspect_ratio_transfers_into_flex_and_grid_items() {
        // CSS Sizing 4 §§4.1–4.2 applies preferred-ratio automatic sizing in
        // every formatting context. Flexbox §9.2 additionally calls out the
        // definite cross-size transfer when finding an item's main size. Ars'
        // responsive story cards use this exact column-flex ratio-box shape.
        for display in [
            "display:flex;flex-direction:column",
            "display:grid;grid-template-columns:320px",
        ] {
            let html = format!(
                r#"<body style="margin:0"><div style="{display};width:320px"><div id="frame" style="position:relative;width:100%;aspect-ratio:16/9;flex-shrink:0;overflow:hidden"><img id="photo" src="photo.jpg" style="position:absolute;width:100%;height:100%;object-fit:cover"></div><p id="after" style="margin:0">after</p></div></body>"#,
            );
            let dom = Dom::parse_document(&html);
            let base = Url::parse("https://example.test/").unwrap();
            let mut images = HashMap::new();
            images.insert("https://example.test/photo.jpg".to_string(), (640, 360));
            let layout = lay_out_graphical(
                &dom,
                &base,
                Viewport::new(400.0, 600.0),
                &[],
                &HashMap::new(),
                &images,
            );
            let frame = layout.boxes.get(&node_by_id(&dom, "frame")).unwrap();
            let after = layout.boxes.get(&node_by_id(&dom, "after")).unwrap();
            assert_eq!(
                (frame.width, frame.height, after.top),
                (320.0, 180.0, 180.0),
                "ratio transfer failed for {display}"
            );
        }
    }

    #[test]
    fn absolutely_positioned_inline_svg_does_not_occupy_normal_flow() {
        // CSS Position 3 §2: absolute positioning removes every principal box
        // from normal flow, including a replaced inline SVG. The SVG tail and
        // the in-flow label therefore share the badge's top edge; the tail is
        // positioned at the containing block's right edge.
        let dom = Dom::parse_document(
            r#"<body style="margin:0"><div id="badge" style="position:relative;width:118px;height:40px;color:rgb(4 204 116/1)"><svg id="tail" viewBox="0 0 19.2 40" style="display:block;width:auto;height:40px;position:absolute;top:0;right:1px"><path fill="currentColor" d="M0 40V0h5.6c7.5 0 13.7 6.2 13.7 13.7v2.6c0 4.2-1.9 8-5 10.5"/></svg><div id="label" style="display:flex;height:30px">Featured</div></div></body>"#,
        );
        let layout = lay_out_graphical(
            &dom,
            &Url::parse("https://example.test/").unwrap(),
            Viewport::new(400.0, 200.0),
            &[],
            &HashMap::new(),
            &HashMap::new(),
        );
        let tail = layout.boxes[&node_by_id(&dom, "tail")];
        let label = layout.boxes[&node_by_id(&dom, "label")];
        assert_eq!((tail.top, tail.height), (0.0, 40.0));
        assert!((tail.width - 19.2).abs() < 0.01, "viewBox ratio: {tail:?}");
        assert!((tail.left - 97.8).abs() < 0.01, "right:1px: {tail:?}");
        assert_eq!(label.top, 0.0, "the SVG must not push the label down");
    }

    #[test]
    fn graphical_background_size_scales_source_into_used_tile() {
        // CSS Backgrounds 3 §2.9: the resolved background-size is the image's
        // rendered size. A high-resolution source must be scaled into that
        // rectangle rather than painted at its larger intrinsic pixel size.
        let dom = Dom::parse_document(
            r#"<body style="margin:0"><section style="width:800px;height:214px;background:url('/hero.png') 95% bottom no-repeat;background-size:734px"></section></body>"#,
        );
        let base = Url::parse("https://example.test/").unwrap();
        let mut images = HashMap::new();
        images.insert("https://example.test/hero.png".to_string(), (1248, 361));
        let layout = lay_out_graphical(
            &dom,
            &base,
            Viewport::new(800.0, 300.0),
            &[],
            &HashMap::new(),
            &images,
        );
        let (rect, fit) = layout
            .paint
            .primitives
            .iter()
            .find_map(|command| match command {
                crate::render::DisplayCommand::Image { rect, fit, .. } => Some((*rect, *fit)),
                _ => None,
            })
            .expect("hero background image");
        assert!((rect.width - 734.0).abs() < 0.01, "{rect:?}");
        assert!(
            (rect.height - 734.0 * 361.0 / 1248.0).abs() < 0.01,
            "{rect:?}"
        );
        assert_eq!(fit, crate::render::ImageFit::Fill);
    }

    #[test]
    fn graphical_root_background_paints_the_canvas_edges() {
        let dom = Dom::parse_document(
            r#"<html style="margin:0;background-color:#ffaaaa;background-image:url('/tile.webp')"><body style="margin:8px;background:transparent"><div style="height:20px"></div></body></html>"#,
        );
        let base = Url::parse("https://example.test/").unwrap();
        let mut images = HashMap::new();
        images.insert("https://example.test/tile.webp".to_string(), (16, 12));
        let layout = lay_out_graphical(
            &dom,
            &base,
            Viewport::new(64.0, 64.0),
            &[],
            &HashMap::new(),
            &images,
        );
        assert!(layout.paint.background.is_some());
        assert!(matches!(
            layout.paint.primitives.first(),
            Some(crate::render::DisplayCommand::PushClip(
                crate::render::PaintShape::Rect(rect)
            )) if (rect.width - 64.0).abs() < 0.01 && (rect.height - 64.0).abs() < 0.01
        ));
        let tiles = layout
            .paint
            .primitives
            .iter()
            .filter_map(|command| match command {
                crate::render::DisplayCommand::Image { rect, .. } => Some(*rect),
                _ => None,
            })
            .collect::<Vec<_>>();
        assert!(tiles.iter().any(|rect| rect.y <= 0.0));
        assert!(tiles.iter().any(|rect| rect.y + rect.height >= 64.0));
    }

    #[test]
    fn graphical_body_background_propagates_to_the_canvas() {
        // CSS Backgrounds 3 §2.11.2: an HTML body's background is propagated
        // to the canvas when the root background is transparent and none. The
        // canvas fill must therefore remain present below a document whose
        // content is taller than the initial viewport, instead of falling back
        // to the renderer's white surface after scrolling.
        let dom = Dom::parse_document(
            r#"<html style="background:transparent"><head></head><body style="margin:0;background-color:#232323"><div style="height:1200px"></div></body></html>"#,
        );
        let base = Url::parse("http://e.com/").unwrap();
        let layout = lay_out_graphical(
            &dom,
            &base,
            Viewport::new(320.0, 480.0),
            &[],
            &HashMap::new(),
            &HashMap::new(),
        );
        assert_eq!(
            layout.paint.background,
            Some(crate::render::PaintColor::Rgba(35, 35, 35, 255))
        );
        assert!(layout.paint.height >= 1200.0);
    }

    #[test]
    fn graphical_background_paint_resolves_custom_properties_directly() {
        // CSS Custom Properties §3 substitutes var() at computed-value time.
        // The former presentation serializer performed that substitution while
        // baking styles; canonical direct paint must consume the same resolved
        // values without relying on a serialization side effect.
        let dom = Dom::parse_document(
            r#"<html style="--canvas:#121820;--panel:#334455;--art:url('/panel.png');background-color:var(--canvas)">
               <body style="margin:0"><div id="panel" style="width:80px;height:40px;background-color:var(--panel);background-image:var(--art);background-repeat:no-repeat"></div></body></html>"#,
        );
        let base = Url::parse("https://example.test/").unwrap();
        let mut images = HashMap::new();
        images.insert("https://example.test/panel.png".to_string(), (20, 10));
        let layout = lay_out_graphical(
            &dom,
            &base,
            Viewport::new(320.0, 200.0),
            &[],
            &HashMap::new(),
            &images,
        );
        assert_eq!(
            layout.paint.background,
            Some(crate::render::PaintColor::Rgba(18, 24, 32, 255))
        );
        assert!(layout.paint.primitives.iter().any(|command| matches!(
            command,
            crate::render::DisplayCommand::Fill {
                brush: crate::render::PaintBrush::Solid(crate::render::PaintColor::Rgba(
                    51, 68, 85, 255
                )),
                ..
            }
        )));
        assert!(
            layout
                .paint
                .image_requests
                .iter()
                .any(|request| { request.source == "https://example.test/panel.png" })
        );
    }

    #[test]
    fn propagated_body_background_is_not_painted_again_on_the_body_box() {
        let dom = Dom::parse_document(
            r#"<html style="background:transparent"><body style="margin:0;background-image:url('/tile.webp');background-repeat:no-repeat"><div style="height:1200px"></div></body></html>"#,
        );
        let base = Url::parse("http://e.com/").unwrap();
        let mut images = HashMap::new();
        images.insert("http://e.com/tile.webp".to_string(), (16, 12));
        let layout = lay_out_graphical(
            &dom,
            &base,
            Viewport::new(320.0, 480.0),
            &[],
            &HashMap::new(),
            &images,
        );
        let tiles = layout
            .paint
            .primitives
            .iter()
            .filter(|command| matches!(command, crate::render::DisplayCommand::Image { .. }))
            .count();
        assert_eq!(
            tiles, 1,
            "the propagated body image must have one canvas paint"
        );
    }

    #[test]
    fn graphical_atomic_boundary_patch_matches_full_appendix_e_paint() {
        let mut dom = Dom::parse_document(
            r#"<body style="margin:0"><section id="box" data-trust-node="42" style="display:flow-root;position:relative;z-index:1;width:240px;height:48px"><span id="label" style="color:red">menu</span></section><p>after</p></body>"#,
        );
        let base = Url::parse("http://e.com/").unwrap();
        let viewport = Viewport::new(640.0, 480.0);
        let (forms, controls) = crate::http::extract_forms_arena(&dom, &base, None);
        let before = lay_out_graphical(&dom, &base, viewport, &forms, &controls, &HashMap::new());
        let cached = before
            .boundaries
            .iter()
            .find(|boundary| boundary.actor == 42)
            .expect("flow-root stacking context is an atomic boundary")
            .clone();

        let label = node_by_id(&dom, "label");
        dom.set_attr(label, "style", "color:blue;background-color:#eee");
        let partial = lay_graphical_subtree(
            &dom,
            &base,
            node_by_id(&dom, "box"),
            cached.rect,
            viewport,
            &forms,
            &controls,
            &HashMap::new(),
        )
        .expect("subtree lays");
        let after = lay_out_graphical(&dom, &base, viewport, &forms, &controls, &HashMap::new());
        let full_boundary = after
            .boundaries
            .iter()
            .find(|boundary| boundary.actor == 42)
            .unwrap();
        let partial_boundary = partial
            .boundaries
            .iter()
            .find(|boundary| boundary.actor == 42)
            .unwrap();
        assert_eq!(partial_boundary.rect, full_boundary.rect);
        assert_eq!(
            partial.paint.primitives,
            after.paint.primitives[full_boundary.commands.clone()],
            "standalone subtree paint is byte-equivalent to the full Appendix-E segment"
        );
        assert_eq!(
            partial.paint.lines,
            after.paint.lines[full_boundary.lines.clone()]
        );
    }

    #[test]
    fn graphical_ifc_marker_does_not_capture_unrelated_hover() {
        let dom = Dom::parse_document(
            r#"<body><div id="ifc" data-trust-node="41" style="display:flow-root">plain</div><div id="hot" data-trust-node="42" data-trust-hover="42" style="display:flow-root">hover</div></body>"#,
        );
        let base = Url::parse("http://e.com/").unwrap();
        let layout = lay_out_graphical(
            &dom,
            &base,
            Viewport::new(640.0, 480.0),
            &[],
            &HashMap::new(),
            &HashMap::new(),
        );
        let ifc = node_by_id(&dom, "ifc");
        let hot = node_by_id(&dom, "hot");
        let actor_for = |node| {
            layout
                .paint
                .primitives
                .iter()
                .find_map(|command| match command {
                    crate::render::DisplayCommand::HitRegion(region) if region.node == node => {
                        Some(region.actor)
                    }
                    _ => None,
                })
        };
        assert_eq!(actor_for(ifc), Some(None));
        assert_eq!(actor_for(hot), Some(Some(42)));
    }

    #[test]
    fn graphical_flex_display_image_keeps_intrinsic_width() {
        let src = "data:image/svg+xml,<svg viewBox='0 0 184 148'></svg>";
        let mut images = ImageSizes::new();
        images.insert(src.to_string(), (184, 148));
        let dom = Dom::parse_document(&format!(
            "<body style=\"margin:0\"><picture style=\"display:contents\"><img id=\"logo\" src=\"{src}\" style=\"display:flex;width:auto;height:124px;margin:0 auto 32px;max-width:100%\"></picture><div id=\"search\">Search</div></body>"
        ));
        let base = Url::parse("http://e.com/").unwrap();
        let (forms, controls) = crate::http::extract_forms_arena(&dom, &base, None);
        let layout = lay_out_graphical(
            &dom,
            &base,
            Viewport::new(960.0, 640.0),
            &forms,
            &controls,
            &images,
        );
        let logo = layout.boxes.get(&node_by_id(&dom, "logo")).unwrap();
        assert!(
            (logo.width - 184.0 * 124.0 / 148.0).abs() < 0.1,
            "a replaced image with display:flex and auto width must use its intrinsic ratio, got {logo:?}"
        );
        let search = layout.boxes.get(&node_by_id(&dom, "search")).unwrap();
        assert!(
            search.top >= logo.top + logo.height + 31.9,
            "content after the logo must follow its used margin, got {search:?} after {logo:?}"
        );
    }

    #[test]
    fn definite_button_height_transfers_through_aspect_ratio() {
        // CSS Sizing 4 #aspect-ratio-automatic and Flexbox #algo-main-item:
        // both normal-flow buttons and flex items transfer definite height
        // into an automatic width. Explicit main sizes still win.
        let mut dom = Dom::parse_document(
            r#"<!doctype html><style>
            body {margin:0}
            .box {display:flex;box-sizing:border-box;height:36px;border:1px solid;
                  padding:0;justify-content:center;align-items:center}
            .square {aspect-ratio:1}
            .box span {display:block;width:20px;height:20px;flex:none}
            .flex {display:flex;width:20px}
            #grid {display:grid;width:120px;grid-template-columns:auto 1fr}
            #grid>div {display:flex}
            </style>
            <button id="button" class="box square"><span></span></button>
            <div id="div" class="box square"><span></span></div>
            <button id="fit" class="box"><span></span></button>
            <button id="clamp" class="box square" style="min-height:40px;max-width:31px"><span></span></button>
            <button id="explicit" class="box square" style="width:22px"><span></span></button>
            <div class="flex">
              <button id="flex" class="box square"><span></span></button>
            </div>
            <div class="flex">
              <div id="flex-div" class="box square"><span></span></div>
            </div>
            <div class="flex">
              <button id="flex-min" class="box square" style="min-width:0"><span></span></button>
            </div>
            <div id="grid"><div>
              <button id="nested" class="box square"><span></span></button>
            </div><div id="next">Editor</div></div>"#,
        );
        dom.set_render_clickables(Default::default(), true);
        let base = Url::parse("https://example.test/").unwrap();
        let (forms, controls) = crate::http::extract_forms_arena(&dom, &base, None);
        let layout = lay_out_graphical(
            &dom,
            &base,
            Viewport::new(400., 500.),
            &forms,
            &controls,
            &ImageSizes::new(),
        );
        for (id, expected) in [
            ("button", (36., 36.)),
            ("div", (36., 36.)),
            ("fit", (22., 36.)),
            ("clamp", (31., 40.)),
            ("explicit", (22., 36.)),
            ("flex", (36., 36.)),
            ("flex-div", (36., 36.)),
            ("flex-min", (20., 36.)),
            ("nested", (36., 36.)),
        ] {
            let rect = layout.boxes[&dom.get_by_id(id).unwrap()];
            assert_eq!((rect.width, rect.height), expected, "{id}");
        }
        assert_eq!(layout.boxes[&dom.get_by_id("next").unwrap()].left, 36.);
    }

    #[test]
    fn embedded_svg_auto_size_fills_its_definite_flex_viewport() {
        // SVG 2 Geometry §7.8: `auto` width/height on an `svg` element are
        // treated as 100%. A viewBox supplies the coordinate transform, not a
        // 300×150 box that may escape the author's definite icon viewport.
        let dom = Dom::parse_document(
            r#"<body style="margin:0"><div id=viewport
               style="display:flex;width:12px;height:12px;align-items:center">
               <svg id=arrows viewBox="0 0 64 100"
                    style="flex-grow:1;flex-shrink:1;flex-basis:0">
                 <path d="M0 0h64v100H0z"/>
               </svg></div></body>"#,
        );
        let base = Url::parse("http://e.com/").unwrap();
        let layout = lay_out_graphical(
            &dom,
            &base,
            Viewport::new(500.0, 200.0),
            &[],
            &HashMap::new(),
            &HashMap::new(),
        );
        let viewport = layout.boxes.get(&node_by_id(&dom, "viewport")).unwrap();
        let arrows = layout.boxes.get(&node_by_id(&dom, "arrows")).unwrap();
        assert!((viewport.width - 12.0).abs() < 0.1, "{viewport:?}");
        assert!((viewport.height - 12.0).abs() < 0.1, "{viewport:?}");
        assert!((arrows.width - 12.0).abs() < 0.1, "{arrows:?}");
        assert!((arrows.height - 12.0).abs() < 0.1, "{arrows:?}");
    }

    #[test]
    fn graphical_outside_marker_uses_parent_paint_style_without_a_dom_node() {
        // CSS Display 3 §2.5: an anonymous box inherits through its box-tree
        // parent. The marker remains synthesized (`NO_NODE`) for interaction,
        // but paint must use the generating list item's style rather than
        // indexing the DOM arena with that sentinel.
        let layout = lay_graphical(
            r#"<body><ul><li style="color:rgb(12, 34, 56)">marker text</li></ul></body>"#,
            320.0,
            &HashMap::new(),
        );
        let marker = layout
            .paint
            .primitives
            .iter()
            .find_map(|command| match command {
                crate::render::DisplayCommand::GlyphRun {
                    shaped,
                    color,
                    node: NO_NODE,
                    ..
                } if !shaped.text.contains("marker text") => Some(*color),
                _ => None,
            })
            .expect("outside marker should remain renderer-neutral synthesized text");
        assert_eq!(marker, crate::render::PaintColor::Rgba(12, 34, 56, 255));
    }

    #[test]
    fn graphical_nested_scroller_keeps_pixel_clip_offset_and_actor_metadata() {
        let mut dom = Dom::parse_document(
            r#"<body style="margin:0"><div data-trust-node="42" data-trust-scroll-top="24" style="height:32px;overflow-y:auto"><p style="margin:0">first</p><p style="margin:0">second</p><p style="margin:0">third</p></div></body>"#,
        );
        let scroller = dom
            .descendants(crate::dom::DOCUMENT)
            .find(|node| dom.attr(*node, "data-trust-node") == Some("42"))
            .unwrap();
        dom.set_scroll_pos(scroller, 24.0, 0.0, false);
        let base = Url::parse("http://e.com/").unwrap();
        let layout = lay_out_graphical(
            &dom,
            &base,
            Viewport::new(320.0, 600.0),
            &[],
            &HashMap::new(),
            &HashMap::new(),
        );
        let container = layout
            .paint
            .scroll_containers
            .iter()
            .find(|container| container.actor == Some(42))
            .expect("live overflow box should retain its actor identity");
        assert_eq!(container.offset, crate::core::CssPoint::new(0.0, 24.0));
        assert_eq!(container.viewport.height, 32.0);
        assert!(container.content.height > container.viewport.height);

        let second = layout
            .paint
            .primitives
            .iter()
            .position(|command| matches!(command, crate::render::DisplayCommand::GlyphRun { shaped, .. } if shaped.text.contains("second")))
            .expect("scrolled descendant should still be painted");
        assert!(
            layout.paint.primitives[..second]
                .iter()
                .any(|command| matches!(
                    command,
                    crate::render::DisplayCommand::BeginScroll(node)
                        if *node == container.node
                ))
        );
        assert!(
            layout.paint.primitives[..second]
                .iter()
                .any(|command| matches!(
                    command,
                    crate::render::DisplayCommand::PushClip(crate::render::PaintShape::Rect(rect))
                        if (rect.height - 32.0).abs() < 0.01
                ))
        );
    }

    #[test]
    fn graphical_scrollport_clips_direct_anonymous_line_content() {
        // CSS Overflow 3 §§2.3 and 3.1: direct text is still content of the
        // scroll container and is viewed through its padding-box scrollport.
        // Anonymous line fragments retain the container as their generating
        // style node, so paint must include that node itself in the content
        // scroll chain rather than beginning with its DOM parent.
        let layout = lay_graphical(
            r#"<body style="margin:0"><div style="height:32px;overflow:auto">first<br>second<br>third</div></body>"#,
            320.0,
            &HashMap::new(),
        );
        let container = layout
            .paint
            .scroll_containers
            .first()
            .expect("overflow:auto must establish a graphical scroll container");
        assert_eq!(container.viewport.height, 32.0);

        let mut active_clips = Vec::new();
        let mut active_scrolls = Vec::new();
        for command in &layout.paint.primitives {
            match command {
                crate::render::DisplayCommand::PushClip(shape) => {
                    active_clips.push(shape.clone());
                }
                crate::render::DisplayCommand::PopClip => {
                    active_clips.pop();
                }
                crate::render::DisplayCommand::BeginScroll(node) => active_scrolls.push(*node),
                crate::render::DisplayCommand::EndScroll => {
                    active_scrolls.pop();
                }
                crate::render::DisplayCommand::GlyphRun { shaped, .. }
                    if shaped.text.contains("third") =>
                {
                    assert!(
                        active_scrolls.contains(&container.node),
                        "direct line content must receive its own container's scroll transform"
                    );
                    assert!(
                        active_clips.iter().any(|shape| matches!(
                            shape,
                            crate::render::PaintShape::Rect(rect)
                                if (rect.height - 32.0).abs() < 0.01
                        )),
                        "direct line content must be clipped by the 32px scrollport: {active_clips:?}"
                    );
                    return;
                }
                _ => {}
            }
        }
        panic!("expected overflowing direct text in the retained display list");
    }

    #[test]
    fn legacy_clip_rect_suppresses_positioned_control_appearance() {
        // CSS 2.2 §11.1.2: equal rect() edges produce a zero-area clip over
        // the complete absolutely positioned box. This is the standard
        // accessible-control idiom used beside a separately painted label.
        let dom = Dom::parse_document(
            r#"<body style="margin:0"><form>
               <input id=hidden type=checkbox style="position:absolute;clip:rect(0,0,0,0)">
               <span>visible</span></form></body>"#,
        );
        let base = Url::parse("http://e.com/").unwrap();
        let (forms, controls) = crate::http::extract_forms_arena(&dom, &base, None);
        let layout = lay_out_graphical(
            &dom,
            &base,
            Viewport::new(320.0, 200.0),
            &forms,
            &controls,
            &HashMap::new(),
        );
        // The checkbox widget is painted, inside the zero-area clip.
        use crate::render::{DisplayCommand, PaintShape};
        let mut clips: Vec<Option<crate::render::CssRect>> = Vec::new();
        let mut widget_clips = Vec::new();
        for command in &layout.paint.primitives {
            match command {
                DisplayCommand::PushClip(shape) => clips.push(match shape {
                    PaintShape::Rect(rect) => Some(*rect),
                    _ => None,
                }),
                DisplayCommand::PopClip => {
                    clips.pop();
                }
                DisplayCommand::Fill {
                    shape: PaintShape::RoundedRect { .. },
                    ..
                } => widget_clips.push(clips.last().copied().flatten()),
                _ => {}
            }
        }
        assert!(
            !widget_clips.is_empty(),
            "expected the clipped control's widget"
        );
        assert!(
            widget_clips
                .iter()
                .all(|clip| clip.is_some_and(|clip| clip.width == 0.0 && clip.height == 0.0)),
            "hidden control escaped clip: {widget_clips:?}"
        );
    }

    #[test]
    fn graphical_scrollport_clips_shadow_tree_content() {
        // CSS Overflow 3 §2.3: a scroll container's visual viewport is its
        // padding box. DOM §4.2.2 attaches a shadow tree through its host, so
        // that clip continues across the shadow boundary. Previously the host
        // card was clipped but its shadow image/text escaped the carousel.
        let mut dom = Dom::parse_document(
            r#"<body style="margin:0"><div id="strip" style="width:100px;height:60px;overflow-x:scroll"><x-card id="card" style="display:block;width:240px;height:60px"></x-card></div></body>"#,
        );
        let card = node_by_id(&dom, "card");
        let shadow = dom.attach_shadow(card);
        let inner = dom.create_element("div");
        dom.set_attr(inner, "style", "width:240px;height:60px");
        dom.append(shadow, inner);
        dom.append_text(inner, "shadow overflow");
        let base = Url::parse("http://e.com/").unwrap();
        let layout = lay_out_graphical(
            &dom,
            &base,
            Viewport::new(320.0, 600.0),
            &[],
            &HashMap::new(),
            &HashMap::new(),
        );

        let mut clips = Vec::new();
        let mut active_at_text = Vec::new();
        for command in &layout.paint.primitives {
            match command {
                crate::render::DisplayCommand::PushClip(shape) => clips.push(shape.clone()),
                crate::render::DisplayCommand::PopClip => {
                    clips.pop();
                }
                crate::render::DisplayCommand::GlyphRun { shaped, .. }
                    if shaped.text.contains("shadow overflow") =>
                {
                    active_at_text = clips.clone();
                    break;
                }
                _ => {}
            }
        }
        assert!(
            active_at_text.iter().any(|shape| matches!(
                shape,
                crate::render::PaintShape::Rect(rect)
                    if (rect.width - 100.0).abs() < 0.01 && (rect.height - 60.0).abs() < 0.01
            )),
            "shadow content must paint through the 100×60px scrollport clip: {active_at_text:?}"
        );
    }

    #[test]
    fn slots_project_children_before_display_box_generation() {
        // CSS Shadow 1 #flattening / #slots-in-shadow-tree; CSS Display 3
        // #box-generation. Check normative geometry as well as cold parity:
        // both old paths incorrectly dropped assigned display:contents nodes.
        let mut dom = Dom::parse_document(
            "<div id=host><b id=child style='display:block;width:37px;height:11px'>assigned</b></div>",
        );
        let host = node_by_id(&dom, "host");
        let child = node_by_id(&dom, "child");
        let root = dom.attach_shadow(host);
        let slot = dom.create_element("slot");
        dom.append(root, slot);
        let fallback = dom.create_element("i");
        dom.set_attr(fallback, "style", "display:block;width:13px;height:7px");
        dom.append(slot, fallback);
        let base = Url::parse("https://example.com/").unwrap();
        let vp = Viewport::new(320., 240.);
        let controls = ControlMap::new();
        let images = ImageSizes::new();
        for display in [
            "",
            "display:contents",
            "display:block;width:91px",
            "display:none",
            "display:contents",
        ] {
            dom.set_attr(slot, "style", display);
            let layout = measure_retained_layout(&dom, &base, vp, &[], &controls, &images);
            if display == "display:none" {
                assert!(layout.boxes.get(&child).is_none_or(|b| b.width == 0.));
            } else {
                assert_eq!(layout.boxes[&child].width, 37.);
                if display.starts_with("display:block") {
                    assert_eq!(layout.boxes[&slot].width, 91.);
                }
            }
            memo::tests::assert_cold(&mut dom, &base, vp, &[], &controls, &images);
        }
        // Fallback becomes visible when assignment changes, then disappears
        // when the assigned child returns. No stale slot output may survive.
        for name in ["other", ""] {
            dom.set_attr(slot, "name", name);
            let layout = measure_retained_layout(&dom, &base, vp, &[], &controls, &images);
            let (visible, width, hidden) = if name.is_empty() {
                (child, 37., fallback)
            } else {
                (fallback, 13., child)
            };
            assert_eq!(layout.boxes[&visible].width, width);
            assert!(layout.boxes.get(&hidden).is_none_or(|b| b.width == 0.));
            memo::tests::assert_cold(&mut dom, &base, vp, &[], &controls, &images);
        }
    }

    #[test]
    fn graphical_scrollport_clips_slotted_carousel_content() {
        // CSS Shadow 1 §4.1 makes an assigned node a child of its slot for
        // post-selector CSS operations. A composed-DOM ancestry walk jumps
        // from the card straight to the host and misses the shadow scroller
        // surrounding the slot, allowing archive-style carousel cards to
        // paint outside their scrollport.
        let mut dom = Dom::parse_document(
            r#"<body style="margin:0"><x-strip id="host"><x-card id="card" style="display:block;width:240px;height:60px">slotted overflow</x-card></x-strip></body>"#,
        );
        let host = node_by_id(&dom, "host");
        let shadow = dom.attach_shadow(host);
        let strip = dom.create_element("div");
        dom.set_attr(strip, "style", "width:100px;height:60px;overflow-x:scroll");
        dom.append(shadow, strip);
        let slot = dom.create_element("slot");
        dom.append(strip, slot);

        let base = Url::parse("http://e.com/").unwrap();
        let layout = lay_out_graphical(
            &dom,
            &base,
            Viewport::new(320.0, 600.0),
            &[],
            &HashMap::new(),
            &HashMap::new(),
        );
        let mut clips = Vec::new();
        let mut active_at_text = Vec::new();
        for command in &layout.paint.primitives {
            match command {
                crate::render::DisplayCommand::PushClip(shape) => clips.push(shape.clone()),
                crate::render::DisplayCommand::PopClip => {
                    clips.pop();
                }
                crate::render::DisplayCommand::GlyphRun { shaped, .. }
                    if shaped.text.contains("slotted overflow") =>
                {
                    active_at_text = clips.clone();
                    break;
                }
                _ => {}
            }
        }
        assert!(
            active_at_text.iter().any(|shape| matches!(
                shape,
                crate::render::PaintShape::Rect(rect)
                    if (rect.width - 100.0).abs() < 0.01 && (rect.height - 60.0).abs() < 0.01
            )),
            "slotted card must remain inside the 100×60px carousel: {active_at_text:?}"
        );
    }

    #[test]
    fn nested_carousel_slot_keeps_gallery_pages_in_one_contained_viewport() {
        // HTML §4.12.4's flattened slot assignment is what keeps a gallery's
        // light-DOM pages inside the nested faceplate carousel viewport. This
        // mirrors Reddit's gallery-carousel → faceplate-carousel forwarding
        // chain: three portrait pages must share one 700×540 viewport instead
        // of becoming three normal-flow blocks and tripling the post height.
        let mut dom = Dom::parse_document(
            r#"<body style="margin:0"><x-gallery id="gallery" style="display:block;width:700px;height:540px;overflow:hidden"><ul style="display:flex;width:100%;height:100%;margin:0;padding:0"><li slot="page-1" style="display:flex;flex:0 0 100%;width:100%;height:100%;justify-content:center"><img id="one" src="one.jpg" width="3024" height="4032" style="width:100%;height:100%;object-fit:contain"></li><li slot="page-2" style="display:flex;flex:0 0 100%;width:100%;height:100%;justify-content:center"><img id="two" src="two.jpg" width="3024" height="4032" style="width:100%;height:100%;object-fit:contain"></li><li slot="page-3" style="display:flex;flex:0 0 100%;width:100%;height:100%;justify-content:center"><img id="three" src="three.jpg" width="3024" height="4032" style="width:100%;height:100%;object-fit:contain"></li></ul></x-gallery></body>"#,
        );
        let gallery = node_by_id(&dom, "gallery");
        let gallery_shadow = dom.attach_shadow(gallery);
        let wrapper = dom.create_element("div");
        dom.set_attr(
            wrapper,
            "style",
            "display:block;width:100%;height:100%;position:relative",
        );
        dom.append(gallery_shadow, wrapper);
        let faceplate = dom.create_element("faceplate-carousel");
        dom.set_attr(
            faceplate,
            "style",
            "display:flex;position:relative;width:inherit;max-height:540px",
        );
        dom.append(wrapper, faceplate);
        let gallery_slot = dom.create_element("slot");
        dom.append(faceplate, gallery_slot);
        let faceplate_shadow = dom.attach_shadow(faceplate);
        let container = dom.create_element("div");
        dom.set_attr(
            container,
            "style",
            "display:flex;height:auto;align-items:center;position:relative;width:100%",
        );
        dom.append(faceplate_shadow, container);
        let window = dom.create_element("div");
        dom.set_attr(
            window,
            "style",
            "position:relative;overflow:hidden;display:flex;flex-direction:column;height:100%;flex:1",
        );
        dom.append(container, window);
        let list = dom.create_element("div");
        dom.set_attr(
            list,
            "style",
            "height:100%;overflow:hidden;position:relative",
        );
        dom.append(window, list);
        let faceplate_slot = dom.create_element("slot");
        dom.append(list, faceplate_slot);

        let base = Url::parse("http://e.com/").unwrap();
        let layout = lay_out_graphical(
            &dom,
            &base,
            Viewport::new(700.0, 540.0),
            &[],
            &HashMap::new(),
            &HashMap::new(),
        );
        let gallery_box = layout.boxes.get(&gallery).expect("gallery box");
        assert!((gallery_box.height - 540.0).abs() < 0.01, "{gallery_box:?}");
        for id in ["one", "two", "three"] {
            let image = node_by_id(&dom, id);
            let rect = layout.boxes.get(&image).expect("slotted image box");
            assert!((rect.height - 540.0).abs() < 0.01, "{id}: {rect:?}");
            assert!((rect.width - 700.0).abs() < 0.01, "{id}: {rect:?}");
        }
    }

    #[test]
    fn outer_shadow_context_fixes_nested_tile_height_and_stretches_icon_inside() {
        // Archive.org's exact nested-component pattern: the outer shadow tree
        // fixes the custom-element card at 60px; its inner :host rule supplies
        // a 100% default plus the flex presentation. The outer normal height
        // wins by CSS Cascade 5 §6.1, then Flexbox §9.4 stretches the icon
        // only through the card's inner cross size.
        let mut dom = Dom::parse_document(
            r#"<body style="margin:0"><outer-carousel id="outer"></outer-carousel></body>"#,
        );
        let outer = node_by_id(&dom, "outer");
        let outer_root = dom.attach_shadow(outer);
        let outer_style = dom.create_element("style");
        dom.append_text(
            outer_style,
            "onboarding-tile{box-sizing:border-box;width:240px;height:60px}",
        );
        dom.append(outer_root, outer_style);
        let tile = dom.create_element("onboarding-tile");
        dom.append(outer_root, tile);

        let tile_root = dom.attach_shadow(tile);
        let tile_style = dom.create_element("style");
        dom.append_text(
            tile_style,
            ":host{display:flex;align-items:stretch;height:100%;border:2px solid #678}#icon{flex:0 0 60px;padding:5px;background:#def}#icon>img{width:100%;height:100%}#body{flex:1 1 auto;display:flex;align-items:center;padding:5px}",
        );
        dom.append(tile_root, tile_style);
        let icon = dom.create_element("div");
        dom.set_attr(icon, "id", "icon");
        let image = dom.create_element("img");
        dom.set_attr(
            image,
            "src",
            "data:image/svg+xml,%3Csvg viewBox='0 0 100 100' xmlns='http://www.w3.org/2000/svg'%3E%3Cpath d='M0 0h100v100H0z'/%3E%3C/svg%3E",
        );
        dom.append(icon, image);
        dom.append(tile_root, icon);
        let body = dom.create_element("div");
        dom.set_attr(body, "id", "body");
        dom.append_text(body, "How to search the archive");
        dom.append(tile_root, body);

        let base = Url::parse("http://e.com/").unwrap();
        let layout = lay_out_graphical(
            &dom,
            &base,
            Viewport::new(320.0, 600.0),
            &[],
            &HashMap::new(),
            &HashMap::new(),
        );
        let tile_rect = layout.boxes.get(&tile).expect("tile border box");
        let icon_rect = layout.boxes.get(&icon).expect("icon flex item");
        assert!((tile_rect.height - 60.0).abs() < 0.01, "{tile_rect:?}");
        assert!(
            icon_rect.top >= tile_rect.top + 2.0 - 0.01
                && icon_rect.top + icon_rect.height
                    <= tile_rect.top + tile_rect.height - 2.0 + 0.01,
            "stretched icon stays inside the tile padding box: tile={tile_rect:?} icon={icon_rect:?}"
        );
    }

    #[test]
    fn geometry_composes_the_shadow_tree() {
        // measure_boxes lays the LIVE ARENA (real shadow roots), not the
        // pre-flattened Doc.raw the main render uses. Without composing the
        // shadow tree, a shadow-hosted element has NO box and reads 0 — which
        // broke archive.org's <router-slot>/<home-page> shadow app: its
        // infinite-scroller read 0 width, computed 0 columns, and rendered an
        // empty grid. A browser lays out the flat tree; so must the geometry map.
        let base = Url::parse("http://e.com/").unwrap();
        // (a) A shadow HOST renders its shadow root's children in place of light.
        let mut dom = Dom::parse_document(r#"<body style="margin:0"><div id="host"></div></body>"#);
        let host = node_by_id(&dom, "host");
        let shadow = dom.attach_shadow(host);
        let inner = dom.create_element("div");
        dom.set_attr(inner, "id", "inner");
        dom.set_attr(inner, "style", "height:32px");
        dom.append(shadow, inner);
        dom.append_text(inner, "shadow content");
        let boxes = measure_boxes_terminal(
            &dom,
            &base,
            (80, 24),
            &[],
            &HashMap::new(),
            (8, 16),
            &HashMap::new(),
        )
        .0;
        let r = boxes
            .get(&inner)
            .expect("a shadow-hosted div must have a box, not read as detached");
        assert_eq!(
            (r.width, r.height),
            (640.0, 32.0),
            "shadow content fills the 640px viewport width, not 0"
        );

        // (b) A <slot> projects the host's light children into the flat tree.
        let mut dom = Dom::parse_document(
            r#"<body style="margin:0"><div id="host"><div id="light" style="height:32px">L</div></div></body>"#,
        );
        let host = node_by_id(&dom, "host");
        let shadow = dom.attach_shadow(host);
        let slot = dom.create_element("slot");
        dom.append(shadow, slot);
        let light = node_by_id(&dom, "light");
        let boxes = measure_boxes_terminal(
            &dom,
            &base,
            (80, 24),
            &[],
            &HashMap::new(),
            (8, 16),
            &HashMap::new(),
        )
        .0;
        let r = boxes
            .get(&light)
            .expect("a slotted light child must be laid through the slot, not read as 0");
        assert_eq!(
            (r.width, r.height),
            (640.0, 32.0),
            "slotted content is laid at the host's width"
        );
    }

    #[test]
    fn geometry_gives_an_empty_sentinel_a_zero_height_box_in_flow() {
        // The IntersectionObserver idiom: an empty marker div paints nothing,
        // but has an honest zero-height box at its flow position (the old
        // engine faked this with element_tops; layout2 lays a real frag).
        let (dom, boxes) = measure(
            r#"<body style="margin:0"><div style="height:80px">tall</div><div id="s"></div></body>"#,
            40,
            24,
        );
        let s = rect(&dom, &boxes, "s");
        assert_eq!(
            s.top, 80.0,
            "the sentinel sits at the flow position past the tall block"
        );
        assert_eq!(s.height, 0.0);
    }

    #[test]
    fn geometry_scroll_container_keeps_its_border_box() {
        // CSSOM View §6 keeps getBoundingClientRect distinct from scrollHeight:
        // a definite-height overflow:auto box reports its own 32px border box.
        // The separate scrolling-area map (covered through the JS CSSOM test)
        // carries the 192px scrollHeight.
        let (dom, boxes) = measure(
            r#"<body style="margin:0"><div id="sc" style="height:32px;overflow-y:auto">
                 <div style="height:192px">tall content</div>
               </div></body>"#,
            40,
            24,
        );
        let sc = rect(&dom, &boxes, "sc");
        assert_eq!(sc.top, 0.0);
        assert_eq!(
            sc.height, 32.0,
            "getBoundingClientRect reports the 32px box, not its 192px scrolling area"
        );
    }

    #[test]
    fn geometry_resolves_custom_properties_before_intrinsic_flex_sizing() {
        // CSS Custom Properties §3: var() substitution happens at computed-
        // value time, before CSS Sizing §5.2 intrinsic contributions and
        // Flexbox §9.2 clamp a flex item's hypothetical main size. This is the
        // shape used by web-component carousels: a max-content slide contains
        // a definite-width tile, whose icon itself is percentage-sized. If the
        // tile's var()-backed width reaches layout unresolved, the percentage
        // image consumes the intrinsic probe's 10,000,000px sentinel and makes
        // scrollWidth enormous.
        let dom = Dom::parse_document(
            r#"<body style="margin:0;--tile-width:240px;--tile-gap:10px">
                 <div id="sc" style="display:flex;width:320px;overflow-x:scroll;gap:var(--tile-gap)">
                   <div id="one" style="min-width:max-content">
                     <div style="display:flex;width:var(--tile-width)">
                       <div><img src="https://e.com/i.png" style="width:100%"></div><div>one</div>
                     </div>
                   </div>
                   <div id="two" style="min-width:max-content">
                     <div style="display:flex;width:var(--tile-width)">
                       <div><img src="https://e.com/i.png" style="width:100%"></div><div>two</div>
                     </div>
                   </div>
                 </div>
               </body>"#,
        );
        let base = Url::parse("https://e.com/").unwrap();
        let mut images = ImageSizes::new();
        images.insert("https://e.com/i.png".to_string(), (100, 100));
        let (boxes, _, scrolling) = measure_boxes_css(
            &dom,
            &base,
            Viewport::new(800.0, 600.0),
            &[],
            &HashMap::new(),
            &images,
        );
        let one = rect(&dom, &boxes, "one");
        let two = rect(&dom, &boxes, "two");
        assert!((one.width - 240.0).abs() < 0.01, "first slide: {one:?}");
        assert!((two.left - 250.0).abs() < 0.01, "second slide: {two:?}");
        let sc = scrolling.get(&node_by_id(&dom, "sc")).unwrap();
        assert!((sc.width - 490.0).abs() < 0.25, "scrolling area: {sc:?}");
    }

    #[test]
    fn geometry_hidden_clip_box_reports_its_definite_height() {
        // overflow:hidden (a pure clip, not a scroll container) reports its own
        // clipped border box, not the taller content.
        let (dom, boxes) = measure(
            r#"<body style="margin:0"><div id="c" style="height:48px;overflow:hidden">
                 <div style="height:200px">clipped</div>
               </div></body>"#,
            40,
            24,
        );
        assert_eq!(rect(&dom, &boxes, "c").height, 48.0);
    }

    #[test]
    fn geometry_inline_ancestor_aggregates_its_children_boxes() {
        // An inline <a> wrapping a <span> generates no block frag of its own;
        // its box spans its descendants' pieces. Vertically it is the content
        // area (CSSOM View #dom-element-getclientrects), here the same font's
        // as the span's.
        let (dom, boxes) = measure(
            r#"<body style="margin:0"><p style="margin:0"><a id="lnk"><span id="s">hello</span></a></p></body>"#,
            40,
            24,
        );
        let a = rect(&dom, &boxes, "lnk");
        let span = rect(&dom, &boxes, "s");
        assert_eq!(a.left, 0.0);
        assert_eq!((a.top, a.height), (span.top, span.height));
        let shaped = crate::text::shape("hello", &crate::text::TextStyle::default());
        assert!((a.width - f64::from(shaped.advance)).abs() < 0.01);
    }

    #[test]
    fn geometry_reports_an_inline_boxs_border_area() {
        // CSSOM View #dom-element-getclientrects: a non-replaced inline box's
        // fragments are its border areas, whose content area follows the font
        // rather than line-height (CSS 2 #inline-non-replaced), with padding
        // and border outside it. A descendant's padding stays outside its
        // ancestor's box; a block the inline is split around stays inside.
        let (dom, boxes) = measure(
            r#"<body style="margin:0;font:20px/60px monospace">
               <div><span id=plain>link</span></div>
               <div><a id=a style="border:5px solid;padding:10px 20px">link</a></div>
               <div><span id=outer style="padding:2px 4px">x <b id=inner style="padding:9px">y</b> z</span></div>
               <div style="width:100px;font:16px/20px monospace"><span id=wrap style="padding:0 6px">aaaa bbbb cccc</span></div>
               <div><a id=split>t<div style="height:90px">d</div></a></div></body>"#,
            100,
            40,
        );
        let plain = rect(&dom, &boxes, "plain");
        assert!(
            plain.height > 18.0 && plain.height < 30.0,
            "a 20px font's content area, not the 60px line: {plain:?}"
        );
        assert!(plain.top > 10.0, "half-leading above: {plain:?}");
        let a = rect(&dom, &boxes, "a");
        assert!((a.width - plain.width - 50.0).abs() < 0.01, "{a:?}");
        assert!((a.height - plain.height - 30.0).abs() < 0.01, "{a:?}");
        assert_eq!(a.left, 0.0, "the start border edge");
        assert!((a.top - (plain.top + 60.0 - 15.0)).abs() < 0.01, "{a:?}");
        let outer = rect(&dom, &boxes, "outer");
        let inner = rect(&dom, &boxes, "inner");
        assert!(
            (outer.height - plain.height - 4.0).abs() < 0.01,
            "{outer:?}"
        );
        assert!(
            (inner.height - plain.height - 18.0).abs() < 0.01,
            "{inner:?}"
        );
        let wrap = rect(&dom, &boxes, "wrap");
        assert_eq!(wrap.left, 0.0, "{wrap:?}");
        assert!(
            wrap.height > 30.0 && wrap.height < 40.0,
            "two 20px lines of 16px content areas: {wrap:?}"
        );
        let split = rect(&dom, &boxes, "split");
        assert!(split.height >= 90.0, "{split:?}");
    }

    #[test]
    fn geometry_bases_an_inline_boxs_content_area_on_its_own_font() {
        // CSS 2 #inline-non-replaced and #inline-box-height: an inline box's
        // content area follows its own font; a descendant's larger font or
        // an atomic inline on its line does not stretch it. Its baseline is
        // the one its baseline-aligned contents sit on.
        let (dom, boxes) = measure(
            r#"<body style="margin:0;font:16px/60px monospace">
               <p style="margin:0">x<a id=m style="font-size:10px">y<span id=big style="font-size:32px">Z</span></a></p>
               <p style="margin:0"><a id=l><img id=img src="i.png" width=88 height=80></a></p>
               <p style="margin:0"><span id=ib><span id=blk style="display:inline-block;width:40px;height:90px"></span></span></p>
               <p style="margin:0"><span id=sup style="vertical-align:super;font-size:10px">a<span id=raised style="font-size:32px">B</span></span></p></body>"#,
            100,
            60,
        );
        let metrics = |size: f32| {
            let strut = crate::text::shape(
                " ",
                &crate::text::TextStyle {
                    family: "monospace".into(),
                    size,
                    ..Default::default()
                },
            );
            (f64::from(strut.ascent), f64::from(strut.descent))
        };
        let close = |a: f64, b: f64| (a - b).abs() < 0.01;
        let (small_ascent, small_descent) = metrics(10.0);
        let (base_ascent, base_descent) = metrics(16.0);
        let (big_ascent, _) = metrics(32.0);
        for (outer, inner) in [("m", "big"), ("sup", "raised")] {
            let outer_rect = rect(&dom, &boxes, outer);
            let inner_rect = rect(&dom, &boxes, inner);
            assert!(
                close(outer_rect.height, small_ascent + small_descent),
                "#{outer} is a 10px font's content area: {outer_rect:?} around {inner_rect:?}"
            );
            assert!(
                close(outer_rect.top + small_ascent, inner_rect.top + big_ascent),
                "#{outer} shares #{inner}'s baseline: {outer_rect:?} {inner_rect:?}"
            );
        }
        // An atom's bottom margin edge sits on the baseline (CSS 2
        // #propdef-vertical-align); the inline box around it keeps its own
        // font's content area there.
        for (inline, atom) in [("l", "img"), ("ib", "blk")] {
            let inline_rect = rect(&dom, &boxes, inline);
            let atom_rect = rect(&dom, &boxes, atom);
            assert!(
                close(inline_rect.height, base_ascent + base_descent),
                "#{inline} is a 16px font's content area: {inline_rect:?} around {atom_rect:?}"
            );
            assert!(
                close(
                    inline_rect.top + base_ascent,
                    atom_rect.top + atom_rect.height
                ),
                "#{inline} sits on #{atom}'s baseline: {inline_rect:?} {atom_rect:?}"
            );
        }
    }

    // ---- P7: incremental region patch (measure::region_buffer) -------------

    #[test]
    fn a_region_patch_buffer_matches_the_full_render_region() {
        // incremental-layout contract §9 differential guard, layout2 edition: the
        // region buffer laid from a serialized PATCH fragment (re-parsed,
        // ancestor-less, inherited context MATERIALIZED by serialize_patch) is
        // byte-for-byte the region a full `lay_out_document` produces. The region
        // inherits bold+uppercase from <body>; drop the materialization and the
        // fragment renders non-bold/lowercase and the buffers diverge.
        let base = Url::parse("https://example.com/").unwrap();
        let mut html = String::from(
            r#"<html style="height:100%"><body style="height:100%;font-weight:bold;text-transform:uppercase">"#,
        );
        html.push_str(r#"<div id="chat" style="height:100%;overflow-y:scroll;width:30ch">"#);
        for i in 0..12 {
            html.push_str(&format!("<div>msg{i:02}</div>"));
        }
        html.push_str("</div></body></html>");
        let dom = Dom::parse_document(&html);
        let viewport = TerminalViewport::new(40, 8, 8.0, 16.0);
        // FULL render: the region buffer as the page produces it.
        let full = lay_out_document(
            &dom,
            &base,
            viewport,
            &[],
            &HashMap::new(),
            &HashMap::new(),
            &HashMap::new(),
        );
        assert_eq!(full.regions.len(), 1, "one scroll region");
        let region = &full.regions[0];
        let boundary = region.node;
        // PATCH: serialize the boundary (materialized) → re-parse → re-lay.
        let frag = dom.serialize_patch(boundary, &std::collections::HashSet::new());
        let fdom = Dom::parse_document(&frag);
        let fnode = fdom
            .descendants(crate::dom::DOCUMENT)
            .find(|&n| fdom.attr(n, "data-trust-node").is_some())
            .expect("the patch fragment bakes data-trust-node on the boundary");
        let (rows, _car, _clips) = lay_region_fragment(
            &fdom,
            &base,
            region.width as usize,
            viewport,
            &HashMap::new(),
            &HashMap::new(),
            fnode,
        );
        assert_eq!(rows.len(), region.buffer.len(), "same buffer height");
        for (a, b) in rows.iter().zip(region.buffer.iter()) {
            assert_eq!(row_text(a), row_text(b), "same rendered text per row");
            let bolds_a: Vec<bool> = a.items.iter().map(|it| it.emph.bold).collect();
            let bolds_b: Vec<bool> = b.items.iter().map(|it| it.emph.bold).collect();
            assert_eq!(
                bolds_a, bolds_b,
                "materialized font-weight matches per item"
            );
        }
        // Guard against both being wrong-but-equal: the inherited styling really
        // reached the content (uppercase + bold).
        assert!(
            region
                .buffer
                .iter()
                .flat_map(|r| &r.items)
                .any(|it| it.emph.bold),
            "inherited bold reached the region content"
        );
        assert!(
            row_text(&region.buffer[0]).contains("MSG00"),
            "inherited text-transform:uppercase applied"
        );
    }

    #[test]
    fn an_inline_ifc_boundary_is_captured_with_its_band() {
        // A block-filling IFC container (display:flow-root) baked with
        // data-trust-node is captured as an inline boundary; a plain block is
        // NOT (it doesn't establish an independent formatting context).
        let out = lay(
            r#"<body style="margin:0"><div data-trust-node="7" style="display:flow-root"><p style="margin:0">a</p><p style="margin:0">b</p></div><div data-trust-node="8"><p>plain</p></div></body>"#,
            40,
        );
        assert_eq!(out.boundaries.len(), 1, "only the IFC box is a boundary");
        let b = &out.boundaries[0];
        assert_eq!(b.node, 7);
        assert_eq!(b.origin_col, 0);
        assert!(!b.sub_box);
        assert_eq!(b.row_range, 0..2, "two 1-row paragraphs");
    }

    #[test]
    fn an_inline_boundary_fragment_lays_like_the_full_document() {
        // incremental-layout contract §9: a block-filling IFC boundary re-laid
        // from a serialized PATCH fragment (materialized inheritance) is byte-
        // for-byte the rows the FULL render produced for it. The boundary
        // inherits bold from <body>; without §4a materialization the fragment
        // renders non-bold and diverges.
        let base = Url::parse("http://e.com/").unwrap();
        let mut html = String::from(
            r#"<html><body style="margin:0;font-weight:bold"><div id="feed" data-trust-node="7" style="display:flow-root">"#,
        );
        for i in 0..6 {
            html.push_str(&format!(r#"<p style="margin:0">item{i:02} word</p>"#));
        }
        html.push_str("</div></body></html>");
        let dom = Dom::parse_document(&html);
        let viewport = TerminalViewport::new(30, 24, 8.0, 16.0);
        let full = lay_out_document(
            &dom,
            &base,
            viewport,
            &[],
            &HashMap::new(),
            &HashMap::new(),
            &HashMap::new(),
        );
        assert_eq!(full.boundaries.len(), 1);
        let b = full.boundaries[0].clone();
        let full_rows = &full.rows[b.row_range.clone()];
        // PATCH: serialize the boundary (materialized) → re-parse → re-lay.
        let bnode = node_by_id(&dom, "feed");
        let frag = dom.serialize_patch(bnode, &std::collections::HashSet::new());
        let fdom = Dom::parse_document(&frag);
        let fnode = fdom
            .descendants(crate::dom::DOCUMENT)
            .find(|&n| fdom.attr(n, "data-trust-node").is_some())
            .expect("serialize_patch bakes data-trust-node on the boundary");
        let sub = lay_subtree_fragment(
            &fdom,
            &base,
            b.content_width as usize,
            viewport,
            &HashMap::new(),
            &HashMap::new(),
            fnode,
            false,
            b.quantization_phase,
        );
        assert_eq!(sub.rows.len(), b.row_range.len(), "same height");
        assert_eq!(b.origin_col, 0, "at the body's left edge");
        for (fr, fullr) in sub.rows.iter().zip(full_rows.iter()) {
            assert_eq!(row_text(fr), row_text(fullr), "same rendered text per row");
            let a: Vec<bool> = fr.items.iter().map(|it| it.emph.bold).collect();
            let c: Vec<bool> = fullr.items.iter().map(|it| it.emph.bold).collect();
            assert_eq!(a, c, "materialized bold matches per item");
        }
        assert!(
            full_rows
                .iter()
                .flat_map(|r| &r.items)
                .any(|it| it.emph.bold),
            "inherited bold reached the boundary content"
        );
    }

    #[test]
    fn geometry_documentelement_covers_the_whole_document_height() {
        let (dom, boxes) = measure(
            r#"<body style="margin:0"><div style="height:100px">a</div><div style="height:60px">b</div></body>"#,
            40,
            24,
        );
        let html = dom
            .descendants(crate::dom::DOCUMENT)
            .find(|&n| dom.tag_name(n) == Some("html"))
            .unwrap();
        assert_eq!(
            boxes.get(&html).unwrap().height,
            160.0,
            "documentElement covers the full 160px document"
        );
    }

    // ---- the P8 gate: alpha-composite of transparent image overlaps ----

    /// Two `<img>` abspos-stacked in a positioned box, `badge` offset `left_px`
    /// from `base` so they partially overlap. Both are 6×4 cells; `badge`'s
    /// transparency is `badge_alpha`.
    fn overlap_page(left_px: u32, base_alpha: bool, badge_alpha: bool) -> Output {
        let images = img_sizes(&[
            ("http://e.com/base.png", 6, 4),
            ("http://e.com/badge.png", 6, 4),
        ]);
        let mut alpha = HashMap::new();
        alpha.insert("http://e.com/base.png".to_string(), base_alpha);
        alpha.insert("http://e.com/badge.png".to_string(), badge_alpha);
        let html = format!(
            r#"<body style="margin:0"><div style="position:relative;width:120px;height:64px">
                <img src="base.png" style="position:absolute;left:0;top:0">
                <img src="badge.png" style="position:absolute;left:{left_px}px;top:0">
               </div></body>"#
        );
        lay_full(&html, 80, &images, &alpha)
    }

    fn image_items(out: &Output) -> Vec<&Item> {
        out.rows
            .iter()
            .flat_map(|r| &r.items)
            .filter(|it| it.kind == ItemKind::Image)
            .collect()
    }

    #[test]
    fn a_transparent_image_over_another_folds_into_one_composite() {
        // base at col 0, badge at col 2 (16px) — they overlap cols 2..6. The
        // badge is transparent, so the pair becomes ONE synthetic composite the
        // app alpha-blends (the base shows through the badge's holes).
        let out = overlap_page(16, false, true);
        let imgs = image_items(&out);
        assert_eq!(imgs.len(), 1, "the overlap folds into one emission");
        let key = imgs[0].image.as_deref().unwrap();
        assert!(
            key.starts_with("x-trust-composite:"),
            "the emission is a composite ({key})"
        );
        // Union box: base cols 0..6 ∪ badge cols 2..8 = cols 0..8, 6→8 wide, 4 tall.
        assert_eq!((imgs[0].col, imgs[0].width, imgs[0].height), (0, 8, 4));
        // The side-table holds both layers in paint order (base first), with the
        // badge offset two cells into the union.
        let layers = out.composites.get(key).expect("layers registered");
        assert_eq!(layers.len(), 2);
        assert_eq!(layers[0].url, "http://e.com/base.png");
        assert_eq!(
            (layers[0].dcol, layers[0].drow, layers[0].w, layers[0].h),
            (0, 0, 6, 4)
        );
        assert_eq!(layers[1].url, "http://e.com/badge.png");
        assert_eq!(
            (layers[1].dcol, layers[1].drow, layers[1].w, layers[1].h),
            (2, 0, 6, 4)
        );
    }

    #[test]
    fn an_opaque_image_overlap_stays_two_separate_items() {
        // Same geometry, but the badge is OPAQUE — cell-overwrite is pixel-exact,
        // so the pair stays two cheap separate items (no composite, no re-encode
        // cost on a mutation of one).
        let out = overlap_page(16, false, false);
        assert!(
            out.composites.is_empty(),
            "no composite for an opaque overlap"
        );
        let imgs = image_items(&out);
        assert_eq!(imgs.len(), 2, "both images emit separately");
        assert!(
            imgs.iter().all(|it| !it
                .image
                .as_deref()
                .unwrap()
                .starts_with("x-trust-composite:")),
            "neither item is a composite"
        );
    }

    #[test]
    fn non_overlapping_transparent_images_are_not_grouped() {
        // badge 96px (12 cells) right of base — no overlap, so even a transparent
        // badge is left as its own item (nothing to composite through).
        let out = overlap_page(96, false, true);
        assert!(out.composites.is_empty(), "no overlap ⇒ no composite");
        assert_eq!(image_items(&out).len(), 2);
    }

    #[test]
    fn a_lone_transparent_image_is_never_a_composite() {
        // A single transparent image is unchanged — grouping needs ≥2 overlapping
        // images, so the zero-regression single-image path stays byte-identical.
        let images = img_sizes(&[("http://e.com/solo.png", 6, 4)]);
        let mut alpha = HashMap::new();
        alpha.insert("http://e.com/solo.png".to_string(), true);
        let out = lay_full(
            r#"<body style="margin:0"><img src="solo.png"></body>"#,
            80,
            &images,
            &alpha,
        );
        assert!(out.composites.is_empty());
        let imgs = image_items(&out);
        assert_eq!(imgs.len(), 1);
        assert_eq!(imgs[0].image.as_deref(), Some("http://e.com/solo.png"));
    }

    /// P8 perf gate (ignored — a timing measurement, not a pass/fail assert):
    /// `TRUST_LAYOUT2_BENCH=1 cargo test p8_layout_bench -- --ignored --nocapture`.
    /// Lays out a GitHub-scale synthetic page (a header, a nav flex row, and a
    /// grid of ~300 cards each with heading/text/image, several levels deep —
    /// ~5–6k elements) and reports ms/layout. Budget: low tens of ms.
    #[test]
    #[ignore = "manual perf measurement"]
    fn p8_layout_bench() {
        let mut html =
            String::from(r#"<body style="margin:0"><header style="display:flex;gap:8px">"#);
        for i in 0..12 {
            html.push_str(&format!(
                r#"<a href="/n{i}" style="padding:4px">Nav item {i}</a>"#
            ));
        }
        html.push_str(
            r#"</header><main style="display:grid;grid-template-columns:repeat(3,1fr);gap:16px">"#,
        );
        for i in 0..300 {
            html.push_str(&format!(
                r#"<article style="display:flex;flex-direction:column;gap:4px;padding:8px">
                    <img src="/thumb{}.png" alt="thumb">
                    <h3>Card heading number {i} with a fairly long title that wraps</h3>
                    <p>Body copy for card {i}: several words of running text that the
                       inline breaker has to lay across the card's flexed width, with a
                       <a href="/c{i}">link</a> in the middle for good measure.</p>
                    <div style="display:flex;gap:4px"><span>a</span><span>b</span><span>c</span></div>
                   </article>"#,
                i % 20
            ));
        }
        html.push_str("</main></body>");
        let images: ImageSizes = (0..20)
            .map(|i| (format!("http://e.com/thumb{i}.png"), (96u32, 128u32)))
            .collect();
        let dom = Dom::parse_document(&html);
        let base = Url::parse("http://e.com/").unwrap();
        // Warm once (fills the style index / rule-hash caches shared per epoch),
        // then time repeated full layouts (each builds a fresh Flow — no cross-
        // call intrinsic memo, the real per-render cost).
        let _ = lay_out_document(
            &dom,
            &base,
            TerminalViewport::new(120, 40, 8.0, 16.0),
            &[],
            &HashMap::new(),
            &images,
            &HashMap::new(),
        );
        let iters = 20;
        let t0 = std::time::Instant::now();
        let mut rows = 0;
        for _ in 0..iters {
            let out = lay_out_document(
                &dom,
                &base,
                TerminalViewport::new(120, 40, 8.0, 16.0),
                &[],
                &HashMap::new(),
                &images,
                &HashMap::new(),
            );
            rows = out.rows.len();
        }
        let per = t0.elapsed().as_secs_f64() * 1000.0 / f64::from(iters);
        println!(
            "p8_layout_bench: {} nodes → {rows} rows, {per:.2} ms/layout (budget: low tens of ms)",
            dom.node_count()
        );
    }

    #[test]
    fn an_empty_alpha_map_disables_grouping_entirely() {
        // The pre-decode / harness default (no alpha info) never groups, so the
        // always-correct separate-image path is preserved.
        let images = img_sizes(&[
            ("http://e.com/base.png", 6, 4),
            ("http://e.com/badge.png", 6, 4),
        ]);
        let out = lay_full(
            r#"<body style="margin:0"><div style="position:relative;width:120px;height:64px">
                <img src="base.png" style="position:absolute;left:0;top:0">
                <img src="badge.png" style="position:absolute;left:16px;top:0">
               </div></body>"#,
            80,
            &images,
            &HashMap::new(),
        );
        assert!(out.composites.is_empty(), "empty alpha ⇒ no grouping");
    }

    // ---- P8b-1: floats (CSS 2.1 §9.5) ----------------------------------------
    // Cells are 8×16px, body margin 0 → content at col 0. Image sizes are in
    // cells (12×4 = 96×64px = 12 cols, 4 rows).

    /// The row/col of the first item whose text contains `t`.
    fn at(out: &Output, t: &str) -> (usize, usize) {
        let (r, it) = find(out, t);
        (r, it.col as usize)
    }

    #[test]
    fn float_left_shortens_every_line_box_beside_it() {
        // A 12×3 left float and a paragraph long enough to overflow it: the text
        // flows in the shortened band beside the float on EVERY overlapping row
        // (not just the first), then returns to full width below — the
        // humantooth readability case.
        let images = img_sizes(&[("http://e.com/f.png", 12, 3)]);
        let words = (0..60).map(|_| "aa").collect::<Vec<_>>().join(" ");
        let out = lay_images(
            &format!(
                r#"<body style="margin:0"><img src="f.png" style="float:left" alt="F"><p style="margin:0">{words}</p></body>"#
            ),
            40,
            &images,
        );
        let (_, img) = first_image(&out);
        assert_eq!((img.col, img.width, img.height), (0, 12, 3));
        // Rows 0..3 (the float's height) each carry text, shortened into
        // [12, 40) — beside the float on EVERY row, not only the first.
        for (row_index, row) in out.rows[..3].iter().enumerate() {
            let leftmost = row
                .items
                .iter()
                .filter(|i| i.image.is_none() && !i.text.trim().is_empty())
                .map(|i| i.col)
                .min();
            assert_eq!(
                leftmost,
                Some(12),
                "row {row_index} text sits just right of the float"
            );
        }
        // Below the float, text returns to the left edge.
        let below = out.rows.iter().skip(3).any(|row| {
            row.items
                .iter()
                .any(|i| !i.text.trim().is_empty() && i.col == 0)
        });
        assert!(below, "text returns to full width below the 3-row float");
    }

    #[test]
    fn trailing_float_shares_current_line_and_shifts_preceding_inline_content() {
        // CSS 2.2 §9.5's explicit <p>a<span style="float:right">b</span></p>
        // example. Exercise both sides, including an atomic inline predecessor.
        for (side, expected_text_x, expected_float_x) in
            [("right", 0.0, 240.0), ("left", 60.0, 0.0)]
        {
            let html = format!(
                "<style>body{{margin:0;font-size:16px;line-height:24px}}p{{margin:0}}span{{float:{side};width:60px;height:24px}}</style><p>label<span>badge</span></p>"
            );
            let layout = lay_graphical(&html, 300.0, &ImageSizes::new());
            let (text_x, text_y, _) = graphical_text(&layout, "label");
            let (float_x, float_y, _) = graphical_text(&layout, "badge");
            assert!(
                (text_y - float_y).abs() < 0.1,
                "{side}: float shares the line"
            );
            assert!(
                (text_x - expected_text_x).abs() < 0.1,
                "{side}: text x={text_x}"
            );
            assert!(
                (float_x - expected_float_x).abs() < 0.1,
                "{side}: float x={float_x}"
            );
        }
        let layout = lay_graphical(
            "<body style='margin:0'><b style='display:inline-block;width:80px'>atomic</b><i style='float:left;width:60px'>float</i>after</body>",
            300.0,
            &ImageSizes::new(),
        );
        let (x, _, _) = graphical_text(&layout, "atomic");
        assert!(
            (x - 60.0).abs() < 0.1,
            "atomic inline moves with the shortened line"
        );
    }

    #[test]
    fn graphical_float_bands_follow_variable_height_line_boxes() {
        let images = HashMap::from([("http://e.com/f.png".to_string(), (48u32, 50u32))]);
        let words = (0..30).map(|_| "word").collect::<Vec<_>>().join(" ");
        let layout = lay_graphical(
            &format!(
                r#"<body style="margin:0"><img src="f.png" style="float:left"><p style="margin:0;font-size:24px;line-height:1.1">{words}</p></body>"#
            ),
            180.0,
            &images,
        );
        let origins: Vec<_> = layout
            .paint
            .primitives
            .iter()
            .filter_map(|primitive| match primitive {
                crate::render::Primitive::GlyphRun { origin, .. } => Some(*origin),
                _ => None,
            })
            .collect();
        assert!(
            origins
                .iter()
                .filter(|origin| origin.y < 50.0)
                .all(|origin| origin.x >= 48.0),
            "every overlapping variable-height line is shortened by the float"
        );
        assert!(
            origins
                .iter()
                .any(|origin| origin.y >= 50.0 && origin.x < 1.0),
            "a later line returns to the full band below the 50px float"
        );
    }

    #[test]
    fn float_right_pins_to_the_right_edge() {
        let images = img_sizes(&[("http://e.com/f.png", 10, 3)]);
        let out = lay_images(
            r#"<body style="margin:0"><img src="f.png" style="float:right" alt="F"><p style="margin:0">alpha beta gamma delta epsilon zeta eta theta</p></body>"#,
            40,
            &images,
        );
        let (_, img) = first_image(&out);
        assert_eq!(img.col, 30, "float:right pinned to 40-10");
        // No text crosses into the float's columns.
        let max_right = out
            .rows
            .iter()
            .flat_map(|r| &r.items)
            .filter(|i| i.image.is_none())
            .map(|i| i.col + i.width)
            .max()
            .unwrap_or(0);
        assert!(
            max_right <= 30,
            "text stays left of the right float: {max_right}"
        );
    }

    #[test]
    fn two_left_floats_stack_then_the_third_drops() {
        // Three 15×3 left floats in 40 cols: two fit side by side (0, 15); the
        // third can't (30+15 > 40) so it drops to a fresh shelf below (§9.5.1
        // rule 2 — later same-side floats go right OR lower).
        let images = img_sizes(&[
            ("http://e.com/a.png", 15, 3),
            ("http://e.com/b.png", 15, 3),
            ("http://e.com/c.png", 15, 3),
        ]);
        let out = lay_images(
            r#"<body style="margin:0"><img src="a.png" style="float:left" alt="A"><img src="b.png" style="float:left" alt="B"><img src="c.png" style="float:left" alt="C"></body>"#,
            40,
            &images,
        );
        let imgs: Vec<&Item> = out
            .rows
            .iter()
            .flat_map(|r| &r.items)
            .filter(|i| i.image.is_some())
            .collect();
        let a = imgs
            .iter()
            .find(|i| i.image.as_deref() == Some("http://e.com/a.png"))
            .unwrap();
        let b = imgs
            .iter()
            .find(|i| i.image.as_deref() == Some("http://e.com/b.png"))
            .unwrap();
        assert_eq!(a.col, 0);
        assert_eq!(b.col, 15, "second left float sits beside the first");
        // The third dropped: it must occupy a row at/after the first shelf's
        // bottom (row 3), back at the left edge.
        let c_row = out
            .rows
            .iter()
            .enumerate()
            .find(|(_, row)| {
                row.items
                    .iter()
                    .any(|i| i.image.as_deref() == Some("http://e.com/c.png"))
            })
            .map(|(r, _)| r)
            .expect("third float placed");
        assert!(
            c_row >= 3,
            "third float dropped to a new shelf: row {c_row}"
        );
    }

    #[test]
    fn clear_on_float_drops_below_the_entire_previous_shelf() {
        // CSS 2.2 §9.5.2 adds constraint #10 for a floated box with `clear`:
        // its outer top must be below every earlier float on the cleared side.
        // Bootstrap-style album grids rely on this on every sixth child. If
        // the constraint is ignored, a shorter sixth column leaves room beside
        // a taller earlier column and produces the site's recurring 6/2/6 rows.
        let html = r#"
            <style>
              #albums { width: 1320px }
              .album { float: left; width: 220px; height: 100px }
              #a4 { height: 130px }
              .album:nth-child(6n + 1) { clear: left }
            </style>
            <body style="margin:0"><div id="albums">
              <div id="a1" class="album"></div><div id="a2" class="album"></div>
              <div id="a3" class="album"></div><div id="a4" class="album"></div>
              <div id="a5" class="album"></div><div id="a6" class="album"></div>
              <div id="a7" class="album"></div><div id="a8" class="album"></div>
              <div id="a9" class="album"></div><div id="a10" class="album"></div>
              <div id="a11" class="album"></div><div id="a12" class="album"></div>
              <div id="a13" class="album"></div>
            </div></body>
        "#;
        let dom = Dom::parse_document(html);
        let layout = lay_graphical(html, 1320.0, &HashMap::new());
        let rect = |id: &str| {
            let node = dom.get_by_id(id).unwrap();
            layout.boxes.get(&node).copied().unwrap_or_else(|| {
                panic!("missing graphical box for #{id}");
            })
        };
        let a4 = rect("a4");
        let a7 = rect("a7");
        let a8 = rect("a8");
        let a13 = rect("a13");
        assert!(
            a7.top >= a4.top + a4.height - 0.01,
            "clear:left float starts below the tallest previous float: a4={a4:?}, a7={a7:?}"
        );
        assert!(
            (a8.top - a7.top).abs() < 0.01,
            "the cleared shelf remains a six-column row: a7={a7:?}, a8={a8:?}"
        );
        assert!(
            a13.top >= a7.top + a7.height - 0.01,
            "the next clear:left float starts below the complete second shelf: a7={a7:?}, a13={a13:?}"
        );
    }

    #[test]
    fn left_and_right_float_frame_the_text_between() {
        // A left float and a right float on the same band; text fills the gap
        // between them (§9.5.1 rule 3 — a left float's right edge stays left of
        // an adjacent right float).
        let images = img_sizes(&[("http://e.com/l.png", 8, 3), ("http://e.com/r.png", 8, 3)]);
        let out = lay_images(
            r#"<body style="margin:0"><img src="l.png" style="float:left" alt="L"><img src="r.png" style="float:right" alt="R"><p style="margin:0">one two three four five six</p></body>"#,
            40,
            &images,
        );
        let (_, txt) = find(&out, "one");
        assert!(txt.col >= 8, "text starts right of the left float");
        let right_edge = out.rows[0]
            .items
            .iter()
            .filter(|i| i.image.is_none())
            .map(|i| i.col + i.width)
            .max()
            .unwrap_or(0);
        assert!(right_edge <= 32, "text ends left of the right float (40-8)");
    }

    #[test]
    fn final_under_ruby_uses_padding_but_cannot_reduce_float_clearance() {
        for (reading, expected) in [(50., 150.), (100., 150.), (150., 170.)] {
            let html = format!(
                r#"<!doctype html><style>
               body{{margin:0}} #float{{float:left;width:100px;height:100px}}
               #container{{padding-bottom:50px;line-height:20px}}
               ruby{{ruby-position:under}} i{{display:inline-block;width:20px;height:20px}}
               rt i{{width:50px;height:{reading}px}}
            </style><div id=float></div><div id=container><ruby><i></i><rt><i></i></rt></ruby><br clear=all></div>"#
            );
            let dom = Dom::parse_document(&html);
            let layout = lay_graphical(&html, 640., &HashMap::new());
            let rect = layout.boxes[&dom.get_by_id("container").unwrap()];
            assert_eq!(rect.height, expected, "reading {reading}");
        }
    }

    #[test]
    fn html_break_geometry_and_clearance_follow_float_sides_and_the_cascade() {
        for (attr, height) in [
            ("clear=AlL", 88.),
            ("clear=both", 88.),
            ("clear=left", 88.),
            ("clear=right", 20.),
            ("clear=all style='clear:none'", 20.),
            ("clear=other", 20.),
        ] {
            let html = format!(
                "<!doctype html><body style='margin:0;font:16px/20px sans-serif'><div style='float:left;width:30px;height:88px'></div><div id=line>test<br id=br {attr}></div><div id=next>next</div>"
            );
            let dom = Dom::parse_document(&html);
            let layout = lay_graphical(&html, 640., &HashMap::new());
            let r = |id| layout.boxes[&dom.get_by_id(id).unwrap()];
            assert_eq!(r("line").height, height, "{attr}");
            assert_eq!(r("next").top, height, "{attr}");
            assert_eq!(r("br").width, 0.);
            assert!(r("br").height > 0. && r("br").left > 30.);
        }
    }

    #[test]
    fn html_break_empty_inline_has_no_glyph_and_contents_suppresses_unusual_boxes() {
        let html = r#"<!doctype html><body style='margin:0;font:16px/20px sans-serif'>
        <div id=first>one<br id=break>two</div>
        <div id=second>one<br id=hidden style="display:contents">two</div>
        <meter style='display:contents'>fallback</meter>"#;
        let dom = Dom::parse_document(html);
        let layout = lay_graphical(html, 640., &HashMap::new());
        assert!(!layout.boxes.contains_key(&dom.get_by_id("hidden").unwrap()));
        assert_eq!(layout.boxes[&dom.get_by_id("first").unwrap()].height, 40.);
        assert_eq!(layout.boxes[&dom.get_by_id("second").unwrap()].height, 20.);
        let out = lay(html, 80);
        assert_eq!(terminal_text(&out), "onetwoonetwo");
    }

    #[test]
    fn clear_both_drops_a_block_below_the_float() {
        let images = img_sizes(&[("http://e.com/f.png", 12, 5)]);
        let out = lay_images(
            r#"<body style="margin:0"><img src="f.png" style="float:left" alt="F"><p style="margin:0">beside</p><p style="margin:0;clear:both">cleared</p></body>"#,
            40,
            &images,
        );
        let beside = at(&out, "beside");
        let cleared = at(&out, "cleared");
        assert!(beside.1 >= 12, "first para sits beside the float");
        assert_eq!(cleared.1, 0, "cleared para is full width");
        assert!(
            cleared.0 >= 5,
            "clear:both drops it below the 5-row float: {}",
            cleared.0
        );
    }

    #[test]
    fn a_float_wraps_content_across_following_blocks() {
        // A tall float beside two separate paragraphs: both flow beside it
        // (floats persist across sibling blocks in the same BFC — §9.5).
        let images = img_sizes(&[("http://e.com/f.png", 12, 6)]);
        let out = lay_images(
            r#"<body style="margin:0"><img src="f.png" style="float:left" alt="F"><p style="margin:0">one two</p><p style="margin:0">four five</p></body>"#,
            40,
            &images,
        );
        let one = at(&out, "one");
        let four = at(&out, "four");
        assert!(one.1 >= 12, "first block beside the float");
        assert!(
            four.1 >= 12,
            "second block ALSO beside the float across blocks"
        );
        assert!(four.0 < 6, "both within the 6-row float's height");
    }

    #[test]
    fn auto_width_float_shrinks_to_fit_its_content() {
        // A width:auto float sizes to its content (shrink-to-fit, §10.3.5), so
        // the text beside it starts just past that content, not at some full
        // column width.
        let out = lay(
            r#"<body style="margin:0"><div style="float:left">Hi</div><p style="margin:0">beside the tag</p></body>"#,
            40,
        );
        let f = at(&out, "Hi");
        let beside = at(&out, "beside");
        assert_eq!(f.1, 0, "float at the left edge");
        assert_eq!(beside.1, 2, "text starts past the 2-cell 'Hi' float");
    }

    #[test]
    fn a_bfc_container_grows_to_contain_its_float() {
        // An `overflow:hidden` (BFC) box grows to enclose a float taller than
        // its other content (the clearfix idiom), so the following block starts
        // below the whole float, at full width.
        let images = img_sizes(&[("http://e.com/f.png", 10, 4)]);
        let out = lay_images(
            r#"<body style="margin:0"><div style="overflow:hidden"><img src="f.png" style="float:left" alt="F"></div><p style="margin:0">after</p></body>"#,
            40,
            &images,
        );
        let after = at(&out, "after");
        assert_eq!(after.1, 0, "following block is full width");
        assert!(
            after.0 >= 4,
            "the BFC contained the 4-row float, pushing `after` below it: row {}",
            after.0
        );
    }

    #[test]
    fn float_only_bfc_keeps_its_top_edge_and_nonzero_clipping_box() {
        // CSS 2 #root-height: include participating floats' bottom margin
        // edges without moving the formatting-context root's top edge.
        for context in ["overflow:hidden", "overflow-y:hidden", "display:flow-root"] {
            let html = format!(
                r#"<body style="margin:0"><span style="display:inline-block">
                <ul id="list" style="{context};margin:0;padding:0;list-style:none">
                  <li id="first" style="float:left;width:80px;height:30px">first</li>
                  <li id="second" style="float:left;width:60px;height:20px;margin-bottom:15px">second</li>
                </ul></span><div id="after">after</div></body>"#
            );
            let (dom, boxes) = measure(&html, 40, 20);
            let list = rect(&dom, &boxes, "list");
            let first = rect(&dom, &boxes, "first");
            let second = rect(&dom, &boxes, "second");
            assert_eq!(list.top, first.top, "{context}: preserve top edge");
            assert_eq!(list.height, 35.0, "{context}: include bottom margin");
            assert_eq!(second.left, first.left + 80.0, "{context}");
            assert!(rect(&dom, &boxes, "after").top >= list.top + list.height);
        }
    }

    #[test]
    fn an_auto_width_bfc_uses_the_remaining_band_beside_a_float() {
        // CSS 2.2 §9.5: the BFC root's BORDER box may be narrowed beside a
        // float, but must not overlap the float's MARGIN box. This is the
        // canonical media-object/article-list pattern used by 9to5linux.com.
        let images = img_sizes(&[("http://e.com/f.png", 10, 4)]);
        let (dom, boxes) = measure_images(
            r#"<body style="margin:0"><img src="f.png" style="float:left;margin-right:16px"><div id="content" style="overflow:hidden"><p style="margin:0">headline and summary</p></div></body>"#,
            40,
            20,
            &images,
        );
        let content = rect(&dom, &boxes, "content");
        assert_eq!(content.left, 96.0, "80px image + 16px float margin");
        assert_eq!(content.width, 224.0, "the BFC uses the remaining 28 cols");
    }

    #[test]
    fn a_right_float_narrows_an_auto_width_bfc_from_the_other_side() {
        let images = img_sizes(&[("http://e.com/f.png", 10, 4)]);
        let (dom, boxes) = measure_images(
            r#"<body style="margin:0"><img src="f.png" style="float:right;margin-left:16px"><div id="content" style="overflow:hidden"><p style="margin:0">headline and summary</p></div></body>"#,
            40,
            20,
            &images,
        );
        let content = rect(&dom, &boxes, "content");
        assert_eq!(content.left, 0.0);
        assert_eq!(content.width, 224.0, "the right float excludes 12 cols");
    }

    #[test]
    fn a_definite_bfc_that_cannot_fit_is_placed_below_the_float() {
        // CSS 2.2 §9.5 permits clearing the BFC root when its used width
        // cannot fit beside the preceding float.
        let images = img_sizes(&[("http://e.com/f.png", 12, 4)]);
        let (dom, boxes) = measure_images(
            r#"<body style="margin:0"><img src="f.png" style="float:left"><div id="content" style="overflow:hidden;width:280px"><p style="margin:0">wide</p></div></body>"#,
            40,
            20,
            &images,
        );
        let content = rect(&dom, &boxes, "content");
        assert_eq!(content.left, 0.0);
        assert!(
            content.top >= 64.0,
            "the 280px BFC clears the 96px-wide, 64px-tall float: {content:?}"
        );
        assert_eq!(content.width, 280.0);
    }

    #[test]
    fn overflow_clip_does_not_establish_a_bfc() {
        // CSS Overflow 3 §3.1 explicitly distinguishes `clip` from
        // `hidden`: clip does not establish an independent formatting context,
        // so the block box remains full-width while its LINE boxes wrap.
        let images = img_sizes(&[("http://e.com/f.png", 10, 4)]);
        let (dom, boxes) = measure_images(
            r#"<body style="margin:0"><img src="f.png" style="float:left"><div id="content" style="overflow:clip"><p style="margin:0">headline and summary</p></div></body>"#,
            40,
            20,
            &images,
        );
        let content = rect(&dom, &boxes, "content");
        assert_eq!(content.left, 0.0);
        assert_eq!(content.width, 320.0);
    }

    #[test]
    fn a_clearing_pseudo_contains_the_media_float_without_isolating_text() {
        // The generated `::after { clear:both }` is a final in-flow child, not
        // a new formatting context. It expands the article through the float;
        // the overflow-hidden sibling independently takes the adjacent band.
        let images = img_sizes(&[("http://e.com/f.png", 10, 4)]);
        let (dom, boxes) = measure_images(
            r#"<style>.clearfix::after{content:"";display:table;clear:both}</style><body style="margin:0"><article id="entry" class="clearfix"><img src="f.png" style="float:left;margin-right:16px"><div id="content" style="overflow:hidden"><p style="margin:0">headline and summary</p></div></article><div id="next">next article</div></body>"#,
            40,
            20,
            &images,
        );
        let entry = rect(&dom, &boxes, "entry");
        let content = rect(&dom, &boxes, "content");
        let next = rect(&dom, &boxes, "next");
        assert_eq!((content.left, content.width), (96.0, 224.0));
        assert!(
            entry.height >= 64.0,
            "clearfix contains the float: {entry:?}"
        );
        assert!(
            next.top >= 64.0,
            "the next article starts below the contained float: {next:?}"
        );
    }

    #[test]
    fn clear_on_an_ungenerated_pseudo_does_not_create_a_clearfix() {
        // CSS Content 3 §1: `content:normal` computes to `none` on ::after,
        // inhibiting pseudo-element creation. Its `clear` declaration therefore
        // cannot make the float-only parent contain its float.
        let images = img_sizes(&[("http://e.com/f.png", 10, 4)]);
        let (dom, boxes) = measure_images(
            r#"<style>.not-a-clearfix::after{clear:both}</style><body style="margin:0"><div id="entry" class="not-a-clearfix"><img src="f.png" style="float:left"></div><div id="next">next</div></body>"#,
            40,
            20,
            &images,
        );
        assert_eq!(rect(&dom, &boxes, "entry").height, 0.0);
        assert_eq!(
            rect(&dom, &boxes, "next").top,
            0.0,
            "the following block remains beside the uncontained float"
        );
    }

    // ---- P8b-2: multi-column (css-multicol-1) --------------------------------
    // 40 cols = 320px, `column-gap:normal` = 1em = 16px = 2 cells. column-count:2
    // ⇒ N=2, W=(320-16)/2 = 152px = 19 cells; column 0 at col 0, column 1 at
    // 168px = col 21.

    /// The set of distinct starting columns of non-blank text items.
    fn text_cols(out: &Output) -> Vec<usize> {
        let mut cs: Vec<usize> = out
            .rows
            .iter()
            .flat_map(|r| &r.items)
            .filter(|i| !i.text.trim().is_empty())
            .map(|i| i.col as usize)
            .collect();
        cs.sort_unstable();
        cs.dedup();
        cs
    }

    #[test]
    fn column_count_2_balances_into_two_columns() {
        let words = (0..40)
            .map(|i| format!("w{i}"))
            .collect::<Vec<_>>()
            .join(" ");
        let out = lay(
            &format!(
                r#"<body style="margin:0"><div style="column-count:2"><p style="margin:0">{words}</p></div></body>"#
            ),
            40,
        );
        // Column 0 sits at the left edge; column 1 past the 19-cell column + gap.
        let cols = text_cols(&out);
        assert!(cols.contains(&0), "column 0 at the left edge: {cols:?}");
        assert!(
            cols.iter().any(|&c| (21..40).contains(&c)),
            "column 1 starts past the gap (col ~21): {cols:?}"
        );
        // No text sits in the gap [19, 21).
        assert!(
            !cols.iter().any(|&c| (19..21).contains(&c)),
            "the column gap is empty: {cols:?}"
        );
        // Column 1 was lifted to the top by balancing, not stacked below.
        let col1_top = out.rows.iter().position(|r| {
            r.items
                .iter()
                .any(|i| i.col >= 21 && !i.text.trim().is_empty())
        });
        assert!(
            col1_top.is_some_and(|r| r <= 1),
            "column 1 begins near the top: {col1_top:?}"
        );
    }

    #[test]
    fn column_width_resolves_the_count_from_available_width() {
        // §3.4 case 2: column-width:150px in 320px, gap 16px →
        // N = floor((320+16)/(150+16)) = floor(2.02) = 2.
        let words = (0..40)
            .map(|i| format!("w{i}"))
            .collect::<Vec<_>>()
            .join(" ");
        let out = lay(
            &format!(
                r#"<body style="margin:0"><div style="column-width:150px"><p style="margin:0">{words}</p></div></body>"#
            ),
            40,
        );
        let cols = text_cols(&out);
        assert!(cols.contains(&0), "column 0: {cols:?}");
        assert!(
            cols.iter().any(|&c| c >= 21),
            "a second column resolved: {cols:?}"
        );
    }

    #[test]
    fn column_count_caps_the_width_derived_count() {
        // §3.4 case 3: both specified — count is the min of the two. A narrow
        // column-width would allow 3 columns in 60 cols, but column-count:2 caps
        // it at 2.
        let words = (0..60)
            .map(|i| format!("w{i}"))
            .collect::<Vec<_>>()
            .join(" ");
        let out = lay(
            &format!(
                r#"<body style="margin:0"><div style="column-count:2;column-width:80px"><p style="margin:0">{words}</p></div></body>"#
            ),
            60,
        );
        // 60 cols = 480px; column-width 80px would give floor((480+16)/96)=5,
        // capped to 2. Two columns: 0 and past the midpoint gap.
        let cols = text_cols(&out);
        let far = cols.iter().copied().max().unwrap_or(0);
        assert!(cols.contains(&0), "column 0: {cols:?}");
        assert!(
            (28..40).contains(&far),
            "exactly two columns (2nd near mid): far col {far}"
        );
    }

    #[test]
    fn column_count_1_is_plain_block_flow() {
        // A single column is a no-op: text fills the full width and never leaves
        // a mid-column gap.
        let words = (0..30)
            .map(|i| format!("w{i}"))
            .collect::<Vec<_>>()
            .join(" ");
        let out = lay(
            &format!(
                r#"<body style="margin:0"><div style="column-count:1"><p style="margin:0">{words}</p></div></body>"#
            ),
            40,
        );
        // Full-width flow reaches well past a 19-cell column boundary on line 0.
        let line0_right = out.rows[0]
            .items
            .iter()
            .map(|i| i.col + i.width)
            .max()
            .unwrap_or(0);
        assert!(
            line0_right > 30,
            "single column fills the full width: {line0_right}"
        );
    }

    #[test]
    fn column_count_3_makes_three_columns() {
        // 60 cols = 480px, gap 16px, N=3, W=(480-32)/3 ≈ 149px ≈ 18 cells;
        // columns at 0, ~21, ~41.
        let words = (0..60)
            .map(|i| format!("w{i}"))
            .collect::<Vec<_>>()
            .join(" ");
        let out = lay(
            &format!(
                r#"<body style="margin:0"><div style="column-count:3"><p style="margin:0">{words}</p></div></body>"#
            ),
            60,
        );
        let cols = text_cols(&out);
        assert!(cols.contains(&0), "col 0: {cols:?}");
        assert!(
            cols.iter().any(|&c| (18..26).contains(&c)),
            "col 1 region: {cols:?}"
        );
        assert!(
            cols.iter().any(|&c| (38..48).contains(&c)),
            "col 2 region: {cols:?}"
        );
    }

    #[test]
    fn align_content_aligns_block_container_contents() {
        // CSS Box Alignment 3 #distribution-block: the contents as a unit in
        // the block axis, safe by default, with content-distribution
        // fallbacks; the block becomes an independent formatting context.
        let top = |style: &str, child: &str| {
            let html = format!(
                "<style>body{{margin:0}}</style><div style='height:100px;{style}'>{child}</div>"
            );
            let dom = Dom::parse_document(&html);
            let layout = lay_out_graphical(
                &dom,
                &Url::parse("http://e.com/").unwrap(),
                Viewport::new(400.0, 300.0),
                &[],
                &Default::default(),
                &ImageSizes::new(),
            );
            layout.boxes[&dom.get_by_id("c").unwrap()].top
        };
        let child = "<p id=c style='margin:0;height:20px'></p>";
        assert_eq!(top("", child), 0.0);
        assert_eq!(top("align-content:normal", child), 0.0);
        assert_eq!(top("align-content:center", child), 40.0);
        assert_eq!(top("align-content:end", child), 80.0);
        assert_eq!(top("align-content:flex-end", child), 80.0);
        assert_eq!(top("align-content:space-around", child), 40.0);
        assert_eq!(top("align-content:space-between", child), 0.0);
        assert_eq!(top("align-content:last baseline", child), 80.0);
        // Overflowing contents stay at the start unless `unsafe`.
        let tall = "<p id=c style='margin:0;height:140px'></p>";
        assert_eq!(top("align-content:center", tall), 0.0);
        assert_eq!(top("align-content:safe end", tall), 0.0);
        assert_eq!(top("align-content:unsafe center", tall), -20.0);
        // Child margins stay inside the independent formatting context.
        let margins = "<p id=c style='margin:10px 0;height:20px'></p>";
        assert_eq!(top("align-content:end", margins), 70.0);
        // A min-height grows the box past its contents.
        assert_eq!(
            top("height:auto;min-height:60px;align-content:center", child),
            20.0
        );
        // Flex items and table cells align their contents too.
        let item = |style: &str| {
            let html = format!(
                "<style>body{{margin:0}}</style><div style='display:flex;height:100px'>\
                 <div style='{style}'><p id=c style='margin:0;height:20px'></p></div></div>\
                 <table style='border-spacing:0'><tr><td style='height:100px;padding:0;{style}'>\
                 <p id=d style='margin:0;height:20px'></p></td></tr></table>"
            );
            let dom = Dom::parse_document(&html);
            let layout = lay_out_graphical(
                &dom,
                &Url::parse("http://e.com/").unwrap(),
                Viewport::new(400.0, 300.0),
                &[],
                &Default::default(),
                &ImageSizes::new(),
            );
            (
                layout.boxes[&dom.get_by_id("c").unwrap()].top,
                layout.boxes[&dom.get_by_id("d").unwrap()].top - 100.0,
            )
        };
        assert_eq!(item("vertical-align:top"), (0.0, 0.0));
        assert_eq!(item("vertical-align:top;align-content:end"), (80.0, 80.0));
    }
}
