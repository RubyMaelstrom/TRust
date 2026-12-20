//! HTML #read-html for a child navigable. The networking task source
//! notifies the actor once per available chunk, without copying the body
//! into the unbounded task queue. A blocking script can therefore suspend
//! the bounded producer while other frames and input keep making progress.

use super::*;
use crate::http::navigation_stream::{FrameBody, Input};
use std::cell::Cell;

pub(super) struct Start {
    pub body: Box<FrameBody>,
    pub frame: usize,
    pub target: String,
    pub timing_owner: Option<u64>,
    pub destination: &'static str,
}

pub(super) struct Transfer {
    owner: Option<u64>,
    report: TrustJsResourceTiming,
}

pub(super) struct Reader {
    id: usize,
    available: Cell<usize>,
    input: RefCell<tokio::sync::mpsc::Receiver<Input>>,
}

impl Reader {
    pub fn begin(
        state: &mut HostState,
        id: usize,
        key: (u64, usize),
    ) -> Option<(Self, tokio::task::AbortHandle)> {
        let start = state.parser.frame_starts.remove(&id)?;
        let (context, document) = key;
        let owner = {
            let dom = state.dom.borrow();
            if dom.frame_document(start.frame) != Some(document) {
                return None;
            }
            // Keep the response in the child's own navigation timeline.
            // The parent only gets container-initiated resource timing.
            start
                .timing_owner
                .filter(|owner| node_window_context(state, &dom, start.frame) == Some(*owner))
        };
        let net = &state.network.as_ref()?.handle;
        let queued = state.task_events.clone()?;
        let ended = queued.clone();
        let (input, abort) = start.body.begin(
            net,
            move |timing| {
                let report = TrustJsResourceTiming {
                    name: start.target,
                    initiator: start.destination,
                    timing,
                    cached: false,
                };
                let _ = ended.send(TrustJsHostTask::FrameInput {
                    context,
                    document,
                    id,
                    end: Some(Box::new(Transfer { owner, report })),
                });
            },
            move || {
                let _ = queued.send(TrustJsHostTask::FrameInput {
                    context,
                    document,
                    id,
                    end: None,
                });
            },
        );
        Some((
            Self {
                id,
                input: RefCell::new(input),
                available: Cell::new(0),
            },
            abort,
        ))
    }

    pub fn ready(&self) -> bool {
        self.available.get() != 0
    }

    pub fn next(&self) -> Option<Input> {
        if !self.ready() {
            return None;
        }
        self.available.set(self.available.get() - 1);
        self.input.borrow_mut().try_recv().ok()
    }
}

pub(super) fn finish_transfer(
    engine: &mut trust_js::Engine,
    context: u64,
    timing: &crate::performance::FetchTiming,
) {
    let data = timing.navigation_data("");
    engine.scope(|cx| {
        let fields = [
            "responseEnd",
            "encodedBodySize",
            "decodedBodySize",
            "transferSize",
            "legacy:responseEnd",
        ];
        let values = fields.map(|field| Value::Num(data[field].as_f64().unwrap_or(0.0)));
        call_trust_in_context(cx, context, "finishNavigationTransfer", &values);
    });
}

pub(super) fn dispatch(
    engine: &mut trust_js::Engine,
    context: u64,
    document: usize,
    id: usize,
    end: Option<Box<Transfer>>,
) -> Result<(), String> {
    let Some(reader) = engine
        .host::<HostState>()
        .and_then(|state| state.parser.child_writers.get(&(context, document)))
        .and_then(|parser| parser.frame_input.as_ref())
        .filter(|input| input.id == id)
    else {
        // The parser has been aborted or the Window has a new Document.
        return Ok(());
    };
    if let Some(end) = end {
        finish_transfer(engine, context, &end.report.timing);
        if let Some(owner) = end.owner
            && (end.report.timing.resource_timing_allowed || end.report.initiator != "iframe")
        {
            record_resource_timing_in(engine, owner, Some(end.report))?;
        }
    } else {
        reader.available.set(reader.available.get() + 1);
    }
    Ok(())
}
