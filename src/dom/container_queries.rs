//! CSS Conditional 5 size and custom-property style queries. Conditions stay attached to rules: they
//! are evaluated against each subject's eligible ancestor, never the viewport.
use super::*;

/// Observed size reads, including currently false queries and containers
/// whose principal box has not been laid out yet. A size change invalidates
/// its readers and their inheriting descendants. Stale edges are conservative;
/// a broad style revision resets them. Bound the graph and fall back to full
/// invalidation if an adversarial page exceeds the budget.
#[derive(Default)]
pub(super) struct Dependencies {
    epoch: u64,
    readers: FxHashMap<NodeId, FxHashMap<NodeId, u8>>,
    /// Reverse edges make retiring a nursery subject proportional to its own dependencies.
    subjects: FxHashMap<NodeId, FxHashSet<NodeId>>,
    edges: usize,
    broad: bool,
    units: bool,
}

impl Dependencies {
    const MAX_EDGES: usize = 65_536;

    pub(super) fn retain_nodes(&mut self, live: &dyn Fn(NodeId) -> bool) {
        self.edges = 0;
        self.readers.retain(|&container, readers| {
            if !live(container) {
                return false;
            }
            readers.retain(|&subject, _| live(subject));
            if readers.capacity() > readers.len().saturating_mul(4).max(64) {
                readers.shrink_to(readers.len().saturating_mul(2));
            }
            self.edges += readers.len();
            !readers.is_empty()
        });
        if self.readers.capacity() > self.readers.len().saturating_mul(4).max(64) {
            self.readers.shrink_to(self.readers.len().saturating_mul(2));
        }
        self.subjects = FxHashMap::default();
        for (&container, readers) in &self.readers {
            for &subject in readers.keys() {
                self.subjects.entry(subject).or_default().insert(container);
            }
        }
    }

    pub(super) fn remove_node(&mut self, id: NodeId) {
        if let Some(readers) = self.readers.remove(&id) {
            self.edges -= readers.len();
            for subject in readers.keys() {
                if let Some(containers) = self.subjects.get_mut(subject) {
                    containers.remove(&id);
                    if containers.is_empty() {
                        self.subjects.remove(subject);
                    } else if containers.capacity() > containers.len().saturating_mul(4).max(64) {
                        containers.shrink_to(containers.len().saturating_mul(2));
                    }
                }
            }
        }
        if let Some(containers) = self.subjects.remove(&id) {
            for container in containers {
                if let Some(readers) = self.readers.get_mut(&container) {
                    self.edges -= usize::from(readers.remove(&id).is_some());
                    if readers.is_empty() {
                        self.readers.remove(&container);
                    } else if readers.capacity() > readers.len().saturating_mul(4).max(64) {
                        readers.shrink_to(readers.len().saturating_mul(2));
                    }
                }
            }
        }
        if self.readers.capacity() > self.readers.len().saturating_mul(4).max(64) {
            self.readers.shrink_to(self.readers.len().saturating_mul(2));
        }
        if self.subjects.capacity() > self.subjects.len().saturating_mul(4).max(64) {
            self.subjects
                .shrink_to(self.subjects.len().saturating_mul(2));
        }
    }

    fn read(&mut self, epoch: u64, subject: NodeId, container: NodeId, axes: u8) {
        if self.epoch != epoch {
            *self = Self {
                epoch,
                ..Default::default()
            };
        }
        if self.broad {
            return;
        }
        let readers = self.readers.entry(container).or_default();
        match readers.entry(subject) {
            std::collections::hash_map::Entry::Occupied(mut entry) => *entry.get_mut() |= axes,
            std::collections::hash_map::Entry::Vacant(entry) => {
                entry.insert(axes);
                self.subjects.entry(subject).or_default().insert(container);
                self.edges += 1;
            }
        }
        if self.edges > Self::MAX_EDGES {
            self.readers = FxHashMap::default();
            self.subjects = FxHashMap::default();
            self.edges = 0;
            self.broad = true;
        }
    }

    pub(super) fn retained_bytes(&self) -> usize {
        self.readers.capacity() * std::mem::size_of::<(NodeId, FxHashMap<NodeId, u8>)>()
            + self.subjects.capacity() * std::mem::size_of::<(NodeId, FxHashSet<NodeId>)>()
            + self
                .subjects
                .values()
                .map(|s| s.capacity() * std::mem::size_of::<NodeId>())
                .sum::<usize>()
            + self
                .readers
                .values()
                .map(|r| r.capacity() * std::mem::size_of::<(NodeId, u8)>())
                .sum::<usize>()
    }
}

#[derive(Clone, Debug)]
pub(super) struct Query {
    alternatives: Vec<(Option<String>, Condition)>,
    base: Option<url::Url>,
}

#[derive(Clone, Debug)]
enum Condition {
    Not(Box<Self>),
    And(Vec<Self>),
    Or(Vec<Self>),
    Feature(String),
    StyleProperty { name: String, value: Option<String> },
    Unknown,
}

/// CSS Conditional 5 #the-csscontainerrule-interface. Serialize recognized
/// style functions without altering unknown extensions or custom-property data.
pub(super) fn serialize_prelude(text: &str) -> Cow<'_, str> {
    if !text
        .bytes()
        .any(|byte| byte.is_ascii_uppercase() || byte == b'\\')
    {
        return Cow::Borrowed(text);
    }

    fn collect(
        parser: &mut cssparser::Parser<'_>,
        replacements: &mut Vec<std::ops::Range<usize>>,
        depth: usize,
    ) {
        use cssparser::Token;
        loop {
            let start = parser.position();
            match parser.next_including_whitespace_and_comments() {
                Ok(Token::Function(name)) if name.eq_ignore_ascii_case("style") => {
                    let end = parser.position();
                    let canonical = parser.slice(start..end) == "style(";
                    if let Ok(condition) =
                        parser.parse_nested_block(|body| Condition::style_body(body, 0))
                        && !canonical
                        && condition.axes().is_some()
                    {
                        replacements.push(start.byte_index()..end.byte_index());
                    }
                }
                Ok(Token::ParenthesisBlock) if depth < 64 => {
                    let _ = parser.parse_nested_block::<_, _, ()>(|body| {
                        collect(body, replacements, depth + 1);
                        Ok(())
                    });
                }
                Ok(
                    Token::Function(_)
                    | Token::ParenthesisBlock
                    | Token::SquareBracketBlock
                    | Token::CurlyBracketBlock,
                ) => {
                    // Leave the contents of other functions and data blocks unmodified.
                    let _ = parser.parse_nested_block::<_, _, ()>(|_| Ok(()));
                }
                Ok(_) => {}
                Err(_) => break,
            }
        }
    }

    let mut replacements = Vec::new();
    collect(&mut cssparser::Parser::new(text), &mut replacements, 0);
    if replacements.is_empty() {
        return Cow::Borrowed(text);
    }
    let mut out = String::with_capacity(text.len());
    let mut start = 0;
    for range in replacements {
        out.push_str(&text[start..range.start]);
        out.push_str("style(");
        start = range.end;
    }
    out.push_str(&text[start..]);
    Cow::Owned(out)
}

fn valid_container_name(name: &str) -> bool {
    !["and", "not", "or", "none", "default"]
        .iter()
        .any(|word| name.eq_ignore_ascii_case(word))
        && wide_keyword(name).is_none()
}

/// CSS Conditional 5 #container-rule: validate the list's outer grammar
/// before allowing any names defined in the block into the document. An
/// unfamiliar function is a general-enclosed query and can evaluate unknown.
pub(super) fn valid_prelude(text: &str) -> bool {
    use cssparser::{Parser, Token};

    fn term(p: &mut Parser<'_>) -> Result<(), cssparser::ParseError<()>> {
        match p.next()? {
            Token::ParenthesisBlock | Token::Function(_) => Ok(()),
            _ => Err(cssparser::ParseError::custom(())),
        }
    }

    let mut parser = Parser::new(text);
    parser
        .parse_comma_separated(|p| {
            let named = p
                .try_parse(|p| -> Result<_, cssparser::ParseError<()>> {
                    let ident = p.expect_ident()?;
                    if !valid_container_name(ident) {
                        Err(cssparser::ParseError::custom(()))
                    } else {
                        Ok(())
                    }
                })
                .is_ok();
            if named && p.is_exhausted() {
                return Ok(());
            }
            if p.try_parse(|p| p.expect_ident_matching("not")).is_ok() {
                return term(p);
            }
            term(p)?;
            if p.is_exhausted() {
                return Ok(());
            }
            let op = p.expect_ident_cloned()?;
            if !op.eq_ignore_ascii_case("and") && !op.eq_ignore_ascii_case("or") {
                return Err(cssparser::ParseError::custom(()));
            }
            term(p)?;
            while !p.is_exhausted() {
                p.expect_ident_matching(&op)?;
                term(p)?;
            }
            Ok(())
        })
        .is_ok()
}

impl Query {
    pub(super) fn parse(text: &str, base: Option<&url::Url>) -> Self {
        Self {
            alternatives: split_top_level(text, ',')
                .into_iter()
                .map(|text| {
                    let text = text.trim();
                    // A style() function is the query, whereas an identifier
                    // (even `style`) can name the preceding container.
                    let mut parser = cssparser::Parser::new(text);
                    let (name, condition) = parser
                        .expect_ident_cloned()
                        .ok()
                        .filter(|name| valid_container_name(name))
                        .map_or((None, text), |name| {
                            (
                                Some(name.to_string()),
                                &text[parser.position().byte_index()..],
                            )
                        });
                    (name, Condition::parse(condition, false, 0))
                })
                .collect(),
            base: base.cloned(),
        }
    }

    pub(super) fn matches(&self, dom: &Dom, subject: NodeId, pseudo: bool) -> bool {
        self.alternatives.iter().any(|(name, condition)| {
            let Some(axes) = condition.axes() else {
                return false;
            };
            let mut ancestor = if pseudo {
                Some(subject)
            } else {
                dom.style_parent(subject)
            };
            while let Some(node) = ancestor {
                ancestor = dom.style_parent(node);
                if dom.tag_name(node).is_none() {
                    continue;
                }
                if name.as_ref().is_some_and(|name| {
                    !dom.computed_value_resolved(node, "container-name")
                        .is_some_and(|names| names.split_whitespace().any(|n| n == name))
                }) {
                    continue;
                }
                // CSS Conditional 5 #container-queries: every ancestor
                // element can be a style container, even without a box.
                // Additional size features still select one container
                // eligible for all their queried axes.
                if axes == 0 {
                    return condition.eval(dom, node, None, self.base.as_ref()) == Some(true);
                }
                let kind = dom.size_container_kind(node);
                if kind == 0 || (axes & 2 != 0 && kind != 2) {
                    continue;
                }
                dom.record_container_read(subject, node, axes, false);
                // No principal box (display:none/contents etc.) is not a size container.
                let size = dom.container_sizes.borrow().get(&node).copied();
                if let Some(size) = size {
                    return condition.eval(dom, node, Some(size), self.base.as_ref()) == Some(true);
                }
            }
            false
        })
    }

    pub(super) fn retained_bytes(&self) -> usize {
        self.base.as_ref().map_or(0, |base| base.as_str().len())
            + self.alternatives.capacity() * std::mem::size_of::<(Option<String>, Condition)>()
            + self
                .alternatives
                .iter()
                .map(|(n, c)| n.as_ref().map_or(0, String::capacity) + c.retained_bytes())
                .sum::<usize>()
    }
}

impl Condition {
    fn parse(text: &str, in_style: bool, depth: usize) -> Self {
        if depth > 64 {
            return Self::Unknown;
        }
        let text = text.trim();
        if in_style && let Some(property) = Self::style_property(text) {
            return property;
        }
        let parts = split_top_level_ws(text);
        let parse_term = |term: &str| Self::parse_term(term, in_style, depth + 1);
        match parts.as_slice() {
            [term] => parse_term(term),
            [keyword, term] if keyword.eq_ignore_ascii_case("not") => {
                Self::Not(Box::new(parse_term(term)))
            }
            [first, operator, ..] if parts.len() >= 3 && !parts.len().is_multiple_of(2) => {
                let and = operator.eq_ignore_ascii_case("and");
                if (!and && !operator.eq_ignore_ascii_case("or"))
                    || !parts[1..]
                        .as_chunks::<2>()
                        .0
                        .iter()
                        .all(|pair| pair[0].eq_ignore_ascii_case(operator))
                {
                    return Self::Unknown;
                }
                let conditions = std::iter::once(*first)
                    .chain(parts[2..].iter().step_by(2).copied())
                    .map(parse_term)
                    .collect();
                if and {
                    Self::And(conditions)
                } else {
                    Self::Or(conditions)
                }
            }
            _ => Self::Unknown,
        }
    }

    fn parse_term(text: &str, in_style: bool, depth: usize) -> Self {
        if !cssom::valid_value(text) {
            return Self::Unknown;
        }
        if let Some(inner) = text.strip_prefix('(').and_then(|s| s.strip_suffix(')')) {
            let condition = Self::parse(inner, in_style, depth);
            return if !in_style && matches!(condition, Self::Unknown) {
                Self::Feature(inner.trim().to_owned())
            } else {
                condition
            };
        }
        if !in_style {
            let mut parser = cssparser::Parser::new(text);
            if parser.expect_function_matching("style").is_ok()
                && let Ok(condition) =
                    parser.parse_nested_block(|body| Self::style_body(body, depth))
                && parser.is_exhausted()
            {
                return condition;
            }
        }
        Self::Unknown
    }

    fn style_body(
        body: &mut cssparser::Parser<'_>,
        depth: usize,
    ) -> Result<Self, cssparser::ParseError<()>> {
        let start = body.position();
        body.expect_no_error_token()?;
        Ok(Self::parse(body.slice_from(start), true, depth))
    }

    fn style_property(text: &str) -> Option<Self> {
        let mut parser = cssparser::Parser::new(text);
        let name = parser.expect_ident_cloned().ok()?;
        if !name.starts_with("--") || name == "--" {
            return None;
        }
        if parser.is_exhausted() {
            return Some(Self::StyleProperty {
                name: name.to_string(),
                value: None,
            });
        }
        // A plain style feature uses CSS Syntax 3 #consume-declaration,
        // including removal of its priority marker from the comparison value.
        let (name, value, _) = parse_decl(text)?;
        if !cssom::valid_value(&value) {
            return None;
        }
        let mut input = cssparser::Parser::new(&value);
        while let Ok(token) = input.next() {
            if matches!(token, cssparser::Token::Delim('<' | '>' | '=')) {
                return None;
            }
        }
        drop(input);
        Some(Self::StyleProperty {
            name,
            value: Some(value),
        })
    }

    fn axes(&self) -> Option<u8> {
        match self {
            Self::Unknown => None,
            Self::StyleProperty { .. } => Some(0),
            Self::Not(c) => c.axes(),
            Self::And(cs) | Self::Or(cs) => cs.iter().try_fold(0, |mask, c| Some(mask | c.axes()?)),
            Self::Feature(s) => s
                .split(|c: char| c.is_whitespace() || matches!(c, ':' | '<' | '>' | '='))
                .find_map(|t| {
                    feature_axis(t.trim_start_matches("min-").trim_start_matches("max-"))
                }),
        }
    }

    fn eval(
        &self,
        dom: &Dom,
        node: NodeId,
        size: Option<[f32; 2]>,
        base: Option<&url::Url>,
    ) -> Option<bool> {
        match self {
            Self::Unknown => None,
            Self::StyleProperty { name, value } => {
                Some(ComputeView(dom).matches_custom_style(node, name, value.as_deref(), base))
            }
            Self::Not(c) => c.eval(dom, node, size, base).map(|v| !v),
            Self::And(cs) => {
                let values: Vec<_> = cs.iter().map(|c| c.eval(dom, node, size, base)).collect();
                if values.contains(&Some(false)) {
                    Some(false)
                } else if values.contains(&None) {
                    None
                } else {
                    Some(true)
                }
            }
            Self::Or(cs) => {
                let values: Vec<_> = cs.iter().map(|c| c.eval(dom, node, size, base)).collect();
                if values.contains(&Some(true)) {
                    Some(true)
                } else if values.contains(&None) {
                    None
                } else {
                    Some(false)
                }
            }
            Self::Feature(text) => feature_eval(dom, node, size?, text),
        }
    }

    fn retained_bytes(&self) -> usize {
        match self {
            Self::Unknown => 0,
            Self::Not(c) => std::mem::size_of::<Self>() + c.retained_bytes(),
            Self::Feature(s) => s.capacity(),
            Self::StyleProperty { name, value } => {
                name.capacity() + value.as_ref().map_or(0, String::capacity)
            }
            Self::And(cs) | Self::Or(cs) => {
                cs.capacity() * std::mem::size_of::<Self>()
                    + cs.iter().map(Self::retained_bytes).sum::<usize>()
            }
        }
    }
}

fn feature_axis(name: &str) -> Option<u8> {
    match name {
        "width" | "inline-size" => Some(1),
        "height" | "block-size" => Some(2),
        "aspect-ratio" | "orientation" => Some(3),
        _ => None,
    }
}

fn feature_eval(dom: &Dom, node: NodeId, size: [f32; 2], text: &str) -> Option<bool> {
    let feature = |name: &str| match name {
        "width" | "inline-size" => Some(size[0]),
        "height" | "block-size" => Some(size[1]),
        "aspect-ratio" => Some(size[0] / size[1]),
        _ => None,
    };
    let value = |text: &str, ratio: bool| {
        let text = dom.resolve_vars(node, text);
        if ratio {
            media_queries::container_ratio(&text, dom.viewport_px())
        } else {
            // CSS Conditional 5 #size-container: evaluate relative lengths
            // in the queried container's context.
            let text =
                properties::resolve_contextual_font_units(&ComputeView(dom), node, None, "", &text)
                    .unwrap_or(text);
            crate::layout2::container_query_length(dom, node, &text)
        }
    };
    if let Some((name, operand)) = text.split_once(':') {
        let name = name.trim();
        if name == "orientation" {
            return match operand.trim() {
                "portrait" => Some(size[1] >= size[0]),
                "landscape" => Some(size[0] > size[1]),
                _ => None,
            };
        }
        let (name, comparison) = if let Some(n) = name.strip_prefix("min-") {
            (n, ">=")
        } else if let Some(n) = name.strip_prefix("max-") {
            (n, "<=")
        } else {
            (name, "=")
        };
        return compare(
            feature(name)?,
            value(operand.trim(), name == "aspect-ratio")?,
            comparison,
        );
    }
    if !text.contains(['<', '>', '=']) {
        return Some(feature(text.trim())? != 0.);
    }
    let mut operands = Vec::new();
    let mut operators = Vec::new();
    let mut start = 0;
    let mut chars = text.char_indices().peekable();
    let mut depth = 0;
    while let Some((i, c)) = chars.next() {
        if c == '(' {
            depth += 1;
        }
        if c == ')' {
            depth -= 1;
        }
        if depth == 0 && matches!(c, '<' | '>' | '=') {
            operands.push(text[start..i].trim());
            let mut end = i + 1;
            if c != '=' && chars.peek().is_some_and(|(_, c)| *c == '=') {
                chars.next();
                end += 1;
            }
            operators.push(&text[i..end]);
            start = end;
        }
    }
    operands.push(text[start..].trim());
    if operators.is_empty() || operators.len() > 2 {
        return None;
    }
    if operators.len() == 2
        && (!operators[0].starts_with(operators[1].chars().next()?) || operators[0] == "=")
    {
        return None;
    }
    let feature_index = operands.iter().position(|n| feature(n).is_some())?;
    if operands.iter().filter(|n| feature(n).is_some()).count() != 1
        || (operators.len() == 2 && feature_index != 1)
    {
        return None;
    }
    let ratio = operands[feature_index] == "aspect-ratio";
    let numbers: Option<Vec<_>> = operands
        .iter()
        .enumerate()
        .map(|(i, text)| {
            if i == feature_index {
                feature(text)
            } else {
                value(text, ratio)
            }
        })
        .collect();
    let numbers = numbers?;
    operators.iter().enumerate().try_fold(true, |hit, (i, op)| {
        Some(hit && compare(numbers[i], numbers[i + 1], op)?)
    })
}

fn compare(a: f32, b: f32, op: &str) -> Option<bool> {
    Some(match op {
        "<" => a < b,
        "<=" => a <= b,
        ">" => a > b,
        ">=" => a >= b,
        "=" => a == b,
        _ => return None,
    })
}

impl Dom {
    pub(super) fn record_container_read(
        &self,
        subject: NodeId,
        container: NodeId,
        axes: u8,
        units: bool,
    ) {
        let mut dependencies = self.container_dependencies.borrow_mut();
        dependencies.read(self.style_value_epoch, subject, container, axes);
        dependencies.units |= units;
    }

    pub(crate) fn has_container_unit_dependencies(&self) -> bool {
        self.container_dependencies.borrow().units
    }
}

impl<B: StyleBackend + ?Sized> ComputeView<'_, B> {
    /// 0: no size container, 1: inline axis, 2: both axes. The layout engine
    /// currently lays out horizontal writing modes; do not claim vertical queries.
    pub(crate) fn size_container_kind(&self, node: NodeId) -> u8 {
        if node == crate::layout2::NO_NODE {
            return 0;
        }
        // CSS Conditional 5 #container-type. Ordinary elements cannot
        // answer size queries, regardless of their display. Only resolve
        // the principal box for candidates, including during size collection.
        let kind = match self
            .computed_value_resolved(node, "container-type")
            .as_deref()
        {
            Some("inline-size") => 1,
            Some("size") => 2,
            _ => return 0,
        };
        if matches!(
            self.effective_display(node).as_deref(),
            None | Some(
                "none"
                    | "contents"
                    | "inline"
                    | "table"
                    | "inline-table"
                    | "table-row"
                    | "table-cell"
                    | "table-row-group"
            )
        ) {
            return 0;
        }
        kind
    }
}

impl Dom {
    /// Container rules and observed container-relative lengths require a
    /// settled layout before computed styles or incremental patches escape.
    pub(crate) fn style_depends_on_layout(&self) -> bool {
        let index = self.style_index();
        index.has_container_queries
            || !index.media_documents.is_empty()
            || self.has_container_unit_dependencies()
    }

    pub(crate) fn update_container_sizes(&self, sizes: FxHashMap<NodeId, [f32; 2]>) -> bool {
        let mut scales = FxHashMap::default();
        for &node in sizes.keys() {
            if self.style_view().nodes.is_document(node)
                && let Some(frame) = self.frame_owner(node)
            {
                let zoom = self.effective_zoom(frame) as f32;
                if zoom != 1. {
                    scales.insert(node, zoom);
                }
            }
        }
        if *self.container_sizes.borrow() == sizes && *self.frame_scales.borrow() == scales {
            return false;
        }
        let previous_scales = std::mem::replace(&mut *self.frame_scales.borrow_mut(), scales);

        let previous = std::mem::replace(&mut *self.container_sizes.borrow_mut(), sizes);
        let mut affected = FxHashSet::default();
        let mut media_changed = false;
        let broad = {
            let sizes = self.container_sizes.borrow();
            let scales = self.frame_scales.borrow();
            // Parsed sheets are keyed by their viewport. Expire the
            // assembled index only on a relevant child resize and reuse
            // the other parsed sheets. Invalidate the resized document's
            // style readers through the ordinary flat-tree propagation.
            if let Some((epoch, index)) = self.style_cache.borrow_mut().as_mut() {
                for &document in &index.media_documents {
                    if previous.get(&document) != sizes.get(&document)
                        || previous_scales.get(&document) != scales.get(&document)
                    {
                        affected.insert(document);
                        media_changed = true;
                        *epoch = self.style_epoch.wrapping_sub(1);
                    }
                }
            }
            let dependencies = self.container_dependencies.borrow();
            for (&container, readers) in &dependencies.readers {
                let changed_axes = match (previous.get(&container), sizes.get(&container)) {
                    (Some(a), Some(b)) => u8::from(a[0] != b[0]) | (u8::from(a[1] != b[1]) << 1),
                    (None, None) => 0,
                    _ => 3,
                };
                affected.extend(
                    readers
                        .iter()
                        .filter_map(|(&node, &axes)| (axes & changed_axes != 0).then_some(node)),
                );
            }
            dependencies.broad || dependencies.epoch != self.style_value_epoch
        };
        // A different set of active @media rules can change the
        // positions of matching rules, not just their declarations.
        // Retire selector results in those scopes before the next match.
        if media_changed {
            self.style_sharing.borrow_mut().clear_graph();
            if broad {
                *self.selector_cache.borrow_mut() = NodeCache::default();
            }
        }
        if !broad {
            if affected.is_empty() {
                return false;
            }
            // CSS Conditional 5 #container-queries and #container-lengths:
            // a size change can alter paint-only values on readers even when
            // their fragment geometry is unchanged. Record each reader and
            // its flat-tree descendants before adding geometry ancestors;
            // the latter can span unrelated branches. The journal expands
            // shadow and slot descendants and falls back globally on overflow.
            for &node in &affected {
                self.paint_journal.note(node);
            }
            // Computed values inherit through the flat tree, including slots.
            let mut pending: Vec<_> = affected.iter().copied().collect();
            while let Some(node) = pending.pop() {
                let mut children = Vec::new();
                self.push_composed_children(node, &mut children);
                if self.tag_name(node) == Some("slot") {
                    children.extend(self.flat_slot_nodes(node));
                }
                pending.extend(children.into_iter().filter(|&child| affected.insert(child)));
            }
            let mut computed = self.computed_cache.borrow_mut();
            let mut custom = self.custom_prop_cache.borrow_mut();
            let mut matched = self.matched_cache.borrow_mut();
            let mut selectors = media_changed.then(|| self.selector_cache.borrow_mut());
            let mut cascaded = self.cascaded_cache.borrow_mut();
            let mut hidden = self.hidden_cache.borrow_mut();
            let mut fonts = self.font_cache.borrow_mut();
            let mut font_units = self.font_units_cache.borrow_mut();
            let mut zooms = self.zoom_cache.borrow_mut();
            let mut decorations = self.decoration_cache.borrow_mut();
            for &node in &affected {
                self.transitions.invalidate(node);
                self.animations.invalidate(node);
                computed.1.remove_node(node);
                custom.1.remove(&node);
                matched.invalidate(node);
                if let Some(selectors) = selectors.as_mut() {
                    selectors.invalidate(node);
                }
                cascaded.invalidate(node);
                hidden.invalidate(node);
                fonts.invalidate(node);
                font_units.invalidate(node);
                zooms.invalidate(node);
                decorations.invalidate(node);
            }
            // Formatting constraints flow from ancestors; size changes flow
            // back to them. Expire both chains without restyling ancestors.
            let mut pending: Vec<_> = affected.iter().copied().collect();
            while let Some(node) = pending.pop() {
                for parent in [self.parent_composed(node), self.parent_flat(node)]
                    .into_iter()
                    .flatten()
                {
                    if affected.insert(parent) {
                        pending.push(parent);
                    }
                }
            }
            let mut layout = self.layout_cache.borrow_mut();
            let mut tree = self.box_tree_cache.borrow_mut();
            // Generated counter/quote state may reach later siblings. Until
            // it has its own read graph, retain the general geometry fallback.
            if self.generated_cache.borrow_mut().take().is_some() {
                self.paint_journal.global();
                layout.clear();
                tree.clear();
            } else {
                for node in affected {
                    layout.invalidate(node);
                    tree.invalidate(node);
                }
            }
            self.properties.invalidate_values();
            self.serialization_cache.borrow_mut().1.clear();
            self.svg_image_memo.borrow_mut().clear();
            return true;
        }
        // Every dependent value is about to expire. Start a fresh observed
        // graph, so one overflow does not permanently disable selective reuse.
        self.paint_journal.global();
        let units = self.container_dependencies.borrow().units;
        *self.container_dependencies.borrow_mut() = Dependencies {
            epoch: self.style_value_epoch,
            units,
            ..Default::default()
        };
        // A style/layout interleave is not a DOM mutation. Preserve the parsed
        // rule index and invalidate only values which depend on query results.
        self.transitions.invalidate_all();
        self.animations.invalidate_all();
        *self.matched_cache.borrow_mut() = NodeCache::default();
        *self.cascaded_cache.borrow_mut() = NodeCache::default();
        self.computed_cache.borrow_mut().1.clear();
        self.custom_prop_cache.borrow_mut().1.clear();
        self.properties.invalidate_values();
        *self.hidden_cache.borrow_mut() = NodeCache::default();
        *self.font_cache.borrow_mut() = NodeCache::default();
        *self.font_units_cache.borrow_mut() = NodeCache::default();
        *self.zoom_cache.borrow_mut() = NodeCache::default();
        *self.decoration_cache.borrow_mut() = NodeCache::default();
        self.layout_cache.borrow_mut().clear();
        self.box_tree_cache.borrow_mut().clear();
        *self.generated_cache.borrow_mut() = None;
        self.serialization_cache.borrow_mut().1.clear();
        self.svg_image_memo.borrow_mut().clear();
        true
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn nursery_dependency_retirement_repairs_both_indexes_without_other_reads() {
        let mut dependencies = Dependencies::default();
        dependencies.read(1, 10, 20, 1);
        dependencies.read(1, 10, 20, 2);
        dependencies.read(1, 10, 21, 1);
        dependencies.read(1, 11, 20, 1);
        dependencies.read(1, 20, 21, 1);
        assert_eq!(dependencies.edges, 4);
        assert_eq!(dependencies.readers[&20][&10], 3);
        dependencies.remove_node(20);
        assert_eq!(dependencies.edges, 1);
        assert_eq!(dependencies.readers.len(), 1);
        assert_eq!(dependencies.readers[&21].len(), 1);
        assert_eq!(dependencies.subjects[&10], [21].into_iter().collect());
        assert!(!dependencies.subjects.contains_key(&11));
        dependencies.remove_node(10);
        assert_eq!(dependencies.edges, 0);
        assert!(dependencies.readers.is_empty());
        assert!(dependencies.subjects.is_empty());
        dependencies.read(1, 30, 40, 1);
        dependencies.read(1, 31, 41, 1);
        dependencies.retain_nodes(&|id| id != 31);
        dependencies.remove_node(40);
        assert_eq!(dependencies.edges, 0);
        assert!(dependencies.subjects.is_empty());
    }

    #[test]
    fn css_zoom_on_a_frame_updates_resolution_stylesheets_at_a_constant_css_width() {
        let mut dom =
            Dom::parse_document("<!doctype html><main id=m><iframe id=f></iframe></main>");
        let root = dom.get_by_id("m").unwrap();
        let frame = dom.get_by_id("f").unwrap();
        dom.install_frame_document(
            frame,
            "<!doctype html><style>@media (width: 120px) and (resolution >= 2dppx){ p{display:flex} }</style><p>item</p>",
            "https://example.test/",
        ).unwrap();
        let doc = dom.frame_document(frame).unwrap();
        let p = dom
            .composed_descendants(doc)
            .into_iter()
            .find(|&n| dom.tag_name(n) == Some("p"))
            .unwrap();
        for (zoom, matches) in [("2", true), ("1", false), ("200%", true), ("0.5", false)] {
            dom.set_attr(root, "style", &format!("zoom:{zoom}"));
            assert!(dom.style_depends_on_layout());
            let sizes = || [(doc, [120., 80.])].into_iter().collect();
            assert!(dom.update_container_sizes(sizes()));
            assert_eq!(dom.computed_display(p).as_deref() == Some("flex"), matches);
            assert_eq!(dom.media_matches_for(p, "(resolution >= 2dppx)"), matches);
            assert!(!dom.update_container_sizes(sizes()));
        }
    }

    #[test]
    fn media_changes_retire_selector_positions_when_a_frame_loses_all_rules() {
        let mut dom = Dom::parse_document("<!doctype html><iframe id=f></iframe>");
        let frame = dom.get_by_id("f").unwrap();
        dom.install_frame_document(
            frame,
            "<!doctype html><style>@media (width > 100px){ p{display:flex} }</style><p>item</p>",
            "https://example.test/",
        )
        .unwrap();
        let doc = dom.frame_document(frame).unwrap();
        let p = dom
            .composed_descendants(doc)
            .into_iter()
            .find(|&n| dom.tag_name(n) == Some("p"))
            .unwrap();
        assert!(dom.style_depends_on_layout());
        for width in [120., 80., 160., 95., 130., 0.] {
            let size = [(doc, [width, 100.])].into_iter().collect();
            assert!(dom.update_container_sizes(size));
            assert_eq!(
                dom.computed_value_resolved(p, "display").as_deref(),
                Some(if width > 100. { "flex" } else { "block" }),
                "{width}"
            );
            assert!(!dom.update_container_sizes([(doc, [width, 100.])].into_iter().collect()));
        }
    }

    #[test]
    fn size_changes_invalidate_readers_including_false_queries_and_units() {
        let dom = Dom::parse_document(
            r#"<style>
            .container { container-type:size; width:200px; height:100px }
            @property --size { syntax:"<length>"; inherits:true; initial-value:0px }
            b { color:red; --size:10cqw; width:var(--size) }
            @container (width > 250px) { b { color:blue } }
            @container (height > 150px) { i { color:green } }
        </style><div id=a class=container><b id=x></b><i id=z></i></div>
        <div id=b class=container><b id=y></b></div>"#,
        );
        let id = |name| dom.get_by_id(name).unwrap();
        let (a, b, x, y, z) = (id("a"), id("b"), id("x"), id("y"), id("z"));
        dom.update_container_sizes([(a, [200., 100.]), (b, [200., 100.])].into_iter().collect());
        assert_eq!(
            dom.computed_value_resolved(x, "color").as_deref(),
            Some("red")
        );
        assert_eq!(
            dom.computed_value_resolved(x, "width").as_deref(),
            Some("20px")
        );
        let unrelated = dom.matched_rules(y);
        let other_axis = dom.matched_rules(z);
        assert!(
            dom.update_container_sizes(
                [(a, [300., 100.]), (b, [200., 100.])].into_iter().collect()
            )
        );
        assert_eq!(
            dom.computed_value_resolved(x, "color").as_deref(),
            Some("blue")
        );
        assert_eq!(
            dom.computed_value_resolved(x, "width").as_deref(),
            Some("30px")
        );
        assert!(std::rc::Rc::ptr_eq(&unrelated, &dom.matched_rules(y)));
        assert!(std::rc::Rc::ptr_eq(&other_axis, &dom.matched_rules(z)));
        assert!(
            dom.update_container_sizes(
                [(a, [200., 100.]), (b, [200., 100.])].into_iter().collect()
            )
        );
        assert_eq!(
            dom.computed_value_resolved(x, "color").as_deref(),
            Some("red")
        );
    }

    #[test]
    fn dependency_budget_has_a_bounded_conservative_fallback() {
        let mut dependencies = Dependencies::default();
        for node in 0..=Dependencies::MAX_EDGES {
            dependencies.read(1, node, 0, 1);
        }
        assert!(dependencies.broad);
        assert!(dependencies.readers.is_empty());
        dependencies.read(1, 1, 2, 2);
        assert!(dependencies.readers.is_empty());
        dependencies.read(2, 1, 2, 2);
        assert!(!dependencies.broad);
        assert_eq!(dependencies.edges, 1);
    }

    #[test]
    fn query_changes_expire_both_box_generation_consumers_without_dom_mutation() {
        let dom = Dom::parse_document(
            r#"<style>
                #container { container-type:size }
                #child { display:contents }
                @container (width > 100px) { #child { display:block } }
                @container (width > 200px) { #child { display:none } }
            </style><div id=container><div id=child>text</div></div>"#,
        );
        let container = dom.get_by_id("container").unwrap();
        let child = dom.get_by_id("child").unwrap();
        let epoch = dom.epoch;
        for (width, principal, hidden) in [
            (50., false, false),
            (150., true, false),
            (250., false, true),
            (50., false, false),
        ] {
            dom.update_container_sizes([(container, [width, 100.])].into_iter().collect());
            assert_eq!(dom.epoch, epoch);
            assert_eq!(dom.generates_principal_box(child), principal);
            assert_eq!(dom.is_hidden(child), hidden);
        }
    }

    #[test]
    fn size_query_comparisons_and_relative_units() {
        let mut dom = Dom::parse_document(
            r#"<div id="outer" style="container:Page / inline-size;width:800px;font-size:20px"><div id="inner" style="container:Card / inline-size;width:300px;font-size:10px"><b id="subject"></b></div></div>"#,
        );
        dom.set_viewport_px(960., 500.);
        let id = |name| {
            dom.descendants(DOCUMENT)
                .find(|&n| dom.attr(n, "id") == Some(name))
                .unwrap()
        };
        let (outer, inner, subject) = (id("outer"), id("inner"), id("subject"));
        dom.update_container_sizes(
            [(outer, [800., 0.]), (inner, [300., 0.])]
                .into_iter()
                .collect(),
        );
        for text in [
            "Page (width >= 40em)",
            "Card (200px < width <= 30em)",
            "(min-width:300px)",
            "(width:300px)",
            "not (width > 300px)",
        ] {
            let query = Query::parse(text, None);
            assert!(
                query.matches(&dom, subject, false),
                "{text} {query:?}; kinds {} {} fonts {} {} names {:?} {:?}, feature {:?} length {:?}",
                dom.size_container_kind(outer),
                dom.size_container_kind(inner),
                dom.font_px(outer),
                dom.font_px(inner),
                dom.computed_value_resolved(outer, "container-name"),
                dom.computed_value_resolved(inner, "container-name"),
                feature_eval(&dom, outer, [800., 0.], "width >= 40em"),
                crate::layout2::container_query_length(&dom, outer, "40em")
            );
        }
    }

    #[test]
    fn custom_style_query_filters_the_layered_cascade_and_reacts_to_changes() {
        let mut dom = Dom::parse_document(
            r#"<style>
            @layer base, conditional, override;
            @layer base { .action { content-visibility:visible } }
            @layer conditional {
                @supports (content-visibility:hidden) {
                    @container style(--action-state:0) {
                        .\[\@container_style\(--action-state\:0\)\] { content-visibility:hidden }
                    }
                }
                @container style(--action-state:0) { .action::before { content:"hidden" } }
            }
            @layer override { .manual { content-visibility:visible } }
            </style>
            <section id=container style="--action-state:0">
                <button id=action class="action [@container_style(--action-state:0)]">Copy</button>
                <button id=manual class="action manual [@container_style(--action-state:0)]">Keep</button>
            </section>"#,
        );
        let container = dom.get_by_id("container").unwrap();
        let action = dom.get_by_id("action").unwrap();
        let manual = dom.get_by_id("manual").unwrap();
        for (value, visibility) in [("0", "hidden"), ("1", "visible"), ("0", "hidden")] {
            dom.set_attr(container, "style", &format!("--action-state:{value}"));
            assert_eq!(
                dom.computed_value_resolved(action, "content-visibility")
                    .as_deref(),
                Some(visibility)
            );
            assert_eq!(
                dom.computed_value_resolved(manual, "content-visibility")
                    .as_deref(),
                Some("visible")
            );
            assert_eq!(
                dom.pseudo_style(action, PseudoEl::Before, "content")
                    .is_some(),
                value == "0"
            );
        }
    }

    #[test]
    fn style_features_select_the_nearest_eligible_container_without_a_principal_box() {
        let dom = Dom::parse_document(
            r#"<style>
            #outer { container:Widget / inline-size; --state:0 }
            #inner { display:contents; --state:1; --flag:on }
            @container style(--state:0) { b { --wrong:yes } }
            @container Widget style(--state:0) { b { --named:yes } }
            @container (width > 10px) and style(--state:0) { b { --mixed:yes } }
            @container style((--state:1) and (--flag:on)) { b { --both:yes } }
            @container style((--missing) or (not (--state:0))) { b { --either:yes } }
            @container not style(width:10px) { b { --unsupported:yes } }
            </style><div id=outer><div id=inner><b id=subject></b></div></div>"#,
        );
        let outer = dom.get_by_id("outer").unwrap();
        let subject = dom.get_by_id("subject").unwrap();
        dom.update_container_sizes([(outer, [100., 0.])].into_iter().collect());
        for name in ["--named", "--mixed", "--both", "--either"] {
            assert_eq!(
                dom.custom_prop(subject, name).as_deref(),
                Some("yes"),
                "{name}"
            );
        }
        for name in ["--wrong", "--unsupported"] {
            assert_eq!(dom.custom_prop(subject, name), None, "{name}");
        }
    }

    #[test]
    fn custom_style_features_use_registration_and_preserve_unregistered_values() {
        let dom = Dom::parse_document(
            r#"<style>
            @property --registered { syntax:'<length>'; inherits:false; initial-value:0px }
            .container { --text:Hello world; --candidate:Hello world; --empty:; font-size:16px }
            #active { --registered:16px }
            @container style(--registered:1em) { b { --relative:yes } }
            @container style(--registered) { b { --noninitial:yes } }
            @container style(--text:var(--candidate)) { b { --substitution:yes } }
            @container style(--text:Hello world ! important) { b { --priority:yes } }
            @container style(--text:Hello  world) { b { --changed-spaces:yes } }
            @container style(--text:hello world) { b { --changed-case:yes } }
            @container not style(--text:revert) { b { --not-revert:yes } }
            @container not style(--text:revert-layer) { b { --not-revert-layer:yes } }
            @container style(--text:revert-layer) { b { --revert-layer:yes } }
            @container style(--missing:initial) { b { --unset:yes } }
            @container style(--empty:initial) { b { --incorrect-empty:yes } }
            @container style(--empty:) { b { --correct-empty:yes } }
            </style><div id=active class=container><b id=present></b></div>
            <div class=container><b id=defaulted></b></div>"#,
        );
        let present = dom.get_by_id("present").unwrap();
        let defaulted = dom.get_by_id("defaulted").unwrap();
        for name in ["--relative", "--noninitial"] {
            assert_eq!(dom.custom_prop(present, name).as_deref(), Some("yes"));
            assert_eq!(dom.custom_prop(defaulted, name), None);
        }
        for subject in [present, defaulted] {
            for name in [
                "--substitution",
                "--priority",
                "--not-revert",
                "--not-revert-layer",
                "--unset",
                "--correct-empty",
            ] {
                assert_eq!(
                    dom.custom_prop(subject, name).as_deref(),
                    Some("yes"),
                    "{name}"
                );
            }
            for name in [
                "--changed-spaces",
                "--changed-case",
                "--incorrect-empty",
                "--revert-layer",
            ] {
                assert_eq!(dom.custom_prop(subject, name), None, "{name}");
            }
        }
    }

    #[test]
    fn cssom_serializes_recognized_style_functions_without_touching_custom_values() {
        let json = parse_cssom_json(
            r#"
            @container Named (STYLE(--Case: "STYLE(Hi)")) or (StYlE(--FLAG)) {}
            @container future(STYLE(--foo: bar)) {}
            @container STYLE(width: 1px) {}
        "#,
            false,
        );
        let rules: serde_json::Value = serde_json::from_str(&json).unwrap();
        assert_eq!(
            rules[0]["q"],
            r#"Named (style(--Case: "STYLE(Hi)")) or (style(--FLAG))"#
        );
        assert_eq!(rules[1]["q"], "future(STYLE(--foo: bar))");
        assert_eq!(rules[2]["q"], "STYLE(width: 1px)");
    }
}
