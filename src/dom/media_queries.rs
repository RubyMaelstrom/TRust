//! Media Queries 4 §§2–5, Media Queries 5 §§6–12 and CSSOM §4.
//! A list is a disjunction of queries, a sizes entry takes only a
//! <media-condition>. Both flow through the same token parser. Keep
//! unknown separate from false through every negation and conjunction.
//! During ordinary matching neither the AST nor serialized text is needed.
use super::{
    Dom, NodeId,
    properties::{self, Kind},
};
use cssparser::{Delimiter, Parser, Token};
use std::sync::atomic::{AtomicBool, Ordering};

static GRID: AtomicBool = AtomicBool::new(true);

/// Media Queries 4 #grid. Terminal output uses a character grid. The
/// graphical frontends set this once at startup before creating any pages.
pub fn set_grid_output(grid: bool) {
    GRID.store(grid, Ordering::Relaxed);
}

type ParseResult<T> = Result<T, cssparser::ParseError<()>>;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Truth {
    True,
    False,
    Unknown,
}
use Truth::*;

impl From<bool> for Truth {
    fn from(value: bool) -> Self {
        if value { True } else { False }
    }
}
impl Truth {
    fn negate(self) -> Self {
        match self {
            True => False,
            False => True,
            Unknown => Unknown,
        }
    }
    fn and(self, other: Self) -> Self {
        match (self, other) {
            (False, _) | (_, False) => False,
            (True, True) => True,
            _ => Unknown,
        }
    }
    fn or(self, other: Self) -> Self {
        match (self, other) {
            (True, _) | (_, True) => True,
            (False, False) => False,
            _ => Unknown,
        }
    }
}

#[derive(Clone, Copy)]
struct Device {
    viewport: (f32, f32),
    screen: (f32, f32),
    density: f32,
    scripting: bool,
}

pub(super) fn evaluate(
    list: &str,
    viewport: (f32, f32),
    screen: (f32, f32),
    density: f32,
    scripting: bool,
    mut serialized: Option<&mut Vec<String>>,
) -> bool {
    let device = Device {
        viewport,
        screen,
        density,
        scripting,
    };
    let mut parser = Parser::new(list);
    if parser.is_exhausted() {
        return true;
    }
    let mut matches = false;
    loop {
        let mut query = Query {
            device,
            text: serialized.is_some().then(String::new),
        };
        // CSS Syntax 3 #parse-comma-separated-list-of-component-values.
        // Recovery stops only at a top-level comma.
        let value: ParseResult<Truth> = parser.parse_until_before(Delimiter::Comma, |p| {
            query
                .parse(p)
                .ok_or_else(|| cssparser::ParseError::custom(()))
        });
        let value = value.unwrap_or(Unknown);
        matches |= value == True;
        if let Some(out) = serialized.as_mut() {
            out.push(if value == Unknown {
                "not all".into()
            } else {
                query.text.unwrap()
            });
        } else if matches {
            return true;
        }
        if parser.next().is_err() {
            break;
        }
    }
    matches
}

impl Dom {
    /// CSSOM #serialize-a-media-query-list. Keep individual serialized
    /// queries for MediaList.item(), including invalid list members.
    pub(crate) fn parsed_media_list(
        &self,
        node: NodeId,
        list: &str,
        viewport: (f32, f32),
        screen: (f32, f32),
    ) -> (bool, Vec<String>) {
        let mut text = Vec::new();
        let matches = evaluate(
            list,
            viewport,
            screen,
            self.document_density(node),
            self.scripting_enabled_for(node),
            Some(&mut text),
        );
        (matches, text)
    }

    pub(crate) fn media_condition(
        &self,
        node: NodeId,
        text: &str,
        viewport: (f32, f32),
        screen: (f32, f32),
        density: f32,
    ) -> bool {
        let mut parser = Parser::new(text);
        let device = Device {
            viewport,
            screen,
            density,
            scripting: self.scripting_enabled_for(node),
        };
        let mut query = Query { device, text: None };
        query.condition(&mut parser, true, 0) == Some(True) && parser.is_exhausted()
    }
}

struct Query {
    device: Device,
    text: Option<String>,
}

fn keyword(p: &mut Parser<'_>, word: &str) -> bool {
    p.try_parse(|p| p.expect_ident_matching(word)).is_ok()
}

impl Query {
    fn write(&mut self, text: &str) {
        if let Some(out) = &mut self.text {
            out.push_str(text);
        }
    }

    fn parse(&mut self, p: &mut Parser<'_>) -> Option<Truth> {
        let start = p.state();
        let negative = keyword(p, "not");
        let only = !negative && keyword(p, "only");
        let Ok(name) = p.try_parse(|p| p.expect_ident_cloned()) else {
            if only {
                return None;
            }
            p.reset(&start);
            return self.condition(p, true, 0);
        };
        let medium = name.to_ascii_lowercase();
        if matches!(medium.as_str(), "only" | "not" | "and" | "or" | "layer") {
            return None;
        }
        let mut result = Truth::from(matches!(medium.as_str(), "all" | "screen"));
        let conditions = !p.is_exhausted();
        if negative {
            self.write("not ");
        }
        if !conditions || negative || medium != "all" {
            if let Some(text) = &mut self.text {
                properties::identifier_text_into(&medium, text);
            }
            if conditions {
                self.write(" and ");
            }
        }
        if conditions {
            p.expect_ident_matching("and").ok()?;
            result = result.and(self.condition(p, false, 0)?);
        }
        Some(if negative { result.negate() } else { result })
    }

    fn condition(&mut self, p: &mut Parser<'_>, allow_or: bool, depth: usize) -> Option<Truth> {
        if depth > 64 {
            return None;
        }
        if keyword(p, "not") {
            self.write("not ");
            return Some(self.term(p, depth)?.negate());
        }
        let mut value = self.term(p, depth)?;
        let mut conjunction = None;
        while !p.is_exhausted() {
            let is_and = if keyword(p, "and") {
                true
            } else if allow_or && keyword(p, "or") {
                false
            } else {
                return None;
            };
            if conjunction
                .replace(is_and)
                .is_some_and(|prior| prior != is_and)
            {
                return None;
            }
            self.write(if is_and { " and " } else { " or " });
            let right = self.term(p, depth)?;
            value = if is_and {
                value.and(right)
            } else {
                value.or(right)
            };
        }
        Some(value)
    }

    fn term(&mut self, p: &mut Parser<'_>, depth: usize) -> Option<Truth> {
        p.skip_whitespace();
        let start = p.position();
        let is_group = match p.next().ok()? {
            Token::ParenthesisBlock => true,
            Token::Function(_) => false,
            _ => return None,
        };
        let before = self.text.as_ref().map_or(0, String::len);
        let result: ParseResult<Truth> = p.parse_nested_block(|q| {
            if !is_group {
                return Err(cssparser::ParseError::custom(()));
            }
            self.write("(");
            let peek = q.state();
            let nested = match q.next() {
                Ok(Token::ParenthesisBlock | Token::Function(_)) => true,
                Ok(Token::Ident(name)) => name.eq_ignore_ascii_case("not"),
                _ => false,
            };
            q.reset(&peek);
            let value = if nested {
                self.condition(q, true, depth + 1)
            } else {
                self.feature(q)
            };
            self.write(")");
            value.ok_or_else(|| cssparser::ParseError::custom(()))
        });
        match result {
            Ok(value) => Some(value),
            Err(_) => {
                // MQ4 #general-enclosed preserves future syntax inside a
                // condition. A sibling true branch can still match.
                // CSS Syntax 3 #any-value excludes unmatched closers
                // and bad strings/URLs, even inside general-enclosed.
                if !properties::valid_tokens(p.slice_from(start)) {
                    return None;
                }
                if let Some(out) = &mut self.text {
                    out.truncate(before);
                    out.push_str(p.slice_from(start));
                }
                Some(Unknown)
            }
        }
    }

    fn feature(&mut self, p: &mut Parser<'_>) -> Option<Truth> {
        let first = Operand::parse(p)?;
        if p.is_exhausted() {
            let name = first.ident()?;
            let feature = self.device.feature(&name)?;
            self.write(&name);
            return Some(feature.boolean().into());
        }
        if p.try_parse(|p| p.expect_colon()).is_ok() {
            let name = first.ident()?;
            let (normal, op) = if let Some(plain) = name.strip_prefix("min-") {
                (plain, ">=")
            } else if let Some(plain) = name.strip_prefix("max-") {
                (plain, "<=")
            } else if name == "-webkit-min-device-pixel-ratio" {
                ("-webkit-device-pixel-ratio", ">=")
            } else if name == "-webkit-max-device-pixel-ratio" {
                ("-webkit-device-pixel-ratio", "<=")
            } else {
                (name.as_str(), "=")
            };
            let feature = self.device.feature(normal)?;
            self.write(&name);
            self.write(": ");
            let value = Operand::parse(p)?;
            if let Feature::Discrete(actual, allowed) = feature {
                if op != "=" {
                    return None;
                }
                let word = value.ident()?;
                if !allowed.contains(&word.as_str()) {
                    return None;
                }
                self.write(&word);
                return Some((actual == word).into());
            }
            if let Feature::Grid(grid) = feature {
                let n = self.number(value, Kind::Integer, f64::NEG_INFINITY)?;
                if op != "=" || !matches!(n, 0. | 1.) {
                    return None;
                }
                return Some((grid == (n == 1.)).into());
            }
            return Some(self.compare(feature, op, value, false)?.into());
        }
        let op = comparison(p)?;
        let second = Operand::parse(p)?;
        if p.is_exhausted()
            && let Some(name) = first.ident()
            && let Some(feature) = self.device.feature(&name)
        {
            self.write(&name);
            self.write_op(op);
            return Some(self.compare(feature, op, second, false)?.into());
        }
        let name = second.ident()?;
        let feature = self.device.feature(&name)?;
        let left = self.compare(feature.clone(), op, first, true)?;
        self.write_op(op);
        self.write(&name);
        if p.is_exhausted() {
            return Some(left.into());
        }
        let right_op = comparison(p)?;
        if op == "=" || op.as_bytes()[0] != right_op.as_bytes()[0] {
            return None;
        }
        self.write_op(right_op);
        let right = self.compare(feature, right_op, Operand::parse(p)?, false)?;
        Some((left && right).into())
    }

    fn write_op(&mut self, op: &str) {
        self.write(" ");
        self.write(op);
        self.write(" ");
    }

    fn number(&mut self, operand: Operand<'_>, kind: Kind, min: f64) -> Option<f64> {
        if operand.denominator.is_some() {
            return None;
        }
        let raw = operand.text;
        let n = properties::media_number(raw, &kind, self.device.viewport, min)?;
        if let Some(out) = &mut self.text {
            let mut parser = Parser::new(raw);
            let first = parser.next().ok()?;
            if let Some(text) = super::canonical_css_numeric(first, raw) {
                out.push_str(&text);
                if kind == Kind::Length && matches!(first, Token::Number { .. }) {
                    out.push_str("px");
                }
            } else {
                out.push_str(&properties::specified_math(raw, &kind)?);
            }
        }
        Some(n)
    }
    fn compare(
        &mut self,
        feature: Feature,
        op: &str,
        operand: Operand<'_>,
        reverse: bool,
    ) -> Option<bool> {
        let (actual, expected) = match feature {
            Feature::Range(n, Kind::Resolution)
                if operand.ident().as_deref() == Some("infinite") =>
            {
                self.write("infinite");
                (n, f64::INFINITY)
            }
            Feature::Range(n, kind) => (n, self.number(operand, kind, f64::NEG_INFINITY)?),
            Feature::Ratio(n) => {
                let a = self.number(Operand::single(operand.text), Kind::Number, 0.)?;
                self.write(" / ");
                let b = self.number(
                    Operand::single(operand.denominator.unwrap_or("1")),
                    Kind::Number,
                    0.,
                )?;
                (n, a / b)
            }
            _ => return None,
        };
        let (a, b) = if reverse {
            (expected, actual)
        } else {
            (actual, expected)
        };
        Some(match op {
            "=" => a == b,
            ">" => a > b,
            "<" => a < b,
            ">=" => a >= b,
            "<=" => a <= b,
            _ => return None,
        })
    }
}

/// One feature value. Preserve the component boundary across nested math
/// functions, including their internal slashes and commas.
struct Operand<'i> {
    text: &'i str,
    denominator: Option<&'i str>,
}
impl<'i> Operand<'i> {
    fn single(text: &'i str) -> Self {
        Self {
            text,
            denominator: None,
        }
    }
    fn parse(p: &mut Parser<'i>) -> Option<Self> {
        fn component<'i>(p: &mut Parser<'i>) -> Option<&'i str> {
            p.skip_whitespace();
            let start = p.position();
            match p.next().ok()? {
                Token::Ident(_) | Token::Dimension { .. } | Token::Number { .. } => {}
                Token::Function(_) => p
                    .parse_nested_block(|p| -> ParseResult<()> {
                        while p.next().is_ok() {}
                        Ok(())
                    })
                    .ok()?,
                _ => return None,
            }
            Some(p.slice_from(start))
        }
        let text = component(p)?;
        let denominator = if p.try_parse(|p| p.expect_delim('/')).is_ok() {
            Some(component(p)?)
        } else {
            None
        };
        Some(Self { text, denominator })
    }
    fn ident(&self) -> Option<String> {
        if self.denominator.is_some() {
            return None;
        }
        let mut p = Parser::new(self.text);
        Some(p.expect_ident().ok()?.to_ascii_lowercase())
    }
}

/// CSS Conditional 5 #aspect-ratio uses the same CSS Values 4
/// ratio grammar, including math functions and an implicit denominator.
pub(super) fn container_ratio(text: &str, viewport: (f32, f32)) -> Option<f32> {
    let mut p = Parser::new(text);
    let value = Operand::parse(&mut p)?;
    p.expect_exhausted().ok()?;
    let number = |s| properties::media_number(s, &Kind::Number, viewport, 0.);
    Some((number(value.text)? / number(value.denominator.unwrap_or("1"))?) as f32)
}

fn comparison(p: &mut Parser<'_>) -> Option<&'static str> {
    let op = match p.next().ok()? {
        Token::Delim('=') => return Some("="),
        Token::Delim(c @ ('<' | '>')) => *c,
        _ => return None,
    };
    // Comments disappear in tokenization. Whitespace between the
    // comparison operator and '=' is forbidden.
    let state = p.state();
    let equal = matches!(p.next_including_whitespace(), Ok(Token::Delim('=')));
    if !equal {
        p.reset(&state);
    }
    Some(match (op, equal) {
        ('<', true) => "<=",
        ('<', false) => "<",
        (_, true) => ">=",
        _ => ">",
    })
}

#[derive(Clone)]
enum Feature {
    Range(f64, Kind),
    Ratio(f64),
    Grid(bool),
    Discrete(&'static str, &'static [&'static str]),
}
impl Feature {
    fn boolean(&self) -> bool {
        match self {
            Self::Range(n, _) | Self::Ratio(n) => *n != 0. && !n.is_nan(),
            Self::Grid(grid) => *grid,
            Self::Discrete(actual, _) => !matches!(*actual, "none" | "no-preference"),
        }
    }
}

impl Device {
    fn feature(self, name: &str) -> Option<Feature> {
        use Feature::*;
        use Kind::*;
        let (w, h) = self.viewport;
        let (sw, sh) = self.screen;
        Some(match name {
            "width" => Range(w.into(), Length),
            "height" => Range(h.into(), Length),
            "device-width" => Range(sw.into(), Length),
            "device-height" => Range(sh.into(), Length),
            "aspect-ratio" => Ratio(f64::from(w) / f64::from(h)),
            "device-aspect-ratio" => Ratio(f64::from(sw) / f64::from(sh)),
            "resolution" => Range(self.density.into(), Resolution),
            "-webkit-device-pixel-ratio" => Range(self.density.into(), Number),
            "color" => Range(8., Integer),
            "monochrome" | "color-index" => Range(0., Integer),
            "horizontal-viewport-segments" | "vertical-viewport-segments" => Range(1., Integer),
            "grid" => Grid(GRID.load(Ordering::Relaxed)),
            "orientation" => Discrete(
                if w > h { "landscape" } else { "portrait" },
                &["portrait", "landscape"],
            ),
            "hover" | "any-hover" => Discrete("hover", &["hover", "none"]),
            "pointer" | "any-pointer" => Discrete("fine", &["fine", "coarse", "none"]),
            // Media Queries 4 #scan. Both our graphical displays and
            // the terminal present complete frames, never alternating fields.
            "scan" => Discrete("progressive", &["interlace", "progressive"]),
            "update" => Discrete("fast", &["none", "slow", "fast"]),
            "overflow-block" => Discrete("scroll", &["none", "scroll", "paged"]),
            "overflow-inline" => Discrete("scroll", &["none", "scroll"]),
            "scripting" => Discrete(
                if self.scripting { "enabled" } else { "none" },
                &["none", "initial-only", "enabled"],
            ),
            "display-mode" => Discrete(
                "browser",
                &[
                    "application",
                    "fullscreen",
                    "standalone",
                    "minimal-ui",
                    "browser",
                    "picture-in-picture",
                ],
            ),
            "color-gamut" | "video-color-gamut" => Discrete("srgb", &["srgb", "p3", "rec2020"]),
            "dynamic-range" | "video-dynamic-range" => Discrete("standard", &["standard", "high"]),
            "inverted-colors" => Discrete("none", &["none", "inverted"]),
            "environment-blending" => Discrete("opaque", &["opaque", "additive", "subtractive"]),
            "nav-controls" => Discrete("none", &["none", "back"]),
            "prefers-color-scheme" => {
                Discrete(super::color_scheme::PREFERRED.keyword(), &["light", "dark"])
            }
            "prefers-reduced-motion" => Discrete(
                if super::reduced_motion_matches(None) {
                    "reduce"
                } else {
                    "no-preference"
                },
                &["reduce", "no-preference"],
            ),
            "prefers-reduced-transparency" | "prefers-reduced-data" => {
                Discrete("no-preference", &["reduce", "no-preference"])
            }
            "prefers-bold-text" => Discrete("no-preference", &["bold", "no-preference"]),
            "prefers-contrast" => Discrete(
                "no-preference",
                &["less", "more", "custom", "no-preference"],
            ),
            "forced-colors" => Discrete("none", &["none", "active"]),
            _ => return None,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn test_query(text: &str) -> (bool, String) {
        let mut out = Vec::new();
        let matches = evaluate(text, (800., 600.), (1200., 800.), 2., true, Some(&mut out));
        (matches, out.join(", "))
    }

    #[test]
    fn media_query_lists_recover_only_at_top_level_and_serialize() {
        for (input, matches, serialized) in [
            ("", true, ""),
            (",", false, "not all, not all"),
            (" /*c*/ , screen, ", true, "not all, screen, not all"),
            (
                "ONLY ALL and ( MIN-width : 0010PX )",
                true,
                "(min-width: 10px)",
            ),
            ("only (orientation)", false, "not all"),
            ("not future", true, "not future"),
            ("not not (orientation)", false, "not all"),
            ("SCREEN AND ( Color", true, "screen and (color)"),
            ("(example, all,), print", false, "not all, print"),
            ("(feature) and,all", true, "not all, all"),
            ("(scan)", true, "(scan)"),
            ("(scan:PROGRESSIVE)", true, "(scan: progressive)"),
            ("(scan: interlace)", false, "(scan: interlace)"),
            ("not (scan: interlace)", true, "not (scan: interlace)"),
            ("(min-scan: progressive)", false, "not all"),
            ("(aspect-ratio:4/3)", true, "(aspect-ratio: 4 / 3)"),
            ("(aspect-ratio:1)", false, "(aspect-ratio: 1 / 1)"),
            (
                "(resolution: calc(1x + 192dpi))",
                false,
                "(resolution: calc(3dppx))",
            ),
            (
                "(width: calc(2em + 4px))",
                false,
                "(width: calc(2em + 4px))",
            ),
            ("(color) or (])", false, "not all"),
            ("(Width>=0)", true, "(width >= 0px)"),
        ] {
            assert_eq!(test_query(input), (matches, serialized.into()), "{input}");
        }
    }

    #[test]
    fn media_conditions_preserve_unknown_and_parse_typed_ranges() {
        for input in [
            "(width) or (future)",
            "(width) or (orientation: invalid)",
            "not ((unknown) and (monochrome))",
            "((max-width: 1px) or (width)) and (orientation: landscape)",
            "(min-width:-1px)",
            r"(width: 800\p\x)",
            "(0 <= width <= 50em)",
            "(height = calc(100vh))",
            "(height: min(600px, 80vw))",
            "(3x > resolution >= 192dpi)",
            "(min-resolution: -2dppx)",
            "(1 < aspect-ratio < 3/2)",
            "(device-aspect-ratio: 3/2)",
            "(0 < color < 10)",
            "(color-index = 0)",
            "not (prefers-contrast)",
            "(overflow-inline: scroll) and (dynamic-range: standard)",
        ] {
            assert!(test_query(input).0, "{input}");
        }
        for input in [
            "not (unknown: 0)",
            "not (min-width: invalid)",
            "not (unknown())",
            "not (orientation: sideways)",
            "(width) and (height) or (scripting)",
            "screen and (height) or (width)",
            "not (width: 1) and (height)",
            "(1px < width > 1px)",
            "(width > = 0)",
            "(width >= 0 0)",
            "(resolution >= 2)",
            "(width: 800)",
            "(min-width:calc(0))",
            "not (grid: 2)",
            "not (color: 1.1)",
            "not (min-grid: 1)",
            "(width: 100%)",
            "not (width: bad) or (color)",
        ] {
            assert!(!test_query(input).0, "{input}");
        }
        let dom = Dom::new();
        let condition = |q| dom.media_condition(dom.document(), q, (800., 600.), (800., 600.), 1.);
        assert!(condition("(unknown) or (width)"));
        assert!(!condition("screen and (width)"));
        assert!(!condition("not print"));
        let deep = format!("{}width{}", "(".repeat(1200), ")".repeat(1200));
        assert!(!condition(&deep));
    }
}
