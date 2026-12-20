//! CSS Typed OM 1 #reify-numeric. Keep CSS Syntax 3 tokenization in the
//! ordinary CSS parser. Numeric values use the original spelling to avoid
//! rounding a Web IDL double through the parser's single-precision value.
//! Only the token categories needed by typed values cross into script.

use cssparser::{ParseError, Parser, Token};
use serde_json::{Value, json};

fn magnitude(text: &str) -> Option<f64> {
    // CSS Syntax 3 #consume-a-number. The tokenizer already checked
    // syntax. Distinguish a signed exponent from a unit such as "em".
    let bytes = text.as_bytes();
    let mut i = usize::from(matches!(bytes.first(), Some(b'+' | b'-')));
    while bytes.get(i).is_some_and(u8::is_ascii_digit) {
        i += 1;
    }
    if bytes.get(i) == Some(&b'.') {
        i += 1;
        while bytes.get(i).is_some_and(u8::is_ascii_digit) {
            i += 1;
        }
    }
    if matches!(bytes.get(i), Some(b'e' | b'E')) {
        let mut j = i + 1;
        if matches!(bytes.get(j), Some(b'+' | b'-')) {
            j += 1;
        }
        if bytes.get(j).is_some_and(u8::is_ascii_digit) {
            while bytes.get(j).is_some_and(u8::is_ascii_digit) {
                j += 1;
            }
            i = j;
        }
    }
    text.get(..i)?.parse::<f64>().ok().filter(|x| x.is_finite())
}

fn components(
    p: &mut Parser<'_>,
    remaining: &mut usize,
    depth: usize,
) -> Result<Vec<Value>, ParseError<()>> {
    if depth > 64 {
        return Err(ParseError::unexpected_token());
    }
    let mut items = Vec::new();
    loop {
        let start = p.position();
        let Ok(token) = p.next_including_whitespace_and_comments().cloned() else {
            break;
        };
        *remaining = remaining
            .checked_sub(1)
            .ok_or_else(ParseError::unexpected_token)?;
        let part = match token {
            Token::Comment(_) => continue,
            Token::WhiteSpace(_) => {
                if items.is_empty() || items.last().and_then(Value::as_str) == Some(" ") {
                    continue;
                }
                Value::from(" ")
            }
            Token::Number { .. } | Token::Percentage { .. } | Token::Dimension { .. } => {
                let n = magnitude(p.slice_from(start)).ok_or_else(ParseError::unexpected_token)?;
                let unit = match &token {
                    Token::Number { .. } => "number",
                    Token::Percentage { .. } => "percent",
                    Token::Dimension { unit, .. }
                        if !unit.eq_ignore_ascii_case("percent")
                            && !unit.eq_ignore_ascii_case("number") =>
                    {
                        unit.as_ref()
                    }
                    _ => return Err(ParseError::unexpected_token()),
                };
                json!(["n", n, unit])
            }
            Token::Ident(word) => json!(["i", word.as_ref()]),
            Token::Hash(word) | Token::IDHash(word) => json!(["h", word.as_ref()]),
            Token::QuotedString(word) => json!(["s", word.as_ref()]),
            Token::UnquotedUrl(word) => json!(["u", word.as_ref()]),
            Token::Function(_) | Token::ParenthesisBlock => {
                let name = if let Token::Function(word) = token {
                    word.to_ascii_lowercase()
                } else {
                    String::new()
                };
                let inner =
                    p.parse_nested_block(|input| components(input, remaining, depth + 1))?;
                json!(["f", name, inner])
            }
            Token::Comma => Value::from(","),
            Token::Delim(ch) => Value::from(ch.to_string()),
            _ => return Err(ParseError::unexpected_token()),
        };
        items.push(part);
    }
    if items.last().and_then(Value::as_str) == Some(" ") {
        items.pop();
    }
    Ok(items)
}

pub(super) fn tokens(text: &str) -> Value {
    let mut parser = Parser::new(text);
    components(&mut parser, &mut 16384, 0).map_or(Value::Null, Value::Array)
}

// CSS Typed OM #reify-a-color-value, CSS Color 4 §§5 and 6. Decode
// identifiers and hashes as tokens first, so escapes cannot turn one
// kind of token into a different color production.
pub(super) fn named_color(text: &str, kind: &str) -> Value {
    let name = match kind {
        "h" if matches!(text.len(), 3 | 4 | 6 | 8)
            && text.bytes().all(|b| b.is_ascii_hexdigit()) =>
        {
            format!("#{text}")
        }
        "i" if text.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'-') => {
            let keyword = text.to_ascii_lowercase();
            if keyword == "currentcolor" || super::super::color_scheme::is_system_color(&keyword) {
                return Value::String(keyword);
            }
            keyword
        }
        _ => return Value::Null,
    };
    let Ok(color) = color::parse_color(&name) else {
        return Value::Null;
    };
    let rgba = color.convert(color::ColorSpaceTag::Srgb).components;
    json!(rgba.map(|v| (v * 255.).round() as u8))
}

impl super::Dom {
    // CSS Typed OM #computed-stylepropertymapreadonly-objects. Do not
    // request used values through CSSOM View. An auto width, a percentage,
    // a unitless line-height and a transform list survive this read.
    pub(crate) fn typed_computed(&self, id: usize, name: &str) -> Value {
        use super::{ComputeView, properties};
        if !self.is_valid(id) || !self.has_css_context(id) {
            return Value::Null;
        }
        let custom = name.starts_with("--");
        let physical = ComputeView(self).logical_property(id, None, name);
        let name = physical.as_deref().unwrap_or(name);
        let value = match name {
            // CSS Borders 4 #border-width / Typed OM #computed-stylepropertymapreadonly-objects.
            // CSSOM normally returns zero for hidden borders. Typed OM
            // exposes the snapped computed length even on those sides.
            "border-top-width"
            | "border-right-width"
            | "border-bottom-width"
            | "border-left-width" => {
                let width = self
                    .computed_value_resolved(id, name)
                    .unwrap_or_else(|| "medium".into());
                Some(self.cssom_line_width(id, &width))
            }
            "line-height" => self
                .computed_value_resolved(id, name)
                .or_else(|| Some("normal".into())),
            "transform" => {
                let value = self
                    .computed_value_resolved(id, name)
                    .unwrap_or_else(|| "none".into());
                Some(
                    properties::computed_transform(&ComputeView(self), id, &value).unwrap_or(value),
                )
            }
            _ => self.cssom_resolved_value(id, name),
        };
        let Some(value) = value else {
            return Value::Null;
        };
        if custom
            && let Some((kind, multiplier, items)) =
                properties::animation_components(self, (id, None), name, &value)
        {
            // CSS Properties and Values API #css-style-value-reification.
            // Keep the matching grammar branch, including list multipliers.
            let sep = match multiplier {
                Some('#') => ", ",
                Some('+') => " ",
                _ => "",
            };
            let kind = match kind {
                properties::Kind::Image | properties::Kind::Url => "image",
                properties::Kind::Color | properties::Kind::String => "direct",
                _ => "typed",
            };
            return json!([sep, items, kind]);
        }
        let public = self.cssom_serialize_resolved(id, name, &value);
        if matches!(
            name,
            "border-top-left-radius"
                | "border-top-right-radius"
                | "border-bottom-right-radius"
                | "border-bottom-left-radius"
        ) {
            // CSS Backgrounds 3 #border-radius. Computed corners are
            // pairs, even when CSSOM can serialize equal radii just once.
            return json!(["", [public], "direct"]);
        }
        iterations(name, &public, false)
    }
}

// CSS Typed OM #reify-tokens and #reify-var. Keep the exact source
// between references. The parser supplies byte offsets at token
// boundaries, including those nested in a function or another fallback.
fn unparsed(text: &str) -> Option<Vec<Value>> {
    struct Parts {
        start: usize,
        list: Vec<Value>,
    }

    impl Parts {
        fn append(&mut self, text: &str, end: usize) {
            if self.start < end {
                self.list
                    .push(Value::String(text[self.start..end].to_owned()));
            }
        }
        fn scan(
            &mut self,
            text: &str,
            p: &mut Parser<'_>,
            depth: usize,
            left: &mut usize,
        ) -> Result<(), ParseError<()>> {
            if depth > 64 {
                return Err(ParseError::unexpected_token());
            }
            loop {
                let start = p.position().byte_index();
                let Ok(token) = p.next_including_whitespace_and_comments() else {
                    break;
                };
                match token {
                    Token::Function(name) if name.eq_ignore_ascii_case("var") => {
                        *left = left
                            .checked_sub(1)
                            .ok_or_else(ParseError::unexpected_token)?;
                        let entry = p.parse_nested_block(|args| {
                            let name = args.expect_ident_cloned()?;
                            if !name.starts_with("--") || name.len() == 2 {
                                return Err(ParseError::unexpected_token());
                            }
                            let fallback = if args.is_exhausted() {
                                Value::Null
                            } else {
                                args.expect_comma()?;
                                let mut rest = Parts {
                                    start: args.position().byte_index(),
                                    list: Vec::new(),
                                };
                                rest.scan(text, args, depth + 1, left)?;
                                rest.append(text, args.position().byte_index());
                                Value::Array(rest.list)
                            };
                            Ok(Value::Array(vec![
                                Value::String(super::properties::identifier_text(&name)),
                                fallback,
                            ]))
                        })?;
                        self.append(text, start);
                        self.list.push(entry);
                        self.start = p.position().byte_index();
                    }
                    Token::Function(_)
                    | Token::ParenthesisBlock
                    | Token::SquareBracketBlock
                    | Token::CurlyBracketBlock => {
                        p.parse_nested_block(|args| self.scan(text, args, depth + 1, left))?;
                    }
                    _ => {}
                }
            }
            Ok(())
        }
    }

    let mut parts = Parts {
        start: 0,
        list: Vec::new(),
    };
    parts
        .scan(text, &mut Parser::new(text), 0, &mut 16384)
        .ok()?;
    parts.append(text, text.len());
    Some(parts.list)
}

// #subdivide-into-iterations. Use top-level repetitions only. A
// comma inside an image or a quoted font name stays in its iteration.
pub(super) fn separator(name: &str) -> &'static str {
    match name {
        "animation"
        | "animation-name"
        | "animation-duration"
        | "animation-delay"
        | "animation-direction"
        | "animation-timing-function"
        | "animation-fill-mode"
        | "animation-play-state"
        | "animation-iteration-count"
        | "animation-composition"
        | "animation-timeline"
        | "animation-range"
        | "animation-range-start"
        | "animation-range-end"
        | "scroll-timeline"
        | "scroll-timeline-name"
        | "scroll-timeline-axis"
        | "view-timeline"
        | "view-timeline-name"
        | "view-timeline-axis"
        | "view-timeline-inset"
        | "timeline-scope"
        | "transition"
        | "transition-property"
        | "transition-duration"
        | "transition-delay"
        | "transition-timing-function"
        | "transition-behavior"
        | "background"
        | "background-position"
        | "background-position-x"
        | "background-position-y"
        | "background-image"
        | "background-size"
        | "background-attachment"
        | "background-origin"
        | "background-clip"
        | "background-repeat"
        | "background-repeat-x"
        | "background-repeat-y"
        | "background-blend-mode"
        | "mask"
        | "mask-image"
        | "mask-mode"
        | "mask-position"
        | "mask-repeat"
        | "mask-clip"
        | "mask-origin"
        | "mask-size"
        | "mask-composite"
        | "box-shadow"
        | "text-shadow"
        | "font-family"
        | "font-feature-settings"
        | "font-variation-settings"
        | "will-change" => ", ",
        "filter" | "backdrop-filter" | "counter-increment" | "counter-reset" | "counter-set" => " ",
        _ => "",
    }
}

fn space_list(name: &str, text: &str) -> Option<Vec<Value>> {
    let counter = name.starts_with("counter-");
    let mut p = Parser::new(text);
    let mut result = Vec::new();
    let mut from = None;
    loop {
        let start = p.position().byte_index();
        let Ok(token) = p.next_including_whitespace_and_comments() else {
            break;
        };
        if matches!(token, Token::WhiteSpace(_) | Token::Comment(_)) {
            continue;
        }
        // CSS Lists 3 #counter-reset. Keep an optional integer with its
        // name. Integers can also be expressed as math functions.
        let begins_item = !counter
            || matches!(token, Token::Ident(_))
            || matches!(token, Token::Function(value) if value.eq_ignore_ascii_case("reversed"));
        if begins_item && let Some(prev) = from.replace(start) {
            result.push(Value::from(text[prev..start].trim()));
        }
        if matches!(
            token,
            Token::Function(_)
                | Token::ParenthesisBlock
                | Token::SquareBracketBlock
                | Token::CurlyBracketBlock
        ) {
            p.parse_nested_block(|args| {
                while args.next_including_whitespace_and_comments().is_ok() {}
                Ok::<_, ParseError<()>>(())
            })
            .ok()?;
        }
    }
    result.push(Value::from(text[from?..].trim()));
    Some(result)
}

fn comma_list(text: &str) -> Vec<Value> {
    let mut p = Parser::new(text);
    let mut result = Vec::new();
    let mut from = 0;
    // Advancing the parser skips a whole unentered block, so use the
    // end offset of the delimiter instead of the previous cursor.
    while let Ok(token) = p.next_including_whitespace_and_comments() {
        if matches!(token, Token::Comma) {
            let end = p.position().byte_index();
            result.push(Value::from(text[from..end - 1].trim()));
            from = end;
        }
    }
    result.push(Value::from(text[from..].trim()));
    result
}

pub(super) fn iterations(property: &str, text: &str, validate: bool) -> Value {
    let custom = property.starts_with("--");
    if validate
        && (super::property_names(property).is_empty()
            || !super::properties::valid_substitutions(text)
            || !custom && !super::supports(property, text))
    {
        return Value::Null;
    }
    let sep = separator(property);
    let parts = if custom || super::has_substitution_function(text) {
        let Some(segments) = unparsed(text) else {
            return Value::Null;
        };
        vec![Value::Array(segments)]
    } else {
        match sep {
            ", " if text.contains(',') => comma_list(text),
            " " => space_list(property, text).unwrap_or_else(|| vec![Value::from(text)]),
            _ => vec![Value::from(text)],
        }
    };
    Value::Array(vec![Value::from(sep), Value::Array(parts)])
}

#[cfg(test)]
mod parts_tests {
    use super::*;
    #[test]
    fn typed_subdivision_keeps_delimiters_inside_components() {
        assert_eq!(
            comma_list("1s, calc(2s + min(1s, 3s)), 4s"),
            json!(["1s", "calc(2s + min(1s, 3s))", "4s"])
                .as_array()
                .unwrap()
                .as_slice()
        );
        assert_eq!(
            comma_list(r#""a,b", Family\,Name, "和字""#),
            vec![
                json!(r#""a,b""#),
                json!(r"Family\,Name"),
                json!(r#""和字""#)
            ]
        );
        assert_eq!(
            space_list("filter", "blur(2px) grayscale(1)").unwrap(),
            vec![json!("blur(2px)"), json!("grayscale(1)")]
        );
        assert_eq!(
            space_list("counter-reset", "one 2 reversed(two) calc(3 + 1) three").unwrap(),
            vec![
                json!("one 2"),
                json!("reversed(two) calc(3 + 1)"),
                json!("three")
            ]
        );
    }

    #[test]
    fn typed_unparsed_preserves_fallback_whitespace_and_empty_fallback() {
        let text = "calc(42px + var(--foo, 15em) + var(--bar, var(--far) + 15px))";
        assert_eq!(
            Value::Array(unparsed(text).unwrap()),
            json!([
                "calc(42px + ",
                ["--foo", [" 15em"]],
                " + ",
                ["--bar", [" ", ["--far", null], " + 15px"]],
                ")"
            ])
        );
        assert_eq!(
            Value::Array(unparsed(r#"var(--x,) "var(--a)" v\61r(--y)"#).unwrap()),
            json!([["--x", []], " \"var(--a)\" ", ["--y", null]])
        );
        assert!(unparsed("var(x)").is_none());
        assert!(unparsed("var(--x junk)").is_none());
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn typed_color_names_keep_keyword_identity_and_hex_opacity() {
        assert_eq!(named_color("bLuE", "i"), json!([0, 0, 255, 255]));
        assert_eq!(named_color("abcd", "h"), json!([170, 187, 204, 221]));
        assert_eq!(named_color("Canvas", "i"), "canvas");
        assert_eq!(named_color("currentColor", "i"), "currentcolor");
        assert_eq!(named_color("#123", "i"), Value::Null);
        assert_eq!(named_color("blue", "h"), Value::Null);
        assert_eq!(named_color("inherit", "i"), Value::Null);
    }

    #[test]
    fn typed_tokens_decode_escapes_and_preserve_double_precision() {
        assert_eq!(
            tokens(r" .123456789123em + 2e-2\70x /**/"),
            json!([
                ["n", 0.123456789123, "em"],
                " ",
                "+",
                " ",
                ["n", 0.02, "px"]
            ])
        );
        assert_eq!(tokens("/**/2px"), json!([["n", 2.0, "px"]]));
        assert_eq!(tokens("1number"), Value::Null);
        assert_eq!(tokens("1percent"), Value::Null);
        assert_eq!(tokens("1e999px"), Value::Null);
        assert_eq!(tokens("1%"), json!([["n", 1.0, "percent"]]));
        assert_eq!(tokens("calc(3px + (1rem * 2))")[0][2][4][1], "");
        assert_eq!(
            tokens(&format!("{}1px{}", "calc(".repeat(80), ")".repeat(80))),
            Value::Null
        );
    }
}
