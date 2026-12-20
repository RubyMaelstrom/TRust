//! Computed values for the component types permitted by a registration.
//! CSS Values 4, CSS Color 4 #resolving-color-values, CSS Images 3's computed
//! <image>, and CSS Transforms 1/2's transform-function grammars.
use super::*;
use crate::dom::color_scheme::{self, ColorScheme};

pub(super) fn parse<'i>(
    p: &mut Parser<'i>,
    kind: &Kind,
    ctx: &Context<'_>,
    depth: usize,
) -> ParseResult<String> {
    if depth > MAX_DEPTH {
        return Err(cssparser::ParseError::custom(()));
    }
    match kind {
        Kind::Length
        | Kind::LengthPercentage
        | Kind::Number
        | Kind::Integer
        | Kind::Percentage
        | Kind::Angle
        | Kind::AnglePercentage
        | Kind::Time
        | Kind::Resolution
        | Kind::Flex
        | Kind::NumberPercentage => math::parse(p, kind, ctx, depth),
        Kind::String => Ok(string_text(&p.expect_string_cloned()?)),
        Kind::CustomIdent | Kind::Ident(_) => {
            let name = p.expect_ident_cloned()?.to_string();
            if !custom_ident(&name) || matches!(kind,Kind::Ident(expected) if expected != &name) {
                return Err(cssparser::ParseError::custom(()));
            }
            Ok(identifier_text(&name))
        }
        Kind::Url => parse_url(p, ctx),
        Kind::Color => parse_color(p, ctx, depth),
        Kind::Image => parse_image(p, ctx, depth),
        Kind::TransformFunction => parse_transform(p, ctx, depth),
        Kind::TransformList => {
            let mut values = vec![parse_transform(p, ctx, depth)?];
            while !p.is_exhausted() {
                if values.len() > MAX_COMPONENTS {
                    return Err(cssparser::ParseError::custom(()));
                }
                match p.try_parse(|p| parse_transform(p, ctx, depth)) {
                    Ok(value) => values.push(value),
                    Err(_) => break,
                }
            }
            Ok(values.join(" "))
        }
    }
}

/// CSS Values 4 §6, CSS Conditional 5 #container-lengths. Used for
/// specified lengths which must retain their units through serialization.
pub(super) fn length_unit(unit: &str) -> Option<&'static str> {
    const UNITS: &[&str] = &[
        "px", "cm", "mm", "q", "in", "pt", "pc", "em", "rem", "ex", "rex", "ch", "rch", "cap",
        "rcap", "ic", "ric", "lh", "rlh", "vw", "vh", "vi", "vb", "vmin", "vmax", "svw", "svh",
        "svi", "svb", "svmin", "svmax", "lvw", "lvh", "lvi", "lvb", "lvmin", "lvmax", "dvw", "dvh",
        "dvi", "dvb", "dvmin", "dvmax", "cqw", "cqh", "cqi", "cqb", "cqmin", "cqmax",
    ];
    UNITS.iter().copied().find(|u| *u == unit)
}

pub(super) fn absolute_scale(unit: &str) -> Option<f64> {
    match unit {
        "px" => Some(1.),
        "in" => Some(96.),
        "cm" => Some(96. / 2.54),
        "mm" => Some(96. / 25.4),
        "q" => Some(96. / 101.6),
        "pt" => Some(96. / 72.),
        "pc" => Some(16.),
        _ => None,
    }
}

pub(super) fn length_scale(unit: &str, ctx: &Context<'_>) -> Option<f64> {
    if let Some(scale) = absolute_scale(unit) {
        return Some(scale);
    }
    if let Some(scale) = ctx.inline_unit.and_then(|resolve| resolve(unit)) {
        return Some(scale);
    }
    let font = matches!(
        unit,
        "em" | "rem" | "ex" | "rex" | "cap" | "rcap" | "ch" | "rch" | "ic" | "ric" | "lh" | "rlh"
    );
    let container = matches!(unit, "cqw" | "cqh" | "cqi" | "cqb" | "cqmin" | "cqmax");
    if ctx.independent && (font || container) {
        return None;
    }
    if font {
        let Some(dom) = ctx.dom else {
            return Some(match unit {
                "ch" | "rch" | "ex" | "rex" => 8.,
                "lh" | "rlh" => 19.2,
                _ => 16.,
            });
        };
        let root_relative = unit.starts_with('r');
        let local_unit = unit.strip_prefix('r').unwrap_or(unit);
        let basis = font_relative_basis(dom, ctx, root_relative, local_unit == "lh");
        if local_unit == "lh" {
            return Some(f64::from(basis.map_or_else(
                crate::text::initial_normal_line_height,
                |(id, pseudo)| dom.line_height_px(id, pseudo),
            )));
        }
        let size = basis.map_or(FONT_SIZE_INITIAL, |(id, pseudo)| {
            pseudo.map_or_else(|| dom.font_px(id), |which| dom.pseudo_font_px(id, which))
        });
        let style = || {
            basis.map_or_else(crate::text::TextStyle::default, |(id, pseudo)| {
                text_style(dom, id, pseudo, size)
            })
        };
        let n = match local_unit {
            "em" => size,
            "ch" => crate::text::zero_advance(&style()),
            "ic" => crate::text::shape("水", &style()).advance,
            // CSS Values 4 #font-relative-lengths. Use the selected
            // face, including variations, before falling back to half an em.
            "ex" => crate::text::x_height(&style()),
            "cap" => crate::text::cap_height(&style()),
            _ => return None,
        };
        return Some(f64::from(n));
    }
    let (w, h) = ctx.dom.map_or((1000., 800.), |d| d.length_viewport(ctx.id));
    let vertical_at = |id| {
        ctx.dom.is_some_and(|dom| {
            dom.computed_value_resolved(id, "writing-mode")
                .is_some_and(|value| value.starts_with("vertical") || value.starts_with("sideways"))
        })
    };
    let root = ctx.dom.map(|dom| {
        dom.style_scope_root_element(ctx.id)
            .unwrap_or(dom.document())
    });
    let viewport_unit = unit
        .strip_prefix(['s', 'l', 'd'])
        .filter(|_| unit.len() >= 3)
        .unwrap_or(unit);
    let viewport = match viewport_unit {
        "vw" => Some(w),
        "vh" => Some(h),
        "vi" => Some(if root.is_some_and(vertical_at) { h } else { w }),
        "vb" => Some(if root.is_some_and(vertical_at) { w } else { h }),
        "vmin" => Some(w.min(h)),
        "vmax" => Some(w.max(h)),
        _ => None,
    };
    if let Some(size) = viewport {
        return Some(f64::from(size) / 100.);
    }
    if !container {
        return None;
    }
    // Each physical/logical axis independently selects its nearest eligible
    // query container (CSS Conditional 5 #container-lengths). For a
    // pseudo-element the originating element is also a candidate
    // (#container-queries).
    let resolve = |axis: usize| {
        if let Some(dom) = ctx.dom {
            let mut current = if ctx.pseudo.is_some() {
                Some(ctx.id)
            } else {
                dom.style_parent(ctx.id)
            };
            while let Some(node) = current {
                let kind = dom
                    .computed_value_resolved(node, "container-type")
                    .unwrap_or_default();
                let vertical = vertical_at(node);
                let physical = match axis {
                    0 | 1 => axis,
                    2 => usize::from(vertical),
                    _ => usize::from(!vertical),
                };
                let eligible = kind.split_ascii_whitespace().any(|part| {
                    part == "size" || part == "inline-size" && physical == usize::from(vertical)
                });
                if eligible {
                    dom.record_container_read(ctx.id, node, 1 << physical, true);
                }
                if eligible && let Some(size) = dom.container_size(node) {
                    return size[physical];
                }
                current = dom.style_parent(node);
            }
        }
        match axis {
            0 => w,
            1 => h,
            2 => {
                if root.is_some_and(vertical_at) {
                    h
                } else {
                    w
                }
            }
            _ => {
                if root.is_some_and(vertical_at) {
                    w
                } else {
                    h
                }
            }
        }
    };
    Some(
        f64::from(match unit {
            "cqw" => resolve(0),
            "cqh" => resolve(1),
            "cqi" => resolve(2),
            "cqb" => resolve(3),
            "cqmin" => resolve(2).min(resolve(3)),
            _ => resolve(2).max(resolve(3)),
        }) / 100.,
    )
}

fn font_relative_basis(
    dom: &dyn Host,
    ctx: &Context<'_>,
    root_relative: bool,
    line_height_unit: bool,
) -> Option<(NodeId, Option<PseudoEl>)> {
    let basis = if root_relative {
        dom.style_scope_root_element(ctx.id)
            .map(|root| (root, None))
    } else {
        Some((ctx.id, ctx.pseudo))
    };
    let parent_basis = ctx.property.is_some_and(|property| {
        matches!(property, "math-style" | "math-depth")
            || property.starts_with("font-")
            || line_height_unit && property == "line-height"
    });
    // CSS Values 4 #font-relative-lengths: use the parent's metrics only
    // when the property is on the same element to which the unit refers.
    // For a root self-reference (or no root), use initial font metrics.
    basis.and_then(|(id, pseudo)| {
        if parent_basis && (id, pseudo) == (ctx.id, ctx.pseudo) {
            match pseudo {
                Some(which) => Some((id, which.style_parent())),
                None => dom.style_parent(id).map(|parent| (parent, None)),
            }
        } else {
            Some((id, pseudo))
        }
    })
}

fn text_style(
    dom: &dyn Host,
    id: NodeId,
    pseudo: Option<PseudoEl>,
    size: f32,
) -> crate::text::TextStyle {
    let read = |name: &str| match pseudo {
        Some(which) => dom.pseudo_layout_value(id, which, name),
        None => dom.computed_value_resolved(id, name),
    };
    crate::text::TextStyle {
        family: read("font-family").unwrap_or_else(|| "sans-serif".into()),
        font_set: dom.metric_font_set(id, pseudo),
        size,
        weight: read("font-weight")
            .as_deref()
            .and_then(crate::layout2::css_font_weight)
            .unwrap_or(400.),
        italic: read("font-style")
            .as_deref()
            .is_some_and(crate::layout2::css_is_italic),
        typography: crate::text::FontTypography::from_computed(read).map(Arc::new),
        ..Default::default()
    }
}

fn parse_url<'i>(p: &mut Parser<'i>, ctx: &Context<'_>) -> ParseResult<String> {
    let (name, url, modifiers) = match p.next()?.clone() {
        Token::UnquotedUrl(value) => ("url".to_string(), value.to_string(), String::new()),
        Token::Function(name)
            if name.eq_ignore_ascii_case("url") || name.eq_ignore_ascii_case("src") =>
        {
            p.parse_nested_block(|p| {
                let value = p.expect_string_cloned()?.to_string();
                let start = p.position();
                while !p.is_exhausted() {
                    match p.next()? {
                        Token::Ident(_) => {}
                        Token::Function(_) => {
                            p.parse_nested_block(|p| p.expect_no_error_token().map_err(Into::into))?
                        }
                        _ => return Err(cssparser::ParseError::custom(())),
                    }
                }
                Ok((
                    name.to_ascii_lowercase(),
                    value,
                    p.slice_from(start).trim().to_string(),
                ))
            })?
        }
        _ => return Err(cssparser::ParseError::custom(())),
    };
    // CSS Values 4 #local-urls / #url-empty: preserve fragment-only URLs and
    // empty references, including their observable computed serialization.
    let resolved = ctx
        .base
        .filter(|_| !url.is_empty() && !url.starts_with('#'))
        .and_then(|base| base.join(&url).ok())
        .map(|url| url.to_string())
        .unwrap_or(url);
    Ok(format!(
        "{name}({}{})",
        string_text(&resolved),
        if modifiers.is_empty() {
            String::new()
        } else {
            format!(" {modifiers}")
        }
    ))
}

/// Consume exactly one component value, retaining its source for parsers that
/// already implement the associated CSS type (notably the color library).
fn component_text<'i>(p: &mut Parser<'i>) -> ParseResult<String> {
    p.skip_whitespace();
    let start = p.position();
    let token = p.next()?.clone();
    if token.is_parse_error() {
        return Err(cssparser::ParseError::custom(()));
    }
    if matches!(
        token,
        Token::Function(_)
            | Token::ParenthesisBlock
            | Token::CurlyBracketBlock
            | Token::SquareBracketBlock
    ) {
        p.parse_nested_block(|p| p.expect_no_error_token().map_err(Into::into))?;
    }
    Ok(p.slice_from(start).to_string())
}

/// CSS Color 4 #parse-a-css-color-value. Use the ordinary CSS
/// computation machinery for contextual colors, math, relative colors,
/// and EOF-terminated functions. Color contexts never accept a second
/// component value after the color.
pub(crate) fn canvas_color(text: &str, element: Option<(&Dom, NodeId)>) -> Option<String> {
    let mut parser = Parser::new(text);
    let token = component_text(&mut parser).ok()?;
    if !parser.is_exhausted() {
        return None;
    }
    let view = element.map(|(dom, _)| ComputeView(dom));
    let ctx = Context {
        dom: view.as_ref().map(|v| v as &dyn Host),
        id: element.map_or(0, |(_, id)| id),
        ..Context::validation()
    };
    compute_color(&token, &ctx, 0, ColorNotation::Cssom).ok()
}

pub(super) fn computed_color(text: &str) -> Option<String> {
    canonical_color(text, ColorNotation::Cssom)
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum ColorNotation {
    Cssom,
    Precise,
}

fn canonical_color(text: &str, notation: ColorNotation) -> Option<String> {
    let decoded = ident(text).map(|name| {
        // CSS Color 4 #named-colors accepts every grey/gray spelling.
        // The conversion library's named table lists the gray forms.
        if name
            .get(name.len().saturating_sub(4)..)
            .is_some_and(|s| s.eq_ignore_ascii_case("grey"))
        {
            let mut name = name;
            name.truncate(name.len() - 4);
            name.push_str("gray");
            name
        } else {
            name
        }
    });
    let text = decoded.as_deref().unwrap_or(text);
    // CSS Color 5 #resolving-rcs: a relative color computes to its absolute color.
    if let Some(resolved) = crate::relative_color::resolve(text) {
        return canonical_color(&resolved?, notation);
    }
    if text.eq_ignore_ascii_case("currentcolor") {
        return Some("currentcolor".into());
    }
    // CSS Color 4 #css-system-colors: the UA color TRust paints (see
    // `color_scheme::system_color`). Without an element this is the light
    // scheme's; an element's computed value carries its own scheme's.
    let system = super::super::color_scheme::system_color(
        text,
        super::super::color_scheme::ColorScheme::Light,
    );
    if let Some(color) = system {
        return canonical_color(color, notation);
    }
    if !valid_legacy_color(text) {
        return None;
    }
    let color = color::parse_color(text).ok()?;
    use color::ColorSpaceTag as Space;
    if !color.flags.missing().is_empty() {
        return modern_color(color, notation);
    }
    let legacy = !text.trim_start().to_ascii_lowercase().starts_with("color(")
        && matches!(color.cs, Space::Srgb | Space::Hsl | Space::Hwb);
    if legacy && notation == ColorNotation::Cssom {
        // CSS Color 4 #serializing-sRGB-values, as browsers store them:
        // 8-bit channels, and the shortest alpha that round-trips its byte.
        let color = color.convert(Space::Srgb);
        let [r, g, b, a] = color.components;
        let channels = [r, g, b].map(|v| ((v.clamp(0., 1.) * 255.).round() as u8).to_string());
        let rgb = channels.join(", ");
        let alpha = (a.clamp(0., 1.) * 255.).round();
        return Some(if alpha >= 255. {
            format!("rgb({rgb})")
        } else {
            let two = (alpha / 255. * 100.).round() / 100.;
            let alpha = if (two * 255.).round() == alpha {
                two
            } else {
                (alpha / 255. * 1000.).round() / 1000.
            };
            format!("rgba({rgb}, {})", math::number(f64::from(alpha)))
        });
    }
    // Reify through the explicit color space, discarding named-color spelling
    // while retaining wide-gamut channels and missing-component information.
    modern_color(color, notation)
}

fn modern_color(color: color::DynamicColor, notation: ColorNotation) -> Option<String> {
    use color::ColorSpaceTag as Space;
    let prefix = match color.cs {
        Space::Srgb => "color(srgb",
        Space::LinearSrgb => "color(srgb-linear",
        Space::DisplayP3 => "color(display-p3",
        Space::A98Rgb => "color(a98-rgb",
        Space::ProphotoRgb => "color(prophoto-rgb",
        Space::Rec2020 => "color(rec2020",
        Space::XyzD50 => "color(xyz-d50",
        Space::XyzD65 => "color(xyz-d65",
        Space::Hsl => "hsl(",
        Space::Hwb => "hwb(",
        Space::Lab => "lab(",
        Space::Lch => "lch(",
        Space::Oklab => "oklab(",
        Space::Oklch => "oklch(",
        _ => return None,
    };
    let missing = color.flags.missing();
    let channel = |i: usize| {
        if missing.contains(i) {
            "none".into()
        } else {
            let n = color.components[i];
            if i == 3 {
                math::number(f64::from(n.clamp(0., 1.)))
            } else if i > 0 && matches!(color.cs, Space::Hsl | Space::Hwb) {
                let n = if notation == ColorNotation::Cssom {
                    n.clamp(0., 100.)
                } else {
                    n
                };
                format!("{}%", math::number(f64::from(n)))
            } else {
                math::number(f64::from(n))
            }
        }
    };
    Some(format!(
        "{prefix}{}{} {} {}{})",
        if prefix.ends_with('(') { "" } else { " " },
        channel(0),
        channel(1),
        channel(2),
        if missing.contains(3) || color.components[3] < 1. {
            format!(" / {}", channel(3))
        } else {
            String::new()
        }
    ))
}

/// The color conversion library intentionally accepts some non-CSS legacy
/// mixtures. Enforce CSS Color 4's comma-form grammar at TRust's boundary.
pub(crate) fn valid_legacy_color(text: &str) -> bool {
    let mut p = Parser::new(text);
    let Ok(name) = p.expect_function().map(|name| name.to_ascii_lowercase()) else {
        return true;
    };
    if !matches!(name.as_str(), "rgb" | "rgba" | "hsl" | "hsla") {
        return true;
    }
    p.parse_nested_block(|p| {
        let start = p.state();
        let first = component_text(p)?;
        if p.try_parse(|p| p.expect_comma()).is_err() {
            p.expect_no_error_token()?;
            return Ok(true);
        }
        p.reset(&start);
        let parts = p.parse_comma_separated(component_text)?;
        if !(3..=4).contains(&parts.len()) {
            return Ok(false);
        }
        let matches = |kind: Kind, text: &str| {
            Syntax::Alternatives(vec![Component {
                kind,
                multiplier: None,
            }])
            .compute(text, &Context::validation())
            .is_some()
        };
        let rgb = name.starts_with("rgb");
        let percent = matches(Kind::Percentage, &first);
        let channels = parts[..3].iter().enumerate().all(|(i, text)| {
            if rgb {
                matches(
                    if percent {
                        Kind::Percentage
                    } else {
                        Kind::Number
                    },
                    text,
                )
            } else if i == 0 {
                matches(Kind::Angle, text) || matches(Kind::Number, text)
            } else {
                matches(Kind::Percentage, text)
            }
        });
        Ok::<_, cssparser::ParseError<()>>(
            channels
                && parts.get(3).is_none_or(|alpha| {
                    matches(Kind::Number, alpha) || matches(Kind::Percentage, alpha)
                }),
        )
    })
    .unwrap_or(false)
}

pub(super) fn parse_color<'i>(
    p: &mut Parser<'i>,
    ctx: &Context<'_>,
    depth: usize,
) -> ParseResult<String> {
    compute_color(&component_text(p)?, ctx, depth, ColorNotation::Cssom)
}

fn color_scheme(ctx: &Context<'_>) -> ParseResult<ColorScheme> {
    if ctx.independent {
        // CSS Properties and Values API #the-registerproperty-function:
        // computing these colors needs the element's used color scheme.
        return Err(cssparser::ParseError::custom(()));
    }
    Ok(ctx.dom.map_or(ColorScheme::Light, |dom| {
        dom.color_scheme(ctx.id, ctx.pseudo)
    }))
}

fn compute_color(
    text: &str,
    ctx: &Context<'_>,
    depth: usize,
    notation: ColorNotation,
) -> ParseResult<String> {
    if depth > MAX_DEPTH {
        return Err(cssparser::ParseError::custom(()));
    }
    if let Some(name) = ident(text)
        && color_scheme::is_system_color(&name)
    {
        return color_scheme::system_color(&name, color_scheme(ctx)?)
            .and_then(|color| canonical_color(color, notation))
            .ok_or_else(|| cssparser::ParseError::custom(()));
    }
    if let Some(color) = canonical_color(text, notation) {
        return Ok(color);
    }
    let mut nested = Parser::new(text);
    let name = nested
        .expect_function()
        .map_err(|_| cssparser::ParseError::custom(()))?
        .to_ascii_lowercase();
    if name == "light-dark" {
        // CSS Color 5 #light-dark: both arguments must be colors, and the
        // selected argument computes in the element's used color scheme.
        let (light, dark) = nested.parse_nested_block(|p| {
            let light = component_text(p)?;
            p.expect_comma()?;
            Ok::<_, cssparser::ParseError<()>>((light, component_text(p)?))
        })?;
        let (chosen, other) = match color_scheme(ctx)? {
            ColorScheme::Light => (light, dark),
            ColorScheme::Dark => (dark, light),
        };
        compute_color(&other, &Context::validation(), depth + 1, notation)?;
        return compute_color(&chosen, ctx, depth + 1, notation);
    }
    if let Some(result) = crate::relative_color::resolve_with_colors(text, depth, &|text, depth| {
        // The arguments still participate in interpolation or channel math.
        // Retain precision through a deferred function and its inheritance.
        compute_color(text, ctx, depth, ColorNotation::Precise).ok()
    }) {
        let result = result.ok_or_else(|| cssparser::ParseError::custom(()))?;
        // Serialize an absolute result through the usual CSSOM color path.
        // A function with a currentcolor argument is still a computed color.
        return Ok(canonical_color(&result, notation).unwrap_or(result));
    }
    // Color channels can themselves be math functions. Normalize each typed
    // numeric sub-expression without quantizing to a paint surface.
    if !matches!(
        name.as_str(),
        "rgb" | "rgba" | "hsl" | "hsla" | "hwb" | "lab" | "lch" | "oklab" | "oklch" | "color"
    ) {
        return Err(cssparser::ParseError::custom(()));
    }
    let computed = nested
        .parse_nested_block(|p| compute_components(p, ctx, depth + 1))
        .map_err(|_| cssparser::ParseError::custom(()))?;
    canonical_color(&format!("{name}({computed})"), notation)
        .ok_or_else(|| cssparser::ParseError::custom(()))
}

/// CSS Color 4 #resolving-color-values: resolve a registered color or list
/// of colors against the reader's used color. The inherited tokens stay
/// symbolic for var() substitution and for descendants with their own color.
pub(super) fn use_current_color(text: &str, current: &str) -> Option<String> {
    let mut p = Parser::new(text);
    let mut used = String::new();
    loop {
        let text = component_text(&mut p).ok()?;
        let color = replace_css_current_color(&text, current);
        used.push_str(&computed_color(&color)?);
        if p.is_exhausted() {
            return Some(used);
        }
        if p.try_parse(|p| p.expect_comma()).is_ok() {
            used.push(',');
        }
        used.push(' ');
    }
}

fn parse_transform<'i>(p: &mut Parser<'i>, ctx: &Context<'_>, depth: usize) -> ParseResult<String> {
    let name = p.expect_function()?.to_ascii_lowercase();
    let (types, min, max): (Vec<Kind>, usize, usize) = match name.as_str() {
        "matrix" => (vec![Kind::Number; 6], 6, 6),
        "matrix3d" => (vec![Kind::Number; 16], 16, 16),
        "translate" => (vec![Kind::LengthPercentage; 2], 1, 2),
        "translatex" | "translatey" => (vec![Kind::LengthPercentage], 1, 1),
        "translatez" => (vec![Kind::Length], 1, 1),
        "translate3d" => (
            vec![Kind::LengthPercentage, Kind::LengthPercentage, Kind::Length],
            3,
            3,
        ),
        "scale" => (vec![Kind::Number; 2], 1, 2),
        "scalex" | "scaley" | "scalez" => (vec![Kind::Number], 1, 1),
        "scale3d" => (vec![Kind::Number; 3], 3, 3),
        "rotate" | "rotatex" | "rotatey" | "rotatez" => (vec![Kind::Angle], 1, 1),
        "rotate3d" => (
            vec![Kind::Number, Kind::Number, Kind::Number, Kind::Angle],
            4,
            4,
        ),
        "skew" => (vec![Kind::Angle; 2], 1, 2),
        "skewx" | "skewy" => (vec![Kind::Angle], 1, 1),
        "perspective" => (vec![Kind::Length], 1, 1),
        _ => return Err(cssparser::ParseError::custom(())),
    };
    let args = p.parse_nested_block(|p| {
        let mut args = Vec::new();
        loop {
            let Some(kind) = types.get(args.len()) else {
                return Err(cssparser::ParseError::custom(()));
            };
            if name == "perspective" && p.try_parse(|p| p.expect_ident_matching("none")).is_ok() {
                args.push("none".into());
            } else if name == "perspective" {
                args.push(math::parse_range(
                    p,
                    kind,
                    ctx,
                    depth + 1,
                    0.,
                    f64::INFINITY,
                )?);
            } else if *kind == Kind::Angle
                && p.try_parse(|p| {
                    p.expect_number().and_then(|n| {
                        if n == 0. {
                            Ok(())
                        } else {
                            Err(cssparser::BasicParseError::unexpected_token())
                        }
                    })
                })
                .is_ok()
            {
                args.push("0deg".into());
            } else if name.starts_with("scale") {
                if let Ok(value) =
                    p.try_parse(|p| math::parse(p, &Kind::Percentage, ctx, depth + 1))
                {
                    let number = value
                        .trim_end_matches('%')
                        .parse::<f64>()
                        .map_err(|_| cssparser::ParseError::custom(()))?;
                    args.push(math::number(number / 100.));
                } else {
                    // A number from a scale percentage context can
                    // retain a percent hint (Typed OM #cssnumericvalue-match).
                    args.push(parse(p, &Kind::NumberPercentage, ctx, depth + 1)?);
                }
            } else {
                args.push(parse(p, kind, ctx, depth + 1)?);
            }
            if p.is_exhausted() {
                break;
            }
            p.expect_comma()?;
        }
        if args.len() < min || args.len() > max {
            return Err(cssparser::ParseError::custom(()));
        }
        Ok(args)
    })?;
    let name = match name.as_str() {
        "translatex" => "translateX",
        "translatey" => "translateY",
        "translatez" => "translateZ",
        "scalex" => "scaleX",
        "scaley" => "scaleY",
        "scalez" => "scaleZ",
        "rotatex" => "rotateX",
        "rotatey" => "rotateY",
        "rotatez" => "rotateZ",
        "skewx" => "skewX",
        "skewy" => "skewY",
        _ => &name,
    };
    Ok(format!("{name}({})", args.join(", ")))
}

fn parse_image<'i>(p: &mut Parser<'i>, ctx: &Context<'_>, depth: usize) -> ParseResult<String> {
    image_value(p, ctx, depth, false)
}

pub(crate) struct SelectedCssImage<'i> {
    pub value: Cow<'i, str>,
    pub density: f32,
}

struct ImageSetOption<'i> {
    image: Cow<'i, str>,
    density: f32,
    mime: Option<String>,
}

/// CSS Images 4 #image-set-notation. Read the same option grammar for style
/// computation and for selection. Keep the original image component for used
/// values, so the normal paint path resolves a gradient's lengths and colors.
fn image_set_options<'i>(
    p: &mut Parser<'i>,
    ctx: &Context<'_>,
    depth: usize,
    preserve_image: bool,
) -> ParseResult<Vec<ImageSetOption<'i>>> {
    p.parse_comma_separated(|p| {
        p.skip_whitespace();
        let start = p.position();
        let image = if let Ok(value) = p.try_parse(|p| p.expect_string_cloned()) {
            let url = ctx
                .base
                .filter(|_| !value.is_empty() && !value.starts_with('#'))
                .and_then(|base| base.join(&value).ok())
                .map(|url| url.to_string())
                .unwrap_or_else(|| value.to_string());
            Cow::Owned(format!("url({})", string_text(&url)))
        } else {
            let computed = image_value(p, ctx, depth + 1, true)?;
            if preserve_image {
                Cow::Borrowed(p.slice_from(start).trim())
            } else {
                Cow::Owned(computed)
            }
        };
        let mut resolution = None;
        let mut mime = None;
        while !p.is_exhausted() {
            if let Ok(density) = p.try_parse(|p| {
                math::computed_number(p, &Kind::Resolution, ctx, 0., f64::INFINITY)?
                    .ok_or_else(|| cssparser::ParseError::custom(()))
            }) {
                if resolution.replace(density as f32).is_some() {
                    return Err(cssparser::ParseError::custom(()));
                }
            } else {
                p.expect_function_matching("type")?;
                let value = p.parse_nested_block(|p| Ok(p.expect_string_cloned()?.to_string()))?;
                if mime.replace(value).is_some() {
                    return Err(cssparser::ParseError::custom(()));
                }
            }
        }
        Ok(ImageSetOption {
            image,
            density: resolution.unwrap_or(1.),
            mime,
        })
    })
}

fn with_image_set<'i, T>(
    value: &'i str,
    parse: impl FnOnce(&mut Parser<'i>) -> ParseResult<T>,
) -> Option<ParseResult<T>> {
    let mut p = Parser::new(value);
    if !p.expect_function().is_ok_and(|name| {
        name.eq_ignore_ascii_case("image-set") || name.eq_ignore_ascii_case("-webkit-image-set")
    }) {
        return None;
    }
    Some(p.parse_nested_block(parse).and_then(|result| {
        p.expect_exhausted()?;
        Ok(result)
    }))
}

pub(in crate::dom) fn valid_image_set(value: &str) -> Option<bool> {
    with_image_set(value, |p| {
        image_set_options(p, &Context::validation(), 0, false)
    })
    .map(|parsed| parsed.is_ok())
}

/// Select one used candidate from the contents of an image-set function.
/// Discard unsupported types before comparing resolutions. Among equal
/// densities the first wins. Prefer the lowest density at or above the
/// device's, or the highest available density if all are lower.
pub(crate) fn select_image_set_option<'i>(
    p: &mut Parser<'i>,
    device_pixel_ratio: f32,
) -> ParseResult<Option<SelectedCssImage<'i>>> {
    let target = if device_pixel_ratio.is_finite() && device_pixel_ratio > 0. {
        device_pixel_ratio
    } else {
        1.
    };
    let selected = image_set_options(p, &Context::validation(), 0, true)?
        .into_iter()
        .filter(|candidate| {
            candidate.mime.as_deref().is_none_or(|mime| {
                crate::media::container::parse_mime_type(mime).is_some_and(|mime| {
                    let essence = mime.essence();
                    essence == "image/svg+xml" || crate::img::raster_mime_supported(&essence)
                })
            })
        })
        .min_by(|left, right| {
            let left_low = left.density < target;
            let right_low = right.density < target;
            left_low.cmp(&right_low).then_with(|| {
                if left_low {
                    right.density.total_cmp(&left.density)
                } else {
                    left.density.total_cmp(&right.density)
                }
            })
        });
    Ok(selected.map(|candidate| SelectedCssImage {
        value: candidate.image,
        density: candidate.density,
    }))
}

pub(crate) fn select_css_image(
    value: &str,
    device_pixel_ratio: f32,
) -> Option<SelectedCssImage<'_>> {
    match with_image_set(value, |p| select_image_set_option(p, device_pixel_ratio)) {
        Some(selected) => selected.ok().flatten(),
        None => Some(SelectedCssImage {
            value: Cow::Borrowed(value),
            density: 1.,
        }),
    }
}

fn image_value<'i>(
    p: &mut Parser<'i>,
    ctx: &Context<'_>,
    depth: usize,
    in_set: bool,
) -> ParseResult<String> {
    if depth > MAX_DEPTH {
        return Err(cssparser::ParseError::custom(()));
    }
    if let Ok(url) = p.try_parse(|p| parse_url(p, ctx)) {
        return Ok(url);
    }
    let name = p.expect_function()?.to_ascii_lowercase();
    // CSS Images 4 Appendix A requires the prefixed spelling to become the
    // standard function at parse time, including its computed serialization.
    let name = if name == "-webkit-image-set" {
        "image-set".into()
    } else {
        name
    };
    let result = p.parse_nested_block(|p| match name.as_str() {
        "linear-gradient"
        | "repeating-linear-gradient"
        | "radial-gradient"
        | "repeating-radial-gradient"
        | "conic-gradient"
        | "repeating-conic-gradient" => super::gradients::parse(p, &name, ctx, depth + 1),
        "image-set" => {
            if in_set {
                return Err(cssparser::ParseError::custom(()));
            }
            let options = image_set_options(p, ctx, depth, false)?;
            Ok(options
                .into_iter()
                .map(|option| {
                    let density = math::number(option.density.into());
                    let mime = option
                        .mime
                        .map(|mime| format!(" type({})", string_text(&mime)))
                        .unwrap_or_default();
                    format!("{} {density}dppx{mime}", option.image)
                })
                .collect::<Vec<_>>()
                .join(", "))
        }
        "cross-fade" => {
            let images = p.parse_comma_separated(|p| {
                let before = p
                    .try_parse(|p| {
                        math::parse_range(p, &Kind::Percentage, ctx, depth + 1, 0., 100.)
                    })
                    .ok();
                let image = p
                    .try_parse(|p| image_value(p, ctx, depth + 1, in_set))
                    .or_else(|_| parse_color(p, ctx, depth + 1))?;
                let percentage = before.or_else(|| {
                    p.try_parse(|p| {
                        math::parse_range(p, &Kind::Percentage, ctx, depth + 1, 0., 100.)
                    })
                    .ok()
                });
                let percentage = percentage
                    .map(|v| v.trim_end_matches('%').parse::<f64>())
                    .transpose()
                    .map_err(|_| cssparser::ParseError::custom(()))?;
                if percentage.is_some_and(|v| !(0. ..=100.).contains(&v)) {
                    return Err(cssparser::ParseError::custom(()));
                }
                Ok((image, percentage))
            })?;
            let unspecified = images.iter().filter(|(_, p)| p.is_none()).count();
            let remainder = (100. - images.iter().filter_map(|(_, p)| *p).sum::<f64>()).max(0.);
            Ok(images
                .into_iter()
                .map(|(image, p)| {
                    format!(
                        "{image} {}%",
                        math::number(p.unwrap_or(remainder / unspecified.max(1) as f64))
                    )
                })
                .collect::<Vec<_>>()
                .join(", "))
        }
        "element" => match p.next()?.clone() {
            Token::IDHash(id) => Ok(format!("#{}", identifier_text(&id))),
            _ => Err(cssparser::ParseError::custom(())),
        },
        "image" => parse_color(p, ctx, depth + 1),
        _ => Err(cssparser::ParseError::custom(())),
    })?;
    Ok(format!("{name}({result})"))
}

/// Compute numeric/color/URL components in image geometry and color functions.
/// Function identity and separators are retained; nested values are tokenized.
fn compute_components<'i>(
    p: &mut Parser<'i>,
    ctx: &Context<'_>,
    depth: usize,
) -> ParseResult<String> {
    if depth > MAX_DEPTH {
        return Err(cssparser::ParseError::custom(()));
    }
    let mut out = String::new();
    let mut count = 0;
    while !p.is_exhausted() {
        count += 1;
        if count > MAX_COMPONENTS {
            return Err(cssparser::ParseError::custom(()));
        }
        if p.try_parse(|p| p.expect_comma()).is_ok() {
            out.push_str(", ");
            continue;
        }
        let mut value = None;
        for kind in [
            Kind::Url,
            Kind::Color,
            Kind::Number,
            Kind::LengthPercentage,
            Kind::Angle,
            Kind::Resolution,
        ] {
            // Avoid recursive color parsing of an unrecognized function.
            if kind == Kind::Color {
                let state = p.state();
                if let Ok(text) = component_text(p)
                    && let Some(color) = computed_color(&text)
                {
                    value = Some(color);
                    break;
                }
                p.reset(&state);
            } else if let Ok(v) = p.try_parse(|p| parse(p, &kind, ctx, depth + 1)) {
                value = Some(v);
                break;
            }
        }
        let value = if let Some(value) = value {
            value
        } else {
            match p.next()?.clone() {
                Token::Ident(value) => identifier_text(&value),
                Token::QuotedString(value) => string_text(&value),
                Token::Delim('/') => "/".into(),
                _ => return Err(cssparser::ParseError::custom(())),
            }
        };
        if !out.is_empty() && !out.ends_with(' ') {
            out.push(' ');
        }
        out.push_str(&value);
    }
    Ok(out)
}
