//! Used content visibility (CSS Containment 2 #content-visibility and
//! #skips-its-contents). The container keeps its own CSS box. Skipped
//! descendants remain measurable when an API explicitly requests layout.

use super::*;

type Revision = (u64, u64, u64);

#[derive(Default)]
pub(super) struct State {
    pub(super) auto: FxHashMap<NodeId, Auto>,
    participation: std::cell::Cell<Option<(Revision, bool)>>,
    auto_participation: std::cell::Cell<Option<(Revision, bool)>>,
    ancestors: RefCell<(Option<Revision>, FxHashMap<NodeId, u8>)>,
    hidden_subjects: RefCell<Option<(u64, std::rc::Rc<HiddenSubjects>)>>,
    focus_change_pending: bool,
    measured_hidden: std::cell::Cell<Option<Revision>>,
}

#[derive(Default)]
pub(super) struct Auto {
    pub(super) skipped: Option<bool>,
    /// Last viewport sample. Noninitial samples affect rendering on the
    /// subsequent rendering opportunity (CSS Containment 2 #cv-notes).
    near: Option<bool>,
}

const HIDDEN: u8 = 1;
const AUTO: u8 = 2;
const HIDDEN_ONLY: u8 = 4;

pub(super) fn declaration_may_be_auto(value: &str) -> bool {
    let value = value.trim();
    !["hidden", "visible", "initial", "unset"]
        .iter()
        .any(|keyword| value.eq_ignore_ascii_case(keyword))
}

fn may_declare_content_visibility(text: &str) -> bool {
    text.as_bytes().contains(&b'\\')
        || text
            .as_bytes()
            .windows(18)
            .any(|word| word.eq_ignore_ascii_case(b"content-visibility"))
}

fn declaration_may_be_hidden(value: &str) -> bool {
    !["auto", "visible", "initial", "unset"]
        .iter()
        .any(|keyword| value.trim().eq_ignore_ascii_case(keyword))
}

fn may_declare_visibility_override(text: &str) -> bool {
    // CSS Cascade 5 #all-shorthand can also declare this longhand. The
    // lexical check rejects only impossible input, including escaped names.
    if !may_declare_content_visibility(text)
        && !text
            .as_bytes()
            .windows(3)
            .any(|word| word.eq_ignore_ascii_case(b"all"))
    {
        return false;
    }
    if text.len() > 16 * 1024 {
        return true;
    }
    // CSS Syntax 3 #consume-declaration starts with an identifier and a
    // colon. Probe those tokens, including escaped names and nested blocks,
    // without treating an incidental value (e.g. transition:all) or part
    // of a custom-property name as a possible declaration. This is a
    // necessary-token test only: uncertain or expensive sources still use
    // the canonical cascade.
    fn prove_absent(
        input: &mut cssparser::Parser<'_>,
        tokens: &mut usize,
    ) -> Result<(), cssparser::ParseError<()>> {
        use cssparser::{BasicParseErrorKind, Token};
        loop {
            let token = match input.next().cloned() {
                Ok(token) => token,
                Err(error) if matches!(error.kind, BasicParseErrorKind::EndOfInput) => {
                    return Ok(());
                }
                Err(error) => return Err(error.into()),
            };
            if *tokens == 0 || token.is_parse_error() {
                return Err(cssparser::ParseError::custom(()));
            }
            *tokens -= 1;
            match token {
                Token::Ident(name)
                    if (name.eq_ignore_ascii_case("all")
                        || name.eq_ignore_ascii_case("content-visibility"))
                        && input.try_parse(|input| input.expect_colon()).is_ok() =>
                {
                    return Err(cssparser::ParseError::custom(()));
                }
                Token::Function(_)
                | Token::ParenthesisBlock
                | Token::SquareBracketBlock
                | Token::CurlyBracketBlock => {
                    input.parse_nested_block(|nested| prove_absent(nested, tokens))?;
                }
                _ => {}
            }
        }
    }
    let mut parser = cssparser::Parser::new(text);
    parser.set_nested_block_limit(32);
    prove_absent(&mut parser, &mut 4096).is_err()
}

/// Necessary selector subjects, never selector results. A possible hit
/// always goes through the normal cascade and used containment checks.
#[derive(Default)]
pub(super) struct HiddenSubjects {
    universal: bool,
    keys: Vec<rule_index::Key<Box<str>>>,
}

impl HiddenSubjects {
    pub(super) fn from_rules(rules: &[StyleRule]) -> Self {
        let mut subjects = Self::default();
        for rule in rules {
            if !rule.decls.iter().any(|(key, (_, value))| {
                key == "content-visibility" && declaration_may_be_hidden(value)
            }) {
                continue;
            }
            let Some((_, subject)) = rule.selector.0.last() else {
                continue;
            };
            // Projected declarations can target a different element than the
            // originating compound. Leave them to the cross-tree cascade.
            if is_part_rule(rule) || subject.slotted.is_some() {
                return Self {
                    universal: true,
                    keys: Vec::new(),
                };
            }
            if subject.pseudo.is_some() {
                continue;
            }
            let Some(keys) = rule_index::subject_keys(subject) else {
                return Self {
                    universal: true,
                    keys: Vec::new(),
                };
            };
            for key in keys {
                subjects.insert(key.into_owned());
            }
        }
        subjects
    }

    fn insert(&mut self, key: rule_index::Key<Box<str>>) {
        if self.universal || self.keys.contains(&key) {
            return;
        }
        // Keep the bound small even for generated stylesheets with thousands
        // of distinct selectors or exceptionally long names.
        if self.keys.len() == 64 || key_len(&key) > 256 {
            *self = Self {
                universal: true,
                keys: Vec::new(),
            };
        } else {
            self.keys.push(key);
        }
    }

    fn add(&mut self, other: &Self) {
        if other.universal {
            *self = Self {
                universal: true,
                keys: Vec::new(),
            };
        } else {
            for key in &other.keys {
                self.insert(key.clone());
            }
        }
    }

    pub(super) fn retained_bytes(&self) -> usize {
        self.keys.capacity() * std::mem::size_of::<rule_index::Key<Box<str>>>()
            + self.keys.iter().map(key_len).sum::<usize>()
    }

    fn may_match(&self, dom: &Dom, id: NodeId) -> bool {
        use rule_index::Key;
        self.universal
            || self.keys.iter().any(|key| match key {
                Key::Id(value) => dom
                    .attr(id, "id")
                    .is_some_and(|attr| attr.eq_ignore_ascii_case(value)),
                Key::Class(value) => dom.attr(id, "class").is_some_and(|attr| {
                    attr.split_ascii_whitespace()
                        .any(|class| class.eq_ignore_ascii_case(value))
                }),
                Key::Tag(value) => dom
                    .tag_name(id)
                    .is_some_and(|tag| tag.eq_ignore_ascii_case(value)),
                Key::Attribute(value) => dom
                    .style_view()
                    .nodes
                    .attr_names(id)
                    .any(|attr| attr.eq_ignore_ascii_case(value)),
            })
    }
}

fn key_len(key: &rule_index::Key<Box<str>>) -> usize {
    use rule_index::Key;
    match key {
        Key::Id(value) | Key::Class(value) | Key::Tag(value) | Key::Attribute(value) => value.len(),
    }
}

impl State {
    pub(super) fn retained_bytes(&self) -> usize {
        self.auto.capacity() * std::mem::size_of::<(NodeId, Auto)>()
            + self.ancestors.borrow().1.capacity() * std::mem::size_of::<(NodeId, u8)>()
            + self
                .hidden_subjects
                .borrow()
                .as_ref()
                .map_or(0, |(_, subjects)| subjects.retained_bytes())
    }

    pub(super) fn forget(&mut self, id: NodeId) {
        self.auto.remove(&id);
        self.ancestors.get_mut().1.remove(&id);
    }
}

impl Dom {
    pub(crate) fn content_visibility_may_be_declared_in(source: &str) -> bool {
        may_declare_content_visibility(source)
    }

    fn content_visibility_revision(&self) -> Revision {
        (
            self.epoch(),
            self.style_value_epoch,
            self.layout_presentation_epoch,
        )
    }

    /// Both stylesheet and inline declarations participate. The document-wide
    /// negative result avoids walking flat-tree ancestors for each paint/hit.
    pub(crate) fn may_have_content_visibility(&self) -> bool {
        let cache = &self.content_visibility.participation;
        if let Some((revision, found)) = cache.get()
            && revision == self.content_visibility_revision()
        {
            return found;
        }
        let found = self.style_index().has_content_visibility
            || self.animations.supplies_content_visibility()
            || self.nodes.iter().any(|node| {
                matches!(&node.data, NodeData::Element { name, attrs, .. }
                if (name.ns == ns!(html) && name.local == local_name!("details"))
                    || attrs.iter().any(|attr| {
                        (&*attr.name.local == "style" && may_declare_content_visibility(&attr.value))
                            || (&*attr.name.local == "hidden" && attr.value.eq_ignore_ascii_case("until-found"))
                    }))
            });
        cache.set(Some((self.content_visibility_revision(), found)));
        found
    }

    /// Literal hidden/visible declarations never need viewport sampling.
    /// Keep substitution and animation sources conservative.
    pub(crate) fn may_have_auto_content_visibility(&self) -> bool {
        if !self.may_have_content_visibility() {
            return false;
        }
        let cache = &self.content_visibility.auto_participation;
        let revision = self.content_visibility_revision();
        if let Some((at, found)) = cache.get()
            && at == revision
        {
            return found;
        }
        let found = self.style_index().has_auto_content_visibility
            || self.animations.supplies_content_visibility()
            || self.nodes.iter().any(|node| {
                matches!(&node.data, NodeData::Element { attrs, .. } if attrs.iter().any(|attr| {
                    &*attr.name.local == "style" && may_declare_content_visibility(&attr.value)
                        && parse_declaration_block(&attr.value, false).into_iter()
                            .any(|(key, value, _)| key == "content-visibility" && declaration_may_be_auto(&value))
                }))
            });
        cache.set(Some((revision, found)));
        found
    }

    pub(crate) fn auto_content_state(&self, id: NodeId) -> Option<bool> {
        self.content_visibility.auto.get(&id)?.skipped
    }

    pub(crate) fn auto_content_proximity(&self, id: NodeId) -> Option<bool> {
        self.content_visibility.auto.get(&id)?.near
    }

    pub(crate) fn record_auto_content_proximity(&mut self, id: NodeId, near: bool) {
        self.content_visibility.auto.entry(id).or_default().near = Some(near);
    }

    pub(crate) fn tracked_auto_content_nodes(&self) -> impl Iterator<Item = NodeId> + '_ {
        self.content_visibility.auto.keys().copied()
    }

    pub(super) fn note_auto_content_focus_change(
        &mut self,
        previous: Option<NodeId>,
        current: Option<NodeId>,
    ) {
        if self.content_visibility.auto.is_empty() || self.content_visibility.focus_change_pending {
            return;
        }
        for target in previous.into_iter().chain(current) {
            let mut ancestors = std::iter::successors(Some(target), |&node| self.parent_flat(node));
            if ancestors.any(|node| {
                self.content_visibility
                    .auto
                    .get(&node)
                    .is_some_and(|auto| auto.near != Some(true))
            }) {
                self.content_visibility.focus_change_pending = true;
                return;
            }
        }
    }

    pub(crate) fn take_auto_content_focus_change(&mut self) -> bool {
        std::mem::take(&mut self.content_visibility.focus_change_pending)
    }

    /// The style or connection change already invalidated layout. Discard
    /// the observation without registering another transition to "skipped".
    pub(crate) fn reset_auto_content_observation(&mut self, id: NodeId) {
        self.content_visibility.auto.remove(&id);
    }

    pub(crate) fn reset_auto_content_observations(&mut self) {
        self.content_visibility.auto.clear();
    }

    /// CSS Containment 2 #proximity-to-the-viewport: disconnecting an auto
    /// element resets its observation, even if it is reinserted this turn.
    pub(super) fn reset_auto_content_subtree_observations(&mut self, root: NodeId) {
        if self.content_visibility.auto.is_empty() {
            return;
        }
        let mut auto = std::mem::take(&mut self.content_visibility.auto);
        self.visit_shadow_including_subtree(root, |id| {
            auto.remove(&id);
            !auto.is_empty()
        });
        self.content_visibility.auto = auto;
    }

    pub(crate) fn set_auto_content_state(&mut self, id: NodeId, skipped: Option<bool>) -> bool {
        let old = match skipped {
            Some(value) => self
                .content_visibility
                .auto
                .entry(id)
                .or_default()
                .skipped
                .replace(value),
            None => self
                .content_visibility
                .auto
                .remove(&id)
                .and_then(|state| state.skipped),
        };
        if old == skipped {
            return false;
        }
        // Until its initial viewport determination an auto element is not
        // currently relevant. A change of used containment can affect all
        // ancestors' geometry as well as descendant paint and generated text.
        if old.unwrap_or(true) != skipped.unwrap_or(true) {
            self.layout_presentation_epoch = self.layout_presentation_epoch.wrapping_add(1);
            self.paint_journal.note(id);
            self.invalidate_layout_paths([id]);
            self.record_local_geometry_dirty(id, DirtyKind::Attr);
            self.mark_presentation_dirty();
        }
        true
    }

    pub(crate) fn auto_content_visibility(&self, id: NodeId) -> bool {
        self.tag_name(id).is_some()
            && self
                .computed_value_resolved(id, "content-visibility")
                .as_deref()
                == Some("auto")
            && crate::layout2::Containment::content_visibility_applies(self, id)
    }

    pub(crate) fn used_containment(&self, id: NodeId) -> crate::layout2::Containment {
        crate::layout2::Containment::for_element(self, id)
    }

    fn own_skipped_contents(&self, id: NodeId) -> u8 {
        if self.tag_name(id).is_none() {
            return 0;
        }
        let flag = match self
            .computed_value_resolved(id, "content-visibility")
            .as_deref()
        {
            Some("hidden") => HIDDEN,
            Some("auto") if self.auto_content_state(id).unwrap_or(true) => AUTO,
            _ => return 0,
        };
        if crate::layout2::Containment::content_visibility_applies(self, id) {
            flag
        } else {
            0
        }
    }

    /// CSS Containment 2 #accessibility. Automatically skipped subtrees
    /// remain eligible for names. Explicitly hidden content does not.
    pub(crate) fn hides_contents(&self, id: NodeId) -> bool {
        self.may_have_content_visibility() && self.own_skipped_contents(id) & HIDDEN != 0
    }

    pub(crate) fn skips_contents(&self, id: NodeId) -> bool {
        self.may_have_content_visibility() && self.own_skipped_contents(id) != 0
    }

    /// Prove the absence of hidden declarations using the same active author
    /// sources as the cascade, without rebuilding its selector and font sets
    /// just for a focus query. If an unfamiliar sheet may affect the answer,
    /// the canonical style lookup below builds the current index as usual.
    fn hidden_style_subjects(&self) -> Option<std::rc::Rc<HiddenSubjects>> {
        let state = &self.content_visibility.hidden_subjects;
        if let Some((epoch, subjects)) = state.borrow().as_ref()
            && *epoch == self.style_epoch
        {
            return Some(subjects.clone());
        }
        let mut subjects = HiddenSubjects::default();
        let mut parsed = self.parsed_sheets.borrow_mut();
        let mut add_sheet = |scope, css: &str| {
            if let Some(sheet) = parsed.hidden_subjects(css, self.sheet_environment(scope)) {
                subjects.add(sheet);
                true
            } else {
                !may_declare_visibility_override(css)
            }
        };
        for id in self.composed_descendants(self.document()) {
            if let Some(css) = self.sheet_cascade_text(id)
                && !add_sheet(id, &css)
            {
                return None;
            }
        }
        for (scope, css) in &self.adopted_styles {
            if !self.is_connected(*scope) {
                continue;
            }
            if let Some(sources) = self.properties.adopted_sources.get(scope) {
                if !sources
                    .iter()
                    .all(|(range, _)| add_sheet(*scope, &css[range.clone()]))
                {
                    return None;
                }
            } else if !add_sheet(*scope, css) {
                return None;
            }
        }
        let subjects = std::rc::Rc::new(subjects);
        *state.borrow_mut() = Some((self.style_epoch, subjects.clone()));
        Some(subjects)
    }

    /// CSS Containment 2 #skips-its-contents. A live page can defer layout
    /// below hidden boxes until script needs their geometry. Keep a forced
    /// measurement for the rest of the revision so consecutive reads share it.
    pub(crate) fn defer_hidden_contents(&self) -> bool {
        self.render_live()
            && self.content_visibility.measured_hidden.get()
                != Some(self.content_visibility_revision())
    }

    pub(crate) fn request_hidden_geometry(&self, id: NodeId) -> bool {
        if self.defer_hidden_contents()
            && (self.inside_hidden_contents(id) || self.hides_contents(id))
        {
            self.content_visibility
                .measured_hidden
                .set(Some(self.content_visibility_revision()));
            return true;
        }
        false
    }

    pub(crate) fn hidden_until_found(&self, id: NodeId) -> bool {
        self.attr(id, "hidden")
            .is_some_and(|v| v.eq_ignore_ascii_case("until-found"))
            && self.namespace_uri(id) == Some(HTML_NAMESPACE)
    }

    fn own_hidden_contents(&self, id: NodeId, subjects: Option<&HiddenSubjects>) -> bool {
        self.tag_name(id).is_some()
            && (subjects.is_none_or(|subjects| subjects.may_match(self, id))
                || self.hidden_until_found(id)
                || self
                    .inline_style_attr(id)
                    .is_some_and(may_declare_visibility_override)
                || self.animations.value(id, "content-visibility").is_some()
                || self.transitions.value(id, "content-visibility").is_some())
            && self.own_skipped_contents(id) & HIDDEN != 0
    }

    // HTML #the-details-and-summary-elements. The content slot is a
    // UA shadow box, so its state applies below each assigned child. The
    // summary and the details element's own box remain interactive.
    fn in_hidden_details_slot(&self, node: NodeId) -> bool {
        let Some(parent) = self.nodes[node].parent else {
            return false;
        };
        self.tag_name(parent) == Some("details")
            && self.namespace_uri(parent) == Some(HTML_NAMESPACE)
            && !self.is_details_summary(node)
            && (self
                .pseudo_layout_value(parent, PseudoEl::DetailsContent, "display")
                .as_deref()
                == Some("none")
                || self
                    .pseudo_layout_value(parent, PseudoEl::DetailsContent, "content-visibility")
                    .as_deref()
                    == Some("hidden"))
    }

    fn skipped_ancestor_flags(&self, id: NodeId, hidden_only: bool) -> u8 {
        if !self.is_valid(id) || (!hidden_only && !self.may_have_content_visibility()) {
            return 0;
        }
        if self.in_hidden_details_slot(id) {
            return HIDDEN;
        }
        let cache = &self.content_visibility.ancestors;
        let revision = self.content_visibility_revision();
        {
            let mut cache = cache.borrow_mut();
            if cache.0 != Some(revision) {
                cache.1.clear();
                cache.0 = Some(revision);
            }
        }
        // Cache the inclusive flag on each ancestor. Siblings share this
        // lookup, including when the parent has the initial visible value.
        let mut next = self.parent_flat(id);
        let mut path = Vec::new();
        let mut flags = 0;
        while let Some(node) = next {
            if let Some(&value) = cache.borrow().1.get(&node)
                && (hidden_only || value & HIDDEN_ONLY == 0)
            {
                flags = value & if hidden_only { HIDDEN } else { HIDDEN | AUTO };
                break;
            }
            path.push(node);
            next = self.parent_flat(node);
        }
        // Focus never needs to decide viewport-dependent auto relevance.
        let subjects = (hidden_only && flags == 0 && !path.is_empty())
            .then(|| self.hidden_style_subjects())
            .flatten();
        for node in path.into_iter().rev() {
            if self.in_hidden_details_slot(node) {
                flags |= HIDDEN;
            }
            if hidden_only {
                if flags == 0 && self.own_hidden_contents(node, subjects.as_deref()) {
                    flags = HIDDEN;
                }
            } else {
                flags |= self.own_skipped_contents(node);
            }
            cache
                .borrow_mut()
                .1
                .insert(node, flags | if hidden_only { HIDDEN_ONLY } else { 0 });
        }
        flags
    }

    /// HTML #find-in-page temporarily makes two kinds of skipped text
    /// searchable. Other content-visibility:hidden ancestors and inert
    /// subtrees remain inaccessible (CSS Containment 2 #accessibility).
    pub(crate) fn revealable_find_text(&self, id: NodeId) -> bool {
        if !self.is_valid(id)
            || !matches!(self.node(id).data, NodeData::Text(_))
            || !self.inside_hidden_contents(id)
            || self.is_inert(id)
        {
            return false;
        }
        let Some(parent) = self.parent_flat(id) else {
            return false;
        };
        if self.visibility_hidden(parent) {
            return false;
        }
        let mut node = id;
        let mut reveal = false;
        while let Some(ancestor) = self.parent_flat(node) {
            if self.is_hidden(ancestor) {
                return false;
            }
            if self.in_hidden_details_slot(node) {
                if self.attr(ancestor, "open").is_some()
                    || self
                        .pseudo_layout_value(ancestor, PseudoEl::DetailsContent, "display")
                        .as_deref()
                        == Some("none")
                {
                    return false;
                }
                reveal = true;
            }
            if self.hides_contents(ancestor) {
                if !self.hidden_until_found(ancestor) {
                    return false;
                }
                reveal = true;
            }
            node = ancestor;
        }
        reveal
    }

    pub(crate) fn inside_hidden_contents(&self, id: NodeId) -> bool {
        self.skipped_ancestor_flags(id, false) & HIDDEN != 0
    }

    /// The focused-area getter only needs a strict hidden-ancestor answer.
    /// Focusability, focus mutations and presentation use the canonical path.
    pub(crate) fn focused_area_inside_hidden_contents(&self, id: NodeId) -> bool {
        self.skipped_ancestor_flags(id, true) != 0
    }

    pub(crate) fn inside_skipped_contents(&self, id: NodeId) -> bool {
        self.skipped_ancestor_flags(id, false) != 0
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn visibility_override_probe_observes_css_tokens() {
        for safe in [
            "transition:all 60ms linear",
            ".small { --all: content-visibility; color: red }",
            "@layer small { .callback { --all: 'all: inherit'; outline: 1px solid } }",
            "color:red /* all:inherit; content-visibility:hidden */",
            r".\61 ll { background:url('#all'); transition:all 1s linear }",
        ] {
            assert!(!may_declare_visibility_override(safe), "{safe}");
        }
        for potential in [
            "all:initial",
            r"\61 ll/**/:inherit",
            r"content\2d visibility:hidden",
            "@layer x { .scope { @media (width > 40px) { CONTENT-VISIBILITY/**/:var(--x) } } }",
            "--custom: { all:inherit }",
            "transition:all })",
        ] {
            assert!(may_declare_visibility_override(potential), "{potential}");
        }
        assert!(may_declare_visibility_override(&"/*all*/".repeat(4096)));
    }

    #[test]
    fn hidden_ancestor_proof_survives_unrelated_sheets_but_checks_dynamic_winners() {
        let mut dom = Dom::parse_document(
            r#"<style id=main>
               .unrelated:is(div, main), .potential { content-visibility: hidden }
               .free { content-visibility:auto }
               @media (min-width: 1000px) { #parent { content-visibility:hidden } }
               </style><style id=fonts></style>
               <div id=parent><input id=child></div>"#,
        );
        let parent = dom.get_by_id("parent").unwrap();
        let child = dom.get_by_id("child").unwrap();
        let fonts = dom.get_by_id("fonts").unwrap();
        dom.set_viewport_px(800., 600.);
        // Populate the canonical sheet parse once, as layout does.
        drop(dom.style_index());
        assert!(!dom.focused_area_inside_hidden_contents(child));
        dom.set_text(
            fonts,
            "@font-face {font-family: Next; src: url(next.woff2)}",
        );
        assert!(dom.current_style_index().is_none());
        assert!(!dom.focused_area_inside_hidden_contents(child));
        assert!(
            dom.current_style_index().is_none(),
            "focus rebuilt an unrelated style index"
        );
        dom.set_text(
            fonts,
            ".unrelated-small { --callback: keep; transition:all 1s linear; color:red }",
        );
        assert!(!dom.focused_area_inside_hidden_contents(child));
        assert!(dom.current_style_index().is_none());
        dom.set_attr(parent, "style", "transition:all 1s linear");
        assert!(!dom.focused_area_inside_hidden_contents(child));
        assert!(dom.current_style_index().is_none());

        dom.set_attr(parent, "class", "potential");
        assert!(dom.focused_area_inside_hidden_contents(child));
        dom.set_attr(parent, "style", "content-visibility: visible !important");
        assert!(!dom.focused_area_inside_hidden_contents(child));
        dom.remove_attr(parent, "style");
        dom.set_attr(parent, "class", "free");
        assert!(!dom.focused_area_inside_hidden_contents(child));
        assert!(
            dom.inside_skipped_contents(child),
            "hidden-only cache lost auto skipping"
        );
        dom.set_auto_content_state(parent, Some(false));
        assert!(!dom.inside_skipped_contents(child));
        dom.set_viewport_px(1280., 800.);
        assert!(dom.focused_area_inside_hidden_contents(child));
    }

    #[test]
    fn hidden_ancestor_proof_keeps_cross_tree_styles_and_slot_reassignment() {
        let mut dom = Dom::parse_document(
            r#"<div id=host><article id=container slot=show><button id=child>x</button></article></div>
               <style>#host::part(cloaked) { content-visibility:hidden }</style>"#,
        );
        let host = dom.get_by_id("host").unwrap();
        let container = dom.get_by_id("container").unwrap();
        let child = dom.get_by_id("child").unwrap();
        let root = dom.attach_shadow(host);
        let shown = dom.create_element("slot");
        let hidden = dom.create_element("slot");
        dom.set_attr(shown, "name", "show");
        dom.set_attr(hidden, "name", "hide");
        dom.append(root, shown);
        dom.append(root, hidden);
        assert!(!dom.focused_area_inside_hidden_contents(child));

        dom.set_adopted_styles(
            root,
            "slot[name=hide]::slotted(article) { content-visibility:hidden }",
        );
        dom.set_attr(container, "slot", "hide");
        assert!(dom.focused_area_inside_hidden_contents(child));
        dom.set_attr(container, "slot", "show");
        assert!(!dom.focused_area_inside_hidden_contents(child));
        dom.set_adopted_styles(root, ":host { content-visibility:hidden }");
        assert!(dom.focused_area_inside_hidden_contents(child));
        dom.set_adopted_styles(root, "");
        assert!(!dom.focused_area_inside_hidden_contents(child));

        let part = dom.create_element("div");
        let button = dom.create_element("button");
        dom.append(root, part);
        dom.append(part, button);
        dom.set_attr(part, "part", "cloaked");
        assert!(dom.focused_area_inside_hidden_contents(button));
    }

    #[test]
    fn hidden_ancestor_proof_resolves_all_shorthand_and_cssom_writes() {
        let mut dom = Dom::parse_document(
            r#"<div style="display:contents;content-visibility:hidden">
               <div id=parent><input id=child></div>
               </div>"#,
        );
        let parent = dom.get_by_id("parent").unwrap();
        let child = dom.get_by_id("child").unwrap();
        assert!(!dom.focused_area_inside_hidden_contents(child));
        dom.set_attr(parent, "style", r"\61 ll/**/: inherit; display:block");
        assert!(dom.focused_area_inside_hidden_contents(child));
        dom.set_attr(parent, "style", "all: initial; display:block");
        assert!(!dom.focused_area_inside_hidden_contents(child));
    }

    #[test]
    fn content_visibility_skips_only_eligible_principal_boxes_and_their_contents() {
        let mut dom = Dom::parse_document(
            r#"<style>
          #box, #inline, #cell, #transparent { content-visibility:hidden }
          #auto { content-visibility:auto }
        </style>
        <div id=box><b id=child>hidden text</b></div><span id=inline><b id=shown>a</b></span>
        <div id=transparent style="display:contents"><b id=hoisted>b</b></div>
        <table><tr><td id=cell><i id=table-content>c</i></td></tr></table>
        <div id=auto><b id=auto-content>d</b></div>"#,
        );
        let id = |name| dom.get_by_id(name).unwrap();
        let (
            box_,
            child,
            inline,
            shown,
            transparent,
            hoisted,
            cell,
            table_content,
            auto,
            auto_content,
        ) = (
            id("box"),
            id("child"),
            id("inline"),
            id("shown"),
            id("transparent"),
            id("hoisted"),
            id("cell"),
            id("table-content"),
            id("auto"),
            id("auto-content"),
        );
        assert!(dom.skips_contents(box_));
        assert!(!dom.inside_hidden_contents(box_));
        assert!(dom.inside_hidden_contents(child));
        for element in [inline, transparent, cell] {
            assert!(!dom.skips_contents(element));
        }
        for element in [shown, hoisted, table_content] {
            assert!(!dom.inside_skipped_contents(element));
        }
        let used = dom.used_containment(box_);
        assert!(used.style && used.paint && used.layout && used.size == 2);
        assert_eq!(
            dom.computed_value_resolved(box_, "contain")
                .as_deref()
                .unwrap_or("none"),
            "none"
        );
        assert!(dom.inside_skipped_contents(auto_content));
        assert!(!dom.inside_hidden_contents(auto_content));
        assert!(dom.set_auto_content_state(auto, Some(false)));
        assert!(!dom.inside_skipped_contents(auto_content));
        let used = dom.used_containment(auto);
        assert!(used.layout && used.style && used.paint && used.size == 0);
        assert!(!dom.set_auto_content_state(auto, Some(false)));
        dom.set_attr(box_, "style", "content-visibility: visible");
        assert!(!dom.inside_hidden_contents(child));
    }

    #[test]
    fn content_visibility_applies_to_blockified_items_and_outer_svg() {
        let dom = Dom::parse_document(
            r#"<style>.skip {content-visibility:hidden}</style>
            <div style="display:flex"><span style="display:contents"><span class=skip id=flex></span></span></div>
            <span class=skip id=abs style="position:absolute"></span>
            <svg class=skip id=outer><g class=skip id=inner style="display:block"></g></svg>"#,
        );
        for name in ["flex", "abs", "outer"] {
            let id = dom.get_by_id(name).unwrap();
            assert!(dom.skips_contents(id), "{name}");
            assert_eq!(dom.used_containment(id).size, 2, "{name}");
        }
        assert!(!dom.skips_contents(dom.get_by_id("inner").unwrap()));
    }

    #[test]
    fn equal_styles_with_different_viewport_relevance_keep_their_used_size() {
        use crate::layout2::{BoxStyle, value::Vp};
        let mut dom = Dom::parse_document(
            "<style>p {content-visibility:auto}</style><p id=a>x</p><p id=b>y</p>",
        );
        let a = dom.get_by_id("a").unwrap();
        let b = dom.get_by_id("b").unwrap();
        let vp = Vp { w: 400., h: 300. };
        assert!(BoxStyle::of(&dom, a, vp).skips_contents);
        dom.set_auto_content_state(a, Some(false));
        for _ in 0..2 {
            assert_eq!(BoxStyle::of(&dom, a, vp).size_container, 0);
            assert_eq!(BoxStyle::of(&dom, b, vp).size_container, 2);
        }
        dom.set_auto_content_state(b, Some(false));
        assert!(!BoxStyle::of(&dom, b, vp).skips_contents);
    }

    #[test]
    fn content_visibility_inline_participation_follows_changes_and_reparenting() {
        let mut dom =
            Dom::parse_document("<main id=m><div id=scope></div><p id=p>sample</p></main>");
        let scope = dom.get_by_id("scope").unwrap();
        let paragraph = dom.get_by_id("p").unwrap();
        assert!(!dom.may_have_content_visibility());
        assert!(!dom.may_have_auto_content_visibility());
        dom.set_attr(scope, "style", "CONTENT-VISIBILITY: hidden");
        assert!(dom.may_have_content_visibility());
        assert!(!dom.may_have_auto_content_visibility());
        assert!(dom.skips_contents(scope));
        assert!(!dom.inside_skipped_contents(paragraph));
        dom.append(scope, paragraph);
        assert!(dom.inside_hidden_contents(paragraph));
        dom.remove_attr(scope, "style");
        assert!(!dom.may_have_content_visibility());
        assert!(!dom.inside_skipped_contents(paragraph));
        dom.set_attr(
            scope,
            "style",
            "--show:auto; content-visibility:var(--show)",
        );
        assert!(dom.may_have_auto_content_visibility());
        assert!(dom.auto_content_visibility(scope));
    }

    #[test]
    fn content_visibility_hidden_only_stylesheet_needs_no_auto_sampling() {
        let dom = Dom::parse_document(
            "<style>p {content-visibility:hidden} b {content-visibility:visible}</style><p>test</p>",
        );
        assert!(dom.may_have_content_visibility());
        assert!(!dom.may_have_auto_content_visibility());
        let dom = Dom::parse_document(
            "<style>p {content-visibility:var(--show,auto)}</style><p>test</p>",
        );
        assert!(dom.may_have_auto_content_visibility());
    }
}
