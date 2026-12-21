//! Fetch #http-cache-partitions and #http-network-or-cache-fetch, RFC 9111
//! §§3–5. The profile owns a private, bounded cache of completed native
//! stylesheet and script responses. Documents still own preloads, modules,
//! integrity checks, and fetch cancellation.
use super::{CredentialsMode, FetchTiming, Headers, Request, Response};
use crate::performance::HttpCacheState;

mod validation;
use std::collections::VecDeque;
use std::sync::{Arc, LazyLock, Mutex};
use std::time::{Duration, Instant, SystemTime};
use url::Url;
pub(super) use validation::{conditional_request, revalidate_or_refetch, validated_response};

const MAX_ENTRIES: usize = 128;
const MAX_BYTES: usize = 32 * 1024 * 1024;
const MAX_RESPONSE_BYTES: usize = 4 * 1024 * 1024;

fn trace(event: &str, destination: &str, reason: &str, encoded: usize, decoded: usize) {
    static ENABLED: LazyLock<bool> = LazyLock::new(|| {
        std::env::var_os("TRUST_HTTP_CACHE_TRACE").as_deref() == Some(std::ffi::OsStr::new("1"))
    });
    if *ENABLED {
        eprintln!(
            "[http-cache] {event} destination={destination} reason={reason} encoded={encoded} decoded={decoded}"
        );
    }
}

#[derive(Default)]
pub(crate) struct Cache(Mutex<State>);

impl std::fmt::Debug for Cache {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("HttpResponseCache").finish_non_exhaustive()
    }
}

#[derive(Default)]
struct State {
    entries: VecDeque<Entry>,
    bytes: usize,
    invalidation: u64,
}

impl State {
    fn remove(&mut self, index: usize) -> Entry {
        let entry = self.entries.remove(index).unwrap();
        self.bytes -= entry.bytes;
        entry
    }

    fn insert(&mut self, entry: Entry) {
        while self.entries.len() >= MAX_ENTRIES || self.bytes + entry.bytes > MAX_BYTES {
            self.remove(0);
        }
        self.bytes += entry.bytes;
        self.entries.push_back(entry);
    }

    fn invalidate(&mut self, matches: impl Fn(&Key) -> bool) {
        self.invalidation = self.invalidation.wrapping_add(1);
        self.entries.retain(|entry| {
            if matches(&entry.key) {
                self.bytes -= entry.bytes;
                false
            } else {
                true
            }
        });
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
struct Key {
    top_level_site: String,
    url: Url,
    destination: &'static str,
    mode: &'static str,
    credentials: Option<CredentialsMode>,
    include_cookies: bool,
    cookie_preference: Option<u64>,
    origin_header: Option<String>,
    accept: String,
    accept_language: String,
}

impl Key {
    fn for_resource(request: &Request, origin: Option<&str>) -> Option<Self> {
        let cookies = request.cookie_context.as_ref()?;
        let client = cookies.client.as_ref()?;
        let top_level_site = cookies.top_level_site.as_ref()?;
        let metadata = request.fetch_metadata?;
        if request.method != "GET"
            || request.body.is_some()
            || request.web.cache != "default"
            || !matches!(request.url.scheme(), "http" | "https")
            || !matches!(metadata.destination, "style" | "script")
            || !matches!(metadata.mode, "no-cors" | "cors")
            || !super::same_origin(client, &request.url)
            || request
                .fetch_policy
                .as_ref()
                .is_some_and(|policy| !super::same_origin(client, &policy.origin))
            || cookies.top_level
            || cookies.cross_site_ancestor
            || cookies.cross_site_redirect
            || super::cookie_site(client).as_ref() != Some(top_level_site)
            || !request.url.username().is_empty()
            || request.url.password().is_some()
            || request.headers.iter().any(|(name, _)| {
                !["referer", "accept", "accept-language"]
                    .iter()
                    .any(|allowed| name.eq_ignore_ascii_case(allowed))
            })
        {
            return None;
        }
        // Effective values from request_headers. A cache-key URL omits the
        // fragment because it is absent from the HTTP request target.
        let cookie_preference = (super::credentials_included(request)
            && cookies.allows(&request.url))
        .then(super::cookie_preference);
        Some(Self {
            top_level_site: top_level_site.clone(),
            url: target_uri(&request.url),
            destination: metadata.destination,
            mode: metadata.mode,
            credentials: request
                .fetch_policy
                .as_ref()
                .map(|policy| policy.credentials),
            include_cookies: cookie_preference.is_some_and(|preference| preference & 1 != 0),
            cookie_preference,
            origin_header: origin.map(str::to_owned),
            accept: request.accept().to_owned(),
            accept_language: request.accept_language().to_owned(),
        })
    }

    fn retained_bytes(&self) -> usize {
        std::mem::size_of::<Entry>()
            + self.top_level_site.len()
            + self.url.as_str().len()
            + self.origin_header.as_ref().map_or(0, String::len)
            + self.accept.len()
            + self.accept_language.len()
    }
}

fn target_uri(url: &Url) -> Url {
    let mut url = url.clone();
    url.set_fragment(None);
    url
}

struct Entry {
    key: Key,
    payload: Arc<Payload>,
    requested: Instant,
    bytes: usize,
}

impl Entry {
    fn new(admission: &Admission, payload: Arc<Payload>) -> Self {
        let bytes = admission.key.retained_bytes()
            + payload.body.len()
            + payload
                .headers
                .iter()
                .map(|(name, value)| {
                    // Headers keeps a field list and a combined-name index.
                    2 * (name.len() + value.len() + std::mem::size_of::<(String, String)>())
                })
                .sum::<usize>();
        Self {
            key: admission.key.clone(),
            payload,
            requested: admission.requested,
            bytes,
        }
    }
}

struct Payload {
    headers: Headers,
    peer_space: crate::http::AddressSpace,
    body: Arc<[u8]>,
    encoded_body_size: usize,
    freshness: Duration,
    age_at_storage: Duration,
    stored_at: Instant,
}

impl Payload {
    fn age(&self, now: Instant) -> Duration {
        self.age_at_storage
            .saturating_add(now.saturating_duration_since(self.stored_at))
    }

    fn local_response(&self, url: &Url, age: Duration) -> Response {
        let mut timing = FetchTiming::new();
        let start = timing.fetch_start;
        timing.domain_lookup_start = start;
        timing.domain_lookup_end = start;
        timing.connect_start = start;
        timing.connect_end = start;
        timing.request_start = start;
        timing.final_response_start = start;
        timing.http_cache_state = HttpCacheState::Local;
        self.response(url, age, timing)
    }

    fn response(&self, url: &Url, age: Duration, mut timing: FetchTiming) -> Response {
        timing.peer_space = self.peer_space;
        timing.encoded_body_size = self.encoded_body_size;
        timing.decoded_body_size = self.body.len();
        let mut headers = self.headers.clone();
        // RFC 9111 §§4 and 5.1. A cache hit reports the current age.
        headers.insert("age".to_owned(), age.as_secs().to_string());
        let body = self.body.to_vec();
        timing.response_end = crate::performance::now_ms();
        super::response_from_parts(url, 200, headers, body, timing)
    }
}

#[derive(Clone, Debug)]
struct Admission {
    key: Key,
    invalidation: u64,
    requested: Instant,
    conditional: Option<validation::Candidate>,
}

impl Admission {
    fn can_update(&self, state: &State) -> bool {
        state.invalidation == self.invalidation
            && self
                .key
                .cookie_preference
                .is_none_or(|snapshot| snapshot == super::cookie_preference())
    }
}

#[derive(Clone, Debug, Default)]
pub(crate) struct Access {
    owner: Option<Arc<Cache>>,
    admission: Option<Admission>,
}

impl Access {
    pub(super) fn clear_admission(&mut self) {
        self.admission = None;
    }

    pub(super) fn from_owner(owner: Arc<Cache>) -> Self {
        Self {
            owner: Some(owner),
            admission: None,
        }
    }
}

/// Called after the client and outbound Origin have been populated, after the
/// service worker, and only for the first whole-body network attempt.
pub(super) fn select(
    request: &mut Request,
    origin: Option<&str>,
    reload: Option<bool>,
) -> Option<Response> {
    let destination = request.fetch_metadata?.destination;
    if !matches!(destination, "style" | "script") {
        return None;
    }
    let Some(reload) = reload else {
        trace("decline", destination, "client", 0, 0);
        return None;
    };
    let Some(key) = Key::for_resource(request, origin) else {
        trace("decline", destination, "request", 0, 0);
        return None;
    };
    let limit = request.peer_limit();
    let access = &mut request.web.cache_access;
    let mut state = access.owner.as_ref()?.0.lock().unwrap();
    let requested = Instant::now();
    let mut conditional = None;
    let reason = if let Some(index) = state.entries.iter().position(|entry| entry.key == key) {
        // LNA #integration-with-fetch. Neither a previously fetched
        // body nor its validators can cross this client's boundary.
        if !limit.permits(state.entries[index].payload.peer_space) {
            trace("decline", destination, "network-scope", 0, 0);
            return None;
        }
        let age = state.entries[index].payload.age(requested);
        if !reload && age < state.entries[index].payload.freshness {
            let entry = state.entries.remove(index).unwrap();
            let payload = entry.payload.clone();
            state.entries.push_back(entry);
            drop(state);
            trace(
                "hit",
                destination,
                "fresh",
                payload.encoded_body_size,
                payload.body.len(),
            );
            return Some(payload.local_response(&request.url, age));
        }
        if reload {
            state.remove(index);
            "reload"
        } else {
            conditional = validation::Candidate::new(&state.entries[index].payload);
            if conditional.is_some() {
                "stale"
            } else {
                state.remove(index);
                "expired"
            }
        }
    } else {
        "absent"
    };
    access.admission = Some(Admission {
        key,
        invalidation: state.invalidation,
        requested,
        conditional,
    });
    drop(state);
    trace("miss", destination, reason, 0, 0);
    None
}

/// RFC 9111 §4.4. Apply a successful unsafe method's invalidation at the
/// response head even if its body is later unread, aborted, or malformed.
pub(super) fn unsafe_response(request: &Request, status: u16) {
    if !(200..400).contains(&status)
        || matches!(
            request.method.as_str(),
            "GET" | "HEAD" | "OPTIONS" | "TRACE"
        )
    {
        return;
    }
    let Some(cache) = request.web.cache_access.owner.as_ref() else {
        return;
    };
    let Some(cookies) = request.cookie_context.as_ref() else {
        return;
    };
    let navigation_site = cookies
        .top_level
        .then(|| super::cookie_site(&request.url))
        .flatten();
    let Some(site) = navigation_site.as_ref().or(cookies.top_level_site.as_ref()) else {
        return;
    };
    let target = target_uri(&request.url);
    cache
        .0
        .lock()
        .unwrap()
        .invalidate(|key| key.top_level_site == *site && key.url == target);
}

/// Observe the effects of the accepted network head even if the body fails.
pub(super) fn observe_head(
    request: &Request,
    status: u16,
    headers: &Headers,
    cookies: &mut Vec<String>,
) {
    unsafe_response(request, status);
    let Some(value) = headers.get("clear-site-data") else {
        return;
    };
    let Some(cache) = request.web.cache_access.owner.as_ref() else {
        return;
    };
    // Clear-Site-Data #fetch-integration, #parsing and #clear-cache. The
    // accepted head processes its cookie effects before clearing cache data.
    if super::credentials_included(request)
        && super::potentially_trustworthy(&request.url)
        && super::wire::split_quoted_fields(value, b',').is_some_and(|types| {
            types
                .iter()
                .any(|part| matches!(*part, "\"cache\"" | "\"*\""))
        })
    {
        for cookie in cookies.drain(..) {
            super::response_cookie(request, &cookie);
        }
        cache
            .0
            .lock()
            .unwrap()
            .invalidate(|key| key.url.host() == request.url.host());
    }
}

impl Cache {
    pub(crate) fn forget_site(&self, site: &str) {
        self.0
            .lock()
            .unwrap()
            .invalidate(|key| crate::site_storage::site(&key.url).as_deref() == Some(site));
    }
}

/// RFC 9111 §§3 and 4.2.1. Limit storage to explicitly public responses.
/// Unrecognized extensions cannot change the treatment of no-store/no-cache.
fn max_age(headers: &Headers) -> Option<Duration> {
    let control = headers.get("cache-control")?;
    let mut is_public = false;
    let mut seconds = None;
    for directive in super::wire::split_quoted_fields(control, b',')? {
        if directive.is_empty() {
            continue;
        }
        let (name, value) = directive
            .split_once('=')
            .map_or((directive, None), |(name, value)| {
                (
                    name.trim_matches([' ', '\t']),
                    Some(value.trim_matches([' ', '\t'])),
                )
            });
        if name.is_empty() || !name.bytes().all(super::is_http_token) {
            return None;
        }
        let argument = match value {
            Some(value) if value.starts_with('"') => Some(super::wire::unquote(value)?.into()),
            Some(value) if !value.is_empty() && value.bytes().all(super::is_http_token) => {
                Some(std::borrow::Cow::Borrowed(value))
            }
            Some(_) => return None,
            None => None,
        };
        match name.to_ascii_lowercase().as_str() {
            "public" if argument.is_none() => is_public = true,
            "max-age" if seconds.is_none() => {
                seconds = Some(delta_seconds(&argument?)?);
            }
            "max-age" | "no-store" | "no-cache" | "private" | "public" => return None,
            _ => {}
        }
    }
    is_public.then_some(())?;
    Some(Duration::from_secs(seconds?))
}

fn delta_seconds(value: &str) -> Option<u64> {
    if value.is_empty() || !value.bytes().all(|byte| byte.is_ascii_digit()) {
        return None;
    }
    Some(value.parse().unwrap_or(u64::MAX))
}

fn cookie_fields_present(headers: &Headers) -> bool {
    headers.contains_key("set-cookie") || headers.contains_key("set-cookie2")
}

fn other_stateful_fields_present(headers: &Headers) -> bool {
    [
        "clear-site-data",
        "www-authenticate",
        "authentication-info",
        "proxy-authenticate",
        "proxy-authentication-info",
        "proxy-authorization",
    ]
    .iter()
    .any(|name| headers.contains_key(name))
        || super::detect_challenge(headers).is_some()
}

fn supported_connection(headers: &Headers) -> bool {
    headers.get("connection").is_none_or(|value| {
        value.split(',').all(|name| {
            let name = name.trim_matches([' ', '\t']);
            name.eq_ignore_ascii_case("close") || name.eq_ignore_ascii_case("keep-alive")
        })
    })
}

fn supported_vary(headers: &Headers) -> bool {
    headers.get("vary").is_none_or(|value| {
        value.split(',').all(|name| {
            let name = name.trim_matches([' ', '\t']);
            ["accept", "accept-language", "accept-encoding", "origin"]
                .iter()
                .any(|supported| name.eq_ignore_ascii_case(supported))
        })
    })
}

fn hop_by_hop_header(name: &str) -> bool {
    matches!(
        name,
        "connection"
            | "keep-alive"
            | "proxy-connection"
            | "transfer-encoding"
            | "upgrade"
            | "trailer"
            | "te"
    )
}

fn received_age(
    headers: &Headers,
    timing: &FetchTiming,
) -> Result<(SystemTime, Duration, Instant), &'static str> {
    let now = SystemTime::now();
    let date = match headers.get("date") {
        Some(value) => httpdate::parse_http_date(value).map_err(|_| "date")?,
        None => now,
    };
    let upstream_age = match headers.get("age") {
        Some(value) => delta_seconds(value).ok_or("age")?,
        None => 0,
    };
    let stored_at = Instant::now();
    // RFC 9111 §4.2.3. Charge transmission and body completion time using
    // the monotonic clock, and take the older estimate when Date differs.
    let delay = (crate::performance::now_ms() - timing.request_start).max(0.0) / 1000.0;
    let age = Duration::from_secs(upstream_age)
        .saturating_add(Duration::from_secs_f64(delay))
        .max(now.duration_since(date).unwrap_or_default());
    Ok((date, age, stored_at))
}

fn ensure_date(headers: &mut Headers, date: SystemTime) {
    // RFC 9110 §6.6.1. A response without Date acquires it on storage.
    if !headers.contains_key("date") {
        headers.append("date".to_owned(), httpdate::fmt_http_date(date));
    }
}

fn payload(headers: &Headers, body: &[u8], timing: &FetchTiming) -> Result<Payload, &'static str> {
    if body.len() > MAX_RESPONSE_BYTES {
        return Err("size");
    }
    if cookie_fields_present(headers) || other_stateful_fields_present(headers) {
        return Err("side-effect");
    }
    if headers.contains_key("content-range")
        || (matches!(timing.next_hop_protocol, "http/1.0" | "http/1.1")
            && !headers.contains_key("content-length")
            && !headers.contains_key("transfer-encoding"))
        || !supported_connection(headers)
    {
        return Err("framing");
    }
    if !supported_vary(headers) {
        return Err("vary");
    }
    let freshness = max_age(headers).ok_or("policy")?;
    let (date, age_at_storage, stored_at) = received_age(headers, timing)?;
    if age_at_storage >= freshness && validation::strong_etag(headers).is_none() {
        return Err("expired");
    }
    let mut stored = Headers::new();
    stored.status_message.clone_from(&headers.status_message);
    for (name, value) in headers.iter() {
        if !hop_by_hop_header(name) {
            stored.append(name.clone(), value.clone());
        }
    }
    ensure_date(&mut stored, date);
    Ok(Payload {
        peer_space: timing.peer_space,
        headers: stored,
        body: Arc::from(body),
        encoded_body_size: timing.encoded_body_size,
        freshness,
        age_at_storage,
        stored_at,
    })
}

pub(super) fn store(
    request: &Request,
    status: u16,
    headers: &Headers,
    body: &[u8],
    set_cookies: &[String],
    timing: &FetchTiming,
) {
    let access = &request.web.cache_access;
    let (Some(owner), Some(admission)) = (&access.owner, &access.admission) else {
        return;
    };
    let destination = admission.key.destination;
    let encoded = timing.encoded_body_size;
    let decoded = body.len();
    let candidate = if status != 200 {
        Err("status")
    } else if !set_cookies.is_empty() {
        Err("side-effect")
    } else {
        payload(headers, body, timing)
    };
    let payload = match candidate {
        Ok(payload) => payload,
        Err(reason) => {
            if let Some(selected) = &admission.conditional {
                let mut state = owner.0.lock().unwrap();
                selected.remove_if_current(&mut state, &admission.key);
            }
            trace("decline", destination, reason, encoded, decoded);
            return;
        }
    };
    let entry = Entry::new(admission, Arc::new(payload));
    let mut state = owner.0.lock().unwrap();
    if !admission.can_update(&state) || entry.bytes > MAX_BYTES {
        drop(state);
        trace(
            "decline",
            destination,
            "invalidated-or-budget",
            encoded,
            decoded,
        );
        return;
    }
    if let Some(index) = state
        .entries
        .iter()
        .position(|entry| entry.key == admission.key)
    {
        if state.entries[index].requested > admission.requested {
            return;
        }
        state.remove(index);
    }
    state.insert(entry);
    drop(state);
    trace("store", destination, "public", encoded, decoded);
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicUsize, Ordering};
    use tokio::io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader};

    pub(super) fn headers(control: &str) -> Headers {
        Headers::from([("cache-control".to_owned(), control.to_owned())])
    }

    pub(super) fn timing() -> FetchTiming {
        FetchTiming {
            request_start: crate::performance::now_ms(),
            next_hop_protocol: "h2",
            encoded_body_size: 2,
            decoded_body_size: 2,
            ..FetchTiming::new()
        }
    }

    pub(super) fn admit(request: &mut Request) {
        assert!(select(request, None, Some(false)).is_none());
        assert!(request.web.cache_access.admission.is_some());
    }

    fn endpoint(path: &str) -> Url {
        Url::parse(&format!("https://first.example{path}")).unwrap()
    }

    pub(super) fn resource(cache: &Arc<Cache>, path: &str) -> Request {
        let mut request = Request::subresource(
            endpoint(path),
            &endpoint("/"),
            "style",
            Some(CredentialsMode::Omit),
        );
        request.web.cache_access = Access::from_owner(cache.clone());
        request
    }

    #[test]
    fn local_network_cached_bodies_and_validators_respect_the_new_client() {
        use crate::http::AddressSpace::*;
        let base = Url::parse("http://paper.example/").unwrap();
        for age in [0, 3600] {
            let cache = Arc::new(Cache::default());
            let mut request = Request::subresource(
                base.join("screen.css").unwrap(),
                &base,
                "style",
                Some(CredentialsMode::Omit),
            );
            request.web.cache_access = Access::from_owner(cache);
            request.web.client_space = Some(Loopback);
            let mut fields = headers(&format!("public, max-age={age}"));
            fields.insert("etag".into(), r#""abc""#.into());
            let timing = FetchTiming {
                peer_space: Local,
                ..timing()
            };
            admit(&mut request);
            store(&request, 200, &fields, b"{}", &[], &timing);
            request.web.cache_access.clear_admission();
            // Rebinding that hostname does not give the new, public
            // initiator access to an entry stored by a private peer.
            request.web.client_space = Some(Public);
            assert!(select(&mut request, None, Some(false)).is_none());
            assert!(conditional_request(&request).is_none());
            request.web.client_space = Some(Local);
            let hit = select(&mut request, None, Some(false));
            assert_eq!(hit.is_some(), age > 0);
            assert_eq!(conditional_request(&request).is_some(), age == 0);
        }
    }

    fn public_response() -> Headers {
        headers("public, max-age=3600")
    }

    #[test]
    fn fresh_payload_charges_age_and_declines_ambiguous_or_side_effecting_fields() {
        let mut response = public_response();
        response.append("vary".into(), "aCcEpT-EnCoDiNg, Origin".into());
        response.append("age".into(), "2".into());
        let stored = payload(&response, b"ok", &timing()).unwrap();
        assert!(stored.age_at_storage >= Duration::from_secs(2));
        assert!(stored.headers.contains_key("date"));
        let later = stored.stored_at + Duration::from_secs(1);
        assert!(stored.age(later) >= Duration::from_secs(3));
        assert_eq!(
            stored
                .local_response(&endpoint("/a"), stored.age(later))
                .body,
            b"ok"
        );

        for control in [
            "max-age=3600",
            "public, max-age=0",
            "public, max-age=60, max-age=240",
            "public, max-age=60, no-store",
            "public, max-age=60, no-cache=\"Set-Cookie, X-Private\"",
            "public, max-age=60, private",
            "public, max-age=\"12",
            "public, max-age=-12",
        ] {
            assert!(
                payload(&headers(control), b"ok", &timing()).is_err(),
                "{control}"
            );
        }
        assert!(
            payload(
                &headers("PUBLIC, Max-Age=\"3600\", immutable"),
                b"ok",
                &timing()
            )
            .is_ok()
        );
        for (name, value) in [
            ("vary", "*"),
            ("vary", "Cookie"),
            ("vary", "X-Representation"),
            ("age", "3600"),
            ("age", "1, 2"),
            ("date", "Fri, 03 Apr 2020 14:21:13 GMT"),
            ("date", "unknown"),
            ("content-range", "bytes 0-1/9"),
            ("clear-site-data", "\"cache\""),
            ("set-cookie", "new=yes"),
            ("set-cookie2", "new2=yes"),
            ("www-authenticate", "Basic realm=\"test\""),
            ("connection", "content-type"),
        ] {
            let mut response = public_response();
            response.append(name.into(), value.into());
            assert!(
                payload(&response, b"ok", &timing()).is_err(),
                "{name}: {value}"
            );
        }
        let http1 = FetchTiming {
            next_hop_protocol: "http/1.1",
            ..timing()
        };
        let mut framed = public_response();
        assert!(payload(&framed, b"ok", &http1).is_err());
        framed.append("content-length".into(), "2".into());
        framed.append("connection".into(), "close".into());
        let stored = payload(&framed, b"ok", &http1).unwrap();
        assert!(!stored.headers.contains_key("connection"));
    }

    #[test]
    fn cache_key_uses_wire_origin_credentials_top_site_and_get_only() {
        let cache = Arc::new(Cache::default());
        let request = resource(&cache, "/asset#one");
        let key = Key::for_resource(&request, None).unwrap();
        assert_eq!(key.url, endpoint("/asset"));
        assert_ne!(Key::for_resource(&request, Some("null")).unwrap(), key);

        let mut other = request.clone();
        other.cookie_context.as_mut().unwrap().top_level_site = Some("https://example.net".into());
        assert!(Key::for_resource(&other, None).is_none());
        other.cookie_context.as_mut().unwrap().top_level_site = None;
        assert!(Key::for_resource(&other, None).is_none());

        for mode in [
            "no-store",
            "no-cache",
            "reload",
            "force-cache",
            "only-if-cached",
        ] {
            let mut bypass = request.clone();
            bypass.web.cache = mode;
            assert!(Key::for_resource(&bypass, None).is_none());
        }
        for header in [
            "authorization",
            "Range",
            "If-None-Match",
            "Cache-Control",
            "Pragma",
        ] {
            let mut bypass = request.clone();
            bypass.headers.push((header.into(), "test".into()));
            assert!(Key::for_resource(&bypass, None).is_none());
        }
        let mut same_origin = Request::subresource(
            endpoint("/asset"),
            &endpoint("/"),
            "style",
            Some(CredentialsMode::SameOrigin),
        );
        let mut omit = same_origin.clone();
        omit.fetch_policy.as_mut().unwrap().credentials = CredentialsMode::Omit;
        assert_ne!(
            Key::for_resource(&same_origin, None),
            Key::for_resource(&omit, None)
        );
        same_origin.method = "POST".into();
        assert!(Key::for_resource(&same_origin, None).is_none());

        let cross = Request::subresource(
            endpoint("/asset"),
            &Url::parse("https://other.example").unwrap(),
            "script",
            None,
        );
        assert!(Key::for_resource(&cross, None).is_none());
    }

    #[test]
    fn cross_origin_resource_policy_survives_http_cache_round_trip() {
        let cache = Arc::new(Cache::default());
        let mut response = public_response();
        response.append("cross-origin-resource-policy".into(), "same-origin".into());
        let mut request = resource(&cache, "/protected");
        admit(&mut request);
        store(&request, 200, &response, b"ok", &[], &timing());
        let mut second = resource(&cache, "/protected");
        let cached = select(&mut second, None, Some(false)).unwrap();
        let other = Url::parse("https://other.test").unwrap();
        assert!(!crate::http::cross_origin::permits_subresource(
            &other,
            &cached,
            true,
            crate::http::cross_origin::EmbedderPolicy::UnsafeNone,
            false,
            None,
        ));
        assert!(crate::http::cross_origin::permits_subresource(
            &other,
            &cached,
            false,
            crate::http::cross_origin::EmbedderPolicy::UnsafeNone,
            false,
            None,
        ));
    }

    #[test]
    fn invalidation_rejects_in_flight_old_responses_and_preserves_other_entries() {
        let cache = Arc::new(Cache::default());
        let response = public_response();
        let mut original = resource(&cache, "/asset");
        let mut other = resource(&cache, "/unrelated");
        let mut outstanding = resource(&cache, "/asset");
        outstanding
            .headers
            .push(("accept-language".into(), "fr".into()));
        for request in [&mut original, &mut other, &mut outstanding] {
            admit(request);
        }
        for request in [&original, &other] {
            store(request, 200, &response, b"ok", &[], &timing());
        }

        let mut mutation = resource(&cache, "/asset#fragment");
        mutation.method = "PATCH".into();
        unsafe_response(&mutation, 400);
        assert_eq!(cache.0.lock().unwrap().entries.len(), 2);
        unsafe_response(&mutation, 204);
        store(&outstanding, 200, &response, b"old", &[], &timing());
        let state = cache.0.lock().unwrap();
        assert_eq!(state.entries.len(), 1);
        assert_eq!(
            state.entries.front().unwrap().key.url,
            endpoint("/unrelated")
        );
    }

    #[test]
    fn preference_changes_block_an_old_admission_even_after_reenable() {
        let _lock = super::super::COOKIE_TEST_LOCK.lock().unwrap();
        let cache = Arc::new(Cache::default());
        let mut request = Request::subresource(
            endpoint("/asset"),
            &endpoint("/"),
            "style",
            Some(CredentialsMode::Include),
        );
        request.web.cache_access = Access::from_owner(cache.clone());
        admit(&mut request);
        let previous = super::super::cookies_enabled();
        super::super::set_cookies_enabled(!previous);
        super::super::set_cookies_enabled(previous);
        store(&request, 200, &public_response(), b"old", &[], &timing());
        assert!(cache.0.lock().unwrap().entries.is_empty());
        admit(&mut request);
        store(&request, 200, &public_response(), b"new", &[], &timing());
        assert_eq!(
            select(&mut request, None, Some(false)).unwrap().body,
            b"new"
        );
    }

    #[test]
    fn cache_evicts_by_entry_and_byte_bounds_with_recent_reads_preferred() {
        let cache = Arc::new(Cache::default());
        let response = public_response();
        for i in 0..MAX_ENTRIES {
            let mut request = resource(&cache, &format!("/small-{i}"));
            admit(&mut request);
            store(&request, 200, &response, b"ok", &[], &timing());
        }
        assert!(select(&mut resource(&cache, "/small-0"), None, Some(false)).is_some());
        let mut request = resource(&cache, "/extra");
        admit(&mut request);
        store(&request, 200, &response, b"ok", &[], &timing());
        {
            let state = cache.0.lock().unwrap();
            assert_eq!(state.entries.len(), MAX_ENTRIES);
            assert_eq!(state.entries.front().unwrap().key.url, endpoint("/small-2"));
        }

        let large = vec![b'x'; MAX_RESPONSE_BYTES];
        for i in 0..(MAX_BYTES / MAX_RESPONSE_BYTES + 1) {
            let mut request = resource(&cache, &format!("/large-{i}"));
            admit(&mut request);
            store(&request, 200, &response, &large, &[], &timing());
        }
        let state = cache.0.lock().unwrap();
        assert!(state.bytes <= MAX_BYTES);
        assert_eq!(
            state.bytes,
            state.entries.iter().map(|entry| entry.bytes).sum::<usize>()
        );
        assert!(
            state
                .entries
                .iter()
                .all(|entry| entry.key.url.path().starts_with("/large-"))
        );
    }

    /// Use the same navigation reservation and whole-body fallback as the
    /// native stylesheet loader, including fresh clients and profile owners.
    #[tokio::test]
    async fn native_style_reuses_public_bytes_across_documents_in_one_profile() {
        use crate::trust_js_backend::service_worker_fetch;
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let base = Url::parse(&format!("http://{}/", listener.local_addr().unwrap())).unwrap();
        let asset_requests = Arc::new(AtomicUsize::new(0));
        let seen = asset_requests.clone();
        let server = tokio::spawn(async move {
            while let Ok((io, _)) = listener.accept().await {
                let seen = seen.clone();
                tokio::spawn(async move {
                    let mut io = BufReader::new(io);
                    let mut request_line = String::new();
                    io.read_line(&mut request_line).await.unwrap();
                    let mut accept_language = "";
                    let mut request_headers = String::new();
                    let mut length = 0usize;
                    loop {
                        let mut line = String::new();
                        if io.read_line(&mut line).await.unwrap() == 0 || line == "\r\n" {
                            break;
                        }
                        if let Some(length_value) = line.strip_prefix("Content-Length:") {
                            length = length_value.trim().parse().unwrap();
                        }
                        request_headers.push_str(&line);
                    }
                    if let Some(value) = request_headers
                        .lines()
                        .find_map(|line| line.strip_prefix("Accept-Language:"))
                    {
                        accept_language = value.trim();
                    }
                    io.read_exact(&mut vec![0; length]).await.unwrap();
                    let incomplete = request_line.starts_with("GET /purge-incomplete ");
                    let mut fields = "Cache-Control: no-store\r\n";
                    let body = if request_line.starts_with("GET /asset.css ") {
                        fields = "Content-Type: text/css\r\nCache-Control: public, max-age=3600\r\nVary: Accept-Encoding, Accept-Language\r\n";
                        seen.fetch_add(1, Ordering::SeqCst);
                        if accept_language == "fr" {
                            "body { color: blue; }"
                        } else {
                            "body { color: green; }"
                        }
                    } else if incomplete || request_line.starts_with("GET /purge ") {
                        fields = "Clear-Site-Data: \"cache\"\r\n";
                        ""
                    } else {
                        "<!doctype html><link rel=stylesheet href=asset.css>"
                    };
                    let response = format!(
                        "HTTP/1.1 200 OK\r\nConnection: close\r\nContent-Length: {}\r\n{fields}\r\n{body}",
                        body.len() + usize::from(incomplete)
                    );
                    let _ = io.get_mut().write_all(response.as_bytes()).await;
                });
            }
        });
        let first = crate::js::WebStorage::default();
        let second = crate::js::WebStorage::default();

        for (storage, intent, language, hit, count) in [
            (
                &first,
                super::super::NavigationType::Navigate,
                "en",
                false,
                1,
            ),
            (
                &first,
                super::super::NavigationType::Navigate,
                "en",
                true,
                1,
            ),
            (
                &first,
                super::super::NavigationType::Navigate,
                "fr",
                false,
                2,
            ),
            (
                &first,
                super::super::NavigationType::Navigate,
                "fr",
                true,
                2,
            ),
            (
                &second,
                super::super::NavigationType::Navigate,
                "en",
                false,
                3,
            ),
            (&first, super::super::NavigationType::Reload, "en", false, 4),
            (
                &first,
                super::super::NavigationType::Navigate,
                "en",
                true,
                4,
            ),
        ] {
            let document_response = super::super::fetch_navigation_with_type(
                &base, None, None, storage, false, intent, "",
            )
            .await
            .unwrap();
            let client = document_response.service_client.unwrap();
            assert_eq!(
                client.client().peer_space(),
                crate::http::AddressSpace::Loopback
            );
            let mut request = Request::subresource(
                base.join("asset.css").unwrap(),
                &base,
                "style",
                Some(CredentialsMode::Omit),
            );
            request
                .headers
                .push(("Accept-Language".into(), language.into()));
            request.service_worker = service_worker_fetch::for_document(&client);
            let response = super::super::fetch(&request).await.unwrap();
            assert_eq!(response.status, 200);
            let expected = if language == "fr" {
                "body { color: blue; }"
            } else {
                "body { color: green; }"
            };
            assert_eq!(response.body, expected.as_bytes());
            let timing = response.timing.unwrap();
            assert_eq!(timing.http_cache_state == HttpCacheState::Local, hit);
            assert_eq!(
                timing.peer_space,
                crate::http::AddressSpace::Loopback,
                "the cached resource came from a local endpoint"
            );
            let data = timing.resource_data(request.url.as_str(), "link");
            assert_eq!(data["encodedBodySize"], expected.len());
            assert_eq!(data["decodedBodySize"], expected.len());
            assert_eq!(
                data["transferSize"],
                if hit { 0 } else { expected.len() + 300 }
            );
            assert_eq!(data["deliveryType"], if hit { "cache" } else { "" });
            if hit {
                assert!(response.headers.iter().any(|(name, _)| name == "age"));
                assert_eq!(data["nextHopProtocol"], "");
            }
            assert_eq!(asset_requests.load(Ordering::SeqCst), count);
        }

        let purge =
            super::super::fetch_navigation(&base.join("purge").unwrap(), None, None, &first, false)
                .await
                .unwrap();
        let mut request = Request::subresource(
            base.join("asset.css").unwrap(),
            &base,
            "style",
            Some(CredentialsMode::Omit),
        );
        request
            .headers
            .push(("Accept-Language".into(), "en".into()));
        let purge_client = purge.service_client.unwrap();
        request.service_worker = service_worker_fetch::for_document(&purge_client);
        let response = super::super::fetch(&request).await.unwrap();
        assert_eq!(
            response.timing.unwrap().http_cache_state,
            HttpCacheState::None
        );
        assert_eq!(asset_requests.load(Ordering::SeqCst), 5);
        let warm = super::super::fetch(&request).await.unwrap();
        assert_eq!(warm.timing.unwrap().http_cache_state, HttpCacheState::Local);
        assert_eq!(asset_requests.load(Ordering::SeqCst), 5);
        assert!(
            super::super::fetch_navigation(
                &base.join("purge-incomplete").unwrap(),
                None,
                None,
                &first,
                false
            )
            .await
            .is_err()
        );
        let response = super::super::fetch(&request).await.unwrap();
        assert_eq!(
            response.timing.unwrap().http_cache_state,
            HttpCacheState::None
        );
        assert_eq!(asset_requests.load(Ordering::SeqCst), 6);
        server.abort();
    }
}
