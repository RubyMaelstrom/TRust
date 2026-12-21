//! HTML #rel-icon, #create-a-link-request and #processing-the-media-attribute
//! (local WHATWG HTML c4aab9ee4477). The top-level document chooses an
//! icon for the browser UI. Its bytes never become a page image or a
//! script-readable response.

use super::{Dom, NodeId};
use crate::http::CredentialsMode;
use crate::referrer_policy::ReferrerPolicy;
use crate::render::TabIcon;
use rustc_hash::FxHashMap;
use std::sync::Arc;
use url::Url;

const ICON_CSS_PIXELS: f32 = 16.;
const MAX_CANDIDATES: usize = 64;

#[derive(Debug, Clone, Eq, PartialEq)]
pub(crate) struct Candidate {
    pub url: Url,
    pub cors: Option<CredentialsMode>,
    pub referrer: Option<ReferrerPolicy>,
    pub integrity: String,
    pub priority: &'static str,
}

#[derive(Debug, PartialEq, Eq)]
pub(crate) struct Plan {
    pub size: u32,
    pub candidates: Vec<Arc<Candidate>>,
}

/// Cache URL parsing per link, especially for large inline icons.
/// A document base or encoding change also invalidates the result.
pub(super) struct Cached {
    base: Url,
    encoding: &'static encoding_rs::Encoding,
    request: Option<Arc<Candidate>>,
}

#[derive(Default)]
pub(super) struct State {
    pub links: FxHashMap<NodeId, std::cell::RefCell<Option<Cached>>>,
    scan: Option<(u64, u32, u32, u32)>,
    active: Option<Arc<Plan>>,
    pub current: Option<TabIcon>,
    pub cancel: Option<futures::future::AbortHandle>,
}

impl State {
    pub fn retained_bytes(&self) -> usize {
        self.links.capacity() * std::mem::size_of::<(NodeId, Option<Cached>)>()
            + self.active.as_ref().map_or(0, |plan| {
                plan.candidates.capacity() * std::mem::size_of::<Arc<Candidate>>()
                    + plan
                        .candidates
                        .iter()
                        .map(|c| c.url.as_str().len() + c.integrity.capacity())
                        .sum::<usize>()
            })
    }
}

fn length(s: &str) -> Option<u32> {
    if s.starts_with('0') || !s.bytes().all(|b| b.is_ascii_digit()) {
        return None;
    }
    s.parse().ok()
}

/// The selection policy is UA-defined. Prefer an exact raw-pixel
/// square or 'any', followed by a larger bitmap, then an unspecified
/// size and finally a bitmap that would need upsampling.
fn suitability(sizes: &str, wanted: u32) -> (u8, u32) {
    sizes
        .split_ascii_whitespace()
        .filter_map(|s| {
            if s.eq_ignore_ascii_case("any") {
                return Some((0, 0));
            }
            let (x, y) = s.split_once(['x', 'X'])?;
            let (x, y) = (length(x)?, length(y)?);
            if x == wanted && y == wanted {
                return Some((0, 0));
            }
            let error = x.abs_diff(wanted).saturating_add(y.abs_diff(wanted));
            Some((if x.min(y) >= wanted { 1 } else { 3 }, error))
        })
        .min()
        .unwrap_or((2, 0))
}

fn supported(hint: &str) -> bool {
    let ty = hint.split(';').next().unwrap_or_default().trim_ascii();
    ty.is_empty()
        || ty.eq_ignore_ascii_case("image/svg+xml")
        || ty.eq_ignore_ascii_case("image/vnd.microsoft.icon")
        || ty.eq_ignore_ascii_case("image/x-icon")
        || crate::img::raster_mime_supported(ty)
}

fn is_icon(dom: &Dom, id: NodeId) -> bool {
    dom.tree_scope(id) == dom.document()
        && dom.attr(id, "href").is_some_and(|s| !s.is_empty())
        && supported(dom.attr(id, "type").unwrap_or_default())
        && dom
            .attr(id, "media")
            .is_none_or(|s| s.trim_ascii().is_empty() || dom.media_matches_for(id, s))
}

impl Dom {
    pub(super) fn update_icon_link(&mut self, id: NodeId) {
        if self.is_html_element(id)
            && self.attr(id, "rel").is_some_and(|rel| {
                rel.split_ascii_whitespace()
                    .any(|r| r.eq_ignore_ascii_case("icon"))
            })
        {
            self.properties.icons.links.insert(id, Default::default());
            self.properties.icons.scan = None;
        } else if self.properties.icons.links.remove(&id).is_some() {
            self.properties.icons.scan = None;
        }
    }

    fn cached_icon(&self, id: NodeId, base: &Url) -> Option<Arc<Candidate>> {
        let mut slot = self.properties.icons.links.get(&id)?.borrow_mut();
        let encoding = self.node_document_encoding(id);
        if let Some(cached) = slot.as_ref()
            && cached.base == *base
            && cached.encoding == encoding
        {
            return cached.request.clone();
        }
        let request = self.icon_candidate(id, base).map(Arc::new);
        *slot = Some(Cached {
            base: base.clone(),
            encoding,
            request: request.clone(),
        });
        request
    }

    fn icon_candidate(&self, id: NodeId, base: &Url) -> Option<Candidate> {
        let href = super::display_text(self.attr(id, "href")?);
        let url = crate::form_encoding::encoding_parse_url(
            &href,
            Some(base),
            self.node_document_encoding(id),
        )
        .ok()?;
        let priority = match self.attr(id, "fetchpriority") {
            Some(s) if s.eq_ignore_ascii_case("high") => "high",
            Some(s) if s.eq_ignore_ascii_case("low") => "low",
            _ => "auto",
        };
        Some(Candidate {
            url,
            cors: self.attr(id, "crossorigin").map(|v| {
                if v.eq_ignore_ascii_case("use-credentials") {
                    CredentialsMode::Include
                } else {
                    CredentialsMode::SameOrigin
                }
            }),
            referrer: self
                .attr(id, "referrerpolicy")
                .and_then(ReferrerPolicy::parse_attribute),
            integrity: self.attr(id, "integrity").unwrap_or_default().to_owned(),
            priority,
        })
    }

    pub(crate) fn icon_plan(&self, page_url: &Url) -> Option<Plan> {
        if self.properties.icons.links.is_empty() {
            return None;
        }
        let size = (ICON_CSS_PIXELS * self.device_pixel_ratio())
            .round()
            .clamp(1., 128.) as u32;
        let mut nodes = self
            .properties
            .icons
            .links
            .keys()
            .copied()
            .filter(|&id| is_icon(self, id));
        let first = nodes.next()?;
        let base = self.resource_base_url(first, page_url);
        let mut ranked = Vec::new();
        let count = 1 + nodes.count();
        if count == 1 {
            ranked.push(((0, 0), first));
        } else {
            // Use actual tree order rather than allocation order. This
            // matters for insertBefore, moves and cloned link elements.
            for id in self.descendants(self.document()) {
                if self.properties.icons.links.contains_key(&id) && is_icon(self, id) {
                    ranked.push((
                        suitability(self.attr(id, "sizes").unwrap_or_default(), size),
                        id,
                    ));
                    if ranked.len() == count {
                        break;
                    }
                }
            }
            ranked.reverse();
            ranked.sort_by_key(|&(rank, _)| rank);
        }
        let mut candidates = Vec::new();
        for (_, node) in ranked {
            if let Some(candidate) = self.cached_icon(node, &base)
                && !candidates.contains(&candidate)
            {
                candidates.push(candidate);
                if candidates.len() >= MAX_CANDIDATES {
                    break;
                }
            }
        }
        (!candidates.is_empty()).then_some(Plan { size, candidates })
    }

    pub(crate) fn current_icon(&self) -> Option<TabIcon> {
        self.properties.icons.current.clone()
    }

    pub(crate) fn next_icon_plan(
        &mut self,
        page_url: &Url,
    ) -> Option<(Arc<Plan>, futures::future::AbortRegistration)> {
        let icons = &self.properties.icons;
        if icons.links.is_empty() && icons.active.is_none() {
            return None;
        }
        let (width, height) = self.viewport_px();
        let stamp = (
            self.epoch(),
            width.to_bits(),
            height.to_bits(),
            self.device_pixel_ratio().to_bits(),
        );
        if icons.scan == Some(stamp) {
            return None;
        }
        let plan = self.icon_plan(page_url);
        let icons = &mut self.properties.icons;
        icons.scan = Some(stamp);
        if icons.active.as_deref() == plan.as_ref() {
            return None;
        }
        if let Some(cancel) = icons.cancel.take() {
            cancel.abort();
        }
        icons.active = plan.map(Arc::new);
        let Some(plan) = icons.active.clone() else {
            if icons.current.take().is_some() {
                self.mark_presentation_dirty();
            }
            return None;
        };
        let (cancel, registration) = futures::future::AbortHandle::new_pair();
        icons.cancel = Some(cancel);
        Some((plan, registration))
    }

    pub(crate) fn finish_icon(&mut self, plan: &Arc<Plan>, icon: Option<TabIcon>) {
        let state = &mut self.properties.icons;
        if state
            .active
            .as_ref()
            .is_some_and(|active| Arc::ptr_eq(active, plan))
        {
            state.cancel = None;
            if state.current != icon {
                state.current = icon;
                self.mark_presentation_dirty();
            }
        }
    }
}

/// Settings captured for one selection. Do not keep a reference to the
/// DOM, Window or JavaScript values on network or decoding threads.
pub(crate) struct Client {
    pub url: Url,
    pub origin: url::Origin,
    pub referrer: Option<Url>,
    pub policy: ReferrerPolicy,
    pub policies: Vec<crate::http::embedding::ContentPolicy>,
    pub reporter: Option<crate::http::script_policy::Reporter>,
    pub service_worker: Option<crate::trust_js_backend::service_worker_fetch::Context>,
    pub blobs: Option<(crate::js::BlobMap, crate::blob_url_store::Access)>,
}

#[derive(Default)]
pub(crate) struct Outcome {
    pub icon: Option<TabIcon>,
    pub timing: Vec<crate::performance::ResourceTiming>,
}

impl Client {
    /// HTML #rel-icon: try the next most appropriate resource if closer
    /// examination shows that a candidate cannot be used.
    pub async fn load(&self, plan: &Plan) -> Outcome {
        let mut result = Outcome::default();
        for candidate in &plan.candidates {
            if let Some(icon) = self
                .try_icon(candidate, plan.size, &mut result.timing)
                .await
            {
                result.icon = Some(icon);
                break;
            }
        }
        result
    }

    async fn try_icon(
        &self,
        c: &Candidate,
        size: u32,
        timings: &mut Vec<crate::performance::ResourceTiming>,
    ) -> Option<TabIcon> {
        use crate::http::{
            self,
            script_policy::{Directive, RequestPolicy},
        };
        let guard = RequestPolicy::resource(
            self.origin.clone(),
            &self.policies,
            Directive::Image,
            "",
            c.url.as_str(),
            self.reporter.clone(),
        )
        .map(Arc::new);
        if guard
            .as_ref()
            .is_some_and(|policy| !policy.permits(&c.url, false))
        {
            return None;
        }
        let integrity = c.integrity.clone();
        let decode = move |mime: String, bytes: Vec<u8>| {
            if !crate::import_maps::integrity_matches(&integrity, &bytes) {
                return None;
            }
            crate::img::decode_tab_icon(&mime, &bytes, size)
        };
        match c.url.scheme() {
            "data" => {
                let url = c.url.clone();
                tokio::task::spawn_blocking(move || {
                    let (mime, bytes) = crate::data_url::process(url.as_str())?;
                    decode(mime, bytes)
                })
                .await
                .ok()?
            }
            "blob" => {
                let (store, key) = self.blobs.as_ref()?;
                let entry = store.obtain(c.url.as_str(), key.fetch_key(c.url.as_str()))?;
                tokio::task::spawn_blocking(move || {
                    if entry.size() > crate::img::MAX_ICON_BYTES as u64 {
                        return None;
                    }
                    decode(entry.content_type.clone(), entry.read().ok()?)
                })
                .await
                .ok()?
            }
            "http" | "https" | "file" if http::subresource_allowed(&self.url, &c.url) => {
                let started = crate::performance::now_ms();
                let mut request =
                    http::Request::subresource(c.url.clone(), &self.url, "image", c.cors);
                request.web.request_policy = guard.clone();
                request.web.priority = c.priority;
                request.web.integrity.clone_from(&c.integrity);
                request.service_worker = self.service_worker.clone();
                let policy = c.referrer.unwrap_or(self.policy);
                http::set_request_referrer(&mut request, self.referrer.as_ref(), policy);
                http::set_image_accept(&mut request);
                let response = http::fetch_with_timing(&request, policy).await;
                let timing = match &response {
                    Ok(details) => details.response.timing.clone(),
                    Err(err) => err.timing.clone(),
                };
                if matches!(c.url.scheme(), "http" | "https")
                    && let Some(timing) = crate::performance::ResourceTiming::fetched(
                        c.url.to_string(),
                        "link",
                        timing,
                        started,
                    )
                {
                    timings.push(timing);
                }
                let details = response.ok()?;
                if !(200..300).contains(&details.response.status)
                    || guard.is_some_and(|g| !g.permits_url_list(&details.url_list))
                    || (!c.integrity.is_empty()
                        && c.cors.is_none()
                        && details.url_list.iter().any(|u| u.origin() != self.origin))
                {
                    return None;
                }
                let response = details.response;
                tokio::task::spawn_blocking(move || decode(response.content_type, response.body))
                    .await
                    .ok()?
            }
            _ => None,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn page_icon_selection_uses_raw_sizes_media_and_live_tree_order() {
        let mut dom = Dom::parse_document(
            r#"<!doctype html><base href="/assets/">
        <link id=a rel="shortcut ICON" sizes="16X16" href="first.png">
        <link id=b rel="icon" sizes="16x16" href="last.png">
        <link rel="icon" sizes="32x32 72x72" href="big.ico">
        <link rel="icon" sizes="016x16 16x16x16 16x-1" href="guess.ico">
        <link rel="icon" sizes="16x16" type="text/html" href="bad.html">
        <link rel="icon" sizes="16x16" media="(min-width: 900px)" href="wide.png">
        <template><link rel="icon" sizes="any" href="inert.svg"></template>"#,
        );
        let base = Url::parse("https://test.example/doc").unwrap();
        dom.set_viewport_px(640., 480.);
        let names = |d: &Dom| {
            d.icon_plan(&base)
                .unwrap()
                .candidates
                .iter()
                .map(|c| c.url.path().to_owned())
                .collect::<Vec<_>>()
        };
        assert_eq!(
            names(&dom),
            [
                "/assets/last.png",
                "/assets/first.png",
                "/assets/big.ico",
                "/assets/guess.ico"
            ]
        );
        let a = dom.get_by_id("a").unwrap();
        let b = dom.get_by_id("b").unwrap();
        dom.insert_before(dom.node(a).parent.unwrap(), b, Some(a));
        assert_eq!(names(&dom)[0], "/assets/first.png");
        dom.set_viewport_px(1024., 768.);
        assert_eq!(names(&dom)[0], "/assets/wide.png");
        dom.set_device_pixel_ratio(2.);
        assert_eq!(names(&dom)[0], "/assets/big.ico");
        assert_eq!(suitability("bad any", 32), (0, 0));
        assert_eq!(suitability("0x30 30x0 20x020 2×2 4X4X4", 16), (2, 0));
    }

    #[test]
    fn page_icon_link_mutations_refresh_the_index_without_rescanning_data() {
        let mut dom =
            Dom::parse_document("<link id=link rel=preload href=first.png><p id=p>hello</p>");
        let base = Url::parse("https://test.example/page").unwrap();
        let link = dom.get_by_id("link").unwrap();
        assert!(dom.icon_plan(&base).is_none());
        dom.set_attr(link, "rel", "ICON");
        let first = dom.icon_plan(&base).unwrap();
        assert_eq!(first.candidates[0].url.path(), "/first.png");
        dom.set_attr(dom.get_by_id("p").unwrap(), "class", "unrelated");
        let second = dom.icon_plan(&base).unwrap();
        assert!(Arc::ptr_eq(&first.candidates[0], &second.candidates[0]));
        dom.set_attr(link, "href", "second.png");
        assert_eq!(
            dom.icon_plan(&base).unwrap().candidates[0].url.path(),
            "/second.png"
        );
        dom.remove_attr(link, "rel");
        assert!(dom.icon_plan(&base).is_none());
    }

    #[test]
    fn page_icon_stale_result_cannot_replace_the_latest_selection() {
        let mut dom = Dom::parse_document("<link id=l rel=icon href=a.png>");
        let url = Url::parse("https://example.org/index").unwrap();
        let (first, _) = dom.next_icon_plan(&url).unwrap();
        assert!(dom.next_icon_plan(&url).is_none());
        let link = dom.get_by_id("l").unwrap();
        dom.set_attr(link, "href", "b.png");
        let (second, _) = dom.next_icon_plan(&url).unwrap();
        let red = crate::img::decode_tab_icon("image/png", &crate::img::red_png(), 16).unwrap();
        dom.finish_icon(&second, Some(red.clone()));
        dom.finish_icon(&first, None);
        assert_eq!(dom.current_icon(), Some(red));
        dom.set_attr(link, "rel", "alternate");
        assert!(dom.next_icon_plan(&url).is_none());
        assert!(dom.current_icon().is_none());
    }
}
