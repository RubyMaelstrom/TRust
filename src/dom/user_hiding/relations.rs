//! The structural subset of subscription rules. Compile only selectors,
//! never declarations or procedural actions. The existing author selector
//! engine handles tree scope, matching and mutation dependencies. Keep the
//! resulting rules separate from author styles, CSSOM and resource loading.

use super::*;

#[derive(Default)]
pub(super) struct Relations {
    rules: Vec<StyleRule>,
    buckets: RuleBuckets,
}

impl Relations {
    pub(super) fn observes_other_style(&self) -> bool {
        fn observes(c: &Compound) -> bool {
            c.attrs
                .iter()
                .any(|attr| attr.name.eq_ignore_ascii_case("style"))
                || c.nots
                    .iter()
                    .flatten()
                    .any(|arg| arg.0.iter().any(|(_, c)| observes(c)))
                || c.has
                    .iter()
                    .flatten()
                    .any(|arg| arg.complex.0.iter().any(|(_, c)| observes(c)))
        }
        self.rules.iter().any(|rule| {
            let Some(((_, subject), before)) = rule.selector.0.split_last() else {
                return false;
            };
            before.iter().any(|(_, c)| observes(c))
                || subject
                    .nots
                    .iter()
                    .flatten()
                    .any(|arg| arg.0.iter().any(|(_, c)| observes(c)))
                || subject
                    .has
                    .iter()
                    .flatten()
                    .any(|arg| arg.complex.0.iter().any(|(_, c)| observes(c)))
        })
    }

    pub(super) fn add(&mut self, text: &str) {
        if let Some(rule) = compile(text) {
            self.rules.push(rule);
        }
    }

    pub(super) fn finish(&mut self, generic: bool, exceptions: &HashSet<String>) {
        // A generic rule beginning with .wrapper is indexed under the
        // wrapper's class by the subscription. Its subject can instead
        // be .sponsor in '.wrapper > .sponsor'. Collect these few
        // selectors once, then key them on the actual subject.
        if generic {
            static GENERIC: OnceLock<Vec<(&'static str, StyleRule)>> = OnceLock::new();
            let rules = GENERIC.get_or_init(|| {
                include_str!(concat!(env!("OUT_DIR"), "/cosmetic-relations.txt"))
                    .lines()
                    .filter_map(|text| compile(text).map(|rule| (text, rule)))
                    .collect()
            });
            self.rules.extend(
                rules
                    .iter()
                    .filter(|(text, _)| !exceptions.contains(*text))
                    .map(|(_, rule)| rule.clone()),
            );
        }
        if !self.rules.is_empty() {
            self.buckets = RuleBuckets::build_where(&self.rules, |_| true);
        }
    }

    /// Child and descendant selectors already participate in subtree
    /// invalidation. Siblings, :empty and :has also affect other subjects.
    pub(super) fn dependencies(&self) -> impl Iterator<Item = &StyleRule> {
        self.rules
            .iter()
            .filter(|rule| needs_routes(&rule.selector))
    }

    pub(super) fn hides(&self, view: StyleView<'_>, id: NodeId) -> bool {
        if self.rules.is_empty() {
            return false;
        }
        let matched = |rule: &StyleRule| {
            view.matches_complex_in(id, &rule.selector.0, view.selector_context(id, None))
        };
        if view.in_quirks_mode(id) {
            // Selectors 4 #class-html and #id-selectors. The class and
            // id hashes are case-sensitive. These small sets are not.
            return self.rules.iter().any(matched);
        }
        let mut candidates = Vec::new();
        self.buckets.candidates(&view, id, &mut candidates);
        candidates
            .into_iter()
            .any(|index| matched(&self.rules[index as usize]))
    }

    pub(super) fn retained_bytes(&self) -> usize {
        self.buckets.retained_bytes()
            + self.rules.capacity() * size_of::<StyleRule>()
            + self
                .rules
                .iter()
                .map(|r| size_of::<StyleRuleData>() + r.selector.retained_bytes())
                .sum::<usize>()
    }
}

fn needs_routes(selector: &Complex) -> bool {
    selector.0.iter().any(|(comb, c)| {
        matches!(
            comb,
            Combinator::NextSibling | Combinator::SubsequentSibling
        ) || !c.has.is_empty()
            || !c.structural.is_empty()
            || c.nots.iter().flatten().any(needs_routes)
    })
}

/// Stay in the static structural subset. In particular, never evaluate
/// browsing state, a pseudo-element, a stylesheet action or a script. A
/// single unsupported condition disqualifies the whole selector.
fn permitted(selector: &Complex) -> bool {
    selector.0.iter().all(|(comb, c)| {
        !matches!(comb, Combinator::Part)
            && !c.has_pseudo_element()
            && c.cue.is_none()
            && !c.never
            && !c.hover
            && !c.target
            && !c.popover_open
            && !c.host
            && !c.root
            && (!c.scope || c.relative_anchor)
            && c.slider_hover.is_none()
            && c.slider_track_origin.is_none()
            && c.host_inner.is_none()
            && c.part_follows.is_none()
            && c.states.is_empty()
            && c.selects.is_empty()
            && c.structural
                .iter()
                .all(|state| matches!(state, Structural::Empty))
            && c.attrs
                .iter()
                .all(|attr| matches!(attr.namespace, SelectorNamespace::Null))
            && c.nots.iter().flatten().all(permitted)
            && c.has.iter().flatten().all(|arg| permitted(&arg.complex))
    })
}

fn compile(text: &str) -> Option<StyleRule> {
    let selector = parse_complex(text)?;
    let (_, subject) = selector.0.last()?;
    // Require a concrete lookup key and a relationship or predicate.
    // Bare types and universal selectors must not become hiding rules.
    if !permitted(&selector)
        || rule_index::subject_keys(subject).is_none()
        || (selector.0.len() == 1
            && subject.nots.is_empty()
            && subject.has.is_empty()
            && subject.structural.is_empty())
    {
        return None;
    }
    Some(StyleRule {
        scope: None,
        order: 0,
        data: Arc::new(StyleRuleData {
            specificity: selector.specificity(),
            selector,
            starting: false,
            opaque_import: false,
            layer_normal: 0,
            layer_important: 0,
            decls: Vec::new(),
            containers: Vec::new(),
        }),
    })
}
