//! Permissions Policy §7.2. Script-visible iframe policies describe a
//! potential navigation. The child actually loaded retains its own snapshot.
//! Never read the embedded document's private header policy for its parent.

use super::*;
use crate::http::permissions_policy::{Container, FEATURES, Feature, Policy};
use url::{Origin, Url};

fn container(dom: &Dom, node: usize) -> Container {
    if dom.tag_name(node) != Some("iframe") || !dom.is_html_element(node) {
        return Container::default();
    }
    Container::parse(
        dom.get_attribute_ns(node, None, "allow").unwrap_or(""),
        dom.get_attribute_ns(node, None, "allowfullscreen")
            .is_some(),
    )
}

/// §7.2 declared origin. Resolve the content attribute against its owner's
/// document base, never the current child location (which can redirect).
fn declared(dom: &Dom, node: usize, page: &Url, parent: &Origin) -> Origin {
    if dom.frame_sandbox(node).contains(Sandbox::ORIGIN) {
        return Origin::new_opaque();
    }
    if dom.get_attribute_ns(node, None, "srcdoc").is_some() {
        return parent.clone();
    }
    if let Some(src) = dom.get_attribute_ns(node, None, "src")
        && let Ok(url) = dom.resource_base_url(node, page).join(src)
    {
        return url.origin();
    }
    parent.clone()
}

pub(super) fn for_navigation(
    ctx: &mut Ctx<'_>,
    dom: &Dom,
    frame: usize,
    args: &[Value<'_>],
) -> Policy {
    let mut policy: Policy = args
        .get(8)
        .and_then(Value::as_text)
        .and_then(|json| serde_json::from_str(json.as_ref()).ok())
        .unwrap_or_default();
    let Some(state) = ctx.host_mut::<HostState>() else {
        return policy;
    };
    let context = node_window_context(state, dom, frame).unwrap_or(state.top_context);
    let parent = realm_origin(state, context);
    let owner = dom.owner_document(frame).unwrap_or(dom.document());
    let src = declared(dom, frame, &state.base, &parent);
    let url = args
        .get(9)
        .and_then(Value::as_text)
        .and_then(|u| Url::parse(&u).ok());
    let actual = args.get(10).and_then(Value::as_text);
    let target = if dom.frame_sandbox(frame).contains(Sandbox::ORIGIN)
        || actual.as_deref() == Some("null")
    {
        if src.is_tuple() {
            Origin::new_opaque()
        } else {
            src.clone()
        }
    } else if let Some(origin) = actual.and_then(|s| Url::parse(&s).ok()) {
        origin.origin()
    } else if let Some(url) = url.filter(|u| u.scheme() != "about") {
        let origin = url.origin();
        if origin.is_tuple() || src.is_tuple() {
            origin
        } else {
            src.clone()
        }
    } else {
        parent.clone()
    };
    policy.inherit(
        dom.document_permissions(owner),
        &container(dom, frame),
        &parent,
        &src,
        &target,
    );
    policy
}

pub(super) fn host_permissions_policy<'s>(
    ctx: &mut Ctx<'s>,
    _this: Value<'s>,
    args: &[Value<'s>],
) -> Result<Value<'s>, Value<'s>> {
    let dom = host_dom(ctx);
    let dom = dom.borrow();
    let Some(node) = host_arg_node(&dom, args, 0) else {
        return Ok(Value::Null);
    };
    let op = args.get(1).and_then(Value::as_text).unwrap_or_default();
    if op == "features" {
        return Ok(ctx.make_array(
            FEATURES
                .iter()
                .map(|s| ctx.string((*s).to_owned()))
                .collect(),
        ));
    }
    let Some(state) = ctx.host_mut::<HostState>() else {
        return Ok(Value::Null);
    };
    let context = node_window_context(state, &dom, node).unwrap_or(state.top_context);
    let document = dom.owner_document(node).unwrap_or(dom.document());
    let parent = realm_origin(state, context);
    let parent_policy = dom.document_permissions(document);
    let prospective;
    let (policy, origin) = if dom.tag_name(node) == Some("iframe") && dom.is_html_element(node) {
        let src = declared(&dom, node, &state.base, &parent);
        let mut frame_policy = Policy::default();
        frame_policy.inherit(parent_policy, &container(&dom, node), &parent, &src, &src);
        prospective = frame_policy;
        (&prospective, src)
    } else if matches!(dom.node(node).data, NodeData::Document) {
        (parent_policy, parent)
    } else {
        return Ok(Value::Null);
    };
    let list = |items: Vec<String>| {
        ctx.make_array(items.into_iter().map(|item| ctx.string(item)).collect())
    };
    if op == "allowed" {
        return Ok(list(
            Feature::all()
                .filter(|&feature| policy.allows(feature, &origin, &origin))
                .map(|feature| feature.name().to_owned())
                .collect(),
        ));
    }
    let Some(feature) = args
        .get(2)
        .and_then(Value::as_text)
        .and_then(|s| Feature::parse(&s))
    else {
        return Ok(if op == "allowlist" {
            ctx.make_array(Vec::new())
        } else {
            Value::Bool(false)
        });
    };
    if op == "allowlist" {
        return Ok(list(policy.allowlist(feature, &origin)));
    }
    if op == "use" {
        if let Some((disposition, endpoint)) = policy.violation(feature, &origin) {
            let reporter = endpoint
                .and_then(|_| ctx.host::<HostState>())
                .and_then(|state| service_worker_host::client_for_context(state, context))
                .and_then(|client| client.reporting().1);
            let page = request_context_url(ctx, context);
            let report = crate::http::reporting::permissions_violation(
                reporter.as_ref(),
                &page,
                feature.name(),
                disposition,
                endpoint,
                ctx.script_location(),
            );
            return Ok(ctx.make_array(vec![
                Value::Bool(disposition == "report"),
                ctx.string(report),
            ]));
        }
        return Ok(Value::Bool(true));
    }
    let target = match args.get(3).and_then(Value::as_text) {
        Some(raw) => {
            let Ok(url) = Url::parse(&raw) else {
                return Ok(Value::Bool(false));
            };
            url.origin()
        }
        None => origin.clone(),
    };
    Ok(Value::Bool(policy.allows(feature, &origin, &target)))
}
