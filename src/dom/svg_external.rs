//! External SVG 2 use-element documents and CSS references: Filter Effects 1
//! `filter: url(doc.svg#f)` (#FilterProperty, #origin-restrictions), CSS
//! Masking 1 `clip-path: url(doc.svg#c)` and `mask-image: url(doc.svg#m)`
//! (#the-clip-path, #the-mask-image, #priv-sec), and the HTML canvas
//! `filter` (#dom-context-2d-filter).
//!
//! SVG 2 #UseElement and #processingURL-fetch (83c016c9) require
//! same-origin URLs for use references. CSS fetches (CSS Values 4
//! #fetch-a-style-resource, 5e83e63e) use a different mode and cache key.
//!
//! A CSS resource is fetched by the referencing element's document with a CORS
//! request in "Anonymous" mode (credentials same-origin, destination
//! "image"), once per (document origin, URL, cookie restriction). A network
//! error, including a failed CORS check, makes the reference behave as if
//! `none` had been specified. Until the document has loaded the reference
//! does not resolve: a filter list or clip-path applies nothing, a mask layer
//! is transparent black, and a canvas draws with no filtering.
//!
//! Fetched text lives in a bounded store owned by the page. The original
//! response and its static relayouts share it. Each layout thread parses a
//! document into its own arena once (an arena never crosses threads).
//! `file:` documents are never fetched: file documents have opaque origins,
//! and CORS-dependent resources need HTTP(S). `data:` documents need no
//! fetch (Fetch #main-fetch gives them a basic response).

use std::collections::{HashMap, VecDeque};
use std::rc::Rc;
use std::sync::{Arc, Mutex, OnceLock};

use rustc_hash::FxHashMap;

use super::{Dom, NodeId};

/// Documents kept at once; the oldest is dropped beyond this.
const MAX_DOCUMENTS: usize = 16;
/// A larger document is treated as unusable.
const MAX_DOCUMENT_BYTES: usize = 4 * 1024 * 1024;
/// Text kept across all documents.
const MAX_TOTAL_BYTES: usize = 16 * 1024 * 1024;
/// Parsed documents each layout thread keeps.
const MAX_PARSED: usize = 8;

/// One document of the store: the referencing document's origin (as layout
/// saw it), the document's URL without fragment, and whether the
/// referencing element's cookies are restricted (a cross-site frame).
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub(crate) struct ExternalSvgKey {
    /// SVG 2 #UseElement is restricted to same-origin resources.
    /// CSS references use anonymous CORS and cannot authorize a use.
    pub(crate) use_element: bool,
    pub(crate) document: NodeId,
    pub(crate) partition: String,
    pub(crate) url: String,
    pub(crate) restricted: bool,
}

/// A document layout needs and nothing has obtained yet, for the page
/// actor to fetch on behalf of `node`'s document.
#[derive(Clone, Debug)]
pub(crate) struct ExternalSvgRequest {
    pub(crate) resources: SvgResources,
    /// A denied or already resolved reference needs policy processing,
    /// but must not become a download.
    pub(crate) check_only: bool,
    pub(crate) redirects: Arc<[url::Url]>,
    pub(crate) sheet: Option<(url::Url, Option<crate::referrer_policy::ReferrerPolicy>)>,
    pub(crate) key: ExternalSvgKey,
    pub(crate) url: url::Url,
    pub(crate) node: NodeId,
}

/// Requests in order, and every key ever requested by the arena.
#[derive(Default)]
pub(super) struct Requests {
    resources: SvgResources,
    scanned_uses: Option<(u64, url::Url)>,
    pending: Vec<ExternalSvgRequest>,
    requested: FxHashMap<ExternalSvgKey, usize>,
}

impl Requests {
    /// Retained payload bytes, and whether a hash table's allocation
    /// details are opaque.
    pub(super) fn retained_memory(&self) -> (usize, bool) {
        let bytes = self.pending.capacity() * std::mem::size_of::<ExternalSvgRequest>()
            + self.requested.capacity() * std::mem::size_of::<(ExternalSvgKey, usize)>()
            + self
                .requested
                .keys()
                .map(|key| key.partition.capacity() + key.url.capacity())
                .sum::<usize>()
            + self
                .pending
                .iter()
                .map(|request| request.url.as_str().len())
                .sum::<usize>();
        (bytes, self.requested.capacity() != 0)
    }
}

#[derive(Clone)]
enum Stored {
    Loaded {
        generation: u64,
        redirects: Arc<[url::Url]>,
        text: Arc<str>,
        xml: bool,
    },
    /// A response that is not a document (an image, say).
    NotDocument,
    Failed,
}

/// What a request obtained.
pub(crate) enum ExternalSvgOutcome {
    /// The decoded text, and whether it is XML.
    Document(String, bool),
    NotDocument,
    /// A network error, or an unusable document.
    Failed,
}

impl ExternalSvgOutcome {
    /// The outcome of a response with this `Content-Type` and body, or of a
    /// network error (`None`). A response whose status is not an ok status
    /// is a network error for a resource document.
    pub(crate) fn of_response(response: Option<(&str, &[u8])>) -> Self {
        let Some((content_type, body)) = response else {
            return Self::Failed;
        };
        match decode_external_svg_document(content_type, body) {
            Some((text, xml)) => Self::Document(text, xml),
            None if body.len() > MAX_DOCUMENT_BYTES => Self::Failed,
            None => Self::NotDocument,
        }
    }
}

#[derive(Default)]
struct Store {
    entries: HashMap<ExternalSvgKey, Stored>,
    order: VecDeque<ExternalSvgKey>,
    bytes: usize,
}

/// A rendering can outlive the DOM (including a resize of a scriptless
/// document). Share just its bounded, immutable resources, never a thread's
/// parsed arena. Pages without references allocate no hash tables.
#[derive(Clone, Default)]
pub(crate) struct SvgResources {
    documents: Arc<OnceLock<DocumentStore>>,
}
#[derive(Default)]
struct DocumentStore {
    entries: Mutex<Store>,
    revision: std::sync::atomic::AtomicU64,
}
impl std::fmt::Debug for SvgResources {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("SvgResources").finish_non_exhaustive()
    }
}
static NEXT_GENERATION: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(1);

/// The text of a fetched response as a document: an XML MIME type is
/// parsed as XML (an SVG document), `text/html` as HTML. Other types and
/// oversized bodies are unusable (`None`).
fn decode_external_svg_document(content_type: &str, body: &[u8]) -> Option<(String, bool)> {
    if body.len() > MAX_DOCUMENT_BYTES {
        return None;
    }
    let essence = content_type
        .split(';')
        .next()
        .unwrap_or("")
        .trim()
        .to_ascii_lowercase();
    if essence == "text/xml" || essence == "application/xml" || essence.ends_with("+xml") {
        Some((
            crate::document_encoding::decode_xml(body, content_type).text,
            true,
        ))
    } else if essence == "text/html" {
        let decoded = crate::document_encoding::decode_html(
            body,
            crate::document_encoding::SniffContext {
                content_type,
                container: None,
                local_file: false,
            },
        );
        Some((decoded.text, false))
    } else {
        None
    }
}

impl Store {
    fn insert(
        &mut self,
        key: &ExternalSvgKey,
        outcome: ExternalSvgOutcome,
        redirects: Arc<[url::Url]>,
    ) {
        let stored = match outcome {
            ExternalSvgOutcome::Document(text, xml) if text.len() <= MAX_DOCUMENT_BYTES => {
                Stored::Loaded {
                    // Thread-local parsed entries from different pages
                    // must never have equal generation keys.
                    generation: NEXT_GENERATION.fetch_add(1, std::sync::atomic::Ordering::Relaxed),
                    redirects,
                    text: text.into(),
                    xml,
                }
            }
            ExternalSvgOutcome::NotDocument => Stored::NotDocument,
            _ => Stored::Failed,
        };
        let size = |stored: &Stored| match stored {
            Stored::Loaded { text, .. } => text.len(),
            Stored::NotDocument | Stored::Failed => 0,
        };
        if let Some(old) = self.entries.remove(key) {
            self.bytes -= size(&old);
            self.order.retain(|entry| entry != key);
        }
        self.bytes += size(&stored);
        self.entries.insert(key.clone(), stored);
        self.order.push_back(key.clone());
        while self.order.len() > MAX_DOCUMENTS || self.bytes > MAX_TOTAL_BYTES {
            let Some(oldest) = self.order.pop_front() else {
                break;
            };
            if let Some(old) = self.entries.remove(&oldest) {
                self.bytes -= size(&old);
            }
        }
    }
}

impl SvgResources {
    pub(crate) fn record(
        &self,
        key: &ExternalSvgKey,
        outcome: ExternalSvgOutcome,
        redirects: Arc<[url::Url]>,
    ) {
        let documents = self.documents.get_or_init(Default::default);
        documents
            .entries
            .lock()
            .unwrap()
            .insert(key, outcome, redirects);
        documents
            .revision
            .fetch_add(1, std::sync::atomic::Ordering::Release);
    }

    fn revision(&self) -> u64 {
        self.documents.get().map_or(0, |store| {
            store.revision.load(std::sync::atomic::Ordering::Acquire)
        })
    }
    fn lookup(&self, key: &ExternalSvgKey) -> Option<Stored> {
        self.documents
            .get()?
            .entries
            .lock()
            .unwrap()
            .entries
            .get(key)
            .cloned()
    }
}
impl ExternalSvgRequest {
    pub(crate) fn fetch_request(&self, client: &url::Url) -> crate::http::Request {
        use crate::http::{CredentialsMode, FetchPolicy, Request, RequestMode};
        let mut request = Request::subresource(
            self.url.clone(),
            client,
            "image",
            (!self.key.use_element).then_some(CredentialsMode::SameOrigin),
        );
        // SVG 2 #processingURL-fetch uses a no-CORS image request. The
        // additional #UseElement restriction must apply to each redirect,
        // even if a subsequent hop could bring it back to this origin.
        if self.key.use_element {
            request.fetch_policy = Some(FetchPolicy {
                origin: client.clone(),
                mode: RequestMode::SameOrigin,
                credentials: CredentialsMode::SameOrigin,
            });
        }
        let mut cookies = crate::http::CookieContext::subresource(client);
        cookies.cross_site_ancestor |= self.key.restricted;
        request.cookie_context = Some(cookies);
        request
    }

    /// Consume a document fetch with its own mode, redirect checks,
    /// credentials and service-worker client. Reuse only the resulting
    /// page-scoped entry, never a no-CORS raster or a preload for a
    /// different document.
    pub(crate) async fn fetch(
        self,
        request: crate::http::Request,
        policy: crate::referrer_policy::ReferrerPolicy,
    ) {
        let response = crate::http::fetch_with_timing(&request, policy)
            .await
            .ok()
            .filter(|details| {
                (200..300).contains(&details.response.status)
                    && (!self.key.use_element
                        || details
                            .url_list
                            .iter()
                            .all(|url| url.origin() == self.url.origin()))
                    && request
                        .web
                        .request_policy
                        .as_ref()
                        .is_none_or(|guard| guard.permits_url_list(&details.url_list))
            });
        self.complete(
            ExternalSvgOutcome::of_response(response.as_ref().map(|details| {
                (
                    details.response.content_type.as_str(),
                    &details.response.body[..],
                )
            })),
            response
                .as_ref()
                .map_or(&[][..], |details| details.url_list.as_slice()),
        );
    }

    pub(crate) fn known(&self) -> bool {
        self.resources.lookup(&self.key).is_some()
    }
    pub(crate) fn complete(&self, outcome: ExternalSvgOutcome, urls: &[url::Url]) {
        self.resources.record(&self.key, outcome, urls.into());
    }
}

/// Only requested symbols are serialized. Nested elements can make
/// storing markup for every id quadratic in the sheet's length.
#[derive(Default)]
struct Symbols {
    markup: FxHashMap<NodeId, String>,
    bytes: usize,
}

/// A parsed external document.
pub(crate) struct ExternalSvgDocument {
    ids: std::cell::OnceCell<FxHashMap<String, NodeId>>,
    symbols: std::cell::RefCell<Symbols>,
    pub(crate) dom: Dom,
    /// The document's URL (its resources resolve against it).
    pub(crate) url: url::Url,
}

impl ExternalSvgDocument {
    /// The element a URL fragment names: the first element in tree order
    /// with that ID (SVG 2 #URLReference; the fragment percent-decoded).
    pub(crate) fn target(&self, fragment: &str) -> Option<NodeId> {
        // The external document is immutable. Build the ID index
        // once, retaining the first occurrence in tree order.
        let ids = self.ids.get_or_init(|| {
            let mut ids = FxHashMap::default();
            for node in self.dom.descendants(self.dom.document()) {
                if let Some(id) = self.dom.attr(node, "id").filter(|id| !id.is_empty()) {
                    ids.entry(id.to_owned()).or_insert(node);
                }
            }
            ids
        });
        if fragment.contains('%') {
            ids.get(&super::svg_resources::percent_encoding_decode(fragment))
                .copied()
        } else {
            ids.get(fragment).copied()
        }
    }

    fn symbol(&self, target: NodeId) -> String {
        if let Some(markup) = self.symbols.borrow().markup.get(&target) {
            return markup.clone();
        }
        let markup = self.dom.serialize_baked_markup(target);
        let mut symbols = self.symbols.borrow_mut();
        if symbols.markup.len() < 512
            && symbols.bytes.saturating_add(markup.len()) <= 2 * 1024 * 1024
        {
            symbols.bytes += markup.len();
            symbols.markup.insert(target, markup.clone());
        }
        markup
    }
}

/// What a reference to an external document finds.
pub(crate) enum ExternalSvg {
    /// Not loaded yet; the arena requested it.
    Pending,
    /// The fetch failed, or the document is unusable.
    Failed,
    /// The resource is not a document (a `mask-image` URL is then an image).
    NotDocument,
    Loaded(Rc<ExternalSvgDocument>),
}

/// Identity of a parsed document on this thread.
#[derive(Clone, PartialEq, Eq)]
enum ParsedKey {
    Stored(u64),
    Data(Rc<str>),
}

thread_local! {
    static PARSED: std::cell::RefCell<VecDeque<(ParsedKey, Rc<ExternalSvgDocument>)>> =
        const { std::cell::RefCell::new(VecDeque::new()) };
}

fn parsed(
    key: ParsedKey,
    url: &url::Url,
    text: impl FnOnce() -> ExternalSvgOutcome,
) -> ExternalSvg {
    if let Some(document) = PARSED.with_borrow(|parsed| {
        parsed
            .iter()
            .find(|(candidate, _)| *candidate == key)
            .map(|(_, document)| document.clone())
    }) {
        return ExternalSvg::Loaded(document);
    }
    let (text, xml) = match text() {
        ExternalSvgOutcome::Document(text, xml) => (text, xml),
        ExternalSvgOutcome::NotDocument => return ExternalSvg::NotDocument,
        ExternalSvgOutcome::Failed => return ExternalSvg::Failed,
    };
    let dom = if xml {
        Dom::parse_xml_page(&text, "image/svg+xml")
    } else {
        Dom::parse_document(&text)
    };
    let document = Rc::new(ExternalSvgDocument {
        ids: Default::default(),
        symbols: Default::default(),
        dom,
        url: url.clone(),
    });
    PARSED.with_borrow_mut(|parsed| {
        if parsed.len() >= MAX_PARSED {
            parsed.pop_front();
        }
        parsed.push_back((key, document.clone()));
    });
    ExternalSvg::Loaded(document)
}

impl Dom {
    /// The network cache is page-local. Only explicit offline replay
    /// registrations can affect every arena.
    pub(crate) fn svg_resource_revision(&self) -> u64 {
        super::svg_sprite_revision()
            .wrapping_add(self.svg_resource_requests.borrow().resources.revision())
    }

    pub(crate) fn svg_resources(&self) -> SvgResources {
        self.svg_resource_requests.borrow().resources.clone()
    }
    pub(crate) fn use_svg_resources(&mut self, resources: SvgResources) {
        self.svg_resource_requests.get_mut().resources = resources;
    }

    /// A fresh arena representing the same static page gets the same
    /// top-level key. Child documents have distinct identities.
    pub(super) fn svg_document_id(&self, node: NodeId) -> NodeId {
        self.owner_document(node)
            .filter(|&d| d != self.document())
            .unwrap_or(0)
    }
    pub(crate) fn resource_document_url<'a>(
        &'a self,
        node: NodeId,
        fallback: &'a url::Url,
    ) -> &'a url::Url {
        let document = self.owner_document(node).unwrap_or_else(|| self.document());
        self.properties
            .document_bases
            .get(&document)
            .unwrap_or(fallback)
    }

    /// CSS Values 4 #fetch-a-style-resource. The winning declaration
    /// supplies the URL base even after variable substitution. Only
    /// an external sheet supplies its own location/referrer policy.
    pub(crate) fn svg_sheet_base(&self, node: NodeId, property: &str) -> Option<Arc<url::Url>> {
        let cascade = super::ComputeView(self).cascaded_maps(node);
        cascade
            .declaration_bases
            .get(&(None, property.to_owned()))
            .cloned()
    }

    fn queue_svg_reference(
        &self,
        node: NodeId,
        key: &ExternalSvgKey,
        url: &url::Url,
        check_only: bool,
        redirects: &[url::Url],
        sheet_base: Option<&url::Url>,
    ) {
        let mut requests = self.svg_resource_requests.borrow_mut();
        // New meta-delivered policies are appended. Check later
        // references to a retained document against the new list once.
        let count = self.content_policies(node).len();
        if requests.requested.len() < 4096 && requests.requested.get(key) != Some(&count) {
            requests.requested.insert(key.clone(), count);
            let resources = requests.resources.clone();
            requests.pending.push(ExternalSvgRequest {
                resources,
                key: key.clone(),
                url: url.clone(),
                node,
                check_only,
                redirects: redirects.into(),
                sheet: sheet_base
                    .and_then(|base| self.stylesheet_referrer(self.owner_document(node)?, base)),
            });
        }
    }

    /// The external document a CSS `url()` reference from `node` names
    /// (`url`, absolute; its fragment is ignored here). `document_url` is
    /// the URL of `node`'s document as layout knows it: its origin keys the
    /// fetch. An unknown document is requested from this arena.
    pub(crate) fn external_svg_document(
        &self,
        node: NodeId,
        url: &url::Url,
        document_url: &url::Url,
    ) -> ExternalSvg {
        self.external_svg_with_sheet(node, url, document_url, None)
    }

    pub(crate) fn external_svg_with_sheet(
        &self,
        node: NodeId,
        url: &url::Url,
        document_url: &url::Url,
        sheet: Option<&url::Url>,
    ) -> ExternalSvg {
        self.external_svg_reference(node, url, document_url, sheet, false)
    }

    fn external_svg_reference(
        &self,
        node: NodeId,
        url: &url::Url,
        document_url: &url::Url,
        sheet: Option<&url::Url>,
        use_element: bool,
    ) -> ExternalSvg {
        let mut resource = url.clone();
        resource.set_fragment(None);
        let document_url = self.resource_document_url(node, document_url);
        let has_policy = self
            .content_policies(node)
            .iter()
            .any(|p| p.controls_images());
        let key = || ExternalSvgKey {
            use_element,
            document: self.svg_document_id(node),
            partition: document_url.origin().ascii_serialization(),
            url: crate::img::resource_key(resource.as_str()).into_owned(),
            restricted: self.resource_cookies_restricted(node),
        };
        if has_policy && !self.image_permitted(node, resource.as_str()) {
            self.queue_svg_reference(node, &key(), &resource, true, &[], None);
            return ExternalSvg::Failed;
        }
        match resource.scheme() {
            "data" => {
                if has_policy {
                    self.queue_svg_reference(node, &key(), &resource, true, &[], None);
                }
                let source: Rc<str> = resource.as_str().into();
                return parsed(ParsedKey::Data(source.clone()), &resource, || {
                    let Some((meta, _)) = source
                        .strip_prefix("data:")
                        .and_then(|rest| rest.split_once(','))
                    else {
                        return ExternalSvgOutcome::Failed;
                    };
                    let content_type = meta.split(';').next().unwrap_or("").trim();
                    let content_type = if content_type.is_empty() {
                        "text/plain"
                    } else {
                        content_type
                    };
                    let body = crate::img::decode_data_url(&source);
                    ExternalSvgOutcome::of_response(
                        body.as_deref().map(|body| (content_type, body)),
                    )
                });
            }
            "http" | "https" => {}
            _ => return ExternalSvg::Failed,
        }
        let key = key();
        let stored = self.svg_resource_requests.borrow().resources.lookup(&key);
        if has_policy && let Some(Stored::Loaded { redirects, .. }) = &stored {
            self.queue_svg_reference(node, &key, &resource, true, redirects, None);
            if !self.image_path_permitted(node, redirects) {
                return ExternalSvg::Failed;
            }
        }
        match stored {
            Some(Stored::Loaded {
                generation,
                text,
                xml,
                ..
            }) => parsed(ParsedKey::Stored(generation), &resource, || {
                ExternalSvgOutcome::Document(text.to_string(), xml)
            }),
            Some(Stored::NotDocument) => ExternalSvg::NotDocument,
            Some(Stored::Failed) => ExternalSvg::Failed,
            None => {
                self.queue_svg_reference(node, &key, &resource, false, &[], sheet);
                ExternalSvg::Pending
            }
        }
    }

    /// SVG 2 #processingURL. Process connected href attributes at
    /// attachment or mutation, including symbols not yet visible.
    /// An animation frame without DOM changes requires no second walk.
    pub(crate) fn discover_external_svg_uses(&self, base: &url::Url) {
        let epoch = self.epoch();
        {
            let mut requests = self.svg_resource_requests.borrow_mut();
            if requests
                .scanned_uses
                .as_ref()
                .is_some_and(|(seen, url)| *seen == epoch && url == base)
            {
                return;
            }
            requests.scanned_uses = Some((epoch, base.clone()));
        }
        for &node in self.flat_document_order().iter() {
            if self.tag_name(node) != Some("use")
                || self.namespace_uri(node) != Some(super::SVG_NAMESPACE)
            {
                continue;
            }
            if let Some(href) = self.svg_href(node)
                && let Some(url) = self.external_use_url(node, href, base)
            {
                let _ = self.external_svg_reference(node, &url, base, None, true);
            }
        }
    }

    /// Resolve against the element's document base but compare origins
    /// against its response URL. A cross-origin HTML base can change the
    /// URL, never the authority to load it (SVG 2 #UseElement).
    pub(super) fn external_use_url(
        &self,
        node: NodeId,
        href: &str,
        base: &url::Url,
    ) -> Option<url::Url> {
        let href = href.trim_ascii();
        if href.is_empty() || href.starts_with('#') {
            return None;
        }
        let document = self.resource_document_url(node, base);
        let url = self
            .resource_base_url(node, document)
            .join(&super::display_text(href))
            .ok()?;
        if !matches!(url.scheme(), "http" | "https")
            || url.origin() != document.origin()
            || url[..url::Position::AfterQuery] == document[..url::Position::AfterQuery]
        {
            return None;
        }
        Some(url)
    }

    /// Retrieve the selected element without baking inherited paint
    /// from the external document into its instance. No fragment refers
    /// to the root SVG viewport. A malformed or missing target invalidates
    /// that reference only (#processingURL-target, #UseStyleInheritance).
    pub(super) fn external_use_markup(
        &self,
        node: NodeId,
        url: &url::Url,
        base: &url::Url,
    ) -> Option<String> {
        let mut resource = url.clone();
        resource.set_fragment(None);
        if !self.image_permitted(node, resource.as_str()) {
            return None;
        }
        let fragment = url.fragment().unwrap_or("");
        if super::svg_sprite_revision() != 0
            && let Some(symbol) = super::sprite_symbol_markup(
                resource.as_str(),
                &super::svg_resources::percent_encoding_decode(fragment),
            )
        {
            return Some(symbol);
        }
        let ExternalSvg::Loaded(document) =
            self.external_svg_reference(node, &resource, base, None, true)
        else {
            return None;
        };
        let dom = &document.dom;
        let target = if fragment.is_empty() {
            dom.descendants(dom.document())
                .into_iter()
                .find(|&id| dom.tag_name(id).is_some())?
        } else {
            document.target(fragment)?
        };
        if dom.namespace_uri(target) != Some(super::SVG_NAMESPACE)
            || !super::use_target_tag(dom.tag_name(target)?)
        {
            return None;
        }
        Some(document.symbol(target))
    }

    /// External documents layout found unknown since the last call, each
    /// returned once, for the page actor to fetch.
    pub(crate) fn take_svg_resource_requests(&self) -> Vec<ExternalSvgRequest> {
        std::mem::take(&mut self.svg_resource_requests.borrow_mut().pending)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn key(url: &str) -> ExternalSvgKey {
        ExternalSvgKey {
            document: super::super::DOCUMENT,
            use_element: false,
            partition: String::from("https://page.test"),
            url: url.to_string(),
            restricted: false,
        }
    }

    #[test]
    fn external_svg_filters_keep_document_scope_and_recheck_policies_on_relayout() {
        use crate::http::embedding::ContentPolicy;
        let page = url::Url::parse("https://page.test/doc").unwrap();
        let other = url::Url::parse("https://other.test/hop").unwrap();
        let url = url::Url::parse("https://page.test/filter.svg#effect").unwrap();
        let html = "<div id=target></div>";
        let mut dom = Dom::parse_document(html);
        dom.set_buffered_document_base(page.clone(), other.clone());
        let node = dom.get_by_id("target").unwrap();
        assert!(matches!(
            dom.external_svg_document(node, &url, &other),
            ExternalSvg::Pending
        ));
        let request = dom.take_svg_resource_requests().pop().unwrap();
        assert_eq!(request.key.partition, "https://page.test");
        request.complete(
            ExternalSvgOutcome::of_response(Some((
                "image/svg+xml",
                br#"<svg xmlns="http://www.w3.org/2000/svg"><filter id="effect"/></svg>"#,
            ))),
            &[request.url.clone(), other.clone(), request.url.clone()],
        );
        assert!(matches!(
            dom.external_svg_document(node, &url, &other),
            ExternalSvg::Loaded(_)
        ));
        let fresh = Dom::parse_document(html);
        assert!(dom.svg_resources().revision() > 0);
        assert_eq!(fresh.svg_resources().revision(), 0);
        let target = fresh.get_by_id("target").unwrap();
        assert!(matches!(
            fresh.external_svg_document(target, &url, &page),
            ExternalSvg::Pending
        ));
        let mut restored = Dom::parse_document(html);
        restored.use_svg_resources(dom.svg_resources());
        restored.set_buffered_document_base(page.clone(), other.clone());
        assert!(matches!(
            restored.external_svg_document(target, &url, &other),
            ExternalSvg::Loaded(_)
        ));
        restored.add_content_policies(
            restored.document(),
            vec![ContentPolicy::meta("img-src 'self'").unwrap()],
        );
        assert!(matches!(
            restored.external_svg_document(target, &url, &other),
            ExternalSvg::Failed
        ));
        assert!(matches!(
            restored.external_svg_document(target, &url, &other),
            ExternalSvg::Failed
        ));
        let checks = restored.take_svg_resource_requests();
        assert_eq!(checks.len(), 1);
        assert!(checks[0].check_only);
        assert_eq!(checks[0].redirects.len(), 3);
        let local = url::Url::parse("data:image/svg+xml,%3Csvg/%3E#target").unwrap();
        assert!(matches!(
            restored.external_svg_document(target, &local, &page),
            ExternalSvg::Failed
        ));
        assert!(restored.take_svg_resource_requests()[0].check_only);
        // Blocking this use does not replace the original response.
        assert!(matches!(
            dom.external_svg_document(node, &url, &other),
            ExternalSvg::Loaded(_)
        ));
        assert_eq!(fresh.take_svg_resource_requests().len(), 1);
    }

    #[test]
    fn documents_are_requested_once_and_resolve_after_they_are_recorded() {
        let dom = Dom::parse_document("<div id=a></div>");
        let node = dom.get_by_id("a").unwrap();
        let page = url::Url::parse("https://page.test/index.html").unwrap();
        let url = url::Url::parse("https://cdn.test/external-store-test.svg#f").unwrap();
        assert!(matches!(
            dom.external_svg_document(node, &url, &page),
            ExternalSvg::Pending
        ));
        assert!(matches!(
            dom.external_svg_document(node, &url, &page),
            ExternalSvg::Pending
        ));
        let requests = dom.take_svg_resource_requests();
        assert_eq!(requests.len(), 1, "requested once");
        assert_eq!(
            requests[0].key,
            key("https://cdn.test/external-store-test.svg")
        );
        assert_eq!(
            requests[0].url.as_str(),
            "https://cdn.test/external-store-test.svg"
        );
        let revision = dom.svg_resource_revision();
        dom.svg_resources().record(
            &requests[0].key,
            ExternalSvgOutcome::of_response(Some((
                "image/svg+xml; charset=utf-8",
                br#"<svg xmlns="http://www.w3.org/2000/svg"><filter id="f"/></svg>"#,
            ))),
            Arc::default(),
        );
        assert!(dom.svg_resource_revision() > revision);
        let ExternalSvg::Loaded(document) = dom.external_svg_document(node, &url, &page) else {
            panic!("loaded");
        };
        let filter = document.target("f").unwrap();
        assert_eq!(document.dom.tag_name(filter), Some("filter"));
        assert!(document.target("missing").is_none());
        // Another origin's documents are its own.
        let other = url::Url::parse("https://other.test/").unwrap();
        assert!(matches!(
            dom.external_svg_document(node, &url, &other),
            ExternalSvg::Pending
        ));
        // A network error is remembered as a failure.
        dom.svg_resources().record(
            &key("https://cdn.test/external-store-fail.svg"),
            ExternalSvgOutcome::of_response(None),
            Arc::default(),
        );
        // A response that is no document (an image) is remembered as such.
        dom.svg_resources().record(
            &key("https://cdn.test/external-store-image.png"),
            ExternalSvgOutcome::of_response(Some(("image/png", b"\x89PNG"))),
            Arc::default(),
        );
        let image = url::Url::parse("https://cdn.test/external-store-image.png#f").unwrap();
        assert!(matches!(
            dom.external_svg_document(node, &image, &page),
            ExternalSvg::NotDocument
        ));
        let failed = url::Url::parse("https://cdn.test/external-store-fail.svg#f").unwrap();
        assert!(matches!(
            dom.external_svg_document(node, &failed, &page),
            ExternalSvg::Failed
        ));
    }

    #[test]
    fn data_and_file_documents_need_no_fetch() {
        let dom = Dom::parse_document("<div id=a></div>");
        let node = dom.get_by_id("a").unwrap();
        let page = url::Url::parse("https://page.test/").unwrap();
        let data = url::Url::parse(
            "data:image/svg+xml,%3Csvg%20xmlns%3D%22http%3A%2F%2Fwww.w3.org%2F2000%2Fsvg%22%3E%3CclipPath%20id%3D%22c%22%2F%3E%3C%2Fsvg%3E#c",
        )
        .unwrap();
        let ExternalSvg::Loaded(document) = dom.external_svg_document(node, &data, &page) else {
            panic!("a data: document loads synchronously");
        };
        assert!(document.target("c").is_some());
        let file = url::Url::parse("file:///tmp/defs.svg#c").unwrap();
        assert!(matches!(
            dom.external_svg_document(node, &file, &page),
            ExternalSvg::Failed
        ));
        let text = url::Url::parse("data:text/plain,hello#c").unwrap();
        assert!(matches!(
            dom.external_svg_document(node, &text, &page),
            ExternalSvg::NotDocument
        ));
        assert!(dom.take_svg_resource_requests().is_empty());
    }

    #[test]
    fn the_store_is_bounded() {
        let mut store = Store::default();
        for index in 0..MAX_DOCUMENTS + 4 {
            store.insert(
                &key(&format!("https://cdn.test/bounded-{index}.svg")),
                ExternalSvgOutcome::Document(
                    String::from("<svg xmlns=\"http://www.w3.org/2000/svg\"/>"),
                    true,
                ),
                Arc::default(),
            );
        }
        assert_eq!(store.entries.len(), MAX_DOCUMENTS);
        assert_eq!(store.order.len(), MAX_DOCUMENTS);
        assert!(
            !store
                .entries
                .contains_key(&key("https://cdn.test/bounded-0.svg"))
        );
        let large = "x".repeat(MAX_DOCUMENT_BYTES / 2);
        for index in 0..8 {
            store.insert(
                &key(&format!("https://cdn.test/large-{index}.svg")),
                ExternalSvgOutcome::Document(large.clone(), true),
                Arc::default(),
            );
        }
        assert!(store.bytes <= MAX_TOTAL_BYTES);
        // Too large a document is unusable.
        store.insert(
            &key("https://cdn.test/huge.svg"),
            ExternalSvgOutcome::Document("x".repeat(MAX_DOCUMENT_BYTES + 1), true),
            Arc::default(),
        );
        assert!(matches!(
            store.entries.get(&key("https://cdn.test/huge.svg")),
            Some(Stored::Failed)
        ));
    }
}
