//! Resolve a Window's active chain through the platform's settings
//! identities. Never use a page's mutable opener, location or base URL.
//! HTML #coop-check-access-report requires immutable origins at every
//! step, even when an intermediate frame has relaxed document.domain.

use super::{Ctx, HostState, Value};
use crate::http::opener::access::{Participant, Relation, eligible};

fn participant(state: &HostState, context: u64) -> Option<Participant<'_>> {
    if context != 0 && !state.window_realms.contains_key(&context) {
        return None;
    }
    let id = state.traversable_of_context(context);
    let (top, dom, policy) = if id == state.traversables.selected {
        (state.top_context, &state.dom, &state.opener_policy)
    } else {
        let (_, host) = state.traversables.parked.iter().find(|(t, _)| *t == id)?;
        (host.top_context, &host.dom, &host.opener_policy)
    };
    let origin = state
        .realm_origins
        .get(&top)
        .or_else(|| policy.known_origin())?;
    if context != top {
        let dom = dom.try_borrow().ok()?;
        let mut current = context;
        while current != top {
            if state.realm_origins.get(&current) != Some(origin) {
                return None;
            }
            let frame = state
                .frame_contexts
                .iter()
                .find_map(|(&node, &ctx)| (ctx == current).then_some(node))?;
            if !dom.is_valid(frame) || !dom.is_connected(frame) {
                return None;
            }
            let parent = dom.owner_document(frame)?;
            current = if parent == dom.document() {
                top
            } else {
                *state.frame_contexts.get(&dom.frame_owner(parent)?)?
            };
        }
    }
    let candidate = state.window_request_urls.get(&context);
    let url = if context == top {
        policy.active_address(candidate)?
    } else {
        candidate?
    };
    Some(Participant {
        policy,
        origin,
        url,
    })
}

pub(super) fn call<'s>(
    ctx: &mut Ctx<'s>,
    _this: Value<'s>,
    args: &[Value<'s>],
) -> Result<Value<'s>, Value<'s>> {
    let Some(state) = ctx.host::<HostState>() else {
        return Ok(Value::Null);
    };
    if args.is_empty() {
        return Ok(Value::Bool(state.opener_policy.reports_access()));
    }
    let numeric = |index: usize| {
        args.get(index)
            .and_then(Value::as_num_opt)
            .filter(|v| v.is_finite() && *v >= 0. && v.fract() == 0.)
            .map(|v| v as u64)
    };
    let (Some(a), Some(b), Some(role), Some(key)) = (
        numeric(0),
        numeric(1),
        numeric(2),
        args.get(3).and_then(Value::as_text),
    ) else {
        return Ok(Value::Null);
    };
    if a == b
        || state.traversable_of_context(a) == state.traversable_of_context(b)
        || !eligible(&key)
    {
        return Ok(Value::Null);
    }
    let relation = match role {
        1 => Relation::Opener,
        2 => Relation::Opened,
        _ => Relation::Other,
    };
    let (Some(from), Some(to)) = (participant(state, a), participant(state, b)) else {
        return Ok(Value::Null);
    };
    from.access(&to, relation, &key, || ctx.script_location());
    Ok(Value::Undefined)
}
