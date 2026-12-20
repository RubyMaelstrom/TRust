//! CSS Properties and Values API Level 1.
//!
//! Registration, syntax strings, and computed-value matching follow the local
//! Houdini snapshot 954df531741a9d2da94aec82b073b3f9b5af5573 (2026-09-06),
//! #determining-registration, #at-property-rule, #the-registerproperty-function,
//! #consume-syntax-definition, and #calculation-of-computed-values.
//! That draft permits omitted descriptors and comma-separated registration
//! names. Its multi-name CSSOM issue (#14227) is still unresolved.
pub(super) mod fonts;
mod gradients;
pub(super) mod grammar;
mod math;
pub(super) use math::specified_math;
mod matrix;
pub(super) mod numeric;
mod resolution;
mod values;
pub(super) use matrix::transform_list_matrix;
pub(super) use resolution::State;
pub(super) use resolution::{registry_bytes, substitute};
pub(super) use values::valid_image_set;
pub(crate) use values::{
    canvas_color, select_css_image, select_image_set_option, valid_legacy_color,
};

use super::*;
use cssparser::{Delimiter, Parser, Token};
use std::sync::Arc;

pub(super) type Registry = FxHashMap<String, Arc<Registration>>;
pub(super) type ParseResult<T> = Result<T, cssparser::ParseError<()>>;
const MAX_DEPTH: usize = 64;
const MAX_COMPONENTS: usize = 4096;

#[derive(Clone, Debug, PartialEq, Eq)]
pub(super) struct CustomValue {
    pub text: String,
    /// The matched syntax component is `<color>` or a list of colors.
    pub color: bool,
}

impl CustomValue {
    fn tokens(text: String) -> Self {
        Self { text, color: false }
    }

    pub(super) fn with_current_color(self, current: impl FnOnce() -> String) -> String {
        if self.color && self.text.contains("currentcolor") {
            values::use_current_color(&self.text, &current()).unwrap_or(self.text)
        } else {
            self.text
        }
    }
}

#[derive(Clone, Debug)]
pub(super) struct Registration {
    pub syntax_text: String,
    pub syntax: Syntax,
    pub inherits: bool,
    pub initial: Option<String>,
    pub base: Option<url::Url>,
}

#[derive(Clone, Debug)]
pub(super) enum Syntax {
    Universal,
    Alternatives(Vec<Component>),
}

#[derive(Clone, Debug)]
pub(super) struct Component {
    kind: Kind,
    multiplier: Option<char>,
}

#[derive(Clone, Debug, PartialEq)]
pub(super) enum Kind {
    Length,
    Number,
    Percentage,
    LengthPercentage,
    String,
    Color,
    Image,
    Url,
    Integer,
    Angle,
    Time,
    Resolution,
    /// <flex>, used by grid track lists; not a registration syntax name.
    Flex,
    /// A <number> where <percentage>s resolve against numbers (CSS Color 4
    /// <opacity-value>, Transforms 2 `scale`), so a calculation may hold
    /// one (`sign(10%)`); not a registration syntax name.
    NumberPercentage,
    TransformFunction,
    TransformList,
    CustomIdent,
    Ident(String),
    /// Used by conic-gradient geometry, not a registration syntax name.
    AnglePercentage,
}

impl Kind {
    fn data_type(name: &str) -> Option<Self> {
        Some(match name {
            "<length>" => Self::Length,
            "<number>" => Self::Number,
            "<percentage>" => Self::Percentage,
            "<length-percentage>" => Self::LengthPercentage,
            "<string>" => Self::String,
            "<color>" => Self::Color,
            "<image>" => Self::Image,
            "<url>" => Self::Url,
            "<integer>" => Self::Integer,
            "<angle>" => Self::Angle,
            "<time>" => Self::Time,
            "<resolution>" => Self::Resolution,
            "<transform-function>" => Self::TransformFunction,
            "<transform-list>" => Self::TransformList,
            "<custom-ident>" => Self::CustomIdent,
            _ => return None,
        })
    }
}

/// Whether `text` is a `<color>` (named, legacy, modern, relative or system
/// color, or `currentcolor`) as the color properties accept it.
pub(super) fn is_color(text: &str) -> bool {
    values::computed_color(text).is_some()
        || crate::dom::nested_current_color_is_valid(text, values::computed_color)
}

/// CSS Conditional 5 #container-lengths: container query length units in a
/// property value compute to absolute lengths, each against its axis's
/// nearest eligible query container (recorded as a dependency, so layout
/// settles again when that container resizes) or the small viewport size.
/// `None` when `value` has no such unit. Strings and URLs are untouched.
pub(in crate::dom) fn resolve_container_units<B: StyleBackend + ?Sized>(
    dom: &ComputeView<'_, B>,
    id: NodeId,
    pseudo: Option<PseudoEl>,
    value: &str,
) -> Option<String> {
    if !value
        .as_bytes()
        .windows(2)
        .any(|pair| pair.eq_ignore_ascii_case(b"cq"))
        && !value.contains('\\')
    {
        return None;
    }
    let ctx = Context {
        dom: Some(dom),
        id,
        pseudo,
        base: None,
        property: None,
        ..Context::validation()
    };
    rewrite_lengths(value, |unit| {
        matches!(unit, "cqw" | "cqh" | "cqi" | "cqb" | "cqmin" | "cqmax")
            .then(|| values::length_scale(unit, &ctx))
            .flatten()
    })
}

/// CSS Values 4 #font-relative-lengths. Resolve glyph-advance and line-height
/// units with the same local or root font context in CSSOM and layout.
/// The font-size parser also needs to resolve the other contextual units
/// before applying its parent-size percentage basis.
pub(super) fn resolve_contextual_font_units(
    dom: &dyn Host,
    id: NodeId,
    pseudo: Option<PseudoEl>,
    property: &str,
    value: &str,
) -> Option<String> {
    if !value.contains('\\')
        && !value.as_bytes().windows(3).enumerate().any(|(i, t)| {
            if !t[0].is_ascii_digit() {
                return false;
            }
            match (t[1].to_ascii_lowercase(), t[2].to_ascii_lowercase()) {
                (b'l', b'h')
                | (b'c', b'h' | b'a')
                | (b'r', b'l' | b'c' | b'i')
                | (b'e', b'x')
                | (b'i', b'c')
                | (b'v', b'i' | b'b' | b'h' | b'w' | b'm') => true,
                (b'r', b'e') => value
                    .as_bytes()
                    .get(i + 3)
                    .is_some_and(|b| b.eq_ignore_ascii_case(&b'x')),
                (b's' | b'l' | b'd', b'v') => value.as_bytes().get(i + 3).is_some_and(|b| {
                    matches!(b.to_ascii_lowercase(), b'i' | b'b' | b'h' | b'w' | b'm')
                }),
                _ => false,
            }
        })
    {
        return None;
    }
    let ctx = Context {
        dom: Some(dom),
        id,
        pseudo,
        base: None,
        property: Some(property),
        ..Context::validation()
    };
    let mut scales = [None; 16];
    rewrite_lengths(value, |unit| {
        let index = match unit {
            "lh" => 0,
            "rlh" => 1,
            "ch" => 2,
            "rch" => 3,
            "rex" => 4,
            "cap" => 5,
            "rcap" => 6,
            "ic" => 7,
            "ric" => 8,
            "ex" => 9,
            "vi" | "svi" | "lvi" | "dvi" => 10,
            "vb" | "svb" | "lvb" | "dvb" => 11,
            // For the main Document these resolve in layout with its
            // normal viewport. Only nested Documents need an earlier pass.
            "vw" | "svw" | "lvw" | "dvw" if dom.child_viewport(id).is_some() => 12,
            "vh" | "svh" | "lvh" | "dvh" if dom.child_viewport(id).is_some() => 13,
            "vmin" | "svmin" | "lvmin" | "dvmin" if dom.child_viewport(id).is_some() => 14,
            "vmax" | "svmax" | "lvmax" | "dvmax" if dom.child_viewport(id).is_some() => 15,
            _ => return None,
        };
        *scales[index].get_or_insert_with(|| values::length_scale(unit, &ctx))
    })
}

fn initial_unit_scale(unit: &str, (w, h): (f32, f32)) -> Option<f64> {
    let viewport = match unit
        .strip_prefix(['s', 'l', 'd'])
        .filter(|_| unit.len() >= 3)
        .unwrap_or(unit)
    {
        "vw" | "vi" | "cqw" | "cqi" => w,
        "vh" | "vb" | "cqh" | "cqb" => h,
        "vmin" | "cqmin" => w.min(h),
        "vmax" | "cqmax" => w.max(h),
        _ => {
            let style = crate::text::TextStyle::default;
            return Some(f64::from(match unit {
                "em" | "rem" => FONT_SIZE_INITIAL,
                "ex" | "rex" => crate::text::x_height(&style()),
                "cap" | "rcap" => crate::text::cap_height(&style()),
                "lh" | "rlh" => crate::text::initial_normal_line_height(),
                "ch" | "rch" => crate::text::zero_advance(&style()),
                "ic" | "ric" => crate::text::shape("水", &style()).advance,
                _ => return None,
            }));
        }
    };
    Some(f64::from(viewport) / 100.)
}

/// MQ4 #units, CSS Values 4 #font-relative-lengths. Queries and
/// sizes are evaluated outside an element. Initial font metrics and
/// the actual viewport apply, including in nested math expressions.
pub(super) fn media_number(
    text: &str,
    kind: &Kind,
    (w, h): (f32, f32),
    minimum: f64,
) -> Option<f64> {
    let scale = |unit: &str| initial_unit_scale(unit, (w, h));
    let ctx = Context {
        inline_unit: Some(&scale),
        ..Context::validation()
    };
    let mut p = Parser::new(text);
    let value = math::computed_number(&mut p, kind, &ctx, minimum, f64::INFINITY).ok()??;
    p.expect_exhausted().ok()?;
    Some(value)
}

/// Intersection Observer #parse-a-margin, CSS Syntax 3 component
/// values, CSS Values 4 #absolute-lengths. Percentages stay percentages
/// until the undilated width of the relevant scrollport is known.
pub(crate) fn observer_margin(text: &str) -> Option<([f64; 4], u8, String)> {
    let mut parser = Parser::new(text);
    let mut sides = [(0., false); 4];
    let mut count = 0;
    while !parser.is_exhausted() {
        let side = sides.get_mut(count)?;
        parser.skip_whitespace();
        let start = parser.position();
        *side = match parser.next().ok()? {
            Token::Percentage { unit_value, .. } if unit_value.is_finite() => {
                // Avoid a second rounding through CSSParser's normalized
                // f32 ratio on common percentages such as 30%.
                let fallback = f64::from(*unit_value) * 100.;
                let percent = parser
                    .slice_from(start)
                    .strip_suffix('%')
                    .and_then(|n| n.parse().ok())
                    .unwrap_or(fallback);
                (percent, true)
            }
            Token::Dimension { value, unit, .. } if value.is_finite() => (
                f64::from(*value) * values::absolute_scale(&unit.to_ascii_lowercase())?,
                false,
            ),
            _ => return None,
        };
        count += 1;
    }
    match count {
        1 => sides = [sides[0]; 4],
        2 => {
            sides[2] = sides[0];
            sides[3] = sides[1];
        }
        3 => sides[3] = sides[1],
        _ => {}
    }
    let mut mask = 0u8;
    let mut css = String::new();
    for (index, (value, pct)) in sides.iter().copied().enumerate() {
        if index != 0 {
            css.push(' ');
        }
        css.push_str(&crate::dom::cssom::css_number(value));
        if pct {
            mask |= 1 << index;
            css.push('%');
        } else {
            css.push_str("px");
        }
    }
    Some((sides.map(|s| s.0), mask, css))
}

pub(crate) fn source_size_length(text: &str, viewport: (f32, f32)) -> Option<f32> {
    // HTML #parsing-a-sizes-attribute and CSS Values 4 #numeric-functions.
    // Reject a negative literal, but clamp a top-level calculation to the
    // non-negative range only after resolving the complete expression.
    media_number(text, &Kind::Length, viewport, 0.).map(|n| n as f32)
}

/// HTML #dom-context-2d-letterspacing and #dom-context-2d-wordspacing.
/// Keep specified relative units until the hypothetical inline box exists.
#[derive(Clone, Debug, PartialEq)]
pub(crate) enum CanvasSpacing {
    Literal(f32, &'static str),
    Calculation(Arc<str>),
}

impl CanvasSpacing {
    pub const ZERO: Self = Self::Literal(0., "px");

    pub fn parse(text: &str) -> Option<Self> {
        let mut parser = Parser::new(text);
        let spacing = match parser.next().ok()? {
            Token::Number { value: 0., .. } => Self::ZERO,
            Token::Dimension { value, unit, .. } if value.is_finite() => {
                let unit = unit.to_ascii_lowercase();
                Self::Literal(*value, values::length_unit(&unit)?)
            }
            Token::Function(_) => {
                return math::specified_math(text, &Kind::Length)
                    .map(|s| Self::Calculation(s.into()));
            }
            _ => return None,
        };
        parser.expect_exhausted().ok()?;
        Some(spacing)
    }

    pub fn serialize(&self) -> String {
        match self {
            Self::Literal(value, unit) => format!("{}{unit}", math::number((*value).into())),
            Self::Calculation(text) => text.to_string(),
        }
    }

    pub fn resolve(&self, source: Option<(&Dom, NodeId)>, font_scale: UnitScale<'_>) -> f32 {
        if let Self::Literal(px, "px") = self {
            return *px;
        }
        let view = source.map(|(dom, _)| ComputeView(dom));
        let ctx = Context {
            dom: view.as_ref().map(|v| v as &dyn Host),
            id: source.map_or(0, |(_, id)| id),
            inline_unit: Some(font_scale),
            ..Context::validation()
        };
        let value = match self {
            Self::Literal(value, unit) => {
                f64::from(*value) * values::length_scale(unit, &ctx).unwrap_or_default()
            }
            Self::Calculation(text) => math::computed_number(
                &mut Parser::new(text),
                &Kind::Length,
                &ctx,
                f64::NEG_INFINITY,
                f64::INFINITY,
            )
            .ok()
            .flatten()
            .unwrap_or_default(),
        };
        value.clamp(-f64::from(f32::MAX), f64::from(f32::MAX)) as f32
    }
}

/// Canvas forces the computed line-height to normal, but the *specified*
/// component must still be a valid CSS Inline 3 #line-height-property.
pub(super) fn canvas_line_height(value: &str) -> bool {
    value.eq_ignore_ascii_case("normal")
        || [Kind::Number, Kind::LengthPercentage].iter().any(|kind| {
            let mut parser = Parser::new(value);
            math::parse_range(
                &mut parser,
                kind,
                &Context::validation(),
                0,
                0.,
                f64::INFINITY,
            )
            .is_ok()
                && parser.expect_exhausted().is_ok()
        })
}

impl Dom {
    /// HTML #dom-context-2d-font and #dom-context-2d-filter share the
    /// font style source object and its default when no box is rendered.
    pub(crate) fn canvas_font_source_rendered(&self, id: NodeId) -> bool {
        self.tag_name(id) == Some("canvas")
            && self.has_css_context(id)
            && self.generates_principal_box(id)
            && !self.omitted_from_flat_box_tree(id)
    }

    /// HTML #dom-context-2d-font, CSS Values 4 #font-relative-lengths.
    /// The hypothetical inline box inherits from the canvas element.
    /// A relative size therefore reads the element itself (not its
    /// parent), and root-relative units use the node document's root.
    pub(crate) fn canvas_font_metrics(
        &self,
        source: NodeId,
        size: &str,
        weight: &str,
    ) -> Option<(f32, f32)> {
        let view = ComputeView(self);
        let rendered = std::cell::LazyCell::new(|| self.canvas_font_source_rendered(source));
        let parent_weight = if matches!(weight, "lighter" | "bolder") && *rendered {
            self.computed_value_resolved(source, "font-weight")
                .as_deref()
                .and_then(crate::layout2::css_font_weight)
                .unwrap_or(400.)
        } else {
            400.
        };
        let weight = crate::layout2::relative_font_weight(weight, parent_weight)?;
        let size = size.to_ascii_lowercase();
        let basis = || if *rendered { self.font_px(source) } else { 10. };
        let px = match size.as_str() {
            keyword if absolute_size_px(keyword).is_some() => absolute_size_px(keyword)?,
            "larger" => basis() * 1.2,
            "smaller" => basis() / 1.2,
            "math" => basis(),
            _ => {
                // CSS Values 4 #calc-computed-value: percentages of the
                // inherited font size resolve inside the calculation, before
                // range checks. No style or glyph queries for absolute sizes.
                let scale = |unit: &str| {
                    if unit == "%" {
                        return Some(f64::from(basis()) / 100.);
                    }
                    if !matches!(unit, "em" | "ex" | "cap" | "ch" | "ic" | "lh") || *rendered {
                        return None;
                    }
                    let fallback = crate::text::TextStyle {
                        size: 10.,
                        ..Default::default()
                    };
                    Some(f64::from(match unit {
                        "ex" => crate::text::x_height(&fallback),
                        "ch" => crate::text::zero_advance(&fallback),
                        "cap" => crate::text::cap_height(&fallback),
                        "ic" => crate::text::shape("水", &fallback).advance,
                        "lh" => crate::text::first_available_line_height(&fallback),
                        _ => 10.,
                    }))
                };
                let ctx = Context {
                    dom: Some(&view),
                    id: source,
                    inline_unit: Some(&scale),
                    ..Context::validation()
                };
                let mut parser = Parser::new(&size);
                let computed = math::computed_number(
                    &mut parser,
                    &Kind::LengthPercentage,
                    &ctx,
                    0.,
                    f64::INFINITY,
                )
                .ok()??;
                parser.expect_exhausted().ok()?;
                computed as f32
            }
        };
        (px.is_finite() && px >= 0.).then_some((px, weight))
    }
}

pub(super) fn may_have_line_height_units(value: &str) -> bool {
    value
        .as_bytes()
        .windows(2)
        .any(|pair| pair.eq_ignore_ascii_case(b"lh"))
        || value.contains('\\')
}

/// Substitute only dimension tokens, leaving strings, URLs, and identifiers
/// unchanged. Walk nested blocks so a declaration's CSS math keeps its type.
pub(super) fn rewrite_lengths(
    value: &str,
    mut scale: impl FnMut(&str) -> Option<f64>,
) -> Option<String> {
    fn rewrite<'i>(
        p: &mut Parser<'i>,
        scale: &mut impl FnMut(&str) -> Option<f64>,
        out: &mut String,
        changed: &mut bool,
        depth: usize,
    ) -> ParseResult<cssparser::SourcePosition> {
        if depth > MAX_DEPTH {
            return Err(cssparser::ParseError::custom(()));
        }
        let mut start = p.position();
        loop {
            let before = p.position();
            let Ok(token) = p.next_including_whitespace_and_comments() else {
                break;
            };
            match token.clone() {
                Token::Dimension { value, unit, .. } => {
                    let unit = unit.to_ascii_lowercase();
                    if let Some(scale) = scale(&unit) {
                        out.push_str(p.slice(start..before));
                        out.push_str(&math::number(f64::from(value) * scale));
                        out.push_str("px");
                        start = p.position();
                        *changed = true;
                    }
                }
                Token::Function(_)
                | Token::ParenthesisBlock
                | Token::SquareBracketBlock
                | Token::CurlyBracketBlock => {
                    out.push_str(p.slice_from(start));
                    start = p.parse_nested_block(|p| rewrite(p, scale, out, changed, depth + 1))?;
                }
                _ => {}
            }
        }
        out.push_str(p.slice_from(start));
        Ok(p.position())
    }
    let mut parser = Parser::new(value);
    let mut out = String::with_capacity(value.len());
    let mut changed = false;
    rewrite(&mut parser, &mut scale, &mut out, &mut changed, 0).ok()?;
    changed.then_some(out)
}

/// The computed value of a standard property's `<length-percentage>` (CSS
/// Values 4 #calc-computed-value): lengths become absolute px with the
/// element's (or pseudo-element's) font and viewport metrics, percentages
/// stay, and a math function is simplified with that information. A result
/// without a percentage is one numeric value, clamped to `[minimum, ∞]`
/// (#calc-range; NaN censored to zero, #calc-ieee); one with a percentage
/// keeps its sorted calculation (#calc-serialize). `None` when `value` is not
/// one `<length-percentage>` (a keyword, or a token this grammar rejects).
pub(in crate::dom) fn computed_length_percentage<B: StyleBackend + ?Sized>(
    dom: &ComputeView<'_, B>,
    id: NodeId,
    pseudo: Option<PseudoEl>,
    value: &str,
    minimum: f64,
) -> Option<String> {
    let ctx = Context {
        dom: Some(dom),
        id,
        pseudo,
        base: None,
        property: None,
        ..Context::validation()
    };
    let mut parser = Parser::new(value);
    let computed = math::parse_range(
        &mut parser,
        &Kind::LengthPercentage,
        &ctx,
        0,
        minimum,
        f64::INFINITY,
    )
    .ok()?;
    parser.expect_exhausted().ok()?;
    Some(computed)
}

impl Dom {
    /// SVG 2 #InterfaceSVGLength. The JS binding handles ordinary scalars
    /// directly. Use the CSS token stream for escaped units, comments and
    /// functions. None in the numeric slot denotes a non-scalar length.
    pub(crate) fn svg_parse_length(text: &str) -> Option<(Option<f64>, String)> {
        let mut p = Parser::new(text);
        let scalar = match p.next().ok()? {
            Token::Number { value, .. } if value.is_finite() => {
                (Some(f64::from(*value)), String::new())
            }
            Token::Dimension { unit, value, .. } if value.is_finite() => {
                let unit = values::length_unit(&unit.to_ascii_lowercase())?;
                (
                    Some(f64::from(*value)),
                    if unit == "q" { "Q" } else { unit }.into(),
                )
            }
            Token::Percentage { unit_value, .. } if unit_value.is_finite() => {
                (Some(f64::from(*unit_value) * 100.), String::from("%"))
            }
            Token::Function(_) => {
                let css = math::specified_math(text, &Kind::LengthPercentage)
                    .or_else(|| math::specified_math(text, &Kind::Number))?;
                return Some((None, css));
            }
            _ => return None,
        };
        p.expect_exhausted().ok()?;
        Some(scalar)
    }

    /// SVG 2 #TextElementXAttribute and #TextElementDXAttribute use
    /// [[ <length-percentage> | <number> ]+]#. Consume CSS components
    /// so neither a function's commas nor an escape terminator splits it.
    /// The caller validates each component with the single-value grammar.
    pub(crate) fn svg_length_components(text: &str) -> Option<Vec<&str>> {
        let mut p = Parser::new(text);
        let mut parts = Vec::new();
        while !p.is_exhausted() {
            p.skip_whitespace();
            let start = p.position();
            match p.next().ok()? {
                Token::Number { .. } | Token::Dimension { .. } | Token::Percentage { .. } => {}
                // Advances past the entire balanced block without recursing.
                Token::Function(_) => p.skip_whitespace(),
                _ => return None,
            }
            parts.push(p.slice_from(start));
            if p.try_parse(|p| p.expect_comma()).is_ok() && p.is_exhausted() {
                return None;
            }
        }
        Some(parts)
    }

    /// Resolve a CSS unit or a previously parsed math function for
    /// SVGLength.value. A detached value uses the initial font, and the
    /// caller supplies its percentage basis of 100. Keep the viewport
    /// percentage units separate from SVG's current user coordinate space.
    pub(crate) fn svg_length_value(
        &self,
        id: Option<NodeId>,
        text: &str,
        basis: f64,
    ) -> Option<f64> {
        let view = ComputeView(self);
        let viewport = id.map_or_else(|| self.viewport_px(), |id| self.document_viewport(id));
        let initial = |unit: &str| initial_unit_scale(unit, viewport);
        let ctx = Context {
            dom: id.map(|_| &view as &dyn Host),
            id: id.unwrap_or(0),
            inline_unit: if id.is_none() { Some(&initial) } else { None },
            ..Context::validation()
        };
        if !text.contains('(') {
            return values::length_scale(text, &ctx);
        }
        let mut p = Parser::new(text);
        let Ok(computed) = math::parse(&mut p, &Kind::LengthPercentage, &ctx, 0) else {
            let mut p = Parser::new(text);
            let n = math::computed_number(
                &mut p,
                &Kind::Number,
                &ctx,
                f64::NEG_INFINITY,
                f64::INFINITY,
            )
            .ok()??;
            p.expect_exhausted().ok()?;
            return Some(n);
        };
        p.expect_exhausted().ok()?;
        if let Some(px) = computed.strip_suffix("px").and_then(|n| n.parse().ok()) {
            return Some(px);
        }
        if let Some(percent) = computed
            .strip_suffix('%')
            .and_then(|n| n.parse::<f64>().ok())
        {
            return Some(percent / 100. * basis);
        }
        // After the CSS math pass only absolute units and percentages
        // remain. Resolve the latter against the correct SVG axis.
        let units = crate::layout2::Units {
            zoom: 1.,
            fs: 16.,
            root: 16.,
            ch: 8.,
        };
        let vp = crate::layout2::value::Vp {
            w: viewport.0,
            h: viewport.1,
        };
        crate::layout2::value::Len::parse(&computed, units, vp)?
            .resolve(Some(basis as f32))
            .filter(|n| n.is_finite())
            .map(f64::from)
    }
}

/// CSS Transforms 1 #transform-property. Compute lengths and numbers
/// without replacing the computed list with its resolved matrix.
pub(in crate::dom) fn computed_transform(
    dom: &ComputeView<'_, Dom>,
    id: NodeId,
    value: &str,
) -> Option<String> {
    if value == "none" {
        return None;
    }
    let ctx = Context {
        dom: Some(dom),
        id,
        property: Some("transform"),
        ..Context::validation()
    };
    let mut p = Parser::new(value);
    let text = values::parse(&mut p, &Kind::TransformList, &ctx, 0).ok()?;
    p.expect_exhausted().ok()?;
    Some(text)
}

/// CSS Color 4 #resolving-color-values for CSSOM: sRGB-family colors as
/// `rgb()`/`rgba()`, other spaces in their own notation. `None` for
/// `currentcolor`, system colors and non-colors, which the caller resolves.
pub(crate) fn resolved_color(text: &str) -> Option<String> {
    let text = text.trim();
    if text.eq_ignore_ascii_case("currentcolor") || system_color(text) {
        return None;
    }
    values::computed_color(text)
}

fn system_color(text: &str) -> bool {
    matches!(
        text.to_ascii_lowercase().as_str(),
        "canvas"
            | "canvastext"
            | "field"
            | "fieldtext"
            | "buttonface"
            | "buttontext"
            | "buttonborder"
            | "linktext"
            | "visitedtext"
            | "activetext"
            | "graytext"
            | "highlight"
            | "highlighttext"
            | "selecteditem"
            | "selecteditemtext"
            | "mark"
            | "marktext"
            | "accentcolor"
            | "accentcolortext"
    )
}

pub(super) fn ident(text: &str) -> Option<String> {
    let mut parser = Parser::new(text);
    let name = parser.expect_ident_cloned().ok()?.to_string();
    parser.expect_exhausted().ok()?;
    Some(name)
}

pub(crate) fn custom_ident(name: &str) -> bool {
    wide_keyword(name).is_none()
        && !matches!(
            name.to_ascii_lowercase().as_str(),
            "default" | "revert-rule"
        )
}

pub(super) fn identifier_text(name: &str) -> String {
    let mut out = String::new();
    identifier_text_into(name, &mut out);
    out
}

/// CSSOM #serialize-an-identifier, appended to `out`.
pub(super) fn identifier_text_into(name: &str, out: &mut String) {
    cssparser::serialize_identifier(name, out).unwrap();
}

pub(super) fn string_text(value: &str) -> String {
    let mut out = String::new();
    cssparser::serialize_string(value, &mut out).unwrap();
    out
}

impl Syntax {
    pub fn parse(text: &str) -> Option<Self> {
        let whitespace = |c| matches!(c, ' ' | '\t' | '\n' | '\r' | '\u{c}');
        let mut rest = text.trim_matches(whitespace);
        if rest == "*" {
            return Some(Self::Universal);
        }
        let mut components = Vec::new();
        loop {
            rest = rest.trim_start_matches(whitespace);
            let (kind, consumed) = if rest.starts_with('<') {
                let end = rest.find('>')? + 1;
                (Kind::data_type(&rest[..end])?, end)
            } else {
                let mut parser = Parser::new(rest);
                // Syntax strings are code-point grammars: comments are not
                // whitespace and must not silently disappear here.
                let Token::Ident(name) = parser.next_including_whitespace_and_comments().ok()?
                else {
                    return None;
                };
                let name = name.to_string();
                if !custom_ident(&name) {
                    return None;
                }
                (Kind::Ident(name), parser.position().byte_index())
            };
            rest = &rest[consumed..];
            let multiplier = if kind != Kind::TransformList && rest.starts_with(['+', '#']) {
                let multiplier = rest.chars().next();
                rest = &rest[1..];
                multiplier
            } else {
                None
            };
            components.push(Component { kind, multiplier });
            if components.len() > MAX_COMPONENTS {
                return None;
            }
            rest = rest.trim_start_matches(whitespace);
            if rest.is_empty() {
                return Some(Self::Alternatives(components));
            }
            rest = rest.strip_prefix('|')?;
        }
    }

    pub fn compute(&self, text: &str, context: &Context<'_>) -> Option<CustomValue> {
        if !valid_tokens(text)
            || ident(text)
                .as_deref()
                .is_some_and(|s| wide_keyword(s).is_some())
        {
            return None;
        }
        match self {
            Self::Universal => {
                if context.independent && has_substitution(text) {
                    return None;
                }
                Some(CustomValue::tokens(text.to_owned()))
            }
            Self::Alternatives(components) => components.iter().find_map(|component| {
                let parts = component.computed_parts(text, context)?;
                let separator = if component.multiplier == Some('#') {
                    ", "
                } else {
                    " "
                };
                Some(CustomValue {
                    text: parts.join(separator),
                    color: component.kind == Kind::Color,
                })
            }),
        }
    }
}

impl Component {
    fn computed_parts(&self, text: &str, context: &Context<'_>) -> Option<Vec<String>> {
        let mut parser = Parser::new(text);
        let mut parts = Vec::new();
        loop {
            if parts.len() >= MAX_COMPONENTS {
                return None;
            }
            parts.push(values::parse(&mut parser, &self.kind, context, 0).ok()?);
            if self.multiplier.is_none() || parser.is_exhausted() {
                break;
            }
            if self.multiplier == Some('#') {
                parser.expect_comma().ok()?;
            }
        }
        parser.expect_exhausted().ok()?;
        Some(parts)
    }
}

/// CSS Properties and Values API #animation-behavior-of-custom-properties.
/// Preserve component boundaries, including commas inside functions, and
/// the particular grammar alternative that computed the declaration.
pub(super) fn animation_components(
    dom: &Dom,
    target: StyleTarget,
    name: &str,
    text: &str,
) -> Option<(Kind, Option<char>, Vec<String>)> {
    let view = ComputeView(dom);
    let reg = view.property_registration(target.0, name)?;
    let Syntax::Alternatives(choices) = &reg.syntax else {
        return None;
    };
    let context = Context {
        dom: Some(&view),
        id: target.0,
        pseudo: target.1,
        property: None,
        base: view.property_base(target.0),
        ..Context::validation()
    };
    choices.iter().find_map(|component| {
        let parts = component.computed_parts(text, &context)?;
        Some((component.kind.clone(), component.multiplier, parts))
    })
}

/// What computing a registered property's value reads from its element:
/// font, line and viewport metrics for relative lengths (CSS Values 4
/// #relative-lengths) and query containers for container lengths (CSS
/// Conditional 5 #container-lengths), and the used color scheme for
/// system colors and light-dark() (CSS Color 4 and 5).
pub(in crate::dom) trait Host {
    /// The arena's Document.
    fn document(&self) -> NodeId;
    fn style_scope_root_element(&self, id: NodeId) -> Option<NodeId>;
    fn font_px(&self, id: NodeId) -> f32;
    fn pseudo_font_px(&self, id: NodeId, which: PseudoEl) -> f32;
    fn line_height_px(&self, id: NodeId, pseudo: Option<PseudoEl>) -> f32;
    fn metric_font_set(
        &self,
        id: NodeId,
        pseudo: Option<PseudoEl>,
    ) -> Option<Arc<crate::text::FontSet>>;
    fn pseudo_layout_value(&self, id: NodeId, which: PseudoEl, name: &str) -> Option<String>;
    fn computed_value_resolved(&self, id: NodeId, name: &str) -> Option<String>;
    fn color_scheme(&self, id: NodeId, pseudo: Option<PseudoEl>) -> color_scheme::ColorScheme;
    fn style_parent(&self, id: NodeId) -> Option<NodeId>;
    fn child_viewport(&self, id: NodeId) -> Option<NodeId>;
    fn length_viewport(&self, id: NodeId) -> (f32, f32);
    fn device_pixel_ratio(&self) -> f32;
    fn record_container_read(&self, subject: NodeId, container: NodeId, axes: u8, units: bool);
    fn container_size(&self, container: NodeId) -> Option<[f32; 2]>;
}

impl<B: StyleBackend + ?Sized> Host for ComputeView<'_, B> {
    fn document(&self) -> NodeId {
        self.0.document()
    }
    fn style_scope_root_element(&self, id: NodeId) -> Option<NodeId> {
        ComputeView::style_scope_root_element(self, id)
    }
    fn font_px(&self, id: NodeId) -> f32 {
        ComputeView::font_px(self, id)
    }
    fn pseudo_font_px(&self, id: NodeId, which: PseudoEl) -> f32 {
        ComputeView::pseudo_font_px(self, id, which)
    }
    fn line_height_px(&self, id: NodeId, pseudo: Option<PseudoEl>) -> f32 {
        ComputeView::line_height_px(self, id, pseudo)
    }
    fn metric_font_set(
        &self,
        id: NodeId,
        pseudo: Option<PseudoEl>,
    ) -> Option<Arc<crate::text::FontSet>> {
        ComputeView::metric_font_set(self, id, pseudo)
    }
    fn pseudo_layout_value(&self, id: NodeId, which: PseudoEl, name: &str) -> Option<String> {
        ComputeView::pseudo_layout_value(self, id, which, name)
    }
    fn computed_value_resolved(&self, id: NodeId, name: &str) -> Option<String> {
        ComputeView::computed_value_resolved(self, id, name)
    }
    fn color_scheme(&self, id: NodeId, pseudo: Option<PseudoEl>) -> color_scheme::ColorScheme {
        self.color_scheme_for(id, pseudo)
    }
    fn style_parent(&self, id: NodeId) -> Option<NodeId> {
        self.0.style_parent(id)
    }
    fn child_viewport(&self, id: NodeId) -> Option<NodeId> {
        let view = self.style_view();
        let frame = view.frame_owner(id)?;
        view.frame_document(frame)
    }
    // HTML Rendering #the-page and CSS Values 4 #viewport-relative-lengths.
    // Reuse the layout dependency journal, keyed by the nested Document.
    // A non-rendered frame has no content box, hence a zero-size viewport.
    fn length_viewport(&self, id: NodeId) -> (f32, f32) {
        if let Some(document) = self.child_viewport(id) {
            // One edge covers all readers of this viewport, including
            // siblings that borrowed a shared, already computed style.
            self.0.record_container_read(document, document, 3, true);
            let [w, h] = self.0.container_size(document).unwrap_or([0., 0.]);
            return (w, h);
        }
        self.0.viewport_px()
    }
    fn device_pixel_ratio(&self) -> f32 {
        self.0.device_pixel_ratio()
    }
    fn record_container_read(&self, subject: NodeId, container: NodeId, axes: u8, units: bool) {
        self.0
            .record_container_read(subject, container, axes, units)
    }
    fn container_size(&self, container: NodeId) -> Option<[f32; 2]> {
        self.0.container_size(container)
    }
}

type UnitScale<'a> = &'a dyn Fn(&str) -> Option<f64>;

pub(super) struct Context<'a> {
    pub dom: Option<&'a dyn Host>,
    pub id: NodeId,
    pub pseudo: Option<PseudoEl>,
    pub base: Option<&'a url::Url>,
    /// The property consuming the units. Registered custom properties
    /// compute independently from any later use in another declaration.
    pub property: Option<&'a str>,
    /// A hypothetical inline box (e.g. canvas text) can have its own
    /// font metrics and a percentage basis known at computed-value time.
    /// Unhandled units use the element and its document as usual.
    pub inline_unit: Option<UnitScale<'a>>,
    /// Serialize a specified length expression before the font,
    /// viewport and query container are known (CSS Values 4 §10).
    pub preserve_relative_lengths: bool,
    pub independent: bool,
}

impl Context<'_> {
    fn validation() -> Self {
        Self {
            dom: None,
            // Without a Document no node is named.
            id: 0,
            pseudo: None,
            base: None,
            property: None,
            inline_unit: None,
            preserve_relative_lengths: false,
            independent: false,
        }
    }
    fn independent() -> Self {
        Self {
            independent: true,
            ..Self::validation()
        }
    }
}

/// Reuse CSS Values' typed math evaluator for transform numbers and angles.
/// Percentage scale values are numbers divided by 100 (Transforms 2
/// #individual-transforms), and a scale calculation may hold a percentage
/// that resolves against a number (`scale(sign(10%))`). Length percentages
/// keep their used-value basis in layout's retained length expressions
/// instead of being flattened here.
pub(super) fn transform_number(text: &str, angle: bool, percentage: bool) -> Option<f32> {
    if angle && text.trim() == "0" {
        return Some(0.);
    }
    let parse = |kind: Kind| {
        let mut parser = Parser::new(text);
        let (min, max) = (f64::NEG_INFINITY, f64::INFINITY);
        let value = math::computed_number(&mut parser, &kind, &Context::validation(), min, max)
            .ok()
            .flatten()?;
        parser.expect_exhausted().ok()?;
        Some(value as f32).filter(|n| n.is_finite())
    };
    if angle {
        parse(Kind::Angle)
    } else if percentage {
        parse(Kind::NumberPercentage).or_else(|| parse(Kind::Percentage).map(|n| n / 100.))
    } else {
        parse(Kind::Number)
    }
}

/// CSS Transforms 1 #transform-property for a value holding a math function:
/// `none` or a <transform-list> whose functions' arguments type check
/// (Transforms 2 #transform-functions), so `rotate(sin(1deg))`, a number
/// where an angle belongs, is invalid. Layout parses the remaining values.
pub(super) fn valid_transform(text: &str) -> bool {
    if !numeric::has_math_function(text) {
        return true;
    }
    let mut parser = Parser::new(text);
    values::parse(&mut parser, &Kind::TransformList, &Context::validation(), 0).is_ok()
        && parser.expect_exhausted().is_ok()
}

/// Scan component values with the CSS Syntax tokenizer. Strings, escaped
/// identifiers, URL tokens and nested blocks must not be searched as raw text.
pub(super) fn valid_tokens(text: &str) -> bool {
    scan_value_tokens::<false>(&mut Parser::new(text), 0).is_ok()
}

/// CSS Values 5 #component-function-commas and CSS Env 1 #env-function.
/// Check the argument syntax before deferring the containing property's grammar
/// to computed-value time. Unused fallbacks do not create dependency edges.
pub(super) fn valid_substitutions(text: &str) -> bool {
    scan_value_tokens::<true>(&mut Parser::new(text), 0).is_ok()
}

fn scan_value_tokens<'i, const CHECK_VAR_ARGUMENTS: bool>(
    parser: &mut Parser<'i>,
    depth: usize,
) -> ParseResult<()> {
    if depth > MAX_DEPTH {
        return Err(cssparser::ParseError::custom(()));
    }
    while !parser.is_exhausted() {
        let token = parser.next()?.clone();
        if token.is_parse_error()
            || depth == 0 && matches!(token, Token::Semicolon | Token::Delim('!'))
        {
            return Err(cssparser::ParseError::custom(()));
        }
        scan_component_contents::<CHECK_VAR_ARGUMENTS>(parser, &token, depth + 1)?;
    }
    Ok(())
}

fn scan_component_contents<'i, const CHECK_VAR_ARGUMENTS: bool>(
    parser: &mut Parser<'i>,
    token: &Token<'i>,
    depth: usize,
) -> ParseResult<()> {
    match token {
        Token::Function(name) if CHECK_VAR_ARGUMENTS && name.eq_ignore_ascii_case("var") => {
            parser.parse_nested_block(|p| scan_var_arguments(p, depth))
        }
        Token::Function(name) if CHECK_VAR_ARGUMENTS && name.eq_ignore_ascii_case("env") => parser
            .parse_nested_block(|p| {
                env_argument::<true>(p, depth)?;
                if !p.is_exhausted() {
                    p.expect_comma()?;
                    scan_value_tokens::<true>(p, depth)?;
                }
                Ok(())
            }),
        Token::Function(_)
        | Token::ParenthesisBlock
        | Token::CurlyBracketBlock
        | Token::SquareBracketBlock => {
            parser.parse_nested_block(|p| scan_value_tokens::<CHECK_VAR_ARGUMENTS>(p, depth))
        }
        _ => Ok(()),
    }
}

/// CSS Env 1 #env-function and CSS Values 5 #early-resolution. Separate the
/// argument's component values before substituting any of its references.
fn env_argument<'i, const CHECK_ARGUMENTS: bool>(
    parser: &mut Parser<'i>,
    depth: usize,
) -> ParseResult<&'i str> {
    parser.parse_until_before(Delimiter::Comma, |p| {
        if p.is_exhausted() {
            return Err(cssparser::ParseError::custom(()));
        }
        let start = p.position();
        scan_value_tokens::<CHECK_ARGUMENTS>(p, depth)?;
        Ok(p.slice_from(start))
    })
}

fn scan_var_arguments<'i>(parser: &mut Parser<'i>, depth: usize) -> ParseResult<()> {
    if depth > MAX_DEPTH {
        return Err(cssparser::ParseError::custom(()));
    }
    parser.parse_until_before(Delimiter::Comma, |p| {
        let mut components = 0;
        let mut has_curly = false;
        let mut has_spread = false;
        let mut consecutive_dots = 0;
        let mut last_end = p.position().byte_index();
        while !p.is_exhausted() {
            p.skip_whitespace();
            if p.position().byte_index() != last_end {
                consecutive_dots = 0;
            }
            let token = p.next()?.clone();
            last_end = p.position().byte_index();
            if token.is_parse_error() || matches!(token, Token::Semicolon | Token::Delim('!')) {
                return Err(cssparser::ParseError::custom(()));
            }
            if matches!(token, Token::Delim('.')) {
                consecutive_dots += 1;
            } else {
                has_spread |= consecutive_dots >= 3 && matches!(token, Token::Function(_));
                consecutive_dots = 0;
            }
            if matches!(token, Token::CurlyBracketBlock) {
                has_curly = true;
                p.parse_nested_block(|wrapped| {
                    if components == 0 && wrapped.is_exhausted() {
                        return Err(cssparser::ParseError::custom(()));
                    }
                    scan_value_tokens::<true>(wrapped, depth + 1)
                })?;
            } else {
                scan_component_contents::<true>(p, &token, depth + 1)?;
            }
            components += 1;
        }
        // The required name argument is either a nonempty sequence without
        // outer braces or a single nonempty brace wrapper. Early substitution
        // can change the component sequence and must wait for computation.
        if components == 0 || has_curly && components != 1 && !has_spread {
            return Err(cssparser::ParseError::custom(()));
        }
        Ok(())
    })?;
    if !parser.is_exhausted() {
        parser.expect_comma()?;
        // The legacy fallback may be empty or include more commas and blocks.
        // Check nested var() syntax here without resolving any references.
        scan_value_tokens::<true>(parser, depth)?;
    }
    Ok(())
}

fn has_substitution(text: &str) -> bool {
    fn scan<'i>(p: &mut Parser<'i>, depth: usize) -> ParseResult<bool> {
        if depth > MAX_DEPTH {
            return Ok(true);
        }
        let mut found = false;
        while !p.is_exhausted() {
            let token = p.next()?.clone();
            if let Token::Function(name) = &token {
                found |= matches!(
                    name.to_ascii_lowercase().as_str(),
                    "var" | "env" | "attr" | "inherit" | "random" | "random-item"
                );
            }
            if matches!(
                token,
                Token::Function(_)
                    | Token::ParenthesisBlock
                    | Token::CurlyBracketBlock
                    | Token::SquareBracketBlock
            ) {
                found |= p.parse_nested_block(|p| scan(p, depth + 1))?;
            }
        }
        Ok(found)
    }
    scan(&mut Parser::new(text), 0).unwrap_or(true)
}

pub(super) struct PropertyRule {
    pub names: Vec<String>,
    pub registration: Registration,
}

impl PropertyRule {
    pub fn parse(prelude: &str, body: &str) -> Option<Self> {
        let mut p = Parser::new(prelude);
        let names = p
            .parse_comma_separated(|p| {
                let name = p.expect_ident_cloned()?.to_string();
                if name.starts_with("--") && name != "--" {
                    Ok(name)
                } else {
                    Err(cssparser::ParseError::<()>::custom(()))
                }
            })
            .ok()?;
        p.expect_exhausted().ok()?;
        let mut syntax_text = String::from("*");
        let mut syntax = Syntax::Universal;
        let mut inherits = true;
        let mut initial_candidates = Vec::new();
        for declaration in split_top_level(body, ';') {
            let Some((name, value)) = declaration.split_once(':') else {
                continue;
            };
            let Some(name) = ident(name) else {
                continue;
            };
            let value = value.trim();
            if !valid_tokens(value) {
                continue;
            }
            match name.to_ascii_lowercase().as_str() {
                "syntax" => {
                    let mut p = Parser::new(value);
                    if let Ok(value) = p.expect_string_cloned()
                        && p.expect_exhausted().is_ok()
                        && let Some(parsed) = Syntax::parse(&value)
                    {
                        syntax_text = value.to_string();
                        syntax = parsed;
                    }
                }
                "inherits" => match ident(value).map(|v| v.to_ascii_lowercase()).as_deref() {
                    Some("true") => inherits = true,
                    Some("false") => inherits = false,
                    _ => {}
                },
                "initial-value" => initial_candidates.push(value),
                _ => {}
            }
        }
        // Invalid descriptors are ignored, including a later invalid value.
        // The descriptor's original token stream remains observable in CSSOM;
        // only values used by elements are converted to computed values.
        let initial = initial_candidates
            .into_iter()
            .rev()
            .find(|value| syntax.compute(value, &Context::independent()).is_some())
            .map(str::to_owned);
        Some(Self {
            names,
            registration: Registration {
                syntax_text,
                syntax,
                inherits,
                initial,
                base: None,
            },
        })
    }

    pub fn json(&self) -> serde_json::Value {
        serde_json::json!({ "t": "property", "name": self.names.join(", "), "names": self.names,
            "syntax": self.registration.syntax_text, "inherits": self.registration.inherits,
            "initialValue": self.registration.initial })
    }
}

impl Registration {
    pub fn retained_bytes(&self) -> usize {
        self.syntax_text.capacity()
            + self.initial.as_ref().map_or(0, String::capacity)
            + self.base.as_ref().map_or(0, |v| v.as_str().len())
            + match &self.syntax {
                Syntax::Universal => 0,
                Syntax::Alternatives(v) => {
                    v.capacity() * std::mem::size_of::<Component>()
                        + v.iter()
                            .map(|c| {
                                if let Kind::Ident(v) = &c.kind {
                                    v.capacity()
                                } else {
                                    0
                                }
                            })
                            .sum::<usize>()
                }
            }
    }
}

#[cfg(test)]
mod tests;
