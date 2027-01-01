//! A document's image requests, shared with the frontends that present them.
//!
//! WHATWG HTML (local snapshot e5071a20) #updating-the-image-data makes each
//! image request the element's node document's: its fetch uses that
//! document's settings object as the request client and reports its timing to
//! that document's global (Fetch #fetch-finale, Resource Timing
//! #marking-resource-timing). CSS Images 4 #fetching-images likewise fetches a
//! stylesheet image for the declaration's document. TRust's frontends paint
//! those resources, but they must not repeat the document's requests: this
//! per-page store lets the page actor own every request while a frontend
//! joins the actor's in-flight or completed response by URL.
//!
//! Requests are keyed as HTML keys its list of available images (URL, CORS
//! mode, and the requesting origin) plus the cookie restriction RFC 6265bis
//! #document-requests derives from the document's ancestors, so a CORS image
//! never reuses a no-CORS response and a cookie-restricted frame never joins
//! a request that carried cookies. Presentation consumers join any variant: a
//! frontend only paints bytes the document itself fetched.

use std::collections::{HashMap, HashSet, VecDeque};
use std::sync::{Arc, Mutex};

use futures::future::{BoxFuture, FutureExt as _, Shared};
use url::Url;

use crate::http::{CredentialsMode, FetchTiming, PageTaskScope, Request};
use crate::referrer_policy::ReferrerPolicy;

/// Completed compressed bytes retained for presentation consumers. A frontend
/// decodes each resource once and may decode again only after evicting its own
/// decoded pixels; beyond this budget, the oldest responses are dropped and a
/// later presentation of their URLs refetches outside the document.
const RETAINED_BYTES: usize = 256 * 1024 * 1024;

/// Limit presentation-only Blob grants independently of retained bytes.
/// An active document can reauthorize a live entry on a later render.
const LOCAL_GRANTS: usize = 4096;

/// Concurrent image fetches per origin. The document starts every image
/// request when HTML says to (often hundreds at parse time); like other user
/// agents, queue the network work per host instead of opening a connection
/// per image (RFC 9112 §9.4 asks clients to limit simultaneous connections).
/// Queued time counts toward the entry's fetch duration, as in a browser.
const FETCHES_PER_ORIGIN: usize = 8;

/// Which consumer in the document needs a presentation image: Resource
/// Timing's initiator type for the request (Fetch #concept-request-initiator-type).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum ImageInitiator {
    /// An `img` element's own request (HTML #updating-the-image-data).
    Img,
    /// An HTML body background presentational hint (Resource Timing).
    Body,
    /// A stylesheet image (CSS Images 4 #fetching-images, CSS Values 4
    /// #fetch-a-style-resource).
    Css,
    /// CSS Values 4 #fetch-a-style-resource leaves the initiator
    /// type null when the referring stylesheet isn't origin-clean.
    OpaqueCss,
    /// An SVG `<image>` in an inline SVG document (SVG 2 #processingURL-fetch).
    SvgImage,
    /// A `video` element's poster frame (HTML #poster-frame).
    Video,
    /// An image button's image (HTML #image-button-state-(type=image)).
    Input,
    /// A presentation the user agent supplies itself (a video page's preview),
    /// which the document never requested: no timing entry.
    UserAgent,
}

impl ImageInitiator {
    pub(crate) fn css(
        dom: &crate::dom::Dom,
        node: crate::dom::NodeId,
        pseudo: Option<crate::dom::PseudoEl>,
        property: &str,
    ) -> Self {
        if dom.exposes_css_image(node, pseudo, property) {
            Self::Css
        } else {
            Self::OpaqueCss
        }
    }

    pub(crate) fn initiator_type(self) -> Option<&'static str> {
        match self {
            Self::Img => Some("img"),
            Self::Body => Some("body"),
            Self::Css => Some("css"),
            Self::SvgImage => Some("image"),
            Self::Video => Some("video"),
            Self::Input => Some("input"),
            Self::UserAgent | Self::OpaqueCss => None,
        }
    }
}

/// One eager presentation image of a rendering, attributed to the element
/// (and so the Document and settings object) that needs it.
#[derive(Clone, Debug, PartialEq)]
pub(crate) struct RenderImageSource {
    /// The presentation source (an inline SVG's document-image request string).
    pub(crate) url: String,
    pub(crate) node: crate::dom::NodeId,
    pub(crate) initiator: ImageInitiator,
}

/// HTML #the-list-of-available-images keys an image by URL, CORS settings
/// attribute mode and, for a CORS request, the document origin. A no-CORS
/// request's Referer and Fetch Metadata also depend on its client, so every
/// request here is keyed by its client's origin.
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub(crate) struct ImageRequestKey {
    /// HTML #the-list-of-available-images (c4aab9ee4477). The list
    /// belongs to one Document. An entry from a different Document must
    /// go through ordinary HTTP caching (including validation and no-store).
    pub(crate) document: crate::dom::NodeId,
    pub(crate) url: String,
    /// `None` is a no-CORS request; otherwise a CORS request's credentials.
    pub(crate) cors: Option<CredentialsMode>,
    pub(crate) origin: url::Origin,
    pub(crate) cookie_restricted: bool,
}

/// One response obtained by a document image request.
#[derive(Debug)]
pub struct FetchedImage {
    pub status: u16,
    pub body: Arc<[u8]>,
    /// Fetch's URL list, including every redirect hop (CORS-same-origin
    /// determination for no-CORS images).
    pub(crate) url_list: Vec<Url>,
    pub(crate) timing: Option<Box<FetchTiming>>,
    /// Natural dimensions, probed once for every request sharing the response.
    natural_size: std::sync::OnceLock<Option<crate::img::NaturalImageSize>>,
    /// Opaque per-response key for the inline SVG decoder. Allocated
    /// only when an SVG image element actually needs this response.
    pub(crate) svg_image_id: std::sync::OnceLock<u64>,
}

impl FetchedImage {
    pub(crate) fn new(
        status: u16,
        body: Arc<[u8]>,
        url_list: Vec<Url>,
        timing: Option<Box<FetchTiming>>,
    ) -> Self {
        Self {
            status,
            body,
            url_list,
            timing,
            natural_size: std::sync::OnceLock::new(),
            svg_image_id: std::sync::OnceLock::new(),
        }
    }

    /// The probed natural size, when an earlier requester computed it.
    pub(crate) fn known_natural_size(&self) -> Option<Option<crate::img::NaturalImageSize>> {
        self.natural_size.get().copied()
    }

    /// HTML #img-load: the image's natural dimensions (`None`: broken), probed
    /// once per response; `probe` runs only for the first requester.
    pub(crate) fn natural_size(
        &self,
        probe: impl FnOnce(&[u8]) -> Option<crate::img::NaturalImageSize>,
    ) -> Option<crate::img::NaturalImageSize> {
        *self.natural_size.get_or_init(|| probe(&self.body))
    }

    /// Fetch #ok-status. HTML #img-determine-type ignores it for element
    /// images; the terminal and inline SVG consumers still consult it.
    pub fn ok(&self) -> bool {
        (200..300).contains(&self.status)
    }
}

#[derive(Clone, Debug)]
pub(crate) enum ImageFailure {
    /// A network error. A real network attempt reports opaque timing.
    Network(Option<Box<FetchTiming>>),
    /// The document's fetch group was terminated (HTML #abort-a-document).
    Cancelled,
    /// The request failed a precondition before any fetch (policy, URL).
    Refused,
}

pub(crate) type ImageOutcome = Result<Arc<FetchedImage>, ImageFailure>;
pub(crate) type SharedImageFetch = Shared<BoxFuture<'static, ImageOutcome>>;

type Progress = tokio::sync::watch::Receiver<Option<(u32, u32)>>;

/// The completed response is shared with painters. An element can also
/// observe the first partial dimensions. A late joiner sees the same
/// header as the element that started the request.
pub(crate) struct ImageFetch {
    response: SharedImageFetch,
    progress: Option<Progress>,
}
impl From<SharedImageFetch> for ImageFetch {
    fn from(response: SharedImageFetch) -> Self {
        Self {
            response,
            progress: None,
        }
    }
}
impl std::future::IntoFuture for ImageFetch {
    type Output = ImageOutcome;
    type IntoFuture = SharedImageFetch;
    fn into_future(self) -> Self::IntoFuture {
        self.response
    }
}
impl ImageFetch {
    /// A joiner may have acquired a new img-src policy after the
    /// initial request began. Check the complete URL list before it
    /// sees the response. Until then it cannot observe partial sizes.
    pub(crate) fn for_consumer(
        mut self,
        join: ImageJoin,
        guard: Option<Arc<crate::http::script_policy::RequestPolicy>>,
    ) -> Self {
        if let ImageJoin::Joined { .. } = join
            && let Some(guard) = guard
        {
            self.progress = None;
            self.response = self
                .response
                .map(move |outcome| {
                    if let Ok(response) = &outcome
                        && !guard.permits_url_list(&response.url_list)
                    {
                        return Err(ImageFailure::Refused);
                    }
                    outcome
                })
                .boxed()
                .shared();
        }
        self
    }
    pub(crate) async fn observe(self, notify: impl FnOnce((u32, u32))) -> ImageOutcome {
        let Self {
            mut response,
            progress,
        } = self;
        if let Some(mut progress) = progress {
            tokio::select! {
                biased;
                result=&mut response=>return result,
                changed=progress.changed()=> {
                    if changed.is_ok() && let Some(size)=*progress.borrow_and_update() {
                        notify(size);
                    }
                }
            }
        }
        response.await
    }
}

/// How a request was satisfied.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum ImageJoin {
    /// This call started the fetch.
    Started,
    /// An equivalent request started by the owner (a settings context id) is
    /// in flight or complete; this caller shares its download.
    Joined { owner: u64 },
}

/// What a frontend may present for a URL.
#[derive(Debug)]
pub enum Presentation {
    /// The document fetched these bytes.
    Image(Arc<FetchedImage>),
    /// The document's request failed; HTML renders the element as broken.
    Failed,
    /// The document has no request for this URL and will not make one (its
    /// page is no longer live, or the response was evicted): the frontend
    /// obtains presentation bytes itself.
    Unavailable,
}

struct Entry {
    /// Speculation owns no element, so presentation must still join the
    /// fetch and schedule natural size discovery when an element appears.
    speculative: bool,
    key: ImageRequestKey,
    fetch: SharedImageFetch,
    progress: Option<Progress>,
    owner: u64,
}

/// File API #partitioningOfBlobUrls. A live document can paint its
/// own responses and use a newly resolved entry in its own partition.
/// These weak links cannot keep a closed page or a selected file alive.
#[derive(Clone)]
pub(crate) struct BlobClient {
    pub(crate) store: std::sync::Weak<crate::blob_url_store::BlobUrlStore>,
    pub(crate) access: crate::blob_url_store::Access,
    pub(crate) images: std::sync::Weak<PageImages>,
}

impl BlobClient {
    pub(crate) fn permits(&self, document: crate::dom::NodeId, url: &str) -> bool {
        let images = self.images.upgrade();
        // The HTML list of available images is per document. A resource
        // already obtained for that document can outlive URL revocation.
        if images
            .as_ref()
            .is_some_and(|i| i.has_local_response(document, url))
        {
            return true;
        }
        let Some(entry) = self
            .store
            .upgrade()
            .and_then(|store| store.obtain(url, self.access.fetch_key(url)))
        else {
            return false;
        };
        if let Some(images) = images {
            // CSS and SVG may first request their bytes in the frontend.
            // Only authorize this particular live entry.
            images.allow_local_blob(url, &entry);
        }
        true
    }
}

/// The presentation worker has no current JS Realm. Never grant access
/// just because two environments share a store. Static callers can only
/// use a first-party entry of the page itself. A live embedded document
/// can hand off the exact object it obtained for its own environment.
pub(crate) fn presentation_blob(
    page: &Url,
    source: &str,
    blobs: Option<&crate::js::BlobMap>,
    images: Option<&PageImages>,
) -> Option<Arc<crate::blob_url_store::BlobUrlEntry>> {
    let store = blobs?;
    let entry = store.resolve(source)?;
    if let Some(images) = images {
        let handle = crate::render::ImageHandle::for_source(source);
        let inner = images.inner.lock().ok()?;
        if inner
            .local_blobs
            .get(&handle)
            .is_some_and(|weak| std::ptr::eq(weak.as_ptr(), Arc::as_ptr(&entry)))
        {
            return Some(entry);
        }
    }
    let origin = page.origin();
    (origin.is_tuple() && entry.storage_key == origin.ascii_serialization()).then_some(entry)
}

#[derive(Default)]
struct Inner {
    /// Local sources are decoded by presentation clients without
    /// contacting HTTP. Keep decisions by handle, never a second copy
    /// of a data URL payload.
    local_checks: HashSet<(crate::dom::NodeId, crate::render::ImageHandle)>,
    denied_local: HashSet<crate::render::ImageHandle>,
    local_blobs:
        HashMap<crate::render::ImageHandle, std::sync::Weak<crate::blob_url_store::BlobUrlEntry>>,
    local_grant_order: VecDeque<crate::render::ImageHandle>,
    entries: HashMap<String, Vec<Entry>>,
    waiters: HashMap<String, Vec<tokio::sync::oneshot::Sender<SharedImageFetch>>>,
    /// Completed responses in completion order, with their retained sizes.
    retained: VecDeque<(ImageRequestKey, usize)>,
    retained_bytes: usize,
    /// URLs the document announced it will request later (lazy images
    /// awaiting their resumption steps). Presentation waits only for these.
    expected: HashSet<String>,
    /// One wakeup source for schedulers with bounded fetch/decode slots.
    resumed: tokio::sync::watch::Sender<()>,
    closed: bool,
}

impl Inner {
    fn publish(&mut self, url: &str, fetch: &SharedImageFetch) {
        if self.expected.remove(url) {
            let _ = self.resumed.send(());
        }
        for waiter in self.waiters.remove(url).unwrap_or_default() {
            let _ = waiter.send(fetch.clone());
        }
    }

    fn retain(&mut self, key: ImageRequestKey, bytes: usize) {
        self.retained_bytes = self.retained_bytes.saturating_add(bytes);
        self.retained.push_back((key, bytes));
        while self.retained_bytes > RETAINED_BYTES && self.retained.len() > 1 {
            let Some((key, bytes)) = self.retained.pop_front() else {
                break;
            };
            self.retained_bytes = self.retained_bytes.saturating_sub(bytes);
            if let Some(entries) = self.entries.get_mut(&key.url) {
                entries.retain(|entry| entry.key != key);
                if entries.is_empty() {
                    self.entries.remove(&key.url);
                }
            }
        }
    }
}

/// Per-page image request store; see the module documentation.
pub struct PageImages {
    /// A standalone image document in the static renderer. Its resource
    /// belongs exclusively to this presentation, never a page cache.
    pub(crate) standalone: Option<Box<StandaloneImage>>,
    policy: Option<Arc<crate::http::ResourcePolicies>>,
    inner: Arc<Mutex<Inner>>,
    tasks: Arc<PageTaskScope>,
    origins: Mutex<HashMap<String, Arc<tokio::sync::Semaphore>>>,
}

#[derive(Debug)]
pub(crate) struct StandaloneImage {
    pub(crate) mime: String,
    pub(crate) image: Arc<FetchedImage>,
}

impl Default for PageImages {
    fn default() -> Self {
        Self::new(Default::default())
    }
}

impl std::fmt::Debug for PageImages {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let count = self.inner.lock().map_or(0, |inner| inner.entries.len());
        write!(f, "PageImages({count} URLs)")
    }
}

impl PageImages {
    pub(crate) fn for_static_page(policy: Arc<crate::http::ResourcePolicies>) -> Self {
        Self {
            policy: Some(policy),
            ..Self::default()
        }
    }

    pub(crate) fn presentation_policy(
        &self,
        url: &Url,
    ) -> Option<Arc<crate::http::script_policy::RequestPolicy>> {
        self.policy
            .as_ref()?
            .guard(url, crate::http::script_policy::Directive::Image, "")
    }

    /// A store whose fetches belong to the document's task scope: aborting the
    /// document (HTML #abort-a-document) aborts its image fetches too.
    pub(crate) fn new(tasks: Arc<PageTaskScope>) -> Self {
        Self {
            inner: Default::default(),
            policy: None,
            standalone: None,
            tasks,
            origins: Default::default(),
        }
    }

    fn origin_slots(&self, url: &Url) -> Arc<tokio::sync::Semaphore> {
        let origin = url.origin().ascii_serialization();
        let mut origins = self.origins.lock().unwrap();
        // An idle origin's semaphore (no queued or running fetch) is dropped.
        origins.retain(|_, slots| {
            Arc::strong_count(slots) > 1 || slots.available_permits() < FETCHES_PER_ORIGIN
        });
        origins
            .entry(origin)
            .or_insert_with(|| Arc::new(tokio::sync::Semaphore::new(FETCHES_PER_ORIGIN)))
            .clone()
    }

    /// Join an equivalent request or start this one. `owner` identifies the
    /// requesting settings context so a joiner from another document can tell
    /// that the download it shares was not its own.
    pub(crate) fn fetch(
        &self,
        handle: &tokio::runtime::Handle,
        key: ImageRequestKey,
        owner: u64,
        speculative: bool,
        request: Request,
        policy: ReferrerPolicy,
    ) -> (ImageFetch, ImageJoin) {
        let mut inner = self.inner.lock().unwrap();
        if let Some(entry) = inner
            .entries
            .get_mut(&key.url)
            .and_then(|entries| entries.iter_mut().find(|entry| entry.key == key))
        {
            entry.speculative &= speculative;
            return (
                ImageFetch {
                    response: entry.fetch.clone(),
                    progress: entry.progress.clone(),
                },
                ImageJoin::Joined { owner: entry.owner },
            );
        }
        if inner.closed {
            return (
                futures::future::ready(Err(ImageFailure::Cancelled))
                    .boxed()
                    .shared()
                    .into(),
                ImageJoin::Started,
            );
        }
        let (abort, registration) = futures::future::AbortHandle::new_pair();
        self.tasks.track_fetch(abort);
        let store = Arc::downgrade(&self.inner);
        let retained_key = key.clone();
        let slots = self.origin_slots(&request.url);
        let (sizes, progress) = tokio::sync::watch::channel(None);
        let fetch = futures::future::Abortable::new(
            async move {
                let _slot = slots.acquire_owned().await;
                let result = crate::http::fetch_image_with_timing(&request, policy, sizes)
                    .await
                    .map(|details| {
                        let response = details.response;
                        Arc::new(FetchedImage::new(
                            response.status,
                            Arc::from(response.body),
                            details.url_list,
                            response.timing,
                        ))
                    })
                    .map_err(|error| ImageFailure::Network(error.timing));
                if let Some(store) = store.upgrade()
                    && let Ok(mut store) = store.lock()
                {
                    // Late consumers of a completed request need only
                    // the result. Do not retain the progress channel
                    // alongside compressed images for the page lifetime.
                    if let Some(entry) =
                        store
                            .entries
                            .get_mut(&retained_key.url)
                            .and_then(|entries| {
                                entries.iter_mut().find(|entry| entry.key == retained_key)
                            })
                    {
                        entry.progress = None;
                    }
                    if let Ok(image) = &result {
                        store.retain(retained_key, image.body.len());
                    }
                }
                result
            },
            registration,
        )
        .map(|result| result.unwrap_or(Err(ImageFailure::Cancelled)))
        .boxed()
        .shared();
        inner.publish(&key.url, &fetch);
        let url = key.url.clone();
        inner.entries.entry(url).or_default().push(Entry {
            key,
            fetch: fetch.clone(),
            progress: Some(progress.clone()),
            owner,
            speculative,
        });
        drop(inner);
        // Drive the fetch now; presentation consumers and the page share it.
        self.tasks.spawn(handle, fetch.clone());
        (
            ImageFetch {
                response: fetch,
                progress: Some(progress),
            },
            ImageJoin::Started,
        )
    }

    pub(crate) fn standalone(mime: String, image: Arc<FetchedImage>) -> Arc<Self> {
        Arc::new(Self {
            standalone: Some(Box::new(StandaloneImage { mime, image })),
            ..Self::default()
        })
    }

    /// Publish an object/embed response or a loaded Blob image to presentation consumers.
    /// Replace stale bytes for a reload and charge the normal retention
    /// budget. No undecoded payload crosses into a script-visible response.
    pub(crate) fn embedded(&self, key: ImageRequestKey, owner: u64, image: Arc<FetchedImage>) {
        let mut inner = self.inner.lock().unwrap();
        if inner.closed {
            return;
        }
        let size = image.body.len();
        let fetch = futures::future::ready(Ok(image)).boxed().shared();
        // This response is already complete. Populate Shared's snapshot
        // immediately so peeking, idle detection and closing agree even
        // if presentation has not polled its copy yet.
        let _ = fetch.clone().now_or_never();
        inner.publish(&key.url, &fetch);
        let entries = inner.entries.entry(key.url.clone()).or_default();
        let replacement = entries.iter().position(|entry| entry.key == key);
        if let Some(index) = replacement {
            entries.remove(index);
        }
        entries.insert(
            0,
            Entry {
                progress: None,
                key: key.clone(),
                fetch,
                owner,
                speculative: false,
            },
        );
        if replacement.is_some() {
            let mut removed = 0usize;
            inner.retained.retain(|(old, bytes)| {
                if old == &key {
                    removed = removed.saturating_add(*bytes);
                    false
                } else {
                    true
                }
            });
            inner.retained_bytes = inner.retained_bytes.saturating_sub(removed);
        }
        inner.retain(key, size);
    }

    /// Register an equivalent response obtained elsewhere for the document
    /// (HTML #consume-a-preloaded-resource), unless one is already present.
    pub(crate) fn adopt(
        &self,
        key: ImageRequestKey,
        owner: u64,
        speculative: bool,
        response: impl std::future::Future<Output = ImageOutcome> + Send + 'static,
    ) -> (SharedImageFetch, ImageJoin) {
        let mut inner = self.inner.lock().unwrap();
        if let Some(entry) = inner
            .entries
            .get_mut(&key.url)
            .and_then(|entries| entries.iter_mut().find(|entry| entry.key == key))
        {
            entry.speculative &= speculative;
            return (
                entry.fetch.clone(),
                ImageJoin::Joined { owner: entry.owner },
            );
        }
        let fetch = response.boxed().shared();
        inner.publish(&key.url, &fetch);
        let url = key.url.clone();
        inner.entries.entry(url).or_default().push(Entry {
            progress: None,
            key,
            fetch: fetch.clone(),
            owner,
            speculative,
        });
        (fetch, ImageJoin::Started)
    }

    /// Record a request that failed a precondition before fetching (Fetch
    /// #main-fetch's blocked requests), so presentation consumers waiting for
    /// the document's request observe the failure instead of waiting forever.
    pub(crate) fn refuse(&self, key: ImageRequestKey, owner: u64) {
        let mut inner = self.inner.lock().unwrap();
        if inner.closed
            || inner
                .entries
                .get(&key.url)
                .is_some_and(|entries| entries.iter().any(|entry| entry.key == key))
        {
            return;
        }
        let fetch = futures::future::ready(Err(ImageFailure::Refused))
            .boxed()
            .shared();
        inner.publish(&key.url, &fetch);
        let url = key.url.clone();
        inner.entries.entry(url).or_default().push(Entry {
            progress: None,
            key,
            fetch,
            owner,
            speculative: false,
        });
    }

    /// HTML #lazy-loading-attributes: the document will request `url` when the
    /// element's lazy load resumption steps run; presentation waits for it.
    pub(crate) fn expect(&self, url: &str) {
        let mut inner = self.inner.lock().unwrap();
        if !inner.closed && !inner.entries.contains_key(url) {
            inner.expected.insert(url.to_owned());
        }
    }

    /// HTML #updating-the-image-data. A lazy image awaiting intersection
    /// has no fetch to join yet. A presentation scheduler can leave it
    /// out of its active jobs and recheck the viewport when any deferred
    /// request starts or the document closes. Check and subscribe under
    /// the same lock so a resumption cannot race the subscription.
    pub fn deferred_presentation(&self, url: &str) -> Option<impl Future<Output = ()> + use<>> {
        let inner = self.inner.lock().unwrap();
        inner.expected.contains(url).then(|| {
            let mut signal = inner.resumed.subscribe();
            async move {
                let _ = signal.changed().await;
            }
        })
    }

    /// A CSS image can be rediscovered on every render. Report a local
    /// policy violation only once per document and URL.
    pub(crate) fn begin_local_check(&self, document: crate::dom::NodeId, url: &str) -> bool {
        let handle = crate::render::ImageHandle::for_source(url);
        self.inner
            .lock()
            .unwrap()
            .local_checks
            .insert((document, handle))
    }

    fn allow_local_blob(&self, url: &str, entry: &Arc<crate::blob_url_store::BlobUrlEntry>) {
        let handle = crate::render::ImageHandle::for_source(url);
        let mut inner = self.inner.lock().unwrap();
        if inner.closed {
            return;
        }
        // Bound both the space and the work per reference on long
        // galleries. Rediscovery replaces one weak grant in place.
        if let Some(grant) = inner.local_blobs.get_mut(&handle) {
            if !std::ptr::eq(grant.as_ptr(), Arc::as_ptr(entry)) {
                *grant = Arc::downgrade(entry);
            }
            return;
        }
        if inner.local_grant_order.len() >= LOCAL_GRANTS
            && let Some(old) = inner.local_grant_order.pop_front()
        {
            inner.local_blobs.remove(&old);
        }
        inner.local_grant_order.push_back(handle);
        inner.local_blobs.insert(handle, Arc::downgrade(entry));
    }

    fn has_local_response(&self, document: crate::dom::NodeId, url: &str) -> bool {
        let inner = self.inner.lock().unwrap();
        inner.entries.get(url).is_some_and(|entries| {
            entries.iter().any(|entry| {
                entry.key.document == document && matches!(entry.fetch.peek(), Some(Ok(_)))
            })
        })
    }

    pub(crate) fn refuse_local(&self, url: &str) {
        let handle = crate::render::ImageHandle::for_source(url);
        self.inner.lock().unwrap().denied_local.insert(handle);
    }

    pub(crate) fn local_refused(&self, url: &str) -> bool {
        if !url.starts_with("data:") && !url.starts_with("blob:") {
            return false;
        }
        if let Some(policy) = &self.policy {
            return !policy.permits_local_image(url);
        }
        let inner = self.inner.lock().unwrap();
        !inner.denied_local.is_empty()
            && inner
                .denied_local
                .contains(&crate::render::ImageHandle::for_source(url))
    }

    /// An existing real request reports natural size and paint changes
    /// to the node document. Marked image consumers require a specific
    /// CORS mode (CSS Masking 1 #priv-sec).
    pub(crate) fn has_consumer(
        &self,
        document: crate::dom::NodeId,
        url: &str,
        required: Option<CredentialsMode>,
    ) -> bool {
        self.inner.lock().is_ok_and(|inner| {
            inner.entries.get(url).is_some_and(|entries| {
                entries.iter().any(|entry| {
                    !entry.speculative
                        && entry.key.document == document
                        && required.is_none_or(|mode| entry.key.cors == Some(mode))
                })
            })
        })
    }

    /// [`Self::presentation`] for a consumer that must use a CORS request
    /// with `credentials` (CSS Masking 1 #priv-sec, an feImage with a
    /// `crossorigin` attribute): only the document's CORS request of that
    /// mode serves it, whose failure (a failed CORS check included) is a
    /// network error.
    pub(crate) async fn presentation_cors(
        &self,
        url: &str,
        credentials: CredentialsMode,
    ) -> Presentation {
        let fetches = {
            let Ok(inner) = self.inner.lock() else {
                return Presentation::Unavailable;
            };
            inner
                .entries
                .get(url)
                .map(|entries| {
                    entries
                        .iter()
                        .filter(|entry| entry.key.cors == Some(credentials))
                        .map(|entry| entry.fetch.clone())
                        .collect::<Vec<_>>()
                })
                .unwrap_or_default()
        };
        if fetches.is_empty() {
            return Presentation::Unavailable;
        }
        let mut cancelled = true;
        for fetch in fetches {
            match fetch.await {
                Ok(image) => return Presentation::Image(image),
                Err(ImageFailure::Cancelled) => {}
                Err(_) => cancelled = false,
            }
        }
        if cancelled {
            Presentation::Unavailable
        } else {
            Presentation::Failed
        }
    }

    /// The document's response for `url`. The document requests every image
    /// its rendering needs before publishing that rendering, so an unknown URL
    /// is one the document will not request: the frontend fetches it itself.
    /// A lazy image announced by `expect` is awaited until it resumes. A
    /// successful variant wins over a failed one.
    pub async fn presentation(&self, url: &str) -> Presentation {
        if let Some(document) = &self.standalone
            && document
                .image
                .url_list
                .last()
                .is_some_and(|u| u.as_str() == url)
        {
            return Presentation::Image(document.image.clone());
        }
        let fetches = {
            let mut inner = self.inner.lock().unwrap();
            if let Some(entries) = inner.entries.get(url) {
                Ok(entries
                    .iter()
                    .map(|entry| entry.fetch.clone())
                    .collect::<Vec<_>>())
            } else if inner.closed || !inner.expected.contains(url) {
                return Presentation::Unavailable;
            } else {
                let (sender, receiver) = tokio::sync::oneshot::channel();
                inner
                    .waiters
                    .entry(url.to_owned())
                    .or_default()
                    .push(sender);
                Err(receiver)
            }
        };
        let fetches = match fetches {
            Ok(fetches) => fetches,
            Err(receiver) => match receiver.await {
                Ok(fetch) => vec![fetch],
                Err(_) => return Presentation::Unavailable,
            },
        };
        let mut cancelled = true;
        for fetch in fetches {
            match fetch.await {
                Ok(image) => return Presentation::Image(image),
                Err(ImageFailure::Cancelled) => {}
                Err(_) => cancelled = false,
            }
        }
        if cancelled {
            Presentation::Unavailable
        } else {
            Presentation::Failed
        }
    }

    /// A completed document response, without polling I/O or retaining a new
    /// request. Paint timing must not turn a missing image into loaded content.
    pub(crate) fn ready_for_paint_timing(&self, url: &str) -> Option<Arc<FetchedImage>> {
        let inner = self.inner.lock().unwrap();
        inner.entries.get(url)?.iter().find_map(|entry| {
            entry
                .fetch
                .peek()
                .and_then(|outcome| outcome.as_ref().ok())
                .cloned()
        })
    }

    /// The document no longer makes requests. Waiting consumers fetch for
    /// themselves; completed responses remain available to the frozen
    /// presentation until the store itself is dropped with its page.
    /// Forget the requests still in flight (their fetches are being
    /// cancelled by the user agent's "stop loading"); completed responses stay
    /// shared. Returns whether any request was unfinished.
    /// Whether any image request is still being fetched.
    pub(crate) fn has_unfinished(&self) -> bool {
        self.inner
            .lock()
            .unwrap()
            .entries
            .values()
            .flatten()
            .any(|entry| entry.fetch.peek().is_none())
    }

    pub(crate) fn forget_unfinished(&self) -> bool {
        let mut inner = self.inner.lock().unwrap();
        let mut forgot = false;
        inner.entries.retain(|_, entries| {
            entries.retain(|entry| {
                let done = entry.fetch.peek().is_some();
                forgot |= !done;
                done
            });
            !entries.is_empty()
        });
        forgot
    }

    pub(crate) fn close(&self) {
        let mut inner = self.inner.lock().unwrap();
        inner.closed = true;
        inner.waiters.clear();
        inner.expected.clear();
        let _ = inner.resumed.send(());
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn blob_image_presentation_grants_are_bounded_weak_and_tied_to_the_exact_entry() {
        let blobs = crate::js::BlobMap::default();
        let images = PageImages::default();
        let url = "blob:https://images.example/temporary";
        let page = Url::parse("https://reader.example/").unwrap();
        blobs.add_bytes(url, vec![1], "image/png");
        let entry = blobs.resolve(url).unwrap();
        let weak = Arc::downgrade(&entry);
        let grant = |source: &str| presentation_blob(&page, source, Some(&blobs), Some(&images));
        images.allow_local_blob(url, &entry);
        for i in 1..=LOCAL_GRANTS {
            let source = format!("{url}#{i}");
            images.allow_local_blob(&source, &entry);
            images.allow_local_blob(&source, &entry);
            assert!(grant(&source).is_some());
        }
        assert!(grant(url).is_none());
        assert_eq!(images.inner.lock().unwrap().local_blobs.len(), LOCAL_GRANTS);
        images.allow_local_blob(url, &entry);
        assert!(grant(url).is_some());
        blobs.revoke(url, &entry.storage_key);
        drop(entry);
        assert!(weak.upgrade().is_none());
        blobs.add_bytes(url, vec![2], "image/png");
        assert!(grant(url).is_none());
    }

    fn key(url: &str, cors: Option<CredentialsMode>) -> ImageRequestKey {
        let url = Url::parse(url).unwrap();
        ImageRequestKey {
            document: 0,
            url: url.to_string(),
            cors,
            origin: url.origin(),
            cookie_restricted: false,
        }
    }

    #[tokio::test]
    async fn image_request_joiner_checks_the_entire_redirect_path() {
        use crate::http::{
            embedding::ContentPolicy,
            script_policy::{Directive, RequestPolicy},
        };
        let url = Url::parse("https://example.org/image").unwrap();
        let guard = Arc::new(
            RequestPolicy::resource(
                url.origin(),
                &[ContentPolicy::meta("img-src 'self'").unwrap()],
                Directive::Image,
                "",
                url.as_str(),
                None,
            )
            .unwrap(),
        );
        let image = Arc::new(FetchedImage::new(
            200,
            Arc::from(crate::img::red_png()),
            vec![
                url.clone(),
                Url::parse("https://elsewhere.example/redirect").unwrap(),
                url.clone(),
            ],
            None,
        ));
        let response: SharedImageFetch = futures::future::ready(Ok(image)).boxed().shared();
        let join = ImageJoin::Joined { owner: 0 };
        let fetch = ImageFetch::from(response.clone()).for_consumer(join, Some(guard));
        assert!(matches!(fetch.await, Err(ImageFailure::Refused)));
        // The older consumer remains entitled to its original response.
        assert!(response.await.is_ok());
    }

    #[tokio::test]
    async fn presentation_rechecks_deferred_images_on_resumption_or_close() {
        let images = PageImages::default();
        let first = "https://a.test/first.png";
        let second = "https://a.test/second.png";
        assert!(images.deferred_presentation(first).is_none());
        images.expect(first);
        images.expect(second);
        let wake = images.deferred_presentation(first).unwrap();
        // Publication can precede the scheduler's first poll. A single
        // notification covers the whole queue, including failures.
        images.refuse(key(second, None), 0);
        assert!(wake.now_or_never().is_some());
        assert!(images.deferred_presentation(second).is_none());
        assert!(
            images
                .deferred_presentation(first)
                .unwrap()
                .now_or_never()
                .is_none()
        );
        let wake = images.deferred_presentation(first).unwrap();
        images.close();
        assert!(wake.now_or_never().is_some());
        assert!(images.deferred_presentation(first).is_none());
    }

    #[tokio::test]
    async fn presentation_waits_for_the_document_request_and_close_releases_it() {
        let images = Arc::new(PageImages::default());
        assert!(matches!(
            images.presentation("https://a.test/unknown.png").await,
            Presentation::Unavailable
        ));
        images.expect("https://a.test/late.png");
        images.expect("https://a.test/never.png");
        let waiting = {
            let images = images.clone();
            tokio::spawn(async move { images.presentation("https://a.test/late.png").await })
        };
        tokio::task::yield_now().await;
        assert!(!waiting.is_finished());
        images.refuse(key("https://a.test/late.png", None), 0);
        assert!(matches!(waiting.await.unwrap(), Presentation::Failed));
        let pending = {
            let images = images.clone();
            tokio::spawn(async move { images.presentation("https://a.test/never.png").await })
        };
        tokio::task::yield_now().await;
        images.close();
        assert!(matches!(pending.await.unwrap(), Presentation::Unavailable));
        assert!(matches!(
            images.presentation("https://a.test/other.png").await,
            Presentation::Unavailable
        ));
    }

    #[tokio::test]
    async fn aborting_the_document_cancels_its_image_fetches() {
        // HTML #abort-a-document: the page's task scope aborts in-flight image
        // fetches; a presentation consumer then fetches for itself.
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = Url::parse(&format!(
            "http://{}/hang.png",
            listener.local_addr().unwrap()
        ))
        .unwrap();
        let held = tokio::spawn(async move {
            let (socket, _) = listener.accept().await.unwrap();
            tokio::time::sleep(std::time::Duration::from_secs(30)).await;
            drop(socket);
        });
        let scope = Arc::new(PageTaskScope::default());
        let images = Arc::new(PageImages::new(scope.clone()));
        let (fetch, join) = images.fetch(
            &tokio::runtime::Handle::current(),
            key(url.as_str(), None),
            0,
            false,
            Request::get(url.clone()),
            ReferrerPolicy::default(),
        );
        assert_eq!(join, ImageJoin::Started);
        let presented = {
            let images = images.clone();
            let url = url.to_string();
            tokio::spawn(async move { images.presentation(&url).await })
        };
        tokio::time::sleep(std::time::Duration::from_millis(50)).await;
        scope.cancel();
        images.close();
        assert!(matches!(fetch.await, Err(ImageFailure::Cancelled)));
        assert!(matches!(
            presented.await.unwrap(),
            Presentation::Unavailable
        ));
        held.abort();
    }

    #[tokio::test]
    async fn speculative_images_wait_for_a_real_consumer_and_do_not_cross_documents() {
        let images = PageImages::default();
        let url = "https://a.test/once.png";
        let first = key(url, None);
        let second = ImageRequestKey {
            document: 17,
            ..first.clone()
        };
        let failed = || async { Err(ImageFailure::Refused) };
        let (fetch, join) = images.adopt(first.clone(), 0, true, failed());
        assert_eq!(join, ImageJoin::Started);
        assert!(fetch.await.is_err());
        assert!(!images.has_consumer(0, url, None));
        let (_, join) = images.adopt(first.clone(), 0, false, failed());
        assert_eq!(join, ImageJoin::Joined { owner: 0 });
        assert!(images.has_consumer(0, url, None));
        assert!(!images.has_consumer(0, url, Some(CredentialsMode::SameOrigin)));
        // Even a new Document reusing the initial Window gets its own list.
        assert!(!images.has_consumer(17, url, None));
        let (_, join) = images.adopt(second, 0, false, failed());
        assert_eq!(join, ImageJoin::Started);
        assert!(images.has_consumer(17, url, None));
        let (_, join) = images.adopt(first, 0, true, failed());
        assert_eq!(join, ImageJoin::Joined { owner: 0 });
        assert!(images.has_consumer(0, url, None));
    }

    #[test]
    fn requests_with_different_cors_modes_are_distinct() {
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();
        let images = PageImages::default();
        let url = "http://127.0.0.1:9/x.png";
        let request = || Request::get(Url::parse(url).unwrap());
        let (_, first) = images.fetch(
            runtime.handle(),
            key(url, None),
            0,
            false,
            request(),
            ReferrerPolicy::default(),
        );
        let (_, again) = images.fetch(
            runtime.handle(),
            key(url, None),
            3,
            false,
            request(),
            ReferrerPolicy::default(),
        );
        let (_, cors) = images.fetch(
            runtime.handle(),
            key(url, Some(CredentialsMode::SameOrigin)),
            0,
            false,
            request(),
            ReferrerPolicy::default(),
        );
        assert_eq!(first, ImageJoin::Started);
        assert_eq!(again, ImageJoin::Joined { owner: 0 });
        assert_eq!(cors, ImageJoin::Started);
        images.tasks.cancel();
    }
}
