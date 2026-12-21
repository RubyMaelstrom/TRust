//! HTML #downloading-resources (c4aab9ee4477). Fetch using the initiating
//! Document's network context. Resolve a blob URL before returning to script
//! (File API #blob-url-obtain-object) but read its snapshot off the JS thread.
//! The result belongs to the initiating traversable, never to script.

use super::*;
use crate::download::DownloadOffer;

type ResultOffer = Result<Box<DownloadOffer>, String>;

/// Bound outstanding requests to the capacity of the frontend's save
/// prompt. Dropping a traversable cancels its network work.
#[derive(Default)]
pub(super) struct State {
    active: Option<tokio::task::AbortHandle>,
    ready: Option<ResultOffer>,
}

impl State {
    pub(super) fn busy(&self) -> bool {
        self.active.is_some() || self.ready.is_some()
    }

    pub(super) fn complete(&mut self, result: ResultOffer) {
        self.active = None;
        self.ready = Some(result);
    }

    pub(super) fn take_ready(&mut self) -> Option<ResultOffer> {
        self.ready.take()
    }
}

impl Drop for State {
    fn drop(&mut self) {
        if let Some(handle) = self.active.take() {
            handle.abort();
        }
    }
}

enum Resource {
    Blob(Arc<crate::blob_url_store::BlobUrlEntry>),
    Data,
    Network(Box<crate::http::Request>),
}

pub(super) fn request<'s>(
    ctx: &mut Ctx<'s>,
    _this: Value<'s>,
    args: &[Value<'s>],
) -> Result<Value<'s>, Value<'s>> {
    let Some(node) = host_arg_node(&host_dom(ctx).borrow(), args, 0) else {
        return Ok(Value::Undefined);
    };
    let raw = host_arg_usv(ctx, args, 1);
    let Ok(mut url) = url::Url::parse(&raw) else {
        return Ok(Value::Undefined);
    };
    url.set_fragment(None);
    let calling = ctx.host_job_context();
    let (context, proposed) = {
        let state = ctx.host_mut::<HostState>().expect("download owner");
        if state.download.busy() {
            return Ok(Value::Undefined);
        }
        let dom = state.dom.borrow();
        let Some(name) = dom.attr(node, "download") else {
            return Ok(Value::Undefined);
        };
        (
            node_window_context(state, &dom, node).unwrap_or(calling),
            name.to_owned(),
        )
    };
    let source = request_context_url(ctx, context);
    let state = ctx.host_mut::<HostState>().expect("download owner");
    let (Some(events), Some(network)) = (state.task_events.clone(), state.network.as_ref()) else {
        return Ok(Value::Undefined);
    };
    let handle = network.handle.clone();
    let traversable = state.traversables.selected;
    let origin = realm_origin(state, context);
    let resource = match url.scheme() {
        "blob" => {
            let Some(entry) = state.blobs.obtain(
                url.as_str(),
                blob_access_for_origin(state, context, &origin).fetch_key(url.as_str()),
            ) else {
                return Ok(Value::Undefined);
            };
            Resource::Blob(entry)
        }
        "data" => Resource::Data,
        "http" | "https" => {
            let Some((_, _, mut req)) = prepare_client_request(
                state,
                context,
                &source,
                url.as_str(),
                "GET".into(),
                None,
                vec![],
                None,
            ) else {
                return Ok(Value::Undefined);
            };
            let policy = {
                let dom = state.dom.borrow();
                if dom.attr(node, "rel").is_some_and(|rel| {
                    rel.split_ascii_whitespace()
                        .any(|s| s.eq_ignore_ascii_case("noreferrer"))
                }) {
                    Some(crate::referrer_policy::ReferrerPolicy::NoReferrer)
                } else {
                    dom.attr(node, "referrerpolicy")
                        .and_then(crate::referrer_policy::ReferrerPolicy::parse_attribute)
                }
            };
            apply_request_referrer(state, context, &RequestReferrer::Client, policy, &mut req);
            req.service_worker = service_worker_host::fetch::for_context(state, context);
            Resource::Network(Box::new(req))
        }
        _ => return Ok(Value::Undefined),
    };
    let task = handle.spawn(async move {
        let result = fetch(resource, url, origin, proposed).await.map(Box::new);
        let _ = events.send(TrustJsHostTask::DownloadDone {
            traversable,
            result,
        });
    });
    state.download.active = Some(task.abort_handle());
    Ok(Value::Undefined)
}

async fn fetch(
    resource: Resource,
    url: url::Url,
    origin: url::Origin,
    proposed: String,
) -> Result<DownloadOffer, String> {
    let (mime, bytes) = match resource {
        Resource::Network(req) => {
            let response = crate::http::fetch(&req).await?;
            return DownloadOffer::hyperlink_response(response, &origin, &proposed);
        }
        Resource::Blob(entry) => tokio::task::spawn_blocking(move || {
            entry
                .read()
                .map(|bytes| (entry.content_type.clone(), bytes))
        })
        .await
        .map_err(|e| e.to_string())?
        .map_err(|_| "The chosen file is no longer readable".to_string())?,
        Resource::Data => {
            let (_, mime, body, _) =
                data_resource_result(url.as_str()).ok_or("Invalid data URL")?;
            (mime, body)
        }
    };
    Ok(DownloadOffer::hyperlink_bytes(url, &proposed, mime, bytes))
}
