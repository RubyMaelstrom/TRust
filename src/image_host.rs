//! HTML image requests are independent of layout/paint visibility. In particular,
//! `new Image().src = ...` loads even while disconnected. Only the private prelude
//! binding receives pixels; opaque image responses never become script Fetch bodies.
//!
//! The document owns every image request (HTML e5071a20 #updating-the-image-data):
//! element requests and the stylesheet/presentation images its rendering needs
//! (CSS Images 4 #fetching-images) go through the page's shared request store
//! (`page_images`), whose responses the frontends present instead of fetching
//! again. Each request reports Resource Timing to its node document's global
//! (Fetch #fetch-finale, Resource Timing #marking-resource-timing); only
//! HTTP(S) requests produce entries (Fetch #fetch-finale's report timing steps).
use super::{
    Ctx, HostState, TrustJsHostTask, TrustJsPendingFetch, Value, ValueKind, host_arg_string,
};
use crate::http::{CredentialsMode, RequestMode};
use crate::page_images::{FetchedImage, ImageFailure, ImageFetch, ImageJoin, ImageRequestKey};
use crate::performance::ResourceTiming;
use std::collections::HashMap;
use std::sync::{Arc, Weak};

/// HTML #the-list-of-available-images. Unlike the fetch group, this
/// index only includes requests the element actually made current,
/// never another request in flight. Weak entries do not extend the
/// lifetime of responses evicted from the page's retention budget.
#[derive(Hash, PartialEq, Eq)]
struct AvailableKey {
    document: usize,
    source: String,
    cors: Option<CredentialsMode>,
    origin: Option<url::Origin>,
}

impl AvailableKey {
    fn new(
        state: &mut HostState,
        context: u64,
        document: usize,
        source: &str,
        cors: Option<CredentialsMode>,
    ) -> Self {
        Self {
            document,
            source: crate::img::resource_key(source).into_owned(),
            cors,
            origin: cors.map(|_| super::realm_origin(state, context)),
        }
    }
}

struct AvailableImage {
    response: Weak<FetchedImage>,
    clean: bool,
}

#[derive(Default)]
pub(super) struct AvailableImages(HashMap<AvailableKey, AvailableImage>);

impl AvailableImages {
    pub(super) fn bytes(&self) -> usize {
        self.0
            .capacity()
            .saturating_mul(std::mem::size_of::<(AvailableKey, AvailableImage)>())
            .saturating_add(
                self.0
                    .keys()
                    .map(|key| key.source.capacity())
                    .sum::<usize>(),
            )
    }

    fn add(&mut self, key: AvailableKey, image: &Arc<FetchedImage>, clean: bool) {
        // HTML permits removal at any time. Amortize maintenance over
        // many insertions, including long-lived image galleries.
        if self.0.len() >= 4096 {
            self.0.retain(|_, entry| entry.response.strong_count() != 0);
            if self.0.len() >= 3072 {
                let mut remove = 2048;
                self.0.retain(|_, _| {
                    if remove == 0 {
                        true
                    } else {
                        remove -= 1;
                        false
                    }
                });
            }
        }
        self.0.insert(
            key,
            AvailableImage {
                response: Arc::downgrade(image),
                clean,
            },
        );
    }
}

fn cors_mode(value: Option<&str>) -> Option<CredentialsMode> {
    value.map(|value| {
        if value.eq_ignore_ascii_case("use-credentials") {
            CredentialsMode::Include
        } else {
            CredentialsMode::SameOrigin
        }
    })
}

/// A completed element image request. The compressed bytes stay native: the
/// prelude's request record materializes pixels only for a canvas, WebGL or
/// ImageBitmap consumer, so presenting a gallery never copies every decoded
/// bitmap into the JavaScript heap.
pub(super) struct LoadedImage {
    node_id: usize,
    source: String,
    density: f64,
    width: u32,
    height: u32,
    svg: Option<crate::img::SvgIntrinsic>,
    clean: bool,
    image: Arc<FetchedImage>,
    publish: Option<AvailableKey>,
}

/// Bytes behind one element request record (see `LoadedImage`).
pub(super) struct ImagePayload {
    image: Arc<FetchedImage>,
    pending: Option<Box<PendingPresentation>>,
    pub(super) loaded_at: f64,
    pub(super) source_handle: crate::render::ImageHandle,
    /// HTML #dom-img-naturalwidth, corrected by request density.
    pub(super) natural: (u32, u32),
}

/// HTML #img-load: publish dimensions and the available-image entry
/// together only when the element has accepted this request. Dropping a
/// superseded response must not change document layout or paint history.
struct PendingPresentation {
    source: String,
    pixels: (u32, u32),
    key: AvailableKey,
    clean: bool,
}

fn present(state: &HostState, node: usize, source: String, pixels: (u32, u32)) {
    let previous = state.images.borrow_mut().insert(source, pixels);
    let mut dom = state.dom.borrow_mut();
    if previous != Some(pixels) {
        state.geom_cache.borrow_mut().epoch = u64::MAX;
        dom.image_changed(node);
    } else {
        // CSS Images 3 #default-sizing: another element completing the
        // same decoded source does not change the natural dimensions
        // already used by layout. Its bitmap still needs presentation.
        dom.replaced_pixels_changed(node);
    }
}

impl ImagePayload {
    pub(super) fn len(&self) -> usize {
        self.image.body.len()
    }
}

pub(super) fn result_value<'s>(ctx: &mut Ctx<'s>, result: Option<LoadedImage>) -> Value<'s> {
    let Some(loaded) = result else {
        return Value::Null;
    };
    let Some(state) = ctx.host_mut::<HostState>() else {
        return Value::Null;
    };
    // Keep the bitmap's physical dimensions for drawing APIs. HTML's
    // public sizing getters use the vector's density-corrected lengths.
    let natural = loaded.svg.map(|s| s.corrected(loaded.density));
    let source_handle = crate::render::ImageHandle::for_source(&loaded.source);
    let node_id = loaded.node_id;
    let pixels = (loaded.width, loaded.height);
    let pending = if let Some(key) = loaded.publish {
        Some(Box::new(PendingPresentation {
            source: loaded.source,
            pixels,
            key,
            clean: loaded.clean,
        }))
    } else {
        // The synchronous available-image path has already accepted it.
        present(state, node_id, loaded.source, pixels);
        None
    };
    let synchronous = pending.is_none();
    let token = state.next_image_payload;
    state.next_image_payload += 1;
    state.image_payloads.insert(
        token,
        ImagePayload {
            image: loaded.image,
            pending,
            loaded_at: crate::performance::now_ms(),
            source_handle,
            natural: natural.map_or_else(
                || {
                    (
                        (f64::from(loaded.width) / loaded.density) as u32,
                        (f64::from(loaded.height) / loaded.density) as u32,
                    )
                },
                |(w, h)| (w as u32, h as u32),
            ),
        },
    );
    // No Promise reaction can supersede a synchronous switch. Install
    // its payload here without another host round trip from the prelude.
    if synchronous {
        install_payload(state, node_id, Some(token));
    }
    // Promise resolution must not consult an author-supplied Array/Object
    // prototype `then`: that would hand opaque image pixels to page script.
    // Index 2 (pixels) is materialized on first use by the prelude.
    let record = ctx.new_object_with_proto(&Value::Null);
    for (index, value) in [
        (0, Value::Num(loaded.width as f64)),
        (1, Value::Num(loaded.height as f64)),
        (3, Value::Bool(loaded.clean)),
        (4, Value::Num(loaded.density)),
        (6, Value::Num(token as f64)),
    ] {
        if ctx.member_set(&record, &index.to_string(), value).is_err() {
            return Value::Null;
        }
    }
    if let Some((width, height)) = natural {
        for (index, dimension) in [("9", width), ("10", height)] {
            if ctx
                .member_set(&record, index, Value::Num(f64::from(dimension)))
                .is_err()
            {
                return Value::Null;
            }
        }
    }
    record
}

/// How a document image request reports Resource Timing for one requester.
pub(super) fn request_timing(
    name: &str,
    initiator: Option<&'static str>,
    join: ImageJoin,
    owner: u64,
    outcome: &Result<Arc<crate::page_images::FetchedImage>, ImageFailure>,
    started: f64,
) -> Option<ResourceTiming> {
    let initiator = initiator?;
    // Fetch #fetch-finale: only HTTP(S) requests report timing.
    if !(name.starts_with("http:") || name.starts_with("https:")) {
        return None;
    }
    match join {
        ImageJoin::Started => match outcome {
            Ok(image) => {
                ResourceTiming::fetched(name.to_owned(), initiator, image.timing.clone(), started)
            }
            Err(ImageFailure::Network(timing)) => {
                ResourceTiming::fetched(name.to_owned(), initiator, timing.clone(), started)
            }
            Err(_) => None,
        },
        // Resource Timing #resources-included-in-the-performanceresourcetiming-interface:
        // a second element reusing its document's download is not another fetch.
        ImageJoin::Joined { owner: first } if first == owner => None,
        // Another document's download is this document's memory-cache load.
        ImageJoin::Joined { .. } => match outcome {
            Ok(image) => {
                ResourceTiming::cached(name.to_owned(), initiator, image.timing.as_deref(), started)
            }
            Err(_) => None,
        },
    }
}

/// Start (or join) a document image request for `source`, owned by settings
/// context `context`. `None` when the request failed a precondition; the
/// store then records the refusal for waiting presentation consumers.
pub(super) fn document_request<'s>(
    ctx: &mut Ctx<'s>,
    context: u64,
    speculative: bool,
    source: &str,
    cors: Option<CredentialsMode>,
    // The element's referrer policy attribute; None (the empty string) uses the
    // Document's policy container's (Fetch #main-fetch step 7).
    referrer_policy: Option<crate::referrer_policy::ReferrerPolicy>,
) -> Option<(ImageFetch, ImageJoin, tokio::runtime::Handle)> {
    let client = super::request_context_url(ctx, context);
    let guard = super::resource_policy(ctx, context, "image", source, "");
    let restricted = super::cookie_context_for_id(ctx, context).cross_site_ancestor;
    let state = ctx.host_mut::<HostState>().expect("image host");
    let origin = super::request_origin_for_context(state, context, &client);
    let store = state.network.as_ref()?.cache.images();
    let document = {
        let dom = state.dom.borrow();
        super::window_document(state, &dom, context).unwrap_or_else(|| dom.document())
    };
    let policy = cors.map(|credentials| (RequestMode::Cors, credentials));
    let Some((handle, cache, mut request)) = super::prepare_uncounted_client_request(
        state,
        context,
        &client,
        source,
        "GET".into(),
        None,
        vec![],
        policy,
    ) else {
        if let Ok(url) = url::Url::parse(source) {
            store.refuse(
                ImageRequestKey {
                    document,
                    url: url.to_string(),
                    cors,
                    origin: origin.origin(),
                    cookie_restricted: restricted,
                },
                context,
            );
        }
        return None;
    };
    super::apply_request_referrer(
        state,
        context,
        &super::RequestReferrer::Client,
        referrer_policy,
        &mut request,
    );
    request.service_worker = super::service_worker_host::fetch::for_context(state, context);
    let referrer_policy =
        referrer_policy.unwrap_or_else(|| super::environment_referrer_policy(state, context));
    crate::http::set_image_accept(&mut request);
    crate::http::set_fetch_metadata(
        &mut request,
        &origin,
        "image",
        if cors.is_some() { "cors" } else { "no-cors" },
    );
    // RFC 6265bis #document-requests: a frame's image retains its document's
    // ancestor restriction (`set_fetch_metadata` keeps the top-level site).
    if let Some(cookies) = request.cookie_context.as_mut() {
        cookies.cross_site_ancestor |= restricted;
    }
    let key = ImageRequestKey {
        document,
        url: request.url.to_string(),
        cors,
        origin: origin.origin(),
        cookie_restricted: request
            .cookie_context
            .as_ref()
            .is_some_and(|cookies| cookies.cross_site_ancestor),
    };
    // Fetch #main-fetch and CSP3 #img-src-pre-request come before
    // consulting a preload or the document's image store.
    if let Some(guard) = &guard {
        if !guard.permits(&request.url, false) {
            store.refuse(key, context);
            return None;
        }
        request.web.request_policy = Some(guard.clone());
    }
    // HTML #consume-a-preloaded-resource: a no-CORS image may use the bytes of
    // a matching `<link rel=preload as=image>`, retaining taint through every
    // redirect hop. A raw page-cache entry cannot authorize a CORS image.
    if cors.is_none()
        && let Some(preloaded) = cache.peek_resource_for_client(
            &request.url,
            &client,
            "image",
            None,
            request.service_worker.as_ref(),
        )
    {
        let preload_policy = guard.clone();
        let (fetch, join) = store.adopt(key, context, speculative, async move {
            let response = preloaded.await.map_err(|()| ImageFailure::Network(None))?;
            if let Some(guard) = &preload_policy
                && !guard.permits_url_list(&response.url_list)
            {
                return Err(ImageFailure::Refused);
            }
            Ok(Arc::new(crate::page_images::FetchedImage::new(
                response.status,
                Arc::from(response.body.as_slice()),
                response.url_list.clone(),
                response.timing.clone(),
            )))
        });
        // The preload reported its own fetch; each consumer's load is a
        // memory-cache load with its own lifetime.
        let join = match join {
            ImageJoin::Started => ImageJoin::Joined { owner: u64::MAX },
            joined => joined,
        };
        return Some((
            ImageFetch::from(fetch).for_consumer(join, guard),
            join,
            handle,
        ));
    }
    let (fetch, join) = store.fetch(&handle, key, context, speculative, request, referrer_policy);
    Some((fetch.for_consumer(join, guard), join, handle))
}

/// HTML #select-an-image-source-from-a-source-set. A hint for source
/// selection only: a response still goes through the normal policy and
/// CORS checks on use. In-flight requests never count as available.
pub(super) fn available_for_selection(
    state: &mut HostState,
    context: u64,
    document: usize,
    cors: Option<&str>,
    source: &str,
) -> bool {
    let cors = cors_mode(cors);
    if !state.available_images.0.is_empty() {
        let key = AvailableKey::new(state, context, document, source, cors);
        if state
            .available_images
            .0
            .get(&key)
            .is_some_and(|v| v.response.strong_count() != 0)
        {
            return true;
        }
    }
    // The image loader can consume a page preload only in the matching
    // no-CORS client context. Never treat an unrelated fetch as a preload.
    if cors.is_some() || state.network.is_none() {
        return false;
    }
    let Ok(url) = url::Url::parse(source) else {
        return false;
    };
    let worker = super::service_worker_host::fetch::for_context(state, context);
    let client = state
        .window_request_urls
        .get(&context)
        .unwrap_or(&state.base);
    state.network.as_ref().is_some_and(|network| {
        network
            .cache
            .peek_resource_for_client(&url, client, "image", None, worker.as_ref())
            .is_some_and(|response| {
                response.peek().is_some_and(|result| {
                    result
                        .as_ref()
                        .is_ok_and(|r| (200..300).contains(&r.status))
                })
            })
    })
}

/// HTML #updating-the-image-data, synchronous steps. A simple src
/// can finish before returning to script. Selection of a source set or
/// picture still has to wait until the microtask checkpoint.
fn available<'s>(ctx: &mut Ctx<'s>, id: usize, synchronous: bool) -> Option<Value<'s>> {
    let state = ctx.host_mut::<HostState>()?;
    if state.available_images.0.is_empty() {
        return None;
    }
    let dom = state.dom.clone();
    let dom_ref = dom.borrow();
    if !dom_ref.is_valid(id) {
        return None;
    }
    let context = super::node_window_context(state, &dom_ref, id)?;
    let document = dom_ref.owner_document(id)?;
    let selected = if synchronous {
        if dom_ref.image_source_attribute(id).is_none_or(str::is_empty)
            || (dom_ref.tag_name(id) == Some("img")
                && crate::responsive_image::uses_srcset_or_picture(&dom_ref, id))
        {
            return None;
        }
        let base = state
            .window_request_urls
            .get(&context)
            .unwrap_or(&state.base);
        crate::responsive_image::select(
            &dom_ref,
            id,
            base,
            state.viewport.get(),
            state.device_pixel_ratio.get(),
        )?
    } else {
        // HTML #img-environment-changes and #the-list-of-available-images.
        // Selection already incorporated the viewport, DPR and available
        // candidates. Reuse that decision, including a pending replacement.
        dom_ref.image_to_fetch(id)?.clone()
    };
    let cors = cors_mode(dom_ref.attr(id, "crossorigin"));
    let key = AvailableKey::new(state, context, document, &selected.source, cors);
    let entry = state.available_images.0.get(&key)?;
    let clean = entry.clean;
    let image = entry.response.upgrade()?;
    let crate::img::NaturalImageSize {
        pixels: (width, height),
        svg,
    } = image.known_natural_size()??;
    drop(dom_ref);
    if let Some(guard) = super::resource_policy(ctx, context, "image", &selected.source, "") {
        let url = url::Url::parse(&selected.source).ok()?;
        // Let the ordinary asynchronous path report a denied request
        // once. A report-only violation still belongs to the cached load.
        for policy in guard.lists.iter().filter(|p| !p.report_only) {
            let allows = |url: &url::Url, redirect| {
                policy.permits_resource(
                    crate::http::script_policy::Directive::Image,
                    url,
                    &guard.origin,
                    redirect,
                )
            };
            if !allows(&url, false)
                || image
                    .url_list
                    .iter()
                    .enumerate()
                    .any(|(i, url)| !allows(url, i > 0))
            {
                return None;
            }
        }
        guard.permits(&url, false);
        guard.permits_url_list(&image.url_list);
    }
    let density = if selected.density > 0. {
        selected.density
    } else {
        1.
    };
    let source = if synchronous {
        let url = selected.source.clone();
        dom.borrow_mut().set_requested_image(id, Some(selected));
        url
    } else {
        selected.source
    };
    let url = synchronous.then(|| ctx.string(source.clone()));
    let record = result_value(
        ctx,
        Some(LoadedImage {
            node_id: id,
            source,
            density,
            width,
            height,
            svg,
            clean,
            image,
            publish: (!synchronous).then_some(key),
        }),
    );
    if let Some(url) = url {
        ctx.member_set(&record, "11", url).ok()?;
    }
    Some(record)
}

pub(super) fn call<'s>(
    ctx: &mut Ctx<'s>,
    _this: Value<'s>,
    args: &[Value<'s>],
) -> Result<Value<'s>, Value<'s>> {
    let started = crate::performance::now_ms();
    let op = host_arg_string(ctx, args, 0);
    if op == "slots" {
        let candidate = args.get(1).cloned().unwrap_or(Value::Undefined);
        return Ok(super::shared_slot(
            ctx,
            |state| &mut state.image_element_slots,
            candidate,
        ));
    }
    match op.as_str() {
        "dimension" => {
            let dom = super::host_dom(ctx);
            let Some(id) = super::host_arg_node(&dom.borrow(), args, 1) else {
                return Ok(Value::Null);
            };
            if !dom.borrow().is_connected(id) {
                return Ok(Value::Null);
            }
            super::request_element_geometry(ctx, id);
            let geometry = super::ensure_host_geometry_for(ctx, "image-dimension", None, false);
            let axis = usize::from(matches!(
                args.get(2).map(|v| v.kind()),
                Some(ValueKind::Bool(true))
            ));
            let size = geometry
                .borrow()
                .fragments
                .as_ref()
                .and_then(|f| f.image_content_size(&dom.borrow(), id));
            return Ok(size.map_or(Value::Null, |s| {
                Value::Num(
                    (f64::from(s[axis]) / dom.borrow().effective_zoom(id))
                        .clamp(0., f64::from(u32::MAX))
                        .trunc(),
                )
            }));
        }
        "supports" => {
            return Ok(Value::Bool(crate::img::raster_mime_supported(
                &host_arg_string(ctx, args, 1),
            )));
        }
        "pixels" => return Ok(pixels(ctx, args)),
        "decode" => return Ok(start_decode(ctx, args)),
        "adopt" => {
            adopt(ctx, args);
            return Ok(Value::Undefined);
        }
        "created" => return Ok(created(ctx, args)),
        "responsive" => {
            let dom = super::host_dom(ctx);
            let dom = dom.borrow();
            let ids = super::host_arg_node(&dom, args, 1)
                .map_or_else(Vec::new, |doc| dom.responsive_images_in(doc));
            return Ok(ctx.make_array(ids.into_iter().map(|id| Value::Num(id as f64)).collect()));
        }
        "discard" => {
            let dom = super::host_dom(ctx);
            let mut dom = dom.borrow_mut();
            if let Some(id) = super::host_arg_node(&dom, args, 1) {
                dom.finish_image_replacement(id, false);
            }
            return Ok(Value::Undefined);
        }
        // HTML #updating-the-image-data runs synchronously when an img is
        // created, adopted or mutated; `created_images` defers some of those
        // to the next microtask checkpoint. "queued" asks whether one is
        // still pending. "begin" supersedes it and runs the synchronous
        // part of the algorithm against the list of available images.
        "queued" => {
            let id = args.get(1).and_then(Value::as_num_opt).unwrap_or(-1.) as usize;
            let dom = super::host_dom(ctx);
            let dom = dom.borrow();
            return Ok(Value::Bool(dom.is_valid(id) && dom.image_update_queued(id)));
        }
        "begin" => {
            let id = args.get(1).and_then(Value::as_num_opt).unwrap_or(-1.) as usize;
            let dom = super::host_dom(ctx);
            if dom.borrow().has_created_images() {
                dom.borrow_mut().retire_queued_image_update(id);
            }
            return Ok(available(ctx, id, true).unwrap_or(Value::Null));
        }
        "reuse" => {
            let id = args.get(1).and_then(Value::as_num_opt).unwrap_or(-1.) as usize;
            return Ok(available(ctx, id, false).unwrap_or(Value::Null));
        }
        "lazy" => {
            expect(ctx, args);
            return Ok(Value::Undefined);
        }
        "load" => {}
        _ => return Ok(Value::Null),
    }
    let id = args.get(1).and_then(Value::as_num_opt).unwrap_or(-1.) as usize;
    let context = super::element_request_context(ctx, id);
    let client = super::request_context_url(ctx, context);
    let calling = ctx.host_job_context();
    // HTML #read-media. A frame supplies its navigation bytes here.
    // For a top-level HTTP document the parser already attached the
    // native response to its host. Both supply only the first request.
    let frame_bytes = args
        .get(2)
        .and_then(|value| ctx.buffer_source_bytes(value, true));
    let state = ctx.host_mut::<HostState>().expect("image host");
    let (selected, cors, referrer_policy, navigation, initiator) = {
        let mut dom = state.dom.borrow_mut();
        if dom.is_valid(id) {
            let selected = dom.image_to_fetch(id).cloned().or_else(|| {
                crate::responsive_image::select(
                    &dom,
                    id,
                    &client,
                    state.viewport.get(),
                    state.device_pixel_ratio.get(),
                )
            });
            let navigation = selected.as_ref().and_then(|selected| {
                if let Some(bytes) = frame_bytes
                    && let Ok(url) = url::Url::parse(&selected.source)
                {
                    let image = crate::page_images::FetchedImage::new(
                        200,
                        Arc::from(bytes),
                        vec![url],
                        None,
                    );
                    dom.install_navigation_image(id, selected.source.clone(), Arc::new(image));
                }
                dom.take_navigation_image(id, &selected.source)
            });
            // HTML #image-button-state-(type=image): this request
            // uses no-CORS with credentials included and an input
            // initiator. Neither img-only policy attribute applies.
            if dom.tag_name(id) == Some("input") {
                (selected, None, None, navigation, "input")
            } else {
                (
                    selected,
                    dom.attr(id, "crossorigin").map(str::to_string),
                    dom.attr(id, "referrerpolicy")
                        .and_then(crate::referrer_policy::ReferrerPolicy::parse_attribute),
                    navigation,
                    if dom.tag_name(id) == Some("image") {
                        "image"
                    } else {
                        "img"
                    },
                )
            }
        } else {
            (None, None, Default::default(), None, "img")
        }
    };
    // HTML e5071a20 #updating-the-image-data: while this algorithm runs the node document
    // strongly retains the element. Do not depend on the JS reaction retaining its wrapper:
    // allocation and Realm entry can collect before the completion reaction is installed.
    let native_lease = if selected.is_some() {
        state.dom_gc.start_resource(id);
        Some(state.dom_gc.resource_lease(id))
    } else {
        None
    };
    let (promise, resolve, _) = ctx.new_promise_with_resolvers();
    let Some(selected) = selected else {
        ctx.invoke(resolve, Value::Undefined, &[Value::Null])?;
        return Ok(promise);
    };
    let density = if selected.density > 0. {
        selected.density
    } else {
        1.
    };
    // Local scheme fetches never enter the HTTP image pipeline.
    if navigation.is_none()
        && (selected.source.starts_with("data:") || selected.source.starts_with("blob:"))
        && let Some(guard) = super::resource_policy(ctx, context, "image", &selected.source, "")
        && url::Url::parse(&selected.source).is_ok_and(|url| !guard.permits(&url, false))
    {
        if let Some(network) = ctx.host::<HostState>().and_then(|s| s.network.as_ref()) {
            network.cache.images().refuse_local(&selected.source);
        }
        ctx.invoke(resolve, Value::Undefined, &[Value::Null])?;
        return Ok(promise);
    }
    let state = ctx.host_mut::<HostState>().expect("image host");
    let credentials = cors_mode(cors.as_deref());
    let document = {
        let dom = state.dom.borrow();
        dom.owner_document(id).unwrap_or_else(|| dom.document())
    };
    let publish = Some(AvailableKey::new(
        state,
        context,
        document,
        &selected.source,
        credentials,
    ));
    let local = |bytes: Vec<u8>| {
        (
            Arc::new(FetchedImage::new(200, Arc::from(bytes), vec![], None)),
            true,
        )
    };
    let inline = if let Some(image) = navigation {
        let origin = super::realm_origin(state, context);
        let url = image
            .url_list
            .last()
            .expect("image document has a navigation URL");
        let clean = url.scheme() == "data" || url.origin() == origin;
        if matches!(url.scheme(), "http" | "https")
            && let Some(network) = &state.network
        {
            let dom = state.dom.borrow();
            let key = ImageRequestKey {
                document: dom.owner_document(id).unwrap_or_else(|| dom.document()),
                url: selected.source.clone(),
                cors: None,
                origin,
                cookie_restricted: dom.resource_cookies_restricted(id),
            };
            network.cache.images().embedded(key, context, image.clone());
        }
        Some(Some((image, clean)))
    } else if selected.source.starts_with("data:") {
        Some(crate::img::decode_data_url(&selected.source).map(local))
    } else if selected.source.starts_with("blob:") {
        // Fetch #scheme-fetch "blob": the element's environment obtains the
        // entry (File API #blob-url-obtain-object, same partition only), and
        // the request's body is the Blob's byte sequence.
        let access = super::blob_access(state, context);
        Some(
            state
                .blobs
                .obtain(&selected.source, access.fetch_key(&selected.source))
                .and_then(|entry| entry.read().ok())
                .map(local),
        )
    } else {
        None
    };
    let source = selected.source.clone();
    let loaded =
        move |image: Arc<FetchedImage>, clean: bool, size: Option<crate::img::NaturalImageSize>| {
            let crate::img::NaturalImageSize {
                pixels: (width, height),
                svg,
            } = size?;
            Some(LoadedImage {
                node_id: id,
                source,
                density,
                width,
                height,
                svg,
                clean,
                image,
                publish,
            })
        };
    // Inline data has no network latency. Promise reactions still defer the
    // element's completion, and the prelude queues load/error as an element task.
    if let Some(data) = inline {
        let result = data.and_then(|(image, clean)| {
            let size =
                image.natural_size(|bytes| crate::img::probe_source_size(&selected.source, bytes));
            if size.is_some() && selected.source.starts_with("blob:") {
                let origin = super::realm_origin(state, context);
                if let Some(network) = &state.network {
                    let key = ImageRequestKey {
                        document,
                        url: selected.source.clone(),
                        cors: credentials,
                        origin,
                        cookie_restricted: state.dom.borrow().resource_cookies_restricted(id),
                    };
                    // HTML #updating-the-image-data. The load handler can
                    // revoke the URL before the first graphical frame.
                    network.cache.images().embedded(key, context, image.clone());
                }
            }
            loaded(image, clean, size)
        });
        let result = result_value(ctx, result);
        ctx.invoke(resolve, Value::Undefined, &[result])?;
        return Ok(promise);
    }
    let events = state.task_events.clone();
    let requested = events.is_some().then(|| {
        document_request(
            ctx,
            context,
            false,
            &selected.source,
            credentials,
            referrer_policy,
        )
    });
    let Some((fetch, join, handle)) = requested.flatten() else {
        ctx.invoke(resolve, Value::Undefined, &[Value::Null])?;
        return Ok(promise);
    };
    let resolve = super::hold(ctx, &resolve);
    let state = ctx.host_mut::<HostState>().expect("image host");
    let network = state.network.as_mut().expect("prepared network");
    let cache = network.cache.clone();
    let request_id = network.next_fetch_id;
    network.next_fetch_id += 1;
    network.pending_fetches.insert(
        request_id,
        TrustJsPendingFetch {
            navigation_target: None,
            connection: None,
            context: calling,
            resolve,
            native_lease,
            keepalive: false,
            // The image request itself is the page's (`page_images`), which
            // stopping the top-level document cancels.
            task: None,
        },
    );
    let name = selected.source.clone();
    let generation = args.get(3).and_then(Value::as_num_opt);
    let events = events.expect("checked events");
    cache.spawn(&handle, async move {
        let outcome = fetch
            .observe(|(width, height)| {
                if let Some(generation) = generation {
                    let _ = events.send(TrustJsHostTask::ImageDimensions {
                        context,
                        id: request_id,
                        node: id,
                        generation,
                        width,
                        height,
                        density,
                    });
                }
            })
            .await;
        let timing = request_timing(&name, Some(initiator), join, context, &outcome, started);
        let result = match outcome {
            Ok(image) => {
                // HTML #cors-same-origin: a CORS request that passed is clean;
                // a no-CORS response is clean only when every hop was same-origin.
                let clean = credentials.is_some()
                    || (!image.url_list.is_empty()
                        && image
                            .url_list
                            .iter()
                            .all(|url| url.origin() == client.origin()));
                // Elements sharing a response probe its dimensions once.
                let size = match image.known_natural_size() {
                    Some(size) => size,
                    None => {
                        let (probed, source) = (image.clone(), name.clone());
                        tokio::task::spawn_blocking(move || {
                            probed
                                .natural_size(|bytes| crate::img::probe_source_size(&source, bytes))
                        })
                        .await
                        .ok()
                        .flatten()
                    }
                };
                loaded(image, clean, size)
            }
            Err(_) => None,
        };
        let _ = events.send(TrustJsHostTask::ImageDone {
            id: request_id,
            result,
            timing,
            timing_context: context,
        });
    });
    Ok(promise)
}

/// HTML #dom-img-decode. Decode only on demand, off the page actor.
/// Use the image event queue and existing pending-operation lifetime
/// so an active document cannot retire between decode and settlement.
fn start_decode<'s>(ctx: &mut Ctx<'s>, args: &[Value<'s>]) -> Value<'s> {
    let token = args.get(1).and_then(Value::as_num_opt).unwrap_or(-1.) as u64;
    let context = ctx.host_job_context();
    let Some(state) = ctx.host_mut::<HostState>() else {
        return Value::Bool(false);
    };
    let Some(payload) = state.image_payloads.get(&token) else {
        return Value::Bool(false);
    };
    let image = payload.image.clone();
    let decodes = state
        .image_decodes
        .get_or_insert_with(Default::default)
        .clone();
    if let Some(success) = decodes.known_result(&image) {
        return Value::Bool(success);
    }
    let (Some(events), Some(network)) = (state.task_events.clone(), state.network.as_mut()) else {
        // Script-only embeddings have no page event loop.
        return Value::Bool(decodes.prepare(&image));
    };
    let id = network.next_fetch_id;
    network.next_fetch_id += 1;
    let handle = network.handle.clone();
    let cache = network.cache.clone();
    let (promise, resolve, _) = ctx.new_promise_with_resolvers();
    let resolve = super::hold(ctx, &resolve);
    let network = ctx
        .host_mut::<HostState>()
        .unwrap()
        .network
        .as_mut()
        .unwrap();
    network.pending_fetches.insert(
        id,
        TrustJsPendingFetch {
            context,
            resolve,
            native_lease: None,
            navigation_target: None,
            connection: None,
            keepalive: false,
            task: None,
        },
    );
    cache.spawn(&handle, async move {
        // Limit simultaneous full-size decodes, including in other tabs.
        // Keep the permit on the blocking worker if the page goes away.
        static SLOTS: tokio::sync::Semaphore = tokio::sync::Semaphore::const_new(2);
        let Ok(permit) = SLOTS.acquire().await else {
            return;
        };
        let success = tokio::task::spawn_blocking(move || {
            let _permit = permit;
            decodes.prepare(&image)
        })
        .await
        .unwrap_or(false);
        let _ = events.send(TrustJsHostTask::ImageDecoded { id, success });
    });
    promise
}

pub(super) fn payload_bytes(ctx: &mut Ctx<'_>, token: u64) -> Option<Arc<[u8]>> {
    ctx.host_mut::<HostState>()
        .and_then(|state| state.image_payloads.get(&token))
        .map(|payload| payload.image.body.clone())
}

/// The decoded pixels behind one request record (HTML #prepare-an-image-for-
/// presentation), materialized for a canvas, WebGL or ImageBitmap consumer.
fn pixels<'s>(ctx: &mut Ctx<'s>, args: &[Value<'s>]) -> Value<'s> {
    let token = args.get(1).and_then(Value::as_num_opt).unwrap_or(-1.) as u64;
    let image = ctx
        .host::<HostState>()
        .and_then(|state| state.image_payloads.get(&token))
        .map(|payload| payload.image.clone());
    let ignore_profile = args.get(2).and_then(Value::as_num_opt) == Some(1.);
    let flip = args.get(3).and_then(Value::as_num_opt) == Some(1.);
    image
        .and_then(|b| super::image_bitmap_host::loaded(ctx, &b, ignore_profile, flip))
        .unwrap_or(Value::Null)
}

/// The element task that completed an image request either made it the
/// element's current request (retain its bytes, release the previous ones) or
/// found it superseded by a newer request (release it).
fn adopt<'s>(ctx: &mut Ctx<'s>, args: &[Value<'s>]) {
    let node = args
        .get(1)
        .and_then(Value::as_num_opt)
        .map(|id| id as usize);
    let token = args
        .get(2)
        .and_then(Value::as_num_opt)
        .map(|token| token as u64);
    let accepted = matches!(
        args.get(3).map(|value| value.kind()),
        Some(ValueKind::Bool(true))
    );
    let Some(state) = ctx.host_mut::<HostState>() else {
        return;
    };
    let (Some(node), true) = (node, accepted) else {
        if let Some(token) = token {
            state.image_payloads.remove(&token);
        }
        return;
    };
    install_payload(state, node, token);
    let mut dom = state.dom.borrow_mut();
    dom.finish_image_replacement(node, true);
    if token.is_none() {
        dom.mark_image_broken(node);
    }
}

fn install_payload(state: &mut HostState, node: usize, token: Option<u64>) {
    if state.dom.borrow().tag_name(node) == Some("image") {
        let current = token
            .and_then(|t| state.image_payloads.get(&t))
            .map(|p| p.image.clone());
        state.dom.borrow_mut().set_current_svg_image(node, current);
    }
    if let Some(payload) = token.and_then(|token| state.image_payloads.get_mut(&token))
        && let Some(pending) = payload.pending.take()
    {
        state
            .available_images
            .add(pending.key, &payload.image, pending.clean);
        present(state, node, pending.source, pending.pixels);
    }
    let previous = match token {
        Some(token) => state.element_image_payloads.insert(node, token),
        None => state.element_image_payloads.remove(&node),
    };
    if let Some(previous) = previous.filter(|previous| Some(*previous) != token) {
        state.image_payloads.remove(&previous);
    }
}

/// HTML #lazy-loading-attributes: a lazy image's request waits for its
/// resumption steps. Presentation consumers wait for it instead of fetching.
fn expect<'s>(ctx: &mut Ctx<'s>, args: &[Value<'s>]) {
    let source = host_arg_string(ctx, args, 1);
    let Ok(url) = url::Url::parse(&source) else {
        return;
    };
    if !matches!(url.scheme(), "http" | "https") {
        return;
    }
    if let Some(network) = ctx
        .host_mut::<HostState>()
        .and_then(|state| state.network.as_ref())
    {
        network.cache.images().expect(url.as_str());
    }
}

/// Image elements created by the HTML parser or fragment parsing/cloning in
/// `document` that have not yet run "update the image data" (HTML #when-to-
/// obtain-images: whenever the element is created). Removed from the list.
fn created<'s>(ctx: &mut Ctx<'s>, args: &[Value<'s>]) -> Value<'s> {
    let document = args
        .get(1)
        .and_then(Value::as_num_opt)
        .map(|id| id as usize);
    let ids = {
        let dom = super::host_dom(ctx);
        let mut dom = dom.borrow_mut();
        match document {
            Some(document) if dom.is_valid(document) => dom.take_created_images_in(document),
            _ => Vec::new(),
        }
    };
    ctx.make_array(ids.into_iter().map(|id| Value::Num(id as f64)).collect())
}
