//! HTML #fetch-the-descendants-of-and-link-a-module-script and
//! #hostloadimportedmodule, ECMA-262 InnerModuleLoading. Resolution is
//! synchronous for each module's list, before any child fetch starts.
//! Waiting on those requests must leave the Document's task queues runnable.
//! Hold only native data off the page thread. Linking and evaluation still
//! take place once, in the responsible Realm.
use super::{
    Ctx, ModuleFailure, ModuleFetchEnvironment, ModuleFetchRequest, TrustJsDynamicModuleNetwork,
    fetched_module,
};
use crate::http::{CachedResp, CookieContext};
use futures::{FutureExt, StreamExt, stream::FuturesUnordered};
use std::collections::{HashMap, HashSet, VecDeque};
use std::sync::Arc;
use url::Url;

type Requests = Vec<(String, Option<String>)>;
type Key = (Url, Option<String>);

pub(super) type Completion = Option<Box<Result<Prepared, ModuleFailure>>>;

/// The exact responses this graph joined. Release the extra references
/// once the engine has consumed the graph. The authoritative module map
/// lives in the settings object's page cache.
#[derive(Default)]
pub(super) struct Prepared {
    urls: HashMap<String, HashMap<String, Url>>,
    responses: HashMap<Key, Arc<CachedResp>>,
}

impl Prepared {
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
    key: Key,
    base: Url,
    integrity: String,
}

pub(super) struct Loader {
    network: TrustJsDynamicModuleNetwork,
    env: ModuleFetchEnvironment,
    map: crate::import_maps::Handle,
    cookie_context: CookieContext,
    page: Url,
}

impl Loader {
    pub(super) fn new(ctx: &mut Ctx<'_>, context: u64) -> Option<Self> {
        let network = ctx.host::<super::HostState>()?.network.as_ref()?;
        let network = TrustJsDynamicModuleNetwork {
            handle: network.handle.clone(),
            cache: network.cache.clone(),
            fetched: network.fetched.clone(),
        };
        Some(Self {
            network,
            env: ModuleFetchEnvironment::of(ctx, context),
            map: super::context_import_map(ctx, context),
            cookie_context: super::cookie_context_for_id(ctx, context),
            page: super::request_context_url(ctx, context),
        })
    }

    async fn fetch(&self, request: Request) -> Result<(Key, Arc<CachedResp>), ModuleFailure> {
        let Request {
            key,
            base,
            integrity,
        } = request;
        let (url, kind) = &key;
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
                || !crate::http::subresource_allowed(self.env.client(&self.page), url)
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
        let response = fetch.await.map_err(|_| ModuleFailure::Fetch)?;
        Ok((key, response))
    }

    pub(super) async fn external(self, base: &Url, bytes: &[u8]) -> Completion {
        let requests = inspect(bytes);
        if requests.is_empty() {
            return None;
        }
        Pending::new(self, base, requests).finish().await
    }
}

// "import" and "export" cannot contain escaped characters. Avoid a
// second parser pass on leaves. Ignore syntax errors here, leaving the
// engine to create the actual exception in the target Realm.
fn inspect(bytes: &[u8]) -> Requests {
    if !bytes
        .windows(6)
        .any(|word| word == b"import" || word == b"export")
    {
        return Vec::new();
    }
    let text = crate::document_encoding::decode_utf8(bytes);
    trust_js::inspect_module(&text)
        .map(|module| module.requests)
        .unwrap_or_default()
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
        map: &crate::import_maps::Handle,
        base: &Url,
        requests: Requests,
    ) -> Result<(), ModuleFailure> {
        if requests.is_empty() {
            return Ok(());
        }
        // Validate the whole list before sending any request from this
        // module. Do not hold the map over I/O or calls into JavaScript.
        let mut map = map.lock().unwrap_or_else(|e| e.into_inner());
        let resolved = self.prepared.urls.entry(base.to_string()).or_default();
        for (specifier, kind) in requests {
            let url = map
                .resolve(&specifier, base)
                .ok_or(ModuleFailure::Resolve)?;
            if kind
                .as_deref()
                .is_some_and(|t| !matches!(t, "json" | "text" | "css"))
            {
                return Err(ModuleFailure::Resolve);
            }
            resolved.insert(specifier, url.clone());
            let key = (url, kind);
            if self.seen.insert(key.clone()) {
                self.waiting.push_back(Request {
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
            while loading.len() < crate::js::MAX_SPECULATIVE_IMPORTS {
                let Some(request) = self.waiting.pop_front() else {
                    break;
                };
                loading.push(loader.fetch(request));
            }
            let Some(next) = loading.next().await else {
                break;
            };
            let (key, response) = next?;
            if key.1.is_none() {
                let base = response.url_list.last().unwrap_or(&key.0);
                self.resolve_all(&loader.map, base, inspect(&response.body))?;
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
    fn new(loader: Loader, base: &Url, requests: Requests) -> Self {
        let mut work = Work::default();
        let work = work.resolve_all(&loader.map, base, requests).map(|()| work);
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
        let requests = ctx.prepare_module_requests(&key, name, source);
        if requests.is_empty() {
            return None;
        }
        Some(Self::new(Loader::new(ctx, context)?, &base, requests))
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
