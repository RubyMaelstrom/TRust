//! CSS Values 4 #calc-syntax, #calc-type-checking, #calc-computed-value and
//! #calc-serialize. Numeric dimensions survive intermediate products; a
//! length-percentage retains its percentage basis until used-value time.
use super::*;
use crate::layout2::value::{MathFn, Rounding, css_clamp, css_max, css_min};

// length, angle, time, frequency, resolution, flex, percentage
type Dim = [i8; 7];
const NUMBER: Dim = [0; 7];
const LENGTH: Dim = [1, 0, 0, 0, 0, 0, 0];
const ANGLE: Dim = [0, 1, 0, 0, 0, 0, 0];
const TIME: Dim = [0, 0, 1, 0, 0, 0, 0];
const FREQUENCY: Dim = [0, 0, 0, 1, 0, 0, 0];
const RESOLUTION: Dim = [0, 0, 0, 0, 1, 0, 0];
const FLEX: Dim = [0, 0, 0, 0, 0, 1, 0];
const PERCENT: Dim = [0, 0, 0, 0, 0, 0, 1];

#[derive(Clone, Debug)]
enum Node {
    Keyword(String),
    Value(f64, &'static str),
    Sum(Vec<Node>),
    Negate(Box<Node>),
    Product(Box<Node>, Box<Node>, bool),
    Function {
        name: String,
        args: Vec<Node>,
        no_clamp: bool,
    },
}

#[derive(Clone, Debug)]
struct Numeric {
    dim: Dim,
    node: Node,
    /// CSS Values 4 #calc-type-checking: the type's percent hint is
    /// "percent". A percentage that resolves against no other type keeps it
    /// through sums, products and the functions that add their argument
    /// types, so `sign(10%)` is a <number> that still contains a percentage.
    percent: bool,
}

pub(super) fn number(value: f64) -> String {
    if value == 0. {
        "0".into()
    } else if value.is_nan() {
        "NaN".into()
    } else if value == f64::INFINITY {
        "infinity".into()
    } else if value == f64::NEG_INFINITY {
        "-infinity".into()
    } else {
        // CSS Values 4 #numeric-types: fit the supported finite range rather
        // than emitting Rust's non-CSS `inf` spelling after a narrowing cast.
        let rounded = value.clamp(-f64::from(f32::MAX), f64::from(f32::MAX)) as f32;
        if rounded == 0. {
            f32::from_bits(1).copysign(value as f32).to_string()
        } else {
            rounded.to_string()
        }
    }
}

fn unit(dim: Dim) -> &'static str {
    match dim {
        NUMBER => "",
        LENGTH => "px",
        ANGLE => "deg",
        TIME => "s",
        RESOLUTION => "dppx",
        PERCENT => "%",
        FREQUENCY => "Hz",
        FLEX => "fr",
        _ => "",
    }
}

impl Node {
    /// CSS Values 4 #calc-simplification, Negate, is distinct from a
    /// product by -1. A subtraction keeps its sign in a serialized sum.
    fn negate(self) -> Self {
        match self {
            Self::Value(v, unit) => Self::Value(-v, unit),
            Self::Negate(child) => *child,
            Self::Sum(values) => Self::Sum(values.into_iter().map(Self::negate).collect()),
            child => Self::Negate(Box::new(child)),
        }
    }

    fn contains_percentage(&self) -> bool {
        match self {
            Self::Keyword(_) => false,
            Self::Negate(n) => n.contains_percentage(),
            Self::Value(_, u) => *u == "%",
            Self::Sum(v) | Self::Function { args: v, .. } => {
                v.iter().any(Self::contains_percentage)
            }
            Self::Product(a, b, _) => a.contains_percentage() || b.contains_percentage(),
        }
    }
    fn text(&self) -> String {
        match self {
            Self::Keyword(value) => value.clone(),
            Self::Negate(n) => format!("(-1 * {})", n.text()),
            Self::Value(v, u) if !v.is_finite() && !u.is_empty() => {
                format!("({} * 1{u})", number(*v))
            }
            Self::Value(v, u) => format!("{}{u}", number(*v)),
            Self::Sum(values) => {
                let mut out = String::new();
                for (index, value) in values.iter().enumerate() {
                    if index == 0 {
                        out.push_str(&value.text());
                    } else if let Self::Negate(child) = value {
                        out.push_str(" - ");
                        out.push_str(&child.text());
                    } else if let Self::Value(n, u) = value
                        && *n < 0.
                    {
                        out.push_str(&format!(" - {}{u}", number(-n)));
                    } else {
                        out.push_str(" + ");
                        out.push_str(&value.text());
                    }
                }
                format!("({out})")
            }
            Self::Product(a, b, divide) => format!(
                "({} {} {})",
                a.text(),
                if *divide { "/" } else { "*" },
                b.text()
            ),
            Self::Function {
                name,
                args,
                no_clamp,
            } => {
                let mut out = format!("{name}(");
                if *no_clamp {
                    out.push_str("no-clamp ");
                }
                for (index, arg) in args.iter().enumerate() {
                    if index != 0 {
                        out.push_str(", ");
                    }
                    // CSS Values 4 #calc-serialize step 5 removes one
                    // outer pair per argument. Retain nested operands.
                    let text = arg.text();
                    let bare = text.strip_prefix('(').and_then(|s| s.strip_suffix(')'));
                    out.push_str(bare.unwrap_or(&text));
                }
                out.push(')');
                out
            }
        }
    }
    fn computed_text(&self) -> String {
        match self {
            Self::Value(v, u) if !v.is_finite() => {
                if u.is_empty() {
                    format!("calc({})", number(*v))
                } else {
                    format!("calc({} * 1{u})", number(*v))
                }
            }
            Self::Value(..) | Self::Function { .. } => self.text(),
            _ => format!("calc{}", self.text()),
        }
    }
}

impl Numeric {
    /// CSS Values 4 #calc-simplification. A relative length awaiting
    /// its basis cannot take part in a numeric product or comparison.
    fn scalar(&self) -> Option<f64> {
        match self.node {
            Node::Value(_, unit) if self.dim == LENGTH && unit != "px" && unit != "%" => None,
            Node::Value(v, _) => Some(v),
            _ => None,
        }
    }

    fn literal(v: f64, dim: Dim, unit: &'static str) -> Self {
        Self {
            dim,
            node: Node::Value(v, unit),
            percent: dim == PERCENT,
        }
    }
    fn sum(self, other: Self, subtract: bool) -> Option<Self> {
        if self.dim != other.dim {
            return None;
        }
        let dim = self.dim;
        let percent = self.percent || other.percent;
        let mut values = match self.node {
            Node::Sum(values) => values,
            value => vec![value],
        };
        let other = if subtract {
            other.node.negate()
        } else {
            other.node
        };
        let others = match other {
            Node::Sum(values) => values,
            value => vec![value],
        };
        for value in others {
            if let Node::Value(n, u) = value {
                if let Some(Node::Value(old, _)) = values
                    .iter_mut()
                    .find(|v| matches!(v,Node::Value(_,old_unit) if *old_unit == u))
                {
                    *old += n;
                } else {
                    values.push(Node::Value(n, u));
                }
            } else {
                values.push(value);
            }
        }
        // Retain zero percentages: they still carry a used-value dependency.
        values.sort_by_key(|node| match node {
            Node::Value(_, u) => (0, *u),
            _ => (1, ""),
        });
        let node = if values.len() == 1 {
            values.pop()?
        } else {
            Node::Sum(values)
        };
        Some(Self { dim, node, percent })
    }
    /// Multiply (or divide) by a number. Division divides, rather than
    /// multiplying by a reciprocal, so `calc(-103 / -103)` is exactly 1 and
    /// IEEE-754 gives a zero divisor its signed infinity (#calc-ieee).
    fn scale(mut self, factor: f64, divide: bool) -> Self {
        let apply = |n: f64| if divide { n / factor } else { n * factor };
        self.node = match self.node {
            Node::Value(n, u) => Node::Value(apply(n), u),
            // Distribute only over a sum of numeric values. Functions
            // still waiting for a basis must remain inside the product.
            Node::Sum(v) if v.iter().all(|child| matches!(child, Node::Value(..))) => Node::Sum(
                v.into_iter()
                    .map(|n| {
                        Self {
                            dim: self.dim,
                            node: n,
                            percent: self.percent,
                        }
                        .scale(factor, divide)
                        .node
                    })
                    .collect(),
            ),
            Node::Product(mut n, right, false) if matches!(&*n, Node::Value(_, "")) => {
                if let Node::Value(v, _) = &mut *n {
                    *v = apply(*v);
                }
                Node::Product(n, right, false)
            }
            node if divide => {
                Node::Product(Box::new(node), Box::new(Node::Value(factor, "")), true)
            }
            node => Node::Product(Box::new(Node::Value(factor, "")), Box::new(node), false),
        };
        self
    }
    fn product(self, other: Self, divide: bool, hint: Option<Dim>) -> Option<Self> {
        let mut dim = NUMBER;
        for (i, d) in dim.iter_mut().enumerate() {
            *d = if divide {
                self.dim[i].checked_sub(other.dim[i])?
            } else {
                self.dim[i].checked_add(other.dim[i])?
            };
        }
        let percent = self.percent || other.percent;
        if let Node::Value(n, "") = other.node
            && other.dim == NUMBER
        {
            let mut scaled = self.scale(n, divide);
            scaled.dim = dim;
            scaled.percent = percent;
            return Some(scaled);
        }
        if !divide
            && let Node::Value(n, "") = self.node
            && self.dim == NUMBER
        {
            let mut scaled = other.scale(n, false);
            scaled.dim = dim;
            scaled.percent = percent;
            return Some(scaled);
        }
        if let (Some(a), Some(b)) = (self.scalar(), other.scalar())
            && (hint.is_none()
                || !self.node.contains_percentage() && !other.node.contains_percentage())
        {
            let mut product = Self::literal(if divide { a / b } else { a * b }, dim, unit(dim));
            product.percent = percent;
            return Some(product);
        }
        Some(Self {
            dim,
            node: Node::Product(Box::new(self.node), Box::new(other.node), divide),
            percent,
        })
    }
}

pub(super) fn parse<'i>(
    p: &mut Parser<'i>,
    kind: &Kind,
    ctx: &Context<'_>,
    depth: usize,
) -> ParseResult<String> {
    parse_range(p, kind, ctx, depth, f64::NEG_INFINITY, f64::INFINITY)
}

/// CSS Values 4 #calc-serialize, before computed-value time. Keep
/// calc() even when the tree simplifies to a single numeric value.
pub(in crate::dom) fn specified_math(text: &str, kind: &Kind) -> Option<String> {
    let mut parser = Parser::new(text);
    let text = specified_component(&mut parser, kind).ok()?;
    parser.expect_exhausted().ok()?;
    Some(text)
}

/// Consume exactly one calculation, including a nested function in a
/// transform list. Keep percentages and relative length dependencies
/// until the declaration is applied to an element.
pub(super) fn specified_component<'i>(p: &mut Parser<'i>, kind: &Kind) -> ParseResult<String> {
    let ctx = Context {
        preserve_relative_lengths: true,
        ..Context::validation()
    };
    let value = resolve(p, kind, &ctx, 0, f64::NEG_INFINITY, f64::INFINITY)?;
    Ok(match value {
        Node::Value(n, u) if n.is_finite() => format!("calc({}{u})", number(n)),
        _ => value.computed_text(),
    })
}

/// Apply a grammar's range only at its top-level numeric argument. A literal
/// outside that range is invalid; a calculation is clamped (CSS Values 4
/// #functional-numeric and #calc-ieee). Unresolved percentages keep their
/// calculation until the consuming property supplies a used-value basis.
pub(super) fn parse_range<'i>(
    p: &mut Parser<'i>,
    kind: &Kind,
    ctx: &Context<'_>,
    depth: usize,
    minimum: f64,
    maximum: f64,
) -> ParseResult<String> {
    // CSS Values 4 #resolution. A property disallows negative
    // resolutions. MQ4 #mq-range-context explicitly accepts them, so
    // the numeric evaluator uses the range selected by its caller.
    let minimum = if *kind == Kind::Resolution {
        minimum.max(0.)
    } else {
        minimum
    };
    Ok(resolve(p, kind, ctx, depth, minimum, maximum)?.computed_text())
}

/// The computed value of one numeric component of type `kind` as a single
/// number in its canonical unit (CSS Values 4 #calc-computed-value), range
/// checked like [`parse_range`]. `None` when it retains a percentage that
/// resolves against a used value.
pub(super) fn computed_number<'i>(
    p: &mut Parser<'i>,
    kind: &Kind,
    ctx: &Context<'_>,
    minimum: f64,
    maximum: f64,
) -> ParseResult<Option<f64>> {
    Ok(match resolve(p, kind, ctx, 0, minimum, maximum)? {
        Node::Value(n, unit) if unit != "%" || *kind == Kind::Percentage => Some(n),
        _ => None,
    })
}

fn resolve<'i>(
    p: &mut Parser<'i>,
    kind: &Kind,
    ctx: &Context<'_>,
    depth: usize,
    minimum: f64,
    maximum: f64,
) -> ParseResult<Node> {
    let hint = match kind {
        Kind::LengthPercentage => Some(LENGTH),
        Kind::AnglePercentage => Some(ANGLE),
        _ => None,
    };
    let state = p.state();
    let first = p.next()?.clone();
    let literal_integer = matches!(
        first,
        Token::Number {
            int_value: Some(_),
            ..
        }
    );
    let calculation = matches!(first, Token::Function(_));
    p.reset(&state);
    let mut value = value(p, ctx, hint, depth, false)?;
    let expected = match kind {
        Kind::Length | Kind::LengthPercentage => LENGTH,
        Kind::Percentage => PERCENT,
        Kind::Angle | Kind::AnglePercentage => ANGLE,
        Kind::Time => TIME,
        Kind::Resolution => RESOLUTION,
        Kind::Flex => FLEX,
        Kind::Number | Kind::Integer | Kind::NumberPercentage => NUMBER,
        _ => return Err(cssparser::ParseError::custom(())),
    };
    if matches!(kind, Kind::Length | Kind::LengthPercentage)
        && value.dim == NUMBER
        && matches!(value.node, Node::Value(0., ""))
    {
        // Unitless zero is a length only as a literal, not calc(0).
        if matches!(
            Parser::new(p.slice_from(state.position())).next(),
            Ok(Token::Number { value: 0., .. })
        ) {
            value = Numeric::literal(0., LENGTH, "px");
        }
    }
    // Typed OM #cssnumericvalue-match: where percentages are not allowed
    // (or are not resolved against numbers), a type with a percent hint
    // matches nothing, so `font-weight: sign(10%)` is invalid.
    if value.dim != expected
        || value.percent && !matches!(kind, Kind::Percentage | Kind::NumberPercentage)
    {
        return Err(cssparser::ParseError::custom(()));
    }
    // CSS Values 4 #calc-serialize: special values have a specified
    // representation. Censor and range-check only the computed result.
    if ctx.preserve_relative_lengths && calculation {
        return Ok(value.node);
    }
    if *kind == Kind::Integer {
        if !literal_integer && !calculation {
            return Err(cssparser::ParseError::custom(()));
        }
        if let Node::Value(n, u) = value.node {
            value.node = Node::Value((n + 0.5).floor(), u);
        }
    }
    if let Node::Value(n, u) = &mut value.node {
        if calculation && n.is_nan() {
            *n = 0.;
        }
        if !calculation && (*n < minimum || *n > maximum) {
            return Err(cssparser::ParseError::custom(()));
        }
        *n = n.clamp(minimum, maximum);
        let supported = f64::from(f32::MAX);
        if *u == "deg" && n.abs() > supported {
            // Overflowing angles clamp to a whole number of turns.
            *n = ((supported / 360.).floor() * 360.).copysign(*n);
        } else {
            *n = n.clamp(-supported, supported);
        }
    }
    Ok(value.node)
}

fn value<'i>(
    p: &mut Parser<'i>,
    ctx: &Context<'_>,
    hint: Option<Dim>,
    depth: usize,
    group: bool,
) -> ParseResult<Numeric> {
    if depth > MAX_DEPTH {
        return Err(cssparser::ParseError::custom(()));
    }
    // CSS Syntax 3 #consume-number. Preserve the precision of each
    // operand through unit conversion, including a lone dimension. A
    // literal angle and the same angle in min() must round identically.
    // The lexer has already validated the syntax and decoded escapes.
    p.skip_whitespace();
    let start = p.position();
    let token = p.next()?.clone();
    let precise = |rounded: f64, suffix: usize| {
        if !group && suffix == 0 {
            return rounded;
        }
        let raw = p.slice_from(start);
        raw.get(..raw.len().saturating_sub(suffix))
            .and_then(|s| s.parse::<f64>().ok())
            .unwrap_or(rounded)
    };
    let value = match token {
        Token::Number { value, .. } => Numeric::literal(precise(value.into(), 0), NUMBER, ""),
        Token::Percentage { unit_value, .. } => {
            let percent = precise(f64::from(unit_value) * 100., 1);
            if hint == Some(LENGTH)
                && let Some(basis) = ctx.inline_unit.and_then(|scale| scale("%"))
            {
                Numeric::literal(percent * basis, LENGTH, "px")
            } else {
                Numeric::literal(percent, hint.unwrap_or(PERCENT), "%")
            }
        }
        Token::Dimension {
            value, unit: raw, ..
        } => {
            let raw = raw.to_ascii_lowercase();
            let (scale, dim, unit) = match raw.as_str() {
                "deg" => (1., ANGLE, "deg"),
                "grad" => (0.9, ANGLE, "deg"),
                "rad" => (180. / std::f64::consts::PI, ANGLE, "deg"),
                "turn" => (360., ANGLE, "deg"),
                "s" => (1., TIME, "s"),
                "ms" => (0.001, TIME, "s"),
                "dppx" | "x" => (1., RESOLUTION, "dppx"),
                "dpi" => (1. / 96., RESOLUTION, "dppx"),
                "dpcm" => (2.54 / 96., RESOLUTION, "dppx"),
                "hz" => (1., [0, 0, 0, 1, 0, 0, 0], "Hz"),
                "khz" => (1000., [0, 0, 0, 1, 0, 0, 0], "Hz"),
                "fr" => (1., [0, 0, 0, 0, 0, 1, 0], "fr"),
                _ if ctx.preserve_relative_lengths && values::absolute_scale(&raw).is_none() => (
                    1.,
                    LENGTH,
                    values::length_unit(&raw).ok_or_else(|| cssparser::ParseError::custom(()))?,
                ),
                _ => (
                    values::length_scale(&raw, ctx)
                        .ok_or_else(|| cssparser::ParseError::custom(()))?,
                    LENGTH,
                    "px",
                ),
            };
            Numeric::literal(precise(f64::from(value), raw.len()) * scale, dim, unit)
        }
        Token::Ident(name) if group => {
            let n = match name.to_ascii_lowercase().as_str() {
                "e" => std::f64::consts::E,
                "pi" => std::f64::consts::PI,
                "infinity" => f64::INFINITY,
                "-infinity" => f64::NEG_INFINITY,
                "nan" => f64::NAN,
                _ => return Err(cssparser::ParseError::custom(())),
            };
            Numeric::literal(n, NUMBER, "")
        }
        Token::Function(name) => {
            p.parse_nested_block(|p| function(p, &name.to_ascii_lowercase(), ctx, hint, depth + 1))?
        }
        Token::ParenthesisBlock if group => {
            p.parse_nested_block(|p| sum(p, ctx, hint, depth + 1))?
        }
        _ => return Err(cssparser::ParseError::custom(())),
    };
    Ok(value)
}

fn product<'i>(
    p: &mut Parser<'i>,
    ctx: &Context<'_>,
    hint: Option<Dim>,
    depth: usize,
) -> ParseResult<Numeric> {
    let mut result = value(p, ctx, hint, depth, true)?;
    let mut count = 0;
    loop {
        let state = p.state();
        let divide = match p.next() {
            Ok(Token::Delim('*')) => false,
            Ok(Token::Delim('/')) => true,
            _ => {
                p.reset(&state);
                break;
            }
        };
        count += 1;
        if count > MAX_COMPONENTS {
            return Err(cssparser::ParseError::custom(()));
        }
        let rhs = value(p, ctx, hint, depth, true)?;
        result = result
            .product(rhs, divide, hint)
            .ok_or_else(|| cssparser::ParseError::custom(()))?;
    }
    Ok(result)
}

fn sum<'i>(
    p: &mut Parser<'i>,
    ctx: &Context<'_>,
    hint: Option<Dim>,
    depth: usize,
) -> ParseResult<Numeric> {
    let mut result = product(p, ctx, hint, depth)?;
    let mut count = 0;
    loop {
        let state = p.state();
        if !matches!(p.next_including_whitespace(), Ok(Token::WhiteSpace(_))) {
            p.reset(&state);
            break;
        }
        let subtract = match p.next() {
            Ok(Token::Delim('+')) => false,
            Ok(Token::Delim('-')) => true,
            _ => {
                p.reset(&state);
                break;
            }
        };
        if !matches!(p.next_including_whitespace(), Ok(Token::WhiteSpace(_))) {
            return Err(cssparser::ParseError::custom(()));
        }
        count += 1;
        if count > MAX_COMPONENTS {
            return Err(cssparser::ParseError::custom(()));
        }
        let rhs = product(p, ctx, hint, depth)?;
        result = result
            .sum(rhs, subtract)
            .ok_or_else(|| cssparser::ParseError::custom(()))?;
    }
    Ok(result)
}

fn function<'i>(
    p: &mut Parser<'i>,
    name: &str,
    ctx: &Context<'_>,
    hint: Option<Dim>,
    depth: usize,
) -> ParseResult<Numeric> {
    if name == "calc" {
        return sum(p, ctx, hint, depth);
    }
    let no_clamp =
        name == "progress" && p.try_parse(|p| p.expect_ident_matching("no-clamp")).is_ok();
    let mut strategy = Rounding::Nearest;
    // #round-func: an optional <rounding-strategy> keyword. Any other
    // identifier, such as the `infinity` constant, begins the first
    // calculation.
    if name == "round"
        && let Ok(rounding) = p.try_parse(|p| {
            let rounding = Rounding::parse(&p.expect_ident_cloned()?)
                .ok_or_else(|| cssparser::ParseError::custom(()))?;
            p.expect_comma()?;
            Ok::<_, cssparser::ParseError<()>>(rounding)
        })
    {
        strategy = rounding;
    }
    let mut args = p.parse_comma_separated(|p| {
        if name == "clamp" && p.try_parse(|p| p.expect_ident_matching("none")).is_ok() {
            Ok(None)
        } else {
            sum(p, ctx, hint, depth).map(Some)
        }
    })?;
    if args.is_empty() || args.len() > MAX_COMPONENTS {
        return Err(cssparser::ParseError::custom(()));
    }
    let none_bounds: Vec<_> = args.iter().map(Option::is_none).collect();
    if name == "clamp" {
        if args.len() != 3 || args[1].is_none() {
            return Err(cssparser::ParseError::custom(()));
        }
        let dim = args[1].as_ref().unwrap().dim;
        if args[0].is_none() {
            args[0] = Some(Numeric::literal(f64::NEG_INFINITY, dim, unit(dim)));
        }
        if args[2].is_none() {
            args[2] = Some(Numeric::literal(f64::INFINITY, dim, unit(dim)));
        }
    }
    let mut args: Vec<Numeric> = args
        .into_iter()
        .collect::<Option<_>>()
        .ok_or_else(|| cssparser::ParseError::custom(()))?;
    let density = ctx
        .dom
        .map_or(1., |dom| f64::from(dom.device_pixel_ratio()).max(0.001));
    let line_width = name == "round" && strategy == Rounding::LineWidth;
    if line_width && args[0].dim != LENGTH {
        return Err(cssparser::ParseError::custom(()));
    }
    let snap_only = line_width && args.len() == 1;
    if snap_only {
        args.push(Numeric::literal(1. / density, LENGTH, "px"));
    }
    if name == "round" && args.len() == 1 && args[0].dim == NUMBER {
        args.push(Numeric::literal(1., NUMBER, ""));
    }
    let same = args.iter().all(|a| a.dim == args[0].dim);
    let count = args.len();
    let input_dim = args[0].dim;
    // #calc-type-checking: functions whose type adds their arguments' types
    // (or, for sign(), is made consistent with it) keep a percent hint; the
    // trigonometric and exponential functions have fixed types.
    let percent = match name {
        "asin" | "acos" | "atan" | "atan2" | "sin" | "cos" | "tan" | "pow" | "sqrt" | "exp"
        | "log" => false,
        _ => args.iter().any(|arg| arg.percent),
    };
    let dim = match name {
        "min" | "max" | "hypot" if same => input_dim,
        "clamp" if same && count == 3 => input_dim,
        "round" | "mod" | "rem" if same && count == 2 => input_dim,
        "abs" if count == 1 => input_dim,
        "sign" if count == 1 => NUMBER,
        "progress" if count == 3 && same && crate::layout2::value::progress_type(input_dim) => {
            NUMBER
        }
        "sin" | "cos" | "tan" if count == 1 && matches!(input_dim, NUMBER | ANGLE) => NUMBER,
        "asin" | "acos" | "atan" if count == 1 && input_dim == NUMBER => ANGLE,
        "atan2" if same && count == 2 => ANGLE,
        "pow" if same && count == 2 && input_dim == NUMBER => NUMBER,
        "sqrt" | "exp" if count == 1 && input_dim == NUMBER => NUMBER,
        "log" if same && (count == 1 || count == 2) && input_dim == NUMBER => NUMBER,
        _ => return Err(cssparser::ParseError::custom(())),
    };
    let constants: Option<Vec<_>> = args.iter().map(Numeric::scalar).collect();
    if let Some(v) = constants
        && (hint.is_none() || !args.iter().any(|a| a.node.contains_percentage()))
    {
        let a = v[0];
        let b = v.get(1).copied().unwrap_or(0.);
        let n = if v.iter().any(|v| v.is_nan()) {
            f64::NAN
        } else {
            match name {
                // #calc-ieee: 0⁻ is less than 0⁺.
                "min" => v.iter().copied().fold(f64::INFINITY, css_min),
                "max" => v.iter().copied().fold(f64::NEG_INFINITY, css_max),
                "clamp" => css_clamp(a, b, v[2]),
                _ => {
                    let degrees = input_dim == ANGLE;
                    let function = match name {
                        "round" => MathFn::Round(strategy),
                        "mod" => MathFn::Mod,
                        "rem" => MathFn::Rem,
                        "abs" => MathFn::Abs,
                        "sign" => MathFn::Sign,
                        "progress" => MathFn::Progress { clamp: !no_clamp },
                        "hypot" => MathFn::Hypot,
                        "sin" => MathFn::Sin { degrees },
                        "cos" => MathFn::Cos { degrees },
                        "tan" => MathFn::Tan { degrees },
                        "asin" => MathFn::Asin,
                        "acos" => MathFn::Acos,
                        "atan" => MathFn::Atan,
                        "atan2" => MathFn::Atan2,
                        "pow" => MathFn::Pow,
                        "sqrt" => MathFn::Sqrt,
                        "exp" => MathFn::Exp,
                        "log" => MathFn::Log,
                        _ => unreachable!(),
                    };
                    // A lone `line-width` argument is snapped, not stepped.
                    let args = if snap_only { &v[..1] } else { &v[..] };
                    function.eval(args, density)
                }
            }
        };
        let mut result = Numeric::literal(n, dim, unit(dim));
        result.percent = percent;
        return Ok(result);
    }
    // CSS Values 4 #calc-simplification, Min and Max. Only merge
    // magnitudes that have a known common basis. A percentage in a
    // length context must wait for used-value time.
    if matches!(name, "min" | "max") {
        let mut reduced: Vec<Numeric> = Vec::with_capacity(args.len());
        for arg in args {
            if let Node::Value(n, unit) = &arg.node
                && (*unit != "%" || hint.is_none())
                && let Some(Numeric {
                    node: Node::Value(old, _),
                    ..
                }) = reduced
                    .iter_mut()
                    .find(|v| matches!(&v.node, Node::Value(_, u) if u == unit))
            {
                *old = if name == "min" {
                    css_min(*old, *n)
                } else {
                    css_max(*old, *n)
                };
            } else {
                reduced.push(arg);
            }
        }
        if reduced.len() == 1 {
            let mut only = reduced.pop().unwrap();
            only.percent = percent;
            return Ok(only);
        }
        args = reduced;
    }
    let mut nodes: Vec<_> = args
        .into_iter()
        .enumerate()
        .map(|(i, a)| {
            if none_bounds.get(i) == Some(&true) {
                Node::Keyword("none".into())
            } else {
                a.node
            }
        })
        .collect();
    if snap_only {
        nodes.pop();
    }
    let name = if name == "round" {
        nodes.insert(0, Node::Keyword(strategy.keyword().into()));
        "round"
    } else {
        name
    };
    Ok(Numeric {
        dim,
        node: Node::Function {
            name: name.to_owned(),
            args: nodes,
            no_clamp,
        },
        percent,
    })
}
