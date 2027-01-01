//! Selector dependency invalidation (Selectors 4 §§4, 6, 14, 15, 19.3).
//!
//! Cache pure selector matches independently from the cascade and container
//! conditions. Attribute writes invalidate the selector subjects reachable
//! through compiled dependency paths, not every element merely because the
//! DOM revision changed. Dependency proofs are owned by a Document, including
//! its shadow trees, rather than the whole presentation arena. Shadow rules
//! reach across trees only through `:host()` and `::slotted()` routes, and
//! restyling follows the flat tree, for attributes and for the hover,
//! active, focus and target states alike; slot reassignment and untracked
//! state associations retain an explicit full fallback. Optional cache
//! budgets never truncate content.

use super::*;

mod attributes;

pub(super) use attributes::LiveState;

/// A detached tree is searched for shadow hosts up to this many nodes per
/// shadow host of the arena, the cost of comparing every host's root instead.
const SHADOW_DEPENDENCY_WALK_FACTOR: usize = 4;

/// CSSOM #dom-window-getcomputedstyle requires current, live values at reads;
/// it does not require retiring derived cache entries after every write.
/// Keep only stable node IDs and flush before any style/layout observation.
#[derive(Clone, Default)]
pub(super) struct Pending {
    dirty: std::cell::Cell<bool>,
    roots: RefCell<FxHashMap<NodeId, bool>>,
    /// Shadow roots whose adopted sheets changed since the parsed index
    /// `old` was current (see `Dom::touch_adopted_styles`).
    scoped_sheets: RefCell<Option<ScopedSheets>>,
    #[cfg(test)]
    flushes: std::cell::Cell<usize>,
    #[cfg(test)]
    visited: std::cell::Cell<usize>,
}

#[derive(Clone)]
struct ScopedSheets {
    old: std::rc::Rc<StyleIndex>,
    scopes: Vec<NodeId>,
}

impl ScopedSheets {
    /// Whether `index` keeps every other tree scope's rules, in the same
    /// cascade order: the styles cached outside the changed scopes' hosts
    /// were computed from exactly these rules (their parses are shared
    /// across builds, `sheet_cache`), and no document-wide registry changed.
    fn kept_elsewhere(&self, index: &StyleIndex) -> bool {
        let same_rules = |a: &[StyleRule], b: &[StyleRule]| {
            a.len() == b.len()
                && a.iter()
                    .zip(b)
                    .all(|(a, b)| std::sync::Arc::ptr_eq(&a.data, &b.data) && a.order == b.order)
        };
        let other = |scope: &NodeId| !self.scopes.contains(scope);
        self.old.scopes.keys().filter(|scope| other(scope)).count()
            == index.scopes.keys().filter(|scope| other(scope)).count()
            && index
                .scopes
                .iter()
                .filter(|(scope, _)| other(scope))
                .all(|(scope, rules)| {
                    self.old
                        .scopes
                        .get(scope)
                        .is_some_and(|old| same_rules(old, rules))
                })
            && self.old.keyframes.len() == index.keyframes.len()
    }
}

/// Whether a scoped sheet may register names for its whole Document: this
/// arena keeps one `@keyframes` and one `@property` registry per Document,
/// so such a sheet's change is not confined to its tree scope.
fn names_document_constructs(css: &str) -> bool {
    let css = css.to_ascii_lowercase();
    css.contains("keyframes") || css.contains("@property")
}

impl Pending {
    pub(super) fn retain_nodes(&mut self, live: impl Fn(NodeId) -> bool) {
        self.roots.get_mut().retain(|&node, _| live(node));
        // Scoped sheet changes still owe their flush its proof.
        self.dirty
            .set(!self.roots.get_mut().is_empty() || self.scoped_sheets.get_mut().is_some());
    }

    pub(super) fn retained_bytes(&self) -> usize {
        self.roots.borrow().capacity() * std::mem::size_of::<(NodeId, bool)>()
    }
}

fn deferred_invalidation_enabled() -> bool {
    static ENABLED: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *ENABLED.get_or_init(|| std::env::var("TRUST_DEFER_STYLE_INVALIDATION").as_deref() != Ok("0"))
}

/// Optional bounded investigation of local restyles.
fn trace_large_invalidation() -> bool {
    static ENABLED: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *ENABLED.get_or_init(|| std::env::var_os("TRUST_DIAG_INVALID_ROOTS").is_some())
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub(super) enum Impact {
    Element,
    SiblingSubtrees,
}

/// DOM #concept-node-document / #concept-document-tree, Selectors 4
/// #match-against-tree and CSS Cascade 5 #filtering (local CSSWG 81c27f68,
/// DOM a2331a45). Child navigables share storage, not selector dependencies.
///
/// Shadow rules remain in their owning Document's dependency union: :host,
/// ::slotted(), inherited state and slot distribution can cross shadow roots.
/// Actual rule matching remains tree-scoped. A detached node conservatively
/// uses its node Document's proof; adoption updates that identity atomically.
#[derive(Default)]
pub(super) struct SelectorDependencyIndex {
    documents: FxHashMap<NodeId, std::sync::Arc<SelectorDependencies>>,
    empty: SelectorDependencies,
}

impl SelectorDependencyIndex {
    pub(super) fn build(
        dom: &Dom,
        scopes: &FxHashMap<NodeId, Vec<StyleRule>>,
        hiding: &super::user_hiding::Hiding,
    ) -> Self {
        let mut result = Self::default();
        let mut documents = FxHashMap::<NodeId, Vec<&StyleRule>>::default();
        for (&scope, rules) in scopes {
            if !rules.is_empty() {
                documents
                    .entry(dom.nodes[scope].owner_document)
                    .or_default()
                    .extend(rules);
            }
        }
        // User-important selectors may depend on an element's children
        // or siblings too. Compile their routes within their own document.
        for (doc, rule) in hiding.dependencies(dom.document()) {
            documents.entry(doc).or_default().push(rule);
        }
        let mut shared =
            FxHashMap::<Vec<*const StyleRuleData>, std::sync::Arc<SelectorDependencies>>::default();
        for (document, mut rules) in documents {
            // Source order does not affect a dependency union. Rule
            // allocations stay alive while this identity key is compared.
            // Compiled HostScope routes also retain rule addresses, so
            // StyleIndex reuse preserves the data identity of every rule
            // with a :host selector, including in nested selector lists.
            rules.sort_unstable_by_key(|rule| std::sync::Arc::as_ptr(&rule.data));
            rules.dedup_by(|a, b| std::sync::Arc::ptr_eq(&a.data, &b.data));
            let key = rules
                .iter()
                .map(|rule| std::sync::Arc::as_ptr(&rule.data))
                .collect();
            // Compare the complete identity vector, never just its hash.
            // Shared sheets contribute in EVERY Document without duplicating
            // a potentially large compiled graph for identical rule sets.
            let dependencies = shared.entry(key).or_insert_with(|| {
                let mut dependencies = SelectorDependencies::default();
                for rule in rules {
                    dependencies.record(rule);
                }
                dependencies.finish();
                std::sync::Arc::new(dependencies)
            });
            result.documents.insert(document, dependencies.clone());
        }
        result
    }

    fn for_node(&self, dom: &Dom, node: NodeId) -> &SelectorDependencies {
        self.documents
            .get(&dom.nodes[node].owner_document)
            .map(std::sync::Arc::as_ref)
            .unwrap_or(&self.empty)
    }

    pub(super) fn retained_bytes(&self) -> usize {
        let mut seen = FxHashSet::default();
        self.documents.capacity()
            * std::mem::size_of::<(NodeId, std::sync::Arc<SelectorDependencies>)>()
            + self
                .documents
                .values()
                .filter(|dependencies| seen.insert(std::sync::Arc::as_ptr(dependencies)))
                .map(|dependencies| {
                    std::mem::size_of::<SelectorDependencies>() + dependencies.retained_bytes()
                })
                .sum::<usize>()
    }
}

#[derive(Default)]
pub(super) struct SelectorDependencies {
    attributes: attributes::Dependencies,
    relational: Vec<RelationalDependency>,
    structural: Vec<StructureDependency>,
    empty: bool,
    text_direction: bool,
    text_placeholder: bool,
    /// The validity pseudo-classes and `:default` read control values, option
    /// lists and the controls a form or fieldset owns (HTML #constraints).
    form_state: bool,
    /// `:indeterminate` radios read their whole group's checkedness (HTML
    /// #selector-indeterminate). Moving a radio, form, or an element whose id
    /// shadows a form-owner reference can restyle controls outside the change.
    indeterminate: bool,
    structure_global: bool,
    /// `structural`/`relational` positions bucketed by one necessary key, built
    /// by `finish`. Every child-list change consults them, so a page's many
    /// `:first-child`, sibling and `:has()` rules must not each scan the tree.
    empty_keys: KeyIndex,
    child_index_keys: KeyIndex,
    sibling_left_keys: KeyIndex,
    sibling_right_keys: KeyIndex,
    anchor_keys: KeyIndex,
    sibling_anchors: Vec<u32>,
}

/// Dependencies bucketed by one necessary key of the compound they test, like
/// `RuleBuckets`: a node can only satisfy those under its id, one of its
/// classes or its tag, plus the unkeyed ones.
#[derive(Default)]
struct KeyIndex {
    by_id: FxHashMap<String, Vec<u32>>,
    by_class: FxHashMap<String, Vec<u32>>,
    by_tag: FxHashMap<String, Vec<u32>>,
    unkeyed: Vec<u32>,
}

impl KeyIndex {
    fn insert(&mut self, index: usize, tag: Option<&str>, id: Option<&str>, classes: &[String]) {
        let index = index as u32;
        if let Some(id) = id {
            self.by_id.entry(id.to_string()).or_default().push(index);
        } else if let Some(class) = classes.first() {
            self.by_class.entry(class.clone()).or_default().push(index);
        } else if let Some(tag) = tag.filter(|tag| *tag != "*") {
            self.by_tag.entry(tag.to_string()).or_default().push(index);
        } else {
            self.unkeyed.push(index);
        }
    }

    fn insert_step(&mut self, index: usize, guard: Option<&StructureGuard>) {
        match guard.and_then(|guard| guard.0.last()) {
            Some((_, tag, id, classes)) => {
                self.insert(index, tag.as_deref(), id.as_deref(), classes)
            }
            None => self.insert(index, None, None, &[]),
        }
    }

    fn is_empty(&self) -> bool {
        self.by_id.is_empty()
            && self.by_class.is_empty()
            && self.by_tag.is_empty()
            && self.unkeyed.is_empty()
    }

    /// Calls `visit` with every dependency `node` might satisfy until it
    /// returns true; returns whether it did.
    fn any(&self, dom: &Dom, node: NodeId, mut visit: impl FnMut(u32) -> bool) -> bool {
        if self.unkeyed.iter().any(|&index| visit(index)) {
            return true;
        }
        if !self.by_id.is_empty()
            && let Some(indices) = dom.attr(node, "id").and_then(|id| self.by_id.get(id))
            && indices.iter().any(|&index| visit(index))
        {
            return true;
        }
        if !self.by_class.is_empty()
            && let Some(classes) = dom.style_view().attr(node, "class")
        {
            for class in classes.split_ascii_whitespace() {
                if let Some(indices) = self.by_class.get(class)
                    && indices.iter().any(|&index| visit(index))
                {
                    return true;
                }
            }
        }
        !self.by_tag.is_empty()
            && dom
                .tag_name(node)
                .and_then(|tag| super::tag_bucket(&self.by_tag, tag))
                .is_some_and(|indices| indices.iter().any(|&index| visit(index)))
    }

    fn retained_bytes(&self) -> usize {
        [&self.by_id, &self.by_class, &self.by_tag]
            .into_iter()
            .map(|map| {
                map.capacity() * std::mem::size_of::<(String, Vec<u32>)>()
                    + map
                        .iter()
                        .map(|(key, indices)| key.capacity() + indices.capacity() * 4)
                        .sum::<usize>()
            })
            .sum::<usize>()
            + self.unkeyed.capacity() * 4
    }
}

/// A necessary, positive part of a selector. State/logical/positional tests
/// are omitted so checking a dependency cannot exclude a future match.
#[derive(Clone)]
struct StructureGuard(Vec<StructureStep>);

// true = direct parent, false = any ancestor (the first step has no relation).
type StructureStep = (bool, Option<String>, Option<String>, Vec<String>);

impl StructureGuard {
    fn prefix(selector: &Complex, end: usize) -> Self {
        // Sibling adjacency can change during this mutation. Keep only the
        // ancestor suffix, whose relationships to an existing child survive.
        let start = (1..=end)
            .rev()
            .find(|&index| {
                !matches!(
                    selector.0[index].0,
                    Combinator::Child | Combinator::Descendant
                )
            })
            .unwrap_or(0);
        Self(
            selector.0[start..=end]
                .iter()
                .map(|(combinator, compound)| {
                    (
                        *combinator == Combinator::Child,
                        compound.tag.clone(),
                        compound.id.clone(),
                        compound.classes.clone(),
                    )
                })
                .collect(),
        )
    }

    fn matches(&self, dom: &Dom, node: NodeId) -> bool {
        fn matches(dom: &Dom, node: NodeId, parts: &[StructureStep]) -> bool {
            let Some(((direct_parent, tag, id, classes), rest)) = parts.split_last() else {
                return true;
            };
            if !dom.tag_name(node).is_some_and(|name| {
                tag.as_ref()
                    .is_none_or(|tag| tag == "*" || tag.eq_ignore_ascii_case(name))
            }) || id
                .as_ref()
                .is_some_and(|id| dom.attr(node, "id") != Some(id))
                || !dom.matches_classes(node, classes)
            {
                return false;
            }
            if rest.is_empty() {
                return true;
            }
            let mut parent = dom.selector_parent(node);
            while let Some(node) = parent {
                if matches(dom, node, rest) {
                    return true;
                }
                if *direct_parent {
                    break;
                }
                parent = dom.selector_parent(node);
            }
            false
        }
        matches(dom, node, &self.0)
    }

    fn retained_bytes(&self) -> usize {
        self.0.capacity() * std::mem::size_of::<StructureStep>()
            + self
                .0
                .iter()
                .map(|(_, tag, id, classes)| {
                    tag.as_ref().map_or(0, String::capacity)
                        + id.as_ref().map_or(0, String::capacity)
                        + classes.capacity() * std::mem::size_of::<String>()
                        + classes.iter().map(String::capacity).sum::<usize>()
                })
                .sum::<usize>()
    }
}

enum StructureDependency {
    Empty {
        guards: Vec<StructureGuard>,
        siblings: bool,
    },
    ChildIndex(Vec<StructureGuard>),
    Siblings {
        left: StructureGuard,
        right: StructureGuard,
    },
}

impl StructureDependency {
    fn retained_bytes(&self) -> usize {
        match self {
            Self::Empty { guards, .. } | Self::ChildIndex(guards) => {
                guards.capacity() * std::mem::size_of::<StructureGuard>()
                    + guards
                        .iter()
                        .map(StructureGuard::retained_bytes)
                        .sum::<usize>()
            }
            Self::Siblings { left, right } => left.retained_bytes() + right.retained_bytes(),
        }
    }
}

/// Selectors 4 #relative / #relational. A simple forward relative selector
/// can only observe an anchor's descendants or following-sibling forest.
/// Positive anchor tests omit state/negative tests and use only keys proven
/// necessary in every branch of a same-subject :is()/:where(). Extra possible
/// anchors cost work, while excluding a real one could retain stale styles.
/// The positive simple selectors a `:has()` subject must match: its own
/// compound, conjoined with the compound around a `:not()`/`:is()` argument
/// whose subject is the same element. Inside `:not()` the inner parts are
/// negated, but the `:has()` result still only matters for elements matching
/// both, so the conjunction stays a necessary anchor condition.
#[derive(Clone, Default)]
struct AnchorParts<'a> {
    /// A positive :is() or :where() on this same subject may constrain
    /// a nested :has() even when the branches have no common key. Defer
    /// building alternatives until we actually encounter a dependency.
    alternatives: Option<&'a Compound>,
    tag: Option<String>,
    id: Option<String>,
    classes: Vec<String>,
    attributes: Vec<String>,
    /// Contradictory parts (`div:not(span:has(x))`): the `:has()` can never
    /// change the result, so it needs no dependency.
    impossible: bool,
}

impl<'a> AnchorParts<'a> {
    /// Direct necessary keys for a same-subject branch. A complex selector or
    /// a shadow/pseudo-element crossing is deliberately unproved; it makes
    /// the enclosing disjunction contribute no additional keys.
    fn logical_branch(selector: &Complex) -> Option<Self> {
        let [(Combinator::None, compound)] = selector.0.as_slice() else {
            return None;
        };
        if compound.host
            || compound.host_inner.is_some()
            || compound.slotted.is_some()
            || compound.pseudo.is_some()
            || compound.part.is_some()
            || compound.part_follows.is_some()
            || compound.inert_pseudo_element
            || compound.relative_anchor
        {
            return None;
        }
        Some(Self {
            alternatives: None,
            tag: compound.tag.as_ref().filter(|tag| *tag != "*").cloned(),
            id: compound.id.clone(),
            classes: compound.classes.clone(),
            attributes: compound.attrs.iter().map(|a| a.name.clone()).collect(),
            impossible: false,
        })
    }

    fn intersect(&mut self, other: &Self) {
        if self.tag != other.tag {
            self.tag = None;
        }
        if self.id != other.id {
            self.id = None;
        }
        self.classes.retain(|class| other.classes.contains(class));
        self.attributes
            .retain(|attribute| other.attributes.contains(attribute));
    }

    fn conjoin(&mut self, necessary: &Self) {
        match (&self.tag, necessary.tag.as_deref()) {
            (_, None | Some("*")) => {}
            (None, Some(tag)) => self.tag = Some(tag.to_string()),
            (Some(current), Some(tag)) if current == "*" => self.tag = Some(tag.to_string()),
            (Some(current), Some(tag)) => self.impossible |= current != tag,
        }
        match (&self.id, &necessary.id) {
            (Some(current), Some(id)) => self.impossible |= current != id,
            (None, Some(id)) => self.id = Some(id.clone()),
            _ => {}
        }
        self.classes.extend(necessary.classes.iter().cloned());
        self.attributes.extend(necessary.attributes.iter().cloned());
    }

    fn and(&self, compound: &'a Compound) -> Self {
        let mut parts = self.clone();
        if !compound.selects.is_empty() && parts.alternatives.is_none() {
            parts.alternatives = Some(compound);
        }
        match (&parts.tag, compound.tag.as_deref()) {
            (_, None | Some("*")) => {}
            (None, Some(tag)) => parts.tag = Some(tag.to_string()),
            (Some(current), Some(tag)) if current == "*" => parts.tag = Some(tag.to_string()),
            (Some(current), Some(tag)) => parts.impossible |= current != tag,
        }
        match (&parts.id, &compound.id) {
            (Some(current), Some(id)) => parts.impossible |= current != id,
            (None, Some(id)) => parts.id = Some(id.clone()),
            _ => {}
        }
        parts.classes.extend(compound.classes.iter().cloned());
        parts
            .attributes
            .extend(compound.attrs.iter().map(|a| a.name.clone()));
        // Selectors 4 #matches / #zero-matches: each :is()/:where() group
        // must match at least one branch. Only keys shared by *every* branch
        // are necessary. A complex or shadow-crossing branch discards that
        // group's proof; :not() is negative and contributes no positive key.
        for (branches, _) in &compound.selects {
            let mut iter = branches.iter();
            let Some(mut common) = iter.next().and_then(Self::logical_branch) else {
                continue;
            };
            let mut proved = true;
            for branch in iter {
                if let Some(branch) = Self::logical_branch(branch) {
                    common.intersect(&branch);
                } else {
                    proved = false;
                    break;
                }
            }
            if proved {
                parts.conjoin(&common);
            }
        }
        parts
    }
}

struct RelationalDependency {
    tag: Option<String>,
    id: Option<String>,
    classes: Vec<String>,
    anchor_attributes: Vec<String>,
    attributes: Vec<String>,
    siblings: bool,
    /// Some arguments can change when only text/comment children change
    /// (:empty, text-derived control state, direction, or an unproved state).
    text_sensitive: bool,
    /// Maximum distance from the anchor to an edited child, when known.
    depth: Option<usize>,
    /// A `+`/`~` combinator follows the anchor's compound, so a subject can be
    /// a following sibling of the anchor rather than inside it.
    subject_siblings: bool,
    anchor_guard: Option<AnchorGuard>,
    /// Required by the compound before a descendant combinator leading
    /// to this anchor, e.g. the class in `.panel div:has(button)`.
    ancestor_key: Option<rule_index::Key<Box<str>>>,
    subject_guard: Option<RelationalSubjectGuard>,
    /// A necessary key of a downward argument's last compound. Its only
    /// permitted structural test is local emptiness (see relative_subject_key).
    subject_key: Option<rule_index::Key<Box<str>>>,
}

/// Necessary keys for the anchor or its parent. Selectors 4 #matches permits
/// any branch of :is() or :where(); #child-combinators requires a matching
/// parent for the preceding compound separated by `>`. The parent key also
/// distinguishes otherwise indistinguishable anchors such as `div` siblings
/// outside the relevant component.
#[derive(Clone, Default)]
struct AnchorGuard {
    subject: Vec<rule_index::Key<Box<str>>>,
    parent: Vec<rule_index::Key<Box<str>>>,
}

impl AnchorGuard {
    fn build(anchor: &AnchorParts, compound: &Compound, parent: Option<&Compound>) -> Option<Self> {
        let needs_subject_key = anchor.tag.as_deref().is_none_or(|tag| tag == "*")
            && anchor.id.is_none()
            && anchor.classes.is_empty()
            && anchor.attributes.is_empty();
        if needs_subject_key {
            if let Some(keys) = rule_index::subject_keys(compound) {
                return Some(Self {
                    subject: keys.into_iter().map(rule_index::Key::into_owned).collect(),
                    ..Self::default()
                });
            }
            if let Some(outer) = anchor.alternatives
                && let Some(guard) = Self::alternatives(outer)
            {
                return Some(guard);
            }
        }
        Some(Self {
            parent: rule_index::subject_keys(parent?)?
                .into_iter()
                .map(rule_index::Key::into_owned)
                .collect(),
            ..Self::default()
        })
    }

    /// For :is(.a, .b > *):not(:has(...)), either the subject needs
    /// .a or its parent needs .b. A branch with neither proof (including
    /// an arbitrary ancestor instead of a direct parent) defeats the union.
    fn alternatives(compound: &Compound) -> Option<Self> {
        let (branches, _) = compound.selects.first()?;
        let mut guard = Self::default();
        for branch in branches {
            let ((axis, subject), prefix) = branch.0.split_last()?;
            if subject.allows_shadow_host()
                || subject.slotted.is_some()
                || subject.pseudo.is_some()
                || subject.part.is_some()
                || subject.part_follows.is_some()
            {
                return None;
            }
            let (output, keys) = if let Some(keys) = rule_index::subject_keys(subject) {
                (&mut guard.subject, keys)
            } else if *axis == Combinator::Child {
                (
                    &mut guard.parent,
                    rule_index::subject_keys(&prefix.last()?.1)?,
                )
            } else {
                return None;
            };
            output.extend(keys.into_iter().map(rule_index::Key::into_owned));
            if guard.subject.len() + guard.parent.len() > 64 {
                return None;
            }
        }
        (!branches.is_empty()).then_some(guard)
    }

    fn possible(&self, dom: &Dom, node: NodeId) -> bool {
        if self
            .subject
            .iter()
            .any(|key| has_subject_key(dom, node, key))
        {
            return true;
        }
        if self.parent.is_empty() {
            return false;
        }
        let Some(parent) = dom.selector_parent(node) else {
            // CSS Shadow 1 #host-element-in-tree lets a shadow
            // sheet see its host as the parent at this boundary.
            return !dom.shadow_hosts.is_empty()
                && dom.shadow_hosts.contains_key(&dom.tree_scope(node));
        };
        self.parent
            .iter()
            .any(|key| has_subject_key(dom, parent, key))
    }

    fn retained_bytes(&self) -> usize {
        [&self.subject, &self.parent]
            .into_iter()
            .map(|keys| {
                keys.capacity() * std::mem::size_of::<rule_index::Key<Box<str>>>()
                    + keys.iter().map(retained_key_bytes).sum::<usize>()
            })
            .sum()
    }
}

/// Selectors 4 #relational and #match-against-element (CSSWG 5e83e63e7561).
/// A child-list edit below the anchor leaves its own sibling list unchanged.
/// A sibling suffix needs a possible first step in that list. A suffix made
/// only of child and descendant combinators needs a possible final subject
/// below the anchor. Include the changed forest because an enclosing logical
/// selector may use a moved or removed subject to match elsewhere.
#[derive(Clone)]
enum RelationalSubjectGuard {
    NextSibling(Vec<rule_index::Key<Box<str>>>),
    SubsequentSibling(Vec<rule_index::Key<Box<str>>>),
    Descendant(Vec<rule_index::Key<Box<str>>>),
}

impl RelationalSubjectGuard {
    fn build(suffix: &[(Combinator, Compound)]) -> Option<Self> {
        let (axis, first) = suffix.first()?;
        let own_keys = |compound: &Compound| {
            rule_index::subject_keys(compound)
                .map(|keys| keys.into_iter().map(rule_index::Key::into_owned).collect())
        };
        let ordinary_tree = |compound: &Compound| {
            !compound.allows_shadow_host()
                && compound.slotted.is_none()
                && compound.part.is_none()
                && compound.part_follows.is_none()
        };
        match axis {
            Combinator::NextSibling if ordinary_tree(first) => {
                Some(Self::NextSibling(own_keys(first).unwrap_or_default()))
            }
            Combinator::SubsequentSibling if ordinary_tree(first) => {
                Some(Self::SubsequentSibling(own_keys(first).unwrap_or_default()))
            }
            Combinator::Child | Combinator::Descendant
                if suffix.iter().all(|(axis, compound)| {
                    matches!(axis, Combinator::Child | Combinator::Descendant)
                        && ordinary_tree(compound)
                }) =>
            {
                own_keys(&suffix.last()?.1).map(Self::Descendant)
            }
            _ => None,
        }
    }

    fn possible(
        &self,
        dom: &Dom,
        anchor: NodeId,
        changed: &[NodeId],
        elements: &mut ChangedElements,
    ) -> bool {
        match self {
            Self::NextSibling(keys) => Self::following_sibling(dom, anchor, keys, true),
            Self::SubsequentSibling(keys) => Self::following_sibling(dom, anchor, keys, false),
            Self::Descendant(keys) => {
                const MAX_DESCENDANTS: usize = 128;
                elements
                    .candidates(dom, changed, keys.len())
                    .is_none_or(|nodes| {
                        let matches_key =
                            |node| keys.iter().any(|key| has_subject_key(dom, node, key));
                        nodes.iter().copied().any(matches_key)
                            || dom
                                .descendants(anchor)
                                .enumerate()
                                .any(|(index, node)| index == MAX_DESCENDANTS || matches_key(node))
                    })
            }
        }
    }

    fn following_sibling(
        dom: &Dom,
        anchor: NodeId,
        keys: &[rule_index::Key<Box<str>>],
        adjacent: bool,
    ) -> bool {
        const MAX_SIBLINGS: usize = 32;
        let mut next = dom.nodes[anchor].next_sibling;
        for _ in 0..MAX_SIBLINGS {
            let Some(node) = next else { return false };
            // `+` ignores non-element nodes. Count them against the work
            // budget anyway so long runs of comments cannot make this proof
            // more expensive than its ordinary conservative fallback.
            if dom.tag_name(node).is_some() {
                if keys.is_empty() || keys.iter().any(|key| has_subject_key(dom, node, key)) {
                    return true;
                }
                if adjacent {
                    return false;
                }
            }
            next = dom.nodes[node].next_sibling;
        }
        next.is_some()
    }

    fn retained_bytes(&self) -> usize {
        let (Self::NextSibling(keys) | Self::SubsequentSibling(keys) | Self::Descendant(keys)) =
            self;
        keys.capacity() * std::mem::size_of::<rule_index::Key<Box<str>>>()
            + keys.iter().map(retained_key_bytes).sum::<usize>()
    }
}

/// Selectors 4 #relational / #the-empty-pseudo: text and comments do not
/// enter the element tree or change element sibling indices. An argument can
/// nevertheless observe text through :empty, an `of S` membership test,
/// direction, or a control's text-derived value and validity.
fn relational_argument_observes_text(selector: &Complex) -> bool {
    selector.0.iter().any(|(_, compound)| {
        compound.states.iter().any(|state| match state {
            StatePseudo::Dir(_)
            | StatePseudo::PlaceholderShown
            | StatePseudo::Valid
            | StatePseudo::Invalid
            | StatePseudo::UserValid
            | StatePseudo::UserInvalid
            | StatePseudo::InRange
            | StatePseudo::OutOfRange
            | StatePseudo::Default => true,
            // These states read element attributes, focus/hover/activation,
            // checkedness, custom-element state, or media state. A Text or
            // Comment child cannot contain a focused or checked element and
            // does not change any of those states; their own writers already
            // invalidate the compiled state or attribute routes.
            StatePseudo::Focus
            | StatePseudo::FocusWithin
            | StatePseudo::FocusVisible
            | StatePseudo::Link(_)
            | StatePseudo::Checked
            | StatePseudo::Indeterminate
            | StatePseudo::Disabled
            | StatePseudo::Enabled
            | StatePseudo::Required
            | StatePseudo::Optional
            | StatePseudo::ReadWrite
            | StatePseudo::ReadOnly
            | StatePseudo::CuePhase(_)
            | StatePseudo::Lang(_)
            | StatePseudo::Modal
            | StatePseudo::Fullscreen
            | StatePseudo::Defined
            | StatePseudo::Custom(_)
            | StatePseudo::Open
            | StatePseudo::Heading(_)
            | StatePseudo::Active
            | StatePseudo::Media(_) => false,
        }) || !compound.has.is_empty()
            || compound.host_inner.is_some()
            || compound.slotted.is_some()
            || compound
                .structural
                .iter()
                .any(|structural| match structural {
                    Structural::Empty => true,
                    Structural::Nth { of, .. } => of.as_ref().is_some_and(|selectors| {
                        selectors.iter().any(relational_argument_observes_text)
                    }),
                })
            || compound
                .nots
                .iter()
                .flatten()
                .chain(compound.selects.iter().flat_map(|(group, _)| group))
                .any(relational_argument_observes_text)
    })
}

/// Whether a `:has()` argument's structural dependencies stay within its
/// forward subtree. Logical arguments may additionally test ancestors of
/// their own subject by tag/id/class/attribute; moving that subject/ancestor
/// invalidates the moved subtree and attribute changes use compiled routes.
/// Sibling combinators and ancestor structural/state tests remain unproved.
fn relational_compound(compound: &Compound, allow_local_nth: bool) -> bool {
    let local_logical = compound
        .nots
        .iter()
        .flatten()
        .chain(compound.selects.iter().flat_map(|(group, _)| group))
        .all(|selector| {
            selector.0.iter().skip(1).all(|(combinator, _)| {
                matches!(combinator, Combinator::Child | Combinator::Descendant)
            }) && selector.0.iter().enumerate().all(|(index, (_, inner))| {
                if index + 1 == selector.0.len() {
                    relational_compound(inner, allow_local_nth)
                } else {
                    // An ancestor might be outside the :has anchor. A
                    // child-list change beside that ancestor could change its
                    // :first-child, :empty, etc., without passing the anchor.
                    // Only its own immutable-under-child-list tests are safe.
                    inner.nots.is_empty()
                        && inner.selects.is_empty()
                        && inner.structural.is_empty()
                        && inner.states.is_empty()
                        && !inner.hover
                        && !inner.never
                        && relational_compound(inner, false)
                }
            })
        });
    local_logical
        && compound.has.is_empty()
        && compound.structural.iter().all(|structural| match structural {
            Structural::Nth {
                of: Some(selectors),
                ..
            } => allow_local_nth && selectors.iter().all(local_nth_membership),
            _ => true,
        })
        // Validity and form-owner state can associate controls across the
        // tree. :indeterminate's only structural cross-tree dependency is a
        // radio group: invalidate_structure retains the global fallback for
        // moved radios, forms and possible form-owner id shadowing. Checkbox
        // state and progress values change through the attribute/state path.
        && !compound.states.iter().any(|state| {
            matches!(
                state,
                StatePseudo::Valid
                    | StatePseudo::Invalid
                    | StatePseudo::UserValid
                    | StatePseudo::UserInvalid
                    | StatePseudo::Default
            )
        })
        && !compound.target
        // HTML #selector-popover-open reads the element's own popover
        // visibility state. Its writer and removal cleanup invalidate styles.
        // An ordinary child-list edit can affect the relative path, including
        // element adjacency, without changing state elsewhere.
        && !compound.scope
        && !compound.root
        && !compound.host
        && compound.host_inner.is_none()
        && compound.slotted.is_none()
        && compound.pseudo.is_none()
        && compound.part.is_none()
        && compound.part_follows.is_none()
        && !compound.relative_anchor
        && !compound.inert_pseudo_element
}

/// Selectors 4 #relational, #the-empty-pseudo and #the-nth-child-pseudo.
/// On a child-only path, a change one level below a candidate can flip
/// :empty, including inside a logical test or the `of S` filter of a sibling.
/// Reranking those siblings stays at the candidate's depth. More distant
/// edits cannot change these tests. Keep the unbounded walk for complex
/// logical branches and state that can depend on deeper descendants.
fn relational_child_depth(argument: &HasArg) -> Option<usize> {
    let mut extra_child = false;
    // Skip the synthetic anchor. relational_compound already checked that
    // every filtered index here has local membership tests.
    for (axis, compound) in argument.complex.0.iter().skip(1) {
        if *axis != Combinator::Child {
            return None;
        }
        if !compound.nots.is_empty()
            || !compound.selects.is_empty()
            || compound.structural.iter().any(|structural| {
                matches!(
                    structural,
                    Structural::Empty | Structural::Nth { of: Some(_), .. }
                )
            })
        {
            if !local_element_tests(compound)
                || !logical_arguments(compound).all(local_nth_membership)
            {
                return None;
            }
            extra_child = true;
        }
    }
    Some(argument.complex.0.len().saturating_sub(1) + usize::from(extra_child))
}

/// Selectors 4 #the-nth-child-pseudo: membership in an `of S` list can be
/// tracked locally only when it tests the candidate itself. `:empty` is also
/// local if changes to the candidate's children invalidate its siblings.
/// Complex selectors, state, shadow crossings and relational tests retain the
/// document-wide structural fallback until their dependencies are tracked.
fn local_nth_membership(selector: &Complex) -> bool {
    let [(_, compound)] = selector.0.as_slice() else {
        return false;
    };
    local_tests_with_emptiness(compound)
}

fn local_tests_with_emptiness(compound: &Compound) -> bool {
    local_element_tests(compound)
        && compound
            .structural
            .iter()
            .all(|test| matches!(test, Structural::Empty))
        && logical_arguments(compound).all(local_nth_membership)
}

fn logical_arguments(compound: &Compound) -> impl Iterator<Item = &Complex> {
    compound
        .nots
        .iter()
        .flatten()
        .chain(compound.selects.iter().flat_map(|(group, _)| group))
}

/// These tests depend on the element's own tag, ID, classes and attributes.
/// The caller handles logical and structural tests in its own tree context.
fn local_element_tests(compound: &Compound) -> bool {
    let Compound {
        source_tag: _,
        namespace: _,
        tag: _,
        id: _,
        classes: _,
        attrs: _,
        nots: _,
        selects: _,
        has,
        hover,
        slider_hover,
        slider_track_origin,
        target,
        popover_open,
        never,
        inert_pseudo_element,
        cue: _,
        structural: _,
        states,
        scope,
        relative_anchor,
        root,
        host,
        host_inner,
        slotted,
        pseudo,
        part,
        part_follows,
        pseudos: _,
    } = compound;
    !hover
        && slider_hover.is_none()
        && slider_track_origin.is_none()
        && !target
        && !popover_open
        && !never
        && !inert_pseudo_element
        && !scope
        && !relative_anchor
        && !root
        && !host
        && host_inner.is_none()
        && slotted.is_none()
        && pseudo.is_none()
        && part.is_none()
        && part_follows.is_none()
        && has.is_empty()
        && states.is_empty()
}

/// A logical selector can test the endpoint and its ancestors, which can
/// extend above the :has() anchor. With only child/descendant combinators
/// and local tests, a surviving endpoint outside the changed forest keeps
/// its entire chain. Attribute writes still use the compiled selector routes.
fn static_ancestor_tests(compound: &Compound) -> bool {
    local_element_tests(compound)
        && compound.structural.is_empty()
        && logical_arguments(compound).all(|selector| {
            selector.0.iter().all(|(axis, inner)| {
                matches!(
                    axis,
                    Combinator::None | Combinator::Child | Combinator::Descendant
                ) && static_ancestor_tests(inner)
            })
        })
}

/// Selectors 4 #relative, #relational and #match-against-element (CSSWG
/// 5e83e63e7561). For a downward path of static ancestor tests, inserting
/// or removing a subtree can only change paths ending inside that subtree.
/// If the endpoint also tests :empty, the edited parent itself may gain or
/// lose a match. Positional and ancestor structure tests remain unbounded:
/// an unchanged sibling or descendant could gain or lose a match as well.
fn relative_subject_key(argument: &Complex) -> Option<rule_index::Key<Box<str>>> {
    let ((axis, subject), ancestors) = argument.0.get(1..)?.split_last()?;
    if !matches!(axis, Combinator::Child | Combinator::Descendant)
        || !(static_ancestor_tests(subject) || local_tests_with_emptiness(subject))
        || ancestors.iter().any(|(combinator, compound)| {
            !matches!(combinator, Combinator::Child | Combinator::Descendant)
                || !static_ancestor_tests(compound)
        })
    {
        return None;
    }
    let keys = rule_index::subject_keys(subject)?;
    let [key] = keys.as_slice() else {
        return None;
    };
    Some(key.into_owned())
}

/// Selectors 4 #relational. Share the traversal of the changed subtrees
/// across candidate anchors. On a large document a single appended row can
/// contain hundreds of nodes. Proving that none has a required key avoids
/// retiring every style and layout under a document-wide anchor.
#[derive(Default)]
struct ChangedElements {
    nodes: std::cell::OnceCell<Option<Vec<NodeId>>>,
    extra_checks: usize,
    subject_matches: FxHashMap<u32, bool>,
}

impl ChangedElements {
    const SMALL_EDIT: usize = 32;

    /// Whether the changed forest contains a possible endpoint does not
    /// depend on which ancestor is the anchor. Reuse the answer for the
    /// same compiled dependency during this one child-list mutation.
    fn may_contain(
        &mut self,
        dom: &Dom,
        roots: &[NodeId],
        index: u32,
        key: &rule_index::Key<Box<str>>,
    ) -> bool {
        if let Some(&found) = self.subject_matches.get(&index) {
            return found;
        }
        let Some(nodes) = self.candidates(dom, roots, 1) else {
            return true;
        };
        let found = nodes.iter().any(|&node| has_subject_key(dom, node, key));
        if nodes.len() > Self::SMALL_EDIT {
            self.subject_matches.insert(index, found);
        }
        found
    }

    fn candidates(&mut self, dom: &Dom, roots: &[NodeId], keys: usize) -> Option<&[NodeId]> {
        let nodes = self
            .nodes
            .get_or_init(|| changed_elements(dom, roots))
            .as_deref()?;
        // Bound the extra work even with many selectors or a deep chain
        // of candidate anchors. A missing proof always triggers restyling.
        const EXTRA_CHECKS: usize = 16_384;
        let extra = nodes
            .len()
            .saturating_sub(Self::SMALL_EDIT)
            .saturating_mul(keys);
        self.extra_checks = self.extra_checks.saturating_add(extra);
        (self.extra_checks <= EXTRA_CHECKS).then_some(nodes)
    }
}

fn changed_elements(dom: &Dom, roots: &[NodeId]) -> Option<Vec<NodeId>> {
    // Keep the small-edit path, and cap larger scans at a fraction of the
    // document and 2,048 node identities. Never use a partial list.
    let max_visits = (dom.node_count() / 4).clamp(ChangedElements::SMALL_EDIT, 2048);
    if roots.is_empty() {
        return None;
    }
    let mut elements = Vec::new();
    let nodes = roots
        .iter()
        .copied()
        .flat_map(|root| std::iter::once(root).chain(dom.descendants(root)));
    for (visited, node) in nodes.enumerate() {
        if visited == max_visits || !dom.is_valid(node) {
            return None;
        }
        if dom.tag_name(node).is_some() {
            elements.push(node);
        }
    }
    Some(elements)
}

fn has_subject_key(dom: &Dom, node: NodeId, key: &rule_index::Key<Box<str>>) -> bool {
    use rule_index::Key;

    // Extra candidates are harmless. ASCII folding is conservative even
    // where class, ID or type selectors match case-sensitively (Selectors 4
    // #class-html, #id-selectors, #case-sensitive).
    match key {
        Key::Id(value) => dom
            .attr(node, "id")
            .is_some_and(|id| id.eq_ignore_ascii_case(value)),
        Key::Class(value) => dom.style_view().attr(node, "class").is_some_and(|classes| {
            classes
                .split_ascii_whitespace()
                .any(|class| class.eq_ignore_ascii_case(value))
        }),
        Key::Tag(value) => dom
            .tag_name(node)
            .is_some_and(|tag| tag.eq_ignore_ascii_case(value)),
        Key::Attribute(name) => dom.style_view().attr(node, name).is_some(),
    }
}

fn retained_key_bytes(key: &rule_index::Key<Box<str>>) -> usize {
    use rule_index::Key;
    match key {
        Key::Id(value) | Key::Class(value) | Key::Tag(value) | Key::Attribute(value) => value.len(),
    }
}

impl RelationalDependency {
    fn new(anchor: &AnchorParts, argument: &HasArg, subject_siblings: bool) -> Option<Self> {
        let mut attributes = Vec::new();
        // The first compound is the parser's synthetic :scope anchor.
        for (_, compound) in argument.complex.0.iter().skip(1) {
            // Unproved logical/nth arguments and form-associated validity
            // states retain the full fallback. Radio-group changes are guarded
            // in invalidate_structure. This dependency only answers child-list
            // changes (attribute changes reverse :has() paths in `attributes`),
            // and every child-list change that can alter an argument match lies
            // below or beside a possible anchor, which `restyle_root` walks.
            // So other states and positional pseudo-classes are safe: focus
            // changes reverse :has() paths like attributes do
            // (`invalidate_live_state`), hover
            // transitions compare every hover subject including :has()
            // anchors (`set_hover_chain`), :dir() keeps the text-direction
            // fallback, fieldset parents restyle their subtree (:disabled),
            // and attribute-backed states change through attributes.
            // YouTube's `:not(:has(#masthead-container:focus-within))`,
            // Discourse's `:has(.socket:hover)`, `:has(.switch:disabled)` and
            // Wikipedia's
            // `:has(.reference-text:dir(ltr))` / `a:has(+ … + a:last-of-type)`
            // otherwise made every insertion expire every style.
            // When the relative argument can cross siblings, an `of S`
            // membership change in an earlier sibling can affect a later
            // match without the changed node being after the anchor. Keep
            // that case on the conservative fallback.
            if !relational_compound(compound, !argument.sibling) {
                return None;
            }
            if compound.id.is_some() {
                attributes.push(String::from("id"));
            }
            if !compound.classes.is_empty() {
                attributes.push(String::from("class"));
            }
            attributes.extend(compound.attrs.iter().map(|a| a.name.to_ascii_lowercase()));
        }
        attributes.sort_unstable();
        attributes.dedup();
        let text_sensitive = relational_argument_observes_text(&argument.complex);
        Some(Self {
            tag: anchor.tag.clone(),
            id: anchor.id.clone(),
            classes: anchor.classes.clone(),
            anchor_attributes: anchor.attributes.clone(),
            attributes,
            siblings: argument.sibling,
            text_sensitive,
            depth: relational_child_depth(argument),
            subject_siblings,
            anchor_guard: None,
            ancestor_key: None,
            subject_guard: None,
            subject_key: relative_subject_key(&argument.complex),
        })
    }

    fn possible_anchor(&self, dom: &Dom, node: NodeId) -> bool {
        dom.tag_name(node).is_some_and(|tag| {
            self.tag
                .as_ref()
                .is_none_or(|want| want == "*" || want.eq_ignore_ascii_case(tag))
                && self
                    .id
                    .as_ref()
                    .is_none_or(|want| dom.attr(node, "id") == Some(want))
                && dom.matches_classes(node, &self.classes)
                && self
                    .anchor_attributes
                    .iter()
                    .all(|name| dom.attr(node, name).is_some())
                && self
                    .anchor_guard
                    .as_ref()
                    .is_none_or(|guard| guard.possible(dom, node))
        })
    }

    /// Selectors 4 #descendant-combinators. Editing children below an
    /// anchor leaves its own ancestor chain intact. Bound this extra walk
    /// per candidate, retaining the restyle on deep paths and at shadow
    /// boundaries where the host can serve as a selector parent.
    fn possible_ancestor(&self, dom: &Dom, mut node: NodeId) -> bool {
        let Some(key) = &self.ancestor_key else {
            return true;
        };
        for _ in 0..32 {
            let Some(parent) = dom.selector_parent(node) else {
                return !dom.shadow_hosts.is_empty()
                    && dom.shadow_hosts.contains_key(&dom.tree_scope(node));
            };
            if has_subject_key(dom, parent, key) {
                return true;
            }
            node = parent;
        }
        true
    }

    /// The subtree a child-list change under `parent` can restyle through this
    /// `:has()`, as (levels above `parent`, root): the topmost possible anchor,
    /// or its parent when a sibling combinator follows it, because a selector's
    /// subject is the anchor, a following sibling of it, or a descendant of
    /// either. A sibling-relative argument's anchors are `parent`'s children
    /// or earlier siblings of its ancestors, so the root is that level's parent.
    fn restyle_root(&self, dom: &Dom, parent: NodeId) -> Option<(usize, NodeId)> {
        if self.siblings {
            let mut root = dom
                .child_iter(parent)
                .any(|child| self.possible_anchor(dom, child))
                .then_some((0, parent));
            let mut next = Some(parent);
            let mut level = 0;
            while let Some(node) = next {
                level += 1;
                next = dom.selector_parent(node);
                let mut previous = dom.prev_element_sibling(node);
                while let Some(sibling) = previous {
                    if self.possible_anchor(dom, sibling) {
                        root = Some((level, next.unwrap_or(node)));
                        break;
                    }
                    previous = dom.prev_element_sibling(sibling);
                }
            }
            return root;
        }
        let mut root = None;
        let mut next = Some(parent);
        let mut level = 0;
        while let Some(node) = next {
            if self.depth.is_some_and(|depth| level >= depth) {
                break;
            }
            level += 1;
            next = dom.selector_parent(node);
            if self.possible_anchor(dom, node) {
                root = Some(if self.subject_siblings {
                    (level, next.unwrap_or(node))
                } else {
                    (level - 1, node)
                });
            }
        }
        root
    }

    fn may_affect(&self, dom: &Dom, node: NodeId, child_list: bool) -> bool {
        // Insertion/removal may change the following siblings of any child,
        // including when the removed child is still linked during invalidation.
        if child_list
            && self.siblings
            && dom
                .child_iter(node)
                .any(|child| self.possible_anchor(dom, child))
        {
            return true;
        }
        let mut next = Some(node);
        let mut level = 0;
        while let Some(node) = next {
            // `node` is the changed child's parent, so an anchor of a `>`-only
            // argument lies fewer than `depth` levels up.
            if self.depth.is_some_and(|depth| level >= depth) {
                break;
            }
            level += 1;
            if self.possible_anchor(dom, node) {
                return true;
            }
            if self.siblings {
                let mut previous = dom.prev_element_sibling(node);
                while let Some(sibling) = previous {
                    if self.possible_anchor(dom, sibling) {
                        return true;
                    }
                    previous = dom.prev_element_sibling(sibling);
                }
            }
            next = dom.selector_parent(node);
        }
        false
    }

    fn retained_bytes(&self) -> usize {
        self.tag.as_ref().map_or(0, String::capacity)
            + self.id.as_ref().map_or(0, String::capacity)
            + [&self.classes, &self.anchor_attributes, &self.attributes]
                .into_iter()
                .map(|v| {
                    v.capacity() * std::mem::size_of::<String>()
                        + v.iter().map(String::capacity).sum::<usize>()
                })
                .sum::<usize>()
            + self.subject_key.as_ref().map_or(0, retained_key_bytes)
            + self.ancestor_key.as_ref().map_or(0, retained_key_bytes)
            + self
                .anchor_guard
                .as_ref()
                .map_or(0, AnchorGuard::retained_bytes)
            + self
                .subject_guard
                .as_ref()
                .map_or(0, RelationalSubjectGuard::retained_bytes)
    }
}

impl SelectorDependencies {
    fn finish(&mut self) {
        for (index, dependency) in self.structural.iter().enumerate() {
            match dependency {
                StructureDependency::Empty { guards, .. } => {
                    self.empty_keys.insert_step(index, guards.first());
                }
                StructureDependency::ChildIndex(guards) => {
                    self.child_index_keys.insert_step(index, guards.first());
                }
                StructureDependency::Siblings { left, right } => {
                    self.sibling_left_keys.insert_step(index, Some(left));
                    self.sibling_right_keys.insert_step(index, Some(right));
                }
            }
        }
        for (index, dependency) in self.relational.iter().enumerate() {
            if dependency.siblings {
                self.sibling_anchors.push(index as u32);
            } else {
                self.anchor_keys.insert(
                    index,
                    dependency.tag.as_deref(),
                    dependency.id.as_deref(),
                    &dependency.classes,
                );
            }
        }
    }

    fn record(&mut self, rule: &StyleRule) {
        self.attributes
            .record(&rule.selector, std::sync::Arc::as_ptr(&rule.data) as usize);
        self.complex(&rule.selector);
        self.record_structure(&rule.selector, &[], Impact::Element);
        let mut scope = rule.scope.as_deref();
        while let Some(level) = scope {
            for selector in level.selectors() {
                self.attributes
                    .record_boundary(selector, std::sync::Arc::as_ptr(&rule.data) as usize);
                self.complex(selector);
                self.record_structure(selector, &[], Impact::SiblingSubtrees);
            }
            scope = level.outer();
        }
    }

    /// Selectors 4 #child-index / #the-empty-pseudo / sibling combinators.
    /// A child-list mutation changes ranks/adjacency of its direct children
    /// and emptiness of the parent. Rules for other parents cannot observe it.
    fn record_structure(
        &mut self,
        selector: &Complex,
        inherited: &[StructureGuard],
        outer: Impact,
    ) {
        for (index, (combinator, compound)) in selector.0.iter().enumerate() {
            if compound.structural.is_empty()
                && compound.nots.is_empty()
                && compound.selects.is_empty()
                && !matches!(
                    combinator,
                    Combinator::NextSibling | Combinator::SubsequentSibling
                )
            {
                continue;
            }
            let mut guards = inherited.to_vec();
            guards.push(StructureGuard::prefix(selector, index));
            let siblings = outer >= Impact::SiblingSubtrees
                || selector.0[index + 1..].iter().any(|(combinator, _)| {
                    matches!(
                        combinator,
                        Combinator::NextSibling | Combinator::SubsequentSibling
                    )
                });
            if compound
                .structural
                .iter()
                .any(|s| matches!(s, Structural::Empty))
            {
                self.structural.push(StructureDependency::Empty {
                    guards: guards.clone(),
                    siblings,
                });
            }
            if compound
                .structural
                .iter()
                .any(|s| matches!(s, Structural::Nth { .. }))
            {
                self.structural
                    .push(StructureDependency::ChildIndex(guards.clone()));
            }
            for structural in &compound.structural {
                if let Structural::Nth {
                    of: Some(selectors),
                    ..
                } = structural
                    && selectors.iter().all(local_nth_membership)
                {
                    // A candidate may enter or leave `S` when its own :empty
                    // state changes. That changes the ranks of its siblings,
                    // not just the candidate's style. Ignore outer guards:
                    // the membership candidates can differ from the subject.
                    for selector in selectors {
                        self.record_structure(selector, &[], Impact::SiblingSubtrees);
                    }
                }
            }
            if index > 0
                && matches!(
                    combinator,
                    Combinator::NextSibling | Combinator::SubsequentSibling
                )
            {
                self.structural.push(StructureDependency::Siblings {
                    left: StructureGuard::prefix(selector, index - 1),
                    right: StructureGuard::prefix(selector, index),
                });
            }
            for inner in compound
                .nots
                .iter()
                .flatten()
                .chain(compound.selects.iter().flat_map(|(group, _)| group))
            {
                // A single-compound logical argument tests this same node.
                // Complex arguments may test an ancestor/sibling instead;
                // dropping outer guards for those is conservative.
                self.record_structure(
                    inner,
                    if inner.0.len() == 1 { &guards } else { &[] },
                    if siblings {
                        Impact::SiblingSubtrees
                    } else {
                        outer
                    },
                );
            }
        }
    }

    /// The single subtree covering every `:has()` restyle a child-list change
    /// under `parent` can cause (all roots lie on its ancestor chain).
    fn relational_root(
        &self,
        dom: &Dom,
        parent: NodeId,
        changed: &[NodeId],
        text_only: bool,
    ) -> Option<NodeId> {
        let mut top: Option<(usize, NodeId)> = None;
        let mut raise = |root: (usize, NodeId)| {
            if top.is_none_or(|(level, _)| root.0 > level) {
                top = Some(root);
            }
        };
        for &index in &self.sibling_anchors {
            let dependency = &self.relational[index as usize];
            if (!text_only || dependency.text_sensitive)
                && let Some(root) = dependency.restyle_root(dom, parent)
            {
                raise(root);
            }
        }
        if !self.anchor_keys.is_empty() {
            // One ancestor walk for every other dependency (see `restyle_root`).
            let mut next = Some(parent);
            let mut level = 0;
            let mut elements = ChangedElements::default();
            while let Some(node) = next {
                level += 1;
                let up = dom.selector_parent(node);
                self.anchor_keys.any(dom, node, |index| {
                    let dependency = &self.relational[index as usize];
                    if (!text_only || dependency.text_sensitive)
                        && dependency.depth.is_none_or(|depth| level <= depth)
                        && dependency.possible_anchor(dom, node)
                        && dependency.subject_key.as_ref().is_none_or(|key| {
                            // The only surviving endpoint whose :empty can
                            // change is the parent of the edited children.
                            if dependency.text_sensitive && has_subject_key(dom, parent, key) {
                                return true;
                            }
                            elements.may_contain(dom, changed, index, key)
                        })
                        && dependency.possible_ancestor(dom, node)
                        && dependency
                            .subject_guard
                            .as_ref()
                            .is_none_or(|guard| guard.possible(dom, node, changed, &mut elements))
                    {
                        raise(if dependency.subject_siblings {
                            (level, up.unwrap_or(node))
                        } else {
                            (level - 1, node)
                        });
                    }
                    false
                });
                next = up;
            }
        }
        top.map(|(_, root)| root)
    }

    fn structure_impact(&self, dom: &Dom, parent: NodeId, changed: &[NodeId]) -> (bool, bool) {
        let (mut siblings, mut children) = (false, false);
        self.empty_keys.any(dom, parent, |index| {
            if let StructureDependency::Empty {
                guards,
                siblings: affects_siblings,
            } = &self.structural[index as usize]
                && guards.iter().all(|guard| guard.matches(dom, parent))
            {
                children = true;
                siblings |= affects_siblings;
            }
            siblings
        });
        if children {
            // Selectors 4 #the-empty-pseudo: a direct element child
            // outside a known edit keeps the parent nonempty on both sides.
            // Detach can still see the departing node, so exclude it and
            // bound the search across runs of comments or text. Only cancel
            // the sibling escalation. The local restyle still covers child
            // ranks and adjacency without another scan of the child list.
            const MAX_EMPTY_WITNESS_CHILDREN: usize = 32;
            if siblings
                && let [edited] = changed
                && *edited != parent
                && dom
                    .child_iter(parent)
                    .take(MAX_EMPTY_WITNESS_CHILDREN)
                    .any(|node| node != *edited && dom.tag_name(node).is_some())
            {
                siblings = false;
            }
            return (siblings, children);
        }
        // Each remaining form only adds `children`; stop at the first proof.
        children = dom.child_iter(parent).any(|node| {
            self.child_index_keys.any(dom, node, |index| {
                matches!(
                    &self.structural[index as usize],
                    StructureDependency::ChildIndex(guards)
                        if guards.iter().all(|guard| guard.matches(dom, node))
                )
            })
        });
        if !children && !self.sibling_left_keys.is_empty() {
            let side = |keys: &KeyIndex, left: bool| {
                let mut matched = FxHashSet::default();
                for node in dom.child_iter(parent) {
                    keys.any(dom, node, |index| {
                        if let StructureDependency::Siblings { left: l, right: r } =
                            &self.structural[index as usize]
                            && (if left { l } else { r }).matches(dom, node)
                        {
                            matched.insert(index);
                        }
                        false
                    });
                }
                matched
            };
            let left = side(&self.sibling_left_keys, true);
            children = !left.is_empty()
                && side(&self.sibling_right_keys, false)
                    .iter()
                    .any(|index| left.contains(index));
        }
        (siblings, children)
    }

    pub(super) fn retained_bytes(&self) -> usize {
        self.attributes.retained_bytes()
            + self.relational.capacity() * std::mem::size_of::<RelationalDependency>()
            + self
                .relational
                .iter()
                .map(RelationalDependency::retained_bytes)
                .sum::<usize>()
            + self.structural.capacity() * std::mem::size_of::<StructureDependency>()
            + self
                .structural
                .iter()
                .map(StructureDependency::retained_bytes)
                .sum::<usize>()
            + [
                &self.empty_keys,
                &self.child_index_keys,
                &self.sibling_left_keys,
                &self.sibling_right_keys,
                &self.anchor_keys,
            ]
            .into_iter()
            .map(KeyIndex::retained_bytes)
            .sum::<usize>()
            + self.sibling_anchors.capacity() * 4
    }

    fn complex(&mut self, selector: &Complex) {
        self.complex_in(selector, &AnchorParts::default(), false);
    }

    /// `subject` holds the enclosing compound's parts when `selector` is a
    /// `:not()`/`:is()` argument: its last compound describes the same element,
    /// which `subject_siblings` says may be followed by a sibling combinator.
    fn complex_in(&mut self, selector: &Complex, subject: &AnchorParts, subject_siblings: bool) {
        let last = selector.0.len().saturating_sub(1);
        for (index, (combinator, compound)) in selector.0.iter().enumerate() {
            let preceding = (index > 0).then(|| (combinator, &selector.0[index - 1].1));
            let siblings_after = selector.0[index + 1..].iter().any(|(combinator, _)| {
                matches!(
                    combinator,
                    Combinator::NextSibling | Combinator::SubsequentSibling
                )
            });
            if index == last {
                self.compound_in(compound, subject, subject_siblings, preceding, &[]);
            } else {
                self.compound_in(
                    compound,
                    &AnchorParts::default(),
                    siblings_after,
                    preceding,
                    &selector.0[index + 1..],
                );
            }
        }
    }

    fn compound(&mut self, compound: &Compound) {
        self.compound_in(compound, &AnchorParts::default(), false, None, &[]);
    }

    fn compound_in(
        &mut self,
        compound: &Compound,
        outer: &AnchorParts,
        siblings_after: bool,
        preceding: Option<(&Combinator, &Compound)>,
        suffix: &[(Combinator, Compound)],
    ) {
        let anchor = outer.and(compound);
        // Exhaustive so future selector forms require a dependency decision.
        let Compound {
            source_tag: _,
            namespace: _,
            tag: _,
            id: _,
            classes: _,
            attrs: _,
            nots,
            selects,
            has,
            hover: _,
            slider_hover: _,
            slider_track_origin: _,
            target: _,
            popover_open: _,
            never: _,
            inert_pseudo_element: _,
            cue: _,
            structural,
            states,
            scope: _,
            root: _,
            host,
            host_inner,
            slotted,
            pseudo: _,
            part: _,
            part_follows: _,
            pseudos: _,
            relative_anchor: _,
        } = compound;
        // CSS Shadow 1 #host-element-in-tree: for its own shadow tree's
        // selectors the host stands in for the shadow root, so a `:has()` on
        // `:host` (including one inside :is/:where) reads that tree, beyond
        // the anchors found by climbing selector parents.
        if (*host
            && (!has.is_empty()
                || host_inner
                    .as_ref()
                    .is_some_and(|inner| !inner.has.is_empty())))
            || (!has.is_empty() && compound.allows_shadow_host())
        {
            self.structure_global = true;
        }
        for selector in nots
            .iter()
            .flatten()
            .chain(selects.iter().flat_map(|(group, _)| group))
        {
            self.complex_in(selector, &anchor, siblings_after);
        }
        let (anchor_guard, ancestor_key, subject_guard) = if has.is_empty() {
            (None, None, None)
        } else {
            let (parent, ancestor_key) = match preceding {
                Some((Combinator::Child, parent)) => (Some(parent), None),
                Some((Combinator::Descendant, ancestor)) => {
                    let key =
                        rule_index::subject_keys(ancestor).and_then(|keys| match keys.as_slice() {
                            [key] => Some(key.into_owned()),
                            _ => None,
                        });
                    (None, key)
                }
                _ => (None, None),
            };
            (
                AnchorGuard::build(&anchor, compound, parent),
                ancestor_key,
                RelationalSubjectGuard::build(suffix),
            )
        };
        for argument in has.iter().flatten() {
            if anchor.impossible {
                continue;
            }
            if let Some(mut dependency) =
                RelationalDependency::new(&anchor, argument, siblings_after)
            {
                dependency.anchor_guard = anchor_guard.clone();
                if !dependency.siblings {
                    dependency.ancestor_key = ancestor_key.clone();
                    dependency.subject_guard = subject_guard.clone();
                }
                self.relational.push(dependency);
                // The argument's own text-content, direction and placeholder
                // dependencies (`:empty`, `:dir()`, …) still apply to the text
                // and attribute paths; none of the accepted forms is global.
                self.complex(&argument.complex);
            } else {
                self.structure_global = true;
                self.complex(&argument.complex);
            }
        }
        for structural in structural {
            self.empty |= matches!(structural, Structural::Empty);
            if let Structural::Nth {
                of: Some(selectors),
                ..
            } = structural
            {
                // Local membership changes are covered by child-index and
                // sibling-impact dependencies. A selector whose membership
                // can reach elsewhere retains the complete fallback.
                self.structure_global |= !selectors.iter().all(local_nth_membership);
                // Changing membership changes other siblings' ranks and may
                // feed a selector with additional combinators outside it.
                for selector in selectors {
                    self.complex(selector);
                }
            }
        }
        for inner in [host_inner, slotted].into_iter().flatten() {
            self.compound(inner);
        }
        for state in states {
            // HTML #concept-element-disabled / #concept-fe-disabled:
            // enabledness follows this subtree's ancestry and the first
            // legend of a fieldset. Structural invalidation already covers
            // fieldset/select/optgroup children and moved descendants. A
            // :disabled rule elsewhere is not a document-wide dependency.
            // Link state likewise depends on the element's own href.
            // HTML #selector-checked observes a control's checkedness or
            // selectedness, not unrelated child lists. Changes to those
            // states (including radio-group updates) still invalidate through
            // checked/selected below; moving a subtree invalidates its styles.
            // Focus changes/removal explicitly invalidate focus-dependent
            // styles; unrelated child-list edits do not change focus. Shadow
            // slot redistribution already takes the shadow-scope fallback.
            // Removing a modal dialog clears its flag through
            // `set_dialog_modal`, which invalidates every style.
            // :required/:optional and :read-write/:read-only read the element's
            // own attributes and type, editing-host and fieldset ancestry
            // (covered like :disabled); :lang() reads ancestor attributes only.
            // The tree operation already restyles the moved subtree, so none
            // of them changes outside it. :placeholder-shown reads a textarea's
            // own children, handled at that parent below. :defined and
            // :state() read the element's own custom element state.
            // Validity, :default and :open: a child-list change that can
            // alter them (option lists, textarea defaults, the controls a
            // form or fieldset owns) is detected by
            // `structure_may_change_validity`. A heading's level reads its
            // ancestors' attributes only, like :lang().
            self.structure_global |= !matches!(
                state,
                StatePseudo::Link(_)
                    | StatePseudo::Focus
                    | StatePseudo::FocusWithin
                    | StatePseudo::FocusVisible
                    | StatePseudo::Checked
                    | StatePseudo::Disabled
                    | StatePseudo::Enabled
                    | StatePseudo::Dir(_)
                    | StatePseudo::Modal
                    | StatePseudo::Fullscreen
                    | StatePseudo::Indeterminate
                    | StatePseudo::Required
                    | StatePseudo::Optional
                    | StatePseudo::ReadWrite
                    | StatePseudo::ReadOnly
                    | StatePseudo::CuePhase(_)
                    | StatePseudo::Lang(_)
                    | StatePseudo::PlaceholderShown
                    | StatePseudo::Defined
                    | StatePseudo::Custom(_)
                    | StatePseudo::Valid
                    | StatePseudo::Invalid
                    | StatePseudo::UserValid
                    | StatePseudo::UserInvalid
                    | StatePseudo::InRange
                    | StatePseudo::OutOfRange
                    | StatePseudo::Default
                    | StatePseudo::Open
                    | StatePseudo::Heading(_)
                    | StatePseudo::Active
                    | StatePseudo::Media(_)
            );
            self.form_state |= matches!(
                state,
                StatePseudo::Valid
                    | StatePseudo::Invalid
                    | StatePseudo::UserValid
                    | StatePseudo::UserInvalid
                    | StatePseudo::InRange
                    | StatePseudo::OutOfRange
                    | StatePseudo::Default
            );
            self.indeterminate |= matches!(state, StatePseudo::Indeterminate);
            self.text_direction |= matches!(state, StatePseudo::Dir(_));
            self.text_placeholder |= matches!(state, StatePseudo::PlaceholderShown);
        }
    }
}

impl Dom {
    /// DOM #concept-shadow-including-root / CSS Scoping: selector matching,
    /// inheritance and slot distribution cannot couple separate shadow-
    /// including trees. A detached feature probe must not make unrelated
    /// detached construction invalidate the live document's style cache.
    ///
    /// Whether `node`'s shadow-including tree holds a shadow host. This runs
    /// on every child-list, attribute and input-value mutation, so on a page
    /// with hundreds of components its cost is the page's mutation rate. A
    /// detached tree (a template clone, a fragment under construction) is
    /// small and asks the question of its own members; only a tree too large
    /// for that, or a Document, compares the roots of the hosts.
    pub(super) fn shadow_style_dependencies(&self, node: NodeId) -> bool {
        if self.shadow_roots.is_empty() {
            return false;
        }
        let mutation_root = self.shadow_tree_root(node);
        if !matches!(self.nodes[mutation_root].data, NodeData::Document)
            && let Some(holds_host) = self.detached_tree_holds_shadow_host(
                mutation_root,
                SHADOW_DEPENDENCY_WALK_FACTOR * self.shadow_roots.len() + 32,
            )
        {
            return holds_host;
        }
        self.shadow_roots
            .keys()
            .any(|&host| self.shadow_tree_root(host) == mutation_root)
    }

    /// DOM #concept-shadow-including-root of `id`. A Document's arena parent
    /// is only a presentation edge to its iframe; DOM's shadow-including root
    /// never traverses that edge.
    fn shadow_tree_root(&self, mut id: NodeId) -> NodeId {
        while !matches!(self.nodes[id].data, NodeData::Document) {
            let Some(parent) = self.parent_composed(id) else {
                break;
            };
            id = parent;
        }
        id
    }

    /// Whether a shadow host is an inclusive shadow-including descendant of
    /// `root`, a tree root that is not a Document. `None` when the tree
    /// exceeds `budget` nodes before the answer is known, which leaves the
    /// comparison of roots as the cheaper question.
    fn detached_tree_holds_shadow_host(&self, root: NodeId, budget: usize) -> Option<bool> {
        let leaf = |id: NodeId| self.nodes[id].first_child.is_none();
        if leaf(root) && !self.shadow_roots.contains_key(&root) {
            return Some(false);
        }
        let mut stack = vec![root];
        let mut visited = 0;
        while let Some(id) = stack.pop() {
            // A Document below the tree is its own shadow-including root.
            if matches!(self.nodes[id].data, NodeData::Document) {
                continue;
            }
            if self.shadow_roots.contains_key(&id) {
                return Some(true);
            }
            visited += 1;
            if visited > budget {
                return None;
            }
            self.push_composed_children(id, &mut stack);
        }
        Some(false)
    }

    #[cfg(test)]
    pub(crate) fn force_cold_style_layout_for_test(&mut self) {
        self.mark();
        self.layout_cache.get_mut().cold = true;
    }

    /// Restyle the whole tree of a node outside the document, for a change
    /// with no local proof; `None` for a connected node. Selector matching
    /// never crosses into another tree, slot assignment (DOM #find-a-slot)
    /// and part element maps (CSS Shadow 1 #part) stay within a node's
    /// shadow-including root, a detached tree has no rendered style, and
    /// inserting it restyles all of it.
    fn invalidate_detached_tree(&mut self, node: NodeId) -> Option<Vec<NodeId>> {
        if self.is_dom_connected(node) {
            return None;
        }
        let mut root = node;
        while let Some(parent) = self.parent_composed(root) {
            root = parent;
        }
        self.invalidate_style_subtree(root, true);
        Some(Vec::new())
    }

    pub(super) fn invalidate_attribute_selectors(
        &mut self,
        node: NodeId,
        name: &str,
        old_class: Option<&str>,
    ) -> Option<Vec<NodeId>> {
        // DOM §4.2.2: `slot` and a slot's `name` change distribution without
        // a child-list mutation. That is an implicit cross-tree dependency,
        // including for state resolved through the style parent, even when
        // no rule contains a literal [slot] or [name] selector.
        if (name.eq_ignore_ascii_case("slot")
            || (name.eq_ignore_ascii_case("name") && self.tag_name(node) == Some("slot")))
            && self.shadow_style_dependencies(node)
        {
            self.selector_epoch = self.selector_epoch.wrapping_add(1);
            return self.invalidate_detached_tree(node);
        }
        // CSS Shadow 1 #part: `part` and `exportparts` change the part
        // element maps of the shadow roots above `node`, whose `::part()`
        // rules then select other elements of those trees.
        if (name.eq_ignore_ascii_case("part") || name.eq_ignore_ascii_case("exportparts"))
            && self
                .style_cache
                .borrow()
                .as_ref()
                .is_none_or(|(_, index)| !index.part_rules.is_empty())
        {
            self.selector_epoch = self.selector_epoch.wrapping_add(1);
            return self.invalidate_detached_tree(node);
        }
        // No rule index to prove against: no proof of independence.
        let subjects = self.proof_style_index().and_then(|index| {
            index
                .selector_dependencies
                .for_node(self, node)
                .attributes
                .subjects(self, node, name, old_class)
        });
        // Frameworks set attributes on nodes before inserting them; with a
        // broad dependency (`dir`, `lang`, …) that expired every style of the
        // live document. Only that fallback takes the detached tree: a local
        // proof stays cheaper than a walk.
        if subjects.is_none()
            && let Some(detached) = self.invalidate_detached_tree(node)
        {
            return Some(detached);
        }
        // Shadow rules are in this Document's routes: `:host()` and
        // `::slotted()` reach the host, its shadow tree and its slottables,
        // and restyling a subject restyles its flat-tree descendants.
        if subjects.is_none() {
            if casc_diag_on() {
                eprintln!(
                    "DIAGINVALID attribute node={node} tag={:?} id={:?} name={name} impact=All shadow={} input_type={:?}",
                    self.tag_name(node),
                    self.attr(node, "id"),
                    self.shadow_style_dependencies(node),
                    (self.tag_name(node) == Some("input")).then(|| self.input_type(node))
                );
            }
            self.selector_epoch = self.selector_epoch.wrapping_add(1);
            return None;
        }
        let mut cache = self.selector_cache.borrow_mut();
        for &subject in subjects.as_ref().unwrap() {
            cache.invalidate(subject);
        }
        subjects
    }

    /// The focus update steps (HTML #focus-update-steps) change :focus and
    /// :focus-within (Selectors 4 #the-focus-pseudo,
    /// #the-focus-within-pseudo), scrolling to a fragment changes :target
    /// (HTML #selector-target), and activation changes :active (HTML
    /// #selector-active), on exactly the elements of `changed`. Like an
    /// attribute write, that can only change the selector subjects reached
    /// through compiled routes: the element itself, descendant and sibling
    /// dependents, `:has()` anchors and their dependents, `:nth-child(of …)`
    /// siblings, and across trees the `:host()` and `::slotted()` routes
    /// (CSS Shadow 1 #host-selector, #slotted-pseudo; a state change never
    /// reassigns slots). Restyle those and, for inheritance, their flat-tree
    /// descendants. `index` must reflect the current sheet set. Returns
    /// false when only a complete invalidation is provably correct.
    /// `ua_subjects` are elements whose UA defaults changed independently
    /// of the indexed author selectors.
    pub(super) fn invalidate_live_state(
        &mut self,
        index: &StyleIndex,
        changed: &[(NodeId, LiveState)],
        ua_subjects: impl IntoIterator<Item = NodeId>,
    ) -> bool {
        let mut subjects = FxHashSet::default();
        for &(node, state) in changed {
            let attributes = &index.selector_dependencies.for_node(self, node).attributes;
            if !attributes.observes(state) {
                continue;
            }
            let Some(reached) = attributes.state_subjects(self, node, state) else {
                return false;
            };
            subjects.extend(reached);
        }
        if !subjects.is_empty() {
            let mut cache = self.selector_cache.borrow_mut();
            for &subject in &subjects {
                cache.invalidate(subject);
            }
        }
        // UA defaults are computed directly. A change to one can restyle its
        // element without affecting the cached author selector matches.
        subjects.extend(ua_subjects);
        if subjects.is_empty() {
            return true;
        }
        let mut subjects: Vec<_> = subjects.into_iter().collect();
        subjects.sort_unstable();
        // Descendants can inherit changed values while keeping their matches.
        self.invalidate_style_subtrees(&subjects, false);
        self.mark_dom_revision_attributed();
        for &subject in &subjects {
            self.paint_journal.note(subject);
            self.record_geometry_dirty(subject, DirtyKind::Attr);
        }
        true
    }

    /// Whether the style sheets of shadow tree `shadow` hold the rule whose
    /// data lives at `rule` (CSS Shadow 1 #host-selector: `:host` is
    /// evaluated in the context of the host's own shadow tree). Without a
    /// current index there is no proof that they do not.
    pub(super) fn shadow_tree_holds_rule(&self, shadow: NodeId, rule: usize) -> bool {
        let Some(index) = self.current_style_index() else {
            return true;
        };
        index.scopes.get(&shadow).is_some_and(|rules| {
            rules
                .iter()
                .any(|candidate| std::sync::Arc::as_ptr(&candidate.data) as usize == rule)
        })
    }

    /// A shadow root's adopted style sheets changed (CSSOM
    /// #dom-documentorshadowroot-adoptedstylesheets). CSS Shadow 1 scopes its
    /// rules to its shadow tree: they select only that tree's elements, the
    /// host (`:host`), the host's slottables (`::slotted()`) and parts of
    /// shadow trees inside it (`::part()`), and inheritance reaches only the
    /// host's flat-tree descendants. So a connected root restyles its host's
    /// shadow-including subtree, not the document, unless its old or new
    /// sheets name document-wide constructs (this arena registers
    /// `@keyframes` names and `@property` per Document). The next flush
    /// proves against the rebuilt index that every other scope kept its
    /// rules and cascade order, and restyles the document if not.
    #[track_caller]
    pub(super) fn touch_adopted_styles(&mut self, scope: NodeId, old: Option<&str>, new: &str) {
        let host = self
            .shadow_hosts
            .get(&scope)
            .copied()
            .filter(|&host| self.is_connected(host));
        let document_wide =
            names_document_constructs(old.unwrap_or("")) || names_document_constructs(new);
        let Some(host) = host.filter(|_| !document_wide) else {
            if casc_diag_on() {
                eprintln!(
                    "DIAGINVALID adopted-sheets scope={scope} unscoped connected_host={} document_wide={document_wide}",
                    host.is_some()
                );
            }
            self.touch_style_at(scope);
            return;
        };
        if !self.note_scoped_sheet_change(&[scope]) {
            // No current index to compare against: a sheet change
            // already awaits the full restyle.
            if casc_diag_on() {
                eprintln!("DIAGINVALID adopted-sheets scope={scope} unscoped stale-index");
            }
            self.touch_style_at(scope);
            return;
        }
        if casc_diag_on() {
            eprintln!(
                "DIAGINVALID adopted-sheets scope={scope} host={host} caller={}",
                std::panic::Location::caller()
            );
        }
        self.invalidate_style_subtree(host, true);
        self.paint_journal.note(host);
        self.record_geometry_dirty(host, DirtyKind::Attr);
    }

    /// A connected tree mutation inserting or removing `roots` under
    /// `parent`, whose sheets are adopted style sheets of shadow roots
    /// inside them and nothing else (`Dom::adopted_sheet_scopes`): those
    /// shadow roots' sheets join or leave the sheet set (CSSOM
    /// #dom-documentorshadowroot-adoptedstylesheets) and, as CSS Shadow 1
    /// scopes them, select only inside their hosts, which lie within
    /// `roots`. The tree operation restyles an inserted subtree whole, and a
    /// removed one is no longer rendered, so the change stays in those
    /// scopes like an adoption (`touch_adopted_styles`); the flush proves
    /// that every other scope kept its rules. Returns false, leaving the
    /// whole-document invalidation to the caller, when a root holds another
    /// sheet, a sheet names document-wide constructs, or no current index
    /// can prove it.
    pub(super) fn touch_adopted_trees(&mut self, parent: NodeId, roots: &[NodeId]) -> bool {
        // A style element's children are its sheet's text (HTML
        // #update-a-style-block).
        if !self.is_connected(parent) || self.tag_name(parent) == Some("style") {
            return false;
        }
        let mut scopes = Vec::new();
        if !roots
            .iter()
            .all(|&root| self.adopted_sheet_scopes(root, &mut scopes))
            || scopes.is_empty()
            || scopes.iter().any(|scope| {
                self.adopted_styles
                    .get(scope)
                    .is_some_and(|css| names_document_constructs(css))
            })
        {
            return false;
        }
        if !self.note_scoped_sheet_change(&scopes) {
            if casc_diag_on() {
                eprintln!("DIAGINVALID adopted-tree parent={parent} unscoped stale-index");
            }
            return false;
        }
        if casc_diag_on() {
            eprintln!(
                "DIAGINVALID adopted-tree parent={parent} scopes={} caller={}",
                scopes.len(),
                std::panic::Location::caller()
            );
        }
        true
    }

    /// Record that the adopted sheets of `scopes` changed since the parsed
    /// index that is current now, which the next flush compares the rebuilt
    /// index against (`ScopedSheets::kept_elsewhere`). False when there is
    /// no current index and no earlier scoped change pending: then nothing
    /// can prove the change local.
    fn note_scoped_sheet_change(&mut self, scopes: &[NodeId]) -> bool {
        if self
            .pending_style_invalidations
            .scoped_sheets
            .get_mut()
            .is_none()
        {
            let Some(old) = self.current_style_index() else {
                return false;
            };
            *self.pending_style_invalidations.scoped_sheets.get_mut() = Some(ScopedSheets {
                old,
                scopes: Vec::new(),
            });
        }
        if let Some(pending) = self.pending_style_invalidations.scoped_sheets.get_mut() {
            pending.scopes.extend_from_slice(scopes);
        }
        self.style_epoch = self.style_epoch.wrapping_add(1);
        self.pending_style_invalidations.dirty.set(true);
        self.mark_dom_revision();
        true
    }

    /// The parsed rule index when it reflects the current sheet set, without
    /// building one: no current index means no proof of independence.
    pub(super) fn current_style_index(&self) -> Option<std::rc::Rc<StyleIndex>> {
        let cache = self.style_cache.borrow();
        let (epoch, index) = cache.as_ref()?;
        (*epoch == self.style_epoch).then(|| index.clone())
    }

    /// The rule index a mutation's local invalidation is proved against: the
    /// current one, or while only scoped sheet changes await their flush, the
    /// index from before them (a component adopts its sheets and then renders
    /// into its shadow root before anything reads style). The changed scopes'
    /// rules select only inside their hosts' subtrees, which are already
    /// queued for a full restyle, and every other scope's rules are the same
    /// in both indexes (the flush proves it, or restyles the document). Any
    /// other sheet change since then expired every style (`Dom::mark`), so no
    /// proof made until the next read can leave a stale style behind.
    fn proof_style_index(&self) -> Option<std::rc::Rc<StyleIndex>> {
        self.current_style_index().or_else(|| {
            let pending = self.pending_style_invalidations.scoped_sheets.borrow();
            pending.as_ref().map(|scoped| scoped.old.clone())
        })
    }

    #[track_caller]
    pub(super) fn invalidate_all_style_values(&mut self) {
        #[cfg(feature = "architecture-diagnostics")]
        super::architecture_diagnostics::invalidate(None);
        if casc_diag_on() {
            eprintln!(
                "DIAGINVALID all-styles caller={}",
                std::panic::Location::caller()
            );
        }
        self.style_value_epoch = self.style_value_epoch.wrapping_add(1);
        self.paint_journal.global();
        self.layout_cache.get_mut().clear();
        self.box_tree_cache.get_mut().clear();
        self.svg_dependencies.get_mut().clear_proofs();
    }

    /// Activation metadata participates in inline inheritance and anonymous
    /// fallback boxes, but not in the CSS cascade. Cover both slot distribution
    /// and ordinary ancestry without expiring unrelated layout or style values.
    pub(super) fn invalidate_activation_layout(&mut self, changed: &[NodeId]) {
        let mut invalid = FxHashSet::default();
        let mut descendants = changed.to_vec();
        while let Some(node) = descendants.pop() {
            if invalid.insert(node) {
                self.push_composed_children(node, &mut descendants);
                if self.tag_name(node) == Some("slot") {
                    descendants.extend(self.flat_slot_nodes(node));
                }
            }
        }
        let mut ancestors = changed.to_vec();
        let mut visited = FxHashSet::default();
        while let Some(node) = ancestors.pop() {
            if visited.insert(node) {
                invalid.insert(node);
                ancestors.extend(self.parent_composed(node));
                ancestors.extend(self.parent_flat(node));
            }
        }
        for node in invalid {
            self.layout_cache.get_mut().invalidate(node);
            self.box_tree_cache.get_mut().invalidate(node);
        }
    }

    /// Animation-origin values can affect explicit inheritance and containing
    /// block constraints, but cannot change selectors or base declarations.
    pub(super) fn invalidate_transition_layout(&mut self, changed: &[NodeId]) {
        self.invalidate_activation_layout(changed);
        self.invalidate_animation_consumers(changed);
    }

    /// Paint and embedded SVG consumers observe even those animation
    /// samples which leave the formatting tree and normal flow unchanged.
    pub(super) fn invalidate_animation_consumers(&mut self, changed: &[NodeId]) {
        self.paint_journal.note_all(changed);
        let consumers = self.svg_dirty_consumers(changed, false);
        self.invalidate_layout_paths(consumers);
    }

    fn invalidate_layout_ancestors(&mut self, node: NodeId) {
        self.invalidate_layout_paths([node]);
    }

    /// CSSOM View #dom-document-elementsfrompoint reuses the same
    /// target set across changes to paint colors. An attribute selector,
    /// attr(), style query or dynamic rule could change much more than
    /// the edited property. Require a current document-wide proof.
    pub(super) fn color_change_keeps_point_targets(&self, node: NodeId) -> bool {
        let Some(index) = self.current_style_index() else {
            return false;
        };
        if index.has_container_queries
            || index.has_scoped_rules
            || !index.keyframes.is_empty()
            || index.hiding.style_can_hide_other_nodes()
            || !index
                .selector_dependencies
                .for_node(self, node)
                .attributes
                .subjects(self, node, "style", None)
                .is_some_and(|subjects| subjects.is_empty())
        {
            return false;
        }
        !*index.observes_style_text.get_or_init(|| {
            index.scopes.values().flatten().any(|rule| {
                rule.decls
                    .iter()
                    .any(|(_, (_, value))| super::cssom::may_observe_attribute(value))
            })
        })
    }

    /// CSS Cascade 5 #inheriting and #inherit, CSS Transitions 1
    /// #starting. A child without any declaration of background-color
    /// takes its initial value. Every path by which a later descendant
    /// might inherit this value goes through one of these children.
    /// Check the last complete cascade, including expanded shorthands.
    /// A missing row, pending mutation, shadow distribution, animation or
    /// even a possible explicit inheritance takes the usual subtree path.
    fn background_edit_is_local(&self, node: NodeId) -> bool {
        if self.style_load.setting_inline != Some(cssom::InlineEdit::Background(node))
            || self.pending_style_invalidations.dirty.get()
            || self.current_style_index().is_none()
            || matches!(self.tag_name(node), Some("html" | "body" | "slot"))
            || self.shadow_root(node).is_some()
            || self.animations.has_declarations()
            || self.transitions.affects_computation("background-color")
            || ComputeView(self).hidden_by_user_filter(node)
        {
            return false;
        }
        let cache = self.cascaded_cache.borrow();
        self.child_iter(node).all(|child| {
            self.tag_name(child).is_none()
                || (!self.has_script_animation(child)
                    && !self.has_svg_presentation(child)
                    && cache
                        .get(child, self.style_value_epoch)
                        .is_some_and(|maps| {
                            !maps.elem.contains_key("background-color")
                                && !maps.elem.contains_key("all")
                        }))
        })
    }

    pub(super) fn invalidate_attribute_style_values(
        &mut self,
        node: NodeId,
        name: &str,
        subjects: Option<Vec<NodeId>>,
    ) {
        let Some(mut roots) = subjects else {
            self.invalidate_all_style_values();
            return;
        };
        let root = if self.tag_name(node) == Some("source") {
            self.nodes[node].parent.unwrap_or(node)
        } else {
            node
        };
        // HTML #reset-the-form-owner uses the form's ID, not an input's
        // name. Only radios group by name (#radio-button-group). For other
        // inputs the selector routes, local attr() and the layout cache's
        // form binding comparison cover the affected boxes. Keep the broad
        // invalidation for other associations, including slot distribution.
        // SVG instance resources are tracked separately by svg_dirty_consumers,
        // including unresolved IDs and sources outside the consumer's subtree.
        let association = match name.to_ascii_lowercase().as_str() {
            "name" if self.is_html_element(node) && self.tag_name(node) == Some("input") => {
                self.input_type(node) == "radio"
            }
            "id" | "name" | "form" | "for" | "type" => true,
            _ => false,
        };
        if association && self.is_connected(node) {
            if casc_diag_on() {
                eprintln!(
                    "DIAGINVALID association node={node} tag={:?} name={name}",
                    self.tag_name(node)
                );
            }
            self.layout_cache.get_mut().clear();
            self.box_tree_cache.get_mut().clear();
        }
        if root == node
            && name == "style"
            && roots.is_empty()
            && self.background_edit_is_local(node)
        {
            self.apply_style_invalidations([(node, false)], false);
            return;
        }
        roots.push(root);
        self.invalidate_style_subtrees(&roots, false);
    }

    /// CSS selectors and inheritance follow the element tree; immutable box
    /// nodes are invalidated in the same operation, plus rebuilt ancestors.
    #[track_caller]
    pub(super) fn invalidate_style_subtree(&mut self, root: NodeId, selectors: bool) {
        self.invalidate_style_subtrees(&[root], selectors);
    }

    /// DOM #concept-node-replace-all removes a forest without routing each
    /// child through detach(). Preserve those old roots before links change;
    /// a later walk of only the parent cannot find its departed descendants.
    pub(super) fn invalidate_detaching_children(&mut self, parent: NodeId) {
        self.invalidate_style_subtree(parent, true);
        if deferred_invalidation_enabled() {
            let mut next = self.nodes[parent].first_child;
            while let Some(child) = next {
                next = self.nodes[child].next_sibling;
                self.invalidate_style_subtree(child, true);
            }
        }
    }

    #[track_caller]
    fn invalidate_style_subtrees(&mut self, roots: &[NodeId], selectors: bool) {
        if trace_large_invalidation() {
            static EVENTS: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(0);
            for &root in roots.iter().take(8) {
                if self.nodes.get(root).is_some()
                    && self.is_dom_connected(root)
                    && EVENTS.fetch_add(1, std::sync::atomic::Ordering::Relaxed) < 4096
                {
                    let class = self
                        .attr(root, "class")
                        .unwrap_or("")
                        .chars()
                        .take(128)
                        .collect::<String>();
                    eprintln!(
                        "DIAGINVALID queued-root node={root} tag={:?} parent={:?} descendants={} class={class:?} selectors={selectors} caller={}",
                        self.tag_name(root),
                        self.nodes[root].parent,
                        self.descendants(root).take(5001).count(),
                        std::panic::Location::caller()
                    );
                }
            }
        }
        if deferred_invalidation_enabled() {
            let pending = &mut self.pending_style_invalidations;
            for &root in roots {
                *pending.roots.get_mut().entry(root).or_default() |= selectors;
            }
            pending.dirty.set(!pending.roots.get_mut().is_empty());
        } else {
            self.apply_style_invalidations(roots.iter().map(|&root| (root, selectors)), true);
        }
    }

    #[inline]
    pub(crate) fn flush_style_invalidations(&self) {
        if self.pending_style_invalidations.dirty.get() {
            self.flush_style_invalidations_slow();
        }
    }

    #[cold]
    fn flush_style_invalidations_slow(&self) {
        let pending = &self.pending_style_invalidations;
        if !pending.dirty.replace(false) {
            return;
        }
        // Prove a scoped sheet change local against the rebuilt index before
        // any cached style is read; otherwise restyle the whole document.
        let scoped = pending.scoped_sheets.borrow_mut().take();
        if let Some(scoped) = scoped
            && (self.style_cache.try_borrow_mut().is_err()
                || !scoped.kept_elsewhere(&self.style_index()))
        {
            if casc_diag_on() {
                eprintln!(
                    "DIAGINVALID adopted-sheets scopes={:?} reached other scopes",
                    scoped.scopes
                );
            }
            pending.roots.borrow_mut().insert(self.document(), true);
        }
        let mut roots = std::mem::take(&mut *pending.roots.borrow_mut());
        #[cfg(test)]
        pending.flushes.set(pending.flushes.get() + 1);
        self.apply_style_invalidations(roots.drain(), true);
        // Reuse bounded queue storage; no node owner or GC root is retained.
        *pending.roots.borrow_mut() = roots;
    }

    fn apply_style_invalidations(
        &self,
        roots: impl IntoIterator<Item = (NodeId, bool)>,
        descend: bool,
    ) {
        // Even an own-element selector/inline style can change inherited
        // computed values, custom properties, link context or font metrics.
        // Coalesce overlapping subjects before visiting descendants. In
        // particular `:has()` can return an ancestor AND its descendants;
        // repeatedly walking each subtree would make one mutation quadratic.
        let mut seen = FxHashMap::<NodeId, bool>::default();
        let mut pending: Vec<_> = roots.into_iter().collect();
        let roots: Vec<_> = pending.iter().map(|&(node, _)| node).collect();
        // Everything below a root may have a different computed style.
        self.paint_journal.note_all(&roots);
        let selectors = pending.iter().any(|&(_, selectors)| selectors);
        let mut affected = Vec::new();
        while let Some((node, selectors)) = pending.pop() {
            if self.nodes.get(node).is_none() {
                continue;
            }
            match seen.entry(node) {
                std::collections::hash_map::Entry::Vacant(entry) => {
                    entry.insert(selectors);
                    affected.push(node);
                }
                std::collections::hash_map::Entry::Occupied(mut entry) => {
                    if !selectors || *entry.get() {
                        continue;
                    }
                    // A selector-dirty descendant can overlap an inherited-
                    // value-only ancestor; propagate the stronger proof once.
                    *entry.get_mut() = true;
                }
            }
            if !descend {
                continue;
            }
            pending.extend(self.child_iter(node).map(|child| (child, selectors)));
            // CSS Shadow 1 #flattening: inherited values follow the flat
            // tree, which puts a host's shadow-tree children under the host
            // and a slot's assigned nodes (after flattening) under the slot.
            // The shadow root itself is included: values that propagate
            // along the composed tree (decorations) are cached on it too.
            if let Some(shadow) = self.shadow_root(node) {
                pending.push((shadow, selectors));
            }
            // A slot's flat-tree children are its assigned nodes; an assigned
            // slot is itself a flat-tree element and expands in turn. (Its
            // fallback children are its light children, already queued.)
            if self.tag_name(node) == Some("slot") {
                pending.extend(
                    self.slot_assigned_nodes(node)
                        .into_iter()
                        .map(|assigned| (assigned, selectors)),
                );
            }
        }
        #[cfg(test)]
        self.pending_style_invalidations
            .visited
            .set(self.pending_style_invalidations.visited.get() + affected.len());
        let mut resource_roots = self.svg_dirty_consumers(&affected, selectors);
        #[cfg(feature = "architecture-diagnostics")]
        super::architecture_diagnostics::invalidate(Some(affected.len()));
        if casc_diag_on() && affected.len() > 256 {
            eprintln!(
                "DIAGINVALID subtrees roots={} selectors={selectors} count={}",
                roots.len(),
                affected.len()
            );
        }
        if trace_large_invalidation() {
            static EVENTS: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(0);
            if EVENTS.fetch_add(1, std::sync::atomic::Ordering::Relaxed) < 512 {
                let detail = roots
                    .iter()
                    .take(8)
                    .filter_map(|&root| {
                        self.nodes.get(root).map(|node| {
                            (
                                root,
                                self.tag_name(root),
                                node.parent,
                                self.descendants(root).take(5001).count(),
                                self.attr(root, "class")
                                    .unwrap_or("")
                                    .chars()
                                    .take(128)
                                    .collect::<String>(),
                            )
                        })
                    })
                    .collect::<Vec<_>>();
                eprintln!(
                    "DIAGINVALID root-list roots={} affected={} detail={detail:?}",
                    roots.len(),
                    affected.len()
                );
            }
        }
        // Ownership is by node. Retirement visits only populated values;
        // neither the document nor the entire property registry is scanned.
        {
            let mut computed = self.computed_cache.borrow_mut();
            for &id in &affected {
                computed.1.remove_node(id);
            }
        }
        if affected
            .iter()
            .any(|&id| matches!(self.tag_name(id), Some("meta" | "base")))
        {
            self.layout_cache.borrow_mut().clear();
            self.box_tree_cache.borrow_mut().clear();
        }
        for id in affected {
            self.transitions.invalidate(id);
            self.animations.invalidate(id);
            if seen[&id] {
                self.selector_cache.borrow_mut().invalidate(id);
            }
            self.custom_prop_cache.borrow_mut().1.remove(&id);
            self.properties.invalidate(id);
            self.matched_cache.borrow_mut().invalidate(id);
            self.cascaded_cache.borrow_mut().invalidate(id);
            self.font_cache.borrow_mut().invalidate(id);
            self.font_units_cache.borrow_mut().invalidate(id);
            self.zoom_cache.borrow_mut().invalidate(id);
            self.decoration_cache.borrow_mut().invalidate(id);
            self.layout_cache.borrow_mut().invalidate(id);
            self.box_tree_cache.borrow_mut().invalidate(id);
        }
        resource_roots.extend_from_slice(&roots);
        self.invalidate_layout_paths(resource_roots);
    }

    /// HTML #radio-button-group and #reset-the-form-owner: moving a radio or
    /// form can change another radio's group. So can any element with an id,
    /// since it might become the first element found for a `form=` reference
    /// and shadow the form. Unknown references make this a conservative test.
    fn subtree_has_radio_group_member(&self, root: NodeId) -> bool {
        let mut stack = vec![root];
        while let Some(node) = stack.pop() {
            if self.attr(node, "id").is_some_and(|id| !id.is_empty()) {
                return true;
            }
            match self.tag_name(node) {
                Some("form") => return true,
                Some("input") if self.input_type(node) == "radio" => return true,
                _ => {}
            }
            self.push_composed_children(node, &mut stack);
        }
        false
    }

    /// HTML #radio-button-group and #reset-the-form-owner. Moving a form
    /// or radio can change a group. An ordinary ID can change the first
    /// element found for an explicit form reference in the same tree.
    fn structure_may_change_radio_groups(&self, parent: NodeId, changed: &[NodeId]) -> bool {
        const MAX_EDITED_NODES: usize = 128;
        const MAX_FORM_REFERENCES: usize = 64;
        if changed.is_empty() {
            return true;
        }
        let conservative = || {
            changed
                .iter()
                .any(|&node| !self.is_valid(node) || self.subtree_has_radio_group_member(node))
        };
        if changed.len() > MAX_EDITED_NODES
            || changed.iter().any(|&id| id == parent || !self.is_valid(id))
        {
            // In-place CharacterData mutations can use the parent as their
            // own witness. Keep the existing conservative subtree check.
            return conservative();
        }
        let mut targets = None;
        // Only the changed ordinary subtree can alter this tree's IDs and
        // radio membership. Nested shadow trees retain their own groups and
        // are handled by the tree operation's subtree invalidation.
        let elements = changed
            .iter()
            .flat_map(|&root| std::iter::once(root).chain(self.descendants(root)));
        for (index, node) in elements.enumerate() {
            if index == MAX_EDITED_NODES {
                // A large edit that already had a local proof keeps it.
                return conservative();
            }
            match self.tag_name(node) {
                Some("form") => return true,
                Some("input") if self.input_type(node) == "radio" => return true,
                _ => {}
            }
            if self.form_reference_inputs.is_empty() {
                continue;
            }
            let Some(id) = self.attr(node, "id").filter(|id| !id.is_empty()) else {
                continue;
            };
            if self.form_reference_inputs.len() > MAX_FORM_REFERENCES {
                return true;
            }
            let targets = targets.get_or_insert_with(|| {
                let view = self.style_view();
                let root = view.tree_root(parent);
                let scope = view.tree_scope(parent);
                self.form_reference_inputs
                    .iter()
                    .filter_map(|&input| {
                        let target = self.attr(input, "form").filter(|form| !form.is_empty())?;
                        (self.input_type(input) == "radio"
                            && view.tree_scope(input) == scope
                            && view.tree_root(input) == root)
                            .then_some(target)
                    })
                    .collect::<FxHashSet<_>>()
            });
            if targets.contains(id) {
                return true;
            }
        }
        false
    }

    /// DOM #find-slotables and CSS Shadow 1 #flattening, #slotted-pseudo: a
    /// child-list change can reassign slottables, which changes `::slotted()`
    /// matches and the flat-tree parent their inherited values come from.
    /// Only a shadow host's children are slottables, and only inserting or
    /// removing a `<slot>` changes which slot receives them. The changed
    /// subtrees themselves are restyled by the tree operation.
    fn child_list_may_reassign_slots(&self, parent: NodeId, changed: &[NodeId]) -> bool {
        if !self.shadow_style_dependencies(parent) {
            return false;
        }
        if self.shadow_root(parent).is_some() || changed.is_empty() {
            return true;
        }
        changed.iter().any(|&node| {
            self.nodes.get(node).is_some()
                && (self.tag_name(node) == Some("slot")
                    || self
                        .descendants(node)
                        .any(|descendant| self.tag_name(descendant) == Some("slot")))
        })
    }

    /// `changed` names the inserted/removed children (empty when unknown).
    pub(super) fn invalidate_structure(&mut self, parent: NodeId, changed: &[NodeId]) {
        self.invalidate_margin_trims(parent, changed, true);
        // A known child-list consisting only of text/comments cannot change
        // the element tree. Unknown changes and mixed lists stay conservative.
        let text_only = !changed.is_empty()
            && changed.iter().all(|&node| {
                self.nodes.get(node).is_some_and(|node| {
                    matches!(node.data, NodeData::Text(_) | NodeData::Comment(_))
                })
            });
        // HTML #contained-text-auto-directionality / Rendering #bidi-rendering:
        // even without a :dir() rule, adding or removing strong text may
        // change an automatic-direction ancestor's inherited direction.
        if text_only
            && changed.iter().any(|&node| {
                matches!(&self.nodes[node].data, NodeData::Text(text) | NodeData::CData(text) if text_node_directionality(text).is_some())
            })
        {
            self.invalidate_auto_direction_subtrees(parent);
        }
        // Detached construction uses the same dependency proof. Recursively
        // invalidating its entire growing root on each append would make a
        // fragment-building loop quadratic even without structural selectors.
        // Without a rule index there is no proof of independence, so slot
        // assignment need not be asked about.
        let local = self
            .proof_style_index()
            .filter(|_| !self.child_list_may_reassign_slots(parent, changed))
            .and_then(|index| {
                let dependencies = index.selector_dependencies.for_node(self, parent);
                (!dependencies.structure_global
                    // Selectors 4 #the-dir-pseudo / HTML directionality:
                    // only an automatic-direction ancestor can acquire a
                    // different direction when its descendants change.
                    && !(dependencies.text_direction
                        && self.text_may_change_direction(parent))
                    && !(dependencies.indeterminate
                        && self.structure_may_change_radio_groups(parent, changed))
                    && !(dependencies.text_placeholder
                        && self.tag_name(parent) == Some("textarea"))
                    && !(dependencies.form_state
                        && self.structure_may_change_validity(parent, changed)))
                .then(|| {
                    let (empty_siblings, restyle_children) =
                        dependencies.structure_impact(self, parent, changed);
                    let relational_root =
                        dependencies.relational_root(self, parent, changed, text_only);
                    (empty_siblings, restyle_children, relational_root)
                })
            });
        let Some((empty_siblings, restyle_children, relational_root)) = local else {
            // Selector matching never leaves a tree and a detached tree has
            // no rendered style: without a local proof, restyle the detached
            // tree alone (as `invalidate_attribute_selectors` does). Repeated
            // appends coalesce into one pending root until the next flush.
            if !self.is_dom_connected(parent) {
                let mut root = parent;
                while let Some(parent) = self.parent_composed(root) {
                    root = parent;
                }
                self.invalidate_style_subtree(root, true);
                return;
            }
            if casc_diag_on() {
                let index = self.style_cache.borrow();
                eprintln!(
                    "DIAGINVALID structure node={parent} tag={:?} id={:?} connected={} style_epoch={} index_epoch={:?} slots={} dependencies={:?}",
                    self.tag_name(parent),
                    self.attr(parent, "id"),
                    self.is_connected(parent),
                    self.style_epoch,
                    index.as_ref().map(|(epoch, _)| *epoch),
                    self.child_list_may_reassign_slots(parent, changed),
                    index.as_ref().map(|(epoch, index)| {
                        let dependencies = index.selector_dependencies.for_node(self, parent);
                        (
                            *epoch == self.style_epoch,
                            dependencies.structure_global,
                            dependencies
                                .relational
                                .iter()
                                .any(|d| d.may_affect(self, parent, true)),
                            dependencies.text_direction && self.text_may_change_direction(parent),
                        )
                    })
                );
            }
            self.selector_epoch = self.selector_epoch.wrapping_add(1);
            self.invalidate_all_style_values();
            return;
        };
        // Selectors 4 #relational: a possible :has() anchor above the change.
        if let Some(root) = relational_root {
            if trace_large_invalidation() {
                static EVENTS: std::sync::atomic::AtomicUsize =
                    std::sync::atomic::AtomicUsize::new(0);
                if EVENTS.fetch_add(1, std::sync::atomic::Ordering::Relaxed) < 4096 {
                    let kinds = changed
                        .iter()
                        .take(8)
                        .map(|&node| match self.nodes.get(node).map(|n| &n.data) {
                            Some(NodeData::Text(_)) => "text",
                            Some(NodeData::Comment(_)) => "comment",
                            _ => self.tag_name(node).unwrap_or("other"),
                        })
                        .collect::<Vec<_>>();
                    eprintln!(
                        "DIAGINVALID large-relational parent={parent} tag={:?} root={root} root_tag={:?} changed={kinds:?}",
                        self.tag_name(parent),
                        self.tag_name(root)
                    );
                }
            }
            self.invalidate_style_subtree(root, true);
        }
        // Insertions/removals change sibling ranks, adjacency, inherited
        // parentage and the parent's :empty state. A parent :empty followed
        // by a sibling combinator can also restyle its sibling forest.
        let root = if empty_siblings {
            self.nodes[parent].parent.unwrap_or(parent)
        } else {
            parent
        };
        if restyle_children
            || matches!(
                self.tag_name(parent),
                // Replacing a body's document-wide link-color hints can
                // also restyle links outside that body's subtree.
                Some("html" | "picture" | "select" | "optgroup" | "fieldset")
            )
        {
            self.invalidate_style_subtree(root, true);
        } else {
            // Without child-index, sibling, :empty or relational rules, old
            // siblings keep their selectors and inherited styles. The actual
            // inserted/removed subtree is invalidated by the tree operation.
            // This also holds for a form. HTML #reset-the-form-owner resolves
            // ownership from the current tree; inserting a measurement span
            // does not restyle its existing controls. State selectors with
            // association dependencies retain the global fallback above.
            // Only the parents' formatting structure/flow needs rebuilding.
            if matches!(self.tag_name(parent), Some("meta" | "base")) {
                self.layout_cache.get_mut().clear();
                self.box_tree_cache.get_mut().clear();
            }
            let mut roots = self.svg_dirty_consumers(&[parent], true);
            roots.push(parent);
            self.invalidate_layout_paths(roots);
        }
    }

    pub(super) fn touch_input_value(&mut self, node: NodeId) {
        self.pattern_verdicts.forget(node);
        // A dirty input value does not mutate its attribute or child list
        // (HTML #dom-input-value). Keep the state-dependent selector fallback,
        // but do not discard unrelated trees merely to reshape control text.
        let independent = !self.shadow_style_dependencies(node)
            && !self.text_may_change_direction(node)
            && self.proof_style_index().is_some_and(|index| {
                let dependencies = index.selector_dependencies.for_node(self, node);
                !dependencies.text_placeholder
                    // HTML #constraints: the value feeds the validity
                    // states of the control and of its form owner.
                    && !dependencies.form_state
            });
        if !independent {
            // Placeholder state must invalidate its selector subjects, even
            // when the value transition leaves the element tree unchanged.
            self.touch_attr(node, "value");
            return;
        }
        self.invalidate_layout_ancestors(node);
        self.mark_dom_revision_attributed();
        self.paint_journal.note(node);
        self.record_geometry_dirty(node, DirtyKind::Content);
    }

    /// Character data / replace-all of text children leaves the element tree
    /// intact. Selectors 4 :empty is relevant only when its truth value changes;
    /// directionality/state and shadow distribution keep the broad fallback.
    /// `character_data` identifies an existing Text node, whose slot assignment
    /// cannot change merely because its data changes (DOM #find-slotables).
    pub(super) fn touch_text(
        &mut self,
        parent: NodeId,
        empty_changed: bool,
        direction_changed: bool,
        character_data: Option<NodeId>,
    ) {
        // HTML Rendering #bidi-rendering: the `direction` of a `dir=auto`
        // or `bdi` ancestor follows its contained text's directionality.
        if direction_changed {
            self.invalidate_auto_direction_subtrees(parent);
        }
        let stable_character_data =
            character_data.is_some() && !empty_changed && !direction_changed;
        // A shadow host's Text children are slottables (DOM #find-slotables).
        let independent = (self.shadow_root(parent).is_none() || stable_character_data)
            && self.proof_style_index().is_some_and(|index| {
                let dependencies = index.selector_dependencies.for_node(self, parent);
                !(direction_changed
                    && dependencies.text_direction
                    && self.text_may_change_direction(parent))
                    && !(dependencies.text_placeholder && self.tag_name(parent) == Some("textarea"))
                    && !(dependencies.form_state && self.text_may_change_validity(parent))
                    && !(empty_changed && dependencies.empty)
            });
        if !independent {
            // Character data moves no elements; only the text node changed.
            self.touch_content(Some(parent), character_data.as_slice());
            return;
        }
        self.invalidate_margin_trims(parent, character_data.as_slice(), empty_changed);
        let mut roots = self.svg_dirty_consumers(&[parent], false);
        roots.push(character_data.unwrap_or(parent));
        self.invalidate_layout_paths(roots);
        // DOM #concept-cd-replace and CSS Cascade 5 #inheriting: the
        // same Text node keeps element, slot and raw attribute inputs.
        // Geometry still reshapes its text. Changed computed rows,
        // animation values and font generations retire inline records
        // through their existing cache paths.
        self.mark_dom_revision_keeping_slots_attributed(stable_character_data);
        self.paint_journal.note_self(parent);
        // CSS Lists 3 #inheriting-counters / Content 3 #quote-values:
        // counters and quote depth follow elements and generated content.
        // This text-only change preserves their tree order and styles, so
        // unrelated counter/quote subtrees retain their layout. A subsequent
        // container-query style change still expires layout through the query
        // update, and the selector-dependent cases above keep the fallback.
        self.record_local_geometry_dirty(parent, DirtyKind::Content);
    }

    /// Selectors 4 #the-dir-pseudo and HTML #contained-text-auto-directionality:
    /// text only affects directionality inside an automatic-direction subtree.
    /// Explicit ltr/rtl and excluded descendants stop the upward dependency.
    /// A slotted subtree can contribute both to an auto slot in the flat tree
    /// and to an auto ancestor in its light tree, so check both paths.
    fn text_may_change_direction(&self, parent: NodeId) -> bool {
        let (flat, light) = self.auto_direction_roots(parent);
        flat.is_some() || light.is_some() || self.text_may_cross_assigned_slot(parent)
    }

    fn invalidate_auto_direction_subtrees(&mut self, parent: NodeId) {
        // Nested slot assignments can feed several auto slots and light-tree
        // auto ancestors, not just the nearest root on either path. Retain a
        // conservative fallback for that case until all slot edges are traced.
        if self.text_may_cross_assigned_slot(parent) {
            if self.is_dom_connected(parent) {
                self.invalidate_all_style_values();
            } else {
                self.invalidate_detached_tree(parent);
            }
            return;
        }
        let (flat, light) = self.auto_direction_roots(parent);
        if let Some(root) = flat {
            self.invalidate_style_subtree(root, false);
        }
        if let Some(root) = light.filter(|root| Some(*root) != flat) {
            self.invalidate_style_subtree(root, false);
        }
    }

    fn text_may_cross_assigned_slot(&self, parent: NodeId) -> bool {
        if self.shadow_roots.is_empty() {
            return false;
        }
        let mut current = Some(parent);
        while let Some(node) = current {
            if self.assigned_slot(node).is_some() {
                return true;
            }
            current = self.nodes[node].parent;
        }
        false
    }

    fn auto_direction_roots(&self, parent: NodeId) -> (Option<NodeId>, Option<NodeId>) {
        let flat = self.auto_direction_root(parent);
        let light = if self.shadow_roots.is_empty() {
            flat
        } else {
            self.auto_direction_root_on_path(parent, false)
        };
        (flat, light)
    }

    /// The nearest automatic-direction root on the flat tree path.
    pub(super) fn auto_direction_root(&self, parent: NodeId) -> Option<NodeId> {
        self.auto_direction_root_on_path(parent, true)
    }

    fn auto_direction_root_on_path(&self, parent: NodeId, flat: bool) -> Option<NodeId> {
        let mut current = Some(parent);
        while let Some(node) = current {
            if self.is_html_element(node) {
                match self.attr(node, "dir") {
                    Some(value) if value.eq_ignore_ascii_case("auto") => return Some(node),
                    Some(value)
                        if value.eq_ignore_ascii_case("ltr")
                            || value.eq_ignore_ascii_case("rtl") =>
                    {
                        return None;
                    }
                    _ => {}
                }
                match self.tag_name(node) {
                    Some("bdi") => return Some(node),
                    Some("script" | "style" | "textarea") => return None,
                    _ => {}
                }
            }
            current = if flat {
                self.style_parent(node)
            } else {
                // A Document is a selector/directionality boundary even when
                // its presentation arena has an embedding frame parent.
                self.parent_composed(node)
                    .filter(|&node| !matches!(self.nodes[node].data, NodeData::Document))
            };
        }
        None
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn deferred_styles_coalesce_writes_and_keep_live_inherited_reads() {
        let mut dom = Dom::parse_document(&format!(
            "<style>#root {{color:red}} #stable {{color:blue}}</style><body><div id=root>{}</div><aside id=stable>other</aside>",
            "<span>text</span>".repeat(200)
        ));
        let root = dom.get_by_id("root").unwrap();
        let stable = dom.get_by_id("stable").unwrap();
        let leaf = dom.child_iter(root).next().unwrap();
        assert_eq!(
            dom.computed_value_resolved(leaf, "color").as_deref(),
            Some("red")
        );
        let retained = dom.cascaded_maps(stable);
        let before = dom.pending_style_invalidations.flushes.get();
        let visited = dom.pending_style_invalidations.visited.get();
        for n in 0..100 {
            dom.set_attr(root, "style", &format!("color:green;width:{n}px"));
        }
        if deferred_invalidation_enabled() {
            assert_eq!(dom.pending_style_invalidations.flushes.get(), before);
            assert_eq!(dom.pending_style_invalidations.visited.get(), visited);
        }
        assert_eq!(
            dom.computed_value_resolved(root, "width").as_deref(),
            Some("99px")
        );
        assert_eq!(
            dom.computed_value_resolved(leaf, "color").as_deref(),
            Some("green")
        );
        if deferred_invalidation_enabled() {
            assert_eq!(dom.pending_style_invalidations.flushes.get(), before + 1);
            assert!(dom.pending_style_invalidations.visited.get() - visited <= 401);
        }
        assert!(std::rc::Rc::ptr_eq(&retained, &dom.cascaded_maps(stable)));
        dom.set_attr(root, "style", "color:purple");
        assert_eq!(
            dom.computed_value_resolved(leaf, "color").as_deref(),
            Some("purple")
        );
        assert_style_values_match_cold(&mut dom);
    }

    #[test]
    fn deferred_styles_replace_all_preserves_departing_subtree_invalidation() {
        let mut dom = Dom::parse_document(
            "<style>#parent article span{height:41px}</style><div id=parent><article id=old><span id=leaf>kept identity</span></article></div>",
        );
        let parent = dom.get_by_id("parent").unwrap();
        let old = dom.get_by_id("old").unwrap();
        let leaf = dom.get_by_id("leaf").unwrap();
        assert_eq!(
            dom.computed_value_resolved(leaf, "height").as_deref(),
            Some("41px")
        );
        dom.replace_all_children(parent, Vec::new());
        assert_eq!(dom.nodes[old].parent, None);
        assert_eq!(dom.nodes[leaf].parent, Some(old));
        assert_ne!(
            dom.computed_value_resolved(leaf, "height").as_deref(),
            Some("41px")
        );
        assert_matches_full_scan(&dom);
        assert_style_values_match_cold(&mut dom);
    }

    #[test]
    fn textarea_auto_direction_handles_neutral_empty_and_rtl_replacements() {
        // HTML #auto-directionality uses a textarea's value. Neutral nonempty
        // values are ltr, and a null result for an empty value resolves to
        // ltr as well, even with an rtl parent. Strong rtl still changes it.
        let mut dom = Dom::parse_document(
            "<!doctype html><html dir=rtl><head><style>\
             textarea:dir(ltr) + span{color:green}\
             textarea:dir(rtl) + span{color:red}</style></head><body>\
             <textarea id=editor dir=auto> </textarea><span id=stable>123</span></body></html>",
        );
        let editor = dom.get_by_id("editor").unwrap();
        let stable = dom.get_by_id("stable").unwrap();
        assert!(dom.is_element_empty(editor));
        assert_eq!(dom.textarea_api_value(editor), " ");
        assert_eq!(
            dom.computed_value_resolved(stable, "color").as_deref(),
            Some("green")
        );
        dom.set_text(editor, "");
        assert!(dom.is_element_empty(editor));
        assert_eq!(dom.textarea_api_value(editor), "");
        assert_eq!(
            dom.computed_value_resolved(stable, "color").as_deref(),
            Some("green")
        );
        dom.set_text(editor, "אבג");
        assert_eq!(
            dom.computed_value_resolved(stable, "color").as_deref(),
            Some("red")
        );
        let retained = dom.cascaded_maps(stable);
        dom.set_text(editor, "אב xyz");
        assert!(std::rc::Rc::ptr_eq(&retained, &dom.cascaded_maps(stable)));
        assert_eq!(dom.computed_value(stable, "color").as_deref(), Some("red"));
        assert_matches_full_scan(&dom);
        assert_style_values_match_cold(&mut dom);
    }

    #[test]
    fn deferred_styles_follow_moves_and_overlapping_selector_and_inheritance_changes() {
        let mut dom = Dom::parse_document(
            "<style>#left{--c:red} #right{--c:blue} span{color:var(--c)} .flag{font-size:30px} span:nth-child(2){height:9px}</style><body><div id=left><span id=a>A</span><span id=b>B</span></div><div id=right><span id=c>C</span></div></body>",
        );
        let left = dom.get_by_id("left").unwrap();
        let right = dom.get_by_id("right").unwrap();
        let a = dom.get_by_id("a").unwrap();
        let b = dom.get_by_id("b").unwrap();
        let c = dom.get_by_id("c").unwrap();
        assert_eq!(
            dom.computed_value_resolved(a, "color").as_deref(),
            Some("red")
        );
        assert_eq!(
            dom.computed_value_resolved(b, "height").as_deref(),
            Some("9px")
        );
        dom.set_attr(left, "style", "--c:green");
        dom.set_attr(a, "class", "flag");
        dom.append(right, a);
        dom.append(left, c);
        assert_eq!(
            dom.computed_value_resolved(a, "color").as_deref(),
            Some("blue")
        );
        assert_eq!(
            dom.computed_value_resolved(c, "color").as_deref(),
            Some("green")
        );
        assert_eq!(
            dom.computed_value_resolved(a, "font-size").as_deref(),
            Some("30px")
        );
        assert_eq!(
            dom.computed_value_resolved(c, "height").as_deref(),
            Some("9px")
        );
        assert_ne!(
            dom.computed_value_resolved(b, "height").as_deref(),
            Some("9px")
        );
        assert_style_values_match_cold(&mut dom);
    }

    fn assert_style_values_match_cold(dom: &mut Dom) {
        let properties = [
            "color",
            "font-size",
            "width",
            "height",
            "line-height",
            "text-decoration",
            "padding-left",
            "display",
        ];
        let values = |dom: &Dom| {
            dom.live_ids()
                .filter(|&id| dom.tag_name(id).is_some())
                .map(|id| {
                    (
                        id,
                        properties
                            .iter()
                            .map(|prop| dom.computed_value_resolved(id, prop))
                            .collect::<Vec<_>>(),
                        dom.font_px(id),
                        dom.text_decoration(id),
                    )
                })
                .collect::<Vec<_>>()
        };
        let warm = values(dom);
        dom.mark();
        let cold = values(dom);
        if warm != cold {
            for (w, c) in warm.iter().zip(&cold) {
                if w != c {
                    eprintln!(
                        "DIFF {:?} parent={:?} flat={:?}\n  warm {w:?}\n  cold {c:?}",
                        dom.tag_name(w.0),
                        dom.nodes[w.0].parent,
                        dom.parent_flat(w.0)
                    );
                }
            }
        }
        assert_eq!(warm, cold, "local invalidation differs from full recascade");
    }

    #[test]
    fn declaration_value_edits_keep_document_rule_metadata_and_use_current_values() {
        let rules = |selector: &str, width, cursor, initial, fade| {
            format!(
                r#"
                @layer lower, upper;
                @layer lower {{ #card {{ width: 8px }} }}
                @layer upper {{
                    {selector}:has(> [data-active]) {{ width: {width}px; cursor: {cursor} }}
                }}
                @scope (.zone) to (.limit) {{
                    @property --measure {{ syntax: "<length>"; inherits: false; initial-value: {initial}px; }}
                }}
                @keyframes fade {{ to {{ opacity: {fade} }} }}
            "#
            )
        };
        let mut dom = Dom::parse_document(&format!(
            r#"<!doctype html><style id=sheet>{}</style>
                <div id=card class="escape:card"><i id=child data-active></i></div>"#,
            rules(r".escape\:card", 21, "pointer", 14, 0.4),
        ));
        let card = dom.get_by_id("card").unwrap();
        let child = dom.get_by_id("child").unwrap();
        let sheet = dom.get_by_id("sheet").unwrap();
        let dependencies =
            dom.style_index().selector_dependencies.documents[&dom.document()].clone();
        assert_eq!(dom.computed_value(card, "width").as_deref(), Some("21px"));
        assert_eq!(
            dom.computed_value(card, "--measure").as_deref(),
            Some("14px")
        );
        assert_eq!(
            dom.computed_value(card, "cursor").as_deref(),
            Some("pointer")
        );

        dom.set_text(sheet, &rules(r".escape\3A card", 39, "crosshair", 18, 0.7));
        let revised = dom.style_index();
        assert!(std::sync::Arc::ptr_eq(
            &dependencies,
            &revised.selector_dependencies.documents[&dom.document()]
        ));
        assert_eq!(
            revised.keyframes["fade"].properties["opacity"][0]
                .value
                .parse::<f64>(),
            Ok(0.7)
        );
        drop(revised);
        assert_eq!(dom.computed_value(card, "width").as_deref(), Some("39px"));
        assert_eq!(
            dom.computed_value(card, "--measure").as_deref(),
            Some("18px")
        );
        assert_eq!(
            dom.computed_value(card, "cursor").as_deref(),
            Some("crosshair")
        );

        dom.remove_attr(child, "data-active");
        assert_eq!(dom.computed_value(card, "width").as_deref(), Some("8px"));
        dom.set_attr(child, "data-active", "");
        assert_eq!(dom.computed_value(card, "width").as_deref(), Some("39px"));
    }

    #[test]
    fn declaration_edits_rebuild_document_rules_with_a_nested_host() {
        let mut dom = Dom::parse_document(
            r#"<!doctype html><style id=sheet>
                :is(.outside, :host(.on)) > .leaf { width:10px }
                </style><div class=outside><span id=leaf class=leaf></span></div>"#,
        );
        let sheet = dom.get_by_id("sheet").unwrap();
        let leaf = dom.get_by_id("leaf").unwrap();
        let document = dom.document();
        let before = dom.style_index().selector_dependencies.documents[&document].clone();
        assert_eq!(dom.computed_value(leaf, "width").as_deref(), Some("10px"));
        dom.set_text(sheet, ":is(.outside, :host(.on)) > .leaf { width:25px }");
        let revised = dom.style_index();
        assert!(!std::sync::Arc::ptr_eq(
            &before,
            &revised.selector_dependencies.documents[&document]
        ));
        assert_eq!(dom.computed_value(leaf, "width").as_deref(), Some("25px"));
    }

    #[test]
    fn reused_rule_indexes_account_for_the_new_declarations() {
        let mut dom = Dom::parse_document(
            "<style id=sheet>.tile { --test-value: small }</style><div class=tile></div>",
        );
        let sheet = dom.get_by_id("sheet").unwrap();
        let document = dom.document();
        let index = dom.style_index();
        let before = index.selector_dependencies.documents[&document].clone();
        let small = index.retained_memory().0;
        drop(index);
        dom.set_text(
            sheet,
            &format!(".tile {{ --test-value: {} }}", "a".repeat(8192)),
        );
        let revised = dom.style_index();
        assert!(std::sync::Arc::ptr_eq(
            &before,
            &revised.selector_dependencies.documents[&document]
        ));
        assert!(revised.retained_memory().0 > small + 4096);
    }

    #[test]
    fn rule_metadata_is_rebuilt_when_flags_conditions_or_order_change() {
        let mut dom = Dom::parse_document(
            r#"<!doctype html><style id=first>.a { width:12px }</style>
                <style id=second>.b { width:20px; cursor:pointer; content-visibility:visible }</style>
                <div id=box class="a b">Test</div>"#,
        );
        let box_id = dom.get_by_id("box").unwrap();
        let first = dom.get_by_id("first").unwrap();
        let second = dom.get_by_id("second").unwrap();
        let head = dom.nodes[first].parent.unwrap();
        let document = dom.document();
        assert_eq!(dom.computed_value(box_id, "width").as_deref(), Some("20px"));
        let dependencies = dom.style_index().selector_dependencies.documents[&document].clone();
        dom.append(head, first);
        let reordered = dom.style_index();
        assert!(!std::sync::Arc::ptr_eq(
            &dependencies,
            &reordered.selector_dependencies.documents[&document]
        ));
        drop(reordered);
        assert_eq!(dom.computed_value(box_id, "width").as_deref(), Some("12px"));

        for (css, flags) in [
            (
                ".b { width:20px; cursor:pointer; content-visibility:auto }",
                [true, false, false, false],
            ),
            (
                ".b { width:10cqw; cursor:pointer; content-visibility:auto }",
                [true, true, false, false],
            ),
            (
                ".b { width:revert-layer; cursor:pointer; content-visibility:auto }",
                [true, false, true, false],
            ),
            (
                "@container (width > 50px) { .b { width:20px; cursor:pointer; content-visibility:visible } }",
                [false, false, false, true],
            ),
            (
                "@container (width > 50px) { .b { width:25px; cursor:pointer; content-visibility:visible } }",
                [false, false, false, true],
            ),
            (".b { width:20px }", [false, false, false, false]),
            (
                ".b { width:20px } @keyframes tick { to { content-visibility:hidden } }",
                [true, false, false, false],
            ),
        ] {
            let before = dom.style_index().selector_dependencies.documents[&document].clone();
            dom.set_text(second, css);
            let current = dom.style_index();
            assert!(
                !std::sync::Arc::ptr_eq(
                    &before,
                    &current.selector_dependencies.documents[&document]
                ),
                "{css}"
            );
            assert_eq!(
                [
                    current.has_auto_content_visibility,
                    current.has_container_units,
                    current.has_revert_layer,
                    current.has_container_queries,
                ],
                flags,
                "{css}"
            );
            assert_eq!(
                current.cursor_buckets[&document].is_empty(),
                !css.contains("cursor")
            );
        }
    }

    #[test]
    fn document_value_reuse_keeps_shadow_host_routes_and_shadow_edits_refresh_them() {
        let mut dom = Dom::parse_document(
            r#"<!doctype html><style id=sheet>#outside { width:5px }</style>
                <div id=outside></div><div id=host><b id=slotted>Text</b></div>"#,
        );
        let host = dom.get_by_id("host").unwrap();
        let outside = dom.get_by_id("outside").unwrap();
        let slotted = dom.get_by_id("slotted").unwrap();
        let sheet = dom.get_by_id("sheet").unwrap();
        let root = dom.attach_shadow(host);
        let shadow_sheet = dom.create_element("style");
        let slot = dom.create_element("slot");
        let leaf = dom.create_element("span");
        let source = |width| {
            format!(":host(.on) span {{ width:{width}px }} :host(.on) ::slotted(b) {{ color:red }}")
        };
        dom.set_text(shadow_sheet, &source(19));
        dom.append(root, shadow_sheet);
        dom.append(root, leaf);
        dom.append(root, slot);
        let dependencies =
            |dom: &Dom| dom.style_index().selector_dependencies.documents[&dom.document()].clone();
        let before = dependencies(&dom);
        assert_eq!(dom.computed_value(outside, "width").as_deref(), Some("5px"));
        assert_ne!(dom.computed_value(leaf, "width").as_deref(), Some("19px"));
        dom.set_text(sheet, "#outside { width:10px }");
        assert!(std::sync::Arc::ptr_eq(&before, &dependencies(&dom)));
        assert_eq!(
            dom.computed_value(outside, "width").as_deref(),
            Some("10px")
        );
        dom.set_attr(host, "class", "on");
        assert_eq!(dom.computed_value(leaf, "width").as_deref(), Some("19px"));
        assert_eq!(dom.computed_value(slotted, "color").as_deref(), Some("red"));

        dom.set_text(shadow_sheet, &source(23));
        assert!(!std::sync::Arc::ptr_eq(&before, &dependencies(&dom)));
        assert_eq!(dom.computed_value(leaf, "width").as_deref(), Some("23px"));
        dom.remove_attr(host, "class");
        assert_ne!(dom.computed_value(leaf, "width").as_deref(), Some("23px"));
        assert_ne!(dom.computed_value(slotted, "color").as_deref(), Some("red"));
    }

    #[test]
    fn detached_construction_preserves_independent_cached_styles() {
        let mut dom = Dom::parse_document(
            "<style>.wide {font-size:30px} span {color:green}</style><body>live</body>",
        );
        let root = dom.create_element("div");
        let stable = dom.create_element("span");
        let changing = dom.create_element("section");
        dom.append(root, stable);
        dom.append(root, changing);
        let before = dom.cascaded_maps(stable);
        for _ in 0..100 {
            let child = dom.create_element("span");
            dom.set_text(child, "new");
            dom.append(changing, child);
            dom.set_attr(child, "class", "wide");
        }
        assert!(std::rc::Rc::ptr_eq(&before, &dom.cascaded_maps(stable)));
        assert_style_values_match_cold(&mut dom);
    }

    #[test]
    fn detached_sheets_and_structure_leave_the_live_styles_and_index_current() {
        // HTML #update-a-style-block creates a style element's sheet only
        // while it is connected, so a detached tree's sheet and child-list
        // churn neither stale the parsed index nor expire live styles; the
        // insertion applies the sheet. Adopted sheets of a detached shadow
        // root likewise apply when its host is inserted (CSSOM
        // #dom-documentorshadowroot-adoptedstylesheets).
        let mut dom = Dom::parse_document(
            "<style>p:first-child{width:5px}</style><div id=live><p id=p>x</p></div>",
        );
        let (live, p) = (dom.get_by_id("live").unwrap(), dom.get_by_id("p").unwrap());
        assert_eq!(dom.computed_value(p, "width").as_deref(), Some("5px"));
        let stable = dom.cascaded_maps(p);
        let (values, sheets) = (dom.style_value_epoch, dom.style_epoch);
        let tree = dom.create_element("section");
        let style = dom.create_element("style");
        let css = dom.create_text("#p{height:7px} .late{color:rgb(1, 2, 3)}");
        dom.append(style, css);
        dom.append(tree, style);
        for _ in 0..20 {
            let child = dom.create_element("em");
            dom.set_attr(child, "class", "late");
            dom.append(tree, child);
        }
        let host = dom.create_element("x-host");
        let root = dom.attach_shadow(host);
        let inner = dom.create_element("b");
        dom.append(root, inner);
        dom.set_adopted_styles(root, "b{font-size:23px}");
        dom.append(tree, host);
        assert_eq!(dom.style_epoch, sheets, "a detached sheet staled the index");
        assert_eq!(
            dom.style_value_epoch, values,
            "detached churn expired every style"
        );
        assert!(std::rc::Rc::ptr_eq(&stable, &dom.cascaded_maps(p)));
        dom.append(live, tree);
        assert_ne!(dom.style_epoch, sheets);
        assert_eq!(dom.computed_value(p, "height").as_deref(), Some("7px"));
        assert_eq!(dom.font_px(inner), 23.);
        // A host whose only sheets are its shadow root's adopted ones.
        let lone = dom.create_element("x-host");
        let lone_root = dom.attach_shadow(lone);
        let lone_inner = dom.create_element("i");
        dom.append(lone_root, lone_inner);
        dom.set_adopted_styles(lone_root, "i{font-size:29px}");
        dom.append(live, lone);
        assert_eq!(dom.font_px(lone_inner), 29.);
        assert_style_values_match_cold(&mut dom);
    }

    #[test]
    fn links_without_the_stylesheet_keyword_leave_the_sheet_set_alone() {
        // HTML link type "stylesheet": only that keyword's external resource
        // contributes to styling. A bundler inserts a modulepreload link for
        // each dynamic import; neither it nor its removal may stale the index
        // or expire live styles.
        let mut dom = Dom::parse_document(
            "<head id=h><style>p{width:5px}</style></head><body><p id=p>x</p></body>",
        );
        let (head, p) = (dom.get_by_id("h").unwrap(), dom.get_by_id("p").unwrap());
        assert_eq!(dom.computed_value(p, "width").as_deref(), Some("5px"));
        let stable = dom.cascaded_maps(p);
        let (values, sheets) = (dom.style_value_epoch, dom.style_epoch);
        let mut hints = Vec::new();
        for rel in [
            "modulepreload",
            "preload",
            "icon",
            "PreConnect dns-prefetch",
        ] {
            let link = dom.create_element("link");
            dom.set_attr(link, "rel", rel);
            dom.set_attr(link, "href", "/chunk.js");
            dom.append(head, link);
            hints.push(link);
        }
        dom.detach(hints[1]);
        assert_eq!(dom.style_epoch, sheets, "a resource hint staled the index");
        assert_eq!(
            dom.style_value_epoch, values,
            "a resource hint expired styles"
        );
        assert!(std::rc::Rc::ptr_eq(&stable, &dom.cascaded_maps(p)));
        // HTML #rel-stylesheet creates a sheet on successful processing.
        // CSSOM includes an associated alternate sheet in the sheet list.
        let alternate = dom.create_element("link");
        dom.set_attr(alternate, "rel", "alternate STYLESHEET");
        dom.set_attr(alternate, "href", "/alternate.css");
        dom.set_attr(alternate, "title", "Fixture alternate");
        dom.append(head, alternate);
        assert_eq!(dom.style_epoch, sheets);
        assert_eq!(dom.cssom_sheet_version(alternate), None);
        dom.attach_sheet_to_link(
            alternate,
            crate::http::PageSheet::link("/alternate.css", "p{width:9px}"),
            vec![],
        );
        assert_ne!(dom.style_epoch, sheets);
        assert!(dom.cssom_sheet_version(alternate).is_some());
        dom.computed_value(p, "width");
        let sheets = dom.style_epoch;
        dom.set_attr(hints[0], "rel", "stylesheet");
        assert_ne!(dom.style_epoch, sheets);
        assert_style_values_match_cold(&mut dom);
    }

    #[test]
    fn form_measurement_children_preserve_independent_control_styles() {
        let mut dom = Dom::parse_document(
            "<style>form {font-size:18px} input {color:purple} input:disabled {color:gray}</style>\
             <form id=entry><input id=editor value=hello><fieldset disabled><input id=disabled></fieldset></form>\
             <form id=other></form><input id=external form=entry>",
        );
        assert_style_values_match_cold(&mut dom);
        let entry = dom.get_by_id("entry").unwrap();
        let editor = dom.get_by_id("editor").unwrap();
        let external = dom.get_by_id("external").unwrap();
        let probe = dom.create_element("span");
        dom.set_text(probe, "measurement");
        for append in [true, false] {
            let retained = dom.cascaded_maps(editor);
            if append {
                dom.append(entry, probe);
            } else {
                dom.detach(probe);
            }
            assert!(std::rc::Rc::ptr_eq(&retained, &dom.cascaded_maps(editor)));
            assert_eq!(dom.form_owner(editor), Some(entry));
            assert_eq!(dom.form_owner(external), Some(entry));
            assert_style_values_match_cold(&mut dom);
        }
        let other = dom.get_by_id("other").unwrap();
        dom.append(other, editor);
        assert_eq!(dom.form_owner(editor), Some(other));
        assert_eq!(dom.form_owner(external), Some(entry));
        assert_style_values_match_cold(&mut dom);

        // Positional/relational dependencies and inherited form styles still
        // follow the changed child list (Selectors 4 §§4.5, 14.2, 14.3).
        let mut dom = Dom::parse_document(
            "<style>form:empty {color:red} form:has(> span) {font-size:27px}\
             form > input:last-child {padding-left:9px} form:has(input:required) {color:blue}</style>\
             <form id=entry><input required></form><form id=other></form>",
        );
        assert_style_values_match_cold(&mut dom);
        let entry = dom.get_by_id("entry").unwrap();
        let other = dom.get_by_id("other").unwrap();
        let probe = dom.create_element("span");
        for parent in [entry, other] {
            dom.append(parent, probe);
            assert_style_values_match_cold(&mut dom);
            dom.detach(probe);
            assert_style_values_match_cold(&mut dom);
        }
    }

    #[test]
    fn structural_rules_only_invalidate_their_possible_parents() {
        let mut dom = Dom::parse_document(
            r#"<style>
            .menu > li:first-child {color:red}
            .menu > li:not(:last-child) span {font-size:23px}
            .menu > li:nth-child(2) + li {padding-left:7px}
            #empty:not(:empty) + p {color:blue}
            .cards > :is(article:first-child, article:last-child) {height:40px}
        </style><header id=header><ul class=menu id=menu><li id=first><span>A</span></li>
        <li id=second><span>B</span></li><li>C</li></ul><svg width=16 height=16><circle r=7/></svg>
        </header><div id=empty></div><p>following</p><section class=cards><article>card</article></section>"#,
        );
        assert_style_values_match_cold(&mut dom);
        let header = dom.get_by_id("header").unwrap();
        let menu = dom.get_by_id("menu").unwrap();
        let first = dom.get_by_id("first").unwrap();
        let second = dom.get_by_id("second").unwrap();
        let probe = dom.create_element("span");
        dom.set_text(probe, "measurement");
        for append in [true, false] {
            let retained = dom.cascaded_maps(first);
            if append {
                dom.append(header, probe);
            } else {
                dom.detach(probe);
            }
            assert!(
                std::rc::Rc::ptr_eq(&retained, &dom.cascaded_maps(first)),
                "inserting under the header does not change its nested list's ranks"
            );
            assert_style_values_match_cold(&mut dom);
        }
        for step in 0..5 {
            match step {
                0 => dom.insert_before(menu, second, Some(first)),
                1 => dom.detach(second),
                2 => dom.append(menu, second),
                3 => dom.append(dom.get_by_id("empty").unwrap(), probe),
                _ => dom.detach(probe),
            }
            assert_style_values_match_cold(&mut dom);
        }
    }

    #[test]
    fn nonempty_parent_keeps_sibling_styles_across_a_known_child_edit() {
        let mut dom = Dom::parse_document(
            "<!doctype html><style>
             .dependent:is(:where(.peer):empty ~ :where(.dependent)){display:none}
             .peer > :last-child{padding-left:7px}
             </style><div><section id=peer class=peer><span id=existing>one</span></section>
             <main id=dependent class=dependent>following sibling</main></div>",
        );
        let peer = dom.get_by_id("peer").unwrap();
        let existing = dom.get_by_id("existing").unwrap();
        let dependent = dom.get_by_id("dependent").unwrap();
        let probe = dom.create_element("span");
        let padding = |dom: &Dom, id| dom.computed_value_resolved(id, "padding-left");
        let display = |dom: &Dom| dom.computed_value_resolved(dependent, "display");
        let index = dom.style_index();
        let dependencies = index.selector_dependencies.for_node(&dom, peer);
        assert_eq!(dependencies.structure_impact(&dom, peer, &[]), (true, true));
        assert_eq!(
            dependencies.structure_impact(&dom, peer, &[peer]),
            (true, true)
        );
        assert_eq!(padding(&dom, existing).as_deref(), Some("7px"));
        assert_eq!(display(&dom).as_deref(), Some("block"));
        let untouched = dom.cascaded_maps(dependent);

        dom.append(peer, probe);
        assert!(std::rc::Rc::ptr_eq(
            &untouched,
            &dom.cascaded_maps(dependent)
        ));
        assert_ne!(padding(&dom, existing).as_deref(), Some("7px"));
        assert_eq!(padding(&dom, probe).as_deref(), Some("7px"));

        dom.detach(probe);
        assert!(std::rc::Rc::ptr_eq(
            &untouched,
            &dom.cascaded_maps(dependent)
        ));
        assert_eq!(padding(&dom, existing).as_deref(), Some("7px"));

        // Removing the last element still changes the matching sibling, as
        // does inserting the first element after the parent became empty.
        dom.detach(existing);
        assert_eq!(display(&dom).as_deref(), Some("none"));
        assert_style_values_match_cold(&mut dom);
        dom.append(peer, probe);
        assert_eq!(display(&dom).as_deref(), Some("block"));
        assert_style_values_match_cold(&mut dom);
    }

    #[test]
    fn structural_dependency_guards_cover_new_adjacency_and_logical_ancestors() {
        let mut dom = Dom::parse_document(
            r#"<style>
            #order .start + .target span {color:red}
            #order .start ~ .target:not(:last-child) {font-size:25px}
            .target:not(.start + .target) span {padding-left:9px}
            section:not(.outer > :first-child) p {height:35px}
            .outer > :is(:first-child, :last-child) p {color:green}
            #empty:empty ~ section p {width:90px}
        </style><div class=outer><div id=empty></div><section id=order>
        <i class=start id=start></i><b id=gap></b><div class=target id=target><span>T</span><p>P</p></div>
        <footer id=tail></footer></section><section><p>other</p></section></div>"#,
        );
        assert_style_values_match_cold(&mut dom);
        let order = dom.get_by_id("order").unwrap();
        let gap = dom.get_by_id("gap").unwrap();
        let target = dom.get_by_id("target").unwrap();
        let empty = dom.get_by_id("empty").unwrap();
        for step in 0..6 {
            match step {
                0 => dom.detach(gap), // the formerly non-adjacent pair now matches
                1 => dom.insert_before(order, gap, Some(target)),
                2 => dom.detach(dom.get_by_id("tail").unwrap()),
                3 => dom.append(empty, gap), // :empty affects following sibling forests
                4 => dom.detach(dom.get_by_id("start").unwrap()),
                _ => dom.detach(empty), // logical ancestor ranks change
            }
            assert_style_values_match_cold(&mut dom);
        }
    }

    #[test]
    fn detached_shadow_probe_does_not_invalidate_an_unrelated_measurement_tree() {
        let mut dom = Dom::parse_document(
            "<html dir=ltr><style>div:dir(rtl){color:red}</style><body id=body><main id=stable>live</main></body>",
        );
        let probe = dom.create_element("probe-host");
        dom.attach_shadow(probe);
        let stable = dom.get_by_id("stable").unwrap();
        let before = dom.cascaded_maps(stable);
        let measure = dom.create_element("span");
        dom.set_attr(measure, "style", "position:absolute;white-space:pre");
        dom.set_text(measure, "typed characters");
        assert!(std::rc::Rc::ptr_eq(&before, &dom.cascaded_maps(stable)));
        let body = dom.get_by_id("body").unwrap();
        dom.append(body, measure);
        dom.detach(measure);
        assert_style_values_match_cold(&mut dom);
    }

    #[test]
    fn document_dependencies_do_not_restyle_unrelated_frame_construction() {
        // DOM #concept-document-tree; Selectors 4 #match-against-tree;
        // CSS Cascade 5 #filtering. An arena presentation edge from a child
        // Document to its iframe is not a CSS selector/inheritance edge.
        let mut dom = Dom::parse_document(
            "<style>:lang(fr){color:red} #outer{color:green}</style>\
             <body><main id=outer>outer</main><iframe id=frame></iframe></body>",
        );
        let frame = dom.get_by_id("frame").unwrap();
        dom.install_frame_document(
            frame,
            "<style>#stable{color:blue}</style><body><main id=stable>stable</main>\
             <section id=changing></section></body>",
            "https://frame.test/",
        )
        .unwrap();
        let find = |name| {
            dom.descendants(frame)
                .find(|&id| dom.attr(id, "id") == Some(name))
                .unwrap()
        };
        let (stable, changing) = (find("stable"), find("changing"));
        let outer = dom.get_by_id("outer").unwrap();
        let child = dom.create_element("span");
        dom.set_text(child, "new");
        for append in [true, false, true] {
            let retained_outer = dom.cascaded_maps(outer);
            let retained_child = dom.cascaded_maps(stable);
            if append {
                dom.append(changing, child);
            } else {
                dom.detach(child);
            }
            assert!(std::rc::Rc::ptr_eq(
                &retained_outer,
                &dom.cascaded_maps(outer)
            ));
            assert!(std::rc::Rc::ptr_eq(
                &retained_child,
                &dom.cascaded_maps(stable)
            ));
            assert_eq!(dom.computed_value(outer, "color").as_deref(), Some("green"));
            assert_eq!(dom.computed_value(stable, "color").as_deref(), Some("blue"));
            assert_style_values_match_cold(&mut dom);
        }
    }

    #[test]
    fn document_attribute_dependencies_preserve_other_documents_and_live_matches() {
        let mut dom = Dom::parse_document(
            "<style>input:indeterminate{width:77px} #outer{color:green}</style>\
             <body><main id=outer>outer</main><iframe id=frame></iframe></body>",
        );
        let frame = dom.get_by_id("frame").unwrap();
        dom.install_frame_document(
            frame,
            "<style>input{width:11px} input:checked{width:29px}</style>\
             <body><input id=changing type=checkbox><main id=stable>stable</main></body>",
            "https://frame.test/",
        )
        .unwrap();
        let find = |name| {
            dom.descendants(frame)
                .find(|&id| dom.attr(id, "id") == Some(name))
                .unwrap()
        };
        let (changing, stable) = (find("changing"), find("stable"));
        let outer = dom.get_by_id("outer").unwrap();
        for checked in [true, false, true] {
            let retained_outer = dom.cascaded_maps(outer);
            let retained_child = dom.cascaded_maps(stable);
            if checked {
                dom.set_attr(changing, "checked", "");
            } else {
                dom.remove_attr(changing, "checked");
            }
            assert!(std::rc::Rc::ptr_eq(
                &retained_outer,
                &dom.cascaded_maps(outer)
            ));
            assert!(std::rc::Rc::ptr_eq(
                &retained_child,
                &dom.cascaded_maps(stable)
            ));
            assert_eq!(
                dom.computed_value(changing, "width").as_deref(),
                Some(if checked { "29px" } else { "11px" })
            );
            assert_style_values_match_cold(&mut dom);
        }
    }

    #[test]
    fn shared_sheet_parses_contribute_dependencies_to_every_document() {
        let mut dom =
            Dom::parse_document("<body><iframe id=left></iframe><iframe id=right></iframe></body>");
        let frames = [
            dom.get_by_id("left").unwrap(),
            dom.get_by_id("right").unwrap(),
        ];
        let html = "<style>.panel{height:11px}.panel:has(.flag){height:29px}</style>\
                    <body><main class=panel><span></span></main></body>";
        for &frame in &frames {
            dom.install_frame_document(frame, html, "https://frame.test/")
                .unwrap();
        }
        let documents = frames.map(|frame| dom.frame_document(frame).unwrap());
        let panels = frames.map(|frame| {
            dom.child_iter(dom.frame_body(frame).unwrap())
                .next()
                .unwrap()
        });
        let leaves = panels.map(|panel| dom.child_iter(panel).next().unwrap());
        let index = dom.style_index();
        assert!(
            std::sync::Arc::ptr_eq(
                &index.scopes[&documents[0]][0].data,
                &index.scopes[&documents[1]][0].data,
            ),
            "fixture must exercise one immutable parse shared by two Documents"
        );
        assert_eq!(index.selector_dependencies.documents.len(), 2);
        assert!(
            std::sync::Arc::ptr_eq(
                &index.selector_dependencies.documents[&documents[0]],
                &index.selector_dependencies.documents[&documents[1]],
            ),
            "identical per-Document rule sets share one compiled dependency graph"
        );
        for changed in [0, 1] {
            let retained = dom.cascaded_maps(panels[1 - changed]);
            dom.set_attr(leaves[changed], "class", "flag");
            assert_eq!(
                dom.computed_value(panels[changed], "height").as_deref(),
                Some("29px")
            );
            assert!(std::rc::Rc::ptr_eq(
                &retained,
                &dom.cascaded_maps(panels[1 - changed])
            ));
            assert_style_values_match_cold(&mut dom);
            dom.remove_attr(leaves[changed], "class");
            assert_eq!(
                dom.computed_value(panels[changed], "height").as_deref(),
                Some("11px")
            );
            assert_style_values_match_cold(&mut dom);
        }
    }

    #[test]
    fn document_dependency_proofs_follow_stylesheet_replacement() {
        // HTML's "update a style block" removes the old sheet before installing
        // the new one. A retained per-Document proof must never outlive that
        // rule-set change, including newly introduced relational dependencies.
        let mut dom = Dom::parse_document("<body><iframe id=frame></iframe></body>");
        let frame = dom.get_by_id("frame").unwrap();
        dom.install_frame_document(
            frame,
            "<style>section{height:3px}</style><body><section></section></body>",
            "https://frame.test/",
        )
        .unwrap();
        let sheet = dom
            .descendants(frame)
            .find(|&id| dom.tag_name(id) == Some("style"))
            .unwrap();
        let section = dom
            .child_iter(dom.frame_body(frame).unwrap())
            .next()
            .unwrap();
        assert_eq!(
            dom.computed_value(section, "height").as_deref(),
            Some("3px")
        );
        for height in [11, 17] {
            dom.set_text(
                sheet,
                &format!(
                    "section{{height:3px}} section:empty{{height:{height}px}} \
                 section:has(> em){{height:29px}}"
                ),
            );
            assert_eq!(
                dom.computed_value(section, "height").as_deref(),
                Some(format!("{height}px").as_str())
            );
            let child = dom.create_element("em");
            dom.append(section, child);
            assert_eq!(
                dom.computed_value(section, "height").as_deref(),
                Some("29px")
            );
            assert_style_values_match_cold(&mut dom);
            dom.detach(child);
            assert_eq!(
                dom.computed_value(section, "height").as_deref(),
                Some(format!("{height}px").as_str())
            );
            assert_style_values_match_cold(&mut dom);
        }
    }

    /// DOM #concept-shadow-including-root: the answer is whether some shadow
    /// host shares the node's root, however it is found.
    fn shadow_dependencies_by_roots(dom: &Dom, node: NodeId) -> bool {
        let root = dom.shadow_tree_root(node);
        dom.shadow_roots
            .keys()
            .any(|&host| dom.shadow_tree_root(host) == root)
    }

    fn assert_shadow_dependencies_match_roots(dom: &Dom) {
        for node in 0..dom.node_count() {
            if dom.nodes.get(node).is_some() {
                assert_eq!(
                    dom.shadow_style_dependencies(node),
                    shadow_dependencies_by_roots(dom, node),
                    "node {node}"
                );
            }
        }
    }

    #[test]
    fn shadow_dependencies_search_small_detached_trees_for_their_hosts() {
        let mut dom = Dom::parse_document(
            "<body><main id=live><x-live id=host></x-live></main><iframe id=frame></iframe></body>",
        );
        let frame = dom.get_by_id("frame").unwrap();
        dom.install_frame_document(frame, "<body><p>frame</p></body>", "https://frame.test/")
            .unwrap();
        let live_host = dom.get_by_id("host").unwrap();
        let live_shadow = dom.attach_shadow(live_host);
        let live_leaf = dom.create_element("span");
        dom.append(live_shadow, live_leaf);
        assert_shadow_dependencies_match_roots(&dom);

        // A detached template clone without a host in it shares no tree with
        // the hosts of the live Document.
        let clone = dom.create_element("section");
        let mut parent = clone;
        for _ in 0..6 {
            let child = dom.create_element("div");
            dom.append(parent, child);
            parent = child;
        }
        assert!(!dom.shadow_style_dependencies(clone));
        assert!(!dom.shadow_style_dependencies(parent));
        assert_shadow_dependencies_match_roots(&dom);

        // A host anywhere inside it, below its shadow root too, couples the
        // whole detached tree...
        let inner = dom.create_element("x-inner");
        dom.append(parent, inner);
        let inner_shadow = dom.attach_shadow(inner);
        let nested = dom.create_element("x-nested");
        dom.append(inner_shadow, nested);
        assert!(dom.shadow_style_dependencies(clone));
        assert!(dom.shadow_style_dependencies(nested));
        let nested_shadow = dom.attach_shadow(nested);
        let deep = dom.create_element("i");
        dom.append(nested_shadow, deep);
        assert!(dom.shadow_style_dependencies(deep));
        assert_shadow_dependencies_match_roots(&dom);

        // ...a detached fragment is a root too...
        let fragment = dom.create_fragment();
        let item = dom.create_element("li");
        dom.append(fragment, item);
        assert!(!dom.shadow_style_dependencies(item));
        let fragment_host = dom.create_element("x-fragment");
        dom.append(fragment, fragment_host);
        dom.attach_shadow(fragment_host);
        assert!(dom.shadow_style_dependencies(item));
        assert_shadow_dependencies_match_roots(&dom);

        // ...and a host that is itself the root of an otherwise empty tree.
        let lone = dom.create_element("x-lone");
        assert!(!dom.shadow_style_dependencies(lone));
        dom.attach_shadow(lone);
        assert!(dom.shadow_style_dependencies(lone));

        // Moving the tree into the live Document joins it with the live hosts.
        let live = dom.get_by_id("live").unwrap();
        dom.append(live, clone);
        assert!(dom.shadow_style_dependencies(live_leaf));
        assert!(dom.shadow_style_dependencies(deep));
        assert_shadow_dependencies_match_roots(&dom);
    }

    #[test]
    fn shadow_dependencies_of_a_tree_beyond_the_walk_budget_compare_roots() {
        let mut dom = Dom::parse_document("<body><x-live id=host></x-live></body>");
        let host = dom.get_by_id("host").unwrap();
        dom.attach_shadow(host);
        // One host: a walk of at most 4 * 1 + 32 nodes. A detached tree of
        // several times that, without a host, still answers exactly.
        let big = dom.create_element("section");
        let mut last = big;
        for _ in 0..(SHADOW_DEPENDENCY_WALK_FACTOR * 8 + 100) {
            last = dom.create_element("p");
            dom.append(big, last);
        }
        assert!(!dom.shadow_style_dependencies(big));
        assert!(!dom.shadow_style_dependencies(last));
        let inner_host = dom.create_element("x-late");
        dom.append(big, inner_host);
        dom.attach_shadow(inner_host);
        assert!(dom.shadow_style_dependencies(big));
        assert!(dom.shadow_style_dependencies(last));
        assert_shadow_dependencies_match_roots(&dom);
    }

    /// DOM #concept-node-adopt retargets a detached tree's node document. Only
    /// that tree can observe it, so no other element's style may be dropped.
    #[test]
    fn adopting_a_detached_tree_restyles_only_that_tree() {
        let mut dom = Dom::parse_document(
            "<body><main id=outer>outer</main><section id=stable></section>\
             <iframe id=left></iframe><iframe id=right></iframe></body>",
        );
        let (left, right) = (
            dom.get_by_id("left").unwrap(),
            dom.get_by_id("right").unwrap(),
        );
        for (frame, color) in [(left, "red"), (right, "blue")] {
            dom.install_frame_document(
                frame,
                &format!("<head><style>p {{ color:{color} }}</style></head><body></body>"),
                "https://frame.test/",
            )
            .unwrap();
        }
        let (left_body, right_body) = (
            dom.frame_body(left).unwrap(),
            dom.frame_body(right).unwrap(),
        );
        let (left_document, right_document) = (
            dom.frame_document(left).unwrap(),
            dom.frame_document(right).unwrap(),
        );
        let outer = dom.get_by_id("outer").unwrap();
        let stable = dom.get_by_id("stable").unwrap();
        let stable_text = dom.child_iter(outer).next().unwrap();
        let fragment = dom.create_element("div");
        let paragraph = dom.create_element("p");
        dom.append(fragment, paragraph);
        dom.adopt_node(left_document, fragment).unwrap();
        dom.append(left_body, fragment);
        assert_eq!(
            dom.computed_value_resolved(paragraph, "color").as_deref(),
            Some("red")
        );

        let retained_outer = dom.cascaded_maps(outer);
        let retained_stable = dom.cascaded_maps(stable);
        let retained_text = dom.computed_value_resolved(stable_text, "color");
        let values = dom.style_value_epoch;
        dom.detach(fragment);
        let values_after_detach = dom.style_value_epoch;
        dom.adopt_node(right_document, fragment).unwrap();
        assert_eq!(
            dom.style_value_epoch, values_after_detach,
            "adoption left the whole document's values alone"
        );
        assert!(values_after_detach >= values);
        assert!(std::rc::Rc::ptr_eq(
            &retained_outer,
            &dom.cascaded_maps(outer)
        ));
        assert!(std::rc::Rc::ptr_eq(
            &retained_stable,
            &dom.cascaded_maps(stable)
        ));
        assert_eq!(
            dom.computed_value_resolved(stable_text, "color"),
            retained_text
        );

        // The adopted tree takes its new Document's sheets.
        dom.append(right_body, fragment);
        assert_eq!(dom.owner_document(paragraph), Some(right_document));
        assert_eq!(
            dom.computed_value_resolved(paragraph, "color").as_deref(),
            Some("blue")
        );
        assert_style_values_match_cold(&mut dom);
    }

    #[test]
    fn shadow_dependencies_stop_at_document_roots_and_follow_adoption() {
        let mut dom = Dom::parse_document(
            "<body><main id=outer>outer</main><iframe id=left></iframe>\
             <iframe id=right></iframe></body>",
        );
        let (left, right) = (
            dom.get_by_id("left").unwrap(),
            dom.get_by_id("right").unwrap(),
        );
        for (frame, color) in [(left, "red"), (right, "blue")] {
            dom.install_frame_document(
                frame,
                &format!(
                    "<body style='color:{color}'><main>stable</main><section></section></body>"
                ),
                "https://frame.test/",
            )
            .unwrap();
        }
        let (left_body, right_body) = (
            dom.frame_body(left).unwrap(),
            dom.frame_body(right).unwrap(),
        );
        let host = dom.create_element("x-host");
        dom.append(left_body, host);
        let shadow = dom.attach_shadow(host);
        let leaf = dom.create_element("span");
        dom.append(shadow, leaf);
        let outer = dom.get_by_id("outer").unwrap();
        let stable = dom.child_iter(right_body).next().unwrap();
        let changing = dom.child_iter(right_body).nth(1).unwrap();
        assert!(dom.shadow_style_dependencies(leaf));
        assert!(dom.shadow_style_dependencies(left_body));
        assert!(!dom.shadow_style_dependencies(right_body));
        assert!(!dom.shadow_style_dependencies(outer));
        assert_eq!(
            dom.computed_value_resolved(leaf, "color").as_deref(),
            Some("red")
        );

        let probe = dom.create_element("span");
        let retained_outer = dom.cascaded_maps(outer);
        let retained_child = dom.cascaded_maps(stable);
        dom.append(changing, probe);
        assert!(std::rc::Rc::ptr_eq(
            &retained_outer,
            &dom.cascaded_maps(outer)
        ));
        assert!(std::rc::Rc::ptr_eq(
            &retained_child,
            &dom.cascaded_maps(stable)
        ));
        assert_style_values_match_cold(&mut dom);

        dom.append(right_body, host);
        assert_eq!(dom.owner_document(leaf), dom.frame_document(right));
        assert!(!dom.shadow_style_dependencies(left_body));
        assert!(dom.shadow_style_dependencies(right_body));
        assert_eq!(
            dom.computed_value_resolved(leaf, "color").as_deref(),
            Some("blue")
        );
        dom.set_attr(host, "style", "color:purple");
        assert_eq!(
            dom.computed_value_resolved(leaf, "color").as_deref(),
            Some("purple")
        );
        assert_style_values_match_cold(&mut dom);
    }

    #[test]
    fn shadow_rules_invalidate_only_their_hosts_and_slottables() {
        // CSS Shadow 1 #host-selector, #slotted-pseudo and #flattening (local
        // CSSWG snapshot 81c27f686901): `:host()` tests the host and continues
        // inside its shadow tree, `::slotted()` names elements assigned to a
        // slot, and inheritance follows the flat tree. A document with a
        // shadow root (reflection.ai's consent banner, every Next.js route
        // announcer) used to restyle every element on any mutation.
        let mut dom = Dom::parse_document(
            "<style>.wide {font-size:30px} .tone {color:green}</style>\
             <body><main id=stable class=tone>stable<span id=stable_child>s</span></main>\
             <div id=toggler>toggle</div>\
             <x-host id=host class=one><span id=slotted class=s>slotted<b id=deep>deep</b></span></x-host></body>",
        );
        let id = |dom: &Dom, name: &str| dom.get_by_id(name).unwrap();
        let (stable, toggler, host, slotted, deep) = (
            id(&dom, "stable"),
            id(&dom, "toggler"),
            id(&dom, "host"),
            id(&dom, "slotted"),
            id(&dom, "deep"),
        );
        let root = dom.attach_shadow(host);
        let style = dom.create_element("style");
        let css = dom.create_text(
            ":host(.dark) .inner {color:rgb(255, 0, 0)} :host(.dark) {font-size:20px} \
             ::slotted(.s.big) {font-size:31px} .wrap.blue {color:rgb(0, 0, 255)} \
             slot.loud::slotted(*) {padding-left:7px} :host(.tall) {line-height:3}",
        );
        dom.append(style, css);
        dom.append(root, style);
        let wrap = dom.create_element("div");
        dom.set_attr(wrap, "class", "wrap");
        let inner = dom.create_element("span");
        dom.set_attr(inner, "class", "inner");
        let text = dom.create_text("inner");
        dom.append(inner, text);
        let slot = dom.create_element("slot");
        dom.append(wrap, inner);
        dom.append(wrap, slot);
        dom.append(root, wrap);
        let value = |dom: &Dom, node, property| dom.computed_value_resolved(node, property);
        let retained = |dom: &Dom, before: &std::rc::Rc<CascadedMaps>| {
            std::rc::Rc::ptr_eq(before, &dom.cascaded_maps(stable))
        };
        assert_style_values_match_cold(&mut dom);

        // An unrelated light-tree class change stays local.
        let (before, epoch) = (dom.cascaded_maps(stable), dom.style_value_epoch);
        dom.set_attr(toggler, "class", "wide");
        assert_eq!(dom.font_px(toggler), 30.);
        assert_eq!(
            dom.style_value_epoch, epoch,
            "a light class change expired every style"
        );
        assert!(retained(&dom, &before));
        assert_style_values_match_cold(&mut dom);

        // :host() reaches the host and its shadow tree; inherited values
        // reach the slotted element through the slot.
        let (before, epoch) = (dom.cascaded_maps(stable), dom.style_value_epoch);
        dom.set_attr(host, "class", "one dark");
        assert_eq!(
            value(&dom, inner, "color").as_deref(),
            Some("rgb(255, 0, 0)")
        );
        assert_eq!(dom.font_px(host), 20.);
        assert_eq!(dom.font_px(slotted), 20.);
        assert_eq!(dom.font_px(deep), 20.);
        assert_eq!(
            dom.style_value_epoch, epoch,
            "a host class change expired every style"
        );
        assert!(retained(&dom, &before));
        assert_style_values_match_cold(&mut dom);

        // ::slotted() names the assigned element itself.
        let before = dom.cascaded_maps(stable);
        dom.set_attr(slotted, "class", "s big");
        assert_eq!(dom.font_px(slotted), 31.);
        assert_eq!(dom.font_px(deep), 31.);
        assert!(retained(&dom, &before));
        assert_style_values_match_cold(&mut dom);

        // A shadow-tree change reaches the slotted content it passes values to.
        let before = dom.cascaded_maps(stable);
        dom.set_attr(wrap, "class", "wrap blue");
        assert_eq!(
            value(&dom, slotted, "color").as_deref(),
            Some("rgb(0, 0, 255)")
        );
        assert_eq!(
            value(&dom, deep, "color").as_deref(),
            Some("rgb(0, 0, 255)")
        );
        assert!(retained(&dom, &before));
        assert_style_values_match_cold(&mut dom);

        // A slot's own class selects which elements ::slotted() represents.
        dom.set_attr(slot, "class", "loud");
        assert_eq!(value(&dom, slotted, "padding-left").as_deref(), Some("7px"));
        assert_style_values_match_cold(&mut dom);

        // An inline style on the host is inherited through the flat tree.
        let before = dom.cascaded_maps(stable);
        dom.set_attr(host, "style", "font-size:13px");
        assert_eq!(dom.font_px(wrap), 13.);
        assert_eq!(dom.font_px(inner), 13.);
        dom.set_attr(host, "class", "one dark tall");
        assert_eq!(
            value(&dom, wrap, "line-height").as_deref(),
            value(&dom, host, "line-height").as_deref()
        );
        assert!(retained(&dom, &before));
        assert_style_values_match_cold(&mut dom);

        // Child-list changes outside a host's children stay local; a host's
        // children are slottables, and a moved slot reassigns them.
        let (before, epoch) = (dom.cascaded_maps(stable), dom.style_value_epoch);
        let probe = dom.create_element("span");
        dom.append(toggler, probe);
        dom.set_attr(probe, "class", "wide");
        assert_eq!(
            dom.style_value_epoch, epoch,
            "a light insertion expired every style"
        );
        assert!(retained(&dom, &before));
        assert_style_values_match_cold(&mut dom);
        let extra = dom.create_element("em");
        dom.set_attr(extra, "class", "s big");
        dom.append(host, extra);
        assert_eq!(dom.font_px(extra), 31.);
        assert_style_values_match_cold(&mut dom);
        let first = dom.create_element("slot");
        dom.insert_before(wrap, first, Some(inner));
        assert_style_values_match_cold(&mut dom);
    }

    #[test]
    fn random_mutations_across_shadow_trees_match_full_recascade() {
        for seed in [
            0x2545_f491_4f6c_dd1du64,
            0x9e37_79b9_7f4a_7c15,
            0xdead_beef_cafe_f00d,
        ] {
            random_shadow_mutations(seed, 600);
        }
    }

    #[test]
    #[ignore]
    fn stress_random_shadow_mutations() {
        for seed in 1..=60u64 {
            random_shadow_mutations(seed.wrapping_mul(0x9e37_79b9_7f4a_7c15) | 1, 800);
        }
    }

    fn random_shadow_mutations(seed: u64, steps: usize) {
        // Incremental invalidation must never be less correct than a full
        // recascade (CSS Shadow 1 #host-selector, #slotted-pseudo,
        // #flattening; Selectors 4 #lang-pseudo). A forwarding slot, nested
        // hosts, `:host()`, `::slotted()`, inherited `:lang()` and `:has()`
        // inside the shadow tree, mutated in a fixed pseudo-random order.
        let mut dom = Dom::parse_document(
            "<style>.a .x {color:rgb(1, 0, 0)} .c + .x {font-size:11px} .e > .x {padding-left:3px} \
             .b {line-height:2} .d .y {color:rgb(0, 1, 0)} \
             .a ~ .y {height:4px} [slot=named] {width:6px} :nth-child(2 of .x) {padding-left:8px} \
             .b:has(> .c) {font-size:15px}</style>\
             <body><div id=l0 class=x><span id=l1 class=y>t</span></div>\
             <x-outer id=outer><p id=s0 class=x>one</p><p id=s1 class=y>two</p></x-outer>\
             <section id=l2><i id=l3 class=x>i</i></section></body>",
        );
        let outer = dom.get_by_id("outer").unwrap();
        let outer_root = dom.attach_shadow(outer);
        let shadow_css = ":host(.a) .x {color:rgb(2, 0, 0)} :host(.b) {font-size:21px} \
             :host(:not(.c)) .y {padding-left:5px} ::slotted(.d) {line-height:3} \
             slot.e::slotted(*) {color:rgb(0, 0, 2)} .f .x {font-size:13px} \
             :lang(fr) {text-decoration:underline} .x:has(.g) {width:7px} :host .h {height:9px} \
             slot[name=named]::slotted(*) {line-height:4} :host([lang]) .y {width:2px} \
             .x > .y {color:rgb(3, 3, 3)} :not(:host(.h)) .x {height:5px} .f + .y {display:block}";
        let mut elements = vec![
            dom.get_by_id("l0").unwrap(),
            dom.get_by_id("l1").unwrap(),
            dom.get_by_id("l2").unwrap(),
            dom.get_by_id("l3").unwrap(),
            dom.get_by_id("s0").unwrap(),
            dom.get_by_id("s1").unwrap(),
            outer,
        ];
        let build = |dom: &mut Dom, root: NodeId, css: &str, elements: &mut Vec<NodeId>| {
            let style = dom.create_element("style");
            let text = dom.create_text(css);
            dom.append(style, text);
            dom.append(root, style);
            let wrap = dom.create_element("div");
            dom.set_attr(wrap, "class", "x");
            let leaf = dom.create_element("span");
            dom.set_attr(leaf, "class", "y");
            let text = dom.create_text("leaf");
            dom.append(leaf, text);
            let slot = dom.create_element("slot");
            dom.append(wrap, leaf);
            dom.append(wrap, slot);
            dom.append(root, wrap);
            elements.extend([wrap, leaf, slot]);
            (wrap, slot)
        };
        let (outer_wrap, _) = build(&mut dom, outer_root, shadow_css, &mut elements);
        // A nested host forwards the outer slot's content through its own.
        let inner = dom.create_element("x-inner");
        dom.append(outer_wrap, inner);
        let forward = dom.create_element("slot");
        dom.append(inner, forward);
        let inner_root = dom.attach_shadow(inner);
        build(&mut dom, inner_root, shadow_css, &mut elements);
        elements.extend([inner, forward]);
        assert_style_values_match_cold(&mut dom);

        let mut state = seed;
        let mut next = |bound: usize| {
            state ^= state << 13;
            state ^= state >> 7;
            state ^= state << 17;
            (state % bound as u64) as usize
        };
        let classes = ["a", "b", "c", "d", "e", "f", "g", "h", "x", "y"];
        let shadow_parents = elements.clone();
        for _ in 0..steps {
            let node = elements[next(elements.len())];
            match next(9) {
                0 => dom.set_attr(node, "lang", ["fr", "en"][next(2)]),
                1 => dom.set_attr(node, "style", &format!("font-size:{}px", 10 + next(8))),
                2 => {
                    // Light or shadow insertion, possibly of a slot.
                    let parent = shadow_parents[next(shadow_parents.len())];
                    let child = dom.create_element(["span", "slot", "b"][next(3)]);
                    dom.set_attr(child, "class", classes[next(classes.len())]);
                    dom.append(parent, child);
                    elements.push(child);
                }
                3 if node != outer && node != inner => dom.detach(node),
                4 => dom.set_attr(node, "slot", ["", "named"][next(2)]),
                5 => dom.set_attr(node, "name", ["", "named"][next(2)]),
                _ => {
                    let tokens: Vec<_> = classes.iter().filter(|_| next(3) == 0).copied().collect();
                    dom.set_attr(node, "class", &tokens.join(" "));
                }
            }
            assert_style_values_match_cold(&mut dom);
        }
    }

    /// A light tree and two nested shadow trees whose sheets read `:hover`,
    /// `:active`, `:focus` and `:focus-within` through every route that
    /// crosses trees: `:host()`, `::slotted()`, `::part()`, plus ordinary
    /// descendant, child, sibling, `:not()` and `:has()` paths.
    fn shadow_state_document() -> (Dom, Vec<NodeId>) {
        let mut dom = Dom::parse_document(
            "<style>.x:hover .y {color:rgb(1, 0, 0)} x-outer:active {font-size:12px} \
             :focus-within > .y {padding-left:3px} .a:focus {width:5px} \
             :active > .y {line-height:2} .b :active {text-decoration:overline} .c:not(:hover) {height:4px} \
             .b:has(:focus) {text-decoration:underline} :hover + .y {display:block} \
             x-outer::part(p):hover {color:rgb(0, 9, 0)} \
             x-outer:focus-within::part(p) {width:9px} \
             x-outer:active::part(p) {padding-left:9px}</style>\
             <body><div id=l0 class=x><span id=l1 class=y>t</span></div>\
             <x-outer id=outer><p id=s0 class=x>one</p><p id=s1 class=y>two</p></x-outer>\
             <section id=l2 class=b><i id=l3 class=a>i</i><b id=l4 class=y>b</b></section></body>",
        );
        let outer = dom.get_by_id("outer").unwrap();
        let outer_root = dom.attach_shadow(outer);
        let shadow_css = ":host(:hover) {font-size:21px} :host(:hover) .x {color:rgb(2, 0, 0)} \
             :host(:active) .y {padding-left:5px} :host(:focus-within) .x {text-decoration:underline} \
             ::slotted(:hover) {line-height:3} :host(:hover) ::slotted(.y) {height:3px} \
             ::slotted(:focus) {width:4px} ::slotted(:active) {padding-left:6px} \
             slot:hover::slotted(*) {color:rgb(0, 0, 2)} .x:hover > .y {font-size:13px} \
             :focus {height:7px} .x:active {width:8px} :host(:not(:hover)) .y {line-height:4}";
        let mut elements = vec![
            dom.get_by_id("l0").unwrap(),
            dom.get_by_id("l1").unwrap(),
            dom.get_by_id("l2").unwrap(),
            dom.get_by_id("l3").unwrap(),
            dom.get_by_id("l4").unwrap(),
            dom.get_by_id("s0").unwrap(),
            dom.get_by_id("s1").unwrap(),
            outer,
        ];
        let build = |dom: &mut Dom, root: NodeId, elements: &mut Vec<NodeId>| {
            let style = dom.create_element("style");
            let text = dom.create_text(shadow_css);
            dom.append(style, text);
            dom.append(root, style);
            let wrap = dom.create_element("div");
            dom.set_attr(wrap, "class", "x");
            let leaf = dom.create_element("span");
            dom.set_attr(leaf, "class", "y");
            dom.set_attr(leaf, "part", "p");
            let text = dom.create_text("leaf");
            dom.append(leaf, text);
            let slot = dom.create_element("slot");
            dom.append(wrap, leaf);
            dom.append(wrap, slot);
            dom.append(root, wrap);
            elements.extend([wrap, leaf, slot]);
            wrap
        };
        let outer_wrap = build(&mut dom, outer_root, &mut elements);
        // A nested host forwards the outer slot's content through its own.
        let inner = dom.create_element("x-inner");
        dom.append(outer_wrap, inner);
        let forward = dom.create_element("slot");
        dom.append(inner, forward);
        let inner_root = dom.attach_shadow(inner);
        build(&mut dom, inner_root, &mut elements);
        elements.extend([inner, forward]);
        (dom, elements)
    }

    #[test]
    fn hover_active_and_focus_across_shadow_trees_match_full_recascade() {
        for seed in [
            0x2545_f491_4f6c_dd1du64,
            0x9e37_79b9_7f4a_7c15,
            0xdead_beef_cafe_f00d,
        ] {
            random_shadow_states(seed, 400);
        }
    }

    #[test]
    #[ignore]
    fn stress_random_shadow_states() {
        for seed in 1..=60u64 {
            random_shadow_states(seed.wrapping_mul(0x9e37_79b9_7f4a_7c15) | 1, 800);
        }
    }

    /// A document whose shadow trees style themselves with adopted sheets,
    /// as Lit components do: nested hosts, slots forwarding light children,
    /// a document `::part()` rule and an unrelated light element.
    fn adopted_sheet_document() -> (Dom, Vec<NodeId>, [NodeId; 2], NodeId) {
        let mut dom = Dom::parse_document(
            "<style>x-outer::part(p) {width:11px} .a x-outer {font-size:14px}</style>\
             <body><div id=stable class=x><span class=y>t</span></div>\
             <x-outer id=outer><p id=s0 class=x>one</p><p id=s1 class=y>two</p></x-outer></body>",
        );
        let stable = dom.get_by_id("stable").unwrap();
        let outer = dom.get_by_id("outer").unwrap();
        let outer_root = dom.attach_shadow(outer);
        let mut elements = vec![
            stable,
            dom.get_by_id("s0").unwrap(),
            dom.get_by_id("s1").unwrap(),
            outer,
        ];
        let build = |dom: &mut Dom, root: NodeId, elements: &mut Vec<NodeId>| {
            let wrap = dom.create_element("div");
            dom.set_attr(wrap, "class", "x");
            let leaf = dom.create_element("span");
            dom.set_attr(leaf, "class", "y");
            dom.set_attr(leaf, "part", "p");
            let text = dom.create_text("leaf");
            dom.append(leaf, text);
            let slot = dom.create_element("slot");
            dom.append(wrap, leaf);
            dom.append(wrap, slot);
            dom.append(root, wrap);
            elements.extend([wrap, leaf, slot]);
            wrap
        };
        let outer_wrap = build(&mut dom, outer_root, &mut elements);
        let inner = dom.create_element("x-inner");
        dom.append(outer_wrap, inner);
        let forward = dom.create_element("slot");
        dom.append(inner, forward);
        let inner_root = dom.attach_shadow(inner);
        build(&mut dom, inner_root, &mut elements);
        elements.extend([inner, forward]);
        dom.set_adopted_styles(
            outer_root,
            ":host{color:rgb(5, 5, 5)} ::slotted(.y){height:2px}",
        );
        dom.set_adopted_styles(inner_root, ".y{padding-left:1px}");
        (dom, elements, [outer_root, inner_root], stable)
    }

    const ADOPTED_SHEETS: [&str; 7] = [
        ":host{font-size:18px} .x{color:rgb(1, 2, 3)} ::slotted(.y){padding-left:4px}",
        ":host(.a){line-height:3} .y{width:6px} ::slotted(*){height:2px}",
        ".x > .y{text-decoration:underline} :host{color:rgb(9, 9, 9)}",
        "",
        ":host{--v:7px} .y{padding-left:var(--v)} slot::slotted(.x){font-size:15px}",
        "@keyframes k{from{opacity:0}} .x{width:3px}",
        ".x{display:none} :host(.b) .y{display:inline}",
    ];

    #[test]
    fn adopted_sheet_changes_restyle_only_their_hosts() {
        // CSS Shadow 1: a shadow root's sheets select only its tree, its
        // host and the host's slottables, so replacing a component's adopted
        // sheets leaves styles elsewhere in place; a sheet declaring a
        // document-wide name (`@keyframes`) restyles the document.
        let (mut dom, _, [outer_root, inner_root], stable) = adopted_sheet_document();
        assert_style_values_match_cold(&mut dom);
        let before = dom.cascaded_maps(stable);
        let values = dom.style_value_epoch;
        for (root, css) in [
            (outer_root, ADOPTED_SHEETS[0]),
            (inner_root, ADOPTED_SHEETS[4]),
        ] {
            dom.set_adopted_styles(root, css);
            assert_eq!(
                dom.style_value_epoch, values,
                "an adopted sheet expired every style"
            );
            assert!(std::rc::Rc::ptr_eq(&before, &dom.cascaded_maps(stable)));
        }
        let inner = dom.shadow_hosts[&inner_root];
        assert_eq!(
            dom.font_px(inner),
            18.0,
            "inherits the outer host's new font size"
        );
        assert_style_values_match_cold(&mut dom);
        let values = dom.style_value_epoch;
        dom.set_adopted_styles(inner_root, ADOPTED_SHEETS[5]);
        assert_ne!(
            dom.style_value_epoch, values,
            "@keyframes names are document-wide"
        );
        assert_style_values_match_cold(&mut dom);
    }

    #[test]
    fn a_component_rendering_after_adopting_its_sheets_restyles_only_itself() {
        // A component adopts its sheets and renders its template into its
        // shadow root before anything reads style, while light-tree code
        // mutates beside it. Those mutations are proved local against the
        // index from before the adoption; nothing expires every style.
        let (mut dom, _, [outer_root, _], stable) = adopted_sheet_document();
        assert_style_values_match_cold(&mut dom);
        let kept = dom.cascaded_maps(stable);
        let values = dom.style_value_epoch;
        dom.set_adopted_styles(outer_root, ADOPTED_SHEETS[0]);
        let item = dom.create_element("b");
        dom.set_attr(item, "class", "x");
        dom.append(outer_root, item);
        let text = dom.create_text("rendered");
        dom.append(item, text);
        dom.set_attr(item, "class", "y");
        let beside = dom.create_element("i");
        dom.append(stable, beside);
        assert_eq!(
            dom.style_value_epoch, values,
            "a mutation after the adoption restyled the document"
        );
        assert!(std::rc::Rc::ptr_eq(&kept, &dom.cascaded_maps(stable)));
        assert_style_values_match_cold(&mut dom);
    }

    /// A detached `x-card` component: a host whose shadow root has adopted
    /// `sheet` and renders a slot and a part, with one slotted light child.
    fn adopted_component(dom: &mut Dom, sheet: &str) -> NodeId {
        let host = dom.create_element("x-card");
        let light = dom.create_element("p");
        dom.set_attr(light, "class", "y");
        dom.append(host, light);
        let root = dom.attach_shadow(host);
        let wrap = dom.create_element("div");
        dom.set_attr(wrap, "class", "x");
        let slot = dom.create_element("slot");
        let part = dom.create_element("span");
        dom.set_attr(part, "class", "y");
        dom.set_attr(part, "part", "p");
        let text = dom.create_text("card");
        dom.append(part, text);
        dom.append(wrap, slot);
        dom.append(wrap, part);
        dom.append(root, wrap);
        dom.set_adopted_styles(root, sheet);
        host
    }

    #[test]
    fn components_with_adopted_sheets_enter_and_leave_without_restyling_the_document() {
        // CSSOM #dom-documentorshadowroot-adoptedstylesheets with CSS Shadow
        // 1 scoping: inserting or removing a subtree whose only sheets are
        // its shadow roots' adopted sheets changes the sheet set in those
        // scopes alone. Nothing outside the subtree restyles.
        let (mut dom, _, _, stable) = adopted_sheet_document();
        let body = dom.nodes[stable].parent.unwrap();
        assert_style_values_match_cold(&mut dom);
        for sheet in [ADOPTED_SHEETS[0], ADOPTED_SHEETS[4], ADOPTED_SHEETS[6]] {
            let kept = dom.cascaded_maps(stable);
            let values = dom.style_value_epoch;
            let section = dom.create_element("section");
            let card = adopted_component(&mut dom, sheet);
            dom.append(section, card);
            let nested = adopted_component(&mut dom, ADOPTED_SHEETS[1]);
            dom.append(card, nested);
            dom.append(body, section);
            assert_eq!(dom.style_value_epoch, values, "inserting {sheet:?}");
            assert!(std::rc::Rc::ptr_eq(&kept, &dom.cascaded_maps(stable)));
            assert_style_values_match_cold(&mut dom);
            let kept = dom.cascaded_maps(stable);
            let values = dom.style_value_epoch;
            dom.detach(section);
            assert_eq!(dom.style_value_epoch, values, "removing {sheet:?}");
            assert!(std::rc::Rc::ptr_eq(&kept, &dom.cascaded_maps(stable)));
            assert_style_values_match_cold(&mut dom);
        }
        // A tree sheet, or document-wide names, still restyle the document.
        let values = dom.style_value_epoch;
        let card = adopted_component(&mut dom, ADOPTED_SHEETS[5]);
        dom.append(body, card);
        assert_ne!(dom.style_value_epoch, values, "@keyframes is document-wide");
        assert_style_values_match_cold(&mut dom);
        let values = dom.style_value_epoch;
        let card = adopted_component(&mut dom, ADOPTED_SHEETS[0]);
        let style = dom.create_element("style");
        let css = dom.create_text(".x{margin-top:1px}");
        dom.append(style, css);
        let root = dom.shadow_root(card).unwrap();
        dom.append(root, style);
        dom.append(body, card);
        assert_ne!(
            dom.style_value_epoch, values,
            "a shadow tree's style element"
        );
        assert_style_values_match_cold(&mut dom);
    }

    #[test]
    fn adopted_sheet_changes_match_full_recascade() {
        for seed in [7, 0x5eed, 0xadd0] {
            let (mut dom, elements, roots, _) = adopted_sheet_document();
            assert_style_values_match_cold(&mut dom);
            let mut state: u64 = seed;
            let mut next = |bound: usize| {
                state ^= state << 13;
                state ^= state >> 7;
                state ^= state << 17;
                (state % bound as u64) as usize
            };
            let classes = ["a", "b", "x", "y"];
            for _ in 0..120 {
                if next(3) == 0 {
                    let node = elements[next(elements.len())];
                    let tokens: Vec<_> = classes.iter().filter(|_| next(3) == 0).copied().collect();
                    dom.set_attr(node, "class", &tokens.join(" "));
                } else {
                    let root = roots[next(roots.len())];
                    dom.set_adopted_styles(root, ADOPTED_SHEETS[next(ADOPTED_SHEETS.len())]);
                }
                assert_style_values_match_cold(&mut dom);
            }
        }
    }

    #[test]
    fn mutations_while_adopted_sheet_changes_are_pending_match_full_recascade() {
        // A component adopts its sheets and then renders into its shadow
        // root before anything reads style; light-tree code mutates beside
        // it. Insertions, removals and attribute writes made while scoped
        // sheet changes await their flush, including under structural rules
        // in the changed and unchanged scopes, must agree with a full
        // recascade at the next read.
        let structural = [
            ".x:first-child{margin-left:2px} .y + .x{border-left-width:3px}",
            ":empty{min-width:1px} .x:last-child .y{width:9px} :host(.a){color:rgb(4, 4, 4)}",
        ];
        let sheets: Vec<&str> = ADOPTED_SHEETS.iter().chain(&structural).copied().collect();
        for seed in [11, 0xfeed, 0xc0de] {
            let (mut dom, mut elements, roots, stable) = adopted_sheet_document();
            let light = dom.create_element("style");
            let css =
                dom.create_text(".y:nth-child(2){padding-top:5px} div:has(> .x){min-height:4px}");
            dom.append(light, css);
            dom.append(stable, light);
            assert_style_values_match_cold(&mut dom);
            let mut state: u64 = seed;
            let mut next = |bound: usize| {
                state ^= state << 13;
                state ^= state >> 7;
                state ^= state << 17;
                (state % bound as u64) as usize
            };
            let classes = ["a", "b", "x", "y"];
            let mut inserted = Vec::new();
            let mut cards: Vec<NodeId> = Vec::new();
            for _ in 0..160 {
                match next(7) {
                    // Components enter (fresh or previously removed) and
                    // leave with their adopted sheets.
                    5 => {
                        let card = match cards
                            .iter()
                            .position(|&card| dom.nodes[card].parent.is_none())
                        {
                            Some(at) if next(2) == 0 => cards[at],
                            _ => {
                                let card = adopted_component(&mut dom, sheets[next(sheets.len())]);
                                cards.push(card);
                                elements.push(card);
                                card
                            }
                        };
                        let parent = elements[next(elements.len())];
                        let mut above = Some(parent);
                        while let Some(node) = above.filter(|&node| node != card) {
                            above = dom.parent_composed(node);
                        }
                        if above.is_none() {
                            dom.append(parent, card);
                        }
                    }
                    6 => {
                        if !cards.is_empty() {
                            dom.detach(cards[next(cards.len())]);
                        }
                    }
                    0 => {
                        let node = elements[next(elements.len())];
                        let tokens: Vec<_> =
                            classes.iter().filter(|_| next(3) == 0).copied().collect();
                        dom.set_attr(node, "class", &tokens.join(" "));
                    }
                    1 | 2 => {
                        let root = roots[next(roots.len())];
                        dom.set_adopted_styles(root, sheets[next(sheets.len())]);
                    }
                    3 => {
                        let parent = elements[next(elements.len())];
                        let child = dom.create_element(["b", "i", "div"][next(3)]);
                        dom.set_attr(child, "class", classes[next(classes.len())]);
                        let first = dom.child_iter(parent).next();
                        match first {
                            Some(first) if next(2) == 0 => {
                                dom.insert_before(parent, child, Some(first));
                            }
                            _ => dom.append(parent, child),
                        }
                        inserted.push(child);
                        elements.push(child);
                    }
                    _ => {
                        if !inserted.is_empty() {
                            let node = inserted.swap_remove(next(inserted.len()));
                            dom.detach(node);
                            elements.retain(|&element| element != node);
                        }
                    }
                }
                if next(4) == 0 {
                    assert_style_values_match_cold(&mut dom);
                }
            }
            assert_style_values_match_cold(&mut dom);
        }
    }

    fn random_shadow_states(seed: u64, steps: usize) {
        // Selectors 4 #the-hover-pseudo, #the-focus-within-pseudo, HTML
        // #selector-active and #selector-focus, across CSS Shadow 1
        // #host-selector, #slotted-pseudo, #part and #flattening: state
        // changes in a fixed pseudo-random order, interleaved with class
        // writes, must agree with a full recascade after every step.
        let (mut dom, elements) = shadow_state_document();
        assert_style_values_match_cold(&mut dom);
        let mut state = seed;
        let mut next = |bound: usize| {
            state ^= state << 13;
            state ^= state >> 7;
            state ^= state << 17;
            (state % bound as u64) as usize
        };
        let classes = ["a", "b", "c", "x", "y"];
        for _ in 0..steps {
            let pick = next(elements.len() + 1);
            let node = elements.get(pick).copied();
            match next(4) {
                0 => {
                    dom.set_hover_chain(node);
                }
                1 => dom.set_active_element(node),
                2 => dom.set_focused_area(DOCUMENT, node),
                _ => {
                    let node = node.unwrap_or(elements[0]);
                    let tokens: Vec<_> = classes.iter().filter(|_| next(3) == 0).copied().collect();
                    dom.set_attr(node, "class", &tokens.join(" "));
                }
            }
            assert_style_values_match_cold(&mut dom);
        }
    }

    #[test]
    fn pointer_states_in_shadow_documents_restyle_only_their_subjects() {
        // A press on shadow content makes the whole flat-tree chain up to
        // <html> :active, :hover and (after focusing) :focus-within. None of
        // that may expire every computed style, nor restyle the subtree of
        // an ancestor no rule observes in that state.
        let (mut dom, _) = shadow_state_document();
        let stable = dom.get_by_id("l4").unwrap();
        let outer = dom.get_by_id("outer").unwrap();
        let shadow = dom.shadow_root(outer).unwrap();
        let target = dom
            .descendants(shadow)
            .find(|&node| dom.attr(node, "part") == Some("p"))
            .unwrap();
        assert_style_values_match_cold(&mut dom);
        let before = dom.cascaded_maps(stable);
        let epoch = dom.style_value_epoch;
        dom.set_hover_chain(Some(target));
        dom.set_active_element(Some(target));
        dom.set_focused_area(DOCUMENT, Some(target));
        assert_eq!(
            dom.computed_value_resolved(target, "padding-left")
                .as_deref(),
            Some("9px"),
            "x-outer:active::part(p)"
        );
        assert_eq!(dom.font_px(outer), 12., "x-outer:active");
        assert_eq!(
            dom.computed_value_resolved(target, "color").as_deref(),
            Some("rgb(0, 9, 0)"),
            "x-outer::part(p):hover"
        );
        assert_eq!(
            dom.style_value_epoch, epoch,
            "a pointer state expired every style"
        );
        assert!(
            std::rc::Rc::ptr_eq(&before, &dom.cascaded_maps(stable)),
            "an unrelated branch was restyled"
        );
        assert_style_values_match_cold(&mut dom);
        let before = dom.cascaded_maps(stable);
        let epoch = dom.style_value_epoch;
        dom.set_active_element(None);
        dom.set_hover_chain(None);
        dom.set_focused_area(DOCUMENT, None);
        assert_eq!(
            dom.style_value_epoch, epoch,
            "a pointer release expired every style"
        );
        assert!(std::rc::Rc::ptr_eq(&before, &dom.cascaded_maps(stable)));
        assert_style_values_match_cold(&mut dom);
    }

    #[test]
    fn detached_shadow_inheritance_and_adoption_expire_cross_tree_styles() {
        let mut dom = Dom::parse_document("<body>live document</body>");
        let host = dom.create_element("x-host");
        let shadow = dom.attach_shadow(host);
        let leaf = dom.create_element("span");
        dom.append(shadow, leaf);
        dom.set_attr(host, "style", "color:red;font-size:12px");
        assert_eq!(
            dom.computed_value_resolved(leaf, "color").as_deref(),
            Some("red")
        );
        assert_eq!(dom.font_px(leaf), 12.);
        dom.set_attr(host, "style", "color:blue;font-size:24px");
        assert_eq!(
            dom.computed_value_resolved(leaf, "color").as_deref(),
            Some("blue")
        );
        assert_eq!(dom.font_px(leaf), 24.);
        assert_style_values_match_cold(&mut dom);

        let document = dom.parse_document_into("<body>new document</body>");
        let before = dom.cascaded_maps(leaf);
        assert_eq!(dom.adopt_node(document, host), Ok(DOCUMENT));
        for id in [host, shadow, leaf] {
            assert_eq!(dom.owner_document(id), Some(document));
        }
        assert!(!std::rc::Rc::ptr_eq(&before, &dom.cascaded_maps(leaf)));
        assert_style_values_match_cold(&mut dom);
    }

    #[test]
    fn inherited_numeric_lengths_expire_when_font_metrics_change() {
        let dom = Dom::parse_document(
            "<style>#parent {line-height:2ch}</style><div id=parent><span id=leaf>text</span></div>",
        );
        let leaf = dom.get_by_id("leaf").unwrap();
        let expected = dom.computed_value(leaf, "line-height");
        {
            let mut cache = dom.computed_cache.borrow_mut();
            cache.0.1 = crate::font_system::page_font_epoch().wrapping_sub(1);
            cache.1.insert(
                (leaf, prop_index("line-height").unwrap()),
                Some("999px".to_owned()),
            );
        }
        assert_eq!(dom.computed_value(leaf, "line-height"), expected);
    }

    #[test]
    fn noninherited_values_remain_current_across_warm_style_reads() {
        // CSS Cascade 5 #computed / #inherit / #inherit-initial: explicit
        // inheritance also applies to normally non-inherited properties.
        // Their computed percentage remains a percentage until layout.
        let mut dom = Dom::parse_document(
            r#"<style>
            #parent { width:50%; --edge:3px; opacity:.7 }
            #leaf { width:inherit; padding-left:var(--edge); opacity:unset }
            #parent.changed { width:75%; --edge:9px }
            #parent:has(.flag) #leaf { opacity:.4 }
            #leaf:empty { margin-left:7px }
            </style><div id=parent><div id=leaf>text</div></div>"#,
        );
        let parent = dom.get_by_id("parent").unwrap();
        let leaf = dom.get_by_id("leaf").unwrap();
        for _ in 0..2 {
            assert_eq!(dom.computed_value(leaf, "width").as_deref(), Some("50%"));
            assert_eq!(
                dom.computed_value_resolved(leaf, "padding-left").as_deref(),
                Some("3px")
            );
            assert_eq!(dom.computed_value(leaf, "opacity"), None);
            assert_eq!(dom.computed_value(leaf, "margin-left"), None);
        }
        dom.set_attr(parent, "class", "changed");
        assert_eq!(dom.computed_value(leaf, "width").as_deref(), Some("75%"));
        assert_eq!(
            dom.computed_value_resolved(leaf, "padding-left").as_deref(),
            Some("9px")
        );
        dom.set_text(leaf, "");
        assert_eq!(
            dom.computed_value(leaf, "margin-left").as_deref(),
            Some("7px")
        );
        let flag = dom.create_element("span");
        dom.set_attr(flag, "class", "flag");
        dom.append(parent, flag);
        assert_eq!(dom.computed_value(leaf, "opacity").as_deref(), Some(".4"));
        assert_style_values_match_cold(&mut dom);
        dom.detach(flag);
        assert_eq!(dom.computed_value(leaf, "opacity"), None);
        dom.set_attr(leaf, "style", "width:initial;opacity:inherit");
        assert_eq!(dom.computed_value(leaf, "width"), None);
        assert_eq!(dom.computed_value(leaf, "opacity").as_deref(), Some(".7"));
        assert_style_values_match_cold(&mut dom);

        // CSS Syntax 3 #consume-token / #consume-ident-like-token: escaped
        // and commented keywords still take the complete tokenizer path.
        for keyword in ["inherit", "INHERIT", r"\69 nherit", "/*a*/inherit/*b*/"] {
            dom.set_attr(leaf, "style", &format!("width:var(--missing,{keyword})"));
            assert_eq!(
                dom.computed_value_resolved(leaf, "width").as_deref(),
                Some("75%")
            );
        }
        for value in ["25%", "calc(20px + 3%)", "auto"] {
            dom.set_attr(
                leaf,
                "style",
                &format!("--value:{value};width:var(--value)"),
            );
            assert_eq!(
                dom.computed_value_resolved(leaf, "width").as_deref(),
                Some(value)
            );
        }
    }

    #[test]
    fn computed_styles_survive_text_ticks_and_unrelated_attribute_writes() {
        let mut dom = Dom::parse_document(
            r#"<style>
            body { color:green; --size:17px }
            #clock:empty + aside { color:red }
            #island { font-size:var(--size) }
        </style><div id=clock>12:00</div><aside id=island><b id=leaf>unchanged</b></aside>"#,
        );
        let clock = dom.get_by_id("clock").unwrap();
        let island = dom.get_by_id("island").unwrap();
        let before = dom.cascaded_maps(island);
        let font = dom.font_px(island);
        let child = dom.children(clock)[0];
        dom.set_text(clock, "12:01");
        assert_ne!(
            dom.children(clock)[0],
            child,
            "replace-all must create a new Text identity"
        );
        assert!(dom.node(child).parent.is_none());
        assert!(std::rc::Rc::ptr_eq(&before, &dom.cascaded_maps(island)));
        dom.set_attr(clock, "style", "color:blue");
        assert!(std::rc::Rc::ptr_eq(&before, &dom.cascaded_maps(island)));
        assert_eq!(font, dom.font_px(island));
        assert_style_values_match_cold(&mut dom);
        dom.set_text(clock, "");
        assert_eq!(dom.computed_value(island, "color").as_deref(), Some("red"));
        assert_style_values_match_cold(&mut dom);
    }

    #[test]
    fn local_style_invalidation_preserves_inheritance_and_relational_dependencies() {
        let html = r#"<style>
            #parent { --size:12px; color:green }
            #parent.active { --size:24px; color:blue; text-decoration:underline }
            #leaf { font-size:var(--size); width:2em; line-height:150% }
            #parent.active + #other .desc { color:purple }
            body:has(#clock:empty) #other { --size:31px }
            #other { font-size:var(--size, 15px) }
        </style><div id=parent><span id=leaf>leaf</span><span id=clock>tick</span></div>
        <aside id=other><b class=desc>other</b></aside>"#;
        let mut dom = Dom::parse_document(html);
        assert_style_values_match_cold(&mut dom);
        for class in ["active", "", "active"] {
            dom.set_attr(dom.get_by_id("parent").unwrap(), "class", class);
            assert_style_values_match_cold(&mut dom);
        }
        for text in ["", "tock", " ", "tick"] {
            dom.set_text(dom.get_by_id("clock").unwrap(), text);
            assert_style_values_match_cold(&mut dom);
        }
        let leaf = dom.get_by_id("leaf").unwrap();
        let other = dom.get_by_id("other").unwrap();
        dom.append(other, leaf);
        assert_style_values_match_cold(&mut dom);
    }

    fn assert_matches_full_scan(dom: &Dom) {
        let index = dom.style_index();
        for node in dom.live_ids() {
            if dom.tag_name(node).is_none() {
                continue;
            }
            let scope = dom.tree_scope(node);
            let expected = index
                .scopes
                .get(&scope)
                .map(|rules| {
                    rules
                        .iter()
                        .enumerate()
                        .filter(|(_, rule)| {
                            dom.matches_complex(node, &rule.selector.0, None)
                                && (rule_pseudo(rule).is_some()
                                    || rule
                                        .containers
                                        .iter()
                                        .all(|query| query.matches(dom, node, false)))
                        })
                        .map(|(index, _)| index as u32)
                        .collect::<Vec<_>>()
                })
                .unwrap_or_default();
            assert_eq!(
                *dom.matched_rules(node),
                expected,
                "stale selector matches at node {node}"
            );
        }
    }

    fn cached(dom: &Dom, id: &str) -> std::rc::Rc<Vec<u32>> {
        let node = dom.get_by_id(id).unwrap();
        let _ = dom.matched_rules(node);
        dom.selector_cache
            .borrow()
            .get(node, dom.selector_epoch)
            .unwrap()
            .clone()
    }

    #[test]
    fn class_invalidation_uses_changed_tokens_without_unrelated_sibling_dependencies() {
        let mut dom = Dom::parse_document(
            "<!doctype html><style>.unrelated + div {height:70px}.panel.open{height:30px}.panel:not(.open){height:10px}</style><main><div id=panel class=panel></div><div id=stable>stable</div></main>",
        );
        let panel = dom.get_by_id("panel").unwrap();
        let stable = cached(&dom, "stable");
        for class in [
            "panel open",
            "panel\topen open",
            "panel OPEN",
            "panel",
            "unrelated",
        ] {
            dom.set_attr(panel, "class", class);
            assert_matches_full_scan(&dom);
            if class != "unrelated" {
                assert!(
                    std::rc::Rc::ptr_eq(&stable, &cached(&dom, "stable")),
                    "{class}"
                );
                assert_eq!(
                    dom.computed_value_resolved(panel, "height").as_deref(),
                    Some(if class.split_ascii_whitespace().any(|c| c == "open") {
                        "30px"
                    } else {
                        "10px"
                    })
                );
            } else {
                assert_eq!(
                    dom.computed_value_resolved(dom.get_by_id("stable").unwrap(), "height")
                        .as_deref(),
                    Some("70px")
                );
            }
        }
        dom.remove_attr(panel, "class");
        assert_matches_full_scan(&dom);
        assert_eq!(
            dom.computed_value_resolved(dom.get_by_id("stable").unwrap(), "height"),
            None
        );
    }

    #[test]
    fn class_invalidation_preserves_raw_relational_and_filtered_index_dependencies() {
        for rule in [
            "[class='a b'] + div {width:12px}",
            ".root:has(.hit) .target{height:34px}",
            "div:nth-child(2 of .hit) .target{width:56px}",
            ":is(.on,.off) ~ div .target{margin-top:7px}",
        ] {
            let mut dom = Dom::parse_document(&format!(
                "<!doctype html><style>{rule}</style><main class=root><div id=first class=hit></div><div id=second class=hit><span class=target></span></div><div class=target></div></main>"
            ));
            let first = dom.get_by_id("first").unwrap();
            let second = dom.get_by_id("second").unwrap();
            for class in ["a b", "b a", "hit on", "off", "", "hit"] {
                dom.set_attr(first, "class", class);
                assert_matches_full_scan(&dom);
                assert_eq!(
                    dom.computed_value_resolved(second, "width").as_deref(),
                    if class == "a b" && rule.starts_with("[class") {
                        Some("12px")
                    } else {
                        None
                    }
                );
            }
            dom.remove_attr(first, "class");
            dom.remove_attr(second, "class");
            assert_matches_full_scan(&dom);
        }
    }

    #[test]
    fn unrelated_relational_anchors_preserve_styles_during_text_measurement() {
        let mut dom = Dom::parse_document(
            "<style>.dialog:has(.drop) .label{color:red}\
             #tools:has(> [data-active]){width:60px}\
             .previous:has(~ .current){height:35px}</style>\
             <main><form id=form><input id=input></form><aside id=stable>kept</aside></main>\
             <section><div class=dialog><i class=label>label</i></div>\
             <div id=tools></div><div class=previous></div><div></div></section>",
        );
        let before = cached(&dom, "stable");
        let form = dom.get_by_id("form").unwrap();
        let measure = dom.create_element("span");
        dom.set_text(measure, "measured text");
        dom.set_attr(measure, "class", "measurement");
        dom.append(form, measure);
        assert!(std::rc::Rc::ptr_eq(&before, &cached(&dom, "stable")));
        dom.set_attr(measure, "class", "drop current");
        dom.set_attr(measure, "data-active", "");
        assert!(std::rc::Rc::ptr_eq(&before, &cached(&dom, "stable")));
        assert_matches_full_scan(&dom);
        dom.detach(measure);
        assert!(std::rc::Rc::ptr_eq(&before, &cached(&dom, "stable")));
        assert_style_values_match_cold(&mut dom);
    }

    #[test]
    fn static_relational_arguments_only_invalidate_relevant_element_mutations() {
        // Selectors 4 #relational and CSS Cascade 5 #filtering. A static
        // descendant path can gain or lose matches in a moved subtree,
        // including on an ancestor that applies declarations elsewhere.
        let mut dom = Dom::parse_document(
            "<!doctype html><style>\
             html:has(.print) #stable{color:red}\
             html:has(> body .attachment > :is(i,em).ready) #stable{width:24px}\
             body:has(> [data-mode=on i]) #stable{height:8px}\
             html:not(:has(#blocked)) #stable{padding-left:7px}\
             </style><body id=body><p id=editor>content</p><aside id=stable>stable</aside>",
        );
        let editor = dom.get_by_id("editor").unwrap();
        let body = dom.get_by_id("body").unwrap();
        let retained = cached(&dom, "stable");
        let probe = dom.create_element("span");
        dom.set_attr(probe, "class", "printer");
        dom.append(editor, probe);
        assert!(std::rc::Rc::ptr_eq(&retained, &cached(&dom, "stable")));
        dom.detach(probe);
        assert!(std::rc::Rc::ptr_eq(&retained, &cached(&dom, "stable")));

        let branch = dom.create_element("span");
        let marker = dom.create_element("em");
        dom.set_attr(branch, "class", "attachment");
        dom.set_attr(branch, "data-mode", "ON");
        dom.set_attr(marker, "class", "printer print ready");
        dom.set_attr(marker, "id", "blocked");
        dom.append(branch, marker);
        dom.append(editor, branch);
        assert_eq!(value_of(&dom, "stable", "color").as_deref(), Some("red"));
        assert_eq!(value_of(&dom, "stable", "width").as_deref(), Some("24px"));
        assert_ne!(value_of(&dom, "stable", "height").as_deref(), Some("8px"));
        assert_ne!(
            value_of(&dom, "stable", "padding-left").as_deref(),
            Some("7px")
        );
        assert_matches_full_scan(&dom);
        assert_style_values_match_cold(&mut dom);

        // Moving the same subtree creates a new direct-child match. Replace
        // all reports the old roots too, even after they are unlinked.
        dom.append(body, branch);
        assert_eq!(value_of(&dom, "stable", "height").as_deref(), Some("8px"));
        assert_matches_full_scan(&dom);
        dom.append(editor, branch);
        dom.replace_all_children(editor, vec![probe]);
        assert_ne!(value_of(&dom, "stable", "color").as_deref(), Some("red"));
        assert_ne!(value_of(&dom, "stable", "width").as_deref(), Some("24px"));
        assert_ne!(value_of(&dom, "stable", "height").as_deref(), Some("8px"));
        assert_eq!(
            value_of(&dom, "stable", "padding-left").as_deref(),
            Some("7px")
        );
        assert_matches_full_scan(&dom);
        assert_style_values_match_cold(&mut dom);
    }

    #[test]
    fn downward_has_restyles_possible_following_siblings() {
        let mut dom = Dom::parse_document(
            r#"<!doctype html><style>
              :has(div.note:not([role=group])) ~ :is(.following, [data-watch])::before { content:'ready' }
              :has(div.note) + #adjacent { width:27px }
              </style><main id=main><section id=anchor><p id=editor>text</p></section>
              <!-- non-element siblings do not change adjacency --> text
              <article id=adjacent></article><aside id=later data-watch></aside></main>
              <footer id=stable>kept</footer>"#,
        );
        let id = |dom: &Dom, name| dom.get_by_id(name).unwrap();
        let (editor, main, adjacent, later, stable) = (
            id(&dom, "editor"),
            id(&dom, "main"),
            id(&dom, "adjacent"),
            id(&dom, "later"),
            id(&dom, "stable"),
        );
        let retained = dom.cascaded_maps(stable);
        assert_eq!(dom.pseudo_content(later, PseudoEl::Before), None);
        let note = dom.create_element("div");
        dom.set_attr(note, "class", "note");
        dom.append(editor, note);
        assert_eq!(
            dom.pseudo_content(later, PseudoEl::Before).as_deref(),
            Some("ready")
        );
        assert_eq!(value_of(&dom, "adjacent", "width").as_deref(), Some("27px"));
        assert!(std::rc::Rc::ptr_eq(&retained, &dom.cascaded_maps(stable)));
        assert_matches_full_scan(&dom);

        // Edits to the siblings themselves still invalidate old and new
        // adjacency, while a later sibling still matches the `~` rule.
        let separator = dom.create_element("span");
        dom.insert_before(main, separator, Some(adjacent));
        assert_ne!(value_of(&dom, "adjacent", "width").as_deref(), Some("27px"));
        assert_eq!(
            dom.pseudo_content(later, PseudoEl::Before).as_deref(),
            Some("ready")
        );
        dom.detach(separator);
        assert_eq!(value_of(&dom, "adjacent", "width").as_deref(), Some("27px"));
        dom.detach(note);
        assert_eq!(dom.pseudo_content(later, PseudoEl::Before), None);
        assert_ne!(value_of(&dom, "adjacent", "width").as_deref(), Some("27px"));
        assert_matches_full_scan(&dom);
        assert_style_values_match_cold(&mut dom);
    }

    #[test]
    fn downward_has_restyles_surviving_descendant_subjects_across_scopes() {
        let mut dom = Dom::parse_document(
            r#"<!doctype html><style>
              .subject:is(.group:has(:focus-visible) > .box .subject) {width:29px}
              </style><section class=group>
              <input id=focus><div id=left class=box><span id=stable>kept</span></div>
              <div id=host></div></section>
              <section class=group><div id=right class=box></div></section>"#,
        );
        let id = |dom: &Dom, name| dom.get_by_id(name).unwrap();
        let (focus, left, right, host, stable) = (
            id(&dom, "focus"),
            id(&dom, "left"),
            id(&dom, "right"),
            id(&dom, "host"),
            id(&dom, "stable"),
        );
        let shadow = dom.attach_shadow(host);
        let subject = dom.create_element("span");
        dom.set_attr(subject, "class", "subject");
        dom.append(shadow, subject);
        let document = dom.document();
        dom.set_system_focus(true);
        dom.set_focused_area(document, Some(focus));
        assert!(dom.style_view().matches_focus_visible(focus));
        let retained = dom.cascaded_maps(stable);
        let unrelated = dom.create_element("span");
        dom.append(left, unrelated);
        assert!(std::rc::Rc::ptr_eq(&retained, &dom.cascaded_maps(stable)));
        assert_ne!(
            dom.computed_value(subject, "width").as_deref(),
            Some("29px")
        );

        dom.append(left, subject);
        assert_eq!(
            dom.computed_value(subject, "width").as_deref(),
            Some("29px")
        );
        dom.append(right, subject);
        assert_ne!(
            dom.computed_value(subject, "width").as_deref(),
            Some("29px")
        );
        dom.append(left, subject);
        assert_eq!(
            dom.computed_value(subject, "width").as_deref(),
            Some("29px")
        );
        dom.set_focused_area(document, None);
        assert_ne!(
            dom.computed_value(subject, "width").as_deref(),
            Some("29px")
        );
        dom.set_focused_area(document, Some(focus));
        dom.append(shadow, subject);
        assert_ne!(
            dom.computed_value(subject, "width").as_deref(),
            Some("29px")
        );
        assert_matches_full_scan(&dom);
        assert_style_values_match_cold(&mut dom);
    }

    #[test]
    fn removed_relational_subject_can_still_change_an_outer_sibling() {
        let mut dom = Dom::parse_document(
            r#"<!doctype html><style>
              :is(.group:has(.state) .bridge) ~ #target {height:19px}
              </style><section class=group><i class=state></i>
              <div id=parent><b class=bridge id=bridge></b><span id=target></span></div></section>"#,
        );
        let parent = dom.get_by_id("parent").unwrap();
        let bridge = dom.get_by_id("bridge").unwrap();
        let target = dom.get_by_id("target").unwrap();
        assert_eq!(value_of(&dom, "target", "height").as_deref(), Some("19px"));
        dom.replace_all_children(parent, vec![target]);
        assert_ne!(value_of(&dom, "target", "height").as_deref(), Some("19px"));
        dom.insert_before(parent, bridge, Some(target));
        assert_eq!(value_of(&dom, "target", "height").as_deref(), Some("19px"));
        assert_matches_full_scan(&dom);
        assert_style_values_match_cold(&mut dom);
    }

    #[test]
    fn static_logical_ancestors_in_relational_arguments_preserve_unrelated_styles() {
        let mut dom = Dom::parse_document(
            r#"<!doctype html><style>
             .workspace:has([data-divider]:not([data-inactive] *)) #status {width:24px}
             .workspace:has(> :is(#active, #inactive) > :where([data-inactive] i, b).marker) #status {height:8px}
             </style>
             <main class=workspace>
               <section id=active><p id=editor>editable</p></section>
               <section id=inactive data-inactive></section>
               <output id=status>status</output>
             </main>"#,
        );
        let editor = dom.get_by_id("editor").unwrap();
        let active = dom.get_by_id("active").unwrap();
        let inactive = dom.get_by_id("inactive").unwrap();
        let matches = |dom: &Dom, has_width, has_height| {
            assert_eq!(
                value_of(dom, "status", "width").as_deref() == Some("24px"),
                has_width
            );
            assert_eq!(
                value_of(dom, "status", "height").as_deref() == Some("8px"),
                has_height
            );
        };
        matches(&dom, false, false);
        let cached_status = cached(&dom, "status");
        let spacer = dom.create_element("span");
        dom.append(editor, spacer);
        assert!(std::rc::Rc::ptr_eq(&cached_status, &cached(&dom, "status")));
        dom.detach(spacer);
        assert!(std::rc::Rc::ptr_eq(&cached_status, &cached(&dom, "status")));

        let divider = dom.create_element("i");
        dom.set_attr(divider, "data-divider", "");
        dom.set_attr(divider, "class", "marker");
        dom.append(inactive, divider);
        matches(&dom, false, true);
        dom.append(active, divider);
        matches(&dom, true, false);
        dom.set_attr(active, "data-inactive", "");
        matches(&dom, false, true);
        dom.remove_attr(active, "data-inactive");
        matches(&dom, true, false);
        assert_matches_full_scan(&dom);
        assert_style_values_match_cold(&mut dom);
        dom.replace_all_children(active, vec![spacer]);
        matches(&dom, false, false);
        assert_matches_full_scan(&dom);
        assert_style_values_match_cold(&mut dom);
    }

    #[test]
    fn relational_checks_retain_unrelated_styles_when_a_row_is_appended() {
        let mut dom = Dom::parse_document(&format!(
            "<style>:root:has(.notice) #stable{{width:24px}}\
             :root:has(.banner) #stable{{height:48px}}</style>\
             <aside id=stable>stable</aside>{}<main id=feed>{}</main>",
            // Rechecking both keys at every level would exhaust the budget.
            "<div>".repeat(96),
            "<article><div>Card</div></article>".repeat(200)
        ));
        let feed = dom.get_by_id("feed").unwrap();
        let row = dom.create_element("section");
        for _ in 0..128 {
            let card = dom.create_element("article");
            dom.append(row, card);
        }
        let style = cached(&dom, "stable");
        dom.append(feed, row);
        assert!(std::rc::Rc::ptr_eq(&style, &cached(&dom, "stable")));
        dom.detach(row);
        assert!(std::rc::Rc::ptr_eq(&style, &cached(&dom, "stable")));

        // A necessary key at the very end of a batch must still be seen.
        let notice = dom.create_element("span");
        dom.set_attr(notice, "class", "notice");
        dom.append(row, notice);
        dom.append(feed, row);
        assert_eq!(value_of(&dom, "stable", "width").as_deref(), Some("24px"));
        dom.detach(row);
        assert_ne!(value_of(&dom, "stable", "width").as_deref(), Some("24px"));
        assert_style_values_match_cold(&mut dom);
    }

    #[test]
    fn static_relational_proofs_preserve_structural_and_unbounded_fallbacks() {
        let document = |argument| {
            Dom::parse_document(&format!(
                "<style>html:has({argument}) #stable{{width:24px}}</style>\
                 <div id=editor><i class='hit head' id=head></i><i class=tail id=tail></i></div>\
                 <aside id=stable>stable</aside>"
            ))
        };
        let matched = |dom: &Dom| value_of(dom, "stable", "width").as_deref() == Some("24px");
        for (argument, parent, before) in [
            ("#editor > .hit:first-child", "editor", Some("head")),
            ("#editor > .head + .tail", "editor", Some("tail")),
            ("#editor > .hit:empty", "head", None),
        ] {
            let mut dom = document(argument);
            assert!(matched(&dom), "{argument}");
            let parent = dom.get_by_id(parent).unwrap();
            let before = before.map(|id| dom.get_by_id(id).unwrap());
            let other = dom.create_element("span");
            dom.insert_before(parent, other, before);
            assert!(!matched(&dom), "{argument}");
            assert_matches_full_scan(&dom);
            assert_style_values_match_cold(&mut dom);
        }

        let mut dom = document(":is([data-a], .alternative)");
        assert!(!matched(&dom));
        let alternative = dom.create_element("span");
        dom.set_attr(alternative, "class", "alternative");
        dom.append(dom.get_by_id("editor").unwrap(), alternative);
        assert!(matched(&dom));
        assert_matches_full_scan(&dom);

        let mut dom = document("[data-late]");
        assert!(!matched(&dom));
        let branch = dom.create_element("span");
        for _ in 0..33 {
            let child = dom.create_element("span");
            dom.append(branch, child);
        }
        let late = dom.create_element("span");
        dom.set_attr(late, "data-late", "");
        dom.append(branch, late);
        dom.append(dom.get_by_id("editor").unwrap(), branch);
        assert!(matched(&dom));
        assert_matches_full_scan(&dom);
        assert_style_values_match_cold(&mut dom);
    }

    #[test]
    fn relational_anchor_alternatives_and_parent_keys_confine_restyles() {
        let mut dom = Dom::parse_document(
            "<!doctype html><style>\
             :is(ul, ol):has(li:only-child) > li{width:24px}\
             .tabs > :has(+ .current .marker){height:8px}\
             .tabs > div:has(+ .current .marker){width:13px}\
             </style><ul id=list><li id=entry>one</li></ul>\
             <section class=tabs id=tabs><div id=previous>previous</div><div id=current class=current></div></section>\
             <div>unrelated preceding div</div><main id=editor>content</main><aside id=stable>stable</aside>",
        );
        assert_eq!(value_of(&dom, "entry", "width").as_deref(), Some("24px"));
        let check_peer = |dom: &Dom, expected| {
            for (property, value) in [("height", "8px"), ("width", "13px")] {
                assert_eq!(
                    value_of(dom, "previous", property).as_deref() == Some(value),
                    expected
                );
            }
        };
        check_peer(&dom, false);
        let editor = dom.get_by_id("editor").unwrap();
        let retained = cached(&dom, "stable");
        let probe = dom.create_element("span");
        dom.append(editor, probe);
        assert!(std::rc::Rc::ptr_eq(&retained, &cached(&dom, "stable")));
        dom.detach(probe);
        assert!(std::rc::Rc::ptr_eq(&retained, &cached(&dom, "stable")));

        let entry = dom.create_element("li");
        dom.append(dom.get_by_id("list").unwrap(), entry);
        assert_ne!(value_of(&dom, "entry", "width").as_deref(), Some("24px"));
        dom.detach(entry);
        assert_eq!(value_of(&dom, "entry", "width").as_deref(), Some("24px"));

        dom.set_attr(probe, "class", "marker");
        let current = dom.get_by_id("current").unwrap();
        dom.append(current, probe);
        check_peer(&dom, true);
        dom.append(editor, current);
        check_peer(&dom, false);
        dom.append(dom.get_by_id("tabs").unwrap(), current);
        check_peer(&dom, true);
        dom.detach(probe);
        check_peer(&dom, false);
        assert_matches_full_scan(&dom);
        assert_style_values_match_cold(&mut dom);
    }

    #[test]
    fn descendant_context_limits_has_restyles_without_losing_nearby_matches() {
        let mut dom = Dom::parse_document(
            "<style>.panel :where(span,div):has(button,.flag) {padding-left:19px}
             .panel div:has(button) + output {color:red}</style>
             <div><aside id=stable>untouched</aside>
             <section id=panel class=panel><article><div id=box></div><output id=out></output>
             </article></section><div id=other></div></div>",
        );
        let panel = dom.get_by_id("panel").unwrap();
        let target = dom.get_by_id("box").unwrap();
        let other = dom.get_by_id("other").unwrap();
        let button = dom.create_element("button");
        let active = |dom: &Dom| {
            value_of(dom, "box", "padding-left").as_deref() == Some("19px")
                && value_of(dom, "out", "color").as_deref() == Some("red")
        };
        let stable = cached(&dom, "stable");
        dom.append(other, button);
        assert!(std::rc::Rc::ptr_eq(&stable, &cached(&dom, "stable")));
        dom.append(target, button);
        assert!(active(&dom));
        assert!(std::rc::Rc::ptr_eq(&stable, &cached(&dom, "stable")));
        dom.remove_attr(panel, "class");
        assert!(!active(&dom));
        assert_matches_full_scan(&dom);
        dom.set_attr(panel, "class", "panel");
        assert!(active(&dom));
        dom.detach(button);
        assert!(!active(&dom));
        assert_matches_full_scan(&dom);

        // Exhausting the ancestor search budget must retain the restyle.
        let mut branch = panel;
        for _ in 0..40 {
            let section = dom.create_element("section");
            dom.append(branch, section);
            branch = section;
        }
        dom.append(branch, target);
        assert_ne!(
            value_of(&dom, "box", "padding-left").as_deref(),
            Some("19px")
        );
        dom.append(target, button);
        assert_eq!(
            value_of(&dom, "box", "padding-left").as_deref(),
            Some("19px")
        );
        assert_matches_full_scan(&dom);
        assert_style_values_match_cold(&mut dom);
    }

    #[test]
    fn nested_has_keeps_alternative_subject_and_direct_parent_constraints() {
        let mut dom = Dom::parse_document(
            "<style>
             :where([data-card], :is(.list, .grid) > *):not(:has(:not(.allowed))){width:17px}
             :is(.list > *):has(:first-child){height:23px}
             :is(.badge, .grid > p):not(:has(:first-child)){color:red}
             </style>
             <section class=list><p id=row></p></section>
             <section class=grid><p id=tile></p></section>
             <div id=card data-card class=badge></div>
             <main><div><p id=editor></p></div></main><aside id=stable>stable</aside>",
        );
        let stable = cached(&dom, "stable");
        let editor = dom.get_by_id("editor").unwrap();
        let child = dom.create_element("br");
        dom.append(editor, child);
        assert!(std::rc::Rc::ptr_eq(&stable, &cached(&dom, "stable")));
        dom.detach(child);
        assert!(std::rc::Rc::ptr_eq(&stable, &cached(&dom, "stable")));
        for id in ["card", "tile", "row"] {
            let node = dom.get_by_id(id).unwrap();
            assert_eq!(value_of(&dom, id, "width").as_deref(), Some("17px"));
            dom.append(node, child);
            assert_ne!(value_of(&dom, id, "width").as_deref(), Some("17px"));
            if id == "row" {
                assert_eq!(value_of(&dom, id, "height").as_deref(), Some("23px"));
            } else {
                assert_ne!(value_of(&dom, id, "color").as_deref(), Some("red"));
            }
            assert_matches_full_scan(&dom);
            dom.detach(child);
            assert_eq!(value_of(&dom, id, "width").as_deref(), Some("17px"));
            if id != "row" {
                assert_eq!(value_of(&dom, id, "color").as_deref(), Some("red"));
            }
            assert_style_values_match_cold(&mut dom);
        }
    }

    #[test]
    fn popover_relational_dependencies_keep_child_list_edits_local() {
        let mut dom = Dom::parse_document(
            "<!doctype html><style>\
             .toolbar:has(> [data-trigger] + [popover]:popover-open,\
                          > div > [data-trigger] + [popover]:popover-open) > output{width:24px}\
             [data-trigger]:has(+ [popover]:popover-open){height:8px}\
             </style>\
             <section id=toolbar class=toolbar>\
               <button id=direct data-trigger></button><div id=popup popover=hint></div>\
               <div id=wrapper><button id=nested data-trigger></button></div><output id=status></output>\
             </section>\
             <main id=editor><p>text</p></main><aside id=stable><span>unrelated</span></aside>",
        );
        let node = |dom: &Dom, id| dom.get_by_id(id).unwrap();
        let popup = node(&dom, "popup");
        let toolbar = node(&dom, "toolbar");
        let wrapper = node(&dom, "wrapper");
        let editor = node(&dom, "editor");
        let matches = |dom: &Dom, control, open| {
            assert_eq!(
                value_of(dom, "status", "width").as_deref() == Some("24px"),
                open
            );
            assert_eq!(
                value_of(dom, control, "height").as_deref() == Some("8px"),
                open
            );
            assert_matches_full_scan(dom);
        };
        matches(&dom, "direct", false);
        dom.set_popover_open(popup, true);
        matches(&dom, "direct", true);

        // An unrelated insertion or removal outside a possible anchor keeps
        // independent selector results even while the popover is showing.
        let independent = cached(&dom, "stable");
        let spacer = dom.create_element("span");
        dom.append(editor, spacer);
        assert!(std::rc::Rc::ptr_eq(&independent, &cached(&dom, "stable")));
        dom.detach(spacer);
        assert!(std::rc::Rc::ptr_eq(&independent, &cached(&dom, "stable")));

        dom.insert_before(toolbar, spacer, Some(popup));
        matches(&dom, "direct", false);
        dom.detach(spacer);
        matches(&dom, "direct", true);

        // Removing and reinserting the popover runs HTML's removal cleanup;
        // reopening under the wrapper exercises the second relative path.
        dom.append(wrapper, popup);
        assert!(!dom.is_popover_showing(popup));
        matches(&dom, "nested", false);
        dom.set_popover_open(popup, true);
        matches(&dom, "nested", true);
        assert_ne!(value_of(&dom, "direct", "height").as_deref(), Some("8px"));
        dom.insert_before(wrapper, spacer, Some(popup));
        matches(&dom, "nested", false);
        dom.detach(spacer);
        matches(&dom, "nested", true);
        dom.set_popover_open(popup, false);
        matches(&dom, "nested", false);
        assert_style_values_match_cold(&mut dom);
    }

    fn focus(dom: &mut Dom, id: Option<&str>) {
        let target = id.map(|id| dom.get_by_id(id).unwrap());
        dom.set_focused_area(DOCUMENT, target);
    }

    fn value_of(dom: &Dom, id: &str, property: &str) -> Option<String> {
        dom.computed_value_resolved(dom.get_by_id(id).unwrap(), property)
    }

    #[test]
    fn live_state_routes_reject_nonmatching_logical_guards_before_visiting_descendants() {
        use std::fmt::Write;

        let mut html = String::from("<style>");
        for index in 0..24 {
            write!(
                html,
                ".item-{index}:is(:where(.absent,.group-{index}):active :where(.item-{index})){{width:9px}}\
                 .item-{index}:is(:where(.group-{index}):focus-within :where(.item-{index})){{height:11px}}"
            )
            .unwrap();
        }
        for index in 0..44 {
            write!(
                html,
                ".item-{index}:is(:where(.group-{index}):has(:focus) :where(.item-{index})){{margin-top:21px}}"
            )
            .unwrap();
        }
        html.push_str("</style><aside id=stable>");
        html.push_str(&"<span></span>".repeat(300));
        html.push_str("</aside><div class=group-0><div id=item class=item-0></div>");
        html.push_str(&"<div>".repeat(56));
        html.push_str("<input id=field>");
        html.push_str(&"</div>".repeat(57));
        let mut dom = Dom::parse_document(&html);
        let stable = cached(&dom, "stable");
        let epoch = dom.style_value_epoch;
        let field = dom.get_by_id("field");

        dom.set_active_element(field);
        dom.set_focused_area(DOCUMENT, field);
        assert_eq!(dom.style_value_epoch, epoch);
        assert!(std::rc::Rc::ptr_eq(&stable, &cached(&dom, "stable")));
        assert_eq!(value_of(&dom, "item", "width").as_deref(), Some("9px"));
        assert_eq!(value_of(&dom, "item", "height").as_deref(), Some("11px"));
        assert_eq!(
            value_of(&dom, "item", "margin-top").as_deref(),
            Some("21px")
        );
        assert_eq!(
            value_of(&dom, "field", "outline-style").as_deref(),
            Some("auto")
        );
        assert_matches_full_scan(&dom);

        dom.set_active_element(None);
        dom.set_focused_area(DOCUMENT, None);
        assert_eq!(dom.style_value_epoch, epoch);
        assert!(std::rc::Rc::ptr_eq(&stable, &cached(&dom, "stable")));
        assert_ne!(value_of(&dom, "item", "width").as_deref(), Some("9px"));
        assert_ne!(value_of(&dom, "item", "height").as_deref(), Some("11px"));
        assert_ne!(
            value_of(&dom, "item", "margin-top").as_deref(),
            Some("21px")
        );
        assert_matches_full_scan(&dom);
        assert_style_values_match_cold(&mut dom);
    }

    #[test]
    fn logical_route_guards_preserve_alternatives_and_class_changes() {
        let mut dom = Dom::parse_document(
            "<style>\
             :where(.group):focus-within .item{height:19px}\
             :is(.absent, .wrapper > .group):focus-within .item{width:17px}\
             :is(.absent, [data-special]):focus-within .item{padding-left:29px}\
             :not(.blocked):focus-within > .item{color:red}\
             section:has(:is(.focusable):focus) .item{margin-top:23px}\
             </style><main class=wrapper><section id=group class=group data-special>\
             <input id=field class=focusable><div class=item id=item></div></section></main>",
        );
        let group = dom.get_by_id("group").unwrap();
        let field = dom.get_by_id("field").unwrap();
        assert_matches_full_scan(&dom);
        dom.set_focused_area(DOCUMENT, Some(field));
        let value = |dom: &Dom, property| value_of(dom, "item", property);
        assert_eq!(value(&dom, "height").as_deref(), Some("19px"));
        assert_eq!(value(&dom, "width").as_deref(), Some("17px"));
        assert_eq!(value(&dom, "padding-left").as_deref(), Some("29px"));
        assert_eq!(value(&dom, "color").as_deref(), Some("red"));
        assert_eq!(value(&dom, "margin-top").as_deref(), Some("23px"));
        assert_matches_full_scan(&dom);

        dom.set_attr(group, "class", "blocked");
        dom.set_attr(field, "class", "");
        assert_ne!(value(&dom, "height").as_deref(), Some("19px"));
        assert_ne!(value(&dom, "width").as_deref(), Some("17px"));
        assert_eq!(value(&dom, "padding-left").as_deref(), Some("29px"));
        assert_ne!(value(&dom, "color").as_deref(), Some("red"));
        assert_ne!(value(&dom, "margin-top").as_deref(), Some("23px"));
        assert_matches_full_scan(&dom);

        dom.set_attr(group, "class", "group");
        dom.set_attr(field, "class", "focusable");
        assert_eq!(value(&dom, "height").as_deref(), Some("19px"));
        assert_eq!(value(&dom, "width").as_deref(), Some("17px"));
        assert_eq!(value(&dom, "color").as_deref(), Some("red"));
        assert_eq!(value(&dom, "margin-top").as_deref(), Some("23px"));
        assert_style_values_match_cold(&mut dom);
    }

    #[test]
    fn focus_changes_restyle_only_focus_dependent_subjects() {
        // Speedometer TodoMVC's `.todo-area :focus` and `.toggle:focus + label`,
        // plus :focus-within ancestors, :has() anchors and :nth-child(of S).
        let mut dom = Dom::parse_document(
            "<style>.area :focus{width:11px}\
             .toggle:focus + label{width:12px}\
             .form:focus-within .hint{color:red}\
             .form:focus-within{height:13px}\
             .card:has(input:focus) .title{width:14px}\
             li:nth-child(1 of .done:focus-within) span{color:green}\
             .form :not(:focus){padding-left:3px}</style>\
             <section class=area id=area>\
             <form class=form id=form><input id=a class=toggle><label id=la>a</label>\
             <p class=hint id=hint>hint</p><input id=b></form>\
             <div class=card id=card><input id=c><b class=title id=title>t</b></div>\
             <ul><li id=li1>x</li><li class=done id=li2><span id=span2>s</span><input id=d></li></ul>\
             </section>\
             <aside id=stable><span id=stable_child>independent</span></aside>",
        );
        assert_matches_full_scan(&dom);
        let stable = cached(&dom, "stable_child");
        let epoch = dom.style_value_epoch;
        let check = |dom: &mut Dom, stable: &std::rc::Rc<Vec<u32>>| {
            assert_eq!(dom.style_value_epoch, epoch, "focus expired every style");
            assert!(std::rc::Rc::ptr_eq(stable, &cached(dom, "stable_child")));
            assert_matches_full_scan(dom);
        };

        focus(&mut dom, Some("a"));
        assert_eq!(value_of(&dom, "a", "width").as_deref(), Some("11px"));
        assert_eq!(value_of(&dom, "la", "width").as_deref(), Some("12px"));
        assert_eq!(value_of(&dom, "hint", "color").as_deref(), Some("red"));
        assert_eq!(value_of(&dom, "form", "height").as_deref(), Some("13px"));
        assert_ne!(value_of(&dom, "a", "padding-left").as_deref(), Some("3px"));
        assert_eq!(value_of(&dom, "b", "padding-left").as_deref(), Some("3px"));
        check(&mut dom, &stable);

        // The form stays :focus-within, so its dependents keep their caches.
        let hint = dom.cascaded_maps(dom.get_by_id("hint").unwrap());
        focus(&mut dom, Some("b"));
        assert_ne!(value_of(&dom, "a", "width").as_deref(), Some("11px"));
        assert_eq!(value_of(&dom, "b", "width").as_deref(), Some("11px"));
        assert_ne!(value_of(&dom, "la", "width").as_deref(), Some("12px"));
        assert_eq!(value_of(&dom, "a", "padding-left").as_deref(), Some("3px"));
        assert_eq!(value_of(&dom, "hint", "color").as_deref(), Some("red"));
        assert!(std::rc::Rc::ptr_eq(
            &hint,
            &dom.cascaded_maps(dom.get_by_id("hint").unwrap())
        ));
        check(&mut dom, &stable);

        focus(&mut dom, Some("c"));
        assert_ne!(value_of(&dom, "hint", "color").as_deref(), Some("red"));
        assert_ne!(value_of(&dom, "form", "height").as_deref(), Some("13px"));
        assert_eq!(value_of(&dom, "title", "width").as_deref(), Some("14px"));
        check(&mut dom, &stable);

        focus(&mut dom, Some("d"));
        assert_ne!(value_of(&dom, "title", "width").as_deref(), Some("14px"));
        assert_eq!(value_of(&dom, "span2", "color").as_deref(), Some("green"));
        check(&mut dom, &stable);

        focus(&mut dom, None);
        assert_ne!(value_of(&dom, "span2", "color").as_deref(), Some("green"));
        assert_ne!(value_of(&dom, "d", "width").as_deref(), Some("11px"));
        check(&mut dom, &stable);
        assert_style_values_match_cold(&mut dom);
    }

    #[test]
    fn focus_leaving_a_removed_subtree_or_entering_a_navigable_container_restyles_ancestors() {
        let mut dom = Dom::parse_document(
            "<style>.wrap:focus-within .hint{color:red}iframe:focus{width:31px}\
             .wrap:focus-within{height:9px}</style>\
             <div class=wrap id=wrap><input id=a><iframe id=frame></iframe>\
             <p class=hint id=hint>h</p></div><div id=other><input id=b></div>",
        );
        let red = |dom: &Dom| value_of(dom, "hint", "color").as_deref() == Some("red");
        focus(&mut dom, Some("a"));
        assert!(red(&dom));
        // HTML #selector-focus excludes navigable containers, so neither
        // the iframe nor its ancestors match while it is the focused area.
        focus(&mut dom, Some("frame"));
        assert!(!red(&dom));
        assert_ne!(value_of(&dom, "frame", "width").as_deref(), Some("31px"));
        assert_ne!(value_of(&dom, "wrap", "height").as_deref(), Some("9px"));
        focus(&mut dom, Some("a"));
        assert!(red(&dom));
        assert_matches_full_scan(&dom);
        // Removal runs the focus fixup steps before unlinking.
        let a = dom.get_by_id("a").unwrap();
        dom.detach(a);
        assert_eq!(dom.focused_area(DOCUMENT), None);
        assert!(!red(&dom));
        assert_ne!(value_of(&dom, "wrap", "height").as_deref(), Some("9px"));
        focus(&mut dom, Some("b"));
        assert!(!red(&dom));
        assert_matches_full_scan(&dom);
        assert_style_values_match_cold(&mut dom);
    }

    #[test]
    fn fragment_navigation_restyles_only_target_subjects() {
        let mut dom = Dom::parse_document(
            "<style>:target{width:21px}:target + p{color:red}\
             section:has(> :target) h2{color:green}\
             p:not(:target){padding-left:2px}</style>\
             <section id=s1><h2 id=h1>a</h2><p id=one>One</p><p id=after1>x</p></section>\
             <section id=s2><h2 id=h2>b</h2><p id=two>Two</p><p id=after2>y</p></section>\
             <aside id=stable><span id=stable_child>independent</span></aside>\
             <table id=hinted background=img/a.png><tr><td>t</td></tr></table>",
        );
        dom.set_doc_url(url::Url::parse("https://example.test/page/").ok());
        // HTML rendering, Tables: the background hint resolves against the
        // node document's base URL.
        let background = |dom: &Dom| {
            dom.computed_value(dom.get_by_id("hinted").unwrap(), "background-image")
                .unwrap_or_default()
        };
        assert!(background(&dom).contains("example.test/page/img/a.png"));
        assert_matches_full_scan(&dom);
        let stable = cached(&dom, "stable_child");
        let (values, sheets) = (dom.style_value_epoch, dom.style_epoch);
        let check = |dom: &Dom, stable: &std::rc::Rc<Vec<u32>>| {
            assert_eq!(dom.style_value_epoch, values, "expired every style");
            assert_eq!(dom.style_epoch, sheets, "reparsed the style sheets");
            assert!(std::rc::Rc::ptr_eq(stable, &cached(dom, "stable_child")));
            assert_matches_full_scan(dom);
        };

        // Fragment navigation: a fragment-only URL change resolves every
        // relative URL as before, and only the targets change state.
        dom.set_doc_url(url::Url::parse("https://example.test/page/#one").ok());
        dom.set_fragment_target(Some("one"));
        assert_eq!(value_of(&dom, "one", "width").as_deref(), Some("21px"));
        assert_eq!(value_of(&dom, "after1", "color").as_deref(), Some("red"));
        assert_eq!(value_of(&dom, "h1", "color").as_deref(), Some("green"));
        assert_ne!(
            value_of(&dom, "one", "padding-left").as_deref(),
            Some("2px")
        );
        assert!(background(&dom).contains("example.test/page/img/a.png"));
        check(&dom, &stable);

        dom.set_doc_url(url::Url::parse("https://example.test/page/#two").ok());
        dom.set_fragment_target(Some("two"));
        assert_ne!(value_of(&dom, "one", "width").as_deref(), Some("21px"));
        assert_ne!(value_of(&dom, "after1", "color").as_deref(), Some("red"));
        assert_ne!(value_of(&dom, "h1", "color").as_deref(), Some("green"));
        assert_eq!(
            value_of(&dom, "one", "padding-left").as_deref(),
            Some("2px")
        );
        assert_eq!(value_of(&dom, "two", "width").as_deref(), Some("21px"));
        assert_eq!(value_of(&dom, "after2", "color").as_deref(), Some("red"));
        assert_eq!(value_of(&dom, "h2", "color").as_deref(), Some("green"));
        check(&dom, &stable);

        dom.set_fragment_target(None);
        assert_ne!(value_of(&dom, "two", "width").as_deref(), Some("21px"));
        assert_ne!(value_of(&dom, "h2", "color").as_deref(), Some("green"));
        check(&dom, &stable);

        // Another resource changes every relative URL's base.
        dom.set_doc_url(url::Url::parse("https://example.test/other/#two").ok());
        assert_ne!(dom.style_epoch, sheets);
        assert!(background(&dom).contains("example.test/other/img/a.png"));
        assert_matches_full_scan(&dom);
        assert_style_values_match_cold(&mut dom);
    }

    #[test]
    fn focus_and_target_after_a_sheet_change_use_the_new_rules() {
        let mut dom = Dom::parse_document(
            "<style>.wrap:focus-within .hint{color:red}</style>\
             <div class=wrap id=wrap><input id=a><p class=hint id=hint>h</p></div>\
             <p id=goal>goal</p>",
        );
        assert_ne!(value_of(&dom, "hint", "color").as_deref(), Some("red"));
        // The rule index is stale until the next style query: focus builds
        // a current one for its proof, :target takes the complete fallback.
        let style = dom.create_element("style");
        dom.set_text(
            style,
            "#hint{width:5px}.wrap:focus-within{height:7px}:target{width:8px}",
        );
        dom.append(dom.get_by_id("wrap").unwrap(), style);
        focus(&mut dom, Some("a"));
        dom.set_fragment_target(Some("goal"));
        assert_eq!(value_of(&dom, "hint", "color").as_deref(), Some("red"));
        assert_eq!(value_of(&dom, "hint", "width").as_deref(), Some("5px"));
        assert_eq!(value_of(&dom, "wrap", "height").as_deref(), Some("7px"));
        assert_eq!(value_of(&dom, "goal", "width").as_deref(), Some("8px"));
        assert_matches_full_scan(&dom);
        assert_style_values_match_cold(&mut dom);
    }

    #[test]
    fn route_guards_need_their_ancestors_and_host_rules_their_own_shadow_tree() {
        // Selectors 4 #descendant-combinators: `.menu :focus` cannot match
        // an element without a `.menu` ancestor, whatever its focus. CSS
        // Shadow 1 #host-selector: `:host(.on)` is evaluated in the context
        // of the shadow tree holding it, so it cannot select another host.
        let mut dom = Dom::parse_document(
            "<style>.menu :focus{color:red} .menu :active{width:3px}</style>\
             <nav class=menu><a id=inside href=#>in</a></nav>\
             <main><a id=outside href=#>out</a><div id=a></div><div id=b></div></main>",
        );
        let (a, b) = (dom.get_by_id("a").unwrap(), dom.get_by_id("b").unwrap());
        let shadow_a = dom.attach_shadow(a);
        let style = dom.create_element("style");
        let css = dom.create_text(":host(.on) .x{color:rgb(0, 0, 255)}");
        dom.append(style, css);
        dom.append(shadow_a, style);
        let leaf = |dom: &mut Dom, shadow| {
            let span = dom.create_element("span");
            dom.set_attr(span, "class", "x");
            dom.append(shadow, span);
            span
        };
        let a_leaf = leaf(&mut dom, shadow_a);
        let shadow_b = dom.attach_shadow(b);
        let b_leaf = leaf(&mut dom, shadow_b);
        let selectors = |dom: &Dom, node| {
            let _ = dom.matched_rules(node);
            dom.selector_cache
                .borrow()
                .get(node, dom.selector_epoch)
                .unwrap()
                .clone()
        };
        assert_style_values_match_cold(&mut dom);

        let outside = dom.get_by_id("outside").unwrap();
        let before = selectors(&dom, outside);
        let outside_outline = |dom: &Dom| value_of(dom, "outside", "outline-style");
        assert_ne!(outside_outline(&dom).as_deref(), Some("auto"));
        focus(&mut dom, Some("outside"));
        dom.set_active_element(Some(outside));
        // HTML Rendering #phrasing-content-3: keyboard focus still
        // applies the UA outline, independently of the author rule guard.
        assert_eq!(outside_outline(&dom).as_deref(), Some("auto"));
        assert!(std::rc::Rc::ptr_eq(&before, &selectors(&dom, outside)));
        focus(&mut dom, Some("inside"));
        dom.set_active_element(dom.get_by_id("inside"));
        assert_ne!(outside_outline(&dom).as_deref(), Some("auto"));
        assert!(std::rc::Rc::ptr_eq(&before, &selectors(&dom, outside)));
        assert_eq!(value_of(&dom, "inside", "color").as_deref(), Some("red"));
        assert_eq!(value_of(&dom, "inside", "width").as_deref(), Some("3px"));
        assert_style_values_match_cold(&mut dom);

        let before = selectors(&dom, b_leaf);
        dom.set_attr(b, "class", "on");
        assert!(std::rc::Rc::ptr_eq(&before, &selectors(&dom, b_leaf)));
        assert_ne!(
            dom.computed_value_resolved(b_leaf, "color").as_deref(),
            Some("rgb(0, 0, 255)")
        );
        dom.set_attr(a, "class", "on");
        assert_eq!(
            dom.computed_value_resolved(a_leaf, "color").as_deref(),
            Some("rgb(0, 0, 255)")
        );
        assert_style_values_match_cold(&mut dom);
    }

    #[test]
    fn focus_in_a_shadow_including_tree_restyles_only_its_subjects() {
        // CSS Shadow 1 #host-selector, #slotted-pseudo: routes reach across
        // trees only through `:host()` and `::slotted()`, so focus moving
        // into or out of a shadow tree need not expire every style.
        let mut dom = Dom::parse_document(
            "<style>.wrap:focus-within .hint{color:red}</style>\
             <div class=wrap><input id=a><p class=hint id=hint>h</p></div><x-host id=host></x-host>\
             <aside><span id=stable>independent</span></aside>",
        );
        let host = dom.get_by_id("host").unwrap();
        let shadow = dom.attach_shadow(host);
        let inner = dom.create_element("button");
        dom.append(shadow, inner);
        assert_ne!(value_of(&dom, "hint", "color").as_deref(), Some("red"));
        let before = cached(&dom, "stable");
        let epoch = dom.style_value_epoch;
        focus(&mut dom, Some("a"));
        assert_eq!(dom.style_value_epoch, epoch);
        assert_eq!(value_of(&dom, "hint", "color").as_deref(), Some("red"));
        dom.set_focused_area(DOCUMENT, Some(inner));
        assert_eq!(dom.style_value_epoch, epoch);
        assert_ne!(value_of(&dom, "hint", "color").as_deref(), Some("red"));
        assert!(std::rc::Rc::ptr_eq(&before, &cached(&dom, "stable")));
        assert_matches_full_scan(&dom);
        assert_style_values_match_cold(&mut dom);
    }

    #[test]
    fn focus_states_inside_has_keep_unrelated_child_list_changes_local() {
        // YouTube's `ytd-app[masthead-hidden]:not(:has(#masthead-container:focus-within))`.
        let mut dom = Dom::parse_document(
            "<style>.app[hidden-top]:not(:has(#top:focus-within)) .content{color:red}\
             .card:has(a:focus) .title{width:20px}</style>\
             <main class=app hidden-top><div id=top><a id=link href=#>top</a></div>\
             <p class=content id=content>content</p></main>\
             <section id=list><div class=card><a id=card_link href=#>a</a><b class=title id=title>t</b></div></section>\
             <aside id=stable><span id=stable_child>independent</span></aside>",
        );
        let red = |dom: &Dom| {
            dom.computed_value_resolved(dom.get_by_id("content").unwrap(), "color")
                .as_deref()
                == Some("red")
        };
        assert!(red(&dom));
        let before = cached(&dom, "stable_child");
        let epoch = dom.style_value_epoch;
        let list = dom.get_by_id("list").unwrap();
        let row = dom.create_element("div");
        dom.set_text(row, "row");
        dom.append(list, row);
        dom.detach(row);
        assert_eq!(
            dom.style_value_epoch, epoch,
            "a child-list change expired the document"
        );
        assert!(std::rc::Rc::ptr_eq(&before, &cached(&dom, "stable_child")));
        assert_matches_full_scan(&dom);
        // Focus changes still restyle the anchors.
        dom.set_focused_area(DOCUMENT, dom.get_by_id("link"));
        assert!(!red(&dom));
        dom.set_focused_area(DOCUMENT, dom.get_by_id("card_link"));
        assert!(red(&dom));
        assert_eq!(
            dom.computed_value_resolved(dom.get_by_id("title").unwrap(), "width")
                .as_deref(),
            Some("20px")
        );
        assert_matches_full_scan(&dom);
        assert_style_values_match_cold(&mut dom);
    }

    #[test]
    fn checkbox_switch_updates_indeterminate_relational_selectors() {
        let mut dom = Dom::parse_document(
            "<!doctype html><style>input:indeterminate{width:91px}
             main:has(> input:indeterminate) + #status{color:green}
             main:has(> input:checked) + #status{height:28px}</style>
             <main><input type=checkbox checked id=box></main><div id=status></div>",
        );
        let id = dom.get_by_id("box").unwrap();
        dom.set_indeterminate(id, true);
        for switched in [false, true, false] {
            if switched {
                dom.set_attr(id, "switch", "false");
            } else {
                dom.remove_attr(id, "switch");
            }
            assert!(dom.indeterminate(id) && dom.checkedness(id));
            assert_eq!(
                value_of(&dom, "box", "width").as_deref() == Some("91px"),
                !switched
            );
            assert_eq!(
                value_of(&dom, "status", "color").as_deref() == Some("green"),
                !switched
            );
            assert_eq!(value_of(&dom, "status", "height").as_deref(), Some("28px"));
            assert_matches_full_scan(&dom);
            assert_style_values_match_cold(&mut dom);
        }
    }

    #[test]
    fn indeterminate_rules_keep_radio_free_child_list_changes_local() {
        // Twitch's checkbox styles: `:indeterminate + label`.
        let mut dom = Dom::parse_document(
            "<style>input:indeterminate + label{color:red}</style>\
             <form id=form><input id=a type=radio name=g><label id=la>a</label>\
             <input id=b type=radio name=g><label id=lb>b</label></form>\
             <section id=list></section>\
             <aside id=stable><span id=stable_child>independent</span></aside>",
        );
        let red = |dom: &Dom, id: &str| {
            dom.computed_value_resolved(dom.get_by_id(id).unwrap(), "color")
                .as_deref()
                == Some("red")
        };
        assert!(red(&dom, "la") && red(&dom, "lb"));
        let before = cached(&dom, "stable_child");
        let epoch = dom.style_value_epoch;
        let list = dom.get_by_id("list").unwrap();
        let row = dom.create_element("div");
        dom.set_text(row, "row");
        dom.append(list, row);
        dom.detach(row);
        assert_eq!(
            dom.style_value_epoch, epoch,
            "a radio-free change expired the document"
        );
        assert!(std::rc::Rc::ptr_eq(&before, &cached(&dom, "stable_child")));
        assert_matches_full_scan(&dom);
        // HTML #selector-indeterminate: a checked radio joining the group
        // clears every member's state, and leaving restores it.
        let checked = dom.create_element("input");
        dom.set_attr(checked, "type", "radio");
        dom.set_attr(checked, "name", "g");
        dom.set_attr(checked, "checked", "");
        dom.append(dom.get_by_id("form").unwrap(), checked);
        assert!(!red(&dom, "la") && !red(&dom, "lb"));
        dom.detach(checked);
        assert!(red(&dom, "la") && red(&dom, "lb"));
        assert_matches_full_scan(&dom);
        assert_style_values_match_cold(&mut dom);
    }

    #[test]
    fn nonradio_name_changes_keep_independent_styles_and_update_selectors() {
        // HTML #radio-button-group: only radios group by name. The file input
        // still participates in ordinary [name], :has and validity selectors.
        let mut dom = Dom::parse_document(
            "<style>input:indeterminate{color:blue} form:invalid{width:30px}\
             #file[name=upload] + #label{color:red}\
             #owner:has(#file[name=upload]) + #status{color:green}\
             #rank > :nth-child(1 of [name=upload]){padding-left:7px}\
             </style><form id=owner><div id=rank><input id=file type=file required>\
             <label id=label>file</label><input name=upload></div></form>\
             <span id=status>status</span><aside id=stable>stable</aside>",
        );
        let file = dom.get_by_id("file").unwrap();
        let color =
            |dom: &Dom, id: &str| dom.computed_value_resolved(dom.get_by_id(id).unwrap(), "color");
        let retained = cached(&dom, "stable");
        let epoch = dom.style_value_epoch;
        dom.set_attr(file, "name", "upload");
        assert_eq!(dom.style_value_epoch, epoch);
        assert!(std::rc::Rc::ptr_eq(&retained, &cached(&dom, "stable")));
        assert_eq!(color(&dom, "label").as_deref(), Some("red"));
        assert_eq!(color(&dom, "status").as_deref(), Some("green"));
        assert_eq!(
            dom.computed_value_resolved(file, "padding-left").as_deref(),
            Some("7px")
        );
        assert_matches_full_scan(&dom);
        assert_style_values_match_cold(&mut dom);

        let retained = cached(&dom, "stable");
        let epoch = dom.style_value_epoch;
        dom.remove_attr(file, "name");
        assert_eq!(dom.style_value_epoch, epoch);
        assert!(std::rc::Rc::ptr_eq(&retained, &cached(&dom, "stable")));
        assert_ne!(color(&dom, "label").as_deref(), Some("red"));
        assert_ne!(color(&dom, "status").as_deref(), Some("green"));
        assert_ne!(
            dom.computed_value_resolved(file, "padding-left").as_deref(),
            Some("7px")
        );
        assert_matches_full_scan(&dom);
        assert_style_values_match_cold(&mut dom);
    }

    #[test]
    fn radio_name_and_type_changes_keep_global_group_fallback() {
        // A checked radio joining or leaving a different group changes the
        // indeterminate state of a radio inside an unrelated :has anchor.
        let mut dom = Dom::parse_document(
            "<style>#host:has(input:indeterminate) + #status{color:red}\
             form:invalid{width:30px}</style><form id=owner>\
             <section id=host><input type=radio name=a required></section>\
             <span id=status>status</span><input id=other type=radio name=b checked></form>",
        );
        let other = dom.get_by_id("other").unwrap();
        let color =
            |dom: &Dom| dom.computed_value_resolved(dom.get_by_id("status").unwrap(), "color");
        assert_eq!(color(&dom).as_deref(), Some("red"));
        for (attribute, value, red) in [
            ("name", "a", false),
            ("name", "b", true),
            ("name", "a", false),
            ("type", "text", true),
            ("type", "radio", false),
        ] {
            let epoch = dom.style_value_epoch;
            dom.set_attr(other, attribute, value);
            assert_ne!(dom.style_value_epoch, epoch, "{attribute}={value}");
            assert_eq!(color(&dom).as_deref() == Some("red"), red);
            assert_matches_full_scan(&dom);
            assert_style_values_match_cold(&mut dom);
        }
    }

    #[test]
    fn local_nth_membership_tracks_empty_and_sibling_ranks() {
        // Selectors 4 #the-nth-child-pseudo and #the-empty-pseudo: an `of S`
        // member's own :empty transition may change the ranks of siblings
        // whose matching branch of S is different.
        let mut dom = Dom::parse_document(
            "<!doctype html><style>\
             #rank > :nth-child(1 of :not([hidden],.skip)){color:red}\
             #rank > :nth-last-child(1 of .item,.target:not(:empty)){padding-left:7px}\
             #task:has(input:checked:not(:indeterminate),[role=checkbox][aria-checked=true]) + #status{color:green}\
             </style><body><div id=rank><div id=a class=item>A</div>\
             <div id=b class=target></div><div id=c class=target>C</div></div>\
             <div id=task><input id=check type=checkbox checked></div><span id=status>status</span>\
             <section id=noise></section><aside id=stable>stable</aside></body>",
        );
        let index = dom.style_index();
        let dependencies = index.selector_dependencies.for_node(&dom, dom.document());
        assert!(
            !dependencies.structure_global,
            "local selectors must stay local"
        );
        assert!(dependencies.indeterminate);
        let value = |dom: &Dom, id: &str, property: &str| {
            dom.computed_value_resolved(dom.get_by_id(id).unwrap(), property)
        };
        assert_eq!(value(&dom, "a", "color").as_deref(), Some("red"));
        assert_eq!(value(&dom, "c", "padding-left").as_deref(), Some("7px"));
        assert_eq!(value(&dom, "status", "color").as_deref(), Some("green"));

        let retained = cached(&dom, "stable");
        let epoch = dom.style_value_epoch;
        let added = dom.create_element("i");
        dom.append(dom.get_by_id("noise").unwrap(), added);
        assert_eq!(dom.style_value_epoch, epoch);
        assert!(std::rc::Rc::ptr_eq(&retained, &cached(&dom, "stable")));
        assert_matches_full_scan(&dom);

        dom.set_text(dom.get_by_id("c").unwrap(), "");
        assert_eq!(value(&dom, "a", "padding-left").as_deref(), Some("7px"));
        assert_ne!(value(&dom, "c", "padding-left").as_deref(), Some("7px"));
        assert_matches_full_scan(&dom);
        assert_style_values_match_cold(&mut dom);

        dom.set_text(dom.get_by_id("b").unwrap(), "B");
        assert_eq!(value(&dom, "b", "padding-left").as_deref(), Some("7px"));
        dom.set_attr(dom.get_by_id("b").unwrap(), "class", "skip");
        assert_eq!(value(&dom, "a", "padding-left").as_deref(), Some("7px"));
        assert_matches_full_scan(&dom);
        assert_style_values_match_cold(&mut dom);

        let checkbox = dom.get_by_id("check").unwrap();
        dom.set_indeterminate(checkbox, true);
        assert_ne!(value(&dom, "status", "color").as_deref(), Some("green"));
        dom.set_indeterminate(checkbox, false);
        assert_eq!(value(&dom, "status", "color").as_deref(), Some("green"));
        assert_matches_full_scan(&dom);
        assert_style_values_match_cold(&mut dom);
    }

    #[test]
    fn ordinary_ids_only_escalate_matching_local_explicit_radio_forms() {
        let mut dom = Dom::parse_document(
            "<form id=target></form><section id=edits></section>             <input id=control type=text form=target><div id=shadow></div>",
        );
        let edits = dom.get_by_id("edits").unwrap();
        let control = dom.get_by_id("control").unwrap();
        let edited = dom.create_element("span");
        dom.set_attr(edited, "id", "target");
        assert!(dom.form_reference_inputs.contains(&control));
        assert!(!dom.structure_may_change_radio_groups(edits, &[edited]));

        dom.set_attr(control, "type", "radio");
        assert!(dom.structure_may_change_radio_groups(edits, &[edited]));
        dom.set_attr(edited, "id", "unrelated");
        assert!(!dom.structure_may_change_radio_groups(edits, &[edited]));

        let shadow = dom.attach_shadow(dom.get_by_id("shadow").unwrap());
        dom.set_attr(edited, "id", "target");
        assert!(!dom.structure_may_change_radio_groups(shadow, &[edited]));
        dom.append(shadow, control);
        assert!(dom.structure_may_change_radio_groups(shadow, &[edited]));
        assert!(!dom.structure_may_change_radio_groups(edits, &[edited]));

        dom.remove_attr(control, "form");
        assert!(!dom.form_reference_inputs.contains(&control));
        assert!(!dom.structure_may_change_radio_groups(shadow, &[edited]));
        assert!(dom.structure_may_change_radio_groups(shadow, &[control]));
        assert!(dom.structure_may_change_radio_groups(edits, &[]));
        assert!(dom.structure_may_change_radio_groups(edits, &[NodeId::MAX]));

        let instruction = dom.create_processing_instruction("probe", "data");
        assert!(!dom.structure_may_change_radio_groups(instruction, &[instruction]));

        let wider_edit = dom.create_element("div");
        for _ in 0..130 {
            let ordinary = dom.create_element("span");
            dom.append(wider_edit, ordinary);
        }
        assert!(!dom.structure_may_change_radio_groups(edits, &[wider_edit]));
    }

    #[test]
    fn relational_indeterminate_still_invalidates_remote_radio_groups() {
        // HTML #selector-indeterminate and #radio-button-group: a checked
        // radio inserted outside a :has() anchor can change a member inside it.
        let mut dom = Dom::parse_document(
            "<style>#host:has(input:indeterminate) + #summary{color:red}</style>\
             <form id=form><section id=host><input type=radio name=g></section>\
             <aside id=summary>summary</aside></form>",
        );
        let value =
            |dom: &Dom| dom.computed_value_resolved(dom.get_by_id("summary").unwrap(), "color");
        let index = dom.style_index();
        assert!(
            !index
                .selector_dependencies
                .for_node(&dom, dom.document())
                .structure_global
        );
        assert_eq!(value(&dom).as_deref(), Some("red"));
        let radio = dom.create_element("input");
        dom.set_attr(radio, "type", "radio");
        dom.set_attr(radio, "name", "g");
        dom.set_attr(radio, "checked", "");
        dom.append(dom.get_by_id("form").unwrap(), radio);
        assert_ne!(value(&dom).as_deref(), Some("red"));
        assert_matches_full_scan(&dom);
        dom.detach(radio);
        assert_eq!(value(&dom).as_deref(), Some("red"));
        assert_matches_full_scan(&dom);
        assert_style_values_match_cold(&mut dom);
    }

    #[test]
    fn indeterminate_id_shadowing_keeps_the_global_structure_guard() {
        // HTML #reset-the-form-owner: the first matching id can be any element,
        // so an unrelated inserted element can shadow a form reference.
        let mut dom = Dom::parse_document(
            "<style>#host:has(input:indeterminate){color:red}</style>\
             <main id=main><form id=owner></form><section id=host>\
             <input id=radio type=radio name=g form=owner></section></main>",
        );
        let owner = dom.get_by_id("owner").unwrap();
        let radio = dom.get_by_id("radio").unwrap();
        assert_eq!(dom.form_owner(radio), Some(owner));
        let _ = dom.style_index();
        let duplicate = dom.create_element("div");
        dom.set_attr(duplicate, "id", "owner");
        let epoch = dom.style_value_epoch;
        dom.insert_before(dom.get_by_id("main").unwrap(), duplicate, Some(owner));
        assert_eq!(dom.form_owner(radio), None);
        assert_ne!(dom.style_value_epoch, epoch);
        let epoch = dom.style_value_epoch;
        dom.detach(duplicate);
        assert_eq!(dom.form_owner(radio), Some(owner));
        assert_ne!(dom.style_value_epoch, epoch);
        assert_matches_full_scan(&dom);
        assert_style_values_match_cold(&mut dom);
    }

    #[test]
    fn relational_empty_endpoint_checks_parent_and_changed_subtrees() {
        let mut dom = Dom::parse_document(
            "<style>main:has(section #preview:not(:empty)) #stable{color:red}
             main:has([data-note]:empty) #stable{width:14px}</style>
             <main><section id=area><div id=preview></div><p id=editor></p></section>
             <aside id=stable>fixed</aside></main>",
        );
        let editor = dom.get_by_id("editor").unwrap();
        let preview = dom.get_by_id("preview").unwrap();
        let area = dom.get_by_id("area").unwrap();
        let text = dom.create_text("draft");
        let stable = cached(&dom, "stable");
        dom.append(editor, text);
        assert!(std::rc::Rc::ptr_eq(&stable, &cached(&dom, "stable")));
        dom.detach(text);
        assert!(std::rc::Rc::ptr_eq(&stable, &cached(&dom, "stable")));

        dom.append(preview, text);
        assert_eq!(value_of(&dom, "stable", "color").as_deref(), Some("red"));
        dom.detach(preview);
        assert_ne!(value_of(&dom, "stable", "color").as_deref(), Some("red"));
        dom.append(area, preview);
        assert_eq!(value_of(&dom, "stable", "color").as_deref(), Some("red"));
        dom.detach(text);
        assert_ne!(value_of(&dom, "stable", "color").as_deref(), Some("red"));

        let note = dom.create_element("span");
        dom.set_attr(note, "data-note", "");
        dom.append(editor, note);
        assert_eq!(value_of(&dom, "stable", "width").as_deref(), Some("14px"));
        let child = dom.create_element("i");
        dom.append(note, child);
        assert_ne!(value_of(&dom, "stable", "width").as_deref(), Some("14px"));
        dom.detach(child);
        assert_eq!(value_of(&dom, "stable", "width").as_deref(), Some("14px"));
        assert_matches_full_scan(&dom);
        assert_style_values_match_cold(&mut dom);
    }

    #[test]
    fn child_only_relational_filters_do_not_restyle_distant_ancestors() {
        let mut dom = Dom::parse_document(
            "<style>div:has(> :nth-child(3 of :not(.optional:empty))) > #stable{color:red}
             div:has(> section > :not(:empty)) > #stable{width:14px}</style>
             <div><aside id=stable>fixed</aside><section class=optional id=slot></section>
             <article class=optional><div><div><p id=editor></p></div></div></article></div>",
        );
        let editor = dom.get_by_id("editor").unwrap();
        let stable = cached(&dom, "stable");
        let text = dom.create_text("a");
        dom.append(editor, text);
        assert!(std::rc::Rc::ptr_eq(&stable, &cached(&dom, "stable")));
        dom.detach(text);
        assert!(std::rc::Rc::ptr_eq(&stable, &cached(&dom, "stable")));
        assert_matches_full_scan(&dom);

        // The deepest child of a matching path can still gain or lose
        // contents. Its parent and the filtered sibling list must update.
        let slot = dom.get_by_id("slot").unwrap();
        let span = dom.create_element("span");
        assert_ne!(value_of(&dom, "stable", "color").as_deref(), Some("red"));
        dom.append(slot, span);
        assert_eq!(value_of(&dom, "stable", "color").as_deref(), Some("red"));
        assert_ne!(value_of(&dom, "stable", "width").as_deref(), Some("14px"));
        dom.append(span, text);
        assert_eq!(value_of(&dom, "stable", "width").as_deref(), Some("14px"));
        assert_matches_full_scan(&dom);
        dom.detach(text);
        assert_ne!(value_of(&dom, "stable", "width").as_deref(), Some("14px"));
        assert_matches_full_scan(&dom);
        assert_style_values_match_cold(&mut dom);
    }

    #[test]
    fn relational_nth_and_empty_track_child_text_changes() {
        // A candidate's :empty transition changes the ranks of its siblings.
        // For :has(> .child:empty), the changed text is one level below the
        // matched child; a direct-child-only ancestor bound would miss it.
        let mut dom = Dom::parse_document(
            "<style>\
             #rail:has(> .item:nth-last-child(1 of .item,.target:not(:empty))) + #result{color:red}\
             #emptyhost:has(> .child:empty) + #emptyresult{color:green}\
             </style><div id=rail><div class=item>A</div><div id=target class=target></div></div>\
             <span id=result>result</span><div id=emptyhost><div id=child class=child></div></div>\
             <span id=emptyresult>result</span><aside id=stable>stable</aside>",
        );
        let index = dom.style_index();
        assert!(
            !index
                .selector_dependencies
                .for_node(&dom, dom.document())
                .structure_global
        );
        let color =
            |dom: &Dom, id: &str| dom.computed_value_resolved(dom.get_by_id(id).unwrap(), "color");
        let target = dom.get_by_id("target").unwrap();
        let child = dom.get_by_id("child").unwrap();
        assert_eq!(color(&dom, "result").as_deref(), Some("red"));
        assert_eq!(color(&dom, "emptyresult").as_deref(), Some("green"));
        for text in ["x", "", "x", ""] {
            dom.set_text(target, text);
            dom.set_text(child, text);
            assert_eq!(
                color(&dom, "result").as_deref() == Some("red"),
                text.is_empty()
            );
            assert_eq!(
                color(&dom, "emptyresult").as_deref() == Some("green"),
                text.is_empty()
            );
            assert_matches_full_scan(&dom);
            assert_style_values_match_cold(&mut dom);
        }
        // Membership can also change through attributes on a sibling of
        // the element tested by :nth-last-child.
        dom.set_text(target, "x");
        dom.set_attr(target, "class", "excluded");
        assert_eq!(color(&dom, "result").as_deref(), Some("red"));
        assert_matches_full_scan(&dom);
        assert_style_values_match_cold(&mut dom);
        dom.set_attr(target, "class", "target");
        assert_ne!(color(&dom, "result").as_deref(), Some("red"));
        assert_matches_full_scan(&dom);
        assert_style_values_match_cold(&mut dom);
    }

    #[test]
    fn relational_logical_ancestor_paths_follow_moves_and_attributes() {
        // The ancestor tested inside :is()/:not() can lie inside or outside
        // the :has() anchor; moving its subject and changing the attribute
        // must both update the anchor's matches.
        let mut dom = Dom::parse_document(
            "<style>\
             #wrap:has(:is([inert] [data-pr-shortcuts])){color:red}\
             #wrap:has([data-pr-shortcuts]:not([inert] [data-pr-shortcuts])){padding-left:7px}\
             </style><div id=outside><section id=wrap><i id=hit data-pr-shortcuts></i>\
             <div id=inner inert></div></section></div><div id=inert inert></div>",
        );
        let index = dom.style_index();
        assert!(
            !index
                .selector_dependencies
                .for_node(&dom, dom.document())
                .structure_global
        );
        let wrap = dom.get_by_id("wrap").unwrap();
        let hit = dom.get_by_id("hit").unwrap();
        let outside = dom.get_by_id("outside").unwrap();
        let check = |dom: &mut Dom, inert: bool| {
            assert_eq!(
                dom.computed_value_resolved(wrap, "color").as_deref() == Some("red"),
                inert
            );
            assert_eq!(
                dom.computed_value_resolved(wrap, "padding-left").as_deref() == Some("7px"),
                !inert
            );
            assert_matches_full_scan(dom);
            assert_style_values_match_cold(dom);
        };
        check(&mut dom, false);
        dom.append(dom.get_by_id("inner").unwrap(), hit);
        check(&mut dom, true);
        dom.append(wrap, hit);
        check(&mut dom, false);
        dom.set_attr(outside, "inert", "");
        check(&mut dom, true);
        dom.remove_attr(outside, "inert");
        check(&mut dom, false);
        dom.append(dom.get_by_id("inert").unwrap(), wrap);
        check(&mut dom, true);
        dom.append(outside, wrap);
        check(&mut dom, false);
    }

    #[test]
    fn relational_nth_after_sibling_tracks_earlier_membership() {
        // The later + combinator stays inside the :has anchor. A change in an
        // earlier member's :empty state changes the later candidate's rank.
        let mut dom = Dom::parse_document(
            "<style>\
             #box:has(> .left + .candidate:nth-child(1 of .candidate:not(:empty))) + #result{color:red}\
             </style><section id=box><i class=candidate id=earlier></i><i class=left></i>\
             <i class=candidate id=later>later</i></section><span id=result>result</span>",
        );
        let index = dom.style_index();
        assert!(
            !index
                .selector_dependencies
                .for_node(&dom, dom.document())
                .structure_global
        );
        let earlier = dom.get_by_id("earlier").unwrap();
        let result = dom.get_by_id("result").unwrap();
        for text in ["", "first", "", "first", ""] {
            dom.set_text(earlier, text);
            assert_eq!(
                dom.computed_value_resolved(result, "color").as_deref() == Some("red"),
                text.is_empty()
            );
            assert_matches_full_scan(&dom);
            assert_style_values_match_cold(&mut dom);
        }
    }

    #[test]
    fn relational_anchors_use_common_positive_logical_keys() {
        // Selectors 4 #matches / #zero-matches: the :has anchor in this
        // nested logical selector must match the group class inside :where.
        // inside :where. For the second rule, both :is branches require
        // .shared; neither branch's distinct class is universally necessary.
        let mut dom = Dom::parse_document(
            "<style>\
             .target:is(:where(.group\\/environment-actions):not(:has(.hit:empty)) .target){color:red}\
             .other:is(:where(.shared.alpha,.shared.beta):has(.hit:empty) .other){width:11px}\
             </style><section class='group/environment-actions shared beta' id=group><i class=hit id=hit>x</i>\
             <span class=target id=target>target</span><span class=other id=other>other</span></section>\
             <p id=editor>typing</p><aside id=stable>stable</aside>",
        );
        let editor = dom.get_by_id("editor").unwrap();
        let hit = dom.get_by_id("hit").unwrap();
        let group = dom.get_by_id("group").unwrap();
        let target = dom.get_by_id("target").unwrap();
        let other = dom.get_by_id("other").unwrap();
        assert_eq!(
            dom.computed_value_resolved(target, "color").as_deref(),
            Some("red")
        );
        let retained = cached(&dom, "target");
        let stable = cached(&dom, "stable");
        let text = dom.children(editor)[0];
        dom.detach(text);
        dom.append(editor, text);
        assert!(std::rc::Rc::ptr_eq(&retained, &cached(&dom, "target")));
        assert!(std::rc::Rc::ptr_eq(&stable, &cached(&dom, "stable")));
        assert_matches_full_scan(&dom);
        assert_style_values_match_cold(&mut dom);

        let member_text = dom.children(hit)[0];
        dom.detach(member_text);
        assert_ne!(
            dom.computed_value_resolved(target, "color").as_deref(),
            Some("red")
        );
        assert_eq!(
            dom.computed_value_resolved(other, "width").as_deref(),
            Some("11px")
        );
        assert_matches_full_scan(&dom);
        assert_style_values_match_cold(&mut dom);
        dom.set_attr(group, "class", "group/environment-actions shared alpha");
        assert_eq!(
            dom.computed_value_resolved(other, "width").as_deref(),
            Some("11px")
        );
        dom.set_attr(group, "class", "group/environment-actions");
        assert_ne!(
            dom.computed_value_resolved(other, "width").as_deref(),
            Some("11px")
        );
        dom.append(hit, member_text);
        assert_eq!(
            dom.computed_value_resolved(target, "color").as_deref(),
            Some("red")
        );
        assert_matches_full_scan(&dom);
        assert_style_values_match_cold(&mut dom);
    }

    #[test]
    fn relational_logical_anchor_unknown_branches_stay_conservative() {
        // An unguarded, complex, or negative alternative must never inherit
        // the positive key of a different branch.
        let mut dom = Dom::parse_document(
            "<style>\
             :is(.group,:not(.excluded)):has(.hit:empty) .target{color:red}\
             :is(.group,main .other):has(.hit:empty) .target{width:11px}\
             :not(:where(.group)):has(.hit:empty) .target{height:9px}\
             </style><main><section class=other><i class=hit id=hit>x</i>\
             <span class=target id=target>target</span></section></main>",
        );
        let hit = dom.get_by_id("hit").unwrap();
        let target = dom.get_by_id("target").unwrap();
        let text = dom.children(hit)[0];
        for empty in [true, false, true] {
            if empty {
                dom.detach(text);
            } else {
                dom.append(hit, text);
            }
            for (property, expected) in [("color", "red"), ("width", "11px"), ("height", "9px")] {
                assert_eq!(
                    dom.computed_value_resolved(target, property).as_deref() == Some(expected),
                    empty,
                    "{property} while empty={empty}"
                );
            }
            assert_matches_full_scan(&dom);
            assert_style_values_match_cold(&mut dom);
        }
    }

    #[test]
    fn logical_host_has_tracks_shadow_child_and_attribute_changes() {
        // CSS Shadow 1 #host-element-in-tree: :is/:where can expose the
        // featureless host, whose :has argument reads the shadow root's
        // children. A light-tree reverse path cannot reach that host.
        for selector in [
            ":is(:host(.owner),.other):has(> [data-hit])",
            ":where(:host(.owner)):has(> [data-hit])",
        ] {
            let mut dom = Dom::parse_document("<x-host id=host class=owner></x-host>");
            let host = dom.get_by_id("host").unwrap();
            let shadow = dom.attach_shadow(host);
            let style = dom.create_element("style");
            dom.set_text(style, &format!("{selector}{{color:red}}"));
            dom.append(shadow, style);
            let child = dom.create_element("span");
            dom.append(shadow, child);
            let index = dom.style_index();
            let dependencies = index.selector_dependencies.for_node(&dom, shadow);
            assert!(dependencies.structure_global);
            assert!(
                dependencies
                    .attributes
                    .subjects(&dom, child, "data-hit", None)
                    .is_none()
            );
            let red =
                |dom: &Dom| dom.computed_value_resolved(host, "color").as_deref() == Some("red");
            assert!(!red(&dom), "{selector}");
            dom.set_attr(child, "data-hit", "");
            assert!(red(&dom), "{selector}");
            assert_style_values_match_cold(&mut dom);
            dom.remove_attr(child, "data-hit");
            assert!(!red(&dom), "{selector}");
            assert_style_values_match_cold(&mut dom);
            dom.set_attr(child, "data-hit", "");
            dom.detach(child);
            assert!(!red(&dom), "{selector}");
            dom.append(shadow, child);
            assert!(red(&dom), "{selector}");
            assert_style_values_match_cold(&mut dom);
        }
    }

    #[test]
    fn text_only_child_changes_skip_element_only_relational_anchors() {
        // Selectors 4 #relational: text/comment children cannot make an
        // element gain a class or change ordinary element sibling indices.
        // HTML automatic direction still changes inherited rendering values.
        let mut dom = Dom::parse_document(
            "<style>html:has(.printDocument) #stable{color:red}\
             html:has(.item:nth-child(1 of .member)) #stable{padding-left:7px}\
             html:has(#focus:focus) #stable{height:9px}\
             html:has(#hover:hover) #stable{width:11px}\
             html:has(#check:checked:not(:indeterminate)) #stable{padding-left:4px}\
             </style><div id=auto dir=auto><p id=editor>abc</p></div>\
             <input id=focus><input id=check type=checkbox checked>\
             <button id=hover>hover</button><aside id=stable>stable</aside>",
        );
        let editor = dom.get_by_id("editor").unwrap();
        let stable = dom.get_by_id("stable").unwrap();
        let focus = dom.get_by_id("focus").unwrap();
        let hover = dom.get_by_id("hover").unwrap();
        let check = dom.get_by_id("check").unwrap();
        dom.set_focused_area(DOCUMENT, Some(focus));
        dom.set_hover_chain(Some(hover));
        for (property, expected) in [
            ("height", "9px"),
            ("width", "11px"),
            ("padding-left", "4px"),
        ] {
            assert_eq!(
                dom.computed_value_resolved(stable, property).as_deref(),
                Some(expected)
            );
        }
        let old = dom.children(editor)[0];
        let retained = cached(&dom, "stable");
        let epoch = dom.style_value_epoch;
        dom.detach(old);
        assert_eq!(dom.style_value_epoch, epoch);
        assert!(std::rc::Rc::ptr_eq(&retained, &cached(&dom, "stable")));
        assert_matches_full_scan(&dom);

        let rtl = dom.create_text("אבג");
        dom.append(editor, rtl);
        assert_eq!(dom.style_value_epoch, epoch);
        assert!(std::rc::Rc::ptr_eq(&retained, &cached(&dom, "stable")));
        assert_eq!(
            dom.computed_value_resolved(editor, "direction").as_deref(),
            Some("rtl")
        );
        assert_matches_full_scan(&dom);
        assert_style_values_match_cold(&mut dom);
        assert_eq!(
            dom.computed_value_resolved(editor, "direction").as_deref(),
            Some("rtl")
        );
        let retained = cached(&dom, "stable");
        let comment = dom.create_comment("not selector content");
        dom.append(editor, comment);
        dom.detach(comment);
        assert!(std::rc::Rc::ptr_eq(&retained, &cached(&dom, "stable")));
        assert_matches_full_scan(&dom);

        // State writers still update their relational subjects independently
        // of the child-list fast path.
        dom.set_focused_area(DOCUMENT, None);
        dom.set_hover_chain(None);
        dom.set_indeterminate(check, true);
        for (property, previous) in [
            ("height", "9px"),
            ("width", "11px"),
            ("padding-left", "4px"),
        ] {
            assert_ne!(
                dom.computed_value_resolved(stable, property).as_deref(),
                Some(previous)
            );
        }
        assert_matches_full_scan(&dom);
        assert_style_values_match_cold(&mut dom);

        // An element insertion must still affect the ordinary :has case.
        let marker = dom.create_element("div");
        dom.set_attr(marker, "class", "printDocument");
        dom.append(editor, marker);
        assert_eq!(
            dom.computed_value_resolved(stable, "color").as_deref(),
            Some("red")
        );
        assert_matches_full_scan(&dom);
        assert_style_values_match_cold(&mut dom);
    }

    #[test]
    fn text_only_child_changes_retain_relational_empty_and_value_dependencies() {
        // :empty and the `of S` branch can change even though only a text
        // child moved. A textarea's placeholder state observes its value.
        let mut dom = Dom::parse_document(
            "<style>html:has(#item:empty) #empty{color:red}\
             html:has(.item:nth-child(1 of .item:not(:empty))) #rank{color:green}\
             html:has(textarea:placeholder-shown) #placeholder{color:blue}</style>\
             <div><p id=item class=item>x</p></div><textarea id=input placeholder=hint>x</textarea>\
             <span id=empty></span><span id=rank></span><span id=placeholder></span>",
        );
        let item = dom.get_by_id("item").unwrap();
        let input = dom.get_by_id("input").unwrap();
        let item_text = dom.children(item)[0];
        let input_text = dom.children(input)[0];
        let color =
            |dom: &Dom, id: &str| dom.computed_value_resolved(dom.get_by_id(id).unwrap(), "color");
        assert_eq!(color(&dom, "rank").as_deref(), Some("green"));
        assert_ne!(color(&dom, "empty").as_deref(), Some("red"));
        assert_ne!(color(&dom, "placeholder").as_deref(), Some("blue"));
        dom.detach(item_text);
        dom.detach(input_text);
        assert_eq!(color(&dom, "empty").as_deref(), Some("red"));
        assert_ne!(color(&dom, "rank").as_deref(), Some("green"));
        assert_eq!(color(&dom, "placeholder").as_deref(), Some("blue"));
        assert_matches_full_scan(&dom);
        assert_style_values_match_cold(&mut dom);
        dom.append(item, item_text);
        dom.append(input, input_text);
        assert_ne!(color(&dom, "empty").as_deref(), Some("red"));
        assert_eq!(color(&dom, "rank").as_deref(), Some("green"));
        assert_ne!(color(&dom, "placeholder").as_deref(), Some("blue"));
        assert_matches_full_scan(&dom);
        assert_style_values_match_cold(&mut dom);
    }

    #[test]
    fn slotted_text_updates_light_auto_direction_and_dir_selectors() {
        // HTML #contained-text-auto-directionality uses light descendants of
        // an auto host even when a slot with explicit direction interrupts
        // the flat style-parent walk. Test both inherited direction alone and
        // a :dir selector that affects a separate subject.
        for selector in [false, true] {
            let rule = if selector {
                "#host:dir(rtl) + #status{color:red}"
            } else {
                ""
            };
            let mut dom = Dom::parse_document(&format!(
                "<style>html:has(.printDocument) #status{{width:7px}}{rule}</style>\
                 <x-host id=host dir=auto><p id=editor>abc</p></x-host><span id=status>status</span>"
            ));
            let host = dom.get_by_id("host").unwrap();
            let editor = dom.get_by_id("editor").unwrap();
            let status = dom.get_by_id("status").unwrap();
            let shadow = dom.attach_shadow(host);
            let slot = dom.create_element("slot");
            dom.set_attr(slot, "dir", "ltr");
            dom.append(shadow, slot);
            assert_eq!(dom.assigned_slot(editor), Some(slot));
            assert_eq!(
                dom.computed_value_resolved(host, "direction").as_deref(),
                Some("ltr")
            );
            let old = dom.children(editor)[0];
            dom.detach(old);
            let rtl = dom.create_text("אבג");
            dom.append(editor, rtl);
            assert_eq!(
                dom.computed_value_resolved(host, "direction").as_deref(),
                Some("rtl")
            );
            if selector {
                assert_eq!(
                    dom.computed_value_resolved(status, "color").as_deref(),
                    Some("red")
                );
            }
            assert_matches_full_scan(&dom);
            assert_style_values_match_cold(&mut dom);
            assert_eq!(
                dom.computed_value_resolved(host, "direction").as_deref(),
                Some("rtl")
            );

            dom.set_text(rtl, "abc");
            assert_eq!(
                dom.computed_value_resolved(host, "direction").as_deref(),
                Some("ltr")
            );
            if selector {
                assert_ne!(
                    dom.computed_value_resolved(status, "color").as_deref(),
                    Some("red")
                );
            }
            assert_matches_full_scan(&dom);
            assert_style_values_match_cold(&mut dom);
        }
    }

    #[test]
    fn nested_auto_slots_update_direction_after_text_replacement() {
        let mut dom = Dom::parse_document(
            "<style>html:has(.printDocument) #stable{color:red}</style>\
             <outer-host id=outer><inner-host id=inner><p id=editor>abc</p></inner-host></outer-host>\
             <aside id=stable>stable</aside>",
        );
        let outer = dom.get_by_id("outer").unwrap();
        let inner = dom.get_by_id("inner").unwrap();
        let editor = dom.get_by_id("editor").unwrap();
        let outer_shadow = dom.attach_shadow(outer);
        let outer_slot = dom.create_element("slot");
        dom.set_attr(outer_slot, "dir", "auto");
        dom.append(outer_shadow, outer_slot);
        let inner_shadow = dom.attach_shadow(inner);
        let inner_slot = dom.create_element("slot");
        dom.set_attr(inner_slot, "dir", "auto");
        dom.append(inner_shadow, inner_slot);
        assert_eq!(dom.assigned_slot(inner), Some(outer_slot));
        assert_eq!(dom.assigned_slot(editor), Some(inner_slot));
        for slot in [outer_slot, inner_slot] {
            assert_eq!(
                dom.computed_value_resolved(slot, "direction").as_deref(),
                Some("ltr")
            );
        }
        let old = dom.children(editor)[0];
        dom.detach(old);
        let rtl = dom.create_text("אבג");
        dom.append(editor, rtl);
        for slot in [outer_slot, inner_slot] {
            assert_eq!(
                dom.computed_value_resolved(slot, "direction").as_deref(),
                Some("rtl")
            );
        }
        assert_matches_full_scan(&dom);
        assert_style_values_match_cold(&mut dom);
        for slot in [outer_slot, inner_slot] {
            assert_eq!(
                dom.computed_value_resolved(slot, "direction").as_deref(),
                Some("rtl")
            );
        }
    }

    #[test]
    fn complex_nth_membership_keeps_conservative_structure_fallback() {
        for selector in [
            "section:nth-child(2 of main > section)",
            "section:nth-child(2 of :has(> span))",
            "section:nth-child(2 of :is(.flag > section))",
            "section:nth-child(2 of :focus)",
            "section:has(:is(.flag + .hit))",
            "section:has(:is(.ancestor:first-child .hit))",
            "section:has(:is(.ancestor:not(:empty) .hit))",
            "section:has(+ .hit:nth-child(1 of .item:not(:empty)))",
        ] {
            let dom = Dom::parse_document(&format!(
                "<style>{selector}{{color:red}}</style><main><section><span>x</span></section></main>"
            ));
            let index = dom.style_index();
            assert!(
                index
                    .selector_dependencies
                    .for_node(&dom, dom.document())
                    .structure_global,
                "{selector} requires the conservative fallback"
            );
        }
    }

    /// Profile structural fallbacks in a local stylesheet without networking.
    /// Example: TRUST_SELECTOR_CSS_FILE=/tmp/site.css cargo test --release
    /// stylesheet_structure_fallback_diagnostic -- --ignored --nocapture.
    #[test]
    #[ignore = "requires a local stylesheet"]
    fn stylesheet_structure_fallback_diagnostic() {
        let Some(path) = std::env::var_os("TRUST_SELECTOR_CSS_FILE") else {
            eprintln!("set TRUST_SELECTOR_CSS_FILE to a local CSS file");
            return;
        };
        let css = std::fs::read_to_string(path).unwrap();
        let dom = Dom::parse_document(&format!("<style>{css}</style><main><p>probe</p></main>"));
        let index = dom.style_index();
        let dependencies = index.selector_dependencies.for_node(&dom, dom.document());
        let mut rules = 0usize;
        let mut fallback = 0usize;
        for rule in index.scopes.values().flatten() {
            rules += 1;
            let mut one = SelectorDependencies::default();
            one.complex(&rule.selector);
            if !one.structure_global {
                continue;
            }
            fallback += 1;
            if fallback <= 20 {
                let mut stack = vec![&rule.selector];
                let mut causes = Vec::new();
                while let Some(selector) = stack.pop() {
                    for (_, compound) in &selector.0 {
                        if compound.host
                            && (!compound.has.is_empty()
                                || compound
                                    .host_inner
                                    .as_ref()
                                    .is_some_and(|inner| !inner.has.is_empty()))
                        {
                            causes.push("host-has");
                        }
                        for argument in compound.has.iter().flatten() {
                            if RelationalDependency::new(
                                &AnchorParts::default().and(compound),
                                argument,
                                false,
                            )
                            .is_none()
                            {
                                causes.push("relational");
                            }
                            stack.push(&argument.complex);
                        }
                        for structural in &compound.structural {
                            if let Structural::Nth {
                                of: Some(selectors),
                                ..
                            } = structural
                            {
                                if !selectors.iter().all(local_nth_membership) {
                                    causes.push("nth-membership");
                                }
                                stack.extend(selectors);
                            }
                        }
                        stack.extend(compound.nots.iter().flatten());
                        stack.extend(compound.selects.iter().flat_map(|(group, _)| group));
                    }
                }
                let anchors: Vec<_> = rule
                    .selector
                    .0
                    .iter()
                    .filter_map(|(_, compound)| compound.classes.first())
                    .take(3)
                    .collect();
                eprintln!("STRUCTURE_FALLBACK causes={causes:?} classes={anchors:?}");
            }
        }
        eprintln!(
            "STRUCTURE_PROFILE rules={rules} fallback_rules={fallback} document_global={}",
            dependencies.structure_global
        );
    }

    #[test]
    fn has_anchors_restyle_only_their_parent_subtree() {
        // YouTube: `.ytwChannelBlocksViewModelListWrapper :has(>.yt-icon-shape)`
        // has no constraints of its own, so every element is a possible anchor.
        let mut dom = Dom::parse_document(
            "<style>.wrap :has(> .icon){width:9px} .wrap :has(> .icon) + .after{color:red}\
             .card:has(.badge) .title{height:5px}</style>\
             <div class=wrap><section id=box><p id=para>x</p><b class=after id=after>a</b></section></div>\
             <div class=card id=card><div id=inner><b class=title id=title>t</b></div></div>\
             <aside id=stable><span id=stable_child>independent</span></aside>",
        );
        let value = |dom: &Dom, id: &str, property: &str| {
            dom.computed_value_resolved(dom.get_by_id(id).unwrap(), property)
        };
        let before = cached(&dom, "stable_child");
        let epoch = dom.style_value_epoch;
        let para = dom.get_by_id("para").unwrap();
        let icon = dom.create_element("i");
        dom.set_attr(icon, "class", "icon");
        dom.append(para, icon);
        assert_eq!(value(&dom, "para", "width").as_deref(), Some("9px"));
        assert_eq!(value(&dom, "after", "color").as_deref(), Some("red"));
        let inner = dom.get_by_id("inner").unwrap();
        let badge = dom.create_element("span");
        dom.set_attr(badge, "class", "badge");
        dom.append(inner, badge);
        assert_eq!(value(&dom, "title", "height").as_deref(), Some("5px"));
        assert_eq!(
            dom.style_value_epoch, epoch,
            "a :has() anchor expired the document"
        );
        assert!(std::rc::Rc::ptr_eq(&before, &cached(&dom, "stable_child")));
        assert_matches_full_scan(&dom);
        dom.detach(icon);
        dom.detach(badge);
        assert_ne!(value(&dom, "para", "width").as_deref(), Some("9px"));
        assert_ne!(value(&dom, "after", "color").as_deref(), Some("red"));
        assert_ne!(value(&dom, "title", "height").as_deref(), Some("5px"));
        assert_eq!(dom.style_value_epoch, epoch);
        assert_matches_full_scan(&dom);
        assert_style_values_match_cold(&mut dom);
    }

    #[test]
    fn direction_positional_and_sibling_has_arguments_stay_local() {
        // Wikipedia: `.mw-cite-dir-auto:has(.reference-text:dir(ltr))` and
        // `a:has(+ .mw-editsection-divider + a.mw-editsection-visualeditor:last-of-type)`.
        let mut dom = Dom::parse_document(
            "<style>.cite:has(.ref:dir(rtl)) .num{color:red}\
             a:has(+ .divider + a.ve:last-of-type){width:7px}\
             .menu:has(input:checked) .label{height:3px}\
             ul.list:has(> li.hot:first-child){color:blue}\
             .chat:has(.bar:not(.dismissed, .loading)) .note{color:green}\
             .toggle:has(.switch:disabled) .knob{width:4px}</style>\
             <div class=cite id=cite><span class=num id=num>1</span><span class=ref id=ref>r</span></div>\
             <p id=edit><a id=edit_link href=#>edit</a><span class=divider>|</span><a class=ve id=ve href=#>ve</a></p>\
             <div class=menu><input type=checkbox id=box><b class=label id=label>l</b></div>\
             <ul class=list id=list><li id=first>a</li></ul>\
             <div class=chat id=chat><b class=note id=note>n</b></div>\
             <div class=toggle><fieldset disabled id=fieldset></fieldset><input class=switch id=switch><b class=knob id=knob>k</b></div>\
             <section id=elsewhere></section>\
             <aside id=stable><span id=stable_child>independent</span></aside>",
        );
        let value = |dom: &Dom, id: &str, property: &str| {
            dom.computed_value_resolved(dom.get_by_id(id).unwrap(), property)
        };
        assert_eq!(value(&dom, "edit_link", "width").as_deref(), Some("7px"));
        let before = cached(&dom, "stable_child");
        let epoch = dom.style_value_epoch;
        let elsewhere = dom.get_by_id("elsewhere").unwrap();
        let row = dom.create_element("div");
        dom.set_text(row, "row");
        dom.append(elsewhere, row);
        dom.detach(row);
        assert!(std::rc::Rc::ptr_eq(&before, &cached(&dom, "stable_child")));
        // A sibling-relative argument restyles its anchors' parent subtree.
        let ve = dom.get_by_id("ve").unwrap();
        let edit = dom.get_by_id("edit").unwrap();
        dom.detach(ve);
        assert_ne!(value(&dom, "edit_link", "width").as_deref(), Some("7px"));
        dom.append(edit, ve);
        assert_eq!(value(&dom, "edit_link", "width").as_deref(), Some("7px"));
        // :dir() inside :has() follows a moved descendant's new ancestry.
        let cite = dom.get_by_id("cite").unwrap();
        let rtl = dom.create_element("span");
        dom.set_attr(rtl, "dir", "rtl");
        dom.append(cite, rtl);
        dom.append(rtl, dom.get_by_id("ref").unwrap());
        assert_eq!(value(&dom, "num", "color").as_deref(), Some("red"));
        // Positional arguments under a `>` step.
        let list = dom.get_by_id("list").unwrap();
        let hot = dom.create_element("li");
        dom.set_attr(hot, "class", "hot");
        dom.insert_before(list, hot, dom.get_by_id("first"));
        assert_eq!(value(&dom, "list", "color").as_deref(), Some("blue"));
        let cold = dom.create_element("li");
        dom.insert_before(list, cold, Some(hot));
        assert_ne!(value(&dom, "list", "color").as_deref(), Some("blue"));
        // :checked inside :has() follows the attribute path.
        dom.set_attr(dom.get_by_id("box").unwrap(), "checked", "");
        assert_eq!(value(&dom, "label", "height").as_deref(), Some("3px"));
        // Discourse: `:has(.chat-pinned-bar:not(.--dismissed,.--loading))`.
        let bar = dom.create_element("i");
        dom.set_attr(bar, "class", "bar");
        dom.append(dom.get_by_id("chat").unwrap(), bar);
        assert_eq!(value(&dom, "note", "color").as_deref(), Some("green"));
        dom.set_attr(bar, "class", "bar dismissed");
        assert_ne!(value(&dom, "note", "color").as_deref(), Some("green"));
        // Discourse: `.d-toggle-switch:has(.composer-event__livestream-switch:disabled)`;
        // moving the control into a disabled fieldset disables it.
        assert_ne!(value(&dom, "knob", "width").as_deref(), Some("4px"));
        dom.append(
            dom.get_by_id("fieldset").unwrap(),
            dom.get_by_id("switch").unwrap(),
        );
        assert_eq!(value(&dom, "knob", "width").as_deref(), Some("4px"));
        assert_eq!(
            dom.style_value_epoch, epoch,
            "a :has() argument expired the document"
        );
        assert!(std::rc::Rc::ptr_eq(&before, &cached(&dom, "stable_child")));
        assert_matches_full_scan(&dom);
        assert_style_values_match_cold(&mut dom);
    }

    #[test]
    fn local_state_selectors_keep_unrelated_child_list_changes_local() {
        // Discourse: `:lang(zh_CN)` (a Latin language here: CJK text would load
        // a process-wide fallback font under parallel layout-cache tests),
        // `#input:not(:placeholder-shown)+.submit`,
        // `:focus:required`, `.node:has(.socket:hover) .icon`.
        let mut dom = Dom::parse_document(
            "<style>.activity:lang(fr){color:red} #input:not(:placeholder-shown)+.submit{width:20px}\
             input:required{height:7px} textarea:placeholder-shown{color:blue}\
             .node:has(.socket:hover) .icon{width:9px} [contenteditable]:read-write{color:green}</style>\
             <div lang=fr><span class=activity id=activity>x</span></div>\
             <input id=input placeholder=p required><b class=submit id=submit>s</b>\
             <textarea id=area placeholder=hint></textarea>\
             <div class=node><i class=socket id=socket>o</i><b class=icon id=icon>i</b></div>\
             <div contenteditable id=editor><span id=editable>e</span></div>\
             <section id=list></section>\
             <aside id=stable><span id=stable_child>independent</span></aside>",
        );
        let value = |dom: &Dom, id: &str, property: &str| {
            dom.computed_value_resolved(dom.get_by_id(id).unwrap(), property)
        };
        assert_eq!(value(&dom, "activity", "color").as_deref(), Some("red"));
        assert_eq!(value(&dom, "area", "color").as_deref(), Some("blue"));
        let before = cached(&dom, "stable_child");
        let epoch = dom.style_value_epoch;
        let list = dom.get_by_id("list").unwrap();
        let row = dom.create_element("div");
        dom.set_text(row, "row");
        dom.append(list, row);
        dom.detach(row);
        assert_eq!(
            dom.style_value_epoch, epoch,
            "a child-list change expired the document"
        );
        assert!(std::rc::Rc::ptr_eq(&before, &cached(&dom, "stable_child")));
        assert_matches_full_scan(&dom);
        // A textarea's own text children decide its :placeholder-shown.
        let area = dom.get_by_id("area").unwrap();
        let text = dom.create_text("typed");
        dom.append(area, text);
        assert_ne!(value(&dom, "area", "color").as_deref(), Some("blue"));
        dom.detach(text);
        assert_eq!(value(&dom, "area", "color").as_deref(), Some("blue"));
        // Moved content takes its new ancestors' language and editability.
        let moved = dom.get_by_id("activity").unwrap();
        dom.append(dom.get_by_id("editor").unwrap(), moved);
        assert_ne!(value(&dom, "activity", "color").as_deref(), Some("red"));
        assert_eq!(value(&dom, "editable", "color").as_deref(), Some("green"));
        // Hover transitions still restyle :has() anchors.
        dom.set_hover_chain(dom.get_by_id("socket"));
        assert_eq!(value(&dom, "icon", "width").as_deref(), Some("9px"));
        assert_matches_full_scan(&dom);
        assert_style_values_match_cold(&mut dom);
    }

    #[test]
    fn relational_anchor_invalidation_covers_siblings_moves_and_complex_fallbacks() {
        for selector in [
            ".anchor:has(> .hit) .label",
            ".anchor:has(.wrapper > [data-hit]) .label",
            ".anchor:has(+ .hit) .label",
            ".anchor:has(~ .wrapper .hit) .label",
            ":not(.anchor:has(.hit)) > .label",
            ":is(.anchor:has(.hit)) + .tail .label",
            ".anchor:has(.hit:first-child) .label",
            ".anchor:has(:is(.theme .hit)) .label",
            ".anchor:has(.hit) .label::before",
        ] {
            let mut dom = Dom::parse_document(&format!(
                "<style>{selector}{{color:red;width:70px;content:'yes'}}</style>\
                 <main id=root><section id=anchor class=anchor><i class=label>label</i>\
                 <div id=inside class=wrapper></div></section>\
                 <div id=after class='wrapper tail'><b class=label>after</b></div></main>\
                 <aside id=detached></aside>"
            ));
            let root = dom.get_by_id("root").unwrap();
            let anchor = dom.get_by_id("anchor").unwrap();
            let inside = dom.get_by_id("inside").unwrap();
            let after = dom.get_by_id("after").unwrap();
            let hit = dom.create_element("b");
            dom.set_attr(hit, "class", "hit");
            dom.set_attr(hit, "data-hit", "yes");
            assert_matches_full_scan(&dom);
            for parent in [anchor, inside, after, root] {
                dom.append(parent, hit);
                assert_matches_full_scan(&dom);
                dom.set_attr(hit, "class", "miss");
                assert_matches_full_scan(&dom);
                dom.set_attr(hit, "class", "hit");
                assert_matches_full_scan(&dom);
                dom.remove_attr(hit, "data-hit");
                assert_matches_full_scan(&dom);
                dom.set_attr(hit, "data-hit", "yes");
                assert_matches_full_scan(&dom);
                dom.detach(hit);
                assert_matches_full_scan(&dom);
            }
            dom.insert_before(root, hit, Some(after));
            assert_matches_full_scan(&dom);
            dom.append(after, hit);
            dom.set_attr(root, "class", "theme");
            assert_matches_full_scan(&dom);
            dom.remove_attr(root, "class");
            assert_matches_full_scan(&dom);
            dom.replace_all_children(after, Vec::new());
            assert_matches_full_scan(&dom);
            assert_style_values_match_cold(&mut dom);
        }
    }

    #[test]
    fn control_values_and_directional_insertions_preserve_unrelated_styles() {
        let mut dom = Dom::parse_document(
            "<style>:dir(rtl){color:red} :dir(ltr){color:green}</style>\
             <main dir=ltr><form id=form><input id=input></form><aside id=stable>kept</aside></main>\
             <section id=auto dir=auto><span id=dependent></span></section>",
        );
        let stable = cached(&dom, "stable");
        let input = dom.get_by_id("input").unwrap();
        dom.set_input_value(input, "typed", true);
        assert!(std::rc::Rc::ptr_eq(&stable, &cached(&dom, "stable")));
        let probe = dom.create_element("span");
        dom.set_text(probe, "measurement");
        dom.append(dom.get_by_id("form").unwrap(), probe);
        assert!(std::rc::Rc::ptr_eq(&stable, &cached(&dom, "stable")));
        assert_style_values_match_cold(&mut dom);
        let dependent = dom.get_by_id("dependent").unwrap();
        let before = dom.matched_rules(dependent);
        dom.set_text(probe, "אבג");
        dom.append(dom.get_by_id("auto").unwrap(), probe);
        assert!(
            !std::rc::Rc::ptr_eq(&before, &dom.matched_rules(dependent)),
            "automatic directionality must retain full dependency invalidation"
        );
        assert_style_values_match_cold(&mut dom);
        dom.detach(probe);
        assert_style_values_match_cold(&mut dom);
    }

    #[test]
    fn typing_preserves_styles_until_direction_or_emptiness_changes() {
        // HTML #text-node-directionality and Selectors 4 :dir()/:empty:
        // changing an existing Text node leaves every element selector
        // unchanged when its first strong direction and emptiness agree.
        let mut dom = Dom::parse_document(
            "<style>:dir(rtl){color:red} :dir(ltr){color:green} \
             body:has(#editor:empty) #dependent{color:blue} \
             p:nth-child(2 of :not(:empty)){padding:2px}</style> \
             <div id=editor dir=auto>a</div><aside id=dependent>stable</aside>",
        );
        let node = dom.children(dom.get_by_id("editor").unwrap())[0];
        for (text, unchanged) in [
            ("ab", true),
            ("🙂 abc אבג", true),
            ("123 אבג", false),
            ("مرحبا xyz", true),
            ("123", false),
            ("456", true),
            ("", false),
        ] {
            let before = cached(&dom, "dependent");
            dom.set_text(node, text);
            assert_eq!(
                std::rc::Rc::ptr_eq(&before, &cached(&dom, "dependent")),
                unchanged,
                "{text:?}"
            );
            assert_matches_full_scan(&dom);
            assert_style_values_match_cold(&mut dom);
        }
        assert_eq!(text_node_directionality("\u{202a}123🙂"), None);
        assert_eq!(text_node_directionality("\u{202a}123אa"), Some(true));
        assert_eq!(text_node_directionality("123aא"), Some(false));
    }

    #[test]
    fn text_replacement_with_stable_direction_reuses_unrelated_layout() {
        // DOM #string-replace-all creates a new Text node; HTML
        // #contained-text-auto-directionality only reads its first strong
        // direction. An unchanged contribution must not expire the whole
        // direction ancestor's unrelated styles and layout.
        let _inputs = crate::layout2::stable_global_layout_inputs();
        let cards = "<div class=card><span>Alpha</span><span>Beta</span></div>".repeat(80);
        let html = format!(
            "<!doctype html><style>body:dir(ltr) #island{{color:green}}\
             body:dir(rtl) #island{{color:red}}.card{{display:flex}}\
             #editor{{width:180px}}</style><body dir=auto>\
             <div id=editor contenteditable>hello</div><main id=island>{cards}</main></body>"
        );
        let mut dom = Dom::parse_document(&html);
        let editor = dom.get_by_id("editor").unwrap();
        let island = dom.get_by_id("island").unwrap();
        let base = url::Url::parse("https://example.test/").unwrap();
        let viewport = crate::layout2::Viewport::new(640.0, 480.0);
        let controls = Default::default();
        let images = Default::default();
        let measure = |dom: &Dom| {
            crate::layout2::measure_retained_layout(dom, &base, viewport, &[], &controls, &images)
        };
        measure(&dom);
        let old_text = dom.children(editor)[0];
        let retained = dom.cascaded_maps(island);

        dom.set_text(editor, "hello world");
        let new_text = dom.children(editor)[0];
        assert_ne!(old_text, new_text, "replace-all creates a new node");
        assert!(dom.node(old_text).parent.is_none());
        assert_eq!(dom.node(new_text).parent, Some(editor));
        let warm = measure(&dom);
        assert!(std::rc::Rc::ptr_eq(&retained, &dom.cascaded_maps(island)));
        assert!(
            warm.work.tree_hits > 0,
            "unchanged box trees must be reused"
        );
        assert!(
            warm.work.tree_builds <= 8,
            "stable text direction rebuilt {} box trees",
            warm.work.tree_builds
        );

        let warm =
            crate::layout2::lay_out_graphical(&dom, &base, viewport, &[], &controls, &images);
        dom.force_cold_style_layout_for_test();
        let cold =
            crate::layout2::lay_out_graphical(&dom, &base, viewport, &[], &controls, &images);
        assert!(
            warm.presentation_eq(&cold),
            "warm and cold renderings differ"
        );
    }

    #[test]
    fn text_replacement_tracks_direction_empty_and_comments() {
        // CSS Selectors 4 #the-dir-pseudo and #the-empty-pseudo. A changed
        // first strong character or :empty status must still update selectors;
        // neutral text and comments do not supply a strong direction.
        let mut dom = Dom::parse_document(
            "<!doctype html><html dir=rtl><head><style>\
             body:dir(ltr) #stable{color:green} body:dir(rtl) #stable{color:red}\
             #editor:empty + #stable{padding-left:7px}</style></head>\
             <body dir=auto><div id=editor>A</div><aside id=stable>123</aside></body></html>",
        );
        let editor = dom.get_by_id("editor").unwrap();
        let stable = dom.get_by_id("stable").unwrap();
        for (text, color, empty, unchanged) in [
            ("Alpha", "green", false, true),
            ("אבג", "red", false, false),
            ("אב", "red", false, true),
            ("123", "green", false, false),
            (" ", "green", true, false),
            ("", "green", true, true),
            ("🙂a", "green", false, false),
        ] {
            let previous = dom.children(editor).first().copied();
            let retained = dom.cascaded_maps(stable);
            dom.set_text(editor, text);
            let current = dom.children(editor).first().copied();
            if let Some(previous) = previous {
                assert!(dom.node(previous).parent.is_none(), "{text:?}");
                assert_ne!(Some(previous), current, "{text:?}");
            }
            assert_eq!(
                std::rc::Rc::ptr_eq(&retained, &dom.cascaded_maps(stable)),
                unchanged,
                "unrelated style reuse for {text:?}"
            );
            assert_eq!(dom.computed_value(stable, "color").as_deref(), Some(color));
            assert_eq!(
                dom.computed_value(stable, "padding-left").as_deref(),
                empty.then_some("7px")
            );
            assert_matches_full_scan(&dom);
            assert_style_values_match_cold(&mut dom);
        }

        dom.set_text(editor, "אבג");
        let retained = dom.cascaded_maps(stable);
        let neutral = dom.create_text("123 ");
        let comment = dom.create_comment("English does not determine direction");
        let rtl = dom.create_text("אבג again");
        dom.replace_all_children(editor, vec![neutral, comment, rtl]);
        assert!(std::rc::Rc::ptr_eq(&retained, &dom.cascaded_maps(stable)));
        assert_eq!(dom.computed_value(stable, "color").as_deref(), Some("red"));
        assert_matches_full_scan(&dom);
        assert_style_values_match_cold(&mut dom);
    }

    #[test]
    fn input_value_state_invalidates_placeholder_and_directional_subjects() {
        let mut dom = Dom::parse_document(
            "<style>input:placeholder-shown + aside{color:red}\
             form:has(input:placeholder-shown){width:100px}\
             input:dir(rtl) + aside{font-size:30px}</style>\
             <form><input id=input placeholder=hint dir=auto><aside id=other>other</aside></form>",
        );
        let input = dom.get_by_id("input").unwrap();
        let other = dom.get_by_id("other").unwrap();
        assert_style_values_match_cold(&mut dom);
        for value in ["typed", "אבג", ""] {
            dom.set_input_value(input, value, true);
            assert_eq!(
                dom.computed_value_resolved(other, "color").as_deref() == Some("red"),
                value.is_empty()
            );
            assert_style_values_match_cold(&mut dom);
            assert_matches_full_scan(&dom);
        }
    }

    #[test]
    fn selector_invalidation_preserves_independent_matches_but_updates_cascade() {
        let mut dom = Dom::parse_document(
            r#"<style>
            #a { color:red; width:50px } #b { color:green }
            [data-state] { color:blue }
        </style><div id="a"></div><div id="b"></div>"#,
        );
        let a = dom.get_by_id("a").unwrap();
        let a_before = cached(&dom, "a");
        let b_before = cached(&dom, "b");
        dom.set_attr(a, "style", "color:purple;width:123px");
        assert_eq!(dom.computed_style(a, "width").as_deref(), Some("123px"));
        assert_eq!(dom.computed_style(a, "color").as_deref(), Some("purple"));
        assert!(std::rc::Rc::ptr_eq(&a_before, &cached(&dom, "a")));
        assert!(std::rc::Rc::ptr_eq(&b_before, &cached(&dom, "b")));
        dom.set_attr(a, "data-state", "on");
        assert!(
            !std::rc::Rc::ptr_eq(&a_before, &cached(&dom, "a")),
            "attribute selector must be reevaluated"
        );
        assert!(
            std::rc::Rc::ptr_eq(&b_before, &cached(&dom, "b")),
            "local dependency must not discard unrelated matches"
        );
        assert_matches_full_scan(&dom);
        dom.remove_attr(a, "data-state");
        assert_matches_full_scan(&dom);
    }

    #[test]
    fn relational_matching_does_not_discard_candidates_after_a_work_limit() {
        let dom = Dom::parse_document(&format!(
            "<main id=anchor><b class=hit></b>{}</main><aside id=after>following</aside>",
            "<i></i>".repeat(10_000)
        ));
        for selector in [
            "#anchor:has(> .hit)",
            "#anchor:has(.hit)",
            "#anchor:not(:has(.missing))",
        ] {
            let parsed = SelectorList::parse(selector).unwrap();
            assert_eq!(
                dom.query(DOCUMENT, &parsed, false),
                vec![dom.get_by_id("anchor").unwrap()]
            );
        }
        let parsed = SelectorList::parse("#anchor:has(+ #after)").unwrap();
        assert_eq!(
            dom.query(DOCUMENT, &parsed, false),
            vec![dom.get_by_id("anchor").unwrap()]
        );
    }

    #[test]
    fn attribute_dependency_paths_match_uncached_selectors_in_both_directions() {
        // Selectors 4 #matches, #negation, #relational and #the-nth-child-pseudo.
        // Exercise both acquiring and losing a match, including dependencies
        // outside a :has() argument's forward relative subtree.
        let selectors = [
            ".flag > section > span",
            ".flag + section span",
            ".flag ~ section > span",
            "section:is(.flag > section) > span",
            "section:not(.flag + section) span",
            "section:where(:not(.flag section)) > span",
            "section:has(> span.flag) + section span",
            "section:has(+ section > span.flag) > span",
            "section:has(~ section .flag) span",
            "main:has(section:is(.flag > section)) > section > span",
            "main:has(section:not(.flag + section)) > section > span",
            "section:not(:has(> .flag)) + section > span",
            "section:nth-child(2 of .flag) > span",
            "section:nth-last-child(2 of :not(.flag)) > span",
            "section:nth-child(2 of .flag > section) + section span",
            "section:nth-child(2 of :has(> span.flag)) span",
            "main:has(> section:nth-child(2 of .flag)) > section > span",
            "section:has(> span:nth-child(2 of .flag)) ~ section span",
            "section:is(:has(.flag), :not(.flag + section)) > span",
            "section:is(.flag ~ section, main:not(.flag) > section) span",
            "[class] + section > span",
            "[class~=flag] ~ section span",
        ];
        for selector in selectors {
            let mut dom = Dom::parse_document(&format!(
                "<!doctype html><style>{selector}{{color:red;width:37px;--test:yes}}</style>\
                 <main id=m><section id=a><span id=a1>one</span><span id=a2>two</span></section>\
                 <section id=b><span id=b1>three</span><span id=b2>four</span></section>\
                 <section id=c><span id=c1>five</span></section></main><aside id=stable>stable</aside>"
            ));
            for target in ["m", "a", "a1", "a2", "b", "b1", "b2", "c", "c1"] {
                let node = dom.get_by_id(target).unwrap();
                for value in [Some("flag"), Some("other flag"), Some("other"), None] {
                    assert_matches_full_scan(&dom);
                    assert_style_values_match_cold(&mut dom);
                    if let Some(value) = value {
                        dom.set_attr(node, "class", value);
                    } else {
                        dom.remove_attr(node, "class");
                    }
                    assert_matches_full_scan(&dom);
                    assert_style_values_match_cold(&mut dom);
                }
            }
        }
    }

    #[test]
    fn relational_and_checked_attribute_paths_retain_independent_styles() {
        let mut dom = Dom::parse_document(
            "<style>input:checked + label{color:red} section:has(> input:checked) .badge{width:20px}\
             section:nth-child(2 of :has(input:checked)) .badge{height:17px}</style>\
             <main><section><input id=check type=checkbox><label id=label>label</label><b class=badge>badge</b></section>\
             <section><input type=checkbox checked><b class=badge>badge</b></section></main>\
             <aside id=stable><span id=stable_child>independent</span></aside>",
        );
        let check = dom.get_by_id("check").unwrap();
        let stable = dom.get_by_id("stable_child").unwrap();
        for checked in [true, false, true, false] {
            assert_matches_full_scan(&dom);
            let matches = cached(&dom, "stable_child");
            let cascade = dom.cascaded_maps(stable);
            let epoch = dom.style_value_epoch;
            if checked {
                dom.set_attr(check, "checked", "");
            } else {
                dom.remove_attr(check, "checked");
            }
            assert_eq!(
                dom.style_value_epoch, epoch,
                "local state expired the document"
            );
            assert!(std::rc::Rc::ptr_eq(&matches, &cached(&dom, "stable_child")));
            assert!(std::rc::Rc::ptr_eq(&cascade, &dom.cascaded_maps(stable)));
            assert_eq!(
                dom.computed_value_resolved(dom.get_by_id("label").unwrap(), "color")
                    .as_deref()
                    == Some("red"),
                checked
            );
            assert_matches_full_scan(&dom);
            assert_style_values_match_cold(&mut dom);
        }
    }

    #[test]
    fn inherited_state_paths_include_descendants_but_not_unrelated_branches() {
        for (attribute, value, selector) in [
            ("disabled", "", "input:disabled + span"),
            ("contenteditable", "true", "div:read-write + span"),
            ("lang", "fr", "div:lang(fr) + span"),
        ] {
            let mut dom = Dom::parse_document(&format!(
                "<style>{selector}{{color:red}}</style><fieldset id=parent><legend><input><span>legend</span></legend>\
                 <input><span>control</span><div>editable/language</div><span>following</span></fieldset>\
                 <aside id=stable>unrelated</aside>"
            ));
            let parent = dom.get_by_id("parent").unwrap();
            let stable = dom.get_by_id("stable").unwrap();
            for set in [true, false] {
                assert_matches_full_scan(&dom);
                let before = dom.cascaded_maps(stable);
                if set {
                    dom.set_attr(parent, attribute, value);
                } else {
                    dom.remove_attr(parent, attribute);
                }
                assert!(std::rc::Rc::ptr_eq(&before, &dom.cascaded_maps(stable)));
                assert_matches_full_scan(&dom);
                assert_style_values_match_cold(&mut dom);
            }
        }
    }

    #[test]
    fn selector_invalidation_follows_descendants_siblings_and_logical_arguments() {
        let mut dom = Dom::parse_document(
            r#"<style>
            [data-desc] .leaf { color:red }
            [data-next] + .after .leaf { width:111px }
            [data-later] ~ .after { height:13px }
            :is([data-inner] .nested, [data-direct]) + .tail .leaf { color:blue }
            :where([data-where] > .nested) .leaf { color:green }
            .after:not([data-not] .after) .leaf { opacity:0.5 }
        </style><main id="root"><section id="before"><div class="nested" id="nested"><span class="leaf" id="inside">in</span></div>
            <div class="tail"><span class="leaf" id="tail">tail</span></div></section>
            <section class="after" id="after"><span class="leaf" id="outside">out</span></section></main>
            <aside id="unrelated">unrelated</aside>"#,
        );
        assert_matches_full_scan(&dom);
        for target in ["before", "root", "nested", "after", "inside"] {
            for attribute in [
                "data-desc",
                "data-next",
                "data-later",
                "data-inner",
                "data-direct",
                "data-where",
                "data-not",
            ] {
                let node = dom.get_by_id(target).unwrap();
                dom.set_attr(node, attribute, "yes");
                assert_matches_full_scan(&dom);
                dom.remove_attr(node, attribute);
                assert_matches_full_scan(&dom);
            }
        }
        // A descendant dependency on `before` cannot reach the independent
        // aside. (The test above also exercises broader root-sibling cases.)
        let unrelated = cached(&dom, "unrelated");
        let before = dom.get_by_id("before").unwrap();
        dom.set_attr(before, "data-desc", "yes");
        assert!(std::rc::Rc::ptr_eq(&unrelated, &cached(&dom, "unrelated")));
    }

    #[test]
    fn state_attributes_preserve_unrelated_matches_without_losing_dependencies() {
        let mut dom = Dom::parse_document(
            r#"<html dir=ltr><style>
            :dir(rtl) { color:red }
            input:checked + span { width:20px }
            a:any-link + span { height:30px }
            [value=active] + span { color:green }
            </style><section><input id=query><span id=next>next</span>
            <input id=automatic dir=auto><span>automatic</span>
            <input id=check type=checkbox><span>check</span>
            <a id=link></a><span>link</span></section><aside id=independent>independent</aside>
            <section dir=rtl><input id=telephone></section>"#,
        );
        let independent = cached(&dom, "independent");
        let query = dom.get_by_id("query").unwrap();
        dom.set_attr(query, "value", "active");
        assert!(std::rc::Rc::ptr_eq(
            &independent,
            &cached(&dom, "independent")
        ));
        assert_eq!(
            dom.computed_style(dom.get_by_id("next").unwrap(), "color")
                .as_deref(),
            Some("green")
        );
        dom.set_attr(dom.get_by_id("link").unwrap(), "href", "/target");
        assert!(std::rc::Rc::ptr_eq(
            &independent,
            &cached(&dom, "independent")
        ));
        let script = dom.create_element("script");
        dom.set_attr(script, "type", "text/javascript");
        assert!(std::rc::Rc::ptr_eq(
            &independent,
            &cached(&dom, "independent")
        ));
        assert_matches_full_scan(&dom);
        assert_style_values_match_cold(&mut dom);
        for (id, attribute, value) in [
            ("automatic", "value", "שלום"),
            ("automatic", "type", "tel"),
            ("telephone", "type", "tel"),
            ("telephone", "type", "text"),
            ("check", "checked", ""),
            ("check", "type", "text"),
            ("link", "href", ""),
        ] {
            dom.set_attr(dom.get_by_id(id).unwrap(), attribute, value);
            assert_matches_full_scan(&dom);
            assert_style_values_match_cold(&mut dom);
        }
    }

    #[test]
    fn checked_selectors_preserve_styles_during_unrelated_child_mutations() {
        let mut dom = Dom::parse_document(
            r#"<style>
            input:checked + .label { color:red }
            option:checked { color:green }
            #destination input:checked ~ .label { width:15px }
            </style><form id=search><input id=query></form>
            <section id=controls><input id=check type=checkbox checked><b class=label id=label>label</b>
            <select><optgroup id=group><option id=option selected>one</option></optgroup></select></section>
            <section id=destination></section><aside id=independent>independent</aside>"#,
        );
        let independent = cached(&dom, "independent");
        let label = cached(&dom, "label");
        let span = dom.create_element("span");
        dom.set_text(span, "measured text");
        dom.append(dom.get_by_id("search").unwrap(), span);
        dom.detach(span);
        assert!(std::rc::Rc::ptr_eq(
            &independent,
            &cached(&dom, "independent")
        ));
        assert!(std::rc::Rc::ptr_eq(&label, &cached(&dom, "label")));
        assert_matches_full_scan(&dom);
        assert_style_values_match_cold(&mut dom);
        for (id, attr) in [("check", "checked"), ("option", "selected")] {
            let node = dom.get_by_id(id).unwrap();
            dom.remove_attr(node, attr);
            assert_matches_full_scan(&dom);
            assert_style_values_match_cold(&mut dom);
            dom.set_attr(node, attr, "");
            assert_matches_full_scan(&dom);
            assert_style_values_match_cold(&mut dom);
        }
        dom.append(
            dom.get_by_id("destination").unwrap(),
            dom.get_by_id("controls").unwrap(),
        );
        assert_matches_full_scan(&dom);
        assert_style_values_match_cold(&mut dom);
        dom.detach(dom.get_by_id("group").unwrap());
        assert_matches_full_scan(&dom);
        assert_style_values_match_cold(&mut dom);
    }

    #[test]
    fn selector_invalidation_relational_positional_and_state_changes_match_full_scan() {
        let mut dom = Dom::parse_document(
            r#"<style>
            section:has(> [data-selected]) .badge { color:red }
            section:has(+ [data-after]) .badge { color:blue }
            li:nth-child(2 of [data-eligible]) { color:green }
            li:nth-last-child(1 of :is([data-eligible], .active)) ~ li { width:12px }
            input:checked { color:red } input:indeterminate { color:blue }
            input:disabled { width:15px } input:enabled { height:25px }
            :read-write { color:purple } :lang(fr) .badge { height:17px }
            :dir(rtl) { margin-left:3px }
            section:empty { height:9px }
        </style><main id="root"><section id="first"><i class="badge" id="badge"></i><b id="child"></b></section><section id="second"></section>
            <ul><li id="one"></li><li id="two"></li><li id="three"></li></ul>
            <fieldset id="fieldset"><input id="radio1" type="radio" name="group"><input id="radio2" type="radio" name="group"></fieldset></main>"#,
        );
        assert_matches_full_scan(&dom);
        for (target, attribute, value) in [
            ("child", "data-selected", "yes"),
            ("second", "data-after", "yes"),
            ("one", "data-eligible", "yes"),
            ("two", "data-eligible", "yes"),
            ("three", "data-eligible", "yes"),
            ("two", "class", "active"),
            ("radio1", "checked", ""),
            ("fieldset", "disabled", ""),
            ("root", "contenteditable", "true"),
            ("root", "lang", "fr"),
            ("root", "dir", "rtl"),
        ] {
            let node = dom.get_by_id(target).unwrap();
            dom.set_attr(node, attribute, value);
            assert_matches_full_scan(&dom);
        }
        for (target, attribute) in [
            ("child", "data-selected"),
            ("second", "data-after"),
            ("one", "data-eligible"),
            ("radio1", "checked"),
            ("fieldset", "disabled"),
            ("root", "lang"),
            ("root", "dir"),
        ] {
            dom.remove_attr(dom.get_by_id(target).unwrap(), attribute);
            assert_matches_full_scan(&dom);
        }
        dom.set_text(dom.get_by_id("second").unwrap(), "new content");
        assert_matches_full_scan(&dom);
    }

    #[test]
    fn selector_invalidation_does_not_cache_container_query_applicability() {
        let mut dom = Dom::parse_document(
            r#"<style>
            #container { container-type:inline-size; width:300px }
            #child { width:40px }
            @container (width > 200px) { #child { width:160px } }
        </style><div id="container"><div id="child"></div></div>"#,
        );
        let base = url::Url::parse("https://example.com/").unwrap();
        let viewport = crate::layout2::Viewport::new(640., 480.);
        let measure = |dom: &Dom| {
            crate::layout2::measure_boxes_css(
                dom,
                &base,
                viewport,
                &[],
                &Default::default(),
                &Default::default(),
            )
            .0
        };
        let child = dom.get_by_id("child").unwrap();
        assert_eq!(measure(&dom)[&child].width, 160.);
        let selectors = cached(&dom, "child");
        dom.set_attr(dom.get_by_id("container").unwrap(), "style", "width:100px");
        assert_eq!(measure(&dom)[&child].width, 40.);
        assert!(std::rc::Rc::ptr_eq(&selectors, &cached(&dom, "child")));
        assert_matches_full_scan(&dom);
    }

    #[test]
    fn selector_invalidation_style_attribute_selectors_and_inherited_variables_stay_live() {
        let mut dom = Dom::parse_document(
            r#"<style>
            #child { width:var(--size, 40px); color:inherit }
            [style] > #child { height:20px }
            [style*="100"] + #sibling { height:30px }
        </style><div id="parent"><div id="child"></div></div><div id="sibling"></div>"#,
        );
        let child = dom.get_by_id("child").unwrap();
        for style in ["--size:100px;color:red", "--size:200px;color:green", ""] {
            dom.set_attr(dom.get_by_id("parent").unwrap(), "style", style);
            assert_matches_full_scan(&dom);
            let width = dom.computed_value_resolved(child, "width");
            assert_eq!(
                width.as_deref(),
                Some(if style.contains("100") {
                    "100px"
                } else if style.contains("200") {
                    "200px"
                } else {
                    "40px"
                })
            );
        }
        dom.remove_attr(dom.get_by_id("parent").unwrap(), "style");
        assert_matches_full_scan(&dom);
    }

    #[test]
    fn selector_invalidation_shadow_distribution_and_inheritance_match_full_scan() {
        let mut dom = Dom::parse_document(
            r#"<style>
            #item { width:var(--size) }
            #item:lang(fr) { color:red }
            #item:dir(rtl) { height:20px }
        </style><x-host id="host"><span id="item" slot="first"></span></x-host>"#,
        );
        let host = dom.get_by_id("host").unwrap();
        let item = dom.get_by_id("item").unwrap();
        let shadow = dom.attach_shadow(host);
        let mut slots = Vec::new();
        for (name, language, direction, size) in [
            ("first", "fr", "rtl", "120px"),
            ("second", "en", "ltr", "80px"),
        ] {
            let slot = dom.create_element("slot");
            dom.set_attr(slot, "name", name);
            dom.set_attr(slot, "lang", language);
            dom.set_attr(slot, "dir", direction);
            dom.set_attr(slot, "style", &format!("--size:{size}"));
            dom.append(shadow, slot);
            slots.push(slot);
        }
        assert_matches_full_scan(&dom);
        assert_eq!(
            dom.computed_value_resolved(item, "width").as_deref(),
            Some("120px")
        );
        let first = cached(&dom, "item");
        dom.set_attr(item, "slot", "second");
        assert_matches_full_scan(&dom);
        assert!(!std::rc::Rc::ptr_eq(&first, &cached(&dom, "item")));
        assert_eq!(
            dom.computed_value_resolved(item, "width").as_deref(),
            Some("80px")
        );
        dom.set_attr(slots[0], "name", "second");
        assert_matches_full_scan(&dom);
        assert_eq!(
            dom.computed_value_resolved(item, "width").as_deref(),
            Some("120px")
        );
        dom.remove_attr(slots[0], "name");
        assert_matches_full_scan(&dom);
        assert_eq!(
            dom.computed_value_resolved(item, "width").as_deref(),
            Some("80px")
        );
    }

    #[test]
    fn selector_invalidation_structure_is_dependent_but_stylesheets_and_viewport_are_global() {
        let mut dom = Dom::parse_document(
            r#"<style id="sheet">
            #root:empty { width:20px }
            .item:first-child { color:red }
            @media (min-width:700px) { .item { width:90px } }
        </style><main id="root"><span class="item" id="item"></span></main>"#,
        );
        dom.set_viewport_px(640., 480.);
        assert_matches_full_scan(&dom);
        let before = cached(&dom, "item");
        dom.set_viewport_px(800., 480.);
        assert_matches_full_scan(&dom);
        assert!(!std::rc::Rc::ptr_eq(&before, &cached(&dom, "item")));
        let before = cached(&dom, "item");
        let preceding = dom.create_element("span");
        dom.insert_before(
            dom.get_by_id("root").unwrap(),
            preceding,
            dom.get_by_id("item"),
        );
        assert_matches_full_scan(&dom);
        assert!(
            !std::rc::Rc::ptr_eq(&before, &cached(&dom, "item")),
            "first-child changed"
        );
        let before = cached(&dom, "item");
        dom.set_text(dom.get_by_id("sheet").unwrap(), ".item { height:80px }");
        assert_matches_full_scan(&dom);
        assert!(!std::rc::Rc::ptr_eq(&before, &cached(&dom, "item")));
        let before = cached(&dom, "item");
        let child = dom.create_element("span");
        dom.set_attr(child, "class", "item");
        dom.append(dom.get_by_id("root").unwrap(), child);
        assert_matches_full_scan(&dom);
        assert!(
            std::rc::Rc::ptr_eq(&before, &cached(&dom, "item")),
            "without structural rules an unrelated new sibling preserves matches"
        );
    }

    #[test]
    fn validity_pseudo_classes_restyle_controls_and_their_owners() {
        // HTML #selector-valid, #selector-invalid, #selector-user-invalid,
        // #selector-out-of-range, #selector-open and #selector-default:
        // control state that is not an attribute restyles the control, its
        // fieldset ancestors and its form owner (including one named by a
        // form attribute), and unrelated child-list changes stay local.
        let mut dom = Dom::parse_document(
            "<style>input:invalid{color:red} form:invalid{width:7px} fieldset:valid{height:3px}\
             select:invalid + b{color:red} input:user-invalid{font-size:20px}\
             input:out-of-range{line-height:9px} select:open{width:4px} button:default{height:6px}\
             textarea:invalid{color:red}</style>\
             <form id=f><fieldset id=fs><input id=a required></fieldset>\
             <select id=s required><option value=''>pick</option><option>x</option></select>\
             <b id=after>b</b><input id=n type=number max=5 value=3>\
             <textarea id=t required></textarea></form>\
             <input id=outside form=f><button id=late form=f>go</button>\
             <section id=list></section><aside id=stable><span id=stable_child>s</span></aside>",
        );
        let red = |dom: &Dom, id: &str| value_of(dom, id, "color").as_deref() == Some("red");
        assert!(red(&dom, "a") && red(&dom, "after") && red(&dom, "t"));
        assert_eq!(value_of(&dom, "f", "width").as_deref(), Some("7px"));
        assert_ne!(value_of(&dom, "fs", "height").as_deref(), Some("3px"));
        let a = dom.get_by_id("a").unwrap();
        dom.set_input_value(a, "x", true);
        assert!(!red(&dom, "a"));
        assert_eq!(value_of(&dom, "fs", "height").as_deref(), Some("3px"));
        assert_matches_full_scan(&dom);
        // Option selectedness restyles the select's following sibling.
        let options = dom.select_options(dom.get_by_id("s").unwrap());
        dom.set_option_selectedness(options[1], Some(true), Some(true));
        dom.set_option_selectedness(options[0], Some(false), Some(true));
        assert!(!red(&dom, "after"));
        // Character data in a textarea is its default value.
        let t = dom.get_by_id("t").unwrap();
        let text = dom.create_text("");
        dom.append(t, text);
        dom.set_text(text, "words");
        assert!(!red(&dom, "t"));
        assert_ne!(value_of(&dom, "f", "width").as_deref(), Some("7px"));
        assert_matches_full_scan(&dom);
        // A custom error on a control the form attribute associates.
        let outside = dom.get_by_id("outside").unwrap();
        dom.set_custom_validity_error(outside, true);
        assert_eq!(value_of(&dom, "f", "width").as_deref(), Some("7px"));
        dom.set_custom_validity_error(outside, false);
        assert_ne!(value_of(&dom, "f", "width").as_deref(), Some("7px"));
        // User validity and range state.
        dom.set_user_validity(a, true);
        dom.set_input_value(a, "", true);
        assert_eq!(value_of(&dom, "a", "font-size").as_deref(), Some("20px"));
        let n = dom.get_by_id("n").unwrap();
        dom.set_input_value(n, "9", true);
        assert_eq!(value_of(&dom, "n", "line-height").as_deref(), Some("9px"));
        // A shown drop-down box.
        dom.set_picker_open(dom.get_by_id("s").unwrap(), true);
        assert_eq!(value_of(&dom, "s", "width").as_deref(), Some("4px"));
        // The form's first submit button, by tree order.
        assert_eq!(value_of(&dom, "late", "height").as_deref(), Some("6px"));
        let early = dom.create_element("button");
        dom.append(dom.get_by_id("f").unwrap(), early);
        assert_ne!(value_of(&dom, "late", "height").as_deref(), Some("6px"));
        assert_matches_full_scan(&dom);
        // A child-list change without controls keeps unrelated matches.
        let before = cached(&dom, "stable_child");
        let epoch = dom.style_value_epoch;
        let list = dom.get_by_id("list").unwrap();
        let row = dom.create_element("div");
        dom.set_text(row, "row");
        dom.append(list, row);
        dom.detach(row);
        assert_eq!(
            dom.style_value_epoch, epoch,
            "a control-free change expired the document"
        );
        assert!(std::rc::Rc::ptr_eq(&before, &cached(&dom, "stable_child")));
        // Inserting a control the form owns changes the form.
        let required = dom.create_element("input");
        dom.set_attr(required, "required", "");
        dom.append(dom.get_by_id("f").unwrap(), required);
        assert_eq!(value_of(&dom, "f", "width").as_deref(), Some("7px"));
        assert_matches_full_scan(&dom);
        assert_style_values_match_cold(&mut dom);
    }

    #[test]
    fn radio_group_validity_restyles_every_member() {
        let mut dom = Dom::parse_document(
            "<style>input:invalid{color:red} :heading(2){width:5px}</style>\
             <form><input id=a type=radio name=g required><input id=b type=radio name=g></form>\
             <section id=sec><h1 id=h>h</h1></section>",
        );
        let red = |dom: &Dom, id: &str| value_of(dom, id, "color").as_deref() == Some("red");
        assert!(red(&dom, "a") && red(&dom, "b"));
        dom.set_checkedness(dom.get_by_id("b").unwrap(), true, Some(true));
        assert!(!red(&dom, "a") && !red(&dom, "b"));
        assert_matches_full_scan(&dom);
        // HTML #heading-levels-&-offsets: an ancestor's headingoffset.
        assert_ne!(value_of(&dom, "h", "width").as_deref(), Some("5px"));
        dom.set_attr(dom.get_by_id("sec").unwrap(), "headingoffset", "1");
        assert_eq!(value_of(&dom, "h", "width").as_deref(), Some("5px"));
        assert_matches_full_scan(&dom);
        assert_style_values_match_cold(&mut dom);
    }

    #[test]
    fn file_selection_restyles_required_file_inputs() {
        // HTML #file-upload-state-(type=file): a required File Upload input
        // with no selected files suffers from being missing, which its form
        // owner's :invalid observes too.
        let mut dom = Dom::parse_document(
            "<style>input:invalid{color:red} form:invalid{width:7px}</style>\
             <form id=f><input id=file type=file required></form>",
        );
        let red = |dom: &Dom| value_of(dom, "file", "color").as_deref() == Some("red");
        let form_invalid = |dom: &Dom| value_of(dom, "f", "width").as_deref() == Some("7px");
        assert!(red(&dom) && form_invalid(&dom));
        let file = dom.get_by_id("file").unwrap();
        assert!(dom.set_input_files(file, vec![String::from("notes.txt")]));
        assert!(!red(&dom) && !form_invalid(&dom));
        assert_matches_full_scan(&dom);
        assert!(dom.set_input_files(file, Vec::new()));
        assert!(red(&dom) && form_invalid(&dom));
        assert_matches_full_scan(&dom);
        assert_style_values_match_cold(&mut dom);
    }
}
