//! HTML #event-loop-processing-model and #prepare-to-run-script,
//! WICG Long Tasks #report-long-tasks (943a34fb6).
//!
//! Sample the dispatched work and its microtasks, excluding the idle wait
//! before dispatch. No JS values cross a checkpoint. Only a long task with
//! script settings needs to visit the destination Windows or queue records.

use super::{Ctx, HostState, Value, call_trust_in_context};
use crate::performance::now_ms;

#[derive(Default)]
pub(super) struct Clock {
    start: Option<f64>,
    first: Option<u64>,
    multiple: bool,
    // A reaction on the already-current settings object does not need
    // an engine settings switch. Remember it only as a fallback.
    jobs: Option<u64>,
}

impl Clock {
    fn note(&mut self, context: u64) {
        // Parser execution and jobs can also start outside a resident
        // event-loop turn. Start those where they first enter author code.
        self.start.get_or_insert_with(now_ms);
        if *self.first.get_or_insert(context) != context {
            self.multiple = true;
        }
    }

    fn take(&mut self) -> Option<(f64, f64, f64)> {
        let clock = std::mem::take(self);
        let context = clock.first.or(clock.jobs)?;
        let start = clock.start?;
        let end = now_ms();
        // Compare the unsafe timestamps. Coarsening is per destination.
        (end - start >= 50.).then_some((
            start,
            end,
            if clock.multiple { -1. } else { context as f64 },
        ))
    }
}

pub(super) fn begin(engine: &mut trust_js::Engine) {
    if let Some(host) = engine.host_mut::<HostState>() {
        host.task_clock = Clock {
            start: Some(now_ms()),
            ..Default::default()
        };
    }
}

pub(super) fn note(ctx: &mut Ctx<'_>, context: u64) {
    if let Some(host) = ctx.host_mut::<HostState>()
        && host.worker_self.is_none()
    {
        host.task_clock.note(context);
    }
}

pub(super) fn script(ctx: &mut Ctx<'_>) {
    let context = ctx.host_job_context();
    note(ctx, context);
}

pub(super) fn callback<'s>(ctx: &mut Ctx<'s>, function: &Value<'s>) {
    let Some(host) = ctx.host::<HostState>() else {
        return;
    };
    if host.worker_self.is_some() || host.task_clock.multiple {
        return;
    }
    let context = if host.window_realms.is_empty() {
        ctx.host_job_context()
    } else {
        // Web IDL #invoke-a-callback-function uses the callback's relevant
        // Realm, which need not be the Window that scheduled it. A revoked
        // proxy will fail through the ordinary callback invocation path.
        let Ok(global) = ctx.callable_realm_global(function) else {
            return;
        };
        ctx.with_embed_realm(&global, |realm| realm.host_job_context())
            .unwrap_or_else(|_| ctx.host_job_context())
    };
    note(ctx, context);
}

// HTML #hostenqueuepromisejob and #perform-a-microtask-checkpoint.
// A network task can resolve a promise without entering any JS callback
// itself. The engine calls the settings hooks only for a context switch.
// Prefer an actual callback or switched context if one is observed.
pub(super) fn before_jobs(engine: &mut trust_js::Engine) {
    if !engine.has_pending_jobs() {
        return;
    }
    let context = engine.host_job_context();
    if let Some(host) = engine.host_mut::<HostState>()
        && host.task_clock.first.is_none()
    {
        host.task_clock.start.get_or_insert_with(now_ms);
        host.task_clock.jobs = Some(context);
    }
}

pub(super) fn finish(engine: &mut trust_js::Engine) {
    let Some(host) = engine.host_mut::<HostState>() else {
        return;
    };
    let Some((start, end, context)) = host.task_clock.take() else {
        return;
    };
    let top = host.top_context;
    engine.scope(|ctx| {
        let _ = call_trust_in_context(
            ctx,
            top,
            "reportLongTask",
            &[Value::Num(start), Value::Num(end), Value::Num(context)],
        );
    });
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn long_task_sampling_drops_idle_turns_and_tracks_unique_settings() {
        let mut clock = Clock {
            start: Some(now_ms() - 120.),
            ..Default::default()
        };
        assert!(clock.take().is_none());
        clock.start = Some(now_ms() - 100.);
        clock.note(5);
        clock.note(5);
        assert_eq!(clock.take().unwrap().2, 5.);
        assert!(clock.take().is_none());
        clock.note(3);
        clock.note(0);
        clock.start = Some(now_ms() - 80.);
        assert_eq!(clock.take().unwrap().2, -1.);
        assert!(clock.first.is_none());
    }
}
