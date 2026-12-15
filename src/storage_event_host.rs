//! Storage tasks target the receiving Window's Realm. The subscription id
//! distinguishes documents even when a Window or its context is reused.
use super::*;
use crate::js::web_storage::{Change, StorageMaps, Writer};

pub(super) fn subscribe<'s>(
    ctx: &mut Ctx<'s>,
    _this: Value<'s>,
    args: &[Value<'s>],
) -> Result<Value<'s>, Value<'s>> {
    let context = args.first().and_then(Value::as_num_opt).unwrap_or(0.) as u64;
    let mut buckets = Vec::with_capacity(2);
    for i in [1, 2] {
        let name = host_arg_string(ctx, args, i);
        if !name.is_empty() {
            buckets.push(name);
        }
    }
    let state = ctx.host_mut::<HostState>().expect("storage owner");
    let Some(TrustJsTaskSender::Page(events)) = state.task_events.as_ref() else {
        return Ok(Value::Num(0.));
    };
    let sender = events.downgrade();
    let registration = StorageMaps::subscribe(
        &state.storage,
        buckets,
        Arc::new(move |id, change| {
            if let Some(events) = sender.upgrade() {
                let _ = events.send(TrustJsHostTask::StorageChange {
                    context,
                    id,
                    change,
                });
            }
        }),
    );
    let id = registration.id;
    state.storage_subscriptions.insert(context, registration);
    Ok(Value::Num(id as f64))
}

pub(super) fn writer<'s>(ctx: &mut Ctx<'s>, args: &[Value<'s>], index: usize) -> Writer {
    Writer {
        id: args.get(index).and_then(Value::as_num_opt).unwrap_or(0.) as u64,
        url: host_arg_string(ctx, args, index + 1),
    }
}

pub(super) fn dispatch(
    engine: &mut trust_js::Engine,
    context: u64,
    id: u64,
    change: Arc<Change>,
) -> Result<(), String> {
    if engine
        .host::<HostState>()
        .and_then(|state| state.storage_subscriptions.get(&context))
        .is_none_or(|sub| sub.id != id)
    {
        return Ok(());
    }
    run_in_context_realm(engine, context, "storage event", |cx| {
        let nullable = |s: Option<&str>| s.map_or(Value::Null, |s| cx.string_from_engine_text(s));
        let args = [
            Value::Bool(change.session),
            nullable(change.key.as_deref()),
            nullable(change.old.as_deref()),
            nullable(change.new.as_deref()),
            cx.string_from_engine_text(change.url.as_str()),
        ];
        match host_call_trust_interruptible(cx, "storageChange", &args) {
            Ok(_) => Ok(()),
            Err(error) => host_task_failure(cx, error, "storage event"),
        }
    })
}
