//! HTML #prepare-the-script-element, the Document's list of scripts that
//! execute in order as soon as possible. Only dynamically inserted external
//! classic scripts and modules with both async flags off enter this list.
//! Requests run in parallel. A result, including failure, is retained along
//! with its existing DOM resource lease until all its predecessors have run.

use super::{HostState, TrustJsHostTask};
use std::collections::{HashMap, VecDeque};

#[derive(Default)]
pub(super) struct Scripts {
    queues: HashMap<u64, VecDeque<usize>>,
    pending: HashMap<usize, Entry>,
}

struct Entry {
    context: u64,
    document: usize,
    ready: Option<Box<TrustJsHostTask>>,
}

impl Scripts {
    pub(super) fn append(&mut self, context: u64, document: usize, node: usize) {
        self.queues.entry(context).or_default().push_back(node);
        self.pending.insert(
            node,
            Entry {
                context,
                document,
                ready: None,
            },
        );
    }

    pub(super) fn context(&self, node: usize) -> Option<u64> {
        self.pending.get(&node).map(|entry| entry.context)
    }

    pub(super) fn retained_bytes(&self) -> usize {
        let mut bytes = self.queues.capacity() * std::mem::size_of::<(u64, VecDeque<usize>)>()
            + self.pending.capacity() * std::mem::size_of::<(usize, Entry)>();
        for queue in self.queues.values() {
            bytes += queue.capacity() * std::mem::size_of::<usize>();
        }
        for entry in self.pending.values() {
            if let Some(task) = &entry.ready {
                bytes += std::mem::size_of::<TrustJsHostTask>();
                if let TrustJsHostTask::ResourceDone { result, text, .. } = task.as_ref() {
                    bytes += text.as_ref().map_or(0, String::capacity)
                        + result.as_ref().map_or(0, |(_, _, body, _)| body.capacity());
                }
            }
        }
        bytes
    }
}

pub(super) fn retire(state: &mut HostState, context: u64) {
    let Some(queue) = state.parser.ordered.queues.remove(&context) else {
        return;
    };
    for node in queue {
        if let Some(entry) = state.parser.ordered.pending.remove(&node)
            && entry.ready.is_some()
        {
            state.pending_resources = state.pending_resources.saturating_sub(1);
            state.dom_gc.finish_resource(node);
        }
    }
}

pub(super) fn ready(
    engine: &mut trust_js::Engine,
    context: u64,
    node: usize,
    task: TrustJsHostTask,
) -> Result<(), String> {
    let state = engine
        .host_mut::<HostState>()
        .expect("ordered script owner");
    state
        .parser
        .ordered
        .pending
        .get_mut(&node)
        .expect("prepared script")
        .ready = Some(Box::new(task));
    loop {
        let state = engine
            .host_mut::<HostState>()
            .expect("ordered script owner");
        let scripts = &mut state.parser.ordered;
        let Some(&first) = scripts.queues.get(&context).and_then(VecDeque::front) else {
            break;
        };
        let entry = scripts.pending.get_mut(&first).expect("queued script");
        let Some(task) = entry.ready.take() else {
            break;
        };
        if state.dom.borrow().owner_document(first) != Some(entry.document) {
            state.parser.abandoned.insert(first);
        }
        // Keep the head until execution returns. Nested event loops may
        // deliver later results or retire this Document during a callback.
        let result = super::dispatch_ready_task(engine, *task);
        let scripts = &mut engine
            .host_mut::<HostState>()
            .expect("ordered script owner")
            .parser
            .ordered;
        if let Some(queue) = scripts.queues.get_mut(&context)
            && queue.front() == Some(&first)
        {
            queue.pop_front();
            scripts.pending.remove(&first);
            if queue.is_empty() {
                scripts.queues.remove(&context);
            }
        }
        result?;
    }
    Ok(())
}
