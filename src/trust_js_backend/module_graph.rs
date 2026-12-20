//! HTML #fetch-the-descendants-of-and-link-a-module-script and
//! #hostloadimportedmodule, ECMA-262 InnerModuleLoading. Resolution is
//! synchronous for each module's list, before any child fetch starts.
//! Waiting on those requests must leave the Document's task queues runnable.
//! Hold only native data off the page thread. Linking and evaluation still
//! take place once, in the responsible Realm.
use super::module_policy::{Fetch, Options};
use super::{
    Ctx, ModuleFailure, ModuleFetchEnvironment, ModuleFetchRequest, TrustJsDynamicModuleNetwork,
    fetched_module,
};
use super::{TrustJsDynamicModuleLoader, TrustJsHostTask};
use crate::http::{CachedResp, CookieContext};
use futures::{FutureExt, StreamExt, stream::FuturesUnordered};
use std::collections::{HashMap, HashSet, VecDeque};
use std::sync::Arc;
use url::Url;

type Key = (Url, Option<String>);

pub(super) type Completion = Option<Box<Result<Prepared, ModuleFailure>>>;
pub(super) fn take_options(graph: &mut Completion) -> HashMap<String, Arc<Options>> {
    graph
        .as_deref_mut()
        .and_then(|result| result.as_mut().ok())
        .map(|plan| std::mem::take(&mut plan.options))
        .unwrap_or_default()
}

/// The exact responses this graph joined. Release the extra references
/// once the engine has consumed the graph. The authoritative module map
/// lives in the settings object's page cache.
#[derive(Default)]
pub(super) struct Prepared {
    options: HashMap<String, Arc<Options>>,
    urls: HashMap<String, HashMap<String, Url>>,
    responses: HashMap<Key, Arc<CachedResp>>,
}

impl Prepared {
    pub fn take_metadata(&mut self) -> HashMap<String, Arc<Options>> {
        std::mem::take(&mut self.options)
    }

    pub(super) fn get(
        &self,
        specifier: &str,
        referrer: &str,
        kind: Option<&str>,
    ) -> Option<trust_js::FetchedModule> {
        let url = self.urls.get(referrer)?.get(specifier)?;
        let key = (url.clone(), kind.map(str::to_owned));
        self.responses
            .get(&key)
            .map(|response| fetched_module(url, response))
    }
}

struct Request {
    policy: Fetch,
    key: Key,
    base: Url,
    integrity: String,
}

pub(super) struct DynamicResult {
    pub module: trust_js::FetchedModule,
    pub prepared: Option<Prepared>,
    pub options: Arc<Options>,
}

struct Started {
    key: Key,
    policy: Fetch,
    guard: Option<Arc<crate::http::script_policy::RequestPolicy>>,
    fetch: crate::http::SharedFetch,
}

impl Started {
    async fn finish(self) -> Result<(Key, Arc<CachedResp>, Fetch), ModuleFailure> {
        let Self {
            key,
            policy,
            guard,
            fetch,
        } = self;
        let response = fetch.await.map_err(|_| ModuleFailure::Fetch)?;
        if let Some(guard) = guard
            && !guard.permits_url_list(&response.url_list)
        {
            return Err(ModuleFailure::Fetch);
        }
        let child = policy.response(&response.headers);
        Ok((key, response, child))
    }
}

/// HTML #fetch-a-single-module-script stores a list of completion
/// callbacks, in insertion order. A shared network future alone cannot
/// provide that ordering. Use its identity (not just its URL) so a retry
/// after failure never joins the callbacks of the earlier failed fetch.
#[derive(Clone)]
pub(super) struct Batch {
    fetch: crate::http::SharedFetch,
    guard: Option<Arc<crate::http::script_policy::RequestPolicy>>,
}
impl std::hash::Hash for Batch {
    fn hash<H: std::hash::Hasher>(&self, state: &mut H) {
        self.fetch.ptr_hash(state);
    }
}
impl PartialEq for Batch {
    fn eq(&self, other: &Self) -> bool {
        self.fetch.ptr_eq(&other.fetch)
            && match (&self.guard, &other.guard) {
                // Every joining request already checked its original URL.
                // Different redirect policies must still be checked separately.
                (Some(a), Some(b)) => a.origin == b.origin && a.lists == b.lists,
                (None, None) => true,
                _ => false,
            }
    }
}
impl Eq for Batch {}

#[derive(Default, Clone)]
pub(super) struct Callbacks(HashMap<Batch, Vec<u64>>);

impl Callbacks {
    pub fn add(&mut self, request: &DynamicRequest, id: u64) -> bool {
        let ids = self.0.entry(request.batch()).or_default();
        ids.push(id);
        ids.len() == 1
    }
    pub fn take(&mut self, batch: &Batch) -> Option<Vec<u64>> {
        self.0.remove(batch)
    }
    pub fn retained_bytes(&self) -> usize {
        self.0.capacity() * std::mem::size_of::<(Batch, Vec<u64>)>()
            + self
                .0
                .values()
                .map(|ids| ids.capacity() * std::mem::size_of::<u64>())
                .sum::<usize>()
    }
}

pub(super) struct DynamicRequest {
    loader: Loader,
    started: Started,
}

impl DynamicRequest {
    fn batch(&self) -> Batch {
        Batch {
            fetch: self.started.fetch.clone(),
            guard: self.started.guard.clone(),
        }
    }
    /// Resolve and join the fetch synchronously. No later host task may
    /// reinterpret this request in a newly merged import map.
    pub fn start(
        loader: &TrustJsDynamicModuleLoader,
        specifier: &str,
        referrer: &str,
        kind: Option<&str>,
        policy: Fetch,
    ) -> Result<Self, ModuleFailure> {
        let loader = Loader {
            network: loader.network.clone().ok_or(ModuleFailure::Fetch)?,
            env: loader.environment.clone(),
            map: loader.import_map.clone(),
            cookie_context: loader.cookie_context.clone(),
            page: loader.page.clone(),
            policy,
        };
        let base = Url::parse(referrer).unwrap_or_else(|_| loader.page.clone());
        let (url, integrity) = {
            let mut map = loader.map.lock().unwrap_or_else(|e| e.into_inner());
            let url = map
                .resolve(specifier, &base)
                .ok_or(ModuleFailure::Resolve)?;
            let integrity = map.integrity(&url).to_owned();
            (url, integrity)
        };
        if !loader.policy.allows_type(kind) {
            return Err(ModuleFailure::Resolve);
        }
        let started = loader.start(Request {
            key: (url, kind.map(str::to_owned)),
            policy: loader.policy.clone(),
            base,
            integrity,
        })?;
        Ok(Self { loader, started })
    }

    async fn complete(mut self) -> Result<Box<DynamicResult>, ModuleFailure> {
        let (key, response, policy) = self.started.finish().await?;
        let options = policy.options.clone();
        self.loader.policy = policy;
        let prepared = if key.1.is_none() {
            let base = response.url_list.last().unwrap_or(&key.0);
            match self.loader.external(base, &response.body).await {
                Some(graph) => Some((*graph)?),
                None => None,
            }
        } else {
            None
        };
        Ok(Box::new(DynamicResult {
            module: fetched_module(&key.0, &response),
            prepared,
            options,
        }))
    }

    pub fn schedule(self, events: super::TrustJsTaskSender, context: u64, request_id: u64) {
        let network = self.loader.network.clone();
        network.cache.spawn(&network.handle, async move {
            let batch = Some(self.batch());
            let result = self.complete().await;
            let _ = events.send(TrustJsHostTask::DynamicModule {
                batch,
                context,
                request_id,
                result,
            });
        });
    }
}

pub(super) struct Loader {
    pub policy: Fetch,
    network: TrustJsDynamicModuleNetwork,
    env: ModuleFetchEnvironment,
    map: crate::import_maps::Handle,
    cookie_context: CookieContext,
    page: Url,
}

impl Loader {
    pub(super) fn new(ctx: &mut Ctx<'_>, context: u64, options: Arc<Options>) -> Option<Self> {
        let network = ctx.host::<super::HostState>()?.network.as_ref()?;
        let network = TrustJsDynamicModuleNetwork {
            handle: network.handle.clone(),
            cache: network.cache.clone(),
            fetched: network.fetched.clone(),
        };
        Some(Self {
            network,
            policy: Fetch::new(ctx.host_mut::<super::HostState>()?, context, options),
            env: ModuleFetchEnvironment::of(ctx, context),
            map: super::context_import_map(ctx, context),
            cookie_context: super::cookie_context_for_id(ctx, context),
            page: super::request_context_url(ctx, context),
        })
    }

    async fn fetch(
        &self,
        request: Request,
    ) -> Result<(Key, Arc<CachedResp>, Fetch), ModuleFailure> {
        self.start(request)?.finish().await
    }
    fn start(&self, request: Request) -> Result<Started, ModuleFailure> {
        let Request {
            policy,
            key,
            base,
            integrity,
        } = request;
        let (url, kind) = &key;
        let guard = policy.check_module(url, &integrity, kind.as_deref())?;
        let cache = &self.network.cache;
        let handle = &self.network.handle;
        let context = self.env.module_context.ok_or(ModuleFailure::Fetch)?;
        let kind = kind.as_deref();
        let fetch = if let Some(shared) = cache.module_script_fetch(context, url, kind) {
            shared
        } else if matches!(url.scheme(), "data" | "blob") {
            let (status, content_type, body, headers) = if url.scheme() == "data" {
                super::data_resource_result(url.as_str()).ok_or(ModuleFailure::Fetch)?
            } else {
                let entry = self
                    .env
                    .blobs
                    .obtain(url.as_str(), Some(&self.env.storage_key))
                    .ok_or(ModuleFailure::Fetch)?;
                (
                    200,
                    entry.content_type.clone(),
                    entry.read().map_err(|_| ModuleFailure::Fetch)?,
                    Vec::new(),
                )
            };
            let response = Arc::new(CachedResp {
                opaque: false,
                status,
                status_text: "OK".into(),
                content_type,
                headers,
                body,
                timing: None,
                url_list: vec![url.clone()],
            });
            cache
                .fetch_module_script(handle, context, url.clone(), kind, integrity, move || {
                    futures::future::ready(Ok(response)).boxed().shared()
                })
                .0
        } else {
            if !matches!(url.scheme(), "http" | "https")
                || !crate::http::client_subresource_allowed(
                    self.env.client(&self.page),
                    &self.page,
                    url,
                    || {
                        self.env
                            .service_worker
                            .as_ref()
                            .is_some_and(|c| c.loopback_peer())
                    },
                )
            {
                return Err(ModuleFailure::Fetch);
            }
            let (shared, began) = self
                .env
                .fetch_module(
                    cache,
                    handle,
                    &self.page,
                    &self.cookie_context,
                    ModuleFetchRequest {
                        url,
                        referrer: base.as_str(),
                        module_type: kind,
                        integrity: &integrity,
                        options: Some(&policy.options),
                        guard: guard.clone(),
                    },
                )
                .ok_or(ModuleFailure::Fetch)?;
            if began {
                self.network
                    .fetched
                    .fetch_add(1, std::sync::atomic::Ordering::Relaxed);
            }
            shared
        };
        Ok(Started {
            key,
            policy,
            guard,
            fetch,
        })
    }

    pub(super) async fn external(self, base: &Url, bytes: &[u8]) -> Completion {
        let inspection = self.network.cache.module_inspection(base, bytes);
        if inspection.requests.is_empty() {
            return None;
        }
        Pending::new(self, base, inspection).finish().await
    }
}

#[derive(Default)]
struct Work {
    seen: HashSet<Key>,
    waiting: VecDeque<Request>,
    prepared: Prepared,
}

impl Work {
    fn resolve_all(
        &mut self,
        policy: &Fetch,
        map: &crate::import_maps::Handle,
        base: &Url,
        inspection: trust_js::ModuleInspection,
    ) -> Result<(), ModuleFailure> {
        if inspection.requests.is_empty() {
            return Ok(());
        }
        // Validate the whole list before sending any request from this
        // module. Do not hold the map over I/O or calls into JavaScript.
        let mut map = map.lock().unwrap_or_else(|e| e.into_inner());
        let resolved = self.prepared.urls.entry(base.to_string()).or_default();
        for (index, (specifier, kind)) in inspection.requests.into_iter().enumerate() {
            if inspection.first_unsupported_attribute == Some(index) {
                return Err(ModuleFailure::Attribute);
            }
            let url = map
                .resolve(&specifier, base)
                .ok_or(ModuleFailure::Resolve)?;
            if !policy.allows_type(kind.as_deref()) {
                return Err(ModuleFailure::Resolve);
            }
            resolved.insert(specifier, url.clone());
            let key = (url, kind);
            if self.seen.insert(key.clone()) {
                self.waiting.push_back(Request {
                    policy: policy.clone(),
                    integrity: map.integrity(&key.0).to_owned(),
                    key,
                    base: base.clone(),
                });
            }
        }
        Ok(())
    }

    async fn load(mut self, loader: &Loader) -> Result<Prepared, ModuleFailure> {
        // Bound simultaneous fetches without truncating a required graph.
        let mut loading = FuturesUnordered::new();
        loop {
            while loading.len() < crate::js::MAX_CONCURRENT_MODULE_FETCHES {
                let Some(request) = self.waiting.pop_front() else {
                    break;
                };
                loading.push(loader.fetch(request));
            }
            let Some(next) = loading.next().await else {
                break;
            };
            let (key, response, policy) = next?;
            if key.1.is_none() {
                let base = response.url_list.last().unwrap_or(&key.0);
                self.prepared
                    .options
                    .insert(key.0.to_string(), policy.options.clone());
                self.resolve_all(
                    &policy,
                    &loader.map,
                    base,
                    loader
                        .network
                        .cache
                        .module_inspection(&key.0, &response.body),
                )?;
            }
            self.prepared.responses.insert(key, response);
        }
        Ok(self.prepared)
    }
}

pub(super) struct Pending {
    loader: Loader,
    work: Result<Work, ModuleFailure>,
}

impl Pending {
    fn new(loader: Loader, base: &Url, inspection: trust_js::ModuleInspection) -> Self {
        let mut work = Work::default();
        let work = work
            .resolve_all(&loader.policy, &loader.map, base, inspection)
            .map(|()| work);
        Self { loader, work }
    }

    /// Snapshot the inline script's requests while the parser is still
    /// preparing its element. Later import maps can affect descendants,
    /// never a request that already resolved (or failed).
    pub(super) fn local(
        ctx: &mut Ctx<'_>,
        context: u64,
        node: usize,
        name: &str,
        external: bool,
        body: &[u8],
        options: Arc<Options>,
    ) -> Option<Self> {
        let base = Url::parse(name).ok()?;
        let key = if external {
            name.to_owned()
        } else {
            format!("inline module {node}")
        };
        let source = std::str::from_utf8(body).ok();
        let decoded;
        let source = match source {
            Some(text) if !external => text,
            _ => {
                decoded = crate::document_encoding::decode_utf8(body);
                &decoded
            }
        };
        let line = if external {
            0
        } else {
            super::host_dom(ctx)
                .borrow()
                .script_line(node)
                .saturating_sub(1)
        };
        let inspection = ctx.prepare_module_inspection_at(&key, name, source, line);
        if inspection.requests.is_empty() {
            return None;
        }
        Some(Self::new(
            Loader::new(ctx, context, options)?,
            &base,
            inspection,
        ))
    }

    pub(super) async fn finish(self) -> Completion {
        Some(Box::new(match self.work {
            Err(error) => Err(error),
            Ok(work) => work.load(&self.loader).await,
        }))
    }

    pub(super) fn schedule(self, complete: impl FnOnce(Completion) + Send + 'static) {
        let network = self.loader.network.clone();
        network.cache.spawn(&network.handle, async move {
            complete(self.finish().await);
        });
    }
}
