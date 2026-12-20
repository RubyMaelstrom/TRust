//! SVG Animations Level 2 timing and animated-value access. This host
//! operation is guarded on its node argument, including rendering updates
//! in child documents. No script objects are retained by the clock.
use super::{Ctx, HostState, Value, host_arg_node, host_dom};
use crate::dom::svg_animation::Action;

/// Web IDL #idl-float, SVG Animations #InterfaceSVGAnimationElement.
/// Keep a finite instance time resolved when a syncbase sum or a
/// repeat duration exceeds the public float range. Internal timing
/// stays in f64 and the indefinite duration remains distinct.
fn clock_value<'s>(seconds: f64) -> Value<'s> {
    Value::Num(if seconds.is_finite() {
        seconds.clamp(f64::from(f32::MIN), f64::from(f32::MAX))
    } else {
        seconds
    })
}

pub(super) fn call<'s>(
    ctx: &mut Ctx<'s>,
    _this: Value<'s>,
    args: &[Value<'s>],
) -> Result<Value<'s>, Value<'s>> {
    let Some(op) = args.get(1).and_then(Value::as_text) else {
        return Ok(Value::Null);
    };
    let dom = host_dom(ctx);
    let mut dom = dom.borrow_mut();
    let Some(id) = host_arg_node(&dom, args, 0) else {
        return Ok(Value::Null);
    };
    let document = dom.owner_document(id).unwrap_or(id);
    let now = ctx
        .host::<HostState>()
        .map_or(0., |state| state.animation_sample);
    let num = args
        .get(2)
        .and_then(Value::as_num_opt)
        .filter(|value| value.is_finite())
        .unwrap_or(0.);
    let text = args.get(3).and_then(Value::as_text);
    let name = text.as_deref().unwrap_or("");
    let answer = match &*op {
        "load" | "tick" => {
            let action = if &*op == "load" {
                Action::Load(name)
            } else {
                Action::Tick
            };
            dom.svg_advance(document, now, action)
                .map_or(Value::Null, |batch| ctx.string_from_engine_text(batch))
        }
        "subscriptions" => dom
            .svg_event_subscriptions(document, now)
            .map_or(Value::Null, |names| ctx.string_from_engine_text(names)),
        "paused" => Value::Bool(dom.svg_animation_paused(id)),
        "time" => clock_value(dom.svg_animation_time(id, now)),
        "duration" => clock_value(dom.svg_simple_duration(id)),
        "target" => dom
            .svg_animation_target(id)
            .map_or(Value::Null, |target| Value::Num(target as f64)),
        "start" => {
            dom.svg_advance(document, now, Action::Read);
            dom.svg_start_time(id, now).map_or(Value::Null, clock_value)
        }
        "value" => {
            dom.svg_advance(document, now, Action::Read);
            dom.svg_animated_value(id, name)
                .map_or(Value::Null, |v| ctx.string(v.to_owned()))
        }
        "event" => {
            let key = if name == "keydown" {
                char::from_u32(num as u32)
            } else {
                None
            };
            dom.svg_advance(document, now, Action::Event(id, name, num as u32, key));
            Value::Null
        }
        "pause" | "unpause" | "seek" | "begin" | "end" => {
            dom.svg_advance(document, now, Action::Control(id, &op, num));
            Value::Null
        }
        _ => Value::Null,
    };
    Ok(answer)
}
