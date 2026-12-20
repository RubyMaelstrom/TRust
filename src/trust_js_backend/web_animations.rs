//! Private Window binding for the Web Animations CSS grammars and
//! the checkpoint in #animation-frame-loop.
use super::{
    Ctx, Value, ValueKind, host_arg_node, host_arg_string, host_dom, sync_css_transitions,
};
use crate::dom::web_animations as css;

pub(super) fn call<'s>(
    ctx: &mut Ctx<'s>,
    _this: Value<'s>,
    args: &[Value<'s>],
) -> Result<Value<'s>, Value<'s>> {
    let op = host_arg_string(ctx, args, 0);
    if op == "checkpoint" {
        if ctx.has_pending_jobs() {
            // Rendering is driven from inside the private bootstrap.
            // A full host checkpoint would defer until that call returns,
            // after rAF. Drain only reactions here, without ending the job.
            ctx.drain_microtasks_for_host();
        }
        return Ok(Value::Undefined);
    }
    if let Some((action, pseudo)) = op.split_once(':') {
        let dom = host_dom(ctx);
        let Some(node) = host_arg_node(&dom.borrow(), args, 1) else {
            return Ok(Value::Null);
        };
        let number = |i: usize| {
            args.get(i)
                .and_then(Value::as_num_opt)
                .filter(|v| v.is_finite())
        };
        let order = number(2).unwrap_or_default() as u64;
        return Ok(match action {
            "computed-frames" => {
                let source = host_arg_string(ctx, args, 2);
                let default = host_arg_string(ctx, args, 3);
                sync_css_transitions(ctx);
                let value = dom
                    .borrow()
                    .computed_animation_frames(node, pseudo, &source, &default);
                value.map_or(Value::Null, |s| ctx.string_from_engine_text(s))
            }
            "declarations" => {
                sync_css_transitions(ctx);
                let result = dom
                    .borrow_mut()
                    .declared_animations(node, number(2).unwrap_or_default() as i32);
                ctx.string_from_engine_text(serde_json::to_string(&result).unwrap())
            }
            "transition-frames" => {
                let name = host_arg_string(ctx, args, 3);
                let source = host_arg_string(ctx, args, 4);
                Value::Bool(
                    dom.borrow_mut()
                        .set_transition_effect(node, pseudo, order, &name, &source),
                )
            }
            "drive" | "substitute" => {
                let name = host_arg_string(ctx, args, 3);
                Value::Bool(dom.borrow_mut().drive_declared_animation(
                    node,
                    pseudo,
                    order,
                    (!name.is_empty()).then_some(name.as_str()),
                    number(4),
                    action == "substitute",
                ))
            }
            "set" => {
                let text = host_arg_string(ctx, args, 3);
                dom.borrow_mut()
                    .set_script_effect(node, pseudo, order, &text, number(4));
                Value::Undefined
            }
            "update" => Value::Bool(dom.borrow_mut().sample_script_effect(
                node,
                pseudo,
                order,
                number(3),
                number(4).unwrap_or_default(),
            )),
            "commit" => {
                let text = host_arg_string(ctx, args, 3);
                sync_css_transitions(ctx);
                let pairs = dom
                    .borrow()
                    .commit_script_styles(node, order, &text, number(4));
                match pairs {
                    Some(values) => {
                        ctx.string_from_engine_text(serde_json::to_string(&values).unwrap())
                    }
                    None => Value::Null,
                }
            }
            "names" => {
                let name = host_arg_string(ctx, args, 2);
                let names = dom.borrow().script_target_properties(node, pseudo, &name);
                ctx.string_from_engine_text(serde_json::to_string(&names).unwrap())
            }
            "flush" => {
                sync_css_transitions(ctx);
                Value::Undefined
            }
            _ => Value::Null,
        });
    }
    let name = host_arg_string(ctx, args, 2);
    let result = match op.as_str() {
        "property" => css::property(&name),
        "component" => css::component(&name, &host_arg_string(ctx, args, 3)),
        "easing" => css::easing(&name),
        "sample" => {
            let progress = args.get(3).and_then(Value::as_num_opt).unwrap_or_default();
            let before = matches!(args.get(4).map(|v| v.kind()), Some(ValueKind::Bool(true)));
            return Ok(Value::Num(
                css::ease_at(&name, progress, before).unwrap_or(progress),
            ));
        }
        _ => None,
    };
    Ok(result.map_or(Value::Null, |s| ctx.string(s)))
}
