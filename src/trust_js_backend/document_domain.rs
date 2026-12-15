//! HTML #relaxing-the-same-origin-restriction. The domain component is
//! mutable and shared by reference for an inherited origin. Keep it separate
//! from the immutable tuple used by Fetch, storage and message delivery.

use super::*;
use url::{Host, Origin};

#[derive(Default)]
struct Domain {
    value: Rc<RefCell<Option<Host>>>,
    sandboxed: bool,
}

/// No map allocation for a page without nested, inherited or relaxed origins.
#[derive(Default)]
pub(super) struct Domains(HashMap<u64, Domain>);

impl Domains {
    pub(super) fn forget(&mut self, context: u64) {
        self.0.remove(&context);
    }

    pub(super) fn storage(&self) -> usize {
        self.0.capacity() * std::mem::size_of::<(u64, Domain)>()
    }

    pub(super) fn relaxed(&self, context: u64) -> bool {
        self.0
            .get(&context)
            .is_some_and(|d| d.value.borrow().is_some())
    }

    pub(super) fn same(&self, origins: &HashMap<u64, Origin>, a: u64, b: u64) -> bool {
        let (Some(left), Some(right)) = (origins.get(&a), origins.get(&b)) else {
            return false;
        };
        if self.0.is_empty() {
            return left == right;
        }
        let a = self.0.get(&a).map(|d| d.value.borrow());
        let b = self.0.get(&b).map(|d| d.value.borrow());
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
                self.0.entry(parent).or_default().value.clone()
            } else {
                Rc::default()
            };
            self.0.insert(context, Domain { value, sandboxed });
        }
    }
}

fn sandbox_policy(dom: &Dom, document: usize) -> bool {
    dom.content_policies(document)
        .iter()
        .any(|p| p.header && !p.report_only && p.directive_tokens("sandbox").is_some())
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
    let sandboxed = state.domains.0.get(&parent).is_some_and(|d| d.sandboxed)
        || window_document(state, &dom, parent).is_some_and(|doc| sandbox_policy(&dom, doc))
        || frame.is_some_and(|id| {
            dom.tag_name(id) == Some("iframe") && dom.attr(id, "sandbox").is_some()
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
    let sandboxed = state.domains.0.get(&target).is_some_and(|d| d.sandboxed);
    state.domains.attach(next, source, true, sandboxed);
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
            || state.domains.0.get(&context).is_some_and(|d| d.sandboxed)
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
        .0
        .entry(context)
        .or_default()
        .value
        .borrow_mut();
    let Some(parsed) = parsed_suffix(&input, domain.as_ref().unwrap_or(&host)) else {
        return Ok(Value::Null);
    };
    let serialized = parsed.to_string();
    // In origin-keyed clusters the setter validates, then does nothing.
    if !matches!(args.get(2).map(|v| v.kind()), Some(ValueKind::Bool(true))) {
        *domain = Some(parsed);
    }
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
