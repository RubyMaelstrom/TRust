//! HTML #speculative-html-parsing: opportunistic work during an external
//! parser-blocking script. The mock parser supplies no executable objects.
//! Use the ordinary client and partitioned page cache, letting the real
//! element decide whether to consume a still-authorized response.
use super::*;
use crate::dom::html_parser::SpeculativeFetch;
use url::Url;

const DOCUMENT_BYTES: usize = 256 * 1024;
const DOCUMENT_REQUESTS: usize = 32;

pub(super) struct Scanner {
    remaining: Cell<usize>,
    urls: RefCell<HashSet<Url>>,
}
impl Default for Scanner {
    fn default() -> Self {
        Self {
            remaining: Cell::new(DOCUMENT_BYTES),
            urls: Default::default(),
        }
    }
}

impl Scanner {
    pub(super) fn start(
        &self,
        ctx: &mut Ctx<'_>,
        tree: &DocumentParser,
        document: usize,
        input: &BufferQueue,
    ) {
        if input.is_empty()
            || self.remaining.get() == 0
            || self.urls.borrow().len() >= DOCUMENT_REQUESTS
        {
            return;
        }
        let Some(state) = ctx.host::<HostState>() else {
            return;
        };
        if state.network.is_none() || state.task_events.is_none() {
            return;
        }
        let Some(context) = node_window_context(state, &state.dom.borrow(), document) else {
            return;
        };
        let client = request_context_url(ctx, context);
        if !matches!(client.scheme(), "http" | "https") {
            return;
        }
        let Some(state) = ctx.host_mut::<HostState>() else {
            return;
        };
        if cookie_context_for_state(state, context).cross_site_ancestor
            || service_worker_host::fetch::for_context(state, context)
                .is_some_and(|sw| sw.controlled())
        {
            // A fetch event is observable even when its response goes
            // unused. Never run a service worker ahead of the parser.
            return;
        }
        let jobs = tree.speculate(input, &client, &self.remaining);
        for job in jobs {
            if self.urls.borrow().len() >= DOCUMENT_REQUESTS {
                break;
            }
            if self.urls.borrow().contains(&job.url) {
                continue;
            }
            let url = job.url.clone();
            if start_fetch(ctx, context, &client, job) {
                self.urls.borrow_mut().insert(url);
            }
        }
    }
}

fn start_fetch(ctx: &mut Ctx<'_>, context: u64, client: &Url, job: SpeculativeFetch) -> bool {
    if job.destination == "image" && job.initiator != "link" {
        return start_image(ctx, context, job);
    }
    let SpeculativeFetch {
        url,
        destination,
        initiator,
        credentials,
        policy,
        integrity,
        module,
        render_blocking,
    } = job;
    let metadata = integrity.unwrap_or_else(|| {
        if module {
            context_import_map(ctx, context)
                .lock()
                .unwrap_or_else(|err| err.into_inner())
                .integrity(&url)
                .to_owned()
        } else {
            String::new()
        }
    });
    let Some(state) = ctx.host_mut::<HostState>() else {
        return false;
    };
    let Some((handle, cache, mut request)) = prepare_uncounted_client_request(
        state,
        context,
        client,
        url.as_str(),
        "GET".into(),
        None,
        Vec::new(),
        credentials.map(|mode| (crate::http::RequestMode::Cors, mode)),
    ) else {
        return false;
    };
    let sw = service_worker_host::fetch::for_context(state, context);
    if cache
        .peek_resource_for_client(&url, client, destination, credentials, sw.as_ref())
        .is_some()
    {
        return true;
    }
    let origin = request_origin_for_context(state, context, client);
    crate::http::set_fetch_metadata(
        &mut request,
        &origin,
        destination,
        if credentials.is_some() {
            "cors"
        } else {
            "no-cors"
        },
    );
    apply_request_referrer(
        state,
        context,
        &RequestReferrer::Client,
        policy,
        &mut request,
    );
    request.service_worker = sw;
    request.web.integrity = metadata;
    let Some(events) = state.task_events.clone() else {
        return false;
    };
    let traversable = state.traversables.selected;
    let Some(document) = window_document(state, &state.dom.borrow(), context) else {
        return false;
    };
    let name = url.to_string();
    cache.speculate_element(
        &handle,
        request,
        client,
        destination,
        credentials,
        Box::new(move |timing| {
            if let Some(mut timing) = timing {
                timing.render_blocking = render_blocking;
                let timing = TrustJsResourceTiming {
                    name,
                    initiator,
                    timing,
                    cached: false,
                };
                let _ = events.send(TrustJsHostTask::ResourceTiming {
                    traversable,
                    owner: Some((context, document)),
                    timing,
                });
            }
        }),
    );
    true
}

/// HTML #updating-the-image-data and #poster-frame, SVG 2 #processingURL-fetch.
/// Use the document image store, including its CORS and cookie partitions.
/// Only the real element can delay load, obtain pixels, or fire events.
fn start_image(ctx: &mut Ctx<'_>, context: u64, job: SpeculativeFetch) -> bool {
    let started = crate::performance::now_ms();
    let name = job.url.to_string();
    let Some((fetch, join, handle)) =
        image_host::document_request(ctx, context, true, &name, job.credentials, job.policy)
    else {
        return false;
    };
    if matches!(join, crate::page_images::ImageJoin::Joined { .. }) {
        return true;
    }
    let Some(state) = ctx.host::<HostState>() else {
        return false;
    };
    let (Some(network), Some(events)) = (state.network.as_ref(), state.task_events.clone()) else {
        return false;
    };
    let traversable = state.traversables.selected;
    let Some(document) = window_document(state, &state.dom.borrow(), context) else {
        return false;
    };
    network.cache.spawn(&handle, async move {
        let result = fetch.await;
        if let Some(timing) =
            image_host::request_timing(&name, Some(job.initiator), join, context, &result, started)
        {
            let _ = events.send(TrustJsHostTask::ResourceTiming {
                traversable,
                owner: Some((context, document)),
                timing,
            });
        }
    });
    true
}
