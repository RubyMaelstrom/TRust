//! Read-only style inputs shared by the serial and parallel selector matchers.
//!
//! Selectors 4 #match-against-element is a function of the element tree, its
//! attributes and a few document states: the hover chain, focused areas, the
//! fragment target, popover/modal flags and form-control values. `StyleView`
//! holds plain references to exactly those inputs and the matcher is
//! implemented once, on the view. The DOM's lazily filled `RefCell` caches are
//! deliberately unreachable from it; callers pass per-thread memo storage in
//! `SelectorContext` instead.
//!
//! The view is not `Sync` by itself: the node arena stores attribute values as
//! `StrTendril`s, which are `!Sync`. `SharedView` is the one narrowly scoped
//! exception, used only while `style_pool` runs a parallel pass.

use super::*;

/// Read access to the node arena. This is the only path by which matcher code
/// reaches `Node` data, and it only ever yields ids, booleans, names and
/// `&str` slices: never `&Node`, `&Attribute` or `&StrTendril`. `SharedView`'s
/// safety argument depends on that, so keep new accessors in the same shape.
#[derive(Clone, Copy)]
pub(super) struct NodesRef<'a>(
    &'a arena::DenseIdMap<Node>,
    Option<&'a FxHashMap<NodeId, (NodeId, String)>>,
);

impl<'a> NodesRef<'a> {
    #[inline]
    pub(super) fn new(nodes: &'a arena::DenseIdMap<Node>) -> Self {
        Self(nodes, None)
    }

    /// Only styling and selector matching see an animated SVG class.
    /// Ordinary attribute reads use new() and the original arena.
    #[inline]
    fn animated_class(self, id: NodeId) -> Option<&'a str> {
        self.1?.get(&id).map(|(_, v)| v.as_str())
    }

    #[inline]
    pub(super) fn contains(self, id: NodeId) -> bool {
        self.0.get(id).is_some()
    }

    /// Tree parent (DOM parent, not composed). Panics for an unknown id.
    #[inline]
    pub(super) fn parent(self, id: NodeId) -> Option<NodeId> {
        self.0[id].parent
    }

    /// Tree parent, `None` for an unknown id.
    #[inline]
    pub(super) fn parent_of(self, id: NodeId) -> Option<NodeId> {
        self.0.get(id)?.parent
    }

    /// `None` for an unknown id, else its tree parent.
    #[inline]
    pub(super) fn try_parent(self, id: NodeId) -> Option<Option<NodeId>> {
        self.0.get(id).map(|node| node.parent)
    }

    #[inline]
    pub(super) fn first_child(self, id: NodeId) -> Option<NodeId> {
        self.0[id].first_child
    }

    /// First child, `None` for an unknown id.
    #[inline]
    pub(super) fn first_child_of(self, id: NodeId) -> Option<NodeId> {
        self.0.get(id)?.first_child
    }

    #[inline]
    pub(super) fn last_child(self, id: NodeId) -> Option<NodeId> {
        self.0[id].last_child
    }

    #[inline]
    pub(super) fn next_sibling(self, id: NodeId) -> Option<NodeId> {
        self.0[id].next_sibling
    }

    #[inline]
    pub(super) fn prev_sibling(self, id: NodeId) -> Option<NodeId> {
        self.0[id].prev_sibling
    }

    #[inline]
    pub(super) fn owner_document(self, id: NodeId) -> NodeId {
        self.0[id].owner_document
    }

    /// Node document, `None` for an unknown id.
    #[inline]
    pub(super) fn owner_document_of(self, id: NodeId) -> Option<NodeId> {
        Some(self.0.get(id)?.owner_document)
    }

    #[inline]
    pub(super) fn is_document(self, id: NodeId) -> bool {
        matches!(self.0[id].data, NodeData::Document)
    }

    #[inline]
    pub(super) fn is_element(self, id: NodeId) -> bool {
        matches!(self.0[id].data, NodeData::Element { .. })
    }

    /// Whether `id` can have element descendants in its tree: an element, a
    /// Document or a DocumentFragment, rather than character data.
    #[inline]
    pub(super) fn is_container(self, id: NodeId) -> bool {
        matches!(
            self.0[id].data,
            NodeData::Element { .. } | NodeData::Document | NodeData::Fragment
        )
    }

    /// The element's namespace URI, `None` for non-elements or no namespace.
    #[inline]
    pub(super) fn namespace_uri(self, id: NodeId) -> Option<&'a str> {
        match &self.0.get(id)?.data {
            NodeData::Element { name, .. } => {
                let ns = &*name.ns;
                (!ns.is_empty()).then_some(ns)
            }
            _ => None,
        }
    }

    /// DOM #concept-slotable: Element and Text nodes (CDATASection included).
    #[inline]
    pub(super) fn is_slottable(self, id: NodeId) -> bool {
        self.0.get(id).is_some_and(|node| {
            matches!(
                node.data,
                NodeData::Element { .. } | NodeData::Text(_) | NodeData::CData(_)
            )
        })
    }

    /// The character data of a Text node.
    #[inline]
    pub(super) fn text(self, id: NodeId) -> Option<&'a str> {
        match &self.0[id].data {
            NodeData::Text(text) | NodeData::CData(text) => Some(text),
            _ => None,
        }
    }

    #[inline]
    pub(super) fn tag_name(self, id: NodeId) -> Option<&'a str> {
        match &self.0.get(id)?.data {
            NodeData::Element { name, .. } => Some(&name.local),
            _ => None,
        }
    }

    /// The renderer's historical ASCII case-insensitive attribute lookup.
    #[inline]
    pub(super) fn attr(self, id: NodeId, name: &str) -> Option<&'a str> {
        if name == "class"
            && let Some(value) = self.animated_class(id)
        {
            return Some(value);
        }
        let NodeData::Element {
            name: element,
            attrs,
            ..
        } = &self.0.get(id)?.data
        else {
            return None;
        };
        // HTML #terminology: unqualified content attributes have no
        // namespace. An unrelated attribute with the same local name
        // cannot set input type, assign a slot or activate a resource.
        // SVG 2 #XLinkRefAttrs and HTML #language still consult the
        // corresponding namespaced attributes, irrespective of prefix.
        if name == "xml:lang" {
            return attrs
                .iter()
                .find(|a| a.name.ns == ns!(xml) && &*a.name.local == "lang")
                .map(|a| &*a.value);
        }
        if let Some(a) = attrs
            .iter()
            .find(|a| a.name.ns.is_empty() && str::eq_ignore_ascii_case(&a.name.local, name))
        {
            return Some(&a.value);
        }
        if element.ns == ns!(svg) && matches!(name, "href" | "xlink:href") {
            return attrs
                .iter()
                .find(|a| a.name.ns == ns!(xlink) && &*a.name.local == "href")
                .map(|a| &*a.value);
        }
        None
    }

    #[inline]
    pub(super) fn null_attr(self, id: NodeId, local: &str) -> Option<&'a str> {
        if local == "class"
            && let Some(value) = self.animated_class(id)
        {
            return Some(value);
        }
        self.attrs_in_no_namespace(id)
            .find_map(|(name, value)| (name == local).then_some(value))
    }

    /// HTML #language. Resolve both attributes in one traversal. Only
    /// the namespace (never a literal "xml:" prefix) identifies xml:lang.
    pub(super) fn language_attribute(self, id: NodeId) -> Option<&'a str> {
        let NodeData::Element { name, attrs, .. } = &self.0.get(id)?.data else {
            return None;
        };
        let mut local = None;
        for attr in attrs {
            if &*attr.name.local != "lang" {
                continue;
            }
            if attr.name.ns == ns!(xml) {
                return Some(&attr.value);
            }
            if attr.name.ns.is_empty()
                && (name.ns == ns!(html) || name.ns == ns!(svg))
                && local.is_none()
            {
                local = Some(&*attr.value);
            }
        }
        local
    }

    /// CSSOM #update-style-attribute-for uses the exact null-namespace name.
    #[inline]
    pub(super) fn inline_style_attr(self, id: NodeId) -> Option<&'a str> {
        let NodeData::Element { attrs, .. } = &self.0.get(id)?.data else {
            return None;
        };
        attrs
            .iter()
            .find(|attribute| is_inline_style_attribute(&attribute.name))
            .map(|attribute| &*attribute.value)
    }

    /// Every attribute in no namespace, as (local name, value) in source
    /// order.
    #[inline]
    pub(super) fn attrs_in_no_namespace(
        self,
        id: NodeId,
    ) -> impl Iterator<Item = (&'a str, &'a str)> {
        let attrs = match &self.0[id].data {
            NodeData::Element { attrs, .. } => attrs.as_slice(),
            _ => &[],
        };
        attrs
            .iter()
            .filter(|a| a.name.ns.is_empty())
            .map(|a| (a.name.local.as_ref(), a.value.as_ref()))
    }

    #[inline]
    pub(super) fn selector_attrs(
        self,
        id: NodeId,
    ) -> impl Iterator<Item = (&'a str, &'a str, &'a str)> {
        let attrs = match &self.0[id].data {
            NodeData::Element { attrs, .. } => attrs.as_slice(),
            _ => &[],
        };
        let animated = self.animated_class(id);
        attrs
            .iter()
            .filter(move |a| {
                animated.is_none() || !a.name.ns.is_empty() || &*a.name.local != "class"
            })
            .map(|a| (a.name.ns.as_ref(), a.name.local.as_ref(), a.value.as_ref()))
            .chain(animated.map(|class| ("", "class", class)))
    }

    /// Every attribute's local name, in source order.
    #[inline]
    pub(super) fn attr_names(self, id: NodeId) -> impl Iterator<Item = &'a str> {
        let attrs = match &self.0[id].data {
            NodeData::Element { attrs, .. } => attrs.as_slice(),
            _ => &[],
        };
        attrs
            .iter()
            .map(|attribute| attribute.name.local.as_ref())
            .chain(self.animated_class(id).map(|_| "class"))
    }

    #[inline]
    pub(super) fn child_iter(self, id: NodeId) -> impl Iterator<Item = NodeId> + 'a {
        std::iter::successors(self.first_child_of(id), move |&c| self.next_sibling(c))
    }

    #[inline]
    pub(super) fn descendants(self, root: NodeId) -> Descendants<'a> {
        Descendants {
            nodes: self,
            root,
            next: self.first_child_of(root),
        }
    }
}

/// Document state consulted by selector matching, apart from the node arena.
/// Every field must be `Sync` on its own (asserted below), so that
/// `SharedView` needs no argument beyond the arena's.
#[derive(Clone, Copy)]
pub(super) struct ViewState<'a> {
    /// The arena's Document (`Dom::document`).
    pub(super) document: NodeId,
    pub(super) document_links: &'a FxHashMap<NodeId, (NodeId, bool)>,
    pub(super) sandbox: &'a FxHashMap<NodeId, crate::http::sandbox::Sandbox>,
    pub(super) shadow_hosts: &'a FxHashMap<NodeId, NodeId>,
    pub(super) shadow_roots: &'a FxHashMap<NodeId, NodeId>,
    pub(super) shadow_data: &'a FxHashMap<NodeId, shadow::ShadowRootData>,
    pub(super) hover_chain: &'a FxHashSet<NodeId>,
    pub(super) slider_hover: Option<(NodeId, PseudoEl)>,
    pub(super) cue_phases: Option<&'a FxHashMap<NodeId, u8>>,
    pub(super) fragment_targets: &'a FxHashMap<NodeId, NodeId>,
    pub(super) auto_content_state: &'a FxHashMap<NodeId, content_visibility::Auto>,
    pub(super) popover_open: &'a FxHashSet<NodeId>,
    pub(super) modal_dialogs: &'a FxHashSet<NodeId>,
    pub(super) exiting_display: &'a FxHashSet<NodeId>,
    pub(super) animated_display: &'a FxHashSet<NodeId>,
    pub(super) fullscreen_flags: &'a FxHashSet<NodeId>,
    pub(super) top_layer: &'a [NodeId],
    pub(super) focused_areas: &'a FxHashMap<NodeId, NodeId>,
    pub(super) system_focus: bool,
    pub(super) input_values: &'a FxHashMap<NodeId, input::InputValue>,
    pub(super) pattern_verdicts: &'a crate::pattern_regexp::Verdicts,
    pub(super) form_reference_inputs: &'a FxHashSet<NodeId>,
    pub(super) parser_form_owners: &'a FxHashMap<NodeId, NodeId>,
    pub(super) element_states: &'a FxHashMap<NodeId, input::ElementState>,
    pub(super) render_live: bool,
    pub(super) document_modes: &'a FxHashMap<NodeId, QuirksMode>,
    pub(super) document_content_types: &'a FxHashMap<NodeId, String>,
    pub(super) document_encodings: &'a FxHashMap<NodeId, &'static encoding_rs::Encoding>,
    pub(super) document_languages: &'a FxHashMap<NodeId, super::language::DefaultLanguage>,
    pub(super) cssom_inline: &'a FxHashMap<NodeId, cssom::Declarations>,
    pub(super) manual_slots: &'a slotting::ManualSlots,
    pub(super) slot_directory: &'a std::sync::OnceLock<slotting::SlotDirectory>,
}

const _: () = {
    const fn sync<T: Sync>() {}
    sync::<ViewState<'static>>();
    // `NodesRef` hands out these; they must not need the arena's exemption.
    sync::<QualName>();
    sync::<Complex>();
    sync::<RuleBuckets>();
};

/// The matcher's complete input: the node arena plus document state.
#[derive(Clone, Copy)]
pub(super) struct StyleView<'a> {
    /// Only for a private, uncached filter-privacy comparison. This
    /// does not represent browsing history or affect the document.
    pub(super) hypothetical_visited: Option<NodeId>,
    pub(super) nodes: NodesRef<'a>,
    pub(super) state: ViewState<'a>,
}

impl Dom {
    /// The read-only matching inputs of this arena. Cheap: a few references.
    #[inline]
    pub(super) fn style_view(&self) -> StyleView<'_> {
        StyleView {
            hypothetical_visited: None,
            nodes: NodesRef(
                &self.nodes,
                (!self.svg_animation.classes.is_empty()).then_some(&self.svg_animation.classes),
            ),
            state: ViewState {
                document: self.document,
                document_links: &self.ce_registries.document_links,
                sandbox: &self.properties.sandbox,
                shadow_hosts: &self.shadow_hosts,
                shadow_roots: &self.shadow_roots,
                shadow_data: &self.shadow_data,
                hover_chain: &self.hover_chain,
                slider_hover: self.slider_hover,
                cue_phases: self.cue_phases.as_deref(),
                fragment_targets: &self.fragment_targets,
                auto_content_state: &self.content_visibility.auto,
                popover_open: &self.popover_open,
                modal_dialogs: &self.modal_dialogs,
                exiting_display: &self.transitions.exiting_display,
                animated_display: &self.animations.exiting_display,
                fullscreen_flags: &self.fullscreen_flags,
                top_layer: &self.top_layer,
                focused_areas: &self.focused_areas,
                system_focus: self.system_focus,
                input_values: &self.input_values,
                pattern_verdicts: &self.pattern_verdicts,
                form_reference_inputs: &self.form_reference_inputs,
                parser_form_owners: &self.parser_form_owners,
                element_states: &self.element_states,
                render_live: self.render_live,
                document_modes: &self.document_modes,
                document_content_types: &self.document_content_types,
                document_encodings: &self.document_encodings,
                document_languages: &self.document_languages,
                cssom_inline: &self.cssom_inline,
                manual_slots: &self.manual_slots,
                slot_directory: &self.slot_directory,
            },
        }
    }
}

impl StyleView<'_> {
    /// HTML #concept-n-script and #hidden-elements. Use the active
    /// Document's flags, even when a parallel style worker computes
    /// display or the embedding element has since changed.
    pub(super) fn scripting_enabled_for(&self, node: NodeId) -> bool {
        let Some(document) = self.nodes.owner_document_of(node) else {
            return false;
        };
        if self
            .state
            .sandbox
            .get(&document)
            .is_some_and(|flags| flags.contains(crate::http::sandbox::Sandbox::SCRIPTS))
        {
            return false;
        }
        document == self.state.document
            || self
                .state
                .document_links
                .get(&document)
                .is_some_and(|link| link.1)
            || self
                .nodes
                .parent(document)
                .is_some_and(|parent| self.is_child_viewport(parent))
    }

    /// Selectors 4 #match-against-element for every rule of `id`'s tree
    /// scope that the rule hash admits: the matching rule indices, ascending.
    /// `may_match_ancestors` may reject a candidate only when some key it
    /// requires occurs on none of `id`'s composed ancestors. Returns the
    /// number of candidates tested.
    #[allow(clippy::too_many_arguments)]
    pub(super) fn match_rules<'r>(
        &self,
        id: NodeId,
        buckets: &RuleBuckets,
        rule: impl Fn(u32) -> &'r StyleRule,
        shadow_host: Option<NodeId>,
        classes: ClassMemo<'_>,
        may_match_ancestors: impl FnMut(&[u16]) -> bool,
        candidates: &mut Vec<u32>,
        out: &mut Vec<u32>,
    ) -> u64 {
        let memo = RefCell::new(rule_index::MatchMemo::default());
        // A logical selector can have several alternative keys. Deduplicate
        // before matching so an element satisfying two alternatives (or
        // repeating a class) tests the rule once.
        candidates.clear();
        buckets.candidates_filtered(self, id, candidates, may_match_ancestors);
        // Amortize a lazy ancestor index on large candidate sets. It is
        // populated only if a descendant combinator needs it.
        let ancestors = (candidates.len() >= 32)
            .then(|| RefCell::new(rule_index::AncestorMatches::new(id, shadow_host)));
        let context = SelectorContext {
            scope: None,
            relative_anchor: None,
            shadow_host,
            memo: Some(&memo),
            memo_prefixes: false,
            ancestors: ancestors.as_ref(),
            classes,
        };
        for &ri in candidates.iter() {
            let rule = rule(ri);
            let matches = match rule.scope.as_ref() {
                None => self.matches_complex_uncached(id, &rule.selector.0, context),
                Some(scope) => scope.distance(self, id, &rule.selector, context).is_some(),
            };
            if matches {
                out.push(ri);
            }
        }
        candidates.len() as u64
    }
}

/// A `StyleView` that style worker threads share during one parallel pass.
pub(super) struct SharedView<'a>(StyleView<'a>);

// SAFETY: `ViewState` is `Sync` (asserted above), so the only non-`Sync`
// component is `NodesRef`, and only because attribute values are
// `StrTendril`s. A tendril is `!Sync` because `&StrTendril` permits `clone()`,
// which writes its non-atomic header (the `Cell` pointer and refcount). Every
// other `Node` field is plain owned data or an atomically refcounted
// `string_cache` atom. `NodesRef` never clones a tendril and never exposes
// `&Node`, `&Attribute` or `&StrTendril`; it only dereferences values to
// `&str`, which reads the header without writing it. Concurrent reads are
// race-free as long as no thread writes a header while the view is shared,
// which is the contract of `SharedView::new`. Arena mutation itself needs
// `&mut Dom`, which the `'a` borrow excludes.
unsafe impl Sync for SharedView<'_> {}

impl<'a> SharedView<'a> {
    /// # Safety
    ///
    /// While a reference to the returned value may be used on another thread,
    /// the arena's owning thread must not clone, or otherwise write through a
    /// shared reference to, any attribute tendril of this arena. Share it only
    /// with a `style_pool::Pool::run` job: workers can reach it only inside
    /// the pass (the job is `Sync`, so it cannot capture `&Dom` either), and
    /// `run` returns only after every worker has left. Meanwhile the owning
    /// thread's `lead` closure must only read the tree (as `NodesRef` does)
    /// and write state outside the node arena.
    pub(super) unsafe fn new(view: StyleView<'a>) -> Self {
        Self(view)
    }

    #[inline]
    pub(super) fn view(&self) -> &StyleView<'a> {
        &self.0
    }
}

/// Where long class lists keep their tokens during one match (see
/// `class_tokens`). The document cache is main-thread state; a style worker
/// brings its own map for one parallel pass.
#[derive(Clone, Copy, Default)]
pub(super) enum ClassMemo<'a> {
    /// Tokenize on every test (allocation-free for short lists).
    #[default]
    None,
    /// The arena's attribute-owned cache, invalidated by class writes.
    Document(&'a RefCell<NodeCache<class_tokens::ClassTokens>>),
    /// A worker-private cache, discarded after the pass.
    Local(&'a RefCell<FxHashMap<NodeId, class_tokens::ClassTokens>>),
}

const _: () = {
    const fn sync<T: Sync>() {}
    sync::<StyleIndex>();
};
