//! CSS Lists 3 #creating-counters, CSS Content 3 #quote-values and CSS
//! Containment 2 #containment-style. Counters and quotes follow the flattened
//! tree, including generated first/last children.
//! CSSWG snapshot 5e83e63e7561 (2026-11-19).
use super::*;
use counter_styles::{identifier, valid_name};

pub(super) struct CacheEntry {
    pub stamp: (u64, u64),
    pub value: Generated,
    pub check_retained_layout: bool,
}

#[derive(Default)]
pub(super) struct Generated {
    pub content: FxHashMap<(NodeId, u8), Vec<GeneratedContent>>,
    pub list_items: FxHashMap<NodeId, i64>,
    pub dynamic: bool,
}
impl Generated {
    /// Owners whose generated boxes can change after the full flattened-tree
    /// calculation. Earlier edits can change named counters and quote depth
    /// in later branches, and reversed counters can also change earlier
    /// markers (CSS Lists 3 #creating-counters; CSS Content 3 #quote-values).
    pub(super) fn changed_origins(&self, previous: &Self) -> Vec<NodeId> {
        fn changed_keys<'a, K: Eq + std::hash::Hash, V: PartialEq>(
            before: &'a FxHashMap<K, V>,
            after: &'a FxHashMap<K, V>,
        ) -> impl Iterator<Item = &'a K> {
            after
                .iter()
                .filter_map(move |(key, value)| (before.get(key) != Some(value)).then_some(key))
                .chain(before.keys().filter(move |key| !after.contains_key(*key)))
        }

        changed_keys(&previous.content, &self.content)
            .map(|&(node, _)| node)
            .chain(changed_keys(&previous.list_items, &self.list_items).copied())
            .collect::<FxHashSet<_>>()
            .into_iter()
            .collect()
    }

    pub fn retained_bytes(&self) -> usize {
        self.content.capacity() * std::mem::size_of::<((NodeId, u8), Vec<GeneratedContent>)>()
            + self
                .content
                .values()
                .map(|items| {
                    items.capacity() * std::mem::size_of::<GeneratedContent>()
                        + items
                            .iter()
                            .map(|item| match item {
                                GeneratedContent::Text(s) | GeneratedContent::Image(s) => {
                                    s.capacity()
                                }
                            })
                            .sum::<usize>()
                })
                .sum::<usize>()
            + self.list_items.capacity() * std::mem::size_of::<(NodeId, i64)>()
    }
}
#[derive(Clone, Debug)]
struct Change {
    name: String,
    value: Option<i64>,
    reversed: bool,
}
fn changes(value: &str, property: &str) -> Option<Vec<Change>> {
    if value.trim().eq_ignore_ascii_case("none") {
        return Some(vec![]);
    }
    let tokens = split_top_level_ws(value);
    let mut i = 0;
    let mut result = Vec::new();
    while i < tokens.len() {
        let token = tokens[i];
        let reversed = token
            .strip_prefix("reversed(")
            .and_then(|s| s.strip_suffix(')'));
        if reversed.is_some() && property != "counter-reset" {
            return None;
        }
        let name = reversed.unwrap_or(token).trim();
        if !valid_name(name) {
            return None;
        }
        let name = identifier(name)?;
        i += 1;
        let explicit = tokens.get(i).and_then(|v| v.parse::<i64>().ok());
        if explicit.is_some() {
            i += 1;
        }
        let value = explicit.or_else(|| {
            if reversed.is_some() {
                None
            } else {
                Some(if property == "counter-increment" {
                    1
                } else {
                    0
                })
            }
        });
        if property == "counter-reset" {
            result.retain(|c: &Change| c.name != name);
        }
        result.push(Change {
            name,
            value,
            reversed: reversed.is_some(),
        });
    }
    (!result.is_empty()).then_some(result)
}
pub(super) fn valid_changes(value: &str, property: &str) -> bool {
    changes(value, property).is_some()
}

/// CSS Content 3 #content-property as this engine generates it: `normal |
/// none | <content-list> [ / [ <string> | <counter> | <attr()> ]+ ]?`, where
/// the content list holds strings, `url()` images, quotes, `attr()` and
/// counters, and the alternative text after `/` has no images or quotes.
pub(super) fn valid_content(value: &str) -> bool {
    let value = value.trim();
    if value.eq_ignore_ascii_case("none") || value.eq_ignore_ascii_case("normal") {
        return true;
    }
    if content(value).is_none() {
        return false;
    }
    match split_top_level_slash(value) {
        None => true,
        Some((_, alt)) => {
            let alt = alt.trim();
            !alt.is_empty()
                && content(alt).is_some_and(|tokens| {
                    tokens
                        .iter()
                        .all(|token| !matches!(token, Token::Image(_) | Token::Quote { .. }))
                })
        }
    }
}
#[derive(Clone)]
enum Token {
    Text(String),
    Image(String),
    Attribute(String, String),
    Counter {
        name: String,
        separator: Option<String>,
        style: String,
    },
    Quote {
        open: bool,
        emit: bool,
    },
}
fn content(raw: &str) -> Option<Vec<Token>> {
    let visual = split_top_level_slash(raw).map_or(raw, |(v, _)| v).trim();
    if matches!(visual, "none" | "normal" | "") || !cssom::valid_value(visual) {
        return None;
    }
    split_top_level_ws(visual)
        .into_iter()
        .map(|token| {
            if let Some(text) = unquote_css(token) {
                return Some(Token::Text(text));
            }
            let mut parser = cssparser::Parser::new(token);
            if let Ok(url) = parser.expect_url().map(|s| s.to_string())
                && parser.is_exhausted()
            {
                return Some(Token::Image(url));
            }
            match token {
                "open-quote" | "close-quote" | "no-open-quote" | "no-close-quote" => {
                    return Some(Token::Quote {
                        open: token.ends_with("open-quote"),
                        emit: !token.starts_with("no-"),
                    });
                }
                _ => {}
            }
            let (func, body) = token.split_once('(')?;
            let args = split_top_level(body.strip_suffix(')')?, ',');
            match func {
                "attr" if (1..=2).contains(&args.len()) => {
                    let attr = identifier(args[0].trim())?;
                    let fallback = args
                        .get(1)
                        .map(|s| unquote_css(s.trim()))
                        .unwrap_or(Some(String::new()))?;
                    Some(Token::Attribute(attr, fallback))
                }
                "counter" | "counters" => {
                    let plural = func == "counters";
                    if args.len() < if plural { 2 } else { 1 }
                        || args.len() > if plural { 3 } else { 2 }
                        || !valid_name(args[0].trim())
                    {
                        return None;
                    }
                    let separator = if plural {
                        Some(unquote_css(args[1].trim())?)
                    } else {
                        None
                    };
                    let style = args
                        .get(if plural { 2 } else { 1 })
                        .map_or("decimal", |v| v.trim());
                    if !valid_name(style) && style != "none" && !style.starts_with("symbols(") {
                        return None;
                    }
                    Some(Token::Counter {
                        name: identifier(args[0].trim())?,
                        separator,
                        style: style.to_string(),
                    })
                }
                _ => None,
            }
        })
        .collect()
}
pub(super) fn simple_content(dom: &Dom, id: NodeId, raw: &str) -> Option<Vec<GeneratedContent>> {
    let mut out = Vec::new();
    for token in content(raw)? {
        match token {
            Token::Text(s) => out.push(GeneratedContent::Text(s)),
            Token::Image(s) => out.push(GeneratedContent::Image(s)),
            Token::Attribute(name, fallback) => out.push(GeneratedContent::Text(
                dom.attr(id, &name).unwrap_or(&fallback).to_string(),
            )),
            _ => return None,
        }
    }
    Some(out)
}

pub(super) fn replacement_image(raw: &str) -> Option<String> {
    let mut tokens = content(raw)?;
    if tokens.len() != 1 {
        return None;
    }
    match tokens.pop()? {
        Token::Image(source) => Some(source),
        _ => None,
    }
}
struct Event {
    node: NodeId,
    pseudo: Option<PseudoEl>,
    parent: Option<usize>,
    previous: Option<usize>,
    scope: usize,
    children_scope: usize,
    reset: Vec<Change>,
    increment: Vec<Change>,
    set: Vec<Change>,
    list_item: bool,
    tokens: Option<Vec<Token>>,
}
fn events(dom: &Dom) -> Vec<Event> {
    let mut result: Vec<Event> = Vec::new();
    let mut previous: FxHashMap<Option<usize>, usize> = FxHashMap::default();
    let mut stack = vec![(dom.document(), None, None)];
    let mut scopes = 0;
    let mut new_scope = || {
        let scope = scopes;
        scopes += 1;
        scope
    };
    while let Some((id, pseudo, parent)) = stack.pop() {
        // CSS Lists 3 #marker-properties: `display` and the counter
        // properties do not apply to a marker box, only its `content`.
        let marker = pseudo == Some(PseudoEl::Marker);
        let display = match pseudo {
            Some(_) if marker => None,
            Some(p) => dom.pseudo_layout_value(id, p, "display"),
            None => dom.effective_display(id),
        };
        if display.as_deref() == Some("none") {
            continue;
        }
        let value = |p| match pseudo {
            Some(which) => dom.pseudo_layout_value(id, which, p),
            None => dom.computed_value_resolved(id, p),
        };
        let tokens = pseudo.and_then(|which| {
            value("content")
                .or_else(|| {
                    (dom.tag_name(id) == Some("q") && !marker).then(|| {
                        if which == PseudoEl::Before {
                            "open-quote"
                        } else {
                            "close-quote"
                        }
                        .to_string()
                    })
                })
                .as_deref()
                .and_then(content)
        });
        if pseudo.is_some() && tokens.is_none() {
            continue;
        }
        let boxed = display.as_deref() != Some("contents")
            && (dom.tag_name(id).is_some() || pseudo.is_some());
        let list_item = boxed
            && display
                .as_deref()
                .is_some_and(|s| s.split_whitespace().any(|v| v == "list-item"));
        let parse = |p| {
            if boxed && !marker {
                value(p)
                    .as_deref()
                    .and_then(|v| changes(v, p))
                    .unwrap_or_default()
            } else {
                vec![]
            }
        };
        // HTML list defaults and presentational hints already took
        // part in the cascade, including author overrides and revert.
        let reset = parse("counter-reset");
        let increment = parse("counter-increment");
        let set = parse("counter-set");
        let index = result.len();
        let scope = parent.map_or_else(&mut new_scope, |p: usize| result[p].children_scope);
        // The principal box's own counter properties are outside its
        // containment boundary. Pseudos, including the marker, are children.
        let children_scope = if pseudo.is_none() && boxed && dom.used_containment(id).style {
            new_scope()
        } else {
            scope
        };
        result.push(Event {
            node: id,
            pseudo,
            parent,
            previous: parent.and_then(|_| previous.insert(parent, index)),
            scope,
            children_scope,
            reset,
            increment,
            set,
            list_item,
            tokens,
        });
        if pseudo.is_none() {
            if dom.base_dropdown(id) {
                stack.push((id, Some(PseudoEl::PickerIcon), Some(index)));
            }
            let picker =
                dom.tag_name(id) == Some("select") && dom.select_popover_order(id).is_some();
            if picker {
                stack.push((id, Some(PseudoEl::PickerAfter), Some(index)));
            }
            stack.push((id, Some(PseudoEl::After), Some(index)));
            for child in dom
                .flat_children(id)
                .into_iter()
                .rev()
                .filter(|&c| dom.tag_name(c).is_some())
            {
                // Separate navigable documents start new counter/quote scopes.
                stack.push((
                    child,
                    None,
                    if matches!(dom.tag_name(id), Some("iframe" | "frame")) {
                        None
                    } else {
                        Some(index)
                    },
                ));
            }
            if picker {
                stack.push((id, Some(PseudoEl::PickerBefore), Some(index)));
            }
            if dom.tag_name(id) == Some("input") && dom.base_checkable(id) {
                stack.push((id, Some(PseudoEl::Checkmark), Some(index)));
            }
            stack.push((id, Some(PseudoEl::Before), Some(index)));
            if dom.tag_name(id) == Some("option") && dom.base_select_content(id) {
                stack.push((id, Some(PseudoEl::Checkmark), Some(index)));
            }
            // CSS Lists 3 #marker-pseudo: a list item's marker is its first
            // child, before ::before.
            if list_item {
                stack.push((id, Some(PseudoEl::Marker), Some(index)));
            }
        }
    }
    result
}
#[derive(Default)]
struct AutoStart {
    sum: i64,
    last: i64,
    stopped: bool,
}
struct Counter {
    name: String,
    creator: usize,
    reversed: bool,
    value: i64,
    auto: Option<AutoStart>,
}
fn instantiate(
    state: &mut std::rc::Rc<Vec<usize>>,
    counters: &mut Vec<Counter>,
    events: &[Event],
    creator: usize,
    c: &Change,
    starts: Option<&[i64]>,
) -> usize {
    let state = std::rc::Rc::make_mut(state);
    if let Some(index) = state.iter().rposition(|&i| counters[i].name == c.name) {
        let origin = counters[state[index]].creator;
        if events[origin].scope == events[creator].scope
            && (origin == creator || events[origin].parent == events[creator].parent)
        {
            state.remove(index);
        }
    }
    let index = counters.len();
    counters.push(Counter {
        name: c.name.clone(),
        creator,
        reversed: c.reversed,
        value: c
            .value
            .unwrap_or_else(|| starts.and_then(|v| v.get(index)).copied().unwrap_or(0)),
        auto: c.value.is_none().then(AutoStart::default),
    });
    state.push(index);
    index
}
fn ensure(
    state: &mut std::rc::Rc<Vec<usize>>,
    counters: &mut Vec<Counter>,
    events: &[Event],
    creator: usize,
    name: &str,
    starts: Option<&[i64]>,
    mutation_scope: Option<usize>,
) -> usize {
    // Style containment limits writes. A read still finds the innermost
    // same-name counter, even when its creator is outside the boundary.
    if let Some(&i) = state.iter().rev().find(|&&i| {
        let counter = &counters[i];
        counter.name == name
            && mutation_scope.is_none_or(|scope| events[counter.creator].scope == scope)
    }) {
        return i;
    }
    instantiate(
        state,
        counters,
        events,
        creator,
        &Change {
            name: name.into(),
            value: Some(0),
            reversed: false,
        },
        starts,
    )
}
/// CSS Lists 3 #list-item-counter: `list-item` values should reflect the
/// host language's numbering, and HTML #ordinal-value numbers an `li` among
/// the items of its nearest list ancestor. A list that is a misnested
/// sibling of `li` elements (`<ol><li>..</li><ul>..</ul><li>`) would instead
/// lend its counter to the following items under the sibling-scope rule of
/// #inheriting-counters, so an element that increments or sets `list-item`
/// without resetting it uses the counter of its nearest ancestor that
/// resets it. Gecko does the same pending csswg-drafts#5477
/// (nsCounterList::SetScope).
fn list_item_ancestor_scope(
    state: &mut std::rc::Rc<Vec<usize>>,
    counters: &[Counter],
    events: &[Event],
    event_id: usize,
) {
    let mut ancestor = events[event_id].parent;
    while let Some(index) = ancestor {
        if events[index].reset.iter().any(|c| c.name == "list-item") {
            break;
        }
        ancestor = events[index].parent;
    }
    let Some(ancestor) = ancestor else {
        return;
    };
    if events[ancestor].scope != events[event_id].scope {
        return;
    }
    let Some(position) = state
        .iter()
        .rposition(|&i| counters[i].name == "list-item" && counters[i].creator == ancestor)
    else {
        return;
    };
    if state[position + 1..]
        .iter()
        .any(|&i| counters[i].name == "list-item")
    {
        let state = std::rc::Rc::make_mut(state);
        let mut index = 0;
        state.retain(|&i| {
            index += 1;
            index <= position + 1 || counters[i].name != "list-item"
        });
    }
}
fn quotes(dom: &Dom, event: &Event) -> Vec<(String, String)> {
    let raw = event
        .pseudo
        .and_then(|p| dom.pseudo_layout_value(event.node, p, "quotes"))
        .or_else(|| dom.computed_value_resolved(event.node, "quotes"))
        .unwrap_or_else(|| "auto".into());
    if raw == "none" {
        return vec![];
    }
    let strings: Option<Vec<_>> = split_top_level_ws(&raw)
        .into_iter()
        .map(unquote_css)
        .collect();
    if let Some(strings) = strings.filter(|v| !v.is_empty() && v.len() % 2 == 0) {
        return strings
            .chunks(2)
            .map(|p| (p[0].clone(), p[1].clone()))
            .collect();
    }
    let lang = dom
        .inherited_lang(event.node)
        .unwrap_or("en")
        .split('-')
        .next()
        .unwrap_or("en");
    let pairs = match lang {
        "de" => [("„", "“"), ("‚", "‘")],
        "fr" => [("«\u{a0}", "\u{a0}»"), ("‹\u{a0}", "\u{a0}›")],
        "ja" | "zh" => [("「", "」"), ("『", "』")],
        _ => [("“", "”"), ("‘", "’")],
    };
    pairs
        .into_iter()
        .map(|(a, b)| (a.into(), b.into()))
        .collect()
}
fn run(dom: &Dom, events: &[Event], starts: Option<&[i64]>) -> (Generated, Vec<i64>) {
    let mut out = Generated::default();
    let mut counters: Vec<Counter> = vec![];
    let mut states: Vec<std::rc::Rc<Vec<usize>>> = vec![];
    let mut quote_depths = Vec::<usize>::new();
    let index = dom.style_index();
    for (event_id, event) in events.iter().enumerate() {
        if event.parent.is_none() {
            debug_assert_eq!(event.scope, quote_depths.len());
            quote_depths.push(0);
        }
        let mut depth = quote_depths[event.scope];
        let source = event.previous.or(event.parent);
        let mut state = source.map(|i| states[i].clone()).unwrap_or_default();
        for change in &event.reset {
            instantiate(&mut state, &mut counters, events, event_id, change, starts);
        }
        if (event.list_item
            || event
                .increment
                .iter()
                .chain(&event.set)
                .any(|c| c.name == "list-item"))
            && !event.reset.iter().any(|c| c.name == "list-item")
        {
            list_item_ancestor_scope(&mut state, &counters, events, event_id);
        }
        let mut increments = event.increment.clone();
        if event.list_item && !increments.iter().any(|c| c.name == "list-item") {
            let i = ensure(
                &mut state,
                &mut counters,
                events,
                event_id,
                "list-item",
                starts,
                Some(event.scope),
            );
            increments.push(Change {
                name: "list-item".into(),
                value: Some(if counters[i].reversed { -1 } else { 1 }),
                reversed: false,
            });
        }
        let mut current_increments: FxHashMap<usize, i64> = FxHashMap::default();
        for change in &increments {
            let i = ensure(
                &mut state,
                &mut counters,
                events,
                event_id,
                &change.name,
                starts,
                Some(event.scope),
            );
            let delta = change.value.unwrap_or(1);
            counters[i].value = counters[i].value.saturating_add(delta);
            let current = current_increments.entry(i).or_default();
            *current = current.saturating_add(delta.saturating_neg());
        }
        for (&i, &negative) in &current_increments {
            if let Some(auto) = &mut counters[i].auto
                && !auto.stopped
            {
                auto.sum = auto.sum.saturating_add(negative);
                if negative != 0 {
                    auto.last = negative;
                }
            }
        }
        for change in &event.set {
            let i = ensure(
                &mut state,
                &mut counters,
                events,
                event_id,
                &change.name,
                starts,
                Some(event.scope),
            );
            let value = change.value.unwrap_or(0);
            counters[i].value = value;
            if let Some(auto) = &mut counters[i].auto
                && !auto.stopped
            {
                auto.sum = auto
                    .sum
                    .saturating_sub(current_increments.get(&i).copied().unwrap_or(0))
                    .saturating_add(value);
                auto.stopped = true;
            }
        }
        // This map is the real elements' marker values. A generated list
        // item can increment a counter without replacing its host's value.
        if event.list_item
            && event.pseudo.is_none()
            && let Some(&i) = state
                .iter()
                .rev()
                .find(|&&i| counters[i].name == "list-item")
        {
            out.list_items.insert(event.node, counters[i].value);
        }
        if let Some(tokens) = &event.tokens {
            let styles = index.counter_styles.get(&dom.tree_scope(event.node));
            let empty = counter_styles::Styles::default();
            let styles = styles.unwrap_or(&empty);
            let marks = quotes(dom, event);
            let mut text = String::new();
            let mut items = Vec::new();
            for token in tokens {
                match token {
                    Token::Text(s) => text.push_str(s),
                    Token::Image(s) => {
                        if !text.is_empty() {
                            items.push(GeneratedContent::Text(std::mem::take(&mut text)));
                        }
                        items.push(GeneratedContent::Image(s.clone()));
                    }
                    Token::Attribute(name, fallback) => {
                        text.push_str(dom.attr(event.node, name).unwrap_or(fallback))
                    }
                    Token::Counter {
                        name,
                        separator,
                        style,
                    } => {
                        let inner = ensure(
                            &mut state,
                            &mut counters,
                            events,
                            event_id,
                            name,
                            starts,
                            None,
                        );
                        if let Some(separator) = separator {
                            for (n, &i) in state
                                .iter()
                                .filter(|&&i| counters[i].name == *name)
                                .enumerate()
                            {
                                if n > 0 {
                                    text.push_str(separator);
                                }
                                text.push_str(&counter_styles::representation(
                                    style,
                                    counters[i].value,
                                    styles,
                                    false,
                                ));
                            }
                        } else {
                            text.push_str(&counter_styles::representation(
                                style,
                                counters[inner].value,
                                styles,
                                false,
                            ));
                        }
                    }
                    Token::Quote { open, emit } => {
                        if !open && depth == 0 {
                            continue;
                        }
                        if !open {
                            depth -= 1;
                        }
                        if *emit
                            && let Some((a, b)) =
                                marks.get(depth.min(marks.len().saturating_sub(1)))
                        {
                            text.push_str(if *open { a } else { b });
                        }
                        if *open {
                            depth = depth.saturating_add(1);
                        }
                    }
                }
            }
            if let Some(p) = event.pseudo {
                if !text.is_empty() || items.is_empty() {
                    items.push(GeneratedContent::Text(text));
                }
                out.content.insert((event.node, p.content_slot()), items);
            }
        }
        quote_depths[event.scope] = depth;
        if event.children_scope != event.scope {
            // The initial nesting depth carries into contained content, but
            // an opening or closing quote in it never advances the outer one.
            debug_assert_eq!(event.children_scope, quote_depths.len());
            quote_depths.push(depth);
        }
        states.push(state);
    }
    let starts = counters
        .iter()
        .map(|c| {
            c.auto
                .as_ref()
                .map_or(c.value, |a| a.sum.saturating_add(a.last))
        })
        .collect();
    (out, starts)
}
pub(super) fn build(dom: &Dom) -> Generated {
    let events = events(dom);
    let reversed = events
        .iter()
        .any(|e| e.reset.iter().any(|c| c.reversed && c.value.is_none()));
    let mut result = if reversed {
        let (_, starts) = run(dom, &events, None);
        run(dom, &events, Some(&starts)).0
    } else {
        run(dom, &events, None).0
    };
    result.dynamic = events.iter().any(|event| {
        event.tokens.as_ref().is_some_and(|tokens| {
            tokens
                .iter()
                .any(|token| matches!(token, Token::Counter { .. } | Token::Quote { .. }))
        }) || ["counter-reset", "counter-increment", "counter-set"]
            .iter()
            .any(|p| {
                if let Some(which) = event.pseudo {
                    dom.pseudo_style(event.node, which, p).is_some()
                } else {
                    dom.author_declares(event.node, p)
                }
            })
    });
    result
}

#[cfg(test)]
mod tests {
    use super::*;

    fn assert_before(dom: &Dom, expected: &[(&str, &str)]) {
        for &(id, text) in expected {
            assert_eq!(
                dom.pseudo_content(dom.get_by_id(id).unwrap(), PseudoEl::Before)
                    .as_deref(),
                Some(text),
                "{id}"
            );
        }
    }

    #[test]
    fn generated_counter_scopes_follow_used_style_containment() {
        for (declaration, before) in [
            ("contain:none", ["5", "6", "7"]),
            ("contain:style", ["5", "5.1", "6"]),
            ("contain:strict", ["5", "5.1", "6"]),
            ("contain:content", ["5", "5.1", "6"]),
            ("content-visibility:hidden", ["5", "5.1", "6"]),
            ("content-visibility:auto", ["5", "5.1", "6"]),
            ("display:contents;contain:style", ["4", "5", "6"]),
            (
                "display:contents;content-visibility:hidden",
                ["4", "5", "6"],
            ),
        ] {
            let mut dom = Dom::parse_document(&format!(
                r#"<style>
                    body {{counter-reset:n 4}}
                    .step {{counter-increment:n}}
                    .step::before {{content:counters(n,'.')}}
                </style><div id=boundary class=step style="{declaration}">
                    <div id=child class=step></div>
                </div><div id=outside class=step></div>"#,
            ));
            let expected = [
                ("boundary", before[0]),
                ("child", before[1]),
                ("outside", before[2]),
            ];
            assert_before(&dom, &expected);
            if declaration == "content-visibility:auto" {
                let boundary = dom.get_by_id("boundary").unwrap();
                dom.set_auto_content_state(boundary, Some(false));
                assert_before(&dom, &expected);
            }
        }
    }

    #[test]
    fn generated_contained_writes_preserve_outer_reversed_counters_and_quote_depth() {
        let dom = Dom::parse_document(
            r#"<style>
                body{counter-reset:reversed(n);quotes:'[' ']' '{' '}' '(' ')' '<' '>'}
                .decrement{counter-increment:n -1}
                .read::before{content:counters(n,'.')}
                .scoped{contain:style}
                .open::before{content:open-quote}
                .close::before{content:close-quote}
                #silent-open::before{content:no-open-quote}
                #silent-close::before{content:no-close-quote}
            </style><div id=first class="read decrement"></div>
            <div class=scoped><div id=set class=read style="counter-set:n 9"></div>
                <div id=increment class=read style="counter-increment:n 2"></div>
                <div style="counter-reset:reversed(n)">
                    <div id=reverse-first class="read decrement"></div>
                    <div class=scoped>
                        <div id=nested class=read style="counter-increment:n 3"></div>
                    </div>
                    <div id=reverse-last class="read decrement"></div>
                </div>
            </div><div id=last class="read decrement"></div>
            <div id=outer-open class=open></div>
            <div id=contained-open class="scoped open">
                <div id=inner-open class=open></div>
                <div class=scoped>
                    <div id=silent-open></div><div id=silent-close></div>
                    <div id=nested-quote class=open></div>
                </div>
                <div id=inner-close class=close></div>
            </div>
            <div id=outer-close class=close></div>
            <div id=unmatched-close class=close></div>"#,
        );
        assert_before(
            &dom,
            &[
                ("first", "2"),
                ("set", "2.9"),
                ("increment", "2.11"),
                ("reverse-first", "2.2"),
                ("nested", "2.2.3"),
                ("reverse-last", "2.1"),
                ("last", "1"),
                ("outer-open", "["),
                ("contained-open", "{"),
                ("inner-open", "("),
                ("nested-quote", "<"),
                ("inner-close", ")"),
                ("outer-close", "]"),
                ("unmatched-close", ""),
            ],
        );
    }

    #[test]
    fn generated_contained_lists_keep_markers_and_element_writes_in_order() {
        let dom = Dom::parse_document(
            r#"<style>
                .scoped{contain:style}
                #scoped-item::before{display:list-item;content:counters(list-item,'.')}
                #scoped-item::after{counter-increment:list-item;content:counter(list-item)}
            </style>
            <ol start=5 class=scoped><li id=a></li><li id=b value=8></li><li id=c></li></ol>
            <ol start=10><li id=scoped-item class=scoped></li>
                <div class=scoped><li id=d></li><li id=e></li></div><li id=f></li>
            </ol>
            <ol reversed start=12 class=scoped><li id=g></li><li id=h></li></ol>"#,
        );
        for (id, value) in [
            ("a", 1),
            ("b", 8),
            ("c", 9),
            ("scoped-item", 10),
            ("d", 1),
            ("e", 2),
            ("f", 11),
            ("g", 1),
            ("h", 2),
        ] {
            assert_eq!(
                dom.generated_values().list_items[&dom.get_by_id(id).unwrap()],
                value,
                "{id}"
            );
        }
        assert_before(&dom, &[("scoped-item", "10.1")]);
        assert_eq!(
            dom.pseudo_content(dom.get_by_id("scoped-item").unwrap(), PseudoEl::After)
                .as_deref(),
            Some("2")
        );
    }

    #[test]
    fn generated_counters_and_quotes_follow_slotted_containment_and_live_changes() {
        let mut dom = Dom::parse_document(
            r#"<style>
                body{counter-reset:n 3;quotes:'[' ']' '{' '}'}
                .count{counter-increment:n}
                #opener::before{content:open-quote}
                #assigned::before{content:counters(n,'.') open-quote}
                #outside::before{content:counter(n) close-quote}
            </style><div id=opener></div>
            <div id=host><div id=assigned class=count slot=body></div></div>
            <div id=outside class=count></div>"#,
        );
        let root = dom.attach_shadow(dom.get_by_id("host").unwrap());
        let wrapper = dom.create_element("div");
        let slot = dom.create_element("slot");
        dom.set_attr(slot, "name", "body");
        dom.set_attr(wrapper, "style", "contain:style");
        dom.append(wrapper, slot);
        dom.append(root, wrapper);

        assert_before(&dom, &[("assigned", "3.1{"), ("outside", "4]")]);
        dom.set_attr(wrapper, "style", "contain:none");
        assert_before(&dom, &[("assigned", "4{"), ("outside", "5}")]);
    }

    #[test]
    fn generated_counters_preserve_scope_order_visibility_and_mutations() {
        let mut dom = Dom::parse_document(
            r#"<style>
          body{counter-reset:Chapter 0} section{counter-increment:Chapter}
          section::before{content:counter(Chapter,upper-roman) ':'}
          ol{counter-reset:item} li{display:block} li::before{counter-increment:item;content:counters(item,'.') ' '}
          .hidden{visibility:hidden} .none{display:none} .contents{display:contents}
        </style><section id=a></section><section class=hidden id=b></section><section class=none></section><section class=contents></section><section id=c></section>
        <ol><li id=x><ol><li id=y></li></ol></li><li id=z></li></ol>"#,
        );
        for (id, text) in [
            ("a", "I:"),
            ("b", "II:"),
            ("c", "III:"),
            ("x", "1 "),
            ("y", "1.1 "),
            ("z", "2 "),
        ] {
            assert_eq!(
                dom.pseudo_content(dom.get_by_id(id).unwrap(), PseudoEl::Before)
                    .as_deref(),
                Some(text),
                "{id}"
            );
        }
        dom.set_attr(
            dom.get_by_id("a").unwrap(),
            "style",
            "counter-increment:Chapter 5",
        );
        assert_eq!(
            dom.pseudo_content(dom.get_by_id("c").unwrap(), PseudoEl::Before)
                .as_deref(),
            Some("VII:")
        );
        assert!(
            dom.take_dirty_targets().is_none(),
            "counter dependencies require full relayout"
        );
    }
    #[test]
    fn html_list_hints_and_counter_generation_use_the_same_cascade() {
        let mut dom = Dom::parse_document(
            r#"<!doctype html>
            <style>.override {counter-set: list-item 6; list-style-type: square}</style>
            <ol id=o start="+10xyz" reversed type=A dir=rtl>
            <li id=a dir=ltr></li><li id=b value="-3e10" type=i></li>
            <li id=c class=override type=A value=9></li>
            <li id=d></li></ol>
            <ul id=u type=CiRclE><li id=bullet type=none></li></ul>"#,
        );
        let o = dom.get_by_id("o").unwrap();
        let b = dom.get_by_id("b").unwrap();
        let prop = |dom: &Dom, id: &str, key: &str| {
            dom.computed_value_resolved(dom.get_by_id(id).unwrap(), key)
                .unwrap_or_default()
        };
        assert_eq!(prop(&dom, "o", "counter-reset"), "reversed(list-item) 11");
        assert_eq!(prop(&dom, "a", "list-style-type"), "upper-alpha");
        assert_eq!(prop(&dom, "a", "text-align"), "right");
        assert_eq!(prop(&dom, "b", "counter-set"), "list-item -3");
        assert_eq!(prop(&dom, "b", "list-style-type"), "lower-roman");
        assert_eq!(prop(&dom, "c", "list-style-type"), "square");
        assert_eq!(prop(&dom, "u", "list-style-type"), "circle");
        assert_eq!(prop(&dom, "bullet", "list-style-type"), "none");
        for (id, n) in [("a", 10), ("b", -3), ("c", 6), ("d", 5)] {
            assert_eq!(
                dom.generated_values().list_items[&dom.get_by_id(id).unwrap()],
                n,
                "{id}"
            );
        }
        dom.set_attr(o, "start", "  8.5");
        dom.remove_attr(o, "reversed");
        dom.set_attr(b, "value", "+14xyz");
        assert_eq!(prop(&dom, "o", "counter-reset"), "list-item 7");
        assert_eq!(dom.generated_values().list_items[&b], 14);
        assert_eq!(
            dom.generated_values().list_items[&dom.get_by_id("d").unwrap()],
            7
        );
        let dom = Dom::parse_document("<li id=loose></li><ul><li id=inside></li></ul>");
        assert_eq!(prop(&dom, "loose", "list-style-position"), "inside");
        assert_ne!(prop(&dom, "inside", "list-style-position"), "inside");
    }

    #[test]
    fn misnested_lists_do_not_lend_their_counter_to_following_items() {
        // CSS Lists 3 #list-item-counter and HTML #ordinal-value: the items
        // after a `ul` that is a direct child of an `ol` (tw33dlieweenie.
        // neocities.org's menu) continue the `ol`'s numbering, as in Gecko
        // and Blink. An item resetting `list-item` itself starts its own
        // counter, which the next item does not inherit (Gecko: X, IX).
        let dom = Dom::parse_document(
            r#"<ol><li id=a></li><li></li><li id=c></li>
            <ul><li></li><li></li><li></li><li id=d></li></ul>
            <li id=e></li><li></li><li></li><li id=h></li><ul><li id=i></li></ul>
            <li id=k></li><li id=m style="counter-reset:list-item 9"></li><li id=n></li></ol>"#,
        );
        for (id, value) in [
            ("a", 1),
            ("c", 3),
            ("d", 4),
            ("e", 4),
            ("h", 7),
            ("i", 1),
            ("k", 8),
            ("m", 10),
            ("n", 9),
        ] {
            assert_eq!(
                dom.generated_values().list_items[&dom.get_by_id(id).unwrap()],
                value,
                "{id}"
            );
        }
    }
    #[test]
    fn generated_reversed_counters_quotes_and_custom_styles() {
        let dom = Dom::parse_document(
            r#"<style>
          @counter-style Steps {system:extends upper-alpha;suffix:') ';}
          ol {list-style-type:Steps}
          .reverse{counter-reset:reversed(n)} .reverse span{counter-increment:n -1}
          .reverse span::before{content:counter(n)}
          q{quotes:'[' ']' '{' '}'}
        </style><ol reversed><li id=a></li><li id=b></li><li id=c></li></ol>
        <div class=reverse><span id=x></span><span id=y></span></div><q id=q1><q id=q2></q></q>"#,
        );
        for (id, text) in [("a", "C) "), ("b", "B) "), ("c", "A) ")] {
            assert_eq!(
                dom.css_list_marker(dom.get_by_id(id).unwrap(), "Steps"),
                text
            );
        }
        for (id, text) in [("x", "2"), ("y", "1"), ("q1", "["), ("q2", "{")] {
            assert_eq!(
                dom.pseudo_content(dom.get_by_id(id).unwrap(), PseudoEl::Before)
                    .as_deref(),
                Some(text),
                "{id}"
            );
        }
        assert_eq!(
            dom.pseudo_content(dom.get_by_id("q2").unwrap(), PseudoEl::After)
                .as_deref(),
            Some("}")
        );
        assert_eq!(
            dom.pseudo_content(dom.get_by_id("q1").unwrap(), PseudoEl::After)
                .as_deref(),
            Some("]")
        );
    }
}
