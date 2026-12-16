//! HTML #relaxing-the-same-origin-restriction. The domain component is
//! mutable and shared by reference for an inherited origin. Keep it separate
//! from the immutable tuple used by Fetch, storage and message delivery.

use super::*;
use url::{Host, Origin};

#[derive(Default)]
struct Domain {
    value: Rc<RefCell<Option<Host>>>,
    sandboxed: bool,
    /// HTML #evaluate-a-javascript:-url carries the target Document's
    /// policy container through the retirement of its old settings.
    script_embedder: Option<EmbedderPolicy>,
}

/// No map allocation for a page without nested, inherited or relaxed origins.
#[derive(Default)]
pub(super) struct Domains {
    documents: HashMap<u64, Domain>,
    next_source: u64,
    sources: HashMap<u64, (WeakHandle, Rc<BlankSource>)>,
}

/// HTML #navigate and #determining-the-origin. A navigation to about:blank
/// snapshots the initiator's origin and policy container, including when
/// it is a grandparent or goes away before the new document is created.
/// Its domain component stays shared by reference. Retain no Document,
/// Window or Realm: the entry's private JS record owns this snapshot.
pub(super) struct BlankSource {
    pub(super) origin: Origin,
    pub(super) creation: url::Url,
    pub(super) policy: crate::referrer_policy::ReferrerPolicy,
    pub(super) embedder_policy: EmbedderPolicy,
    pub(super) policies: Vec<crate::http::embedding::ContentPolicy>,
    domain: Rc<RefCell<Option<Host>>>,
}

pub(super) fn snapshot(state: &mut HostState, source: u64, owner: WeakHandle) -> u64 {
    let traversable = state.traversable_of_context(source);
    let policies = {
        let (dom, top) = state
            .traversables
            .parked
            .iter()
            .find(|(id, _)| *id == traversable)
            .map_or((&state.dom, state.top_context), |(_, slot)| {
                (&slot.dom, slot.top_context)
            });
        let dom = dom.borrow();
        let document = if top == source {
            Some(dom.document())
        } else {
            window_document(state, &dom, source)
        };
        document.map_or_else(Vec::new, |doc| dom.content_policies(doc).to_vec())
    };
    let snapshot = BlankSource {
        origin: realm_origin(state, source),
        creation: state
            .window_request_urls
            .get(&source)
            .unwrap_or(&state.base)
            .clone(),
        policy: environment_referrer_policy(state, source),
        embedder_policy: environment_embedder_policy(state, source),
        policies,
        domain: state
            .domains
            .documents
            .entry(source)
            .or_default()
            .value
            .clone(),
    };
    let domains = &mut state.domains;
    domains.next_source += 1;
    domains
        .sources
        .insert(domains.next_source, (owner, Rc::new(snapshot)));
    domains.next_source
}

impl Domains {
    #[cfg(test)]
    pub(super) fn source_count(&self) -> usize {
        self.sources.len()
    }

    pub(super) fn source(&self, id: u64) -> Option<Rc<BlankSource>> {
        self.sources.get(&id).map(|(_, source)| source.clone())
    }

    pub(super) fn sweep(&mut self) {
        self.sources.retain(|_, (token, _)| !token.is_cleared());
    }

    pub(super) fn take_script_embedder(&mut self, context: u64) -> Option<EmbedderPolicy> {
        self.documents.get_mut(&context)?.script_embedder.take()
    }

    pub(super) fn inherit(&mut self, context: u64, source: &BlankSource) {
        self.documents.entry(context).or_default().value = source.domain.clone();
    }

    pub(super) fn same_domain(&self, context: u64, source: &BlankSource) -> bool {
        self.documents
            .get(&context)
            .and_then(|d| d.value.borrow().clone())
            == *source.domain.borrow()
    }

    pub(super) fn forget(&mut self, context: u64) {
        self.documents.remove(&context);
    }

    pub(super) fn storage(&self) -> usize {
        self.documents.capacity() * std::mem::size_of::<(u64, Domain)>()
            + self.sources.capacity() * std::mem::size_of::<(u64, (WeakHandle, Rc<BlankSource>))>()
            + self.sources.len() * std::mem::size_of::<BlankSource>()
    }

    pub(super) fn relaxed(&self, context: u64) -> bool {
        self.documents
            .get(&context)
            .is_some_and(|d| d.value.borrow().is_some())
    }

    pub(super) fn same(&self, origins: &HashMap<u64, Origin>, a: u64, b: u64) -> bool {
        let (Some(left), Some(right)) = (origins.get(&a), origins.get(&b)) else {
            return false;
        };
        if self.documents.is_empty() {
            return left == right;
        }
        let a = self.documents.get(&a).map(|d| d.value.borrow());
        let b = self.documents.get(&b).map(|d| d.value.borrow());
        match (
            a.as_deref().and_then(Option::as_ref),
            b.as_deref().and_then(Option::as_ref),
        ) {
            (None, None) => left == right,
            (Some(x), Some(y)) => matches!((left, right),
                (Origin::Tuple(l, ..), Origin::Tuple(r, ..)) if l == r && x == y),
            _ => false,
        }
    }

    fn attach(&mut self, context: u64, parent: u64, inherits: bool, sandboxed: bool) {
        self.forget(context);
        if inherits || sandboxed {
            let value = if inherits {
                self.documents.entry(parent).or_default().value.clone()
            } else {
                Rc::default()
            };
            self.documents.insert(
                context,
                Domain {
                    value,
                    sandboxed,
                    script_embedder: None,
                },
            );
        }
    }
}

fn sandbox_policy(dom: &Dom, document: usize) -> bool {
    dom.document_sandbox(document)
        .contains(crate::http::sandbox::Sandbox::NAVIGATION)
}

/// Snapshot the container and ancestor flags when a Document is created.
/// Even `allow-same-origin` does not clear the document.domain flag.
pub(super) fn attach(
    state: &mut HostState,
    context: u64,
    parent: u64,
    frame: Option<usize>,
    inherits: bool,
) {
    let dom = state.dom.borrow();
    let sandboxed = frame.is_some_and(|id| {
        dom.frame_document(id)
            .map_or_else(|| dom.frame_sandbox(id), |doc| dom.document_sandbox(doc))
            .contains(crate::http::sandbox::Sandbox::NAVIGATION)
    });
    state.domains.attach(context, parent, inherits, sandboxed);
}

/// HTML #evaluate-a-javascript:-url, #navigate-to-a-javascript:-url.
/// A new response inherits the initiator origin, which need not have the
/// destination's port or host. Preserve the domain reference even for an
/// initiator that is about to lose its own settings.
pub(super) fn prepare_script_origin(state: &mut HostState, target: u64, next: u64, source: u64) {
    if next == 0
        || next == source
        || state.window_realms.contains_key(&next)
        || (!state.window_realms.contains_key(&source) && source != state.top_context)
    {
        return;
    }
    let origin = realm_origin(state, source);
    if !state.domains.same(&state.realm_origins, target, source) {
        return;
    }
    let sandboxed = state
        .domains
        .documents
        .get(&target)
        .is_some_and(|d| d.sandboxed);
    state.domains.attach(next, source, true, sandboxed);
    let policy = environment_embedder_policy(state, target);
    state
        .domains
        .documents
        .entry(next)
        .or_default()
        .script_embedder = Some(policy);
    state.realm_origins.insert(next, origin);
}

fn label_suffix(domain: &str, suffix: &str) -> bool {
    domain
        .strip_suffix(suffix)
        .is_some_and(|prefix| prefix.ends_with('.'))
}

/// HTML #is-a-registrable-domain-suffix-of-or-is-equal-to. Use the URL
/// host parser, including IDNA and IP address canonicalization. Keep the
/// trailing dot when looking up *both* public suffixes (including wildcards).
fn parsed_suffix(input: &str, effective: &Host) -> Option<Host> {
    if input.is_empty() {
        return None;
    }
    let host = Host::parse(input).ok()?;
    if host == *effective {
        return Some(host);
    }
    let (Host::Domain(original), Host::Domain(suffix)) = (effective, &host) else {
        return None;
    };
    if !label_suffix(original, suffix)
        || psl::suffix(suffix.as_bytes())?.as_bytes() == suffix.as_bytes()
        || label_suffix(
            std::str::from_utf8(psl::suffix(original.as_bytes())?.as_bytes()).ok()?,
            suffix,
        )
    {
        return None;
    }
    Some(host)
}

pub(super) fn set<'s>(
    ctx: &mut Ctx<'s>,
    _this: Value<'s>,
    args: &[Value<'s>],
) -> Result<Value<'s>, Value<'s>> {
    let input = host_arg_usv(ctx, args, 1);
    let Some(state) = ctx.host_mut::<HostState>() else {
        return Ok(Value::Null);
    };
    let context = {
        let dom = state.dom.borrow();
        let Some(node) = host_arg_node(&dom, args, 0) else {
            return Ok(Value::Null);
        };
        let Some(context) = node_window_context(state, &dom, node) else {
            return Ok(Value::Null);
        };
        if window_document(state, &dom, context) != Some(node)
            || state
                .domains
                .documents
                .get(&context)
                .is_some_and(|d| d.sandboxed)
            || sandbox_policy(&dom, node)
        {
            return Ok(Value::Null);
        }
        context
    };
    let Origin::Tuple(_, host, _) = realm_origin(state, context) else {
        return Ok(Value::Null);
    };
    let mut domain = state
        .domains
        .documents
        .entry(context)
        .or_default()
        .value
        .borrow_mut();
    let Some(parsed) = parsed_suffix(&input, domain.as_ref().unwrap_or(&host)) else {
        return Ok(Value::Null);
    };
    let serialized = parsed.to_string();
    // In origin-keyed clusters the setter validates, then does nothing.
    if state
        .window_clusters
        .get(&context)
        .is_some_and(|cluster| cluster.origin_keyed)
    {
        return Ok(Value::Undefined);
    }
    *domain = Some(parsed);
    drop(domain);
    Ok(ctx.string(serialized))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn document_domain_suffix_requires_label_boundary_and_both_public_suffix_checks() {
        for (original, input, expected) in [
            ("x.example.org", "EXAMPLE.ORG", Some("example.org")),
            ("x.example.org.", "example.org.", Some("example.org.")),
            ("x.example.org.", "example.org", None),
            ("x.example.org", "ample.org", None),
            ("x.example.org", "org", None),
            ("x.example.org", "x.example.org:99", None),
            ("x.example.org", "", None),
            ("x.blogspot.com", "blogspot.com", None),
            ("a.b.ck", "b.ck", None),
            ("a.www.ck", "www.ck", Some("www.ck")),
            (
                "x.xn--mnchen-3ya.example",
                "münchen.example",
                Some("xn--mnchen-3ya.example"),
            ),
            ("127.0.0.1", "127.1", Some("127.0.0.1")),
            ("127.0.0.1", "1", None),
            ("[::1]", "[0::1]", Some("[::1]")),
            ("localhost", "localhost", Some("localhost")),
        ] {
            assert_eq!(
                parsed_suffix(input, &Host::parse(original).unwrap())
                    .map(|v| v.to_string())
                    .as_deref(),
                expected,
                "{original} -> {input}"
            );
        }
    }
}
