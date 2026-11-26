//! CSS Containment 2 #update-content-relevancy-for-a-document
//! (5e83e63e7561) and HTML #update-the-rendering (c4aab9ee4477).
//! Viewport sampling reads the same retained geometry as paint and CSSOM.

use super::{Ctx, Dom, Value, ensure_host_geometry_for, host_arg_node, host_dom};
use crate::core::CssPoint;
use crate::dom::NodeId;
use crate::render::CssRect;
use rustc_hash::FxHashSet;

/// Mark the node and its flat-tree ancestors as relevant. Focus chains
/// already record the containing iframe in the parent Document.
fn add_flat_ancestors(dom: &Dom, mut node: NodeId, relevant: &mut FxHashSet<NodeId>) {
    while relevant.insert(node) {
        let Some(parent) = dom.parent_flat(node) else {
            break;
        };
        node = parent;
    }
}

fn set_state(dom: &mut Dom, node: NodeId, skipped: bool, events: &mut Vec<(NodeId, bool)>) -> bool {
    let changed_layout = dom.auto_content_state(node).unwrap_or(true) != skipped;
    if dom.set_auto_content_state(node, Some(skipped)) {
        events.push((node, skipped));
    }
    changed_layout
}

fn apply_tracked(
    dom: &mut Dom,
    document: NodeId,
    relevant: &FxHashSet<NodeId>,
    events: &mut Vec<(NodeId, bool)>,
) {
    let mut changes: Vec<_> = dom
        .tracked_auto_content_nodes()
        .filter(|&node| dom.owner_document(node) == Some(document))
        .filter_map(|node| {
            let near = dom.auto_content_proximity(node)?;
            let skipped = !(near || relevant.contains(&node));
            (dom.auto_content_state(node) != Some(skipped)).then_some((node, skipped))
        })
        .collect();
    changes.sort_unstable_by_key(|&(node, _)| node);
    for (node, skipped) in changes {
        if dom.is_dom_connected(node) && dom.auto_content_visibility(node) {
            set_state(dom, node, skipped, events);
        } else {
            dom.reset_auto_content_observation(node);
        }
    }
}

fn result<'s>(ctx: &mut Ctx<'s>, pending: bool, events: Vec<(NodeId, bool)>) -> Value<'s> {
    let mut result = Vec::with_capacity(1 + events.len() * 2);
    result.push(Value::Bool(pending));
    for (node, skipped) in events {
        result.push(Value::Num(node as f64));
        result.push(Value::Bool(skipped));
    }
    ctx.make_array(result)
}

pub(super) fn update<'s>(
    ctx: &mut Ctx<'s>,
    _this: Value<'s>,
    args: &[Value<'s>],
) -> Result<Value<'s>, Value<'s>> {
    let dom_handle = host_dom(ctx);
    let number = |index: usize| {
        args.get(index)
            .and_then(Value::as_num_opt)
            .filter(|number| number.is_finite())
            .unwrap_or_default()
    };
    let steps = number(5) as u8;
    let apply = steps & 1 != 0;
    let sample = steps & 2 != 0;
    let (document, owner, relevant) = {
        let dom = dom_handle.borrow();
        let Some(document) = host_arg_node(&dom, args, 0) else {
            return Ok(Value::Null);
        };
        if sample && !dom.may_have_auto_content_visibility() && !apply {
            return Ok(Value::Null);
        }
        let mut relevant = FxHashSet::default();
        for node in dom
            .focused_area(document)
            .into_iter()
            .chain(dom.document_top_layer(document))
        {
            add_flat_ancestors(&dom, node, &mut relevant);
        }
        if let (Some(start), Some(end)) =
            (host_arg_node(&dom, args, 6), host_arg_node(&dom, args, 8))
            && dom.owner_document(start) == Some(document)
            && dom.owner_document(end) == Some(document)
        {
            dom.add_content_visibility_selection(
                (start, number(7) as u32),
                (end, number(9) as u32),
                &mut relevant,
            );
        }
        (document, dom.frame_owner(document), relevant)
    };

    let mut events = Vec::new();
    if apply {
        apply_tracked(
            &mut dom_handle.borrow_mut(),
            document,
            &relevant,
            &mut events,
        );
    }
    if !sample {
        return Ok(result(ctx, false, events));
    }
    let scroll = CssPoint::new(number(1) as f32, number(2) as f32);
    let (width, height) = (number(3) as f32, number(4) as f32);
    // CSS Containment suggests a margin of 50% around the viewport.
    let viewport = CssRect::new(-width * 0.5, -height * 0.5, width * 2., height * 2.);
    let pending = loop {
        let cache = ensure_host_geometry_for(ctx, "content-visibility", None, false);
        let mut samples = {
            let geom = cache.borrow();
            let Some(fragments) = &geom.fragments else {
                return Ok(result(ctx, false, events));
            };
            let origin = match owner {
                Some(owner) => {
                    let Some(frame) = geom.frame_viewports.get(&owner) else {
                        return Ok(result(ctx, false, events));
                    };
                    CssPoint::new(frame.x, frame.y)
                }
                None => CssPoint::default(),
            };
            let dom = dom_handle.borrow();
            fragments
                .auto_content_visibility_samples(&dom, document, scroll, origin, viewport)
                .into_iter()
                .collect::<Vec<_>>()
        };
        // Stable event ordering, including fragments from different layers.
        samples.sort_unstable_by_key(|sample| sample.0);
        let mut dom = dom_handle.borrow_mut();
        let mut relayout = false;
        let mut follow_up = false;
        for (node, near) in samples {
            let previously_near = dom.auto_content_proximity(node);
            let selected_or_active = relevant.contains(&node);
            if previously_near.is_none() && dom.inside_skipped_contents(node) && !selected_or_active
            {
                // A nested auto box has no effective clip edge until its
                // ancestor is unskipped. Leave its first sample undetermined.
                continue;
            }
            let observed = !(near || selected_or_active);
            if previously_near.is_none() {
                relayout |= set_state(&mut dom, node, observed, &mut events);
            }
            dom.record_auto_content_proximity(node, near);
            follow_up |= dom.auto_content_state(node) != Some(observed);
        }
        if !relayout {
            break follow_up;
        }
        // Initial determinations can reveal nested auto boxes in this
        // opportunity. Further passes still defer noninitial observations.
    };
    Ok(result(ctx, pending, events))
}

/// CSS Containment 2 #cv-notes requires the newly focused area to be
/// revealed before focusing scrolls it into view.
pub(super) fn focus<'s>(
    ctx: &mut Ctx<'s>,
    _this: Value<'s>,
    args: &[Value<'s>],
) -> Result<Value<'s>, Value<'s>> {
    let dom_handle = host_dom(ctx);
    let mut dom = dom_handle.borrow_mut();
    let Some(mut node) = host_arg_node(&dom, args, 0) else {
        return Ok(Value::Null);
    };
    if !dom.may_have_auto_content_visibility() {
        return Ok(Value::Null);
    }
    let mut events = Vec::new();
    loop {
        if dom.auto_content_visibility(node) {
            set_state(&mut dom, node, false, &mut events);
        }
        let Some(parent) = dom.parent_flat(node) else {
            break;
        };
        node = parent;
    }
    Ok(result(ctx, false, events))
}
