//! CSS Cascade 6 #scoped-styles, #scope-limits, #scope-scope and
//! #cascade-proximity. Scoping restricts the subject. Matching the rest
//! of a selector can still inspect nodes above a scoping root.

use super::*;
use std::sync::Arc;

/// Shared by the rules of a group. The memory cache holds only parsed
/// selectors. Binding an implicit root to the stylesheet's owner happens
/// separately for each use, including repeated identical style blocks.
#[derive(Clone)]
pub(super) struct Scope {
    start: Arc<[Complex]>,
    end: Arc<[Complex]>,
    outer: Option<Arc<Scope>>,
    implicit: bool,
    pub(super) imported: bool,
    owner: Option<NodeId>,
}

/// CSS Cascade 6 #scope-syntax. Keep the two selector lists separate
/// even when a selector contains a string, function, or nested "to".
pub(super) fn boundaries(text: &str) -> Option<(Option<&str>, Option<&str>)> {
    fn boundary<'a>(p: &mut cssparser::Parser<'a>) -> Result<&'a str, cssparser::ParseError<()>> {
        p.expect_parenthesis_block()?;
        p.parse_nested_block(|p| {
            let start = p.position();
            while p.next().is_ok() {}
            let text = p.slice_from(start).trim();
            if text.is_empty() {
                return Err(cssparser::ParseError::custom(()));
            }
            Ok(text)
        })
    }
    let mut parser = cssparser::Parser::new(text);
    let start = parser.try_parse(boundary).ok();
    let end = if parser.is_exhausted() {
        None
    } else {
        parser.expect_ident_matching("to").ok()?;
        Some(boundary(&mut parser).ok()?)
    };
    parser.expect_exhausted().ok()?;
    Some((start, end))
}

fn references_scope(selector: &str) -> bool {
    fn scan<'i>(
        p: &mut cssparser::Parser<'i>,
        depth: usize,
    ) -> Result<bool, cssparser::ParseError<()>> {
        if depth > 128 {
            return Ok(false);
        }
        let mut colon = false;
        let mut found = false;
        // parse_nested_block requires complete consumption. Keep stepping
        // over the remaining components when :scope is an early argument
        // of :is(), :not() or another selector-list function.
        while let Ok(token) = p.next_including_whitespace() {
            if found {
                continue;
            }
            found = matches!(token, cssparser::Token::Ident(name)
                if colon && name.eq_ignore_ascii_case("scope"));
            colon = matches!(token, cssparser::Token::Colon);
            if matches!(token, cssparser::Token::Function(_)) {
                found = p.parse_nested_block(|p| scan(p, depth + 1))?;
            }
        }
        Ok(found)
    }
    selector.contains(':') && scan(&mut cssparser::Parser::new(selector), 0).unwrap_or(false)
}

/// CSS Cascade 6 #scoped-rules. Implicit descendant and explicit child
/// combinators use a zero-specificity anchor, just like an explicit &.
/// An authored :scope keeps its ordinary pseudo-class specificity.
pub(super) fn relative(selector: &str) -> String {
    let selector = selector.trim();
    let (value, explicit) = replace_nesting_tokens(selector, ":where(:scope)");
    if !selector.starts_with(['>', '+', '~']) && (explicit || references_scope(selector)) {
        value
    } else {
        format!(":where(:scope) {value}")
    }
}

pub(super) fn relative_list(list: &str) -> String {
    split_top_level(list, ',')
        .into_iter()
        .map(relative)
        .collect::<Vec<_>>()
        .join(", ")
}

impl Scope {
    pub(super) fn parse(
        prelude: &str,
        namespaces: &SelectorNamespaces,
        outer: Option<&Arc<Self>>,
        parent_rule: Option<&str>,
    ) -> Option<Arc<Self>> {
        let imported = prelude.starts_with('\0');
        let (start, end) = boundaries(prelude.strip_prefix('\0').unwrap_or(prelude))?;
        let parse = |part: &str| parse_resolved_complex(part, namespaces, false);
        let start = match start {
            Some(text) => parse_selector_list_without_pseudo_elements(text, |part| {
                if part.is_empty() {
                    return None;
                }
                let selector = if let Some(parent) = parent_rule {
                    expand_nesting(part, parent)
                } else if !imported && outer.is_some_and(|scope| !scope.imported) {
                    relative(part)
                } else {
                    replace_nesting_tokens(part, ":scope").0
                };
                parse(&selector)
            })?,
            None => Vec::new(),
        };
        let end = match end {
            Some(text) => parse_selector_list_without_pseudo_elements(text, |part| {
                if part.is_empty() {
                    return None;
                }
                parse(&relative(part))
            })?,
            None => Vec::new(),
        };
        Some(Arc::new(Self {
            implicit: start.is_empty() || outer.is_some_and(|scope| scope.implicit),
            imported,
            start: start.into(),
            end: end.into(),
            outer: outer.cloned(),
            owner: None,
        }))
    }

    pub(super) fn bind(rules: &mut [StyleRule], root: NodeId) {
        let mut bound = FxHashMap::default();
        for rule in rules {
            if let Some(scope) = &mut rule.scope
                && scope.implicit
            {
                let source = Arc::as_ptr(scope);
                let entry = bound.entry(source).or_insert_with(|| {
                    let mut copy = (**scope).clone();
                    copy.owner = Some(root);
                    Arc::new(copy)
                });
                *scope = entry.clone();
            }
        }
    }

    /// Multiple rules in a group share the same boundaries. Identical
    /// cached sheets with different owners also share selector storage.
    pub(super) fn account(
        &self,
        scopes: &mut FxHashSet<*const Scope>,
        selectors: &mut FxHashSet<*const Complex>,
    ) -> usize {
        let mut bytes = 0usize;
        let mut current = Some(self);
        while let Some(node) = current {
            if !scopes.insert(std::ptr::from_ref(node)) {
                break;
            }
            bytes = bytes.saturating_add(std::mem::size_of::<Self>());
            for list in [&node.start, &node.end] {
                if !list.is_empty() && selectors.insert(list.as_ptr()) {
                    bytes = bytes.saturating_add(std::mem::size_of_val(&**list));
                    for selector in list.iter() {
                        bytes = bytes.saturating_add(selector.retained_bytes());
                    }
                }
            }
            current = node.outer();
        }
        bytes
    }

    pub(super) fn outer(&self) -> Option<&Self> {
        self.outer.as_deref()
    }

    pub(super) fn selectors(&self) -> impl Iterator<Item = &Complex> {
        self.start.iter().chain(self.end.iter())
    }

    /// CSS Cascade 6 #scope-limits. The limit is exclusive, including
    /// the matching limit element itself. The root cannot be its own
    /// limiting descendant.
    fn inside(
        &self,
        view: &StyleView<'_>,
        subject: NodeId,
        root: NodeId,
        context: SelectorContext<'_>,
    ) -> bool {
        if self.end.is_empty() {
            return true;
        }
        let mut cursor = subject;
        while cursor != root {
            if self
                .end
                .iter()
                .any(|sel| view.matches_complex_in(cursor, &sel.0, context))
            {
                return false;
            }
            let Some(parent) = view.selector_parent_in(cursor, context) else {
                return false;
            };
            cursor = parent;
        }
        true
    }

    fn starts(
        &self,
        view: &StyleView<'_>,
        node: NodeId,
        context: SelectorContext<'_>,
        owner: Option<NodeId>,
    ) -> bool {
        if self.start.is_empty() {
            return match owner.or(context.shadow_host) {
                Some(root) => node == root,
                None => view.nodes.is_document(node),
            };
        }
        self.start
            .iter()
            .any(|sel| view.matches_complex_in(node, &sel.0, context))
    }

    /// Cascade 6 #scope-limits. A sheet with no owner node uses
    /// its containing tree's root. An adopted document sheet therefore
    /// has a virtual root above the document element (Selectors 4
    /// #the-scope-pseudo). Stop there even for an embedded document.
    fn parent(
        &self,
        view: &StyleView<'_>,
        node: NodeId,
        context: SelectorContext<'_>,
        owner: Option<NodeId>,
    ) -> Option<NodeId> {
        if self.start.is_empty() && owner.is_none() && context.shadow_host.is_none() {
            return if view.nodes.is_document(node) {
                None
            } else {
                view.nodes.parent(node)
            };
        }
        view.selector_parent_in(node, context)
    }

    /// Return the nearest matching root's distance. A nearer overlapping
    /// root may be excluded by a limit or fail an explicit :scope test.
    /// Keep alternate roots for the next level, without enumerating the
    /// cross product of all nested scopes. The single-scope path needs
    /// no per-subject collections.
    pub(super) fn distance(
        &self,
        view: &StyleView<'_>,
        subject: NodeId,
        selector: &Complex,
        mut context: SelectorContext<'_>,
    ) -> Option<usize> {
        // A cached prefix is valid only with the same scope anchor.
        context.ancestors = None;
        context.memo = None;
        context.memo_prefixes = false;
        let mut outside = Vec::new();
        if let Some(parent) = self.outer() {
            let mut chain = Vec::new();
            let mut cursor = Some(parent);
            while let Some(level) = cursor {
                chain.push(level);
                cursor = level.outer();
            }
            for level in chain.into_iter().rev() {
                outside = level.roots(view, subject, context, self.owner, &outside);
                if outside.is_empty() {
                    return None;
                }
            }
        }
        let mut node = Some(subject);
        let mut depth = 0;
        while let Some(id) = node {
            if outside.last().is_some_and(|&(limit, _)| depth > limit) {
                break;
            }
            if self.root_matches(view, id, depth, context, self.owner, &outside) {
                let inner = SelectorContext {
                    scope: Some(id),
                    ..context
                };
                if self.inside(view, subject, id, inner)
                    && view.matches_complex_uncached(subject, &selector.0, inner)
                {
                    return Some(depth);
                }
            }
            node = self.parent(view, id, context, self.owner);
            depth += 1;
        }
        None
    }

    fn root_matches(
        &self,
        view: &StyleView<'_>,
        id: NodeId,
        depth: usize,
        context: SelectorContext<'_>,
        owner: Option<NodeId>,
        outside: &[(usize, NodeId)],
    ) -> bool {
        if outside.is_empty() {
            self.starts(view, id, context, owner)
        } else {
            outside
                .iter()
                .rev()
                .take_while(|(limit, _)| depth <= *limit)
                .any(|&(_, outer)| {
                    self.starts(
                        view,
                        id,
                        SelectorContext {
                            scope: Some(outer),
                            ..context
                        },
                        owner,
                    )
                })
        }
    }

    fn roots(
        &self,
        view: &StyleView<'_>,
        subject: NodeId,
        context: SelectorContext<'_>,
        owner: Option<NodeId>,
        outside: &[(usize, NodeId)],
    ) -> Vec<(usize, NodeId)> {
        let mut result = Vec::new();
        let mut node = Some(subject);
        let mut depth = 0;
        while let Some(id) = node {
            if outside.last().is_some_and(|&(limit, _)| depth > limit) {
                break;
            }
            if self.root_matches(view, id, depth, context, owner, outside)
                && self.inside(
                    view,
                    subject,
                    id,
                    SelectorContext {
                        scope: Some(id),
                        ..context
                    },
                )
            {
                result.push((depth, id));
            }
            node = self.parent(view, id, context, owner);
            depth += 1;
        }
        result
    }
}

impl StyleRule {
    /// Cascade 6 #cascade-proximity compares the distance after the
    /// selector specificity and before source order. Unscoped rules
    /// have infinite distance.
    pub(super) fn weight(
        &self,
        view: &StyleView<'_>,
        id: NodeId,
        host: Option<NodeId>,
    ) -> ((u32, u32, u32), usize) {
        let rank = self
            .scope
            .as_ref()
            .and_then(|scope| {
                scope.distance(
                    view,
                    id,
                    &self.selector,
                    SelectorContext {
                        scope: None,
                        shadow_host: host,
                        relative_anchor: None,
                        memo: None,
                        memo_prefixes: false,
                        ancestors: None,
                        classes: ClassMemo::None,
                    },
                )
            })
            .map_or(0, |depth| usize::MAX - depth);
        (self.specificity, rank)
    }
}

/// Cascade 6 #scoped-declarations: property runs target the scope root
/// without adding specificity. Retain intervening rules, including global
/// named definitions, at their original source positions.
pub(super) fn sheet_body(block: &str) -> Cow<'_, str> {
    let (first, children) = split_block(block);
    if first.trim().is_empty()
        && !children
            .iter()
            .any(|child| matches!(child, NestedItem::Declarations(_)))
    {
        return Cow::Borrowed(block);
    }
    let mut out = String::with_capacity(block.len());
    for child in std::iter::once(NestedItem::Declarations(first)).chain(children) {
        match child {
            NestedItem::Declarations(text) if !text.trim().is_empty() => {
                for statement in split_top_level(text, ';') {
                    if statement.trim().starts_with('@') {
                        out.push_str(statement);
                        out.push(';');
                    } else if !statement.trim().is_empty() {
                        out.push_str(":where(:scope){");
                        out.push_str(statement);
                        out.push('}');
                    }
                }
            }
            NestedItem::Rule(sel, content) => {
                out.push_str(sel);
                out.push('{');
                out.push_str(content);
                out.push('}');
            }
            _ => {}
        }
    }
    Cow::Owned(out)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn value(dom: &Dom, id: &str, name: &str) -> String {
        dom.cssom_resolved_value(dom.get_by_id(id).unwrap(), name)
            .unwrap()
    }

    #[test]
    fn scope_proximity_limits_invalidation_and_specificity() {
        let mut dom = Dom::parse_document(
            r#"<!doctype html>
          <style>
            @scope (.near) to (> .stop) {
                p {color:green}
                & {margin-left:11px}
                .other {padding-left:12px}
            }
            @scope (#far) {
                p {color:red}
                .other {padding-left:8px}
            }
            p {color:blue}
            .near p.special {color:purple}
            .near {margin-left:5px}
          </style>
          <div id=far><section id=root class=near>
            <div id=edge><p id=a class=other>One</p></div>
            <p id=b class=special>Two</p>
          </section></div><p id=out>Three</p>"#,
        );
        let root = dom.get_by_id("root").unwrap();
        let edge = dom.get_by_id("edge").unwrap();
        assert_eq!(value(&dom, "a", "color"), "rgb(0, 128, 0)");
        assert_eq!(value(&dom, "a", "padding-left"), "12px");
        assert_eq!(value(&dom, "b", "color"), "rgb(128, 0, 128)");
        assert_eq!(value(&dom, "out", "color"), "rgb(0, 0, 255)");
        assert_eq!(value(&dom, "root", "margin-left"), "5px");
        dom.set_attr(edge, "class", "stop");
        assert_eq!(value(&dom, "a", "color"), "rgb(255, 0, 0)");
        dom.remove_attr(edge, "class");
        assert_eq!(value(&dom, "a", "color"), "rgb(0, 128, 0)");
        dom.remove_attr(root, "class");
        assert_eq!(value(&dom, "a", "color"), "rgb(255, 0, 0)");
        dom.set_attr(root, "class", "near");
        assert_eq!(value(&dom, "a", "color"), "rgb(0, 128, 0)");
    }

    #[test]
    fn scope_implicit_anchors_follow_owners_and_stay_out_of_the_sheet_cache() {
        let mut dom = Dom::parse_document(
            r#"<!doctype html>
          <div id=first>
            <style id=s1>@scope {margin-top:7px; > i {color:lime}}</style>
            <i id=a>A</i>
          </div>
          <div id=second>
            <style id=s2>@scope {margin-top:7px; > i {color:lime}}</style>
            <i id=b>B</i>
          </div>
          <div id=third><i id=c>C</i></div>"#,
        );
        let s = dom.get_by_id("s1").unwrap();
        let third = dom.get_by_id("third").unwrap();
        for id in ["first", "second"] {
            assert_eq!(value(&dom, id, "margin-top"), "7px");
        }
        assert_eq!(value(&dom, "a", "color"), "rgb(0, 255, 0)");
        assert_eq!(value(&dom, "b", "color"), "rgb(0, 255, 0)");
        assert_ne!(value(&dom, "c", "color"), "rgb(0, 255, 0)");
        dom.append(third, s);
        assert_ne!(value(&dom, "a", "color"), "rgb(0, 255, 0)");
        assert_eq!(value(&dom, "b", "color"), "rgb(0, 255, 0)");
        assert_eq!(value(&dom, "c", "color"), "rgb(0, 255, 0)");
    }

    #[test]
    fn scope_nested_roots_consider_overlaps_and_starting_styles() {
        let mut dom = Dom::parse_document(
            r#"<!doctype html>
          <style>
            @scope (.outer) to (.cut) { @scope (.component) {
                :scope { padding-left:25px; }
                @starting-style { b { width:100px } }
            } }
            @scope (.outer) { :scope > .outer b {margin-left:8px} }
            b {display:block; width:200px; transition:width 2s linear}
          </style>
          <main class=outer><div class=outer>
            <div class=component id=inside><b id=a>A</b></div>
            <div class=cut><div class=component id=other><b id=b>B</b></div></div>
          </div></main>"#,
        );
        dom.set_viewport_px(500., 300.);
        dom.update_css_transitions(0.);
        dom.update_css_transitions(1.);
        assert_eq!(value(&dom, "inside", "padding-left"), "25px");
        assert_ne!(value(&dom, "other", "padding-left"), "25px");
        assert_eq!(value(&dom, "a", "margin-left"), "8px");
        assert_eq!(value(&dom, "a", "width"), "150px");
        assert_eq!(value(&dom, "b", "width"), "200px");
    }

    #[test]
    fn adopted_scope_anchors_at_the_document_and_never_above_it() {
        let mut dom = Dom::parse_document(
            "<!doctype html><html id=h><body id=b><i id=i></i><section class=limit><i id=out></i></section></body></html>",
        );
        dom.set_adopted_styles(
            DOCUMENT,
            "@scope to (.limit) {
               z-index:10;
               :scope {margin-top:7px}
               html {padding-top:12px}
               > html {padding-left:14px}
               > body {padding-left:16px}
               :scope > html > body {padding-bottom:18px}
               @scope (body) { :scope > i {padding-top:20px} }
               i {margin-left:8px}
             }",
        );
        assert_eq!(value(&dom, "h", "padding-top"), "12px");
        assert_eq!(value(&dom, "h", "padding-left"), "14px");
        assert_ne!(value(&dom, "b", "padding-left"), "16px");
        assert_eq!(value(&dom, "b", "padding-bottom"), "18px");
        assert_eq!(value(&dom, "h", "z-index"), "auto");
        assert_ne!(value(&dom, "h", "margin-top"), "7px");
        assert_eq!(value(&dom, "i", "padding-top"), "20px");
        assert_eq!(value(&dom, "i", "margin-left"), "8px");
        assert_ne!(value(&dom, "out", "margin-left"), "8px");
    }

    #[test]
    fn scope_is_recognized_anywhere_in_a_logical_function() {
        for selector in [
            ":is(:scope,.x)",
            ":is(.x, :scope)",
            ":where(:is(:scope,.x), .y) > span",
            ":not(:scope:hover)",
            ":is(:ScOpE,.a) > .b",
            r":where(:\73 cope, .s)",
        ] {
            assert_eq!(relative(selector), selector);
        }
        for selector in [".x", ":is(.x,.y)", r#"[title=":scope"]"#, "> :scope"] {
            assert_eq!(relative(selector), format!(":where(:scope) {selector}"));
        }
    }

    #[test]
    fn scope_shadow_host_and_children_use_proximity_inside_is() {
        let mut dom = Dom::parse_document("<!doctype html><main class=host id=h></main>");
        let host = dom.get_by_id("h").unwrap();
        let root = dom.attach_shadow(host);
        let child = dom.create_element("i");
        dom.set_attribute_ns(child, None, None, "class", "a");
        dom.append(root, child);
        dom.set_adopted_styles(
            root,
            ":is(:scope, .a, .host){z-index:2}
             @scope (:host) { :is(:scope,.a) {z-index:1} }",
        );
        assert_eq!(value(&dom, "h", "z-index"), "1", "shadow host");
        assert_eq!(
            dom.cssom_resolved_value(child, "z-index").as_deref(),
            Some("1"),
            "child"
        );
    }

    #[test]
    fn scope_implicit_shadow_root_uses_the_featureless_host() {
        let mut dom = Dom::parse_document("<!doctype html><main id=h></main><i id=outside></i>");
        let host = dom.get_by_id("h").unwrap();
        let root = dom.attach_shadow(host);
        let child = dom.create_element("i");
        dom.append(root, child);
        dom.set_adopted_styles(
            root,
            "@scope { :scope {padding-left:4px} > i {color:blue} }",
        );
        assert_eq!(value(&dom, "h", "padding-left"), "4px");
        assert_eq!(
            dom.cssom_resolved_value(child, "color").as_deref(),
            Some("rgb(0, 0, 255)")
        );
        assert_ne!(value(&dom, "outside", "color"), "rgb(0, 0, 255)");
    }
}
