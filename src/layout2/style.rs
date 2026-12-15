//! Per-box style snapshots for the layout2 engine.
//!
//! Reads go through dom.rs's cascade (`computed_value` — the single
//! inheritance authority, memoized per epoch) exactly once per box when the
//! box tree is built; layout then works from typed values, never strings.
//! The UA stylesheet lives here too: the WHATWG HTML Rendering section's
//! margins/padding (body 8px, `p` 1em block margins, list 40px gutters, the
//! heading scale), expressed in px at snapshot time through the element's own
//! font size (`Dom::font_px` already applies the h1-h6/small/big factors).

use url::Url;

use crate::dom::{Dom, NodeId, PseudoEl};
use crate::layout2::{Emphasis, NO_NODE};
use crate::layout2::{
    ItemKind, TextTransform, UnitSource, Units, WhiteSpace, css_is_italic, css_length_px,
};

use super::value::{Len, Vp};

/// Sides index order used throughout: Top, Right, Bottom, Left.
pub(crate) const TOP: usize = 0;
pub(crate) const RIGHT: usize = 1;
pub(crate) const BOTTOM: usize = 2;
pub(crate) const LEFT: usize = 3;

/// The CSS UI outline decoration retained with a fragment. Outlines are
/// paint-only: unlike borders they do not participate in sizing or flow.
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub(crate) struct Outline {
    pub width: f32,
    pub offset: f32,
    pub style: OutlineStyle,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(crate) enum OutlineStyle {
    #[default]
    None,
    Hidden,
    Solid,
    Dashed,
    Dotted,
    Double,
    Groove,
    Ridge,
    Inset,
    Outset,
    Auto,
}

impl Outline {
    pub const NONE: Self = Self {
        width: 0.0,
        offset: 0.0,
        style: OutlineStyle::None,
    };

    pub fn paints(self) -> bool {
        self.width > 0.0 && !matches!(self.style, OutlineStyle::None | OutlineStyle::Hidden)
    }
}

/// What the typed style snapshots (`BoxStyle::of`, `InlineStyle::derive`)
/// read about an element: the DOM on the page thread, or a style
/// computation's view of it during a parallel style pass.
pub(crate) trait StyleSource: UnitSource {
    fn tag_name(&self, id: NodeId) -> Option<&str>;
    fn namespace_uri(&self, id: NodeId) -> Option<&str>;
    fn attr(&self, id: NodeId, name: &str) -> Option<&str>;
    /// A TRust presentation marker; see `Dom::internal_marker`.
    fn internal_marker(&self, id: NodeId, name: &str) -> Option<&str>;
    /// Tree parent. Panics for an unknown id.
    fn parent(&self, id: NodeId) -> Option<NodeId>;
    fn children(&self, id: NodeId) -> Vec<NodeId>;
    /// The character data of a Text node. Panics for an unknown id.
    fn text(&self, id: NodeId) -> Option<&str>;
    fn is_element(&self, id: NodeId) -> bool;
    fn in_quirks_mode(&self, id: NodeId) -> bool;
    fn device_pixel_ratio(&self) -> f32;
    fn render_clickable(&self, id: NodeId) -> bool;
    fn inherited_lang(&self, id: NodeId) -> Option<&str>;
    fn is_document_element(&self, id: NodeId) -> bool;
    fn computed_display(&self, id: NodeId) -> Option<String>;
    /// The used display: the cascade's, else the element's UA default.
    fn effective_display(&self, id: NodeId) -> Option<String>;
    fn display_is_blockified(&self, id: NodeId) -> bool;
    fn css_animation_definitions(&self, id: NodeId) -> Vec<crate::dom::CssAnimationDefinition>;
    fn legacy_line_clamp(&self, id: NodeId) -> Option<usize>;
    fn size_container_kind(&self, id: NodeId) -> u8;
    fn auto_content_state(&self, id: NodeId) -> Option<bool>;
    fn remembered_contain_intrinsic_sizes(
        &self,
        _id: NodeId,
        _auto: [bool; 2],
        _vertical: bool,
    ) -> Option<[Option<f32>; 2]> {
        None
    }
    fn effective_opacity(&self, id: NodeId) -> f32;
    fn text_decoration(&self, id: NodeId) -> (bool, bool);
    fn author_declares(&self, id: NodeId, prop: &str) -> bool;
    fn font_size_zero(&self, id: NodeId) -> Option<bool>;
    fn paint_suppressed(&self, id: NodeId) -> bool;
    fn visibility_hidden(&self, id: NodeId) -> bool;
    fn document_font_set(&self, id: NodeId) -> Option<std::sync::Arc<crate::text::FontSet>>;
    fn retained_box_style(
        &self,
        id: NodeId,
        context: crate::dom::BoxContext,
        compute: impl FnOnce() -> BoxStyle,
    ) -> BoxStyle;
    fn retained_inline_style(
        &self,
        id: NodeId,
        parent: &InlineStyle,
        base: &Url,
        compute: impl FnOnce() -> InlineStyle,
    ) -> InlineStyle;
}

/// The positioning scheme (CSS 2.1 §9.3.1; css-position-3 adds `sticky`).
#[derive(Copy, Clone, Debug, PartialEq, Eq)]
pub(crate) enum Pos {
    Static,
    /// Laid in normal flow, offset afterwards (§9.4.3).
    Relative,
    /// Out of flow; placed against its containing block (§9.6).
    Absolute,
    /// Absolute whose containing block is the viewport (§9.6.1); pinned.
    Fixed,
    /// Identical to relative at layout — its offsets are SCROLL-driven
    /// (css-position-3 §3.4), so at the initial scroll position the box sits
    /// exactly at its flow position. Always a stacking context (§2.2).
    Sticky,
}

impl Pos {
    pub fn of<D: StyleSource + ?Sized>(dom: &D, id: NodeId) -> Pos {
        match dom
            .computed_value_resolved(id, "position")
            .as_deref()
            .map(str::trim)
        {
            Some("relative") => Pos::Relative,
            Some("absolute") => Pos::Absolute,
            Some("fixed") => Pos::Fixed,
            Some("sticky") | Some("-webkit-sticky") => Pos::Sticky,
            _ => Pos::Static,
        }
    }

    /// §9.3.2: "positioned" = position other than static.
    pub fn positioned(self) -> bool {
        self != Pos::Static
    }

    /// Removed from normal flow entirely (§9.3/§9.6).
    pub fn out_of_flow(self) -> bool {
        matches!(self, Pos::Absolute | Pos::Fixed)
    }
}

/// The box-generation class of an element, resolved ONCE at box-tree build
/// (CSS 2.1 §9.2.4 `display`, through `Dom::effective_display` = author
/// cascade else the UA table). Block/inline/flex/grid/table formatting
/// contexts are all real; the remaining honest degradation is atomic
/// inline-levels (inline-block/inline-flex/inline-table) flowing as plain
/// inlines until the atomic-inline phase.
#[derive(Copy, Clone, Debug, PartialEq, Eq)]
pub(crate) enum Disp {
    /// No box, no descendant boxes (`display:none`, `hidden`).
    None,
    /// No box of its own; children hoist to the parent (`display:contents`).
    Contents,
    /// Block-level block container.
    Block,
    /// Inline-level (includes the not-yet-atomic inline-block).
    Inline,
    /// A ruby container, possibly with a block-level wrapper (CSS Ruby 1).
    Ruby { block: bool },
    /// MathML Core #the-display-math-value.
    Math { block: bool },
    /// Block-level with a `::marker` (CSS Lists).
    ListItem,
    /// Flex container (`flex`/`inline-flex`).
    Flex,
    /// Grid container (`grid`/`inline-grid`).
    Grid,
    /// Table wrapper (`table`/`inline-table`, or a block that holds
    /// misparented table rows — CSS 2.1 §17.2.1 "generate missing parents").
    Table,
}

pub(crate) fn display_of(dom: &Dom, id: NodeId) -> Disp {
    if dom.is_hidden(id) {
        return Disp::None;
    }
    let Some(d) = dom.effective_display(id) else {
        return Disp::None; // not an element
    };
    match d.as_str() {
        "none" => Disp::None,
        "contents" => Disp::Contents,
        "block math" => Disp::Math { block: true },
        "inline math" => Disp::Math { block: false },
        "ruby" => Disp::Ruby { block: false },
        "block ruby" => Disp::Ruby { block: true },
        "list-item" => Disp::ListItem,
        "flex" | "inline-flex" => Disp::Flex,
        "grid" | "inline-grid" => Disp::Grid,
        // inline-table degrades to a block-level table (no atomic-inline
        // boxes yet — the same honest degradation the old engine made).
        "table" | "inline-table" => Disp::Table,
        // A block that holds "proper table children" (rows/row-groups) with
        // no table of its own establishes an anonymous table around them
        // (§17.2.1) — the markdown-CSS `display:block` `<table>` (GitHub).
        "block" | "flow-root" | "inline-block" if dom.establishes_anonymous_table(id) => {
            Disp::Table
        }
        "block" | "flow-root" => Disp::Block,
        // A `table-caption` is a block box (rendered above/below the grid);
        // other table internals reaching here are misparented and block-stack.
        "table-caption" => Disp::Block,
        d if d.starts_with("table-") => Disp::Block,
        // Everything inline-level, including the not-yet-atomic inline-block.
        _ => Disp::Inline,
    }
}

/// CSS Values 4 #font-relative-lengths: `em` on a pseudo-element's own box
/// is its own font size, which it resolves against the originating
/// element's (as `with_pseudo` does for its text).
pub(crate) fn pseudo_units(dom: &Dom, id: NodeId, which: PseudoEl) -> Units {
    let mut u = Units::of(dom, id);
    if dom.pseudo_declares(id, which, "font-size") || which == PseudoEl::SliderFill {
        let fs = dom
            .pseudo_layout_value(id, which, "font-size")
            .as_deref()
            .and_then(|value| crate::dom::font_size_px_at(value, u.fs, u.root, dom.viewport_px()))
            .unwrap_or(u.fs);
        u.ch *= fs / u.fs.max(f32::EPSILON);
        u.fs = fs;
    }
    u
}

/// The box-model snapshot of one element, in parse-once [`Len`]s (percentages
/// resolve against the containing block at layout). Border widths are already
/// used values in px (0 when the side's style is `none`/`hidden`); whether
/// borders paint is a frontend concern; their canonical geometry is always
/// honored and retained at fractional CSS-pixel precision.
#[derive(Clone, Debug, PartialEq)]
pub(crate) struct BoxStyle {
    pub overflow: [super::overflow::Overflow; 2],
    /// CSS Overflow 3 #text-overflow: `ellipsis` (`clip` is the initial
    /// value). Applies to block containers; not inherited.
    pub text_overflow_ellipsis: bool,
    /// CSS Overflow 4 #webkit-line-clamp, active only for a vertical legacy box.
    pub line_clamp: Option<usize>,
    /// CSS Writing Modes 4: vertical inline progression, with columns ordered
    /// right-to-left (`Some(true)`) or left-to-right (`Some(false)`).
    pub vertical: Option<bool>,
    /// None is upright; mixed rotates sideways scripts; true rotates all text.
    pub sideways_text: Option<bool>,
    /// Generated boxes have no DOM node of their own, but CSS Pseudo 4 §4.1
    /// gives them a complete computed style. Retain the originating element
    /// and pseudo identity so graphical paint reads that style rather than
    /// treating the fragment as an unstyled anonymous box.
    pub pseudo: Option<(NodeId, PseudoEl)>,
    /// An anonymous block box holding the block-level boxes split out of an
    /// inline box (CSS 2 §9.2.1.1): the inline element whose inline context
    /// (link, text style) its contents still inherit, since inheritance
    /// follows the element tree.
    pub inline_context: Option<NodeId>,
    /// Whether this inline box has its start and end edges (margin, border
    /// and padding): false for the inner sides of the parts an inline box is
    /// broken into around block-level boxes (CSS 2 §9.2.1.1).
    pub inline_edges: [bool; 2],
    /// CSS Conditional 5 / CSS Containment 2 #containment-size: inline-size
    /// (1) or two-axis (2) size containment, from `container-type` or
    /// `contain`.
    pub size_container: u8,
    /// CSS Sizing 4 #intrinsic-size-override, in physical content-box axes.
    pub contain_intrinsic: [Option<f32>; 2],
    contain_intrinsic_auto: [bool; 2],
    /// CSS Containment 2 #containment-layout: an independent formatting
    /// context, stacking context and containing block, without a baseline.
    pub contain_layout: bool,
    /// CSS Containment 2 #containment-paint: contents clipped to the
    /// overflow clip edge; an independent formatting context, stacking
    /// context and containing block.
    pub contain_paint: bool,
    /// CSS Containment 2 #skips-its-contents. The principal surface stays visible.
    pub skips_contents: bool,
    pub margin: [Len; 4],
    pub padding: [Len; 4],
    pub border: [f32; 4],
    pub outline: Outline,
    pub width: Len,
    pub min_width: Len,
    pub max_width: Len,
    pub height: Len,
    pub min_height: Len,
    pub max_height: Len,
    /// CSS Sizing 4 §4.1 preferred width/height ratio. `None` is `auto` on a
    /// non-replaced box; replaced elements combine this with natural data in
    /// `replaced` rather than consuming this snapshot directly.
    pub aspect_ratio: Option<f32>,
    /// `box-sizing: border-box` — declared width/height include border+padding.
    pub border_box: bool,
    pub position: Pos,
    /// The `top`/`right`/`bottom`/`left` inset properties (TRBL). Horizontal
    /// percentages resolve against the CB width, vertical against its height.
    pub inset: [Len; 4],
    /// `z-index`: the integer stack level; `auto` → `None` (§9.9.1).
    pub z_index: Option<i32>,
    /// Visual transform values; never folded into normal-flow coordinates.
    pub transform: Option<std::sync::Arc<super::transform::Transform>>,
    /// Child navigables start a new CSSOM viewport coordinate space.
    pub child_viewport: bool,
    /// Any non-none `transform`/`translate`: a stacking-context AND
    /// containing-block former for out-of-flow descendants (transforms-1 §3)
    /// even when the translation component is zero.
    pub has_transform: bool,
    /// CSS Masking 1 §5: a clipping path forms a stacking context, but
    /// unlike a transform it does not establish a containing block.
    pub has_clip_path: bool,
    /// CSS Masking 1 #the-mask-image: a mask layer image forms a stacking
    /// context the way `opacity` below 1 does, without a containing block.
    pub has_mask: bool,
    /// CSS Compositing 1 #mix-blend-mode / #isolation: a non-normal blend
    /// mode or `isolation: isolate` forms a stacking context.
    pub compositing_group: bool,
    pub filters: std::sync::Arc<[crate::render::CssFilter]>,
    pub filter_containing_block: bool,
    /// Filter Effects 2 #BackdropFilterProperty: a value other than `none`
    /// forms a stacking context and, except on the document root element, a
    /// containing block for absolute and fixed descendants.
    pub backdrop_filter: bool,
    /// Used `opacity`, clamped to the CSS `<alpha-value>` range. Retaining the
    /// number (rather than the old terminal-only boolean) lets graphical paint
    /// composite the entire stacking context as one group.
    pub opacity: f32,
    /// Declares a painted background (color ≠ transparent, or an image).
    /// Backends decide how to represent unsupported background-image syntax.
    pub bg: bool,
    /// `float` side (§9.5): the box leaves normal flow and shifts to this edge.
    /// `None` = `float:none`. An out-of-flow box computes `float:none` (§9.7),
    /// so this is `None` whenever `position` is absolute/fixed.
    pub float: Option<super::float::Side>,
    /// `clear` (§9.5.2): which sides may not be adjacent to an earlier float.
    pub clear: super::float::Clear,
    /// CSS Writing Modes 4 #direction: the box's inline base direction is
    /// right-to-left. An inline box's start edge is then its right edge
    /// (#bidi-box-model), and its embedding or isolate is right-to-left.
    pub rtl: bool,
    /// CSS Writing Modes 4 #unicode-bidi.
    pub unicode_bidi: UnicodeBidi,
}

/// CSS Writing Modes 4 #unicode-bidi: how an inline box takes part in the
/// Unicode Bidirectional Algorithm, by the controls it injects
/// (#bidi-control-codes-injection-table), and for a block container how its
/// bidi paragraphs' base levels are chosen (#bidi-para-direction).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(crate) enum UnicodeBidi {
    #[default]
    Normal,
    Embed,
    Isolate,
    BidiOverride,
    IsolateOverride,
    Plaintext,
}

impl UnicodeBidi {
    pub(crate) fn parse(value: Option<&str>) -> Self {
        match value.map(str::trim).map(str::to_ascii_lowercase).as_deref() {
            Some("embed") => Self::Embed,
            Some("isolate") => Self::Isolate,
            Some("bidi-override") => Self::BidiOverride,
            Some("isolate-override") => Self::IsolateOverride,
            Some("plaintext") => Self::Plaintext,
            _ => Self::Normal,
        }
    }

    /// The controls HL3 inserts at the start and end of an inline box with
    /// this value and the given `direction` (CSS Writing Modes 4
    /// #bidi-control-codes-injection-table).
    pub(crate) fn controls(self, rtl: bool) -> Option<(&'static str, &'static str)> {
        const LRE: &str = "\u{202A}";
        const RLE: &str = "\u{202B}";
        const PDF: &str = "\u{202C}";
        const LRO: &str = "\u{202D}";
        const RLO: &str = "\u{202E}";
        const LRI: &str = "\u{2066}";
        const RLI: &str = "\u{2067}";
        const PDI: &str = "\u{2069}";
        match (self, rtl) {
            (Self::Normal, _) => None,
            (Self::Embed, false) => Some((LRE, PDF)),
            (Self::Embed, true) => Some((RLE, PDF)),
            (Self::Isolate, false) => Some((LRI, PDI)),
            (Self::Isolate, true) => Some((RLI, PDI)),
            (Self::BidiOverride, false) => Some((LRO, PDF)),
            (Self::BidiOverride, true) => Some((RLO, PDF)),
            (Self::IsolateOverride, false) => Some(("\u{2068}\u{202D}", "\u{202C}\u{2069}")),
            (Self::IsolateOverride, true) => Some(("\u{2068}\u{202E}", "\u{202C}\u{2069}")),
            (Self::Plaintext, _) => Some(("\u{2068}", PDI)),
        }
    }

    /// The override a block container with this value applies to its root
    /// inline box (the table's footnote): LRO/RLO and PDF.
    pub(crate) fn root_override(self, rtl: bool) -> Option<&'static str> {
        matches!(self, Self::BidiOverride | Self::IsolateOverride).then_some(if rtl {
            "\u{202E}"
        } else {
            "\u{202D}"
        })
    }
}

/// HTML Rendering #the-progress-element-2 / #the-meter-element-2.
/// Inline and blockified boxes use the same em-based widget dimensions.
pub(super) fn natural_gauge_size(tag: &str, vertical: bool, em: f32) -> [f32; 2] {
    let length = em * if tag == "meter" { 5. } else { 10. };
    if vertical { [em, length] } else { [length, em] }
}

impl BoxStyle {
    pub(super) fn contained_intrinsic_width(&self) -> Option<f32> {
        contained_axis(
            self.size_container,
            self.vertical.is_some(),
            self.contain_intrinsic,
            0,
        )
    }

    pub(super) fn contained_intrinsic_height(&self) -> Option<f32> {
        contained_axis(
            self.size_container,
            self.vertical.is_some(),
            self.contain_intrinsic,
            1,
        )
    }

    /// CSS 2.2 §9.4.3 relative positioning. Transforms are separate visual
    /// coordinates and cannot be baked into the boxes used by offset*.
    pub(super) fn paint_offset(
        &self,
        cb_w: f32,
        cb_h: Option<f32>,
        _w: f32,
        _h: f32,
    ) -> (f32, f32) {
        let (mut dx, mut dy) = (0.0, 0.0);
        if self.position == Pos::Relative {
            dx = self.inset[LEFT]
                .resolve(Some(cb_w))
                .or_else(|| self.inset[RIGHT].resolve(Some(cb_w)).map(|v| -v))
                .unwrap_or(0.0);
            dy = self.inset[TOP]
                .resolve(cb_h)
                .or_else(|| self.inset[BOTTOM].resolve(cb_h).map(|v| -v))
                .unwrap_or(0.0);
        }
        (dx, dy)
    }

    /// The style of an anonymous box (CSS 2.1 §9.2.1.1: anonymous boxes take
    /// the initial value for every non-inherited property).
    pub fn anonymous() -> BoxStyle {
        BoxStyle {
            overflow: [super::overflow::Overflow::Visible; 2],
            text_overflow_ellipsis: false,
            line_clamp: None,
            vertical: None,
            sideways_text: Some(false),
            pseudo: None,
            inline_context: None,
            inline_edges: [true; 2],
            size_container: 0,
            contain_intrinsic: [None; 2],
            contain_intrinsic_auto: [false; 2],
            contain_layout: false,
            contain_paint: false,
            skips_contents: false,
            margin: [Len::px(0.0), Len::px(0.0), Len::px(0.0), Len::px(0.0)],
            padding: [Len::px(0.0), Len::px(0.0), Len::px(0.0), Len::px(0.0)],
            border: [0.0; 4],
            outline: Outline::NONE,
            width: Len::Auto,
            min_width: Len::Auto,
            max_width: Len::None,
            height: Len::Auto,
            min_height: Len::Auto,
            max_height: Len::None,
            aspect_ratio: None,
            border_box: false,
            position: Pos::Static,
            inset: [Len::Auto, Len::Auto, Len::Auto, Len::Auto],
            z_index: None,
            transform: None,
            child_viewport: false,
            has_transform: false,
            has_clip_path: false,
            has_mask: false,
            compositing_group: false,
            filters: Default::default(),
            filter_containing_block: false,
            backdrop_filter: false,
            opacity: 1.0,
            bg: false,
            float: None,
            clear: super::float::Clear::default(),
            rtl: false,
            unicode_bidi: UnicodeBidi::Normal,
        }
    }

    /// Snapshot `id`'s box style: author cascade first, else the UA default.
    pub fn of<D: StyleSource + ?Sized>(dom: &D, id: NodeId, vp: Vp) -> BoxStyle {
        let u = Units::of(dom, id);
        let tag = dom.tag_name(id).unwrap_or("");
        let (ua_margin, ua_padding) = ua_box(dom, id, tag, u.fs);
        let context = Self::context(dom, id, vp, u, ua_margin, ua_padding);
        let containment = context.containment;
        let mut style = dom.retained_box_style(id, context, || {
            Self::of_uncached(dom, id, vp, u, tag, (ua_margin, ua_padding), containment)
        });
        // Remembered sizes live on the page actor, outside style records that
        // can be shared or computed in parallel.
        if let Some(remembered) = dom.remembered_contain_intrinsic_sizes(
            id,
            style.contain_intrinsic_auto,
            style.vertical.is_some(),
        ) {
            for (size, remembered) in style.contain_intrinsic.iter_mut().zip(remembered) {
                *size = remembered.or(*size);
            }
        }
        style
    }

    /// What a retained box record of `id` is valid for: its own metrics,
    /// the viewport, its UA box defaults and its display.
    pub(crate) fn record_context<D: StyleSource + ?Sized>(
        dom: &D,
        id: NodeId,
        vp: Vp,
    ) -> crate::dom::BoxContext {
        let u = Units::of(dom, id);
        let tag = dom.tag_name(id).unwrap_or("");
        let (ua_margin, ua_padding) = ua_box(dom, id, tag, u.fs);
        Self::context(dom, id, vp, u, ua_margin, ua_padding)
    }

    fn context<D: StyleSource + ?Sized>(
        dom: &D,
        id: NodeId,
        vp: Vp,
        u: Units,
        ua_margin: [f32; 4],
        ua_padding: [f32; 4],
    ) -> crate::dom::BoxContext {
        crate::dom::BoxContext {
            dimensions: [
                u.fs,
                u.root,
                u.ch,
                vp.w,
                vp.h,
                ua_margin[0],
                ua_margin[1],
                ua_margin[2],
                ua_margin[3],
                ua_padding[0],
                ua_padding[1],
                ua_padding[2],
                ua_padding[3],
            ]
            .map(f32::to_bits),
            document_element: dom.is_document_element(id),
            containment: Containment::for_element(dom, id),
            display: dom.computed_display(id),
        }
    }

    fn of_uncached<D: StyleSource + ?Sized>(
        dom: &D,
        id: NodeId,
        vp: Vp,
        u: Units,
        tag: &str,
        (ua_margin, ua_padding): ([f32; 4], [f32; 4]),
        containment: Containment,
    ) -> BoxStyle {
        let transform = super::transform::Transform::parse(
            |property| dom.computed_value_resolved(id, property),
            u,
            vp,
        );
        let mut has_transform = transform.is_some();
        // CSS Animations 1 #animations implies will-change for unfinished
        // and forwards-filled effects, including the delay. Transform also
        // establishes a containing block; opacity forms only a stacking
        // context, even when its current computed value is one.
        let animations = dom.css_animation_definitions(id);
        has_transform |= animations
            .iter()
            .filter(|animation| animation.will_change)
            .any(|animation| {
                animation
                    .keyframes
                    .iter()
                    .any(|frame| frame.transform.is_some())
            });
        // CSS Custom Properties §3: substitute var() references at computed-
        // value time, before the typed layout snapshot parses lengths. Feeding
        // raw `var(--x)` into Len made a valid declaration silently fall back
        // to `auto` (and could leak an intrinsic probe width into layout).
        let cv = |prop: &str| dom.computed_value_resolved(id, prop);
        // SVG 2 Geometry §7.8: the used `auto` value of width/height on an
        // `svg` element is 100%. Preserve that percentage in the typed style
        // so flex/grid and ordinary containing-block resolution size the SVG
        // viewport before its viewBox maps vector coordinates into it.
        let gauge_size = matches!(tag, "progress" | "meter").then(|| {
            let vertical = cv("writing-mode")
                .is_some_and(|mode| mode.starts_with("vertical-") || mode.starts_with("sideways-"));
            natural_gauge_size(tag, vertical, u.fs)
        });
        let size = |prop: &str| {
            let value = Len::parse_or(cv(prop).as_deref(), u, vp, Len::Auto);
            if let Some([width, height]) = gauge_size
                && value.is_auto()
            {
                Len::px(if prop == "width" { width } else { height })
            } else if tag == "svg" && matches!(&value, Len::Auto) {
                Len::parse_or(Some("100%"), u, vp, Len::Auto)
            } else {
                value
            }
        };
        let side = |prop: &str, i: usize, ua: [f32; 4]| -> Len {
            Len::parse_or(cv(prop).as_deref(), u, vp, Len::px(ua[i]))
        };
        let intrinsic = contain_intrinsic_axes(&cv);
        BoxStyle {
            line_clamp: dom.legacy_line_clamp(id),
            overflow: containment.used_overflow(super::overflow::Overflow::axes_from_longhands(
                cv("overflow-x"),
                cv("overflow-y"),
            )),
            text_overflow_ellipsis: text_overflow_ellipsis(cv("text-overflow").as_deref()),
            vertical: vertical_mode(cv("writing-mode").as_deref()),
            sideways_text: sideways_text(
                cv("writing-mode").as_deref(),
                cv("text-orientation").as_deref(),
            ),
            pseudo: None,
            inline_context: None,
            inline_edges: [true; 2],
            size_container: dom.size_container_kind(id).max(containment.size),
            contain_intrinsic: intrinsic.map(|(_, size)| size),
            contain_intrinsic_auto: intrinsic.map(|(auto, _)| auto),
            contain_layout: containment.layout,
            contain_paint: containment.paint,
            skips_contents: containment.skipped,
            margin: [
                side("margin-top", TOP, ua_margin),
                side("margin-right", RIGHT, ua_margin),
                side("margin-bottom", BOTTOM, ua_margin),
                side("margin-left", LEFT, ua_margin),
            ],
            padding: [
                side("padding-top", TOP, ua_padding),
                side("padding-right", RIGHT, ua_padding),
                side("padding-bottom", BOTTOM, ua_padding),
                side("padding-left", LEFT, ua_padding),
            ],
            border: [
                border_side(dom, id, "top", u),
                border_side(dom, id, "right", u),
                border_side(dom, id, "bottom", u),
                border_side(dom, id, "left", u),
            ],
            outline: outline_of(dom, id, u),
            width: size("width"),
            min_width: Len::parse_or(cv("min-width").as_deref(), u, vp, Len::Auto),
            max_width: Len::parse_or(cv("max-width").as_deref(), u, vp, Len::None),
            height: size("height"),
            min_height: Len::parse_or(cv("min-height").as_deref(), u, vp, Len::Auto),
            max_height: Len::parse_or(cv("max-height").as_deref(), u, vp, Len::None),
            aspect_ratio: cv("aspect-ratio")
                .as_deref()
                .and_then(super::replaced::parse_ratio),
            border_box: matches!(cv("box-sizing").as_deref(), Some("border-box")),
            position: Pos::of(dom, id),
            inset: [
                Len::parse_or(cv("top").as_deref(), u, vp, Len::Auto),
                Len::parse_or(cv("right").as_deref(), u, vp, Len::Auto),
                Len::parse_or(cv("bottom").as_deref(), u, vp, Len::Auto),
                Len::parse_or(cv("left").as_deref(), u, vp, Len::Auto),
            ],
            z_index: cv("z-index").and_then(|v| crate::dom::css_integer(&v)),
            transform,
            child_viewport: matches!(tag, "iframe" | "frame"),
            has_transform,
            has_clip_path: cv("clip-path").is_some_and(|value| super::clip_path::supports(&value)),
            has_mask: cv("mask-image").is_some_and(|value| has_mask_image(&value)),
            compositing_group: compositing_group(cv("mix-blend-mode"), cv("isolation"))
                || animations.iter().any(|animation| {
                    animation.will_change
                        && animation
                            .keyframes
                            .iter()
                            .any(|frame| frame.opacity.is_some())
                }),
            filters: filters_of(&cv, u, vp),
            filter_containing_block: !dom.is_document_element(id),
            backdrop_filter: has_backdrop_filter(cv("backdrop-filter")),
            opacity: dom.effective_opacity(id),
            bg: declares_background(dom, id),
            // §9.7: an out-of-flow box computes `float:none` (positioning wins).
            float: if Pos::of(dom, id).out_of_flow() {
                None
            } else {
                super::float::float_side(dom, id)
            },
            clear: super::float::clear_of(dom, id),
            rtl: cv("direction").is_some_and(|value| value.trim().eq_ignore_ascii_case("rtl")),
            unicode_bidi: UnicodeBidi::parse(cv("unicode-bidi").as_deref()),
        }
    }

    /// Snapshot a generated `::before`/`::after` box. CSS Pseudo 4 §4 makes
    /// these fully styleable boxes which inherit from their originating
    /// element. `Dom::pseudo_layout_value` supplies that computed-value model
    /// from either the live cascade or the declarations baked into a serialized
    /// live snapshot.
    pub fn of_pseudo(dom: &Dom, id: NodeId, which: PseudoEl, vp: Vp) -> BoxStyle {
        let cv = |prop: &str| dom.pseudo_layout_value(id, which, prop);
        let u = pseudo_units(dom, id, which);
        let len = |prop: &str, default: Len| Len::parse_or(cv(prop).as_deref(), u, vp, default);
        let border = |side: &str| match cv(&format!("border-{side}-style"))
            .as_deref()
            .map(str::trim)
        {
            None | Some("none" | "hidden") => 0.0,
            _ => line_width(dom, cv(&format!("border-{side}-width")).as_deref(), u),
        };
        let position = match cv("position").as_deref().map(str::trim) {
            Some("relative") => Pos::Relative,
            Some("absolute") => Pos::Absolute,
            Some("fixed") => Pos::Fixed,
            Some("sticky" | "-webkit-sticky") => Pos::Sticky,
            _ => Pos::Static,
        };
        let float = if position.out_of_flow() {
            None
        } else {
            match cv("float")
                .as_deref()
                .map(str::trim)
                .map(str::to_ascii_lowercase)
                .as_deref()
            {
                Some("left" | "inline-start") => Some(super::float::Side::Left),
                Some("right" | "inline-end") => Some(super::float::Side::Right),
                _ => None,
            }
        };
        let clear = match cv("clear")
            .as_deref()
            .map(str::trim)
            .map(str::to_ascii_lowercase)
            .as_deref()
        {
            Some("left" | "inline-start") => super::float::Clear {
                left: true,
                right: false,
            },
            Some("right" | "inline-end") => super::float::Clear {
                left: false,
                right: true,
            },
            Some("both") => super::float::Clear {
                left: true,
                right: true,
            },
            _ => super::float::Clear::default(),
        };
        let bg = |prop: &str| {
            cv(prop).is_some_and(|value| {
                let value = value.trim().to_ascii_lowercase();
                !value.is_empty()
                    && !matches!(
                        value.as_str(),
                        "none"
                            | "transparent"
                            | "initial"
                            | "inherit"
                            | "unset"
                            | "revert"
                            | "revert-layer"
                            | "rgba(0, 0, 0, 0)"
                    )
            })
        };
        let display = cv("display");
        let mut containment = Containment::of(cv("contain").as_deref(), display.as_deref(), false);
        let visibility = cv("content-visibility");
        if matches!(visibility.as_deref(), Some("hidden" | "auto"))
            && Containment::of(Some("size"), display.as_deref(), false).size == 2
        {
            containment.apply_content_visibility(
                visibility.as_deref() == Some("hidden") || dom.auto_content_state(id) == Some(true),
            );
        }
        BoxStyle {
            line_clamp: None,
            overflow: containment.used_overflow(super::overflow::Overflow::axes(cv)),
            text_overflow_ellipsis: text_overflow_ellipsis(cv("text-overflow").as_deref()),
            vertical: vertical_mode(cv("writing-mode").as_deref()),
            sideways_text: sideways_text(
                cv("writing-mode").as_deref(),
                cv("text-orientation").as_deref(),
            ),
            pseudo: Some((id, which)),
            inline_context: None,
            inline_edges: [true; 2],
            size_container: containment.size,
            contain_intrinsic: contain_intrinsic_axes(&cv).map(|(_, size)| size),
            contain_intrinsic_auto: [false; 2],
            contain_layout: containment.layout,
            contain_paint: containment.paint,
            skips_contents: containment.skipped,
            margin: [
                len("margin-top", Len::px(0.0)),
                len("margin-right", Len::px(0.0)),
                len("margin-bottom", Len::px(0.0)),
                len("margin-left", Len::px(0.0)),
            ],
            padding: [
                len("padding-top", Len::px(0.0)),
                len("padding-right", Len::px(0.0)),
                len("padding-bottom", Len::px(0.0)),
                len("padding-left", Len::px(0.0)),
            ],
            border: [
                border("top"),
                border("right"),
                border("bottom"),
                border("left"),
            ],
            outline: Outline::NONE,
            width: len("width", Len::Auto),
            min_width: len("min-width", Len::Auto),
            max_width: len("max-width", Len::None),
            height: len("height", Len::Auto),
            min_height: len("min-height", Len::Auto),
            max_height: len("max-height", Len::None),
            aspect_ratio: cv("aspect-ratio")
                .as_deref()
                .and_then(super::replaced::parse_ratio),
            border_box: matches!(cv("box-sizing").as_deref(), Some("border-box")),
            position,
            inset: [
                len("top", Len::Auto),
                len("right", Len::Auto),
                len("bottom", Len::Auto),
                len("left", Len::Auto),
            ],
            z_index: cv("z-index").and_then(|value| crate::dom::css_integer(&value)),
            transform: super::transform::Transform::parse(cv, u, vp),
            child_viewport: false,
            has_transform: ["transform", "translate", "rotate", "scale"]
                .iter()
                .any(|prop| cv(prop).is_some_and(|value| !matches!(value.trim(), "" | "none"))),
            has_clip_path: cv("clip-path").is_some_and(|value| super::clip_path::supports(&value)),
            has_mask: cv("mask-image").is_some_and(|value| has_mask_image(&value)),
            compositing_group: compositing_group(cv("mix-blend-mode"), cv("isolation")),
            filters: filters_of(&cv, u, vp),
            filter_containing_block: true,
            backdrop_filter: has_backdrop_filter(cv("backdrop-filter")),
            opacity: cv("opacity")
                .as_deref()
                .and_then(|value| {
                    let value = value.trim();
                    if let Some(percent) = value.strip_suffix('%') {
                        percent.trim().parse::<f32>().ok().map(|n| n / 100.0)
                    } else {
                        value.parse::<f32>().ok()
                    }
                })
                .unwrap_or(1.0)
                .clamp(0.0, 1.0),
            bg: bg("background-color") || bg("background-image"),
            float,
            clear,
            rtl: cv("direction").is_some_and(|value| value.trim().eq_ignore_ascii_case("rtl")),
            unicode_bidi: UnicodeBidi::parse(cv("unicode-bidi").as_deref()),
        }
    }

    /// Whether this box forms a stacking context (§9.9.1: positioned with
    /// non-auto z-index; css-position-3 §2.2: fixed/sticky always;
    /// css-transforms-1 §3: any transform; css-color: opacity < 1;
    /// css-flexbox §4.3 / css-grid §5.4: a flex/grid ITEM with non-auto
    /// z-index, position notwithstanding — `item` says this box is one).
    pub fn stacking_context(&self, item: bool) -> bool {
        (self.position.positioned() && self.z_index.is_some())
            || matches!(self.position, Pos::Fixed | Pos::Sticky)
            // CSS Containment 2 #containment-layout / #containment-paint.
            || self.contain_layout
            || self.contain_paint
            || self.has_transform
            || self.has_clip_path
            || self.has_mask
            || self.compositing_group
            || !self.filters.is_empty()
            || self.backdrop_filter
            || self.opacity < 1.0
            || (item && self.z_index.is_some())
    }
}

/// A contained physical axis sizes as if empty unless CSS Sizing 4 supplies
/// an explicit intrinsic inner size. Inline-size containment follows writing-mode.
pub(super) fn contained_axis(
    containment: u8,
    vertical: bool,
    sizes: [Option<f32>; 2],
    axis: usize,
) -> Option<f32> {
    (containment == 2 || (containment == 1 && axis == usize::from(vertical)))
        .then(|| sizes[axis].unwrap_or(0.0))
}

pub(super) fn contain_intrinsic_axes(
    cv: &dyn Fn(&str) -> Option<String>,
) -> [(bool, Option<f32>); 2] {
    ["contain-intrinsic-width", "contain-intrinsic-height"].map(|property| {
        let Some(value) = cv(property) else {
            return (false, None);
        };
        let fallback = value.strip_prefix("auto ");
        let size = fallback
            .unwrap_or(&value)
            .strip_suffix("px")
            .and_then(|value| value.parse::<f32>().ok());
        (fallback.is_some(), size)
    })
}

/// CSS Containment 2 #contain-property: `none | strict | content |
/// [ [size | inline-size] || layout || style || paint ]`, with the types a
/// box's display admits (#containment-size, #containment-layout,
/// #containment-paint: none for a box without a principal box, internal
/// table and ruby boxes (but a table cell's layout and paint) and
/// non-atomic inline boxes; size containment also not for tables).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(crate) struct Containment {
    pub size: u8,
    pub layout: bool,
    pub paint: bool,
    pub style: bool,
    pub skipped: bool,
}

impl Containment {
    pub(crate) fn replaced<D: StyleSource + ?Sized>(dom: &D, id: NodeId) -> bool {
        if dom.namespace_uri(id) == Some("http://www.w3.org/2000/svg") {
            return dom.tag_name(id) == Some("svg");
        }
        matches!(
            dom.tag_name(id),
            Some(
                "img"
                    | "video"
                    | "canvas"
                    | "iframe"
                    | "frame"
                    | "embed"
                    | "object"
                    | "input"
                    | "select"
                    | "textarea"
                    | "button"
            )
        )
    }

    fn principal_display<D: StyleSource + ?Sized>(dom: &D, id: NodeId) -> Option<String> {
        let display = dom.effective_display(id)?;
        let block = crate::dom::blockified_display(&display);
        if block != display && (dom.is_document_element(id) || dom.display_is_blockified(id)) {
            Some(block)
        } else {
            Some(display)
        }
    }

    fn eligible_content_box<D: StyleSource + ?Sized>(
        dom: &D,
        id: NodeId,
        display: Option<&str>,
        replaced: bool,
    ) -> bool {
        // SVG graphics do not generate CSS principal boxes. An SVG root in
        // a CSS formatting context (including foreignObject) is replaced.
        let svg = Some("http://www.w3.org/2000/svg");
        if dom.namespace_uri(id) == svg
            && (!replaced
                || dom.parent(id).is_some_and(|parent| {
                    dom.namespace_uri(parent) == svg
                        && dom.tag_name(parent) != Some("foreignObject")
                }))
        {
            return false;
        }
        Self::of(Some("size"), display, replaced).size == 2
    }

    pub(crate) fn content_visibility_applies<D: StyleSource + ?Sized>(dom: &D, id: NodeId) -> bool {
        Self::eligible_content_box(
            dom,
            id,
            Self::principal_display(dom, id).as_deref(),
            Self::replaced(dom, id),
        )
    }

    pub(crate) fn for_element<D: StyleSource + ?Sized>(dom: &D, id: NodeId) -> Self {
        let declared = dom.computed_value_resolved(id, "contain");
        let visibility = dom.computed_value_resolved(id, "content-visibility");
        let controls_contents = matches!(visibility.as_deref(), Some("hidden" | "auto"));
        if !controls_contents && matches!(declared.as_deref(), None | Some("none")) {
            return Self::default();
        }
        let display = Self::principal_display(dom, id);
        let replaced = Self::replaced(dom, id);
        let mut containment = Self::of(declared.as_deref(), display.as_deref(), replaced);
        if controls_contents && Self::eligible_content_box(dom, id, display.as_deref(), replaced) {
            containment.apply_content_visibility(
                visibility.as_deref() == Some("hidden")
                    || dom.auto_content_state(id).unwrap_or(true),
            );
        }
        containment
    }

    fn apply_content_visibility(&mut self, skipped: bool) {
        self.style = true;
        self.layout = true;
        self.paint = true;
        self.skipped = skipped;
        if skipped {
            self.size = 2;
        }
    }

    /// `replaced`: the element is a replaced element, whose inline box is
    /// atomic.
    pub(crate) fn of(value: Option<&str>, display: Option<&str>, replaced: bool) -> Self {
        let Some(value) = value else {
            return Self::default();
        };
        let mut contain = Self::default();
        for token in value.split_ascii_whitespace() {
            match token.to_ascii_lowercase().as_str() {
                "strict" => {
                    contain.style = true;
                    contain.size = 2;
                    contain.layout = true;
                    contain.paint = true;
                }
                "content" => {
                    contain.style = true;
                    contain.layout = true;
                    contain.paint = true;
                }
                "size" => contain.size = 2,
                "inline-size" => contain.size = contain.size.max(1),
                "style" => contain.style = true,
                "layout" => contain.layout = true,
                "paint" => contain.paint = true,
                _ => {}
            }
        }
        let display = display.unwrap_or("inline").trim().to_ascii_lowercase();
        let no_box = matches!(display.as_str(), "none" | "contents");
        let internal = display.starts_with("table-") && display != "table-caption"
            || display.starts_with("ruby-")
            || (matches!(display.as_str(), "inline" | "ruby") && !replaced);
        if no_box {
            contain.style = false;
        }
        if no_box || (internal && display != "table-cell") {
            contain.layout = false;
            contain.paint = false;
        }
        if no_box || internal || matches!(display.as_str(), "table" | "inline-table") {
            contain.size = 0;
        }
        contain
    }

    /// Paint containment clips like `overflow: clip` on an axis whose
    /// overflow is `visible` (#containment-paint).
    pub(crate) fn used_overflow(
        self,
        axes: [super::overflow::Overflow; 2],
    ) -> [super::overflow::Overflow; 2] {
        if !self.paint {
            return axes;
        }
        axes.map(|axis| match axis {
            super::overflow::Overflow::Visible => super::overflow::Overflow::Clip,
            other => other,
        })
    }
}

/// CSS Filter Effects 1 #FilterProperty, its lengths in px and its
/// drop-shadow default color the element's color.
/// CSS Overflow 3 #text-overflow: `clip | ellipsis`, an ASCII
/// case-insensitive keyword.
fn text_overflow_ellipsis(value: Option<&str>) -> bool {
    value.is_some_and(|value| value.trim().eq_ignore_ascii_case("ellipsis"))
}

fn filters_of(
    cv: &dyn Fn(&str) -> Option<String>,
    u: Units,
    vp: Vp,
) -> std::sync::Arc<[crate::render::CssFilter]> {
    let Some(value) = cv("filter") else {
        return Default::default();
    };
    let current = cv("color")
        .as_deref()
        .and_then(crate::render::PaintColor::parse_css)
        .unwrap_or(crate::render::CANVAS_TEXT);
    let length = |text: &str| Len::parse(text, u, vp)?.resolve(None);
    super::filter::filters(&value, &length, current)
        .unwrap_or_default()
        .into()
}

/// Filter Effects 2 #BackdropFilterProperty: a valid value other than
/// `none` (an invalid declaration never reaches the computed value).
fn has_backdrop_filter(value: Option<String>) -> bool {
    value.is_some_and(|value| {
        let value = value.trim();
        !value.is_empty() && !value.eq_ignore_ascii_case("none") && super::filter::valid(value)
    })
}

/// Whether a computed `mask-image` list has a layer other than `none`
/// (CSS Masking 1 #the-mask-image).
pub(super) fn has_mask_image(value: &str) -> bool {
    crate::dom::split_top_level(value, ',').iter().any(|layer| {
        let layer = layer.trim();
        !layer.is_empty() && !layer.eq_ignore_ascii_case("none")
    })
}

fn compositing_group(blend: Option<String>, isolation: Option<String>) -> bool {
    blend.is_some_and(|blend| !blend.trim().eq_ignore_ascii_case("normal"))
        || isolation.is_some_and(|isolation| isolation.trim().eq_ignore_ascii_case("isolate"))
}

/// Whether the element declares a rendered background: a background-color
/// that isn't fully transparent, or any background-image. (The `background`
/// shorthand was expanded into these longhands by the cascade.)
fn declares_background<D: StyleSource + ?Sized>(dom: &D, id: NodeId) -> bool {
    if let Some(c) = dom.computed_value_resolved(id, "background-color") {
        let t = c.trim().to_ascii_lowercase();
        if !t.is_empty()
            && !matches!(
                t.as_str(),
                "transparent"
                    | "none"
                    | "initial"
                    | "inherit"
                    | "unset"
                    | "revert"
                    | "revert-layer"
            )
            && !zero_alpha_color(&t)
        {
            return true;
        }
    }
    if let Some(i) = dom.computed_value_resolved(id, "background-image") {
        let t = i.trim().to_ascii_lowercase();
        if !t.is_empty()
            && !matches!(
                t.as_str(),
                "none" | "initial" | "inherit" | "unset" | "revert" | "revert-layer"
            )
        {
            return true;
        }
    }
    false
}

/// The written ALPHA of a color function's argument list (`0,0,0,.5`,
/// `0 0 0 / 50%`), `None` when no alpha component is present (opaque).
fn color_args_alpha(args: &str) -> Option<f32> {
    let alpha = if let Some((_, a)) = args.rsplit_once('/') {
        a
    } else {
        let parts: Vec<&str> = args.split(',').collect();
        if parts.len() < 4 {
            return None; // no alpha component: opaque
        }
        parts[3]
    };
    let a = alpha.trim();
    let (v, pct) = match a.strip_suffix('%') {
        Some(p) => (p.trim(), true),
        None => (a, false),
    };
    let n = v.parse::<f32>().ok()?;
    Some(if pct { n / 100.0 } else { n })
}

/// A function color whose ALPHA component is written as zero
/// (`rgba(0,0,0,0)`, `rgb(0 0 0 / 0%)`, `hsla(…, 0)`) — fully transparent,
/// so not a fill. A color with no alpha component is opaque.
fn zero_alpha_color(t: &str) -> bool {
    if !(t.starts_with("rgb") || t.starts_with("hsl") || t.starts_with("hwb")) {
        return false;
    }
    let Some((_, args)) = t.split_once('(') else {
        return false;
    };
    let args = args.trim_end_matches(')');
    color_args_alpha(args).is_some_and(|v| v == 0.0)
}

/// One side's used border width in px: 0 when the side's `border-style` is
/// absent/`none`/`hidden` (CSS 2.1 §8.5.3), else the declared width
/// (`thin`/`medium`/`thick` = 1/3/5px per the usual UA mapping; `medium` is
/// the initial width).
fn border_side<D: StyleSource + ?Sized>(dom: &D, id: NodeId, side: &str, u: Units) -> f32 {
    match dom
        .computed_value_resolved(id, &format!("border-{side}-style"))
        .as_deref()
    {
        Some("none") | Some("hidden") | None => return 0.0,
        _ => {}
    }
    line_width(
        dom,
        dom.computed_value_resolved(id, &format!("border-{side}-width"))
            .as_deref(),
        u,
    )
}

/// One side's computed `border-*-style` keyword and used width (px, 0 for
/// `none`/`hidden`) — what CSS 2.2 §17.6.2.1 border conflict resolution
/// compares for every table box meeting at a collapsed edge.
pub(super) fn border_edge(dom: &Dom, id: NodeId, side: usize) -> (Option<String>, f32) {
    let name = ["top", "right", "bottom", "left"][side];
    let style = dom.computed_value_resolved(id, &format!("border-{name}-style"));
    (style, border_side(dom, id, name, Units::of(dom, id)))
}

/// A computed `<line-width>` in CSS px, snapped as a line width (CSS
/// Backgrounds 3 #border-width, CSS UI 4 #outline-width).
fn line_width<D: StyleSource + ?Sized>(dom: &D, value: Option<&str>, u: Units) -> f32 {
    let px = match value.map(str::trim) {
        None | Some("medium") => 3.0,
        Some("thin") => 1.0,
        Some("thick") => 5.0,
        Some(width) => css_length_px(width, u).unwrap_or(3.0).max(0.0),
    };
    super::snap_line_width(px, dom.device_pixel_ratio())
}

pub(crate) fn outline_of<D: StyleSource + ?Sized>(dom: &D, id: NodeId, u: Units) -> Outline {
    let style = match dom
        .computed_value_resolved(id, "outline-style")
        .as_deref()
        .map(str::trim)
        .map(str::to_ascii_lowercase)
        .as_deref()
    {
        Some("hidden") => OutlineStyle::Hidden,
        Some("solid") => OutlineStyle::Solid,
        Some("dashed") => OutlineStyle::Dashed,
        Some("dotted") => OutlineStyle::Dotted,
        Some("double") => OutlineStyle::Double,
        Some("groove") => OutlineStyle::Groove,
        Some("ridge") => OutlineStyle::Ridge,
        Some("inset") => OutlineStyle::Inset,
        Some("outset") => OutlineStyle::Outset,
        Some("auto") => OutlineStyle::Auto,
        _ => OutlineStyle::None,
    };
    // CSS UI 4 #outline-style: the automatic indicator's width is chosen
    // by the UA and ignores the outline-width property.
    let width = if style == OutlineStyle::Auto {
        super::snap_line_width(2.0, dom.device_pixel_ratio())
    } else {
        line_width(
            dom,
            dom.computed_value_resolved(id, "outline-width").as_deref(),
            u,
        )
    };
    let offset = dom
        .computed_value_resolved(id, "outline-offset")
        .as_deref()
        .and_then(|value| css_length_px(value, u))
        .unwrap_or(0.0);
    Outline {
        width,
        offset,
        style,
    }
}

/// The WHATWG HTML Rendering section's UA margins/padding for a tag, in px
/// (`fs` = the element's own computed font size, so the `em` values scale
/// with the heading factors `Dom::font_px` already applies). Returns
/// `(margin, padding)` in TRBL order.
fn ua_box<D: StyleSource + ?Sized>(
    dom: &D,
    id: NodeId,
    tag: &str,
    fs: f32,
) -> ([f32; 4], [f32; 4]) {
    let m0 = [0.0f32; 4];
    let p0 = [0.0f32; 4];
    let em = fs;
    let block = |v: f32| [v, 0.0, v, 0.0];
    let (mut margin, padding) = match tag {
        // The live presentation serializer cannot place a second <body>
        // inside the parent document, so it emits this marker div for an
        // iframe's child BODY formatting box. HTML Rendering §15.3.2 gives
        // both the real BODY and that equivalent box the 8px UA margins.
        "body" => ([8.0; 4], p0),
        _ if dom.internal_marker(id, "data-trust-frame-body").is_some()
            && dom.parent(id).is_some_and(|parent| {
                dom.internal_marker(parent, "data-trust-frame").is_some()
            }) =>
        {
            ([8.0; 4], p0)
        }
        "p" | "dl" | "pre" | "listing" | "plaintext" | "xmp" => (block(em), p0),
        "blockquote" | "figure" => ([em, 40.0, em, 40.0], p0),
        "ul" | "ol" | "menu" | "dir" => {
            // Nested lists lose their block margins (the classic UA
            // `ul ul { margin-block: 0 }` family of rules).
            let nested = std::iter::successors(dom.parent(id), |&p| dom.parent(p))
                .any(|a| matches!(dom.tag_name(a), Some("ul" | "ol" | "menu" | "dir")));
            let m = if nested { m0 } else { block(em) };
            (m, [0.0, 0.0, 0.0, 40.0])
        }
        "dd" => ([0.0, 0.0, 0.0, 40.0], p0),
        "h1" | "h2" | "h3" | "h4" | "h5" | "h6" => {
            let factor = match tag {
                "h1" => 0.67,
                "h2" => 0.83,
                "h3" => 1.0,
                "h4" => 1.33,
                "h5" => 1.67,
                _ => 2.33,
            };
            (block(factor * em), p0)
        }
        "hr" => (block(0.5 * em), p0),
        "fieldset" => (
            [0.0, 2.0, 0.0, 2.0],
            [0.35 * em, 0.75 * em, 0.625 * em, 0.75 * em],
        ),
        _ => (m0, p0),
    };
    let (trim_start, trim_end) = quirks_margin_trims(dom, id, tag);
    if trim_start {
        margin[TOP] = 0.0;
    }
    if trim_end {
        margin[BOTTOM] = 0.0;
    }
    (margin, padding)
}

/// HTML Rendering #margin-collapsing-quirks: in a quirks-mode document, the
/// UA block-start/-end margins an element with default margins drops as the
/// first or last substantial child of a body, td or th (blank elements and
/// p elements only in some positions). Returns (block-start, block-end).
fn quirks_margin_trims<D: StyleSource + ?Sized>(dom: &D, id: NodeId, tag: &str) -> (bool, bool) {
    let with_default_margins = matches!(
        tag,
        "blockquote"
            | "dir"
            | "dl"
            | "h1"
            | "h2"
            | "h3"
            | "h4"
            | "h5"
            | "h6"
            | "listing"
            | "menu"
            | "ol"
            | "p"
            | "plaintext"
            | "pre"
            | "ul"
            | "xmp"
    );
    if !with_default_margins || !dom.in_quirks_mode(id) {
        return (false, false);
    }
    let Some(parent) = dom.parent(id) else {
        return (false, false);
    };
    let cell = matches!(dom.tag_name(parent), Some("td" | "th"));
    if !cell && dom.tag_name(parent) != Some("body") {
        return (false, false);
    }
    let substantial = |node: NodeId| match dom.text(node) {
        Some(text) => !text
            .chars()
            .all(|c| matches!(c, ' ' | '\t' | '\n' | '\u{c}' | '\r')),
        None => dom.is_element(node),
    };
    let siblings = dom.children(parent);
    let index = siblings.iter().position(|&node| node == id).unwrap_or(0);
    let first = !siblings[..index].iter().any(|&node| substantial(node));
    let last = !siblings[index + 1..].iter().any(|&node| substantial(node));
    let blank = !dom.children(id).into_iter().any(substantial);
    (
        first || (cell && last && blank),
        (first && blank) || (cell && last && tag == "p"),
    )
}

/// Horizontal alignment of an IFC's line boxes (CSS Text §7.1). Unlike the
/// old engine's `Align`, `justify` is carried and honored with fractional
/// inter-word expansion; the last line and forced-break lines stay left.
#[derive(Copy, Clone, Debug, PartialEq, Eq)]
pub(crate) enum Align2 {
    Left,
    Center,
    Right,
    Justify,
}

/// Computed value on a generated box or an element's principal box.
/// CSS Pseudo 4 #generated-content gives ::before and ::after their own
/// style, while anonymous boxes use property-specific defaults.
pub(super) fn box_value(
    dom: &Dom,
    node: NodeId,
    pseudo: Option<(NodeId, PseudoEl)>,
    property: &str,
) -> Option<String> {
    match pseudo {
        Some((origin, which)) => dom.pseudo_layout_value(origin, which, property),
        None if node != NO_NODE => dom.computed_value_resolved(node, property),
        None => None,
    }
}

/// Whose computed text properties (`text-align`, `text-align-last`,
/// `text-indent`, `direction`) govern a block container's line boxes. An
/// anonymous box inherits its parent element's (CSS 2 §9.2.1.1). A generated
/// `::before`/`::after` box is a fully styleable pseudo-element (CSS Pseudo
/// 4 #generated-content) without a node identity of its own, so its lines
/// follow the pseudo-element's computed values, not its originating
/// element's.
#[derive(Copy, Clone, Debug, PartialEq, Eq)]
pub(crate) struct TextSource {
    node: NodeId,
    pseudo: Option<PseudoEl>,
}

impl TextSource {
    /// The source of the lines a box with inline context `inl` lays out.
    pub(crate) fn of(inl: &InlineStyle) -> Self {
        match inl.pseudo {
            Some((node, which)) => Self {
                node,
                pseudo: Some(which),
            },
            None => inl.node.into(),
        }
    }

    fn value(self, dom: &Dom, prop: &str) -> Option<String> {
        box_value(
            dom,
            self.node,
            self.pseudo.map(|which| (self.node, which)),
            prop,
        )
    }

    /// The font-relative units its lengths resolve against.
    pub(crate) fn units(self, dom: &Dom) -> Units {
        match self.pseudo {
            Some(which) => pseudo_units(dom, self.node, which),
            None => Units::of(dom, self.node),
        }
    }

    /// Its computed `text-indent`.
    pub(crate) fn text_indent(self, dom: &Dom) -> Option<String> {
        self.value(dom, "text-indent")
    }
}

impl From<NodeId> for TextSource {
    fn from(node: NodeId) -> Self {
        Self { node, pseudo: None }
    }
}

/// The alignment governing `id`'s line boxes: its computed `text-align`,
/// which includes HTML's `align` and `<center>` presentational hints.
pub(crate) fn block_align(dom: &Dom, id: impl Into<TextSource>) -> Align2 {
    let source = id.into();
    if source.node == NO_NODE {
        return Align2::Left;
    }
    if let Some(v) = source.value(dom, "text-align")
        && let Some(a) = align_from_css_in(&v, right_to_left(dom, source))
    {
        return a;
    }
    // UA sheet: `caption { text-align: center }` (CSS 2.1 §17.4 / Appendix D)
    // when the cascade resolved no author alignment.
    if source.pseudo.is_none()
        && dom.effective_display(source.node).as_deref() == Some("table-caption")
    {
        return Align2::Center;
    }
    // The initial value, `start`.
    if right_to_left(dom, source) {
        Align2::Right
    } else {
        Align2::Left
    }
}

/// The `text-align` of text control `id`'s `::placeholder` text. CSS
/// Pseudo 4 #placeholder-pseudo notes that authors want it to apply, and
/// #first-line-styling lets user agents apply further properties; TRust
/// applies it, as Blink and Gecko do. It inherits the control's alignment.
pub(crate) fn placeholder_align(dom: &Dom, id: NodeId) -> Align2 {
    if dom.has_placeholder_style(id)
        && let Some(align) = dom
            .pseudo_layout_value(id, PseudoEl::Placeholder, "text-align")
            .as_deref()
            .and_then(|value| align_from_css_in(value, right_to_left(dom, id)))
    {
        return align;
    }
    block_align(dom, id)
}

/// The legacy HTML rendering alignment inherited by an over-constrained
/// descendant block.  This is deliberately separate from [`block_align`]:
/// ordinary CSS `text-align` positions inline content, while WHATWG HTML
/// Rendering §15.2 and §15.3.3 also require `<center>` and the applicable
/// `align` presentational hints to alter the *used inline margins* of certain
/// descendant boxes.  The nearest such ancestor wins.
pub(crate) fn legacy_descendant_align(dom: &Dom, id: NodeId) -> Option<Align2> {
    if id == NO_NODE {
        return None;
    }

    // HTML Rendering §15.2 excludes a descendant that itself has an
    // applicable `align` attribute.  Its attribute governs its descendants,
    // not the position of its own box within an outer alignment context.
    if dom.attr(id, "align").and_then(align_from_css).is_some() {
        return None;
    }

    // The legacy `-webkit-`/`-moz-` text-align keywords expose the same
    // descendant alignment to CSS. They inherit, so the parent's computed
    // value is the nearest one, and an intervening plain value ends it.
    if let Some(parent) = dom.node(id).parent
        && let Some(value) = dom.computed_value_resolved(parent, "text-align")
    {
        match value.trim().to_ascii_lowercase().as_str() {
            "-webkit-center" | "-moz-center" => return Some(Align2::Center),
            "-webkit-right" | "-moz-right" => return Some(Align2::Right),
            "-webkit-left" | "-moz-left" => return Some(Align2::Left),
            _ => {}
        }
    }

    let mut cur = dom.node(id).parent;
    while let Some(n) = cur {
        let tag = dom.tag_name(n).unwrap_or("");
        if tag == "center" {
            return Some(Align2::Center);
        }
        if matches!(
            tag,
            "div" | "thead" | "tbody" | "tfoot" | "tr" | "td" | "th"
        ) && let Some(value) = dom.attr(n, "align")
        {
            return match value.trim().to_ascii_lowercase().as_str() {
                "center" | "middle" => Some(Align2::Center),
                "right" => Some(Align2::Right),
                // HTML maps `justify` descendant alignment to line-left.
                "left" | "justify" => Some(Align2::Left),
                _ => None,
            };
        }
        cur = dom.node(n).parent;
    }
    None
}

/// CSS Text 3 #text-align-last-property: the used alignment of `id`'s last
/// line, or `None` for `auto` (which follows `text-align`).
pub(crate) fn block_align_last(dom: &Dom, id: impl Into<TextSource>) -> Option<Align2> {
    let source = id.into();
    let value = source.value(dom, "text-align-last")?;
    if value.trim().eq_ignore_ascii_case("auto") {
        return None;
    }
    align_from_css_in(&value, right_to_left(dom, source))
}

/// CSS Box Alignment 3 #distribution-block: a block container's
/// `align-content`, which aligns its contents as a whole in the block axis.
#[derive(Clone, Copy, Debug, PartialEq)]
pub(super) struct BlockContentAlign {
    /// 0 start, 0.5 center, 1 end of the free space.
    fraction: f32,
    /// `unsafe`: the contents may overflow the start edge.
    unsafe_overflow: bool,
}

impl BlockContentAlign {
    /// The block-axis shift of the contents for `free` space in the content
    /// box (negative when they overflow it). Without an overflow position a
    /// block container's alignment is `safe`, as is that of a block-axis
    /// scroll container in a UA without the "smart" default (#overflow-values).
    pub(super) fn offset(self, free: f32) -> f32 {
        if free < 0.0 && !self.unsafe_overflow {
            0.0
        } else {
            free * self.fraction
        }
    }
}

/// The used `align-content` of a block container other than `normal`, which
/// behaves as `start` (and lets the contents stay where they were laid).
/// <<content-distribution>> values use their fallback alignment, and a
/// baseline position its fallback outside a shared baseline context.
pub(super) fn block_content_align(dom: &Dom, id: NodeId) -> Option<BlockContentAlign> {
    if id == NO_NODE {
        return None;
    }
    let value = dom.computed_value_resolved(id, "align-content")?;
    let value = value.to_ascii_lowercase();
    let tokens: Vec<&str> = value.split_ascii_whitespace().collect();
    let (unsafe_overflow, position) = match tokens.as_slice() {
        ["normal"] => return None,
        ["baseline"] | ["first", "baseline"] | ["space-between"] | ["stretch"] => (false, "start"),
        ["last", "baseline"] => (false, "end"),
        ["space-around"] | ["space-evenly"] => (false, "center"),
        ["safe", position] => (false, *position),
        ["unsafe", position] => (true, *position),
        [position] => (false, *position),
        _ => return None,
    };
    let fraction = match position {
        "start" | "flex-start" => 0.0,
        "center" => 0.5,
        "end" | "flex-end" => 1.0,
        _ => return None,
    };
    Some(BlockContentAlign {
        fraction,
        unsafe_overflow,
    })
}

/// CSS Writing Modes 4 #direction: whether `id`'s inline base direction is
/// right-to-left.
pub(super) fn right_to_left(dom: &Dom, id: impl Into<TextSource>) -> bool {
    id.into()
        .value(dom, "direction")
        .is_some_and(|direction| direction.trim().eq_ignore_ascii_case("rtl"))
}

fn align_from_css(value: &str) -> Option<Align2> {
    align_from_css_in(value, false)
}

/// CSS Text 3 #text-align-property, with `start`/`end` at the line's
/// start/end edge for the block's `direction` (#valdef-text-align-start).
fn align_from_css_in(value: &str, right_to_left: bool) -> Option<Align2> {
    let (start, end) = if right_to_left {
        (Align2::Right, Align2::Left)
    } else {
        (Align2::Left, Align2::Right)
    };
    match value.trim().to_ascii_lowercase().as_str() {
        "start" => Some(start),
        "end" => Some(end),
        "left" | "-webkit-left" | "-moz-left" => Some(Align2::Left),
        "center" | "-webkit-center" | "-moz-center" => Some(Align2::Center),
        "right" | "-webkit-right" | "-moz-right" => Some(Align2::Right),
        "justify" => Some(Align2::Justify),
        _ => None,
    }
}

/// Within-word break opportunities (CSS Text 3 §5.2 `word-break` × §5.5
/// `overflow-wrap`), resolved to what the line breaker needs to know.
#[derive(Copy, Clone, Debug, PartialEq, Eq)]
pub(crate) enum WordBrk {
    /// Breaks only at soft-wrap opportunities; a too-long word overflows.
    Normal,
    /// `overflow-wrap: break-word` — an otherwise-overflowing word breaks at
    /// the line edge, but contributes NO min-content break opportunities.
    BreakWord,
    /// `overflow-wrap: anywhere` (and the legacy `word-break: break-word`) —
    /// like `BreakWord`, but the opportunities count for min-content too.
    Anywhere,
    /// `word-break: break-all` — a break is allowed between any two
    /// characters, mid-line included.
    BreakAll,
}

/// The inline formatting context inherited down the tree during the box-tree
/// walk: everything a text run needs to become an inline fragment. The cascade-
/// inherited pieces (white-space, transform, letter-spacing, emphasis) are
/// re-read per element through `computed_value` (which already inherits);
/// what threads MANUALLY is what the cascade doesn't model: the enclosing
/// link, the semantic `ItemKind` (heading/quote/pre coloring), the STICKY
/// `opacity:0` chain (a subtree group — a descendant cannot re-reveal it,
/// unlike `visibility`), and `font-size:0` (`None` = inherit).
#[derive(Clone, Debug, PartialEq)]
pub(crate) struct InlineStyle {
    pub kind: ItemKind,
    pub emph: Emphasis,
    pub link: Option<crate::doc::Link>,
    pub node: NodeId,
    pub pseudo: Option<(NodeId, PseudoEl)>,
    pub ws: WhiteSpace,
    pub transform: TextTransform,
    /// CSS Text spacing in CSS pixels. Parley applies both after shaping and
    /// bidi resolution, preserving fractional values.
    pub letter: f32,
    pub word: f32,
    pub font_family: String,
    pub font_set: Option<std::sync::Arc<crate::text::FontSet>>,
    pub language: Option<String>,
    pub font_size: f32,
    pub font_weight: f32,
    pub font_italic: bool,
    /// CSS Fonts 4 width, oblique angle, kerning, variants, settings,
    /// optical sizing, synthesis and size adjustment; `None` when initial.
    pub typography: Option<std::sync::Arc<crate::text::FontTypography>>,
    pub line_height: crate::text::CssLineHeight,
    css_line_metrics: bool,
    pub vertical_align: VerticalAlign,
    /// Within-word break opportunities (`overflow-wrap`/`word-break`).
    pub brk: WordBrk,
    /// `word-break: keep-all` — no soft wraps at CJK ideograph boundaries.
    pub keep_all: bool,
    /// `tab-size`: a number of space advances or an absolute CSS-pixel length.
    pub tab: TabSize,
    /// CSS Text 4 #text-wrap-style (inherited).
    pub wrap_style: WrapStyle,
    pub font_zero: bool,
    /// Paint suppression for this element's text: the sticky opacity chain OR
    /// its own computed `visibility:hidden` (re-clearable per element).
    pub invisible: bool,
    /// The `opacity:0` chain alone — what element children derive from.
    opacity_chain: bool,
}

/// CSS Text 4 #text-wrap-style: how a block container's line breaker chooses
/// among the soft wrap opportunities. `stable` is `auto` here: the greedy
/// breaker never considers content on subsequent lines.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(crate) enum WrapStyle {
    #[default]
    Auto,
    Balance,
    Pretty,
    AvoidShortLastLine,
}

impl WrapStyle {
    pub(crate) fn from_css(value: Option<&str>) -> Self {
        match value.map(str::trim) {
            Some(v) if v.eq_ignore_ascii_case("balance") => Self::Balance,
            Some(v) if v.eq_ignore_ascii_case("pretty") => Self::Pretty,
            Some(v) if v.eq_ignore_ascii_case("avoid-short-last-line") => Self::AvoidShortLastLine,
            _ => Self::Auto,
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq)]
pub(crate) enum TabSize {
    Spaces(f32),
    Length(f32),
}

#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub(crate) enum VerticalAlign {
    #[default]
    Baseline,
    Top,
    Bottom,
    /// Half the parent inline box's x-height. CSS 2.2 §10.8.1 aligns this
    /// box's midpoint to the parent baseline plus that distance.
    Middle(f32),
    /// Positive values raise the inline box relative to the baseline.
    Shift(f32),
    /// CSS 2.2 §10.8.1 `text-top`: the box's top at the top of the parent's
    /// content area, this far above the parent's baseline.
    TextTop(f32),
    /// `text-bottom`: the box's bottom at the bottom of the parent's content
    /// area, this far below the parent's baseline.
    TextBottom(f32),
}

/// CSS 2.2 #propdef-vertical-align for an inline box whose own style is `s`
/// inside `parent`: keywords, lengths, and percentages of the element's own
/// `line-height`.
fn vertical_align_value(
    value: &str,
    parent: &InlineStyle,
    s: &InlineStyle,
    u: Units,
) -> VerticalAlign {
    let value = value.trim();
    match value {
        "top" => VerticalAlign::Top,
        "bottom" => VerticalAlign::Bottom,
        "text-top" | "text-bottom" => {
            // The parent's content area is its font's ascent and descent.
            let metrics = crate::text::shape(" ", &parent.text_style());
            if value == "text-top" {
                VerticalAlign::TextTop(metrics.ascent)
            } else {
                VerticalAlign::TextBottom(metrics.descent)
            }
        }
        "middle" => VerticalAlign::Middle(crate::text::x_height(&parent.text_style()) * 0.5),
        // The box's middle on the parent's baseline (HTML Rendering
        // #attributes-for-embedded-content-and-images, `align=middle`).
        "-webkit-baseline-middle" => VerticalAlign::Middle(0.0),
        "sub" => VerticalAlign::Shift(-0.2 * s.font_size),
        "super" => VerticalAlign::Shift(0.35 * s.font_size),
        value => match value
            .strip_suffix('%')
            .and_then(|n| n.trim().parse::<f32>().ok())
        {
            // "a percentage of the 'line-height' value" of the element.
            Some(percent) => {
                let line_height = match s.line_height {
                    crate::text::CssLineHeight::Length(px) => px,
                    crate::text::CssLineHeight::Number(n) => n * s.font_size,
                    crate::text::CssLineHeight::Normal => {
                        crate::text::shape(" ", &s.text_style()).line_height
                    }
                };
                VerticalAlign::Shift(percent / 100.0 * line_height)
            }
            None => css_length_px(value, u)
                .map(VerticalAlign::Shift)
                .unwrap_or_default(),
        },
    }
}

impl InlineStyle {
    pub fn root() -> InlineStyle {
        InlineStyle {
            kind: ItemKind::Text,
            emph: Emphasis::default(),
            link: None,
            node: NO_NODE,
            pseudo: None,
            ws: WhiteSpace::Normal,
            transform: TextTransform::NONE,
            letter: 0.0,
            word: 0.0,
            font_family: String::from("sans-serif"),
            font_set: None,
            language: None,
            font_size: crate::dom::FONT_SIZE_INITIAL,
            font_weight: 400.0,
            font_italic: false,
            typography: None,
            line_height: crate::text::CssLineHeight::Normal,
            css_line_metrics: true,
            vertical_align: VerticalAlign::Baseline,
            brk: WordBrk::Normal,
            keep_all: false,
            tab: TabSize::Spaces(8.0),
            wrap_style: WrapStyle::Auto,
            font_zero: false,
            invisible: false,
            opacity_chain: false,
        }
    }

    /// The context inside element `id`, derived from the parent's.
    /// The inline context a box's contents inherit: an element's own,
    /// derived from its parent's; an anonymous box's parent context (or
    /// that of the inline box it was split out of, CSS 2 §9.2.1.1); a
    /// generated box's pseudo-element style.
    pub fn for_box(
        dom: &Dom,
        node: NodeId,
        style: &BoxStyle,
        parent: &InlineStyle,
        base: &Url,
    ) -> InlineStyle {
        if node != NO_NODE {
            return Self::derive(dom, node, parent, base);
        }
        match style.inline_context {
            Some(inline) => Self::derive(dom, inline, parent, base),
            None => parent.with_pseudo(dom, style.pseudo),
        }
    }

    pub fn derive<D: StyleSource + ?Sized>(
        dom: &D,
        id: NodeId,
        parent: &InlineStyle,
        base: &Url,
    ) -> InlineStyle {
        dom.retained_inline_style(id, parent, base, || {
            Self::derive_uncached(dom, id, parent, base)
        })
    }

    pub(crate) fn retained_text_bytes(&self) -> usize {
        self.font_family.capacity()
            + self.language.as_ref().map_or(0, String::capacity)
            + self
                .link
                .as_ref()
                .map_or(0, |link| link.retained_memory().0)
    }

    fn derive_uncached<D: StyleSource + ?Sized>(
        dom: &D,
        id: NodeId,
        parent: &InlineStyle,
        base: &Url,
    ) -> InlineStyle {
        let u = Units::of(dom, id);
        let mut s = parent.clone();
        s.node = id;
        s.pseudo = None;
        let tag = dom.tag_name(id);
        // HTML Rendering #form-controls and CSS UI 4 #appearance-switching:
        // the widget value and insertion caret form one editing surface even
        // when the author styles that widget. Keep its paint and the native
        // editor on their shared metrics policy. Ordinary inline text,
        // including contenteditable, uses CSS Inline bounds.
        s.css_line_metrics = !(matches!(tag, Some("textarea" | "input"))
            && dom.namespace_uri(id) == Some("http://www.w3.org/1999/xhtml"));
        match tag {
            Some("a") => {
                if let Some(href) = dom.attr(id, "href") {
                    s.link = Some(if dom.render_clickable(id) {
                        crate::doc::Link::JsClick {
                            node: id,
                            href: href.to_string(),
                        }
                    } else {
                        crate::http::resolve(base, href)
                    });
                    s.kind = ItemKind::Link;
                }
            }
            // A resident actor supplies activation identity out-of-band. Keep
            // the authored box tree intact and attach the action to its inline
            // semantics; no synthetic anchor or `data-trust-*` attribute is
            // needed in a reparsed presentation DOM.
            Some(_) if dom.render_clickable(id) => {
                s.link = Some(crate::doc::Link::JsClick {
                    node: id,
                    href: String::new(),
                });
                s.kind = ItemKind::Link;
            }
            // Transitional compatibility for stored/history documents made by
            // the former serialization boundary. New direct layouts never
            // need these attributes, but old snapshots remain renderable.
            Some(_) if dom.internal_marker(id, "data-trust-click").is_some() => {
                if let Some(node) = dom
                    .internal_marker(id, "data-trust-node")
                    .and_then(|value| value.parse().ok())
                {
                    s.link = Some(crate::doc::Link::JsClick {
                        node,
                        href: String::new(),
                    });
                    s.kind = ItemKind::Link;
                }
            }
            Some("blockquote") => s.kind = ItemKind::Quote,
            Some("pre") => s.kind = ItemKind::Pre,
            // The only text an img holds is its alt text (HTML Rendering
            // #images-3), whether laid inline or in the img's own box.
            Some("img") => s.kind = ItemKind::Image,
            Some(t) => {
                if let Some(level) = heading_level(t) {
                    s.kind = ItemKind::Heading(level);
                }
            }
            None => {}
        }
        s.font_family = dom
            .computed_value_resolved(id, "font-family")
            .unwrap_or_else(|| s.font_family.clone());
        s.font_set = dom.document_font_set(id);
        s.language = dom.inherited_lang(id).map(str::to_string);
        s.font_size = dom.font_px(id);
        s.font_weight = dom
            .computed_value_resolved(id, "font-weight")
            .as_deref()
            .and_then(crate::layout2::css_font_weight)
            .unwrap_or(s.font_weight);
        s.font_italic = dom
            .computed_value_resolved(id, "font-style")
            .is_some_and(|v| css_is_italic(&v));
        s.typography = typography_of(
            |name| dom.computed_value_resolved(id, name),
            parent.typography.as_ref(),
        );
        s.emph.bold = s.font_weight >= 600.0;
        s.emph.italic = s.font_italic;
        (s.emph.underline, s.emph.strike) = dom.text_decoration(id);
        s.transform = dom
            .computed_value_resolved(id, "text-transform")
            .as_deref()
            .and_then(TextTransform::from_css)
            .unwrap_or(TextTransform::NONE);
        s.letter = dom
            .computed_value_resolved(id, "letter-spacing")
            .as_deref()
            .and_then(|v| css_length_px(v, u))
            .unwrap_or(0.0);
        s.word = dom
            .computed_value_resolved(id, "word-spacing")
            .as_deref()
            .filter(|value| value.trim() != "normal")
            .and_then(|value| css_length_px(value, u))
            .unwrap_or(0.0);
        s.line_height = dom
            .computed_value_resolved(id, "line-height")
            .as_deref()
            .and_then(|value| {
                let value = value.trim();
                if value == "normal" {
                    Some(crate::text::CssLineHeight::Normal)
                } else if let Ok(number) = value.parse::<f32>() {
                    Some(crate::text::CssLineHeight::Number(number.max(0.0)))
                } else {
                    css_length_px(value, u).map(crate::text::CssLineHeight::Length)
                }
            })
            .unwrap_or(crate::text::CssLineHeight::Normal);
        // `vertical-align` is not inherited, but it positions an inline box's
        // entire aligned subtree (CSS 2.2 §10.8.1). The IFC flattens nested
        // inline boxes into pieces, so an undeclared descendant must retain
        // the enclosing box's accumulated alignment instead of snapping its
        // text back to the line baseline.
        if dom.author_declares(id, "vertical-align")
            || matches!(dom.tag_name(id), Some("progress" | "meter"))
        {
            s.vertical_align = match dom.computed_value_resolved(id, "vertical-align") {
                Some(value) => vertical_align_value(&value, parent, &s, u),
                None => VerticalAlign::Baseline,
            };
        }
        let wb = dom
            .computed_value_resolved(id, "word-break")
            .map(|v| v.trim().to_ascii_lowercase());
        s.keep_all = wb.as_deref() == Some("keep-all");
        s.brk = match wb.as_deref() {
            Some("break-all") => WordBrk::BreakAll,
            // CSS Text 4 §5.2: the legacy `word-break: break-word` computes
            // to `normal` + `overflow-wrap: anywhere` behavior.
            Some("break-word") => WordBrk::Anywhere,
            _ => match dom
                .computed_value_resolved(id, "overflow-wrap")
                .as_deref()
                .map(str::trim)
            {
                Some("anywhere") => WordBrk::Anywhere,
                Some("break-word") => WordBrk::BreakWord,
                _ => WordBrk::Normal,
            },
        };
        s.tab = dom
            .computed_value_resolved(id, "tab-size")
            .as_deref()
            .map(str::trim)
            .and_then(|v| {
                if let Ok(n) = v.parse::<f32>() {
                    Some(TabSize::Spaces(n.max(0.0)))
                } else {
                    css_length_px(v, u).map(|px| TabSize::Length(px.max(0.0)))
                }
            })
            .unwrap_or(TabSize::Spaces(8.0));
        s.ws = WhiteSpace::of(dom, id);
        if dom.namespace_uri(id) == Some(crate::dom::mathml::NS) {
            // MathML Core #css-styling: no soft line breaking inside a formula.
            s.ws = WhiteSpace::Nowrap;
        }
        s.wrap_style = WrapStyle::from_css(
            dom.computed_value_resolved(id, "text-wrap-style")
                .as_deref(),
        );
        if let Some(zero) = dom.font_size_zero(id) {
            s.font_zero = zero;
        }
        s.opacity_chain = parent.opacity_chain || dom.paint_suppressed(id);
        s.invisible = s.opacity_chain || dom.visibility_hidden(id);
        s
    }

    /// CSS Text 3 #word-break-property and #overflow-wrap-property.
    /// `break-word` adds wrapping opportunities without changing min-content.
    pub fn text_break_style(&self, measuring: bool) -> crate::text::TextBreakStyle {
        use crate::text::{TextBreakStyle, TextOverflowWrap, TextWordBreak};
        let word_break = if self.keep_all {
            TextWordBreak::KeepAll
        } else if self.brk == WordBrk::BreakAll {
            TextWordBreak::BreakAll
        } else {
            TextWordBreak::Normal
        };
        let overflow_wrap = match self.brk {
            WordBrk::Anywhere => TextOverflowWrap::Anywhere,
            WordBrk::BreakWord if !measuring => TextOverflowWrap::BreakWord,
            _ => TextOverflowWrap::Normal,
        };
        TextBreakStyle {
            wrap: self.ws.wraps(),
            word_break,
            overflow_wrap,
        }
    }

    pub fn text_style(&self) -> crate::text::TextStyle {
        crate::text::TextStyle {
            family: self.font_family.clone(),
            font_set: self.font_set.clone(),
            language: self.language.clone(),
            size: self.font_size,
            weight: self.font_weight,
            italic: self.font_italic,
            letter_spacing: self.letter,
            word_spacing: self.word,
            line_height: self.line_height,
            css_line_metrics: self.css_line_metrics,
            underline: self.emph.underline,
            strikethrough: self.emph.strike,
            typography: self.typography.clone(),
        }
    }

    pub fn with_pseudo(&self, dom: &Dom, pseudo: Option<(NodeId, PseudoEl)>) -> Self {
        let mut s = self.clone();
        let Some((id, which)) = pseudo else {
            return s;
        };
        s.pseudo = pseudo;
        // CSS Pseudo 4: generated boxes inherit computed text metrics from
        // their originating element, then apply their own declarations.
        let declared = |p| dom.pseudo_declares(id, which, p);
        let value = |p| dom.pseudo_layout_value(id, which, p);
        if declared("font-size") {
            s.font_size = value("font-size")
                .as_deref()
                .and_then(|v| {
                    crate::dom::font_size_px_at(
                        v,
                        self.font_size,
                        dom.root_font_px(),
                        dom.viewport_px(),
                    )
                })
                .unwrap_or(crate::dom::FONT_SIZE_INITIAL);
        }
        let u = Units {
            fs: s.font_size,
            root: dom.root_font_px(),
            ch: s.font_size * 0.5,
        };
        if declared("font-family") {
            s.font_family = value("font-family").unwrap_or_else(|| "sans-serif".into());
            let inherits = dom
                .pseudo_style(id, which, "font-family")
                .or_else(|| dom.baked_pseudo_value(id, which, "font-family"))
                .is_some_and(|v| {
                    matches!(
                        v.trim().to_ascii_lowercase().as_str(),
                        "inherit" | "unset" | "revert"
                    )
                });
            if !inherits {
                s.font_set = dom.scope_font_set(id);
            }
        }
        if declared("font-weight") {
            s.font_weight = value("font-weight")
                .as_deref()
                .and_then(|v| crate::layout2::relative_font_weight(v, self.font_weight))
                .unwrap_or(400.);
        }
        if declared("font-style") {
            s.font_italic = value("font-style").is_some_and(|v| css_is_italic(&v));
        }
        let own: Vec<&'static str> = TYPOGRAPHY_PROPERTIES
            .iter()
            .copied()
            .filter(|p| declared(p))
            .collect();
        if !own.is_empty() {
            s.typography = typography_of(
                |name| match own.iter().find(|p| **p == name) {
                    Some(p) => value(p),
                    None => dom.computed_value_resolved(id, name),
                },
                self.typography.as_ref(),
            );
        }
        s.emph.bold = s.font_weight >= 600.;
        s.emph.italic = s.font_italic;
        if declared("text-decoration") || declared("text-decoration-line") {
            let decor = value("text-decoration-line")
                .or_else(|| value("text-decoration"))
                .unwrap_or_default();
            s.emph.underline |= decor.split_whitespace().any(|v| v == "underline");
            s.emph.strike |= decor.split_whitespace().any(|v| v == "line-through");
        }
        if declared("text-transform") {
            s.transform = value("text-transform")
                .as_deref()
                .and_then(TextTransform::from_css)
                .unwrap_or(TextTransform::NONE);
        }
        if declared("letter-spacing") {
            s.letter = value("letter-spacing")
                .as_deref()
                .and_then(|v| css_length_px(v, u))
                .unwrap_or(0.);
        }
        if declared("word-spacing") {
            s.word = value("word-spacing")
                .as_deref()
                .and_then(|v| css_length_px(v, u))
                .unwrap_or(0.);
        }
        if declared("line-height") {
            s.line_height = value("line-height")
                .as_deref()
                .and_then(|v| {
                    if v == "normal" {
                        Some(crate::text::CssLineHeight::Normal)
                    } else if let Ok(n) = v.parse::<f32>() {
                        Some(crate::text::CssLineHeight::Number(n.max(0.)))
                    } else {
                        css_length_px(v, u).map(crate::text::CssLineHeight::Length)
                    }
                })
                .unwrap_or(crate::text::CssLineHeight::Normal);
        }
        if declared("tab-size") {
            s.tab = value("tab-size")
                .as_deref()
                .and_then(|v| {
                    v.parse::<f32>()
                        .ok()
                        .map(|n| TabSize::Spaces(n.max(0.)))
                        .or_else(|| css_length_px(v, u).map(|n| TabSize::Length(n.max(0.))))
                })
                .unwrap_or(TabSize::Spaces(8.));
        }
        if declared("word-break") || declared("overflow-wrap") {
            let wb = value("word-break");
            s.keep_all = wb.as_deref() == Some("keep-all");
            s.brk = match wb.as_deref() {
                Some("break-all") => WordBrk::BreakAll,
                Some("break-word") => WordBrk::Anywhere,
                _ => match value("overflow-wrap").as_deref() {
                    Some("anywhere") => WordBrk::Anywhere,
                    Some("break-word") => WordBrk::BreakWord,
                    _ => WordBrk::Normal,
                },
            };
        }
        if declared("vertical-align") {
            s.vertical_align = match value("vertical-align") {
                Some(v) => vertical_align_value(&v, self, &s, u),
                None => VerticalAlign::Baseline,
            };
        }
        s.ws = s.ws.with_longhands(
            value("white-space-collapse").as_deref(),
            value("text-wrap-mode").as_deref().map(|v| v == "nowrap"),
        );
        if let Some(wrap) = value("text-wrap-style") {
            s.wrap_style = WrapStyle::from_css(Some(&wrap));
        }
        if declared("visibility") {
            s.invisible = matches!(value("visibility").as_deref(), Some("hidden" | "collapse"));
        }
        s.opacity_chain |= value("opacity")
            .and_then(|v| v.parse::<f32>().ok())
            .is_some_and(|v| v <= 0.);
        s.invisible |= s.opacity_chain;
        s.font_zero = s.font_size <= 0.;
        s
    }

    /// The text of list item `self.node`'s marker box. CSS Lists 3
    /// #marker-properties: properties set on its `::marker` inherit to that
    /// text from the list item (CSS Pseudo 4 #treelike), but only inherited
    /// text properties take effect there; others, such as `vertical-align`,
    /// `opacity` and `text-decoration`, do not apply to the marker box.
    pub fn marker(&self, dom: &Dom) -> std::borrow::Cow<'_, Self> {
        // The UA style sheet gives ::marker `text-transform: none`, which
        // only an author ::marker declaration overrides.
        if self.node == NO_NODE || !dom.has_marker_style(self.node) {
            return if self.transform == TextTransform::NONE {
                std::borrow::Cow::Borrowed(self)
            } else {
                std::borrow::Cow::Owned(Self {
                    transform: TextTransform::NONE,
                    ..self.clone()
                })
            };
        }
        let mut s = self.with_pseudo(dom, Some((self.node, PseudoEl::Marker)));
        if dom
            .pseudo_style(self.node, PseudoEl::Marker, "text-transform")
            .or_else(|| dom.baked_pseudo_value(self.node, PseudoEl::Marker, "text-transform"))
            .is_none()
        {
            s.transform = TextTransform::NONE;
        }
        s.vertical_align = self.vertical_align;
        s.emph.underline = self.emph.underline;
        s.emph.strike = self.emph.strike;
        s.opacity_chain = self.opacity_chain;
        s.invisible = self.opacity_chain
            || matches!(
                dom.pseudo_layout_value(self.node, PseudoEl::Marker, "visibility")
                    .as_deref(),
                Some("hidden" | "collapse")
            );
        std::borrow::Cow::Owned(s)
    }
}

impl InlineStyle {
    /// The text of text control `self.node`'s `::placeholder`, which
    /// inherits from the control (CSS Pseudo 4 #treelike). CSS Pseudo 4
    /// #placeholder-pseudo applies the ::first-line properties
    /// (#first-line-styling) except those of CSS Inline 3, so the control's
    /// `line-height` and `vertical-align` remain; `writing-mode`,
    /// `direction` and `text-orientation` never apply. Font, spacing,
    /// transform, decoration, visibility and white-space declarations do.
    pub fn placeholder(&self, dom: &Dom) -> std::borrow::Cow<'_, Self> {
        if self.node == NO_NODE || !dom.has_placeholder_style(self.node) {
            return std::borrow::Cow::Borrowed(self);
        }
        let mut s = self.with_pseudo(dom, Some((self.node, PseudoEl::Placeholder)));
        s.line_height = self.line_height;
        s.vertical_align = self.vertical_align;
        std::borrow::Cow::Owned(s)
    }
}

/// The inherited CSS Fonts 4 properties `FontTypography` holds.
const TYPOGRAPHY_PROPERTIES: [&str; 18] = [
    "font-width",
    "font-style",
    "font-kerning",
    "font-optical-sizing",
    "font-variant-ligatures",
    "font-variant-caps",
    "font-variant-numeric",
    "font-variant-east-asian",
    "font-variant-position",
    "font-variant-alternates",
    "font-variant-emoji",
    "font-feature-settings",
    "font-variation-settings",
    "font-synthesis-weight",
    "font-synthesis-style",
    "font-synthesis-small-caps",
    "font-synthesis-position",
    "font-size-adjust",
];

/// An element's typography from its computed values, sharing the parent's
/// when equal (the properties all inherit).
fn typography_of(
    computed: impl Fn(&str) -> Option<String>,
    parent: Option<&std::sync::Arc<crate::text::FontTypography>>,
) -> Option<std::sync::Arc<crate::text::FontTypography>> {
    let typography = crate::text::FontTypography::from_computed(computed)?;
    match parent {
        Some(parent) if **parent == typography => Some(parent.clone()),
        _ => Some(std::sync::Arc::new(typography)),
    }
}

impl WhiteSpace {
    /// CSS Text 4 #white-space-property. Layout and rendered text must
    /// resolve the independently cascaded longhands in the same order.
    pub(crate) fn of<D: StyleSource + ?Sized>(dom: &D, id: NodeId) -> Self {
        dom.computed_value_resolved(id, "white-space")
            .as_deref()
            .and_then(WhiteSpace::from_css)
            .unwrap_or(WhiteSpace::Normal)
            .with_longhands(
                dom.computed_value_resolved(id, "white-space-collapse")
                    .as_deref(),
                nowrap_longhand(dom, id),
            )
    }
}

/// The CSS Text 4 wrap longhand as a nowrap override for
/// `WhiteSpace::with_longhands`. The cascade expands `text-wrap` first.
fn nowrap_longhand<D: StyleSource + ?Sized>(dom: &D, id: NodeId) -> Option<bool> {
    match dom
        .computed_value_resolved(id, "text-wrap-mode")
        .as_deref()
        .map(str::trim)
    {
        Some("nowrap") => Some(true),
        Some("wrap") => Some(false),
        _ => None,
    }
}

pub(crate) fn heading_level(tag: &str) -> Option<u8> {
    match tag {
        "h1" => Some(1),
        "h2" => Some(2),
        "h3" => Some(3),
        "h4" => Some(4),
        "h5" => Some(5),
        "h6" => Some(6),
        _ => None,
    }
}

fn vertical_mode(value: Option<&str>) -> Option<bool> {
    match value {
        Some("vertical-rl" | "sideways-rl") => Some(true),
        Some("vertical-lr") => Some(false),
        _ => None,
    }
}

fn sideways_text(mode: Option<&str>, orientation: Option<&str>) -> Option<bool> {
    if mode == Some("sideways-rl") {
        return Some(true);
    }
    match orientation {
        Some("upright") => None,
        Some("sideways") => Some(true),
        _ => Some(false),
    }
}
