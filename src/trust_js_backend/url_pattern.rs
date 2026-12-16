//! URL Pattern (WHATWG 737de6289d), "Create", "Match" and processing
//! URLPatternInit. The library handles URL canonicalization and grammar.
//! Return compiled component sources to the owning TRust JS realm so
//! regular expressions use ECMAScript Unicode sets and built-in exec.
use super::{Ctx, Value, ValueKind};
use urlpattern::{
    RegexSyntax, UrlPattern, UrlPatternInit, UrlPatternMatchInput, UrlPatternOptions,
    matcher::InnerMatcher, regexp::RegExp,
};

/// The parser itself needs only a yes/no answer when determining whether
/// the protocol component matches a special scheme. For that check, use
/// the same isolated ECMAScript v-mode matcher as HTML input patterns.
/// The caller validates *all* generated patterns before publishing them.
#[derive(Debug)]
struct Source(String);

impl RegExp for Source {
    fn syntax() -> RegexSyntax {
        RegexSyntax::EcmaScript
    }

    fn parse(pattern: &str, _flags: &str, _force_eval: bool) -> Result<Self, ()> {
        Ok(Self(pattern.to_owned()))
    }

    fn matches<'a>(&self, text: &'a str) -> Option<Vec<Option<&'a str>>> {
        crate::pattern_regexp::pattern_matches(&self.0, text)?.then(Vec::new)
    }

    fn pattern_string(&self) -> &str {
        &self.0
    }
}

// The prelude already converted Web IDL dictionaries in member order.
// These are null-prototype records, never page objects or their accessors.
fn dictionary<'s>(ctx: &mut Ctx<'s>, object: &Value<'s>) -> Option<UrlPatternInit> {
    let mut field = |name: &str| {
        ctx.member_get(object, name)
            .ok()?
            .as_text()
            .map(|s| s.into_owned())
    };
    Some(UrlPatternInit {
        protocol: field("protocol"),
        username: field("username"),
        password: field("password"),
        hostname: field("hostname"),
        port: field("port"),
        pathname: field("pathname"),
        search: field("search"),
        hash: field("hash"),
        base_url: field("baseURL")
            .map(|text| url::Url::parse(&text))
            .transpose()
            .ok()?,
    })
}

/// "Process a URLPatternInit" escapes the base directory *before* appending
/// a relative pattern. urlpattern 0.6 only escapes inherited components.
fn resolve_pattern_path(init: &mut UrlPatternInit) {
    let (Some(base), Some(path)) = (&init.base_url, &mut init.pathname) else {
        return;
    };
    if base.cannot_be_a_base()
        || path.starts_with('/')
        || path.starts_with("\\/")
        || path.starts_with("{/")
    {
        return;
    }
    let Some((directory, _)) = base.path().rsplit_once('/') else {
        return;
    };
    let mut result = String::with_capacity(directory.len() + 1 + path.len());
    for c in directory.chars() {
        if matches!(c, '+' | '*' | '?' | ':' | '{' | '}' | '(' | ')' | '\\') {
            result.push('\\');
        }
        result.push(c);
    }
    result.push('/');
    result.push_str(path);
    *path = result;
}

/// Flat quadruples in component order: pattern text, anchored source,
/// group names, and whether the component has custom regexp groups.
/// A null group list denotes an exact literal in place of the source.
fn compile<'s>(ctx: &Ctx<'s>, mut init: UrlPatternInit, ignore_case: bool) -> Option<Value<'s>> {
    resolve_pattern_path(&mut init);
    let p = UrlPattern::<Source>::parse(
        init,
        UrlPatternOptions {
            regex_syntax: RegexSyntax::EcmaScript,
            ignore_case,
        },
    )
    .ok()?;
    let mut output = Vec::with_capacity(32);
    for component in [
        p.protocol, p.username, p.password, p.hostname, p.port, p.pathname, p.search, p.hash,
    ] {
        output.push(ctx.string(component.pattern_string));
        if !component.matcher.ignore_case
            && let InnerMatcher::Literal { literal } = component.matcher.inner
        {
            let mut text = component.matcher.prefix;
            text.push_str(&literal);
            text.push_str(&component.matcher.suffix);
            output.push(ctx.string(text));
            output.push(Value::Null);
        } else {
            output.push(ctx.string(component.regexp.ok()?.0));
            output.push(
                ctx.make_array(
                    component
                        .group_name_list
                        .into_iter()
                        .map(|s| ctx.string(s))
                        .collect(),
                ),
            );
        }
        output.push(Value::Bool(component.has_regexp_group));
    }
    Some(ctx.make_array(output))
}

fn prepare<'s>(ctx: &mut Ctx<'s>, args: &[Value<'s>]) -> Option<Value<'s>> {
    let input = args.first()?;
    let base = args
        .get(1)
        .and_then(Value::as_text)
        .map(|s| url::Url::parse(&s))
        .transpose()
        .ok()?;
    let construct = args.get(2).and_then(|v| match v.kind() {
        ValueKind::Bool(b) => Some(b),
        _ => None,
    });
    if let Some(ignore_case) = construct {
        let init = if let Some(text) = input.as_text() {
            UrlPatternInit::parse_constructor_string::<Source>(&text, base).ok()?
        } else {
            dictionary(ctx, input)?
        };
        return compile(ctx, init, ignore_case);
    }
    let value = if let Some(text) = input.as_text() {
        UrlPatternMatchInput::Url(
            url::Url::options()
                .base_url(base.as_ref())
                .parse(&text)
                .ok()?,
        )
    } else {
        UrlPatternMatchInput::Init(dictionary(ctx, input)?)
    };
    let v = urlpattern::quirks::parse_match_input(value)?;
    Some(
        ctx.make_array(
            [
                v.protocol, v.username, v.password, v.hostname, v.port, v.pathname, v.search,
                v.hash,
            ]
            .into_iter()
            .map(|s| ctx.string(s))
            .collect(),
        ),
    )
}

pub(super) fn operation<'s>(
    ctx: &mut Ctx<'s>,
    _this: Value<'s>,
    args: &[Value<'s>],
) -> Result<Value<'s>, Value<'s>> {
    Ok(prepare(ctx, args).unwrap_or(Value::Null))
}
