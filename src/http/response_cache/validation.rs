//! RFC 9111 §§3.2, 4.2.3 and 4.3.1–4.3.4. Validate one complete native
//! representation and merge only while its original cache entry is current.
use super::{
    Admission, Entry, FetchTiming, Headers, HttpCacheState, MAX_BYTES, Payload, Request, Response,
    State, cookie_fields_present, ensure_date, hop_by_hop_header, max_age,
    other_stateful_fields_present, received_age, supported_connection, supported_vary, trace,
};
use std::sync::{Arc, Weak};
use std::time::Instant;

/// RFC 9110 §8.8.3: an opaque-tag uses etagc, including comma, backslash,
/// and obs-text. It has no quoted-string escape processing. A combined
/// duplicate field contains interior quotes and consequently fails here.
pub(super) fn strong_etag(headers: &Headers) -> Option<&str> {
    let tag = headers.get("etag")?.trim_matches([' ', '\t']);
    let opaque = tag.strip_prefix('"')?.strip_suffix('"')?;
    opaque
        .chars()
        .all(|ch| matches!(ch, '\u{21}' | '\u{23}'..='\u{7e}' | '\u{80}'..='\u{ff}'))
        .then_some(tag)
}

#[derive(Clone)]
pub(super) struct Candidate {
    payload: Weak<Payload>,
    etag: String,
    last_modified: Option<String>,
}

impl std::fmt::Debug for Candidate {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("HttpCacheValidation")
            .finish_non_exhaustive()
    }
}

impl Candidate {
    pub(super) fn new(payload: &Arc<Payload>) -> Option<Self> {
        let etag = strong_etag(&payload.headers)?.to_owned();
        let last_modified = payload
            .headers
            .get("last-modified")
            .filter(|value| httpdate::parse_http_date(value).is_ok())
            .cloned();
        Some(Self {
            payload: Arc::downgrade(payload),
            etag,
            last_modified,
        })
    }

    fn index(&self, state: &State, key: &super::Key) -> Option<usize> {
        state.entries.iter().position(|entry| {
            entry.key == *key && std::ptr::eq(Arc::as_ptr(&entry.payload), self.payload.as_ptr())
        })
    }

    pub(super) fn remove_if_current(&self, state: &mut State, key: &super::Key) {
        if let Some(index) = self.index(state, key) {
            state.remove(index);
        }
    }
}

/// The generated fields belong to the network copy only. The service worker
/// saw the original request, and redirects continue with that same original.
pub(in crate::http) fn conditional_request(request: &Request) -> Option<Request> {
    let admission = request.web.cache_access.admission.as_ref()?;
    let selected = admission.conditional.as_ref()?;
    let mut conditional = request.clone();
    conditional
        .headers
        .push(("If-None-Match".into(), selected.etag.clone()));
    if let Some(last_modified) = &selected.last_modified {
        conditional
            .headers
            .push(("If-Modified-Since".into(), last_modified.clone()));
    }
    trace("validate", admission.key.destination, "etag", 0, 0);
    Some(conditional)
}

/// Both physical attempts run within the caller's one Fetch timeout. A raw
/// 304 exits transport only when validation could not build a usable 200.
pub(in crate::http) async fn revalidate_or_refetch(
    request: &mut Request,
    conditional: &Request,
    origin: Option<&str>,
) -> Result<Response, String> {
    let response = super::super::fetch_once_into(conditional, origin, None).await?;
    if response.status != 304 {
        return Ok(response);
    }
    discard_validation(request);
    super::super::fetch_once_into(request, origin, None).await
}

fn discard_validation(request: &mut Request) {
    let access = &mut request.web.cache_access;
    if let (Some(cache), Some(admission)) = (&access.owner, &mut access.admission)
        && let Some(selected) = admission.conditional.take()
    {
        let mut state = cache.0.lock().unwrap();
        selected.remove_if_current(&mut state, &admission.key);
        admission.requested = Instant::now();
        admission.invalidation = state.invalidation;
        drop(state);
        trace("retry", admission.key.destination, "validation", 0, 0);
    }
}

fn replaceable(name: &str) -> bool {
    !hop_by_hop_header(name)
        && !matches!(
            name,
            "content-length" | "content-encoding" | "set-cookie" | "set-cookie2"
        )
}

fn merged_headers(
    network: &Headers,
    original: &Payload,
    selected: &Candidate,
) -> Result<Headers, &'static str> {
    if strong_etag(network) != Some(selected.etag.as_str()) {
        return Err("validator");
    }
    if network.contains_key("content-range") || !supported_connection(network) {
        return Err("framing");
    }
    if other_stateful_fields_present(network) {
        return Err("side-effect");
    }
    // RFC 9110 §8.6 and RFC 9111 §3.2. The cached content is already decoded,
    // so retain its framing and coding metadata, rejecting a contradiction.
    if network.get("content-length").is_some_and(|value| {
        super::super::parse_content_length(value) != Ok(Some(original.encoded_body_size))
    }) || network.get("content-encoding").is_some_and(|value| {
        original
            .headers
            .get("content-encoding")
            .is_none_or(|coding| !value.eq_ignore_ascii_case(coding))
    }) {
        return Err("representation");
    }

    let mut merged = Headers::new();
    merged
        .status_message
        .clone_from(&original.headers.status_message);
    for (name, value) in original.headers.iter() {
        if !matches!(name.as_str(), "age" | "date")
            && (!replaceable(name) || !network.contains_key(name))
        {
            merged.append(name.clone(), value.clone());
        }
    }
    for (name, value) in network.iter() {
        if replaceable(name) {
            merged.append(name.clone(), value.clone());
        }
    }
    Ok(merged)
}

fn updated_payload(
    network: &Headers,
    timing: &FetchTiming,
    original: &Payload,
    selected: &Candidate,
) -> Result<(Arc<Payload>, bool), &'static str> {
    let mut headers = merged_headers(network, original, selected)?;
    let (date, age_at_storage, stored_at) = received_age(network, timing)?;
    ensure_date(&mut headers, date);
    // Validation establishes this request's representation even when the
    // new policy forbids retention. Wire cookies were processed once above
    // the merge and are absent from the retained response.
    let freshness = max_age(&headers);
    let retain = freshness.is_some() && supported_vary(&headers) && !cookie_fields_present(network);
    Ok((
        Arc::new(Payload {
            headers,
            // RFC 9111 §4.3.4 updates headers. The reused representation
            // retains its own response address space.
            peer_space: original.peer_space,
            body: original.body.clone(),
            encoded_body_size: original.encoded_body_size,
            freshness: freshness.unwrap_or_default(),
            age_at_storage,
            stored_at,
        }),
        retain,
    ))
}

fn commit_validation(
    state: &mut State,
    admission: &Admission,
    selected: &Candidate,
    replacement: Option<Entry>,
) -> Option<()> {
    if !admission.can_update(state) {
        return None;
    }
    let index = selected.index(state, &admission.key)?;
    state.remove(index);
    if let Some(entry) = replacement {
        state.insert(entry);
    }
    Some(())
}

pub(in crate::http) fn validated_response(
    request: &Request,
    headers: &Headers,
    timing: &FetchTiming,
) -> Option<Response> {
    let access = &request.web.cache_access;
    let cache = access.owner.as_ref()?;
    let admission = access.admission.as_ref()?;
    let selected = admission.conditional.as_ref()?;
    let original = selected.payload.upgrade()?;
    let (updated, retain) = match updated_payload(headers, timing, &original, selected) {
        Ok(result) => result,
        Err(reason) => {
            trace("decline", admission.key.destination, reason, 0, 0);
            return None;
        }
    };
    let replacement = retain
        .then(|| Entry::new(admission, updated.clone()))
        .filter(|entry| entry.bytes <= MAX_BYTES);
    {
        let mut state = cache.0.lock().unwrap();
        commit_validation(&mut state, admission, selected, replacement)?;
    }

    let mut timing = timing.clone();
    timing.http_cache_state = HttpCacheState::Validated;
    trace(
        "hit",
        admission.key.destination,
        "validated",
        updated.encoded_body_size,
        updated.body.len(),
    );
    Some(updated.response(&request.url, updated.age(Instant::now()), timing))
}

#[cfg(test)]
mod tests {
    use super::super::tests::{admit, headers, resource, timing};
    use super::super::{Cache, select, store, unsafe_response};
    use super::*;

    fn validation_headers(tag: &str, policy: &str) -> Headers {
        let mut headers = headers(policy);
        headers.append("etag".into(), tag.to_owned());
        headers
    }

    #[test]
    fn entity_tags_are_strong_opaque_and_singular() {
        for tag in [r#""abc""#, r#""a,\b""#, r#""""#, "\"\u{ff}\""] {
            assert_eq!(
                strong_etag(&validation_headers(tag, "public, max-age=0")),
                Some(tag)
            );
        }
        for tag in [
            r#"W/"abc""#,
            r#""a b""#,
            r#""a","a""#,
            r#""a\"b""#,
            "empty",
            "\"\u{7f}\"",
            "\"\u{100}\"",
        ] {
            assert!(strong_etag(&validation_headers(tag, "public, max-age=0")).is_none());
        }
        let mut repeated = validation_headers(r#""same""#, "public, max-age=0");
        repeated.append("etag".into(), r#""same""#.into());
        assert!(strong_etag(&repeated).is_none());
    }

    #[test]
    fn validates_one_body_with_fresh_age_and_new_header_lists() {
        let cache = Arc::new(Cache::default());
        let mut request = resource(&cache, "/style.css");
        let tag = r#""sha,\test""#;
        let modified = "Wed, 21 Oct 2015 07:28:00 GMT";
        let mut original = validation_headers(tag, "public, max-age=0, must-revalidate");
        for (name, value) in [
            ("content-length", "41"),
            ("content-encoding", "gzip"),
            ("age", "500"),
            ("last-modified", modified),
            ("vary", "Accept-Encoding"),
            ("x-retained", "same"),
            ("x-evidence", "old one"),
            ("x-evidence", "old two"),
        ] {
            original.append(name.into(), value.into());
        }
        admit(&mut request);
        let original_timing = FetchTiming {
            peer_space: crate::http::AddressSpace::Loopback,
            encoded_body_size: 41,
            ..timing()
        };
        store(&request, 200, &original, b"body", &[], &original_timing);
        admit(&mut request);
        let conditional = conditional_request(&request).unwrap();
        assert!(
            conditional
                .headers
                .iter()
                .any(|(name, value)| name == "If-None-Match" && value == tag)
        );
        assert!(
            conditional
                .headers
                .iter()
                .any(|(name, value)| name == "If-Modified-Since" && value == modified)
        );
        assert!(
            !request
                .headers
                .iter()
                .any(|(name, _)| name.eq_ignore_ascii_case("if-none-match"))
        );

        let mut valid = validation_headers(tag, "public, max-age=600");
        for (name, value) in [
            ("content-length", "41"),
            ("content-encoding", "GZIP"),
            ("x-evidence", "current one"),
            ("x-evidence", "current two"),
            ("vary", "Accept-Encoding, Accept-Language"),
            ("content-type", "text/css"),
        ] {
            valid.append(name.into(), value.into());
        }
        let network = FetchTiming {
            resource_timing_allowed: true,
            resource_body_exposed: true,
            resource_response_status: 200,
            encoded_body_size: 0,
            decoded_body_size: 0,
            ..timing()
        };
        for (name, value) in [
            ("etag", r#"W/"sha,\test""#),
            ("etag", r#""unrelated""#),
            ("etag", ""),
            ("content-length", "0"),
            ("content-encoding", "br"),
            ("content-range", "bytes 0-2/4"),
            ("age", "unknown"),
        ] {
            let mut invalid = valid.clone();
            invalid.insert(name.into(), value.into());
            assert!(validated_response(&conditional, &invalid, &network).is_none());
        }
        let response = validated_response(&conditional, &valid, &network).unwrap();
        assert_eq!(
            response.timing.as_ref().unwrap().peer_space,
            crate::http::AddressSpace::Loopback
        );
        assert_eq!(response.status, 200);
        assert_eq!(response.body, b"body");
        assert_eq!(response.content_type, "text/css");
        let values = |name| {
            response
                .headers
                .iter()
                .filter(|(key, _)| key == name)
                .map(|(_, value)| value.as_str())
                .collect::<Vec<_>>()
        };
        assert_eq!(values("content-encoding"), ["gzip"]);
        assert_eq!(values("content-length"), ["41"]);
        assert_eq!(values("x-retained"), ["same"]);
        assert_eq!(values("x-evidence"), ["current one", "current two"]);
        assert!(values("age")[0].parse::<u64>().unwrap() < 500);
        let report = response
            .timing
            .unwrap()
            .resource_data(request.url.as_str(), "link");
        assert_eq!(report["transferSize"], 300);
        assert_eq!(report["encodedBodySize"], 41);
        assert_eq!(report["decodedBodySize"], 4);
        assert_eq!(report["deliveryType"], "cache");
        assert_eq!(report["nextHopProtocol"], "h2");
        let local = select(&mut request, None, Some(false)).unwrap();
        assert_eq!(local.body, b"body");
        assert_eq!(
            local.timing.unwrap().http_cache_state,
            HttpCacheState::Local
        );
    }

    #[test]
    fn valid_body_can_finish_once_under_a_new_storage_restriction() {
        for (name, value) in [
            ("vary", "*"),
            ("vary", "Unsupported-Variant"),
            ("cache-control", "no-store"),
            ("cache-control", "no-cache"),
            ("set-cookie2", "example=placeholder"),
        ] {
            let cache = Arc::new(Cache::default());
            let mut request = resource(&cache, "/style.css");
            let original = validation_headers(r#""etag""#, "public, max-age=0");
            admit(&mut request);
            store(&request, 200, &original, b"ok", &[], &timing());
            admit(&mut request);
            let mut response_headers = original;
            response_headers.insert(name.into(), value.into());
            let response = validated_response(&request, &response_headers, &timing()).unwrap();
            assert_eq!(response.body, b"ok");
            assert!(
                !response
                    .headers
                    .iter()
                    .any(|(name, _)| name.starts_with("set-cookie"))
            );
            assert!(select(&mut request, None, Some(false)).is_none());
            assert!(conditional_request(&request).is_none());
        }
    }

    #[test]
    fn a_late_validation_cannot_refresh_a_replaced_or_removed_entry() {
        let tag = r#""initial""#;
        let original = validation_headers(tag, "public, max-age=0");
        let freshening = validation_headers(tag, "public, max-age=3600");
        let replacement = validation_headers(r#""new""#, "public, max-age=3600");
        for mutation in ["newer-200", "unsafe", "eviction"] {
            let cache = Arc::new(Cache::default());
            let mut first = resource(&cache, "/style.css");
            admit(&mut first);
            store(&first, 200, &original, b"old", &[], &timing());
            admit(&mut first);
            let held_old = cache.0.lock().unwrap().entries[0].payload.clone();
            match mutation {
                "newer-200" => {
                    let mut second = resource(&cache, "/style.css");
                    admit(&mut second);
                    store(&second, 200, &replacement, b"new", &[], &timing());
                    assert_eq!(
                        first
                            .web
                            .cache_access
                            .admission
                            .as_ref()
                            .unwrap()
                            .invalidation,
                        cache.0.lock().unwrap().invalidation,
                    );
                }
                "unsafe" => {
                    let mut post = resource(&cache, "/style.css");
                    post.method = "POST".into();
                    unsafe_response(&post, 204);
                }
                "eviction" => {
                    cache.0.lock().unwrap().remove(0);
                }
                _ => unreachable!(),
            }
            // Even an upgraded handle cannot authorize reuse once the
            // entry has left the cache.
            assert_eq!(&*held_old.body, b"old");
            assert!(validated_response(&first, &freshening, &timing()).is_none());
            discard_validation(&mut first);
            let result = select(&mut first, None, Some(false));
            if mutation == "newer-200" {
                assert_eq!(result.unwrap().body, b"new");
            } else {
                assert!(result.is_none());
            }
        }
    }

    #[tokio::test]
    async fn native_conditional_get_follows_the_wire_state_machine() {
        use crate::http::{CredentialsMode, NavigationType, fetch, fetch_navigation_with_type};
        use crate::trust_js_backend::service_worker_fetch::for_document;
        use std::sync::Mutex;
        use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};

        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let base = url::Url::parse(&format!("http://{}/", listener.local_addr().unwrap())).unwrap();
        let requests = Arc::new(Mutex::new(
            Vec::<(String, Option<String>, Option<String>)>::new(),
        ));
        let observed = requests.clone();
        let server = tokio::spawn(async move {
            while let Ok((socket, _)) = listener.accept().await {
                let observed = observed.clone();
                tokio::spawn(async move {
                    let mut socket = BufReader::new(socket);
                    let mut line = String::new();
                    socket.read_line(&mut line).await.unwrap();
                    let path = line.split_ascii_whitespace().nth(1).unwrap().to_owned();
                    let mut etag = None;
                    let mut modified = None;
                    loop {
                        line.clear();
                        if socket.read_line(&mut line).await.unwrap() == 0 || line == "\r\n" {
                            break;
                        }
                        if let Some((name, value)) = line.split_once(':') {
                            if name.eq_ignore_ascii_case("if-none-match") {
                                etag = Some(value.trim().to_owned());
                            } else if name.eq_ignore_ascii_case("if-modified-since") {
                                modified = Some(value.trim().to_owned());
                            }
                        }
                    }
                    let count = {
                        let mut observed = observed.lock().unwrap();
                        let count = 1 + observed
                            .iter()
                            .filter(|(target, _, _)| *target == path)
                            .count();
                        observed.push((path.clone(), etag, modified));
                        count
                    };
                    let (status, header, payload) = match (path.as_str(), count) {
                        ("/main.css", 1) => (
                            "200 OK",
                            "Cache-Control: public, max-age=0\r\nETag: \"first\"\r\nLast-Modified: Wed, 21 Oct 2015 07:28:00 GMT\r\n",
                            "body{color:blue}",
                        ),
                        ("/main.css", 2) => (
                            "200 OK",
                            "Cache-Control: public, max-age=0\r\nETag: \"second\"\r\n",
                            "body{color:green}",
                        ),
                        ("/main.css", 3) => (
                            "304 Not Modified",
                            "Cache-Control: public, max-age=3600\r\nETag: \"second\"\r\n",
                            "",
                        ),
                        ("/main.css", 4) => (
                            "200 OK",
                            "Cache-Control: public, max-age=3600\r\nETag: \"no-store-request\"\r\n",
                            "body{color:red}",
                        ),
                        ("/main.css", 5) => (
                            "200 OK",
                            "Cache-Control: public, max-age=3600\r\nETag: \"reload\"\r\n",
                            "body{color:orange}",
                        ),
                        ("/main.css", 6) => ("304 Not Modified", "ETag: \"reload\"\r\n", ""),
                        ("/recovery.css", 1) | ("/redirect.css", 1) => (
                            "200 OK",
                            "Cache-Control: public, max-age=0\r\nETag: \"initial\"\r\n",
                            "body{color:blue}",
                        ),
                        ("/recovery.css", 2) => ("304 Not Modified", "ETag: \"wrong\"\r\n", ""),
                        ("/recovery.css", 3) => (
                            "200 OK",
                            "Cache-Control: public, max-age=3600\r\nETag: \"recovered\"\r\n",
                            "body{color:green}",
                        ),
                        ("/redirect.css", 2) => ("302 Found", "Location: /target.css\r\n", ""),
                        ("/target.css", 1) => {
                            ("200 OK", "Cache-Control: no-store\r\n", "body{color:pink}")
                        }
                        ("/", _) => ("200 OK", "Cache-Control: no-store\r\n", "<!doctype html>"),
                        _ => ("500 Unexpected Request", "", ""),
                    };
                    let size = if status.starts_with("304") {
                        String::new()
                    } else {
                        format!("Content-Length: {}\r\n", payload.len())
                    };
                    let head = format!(
                        "HTTP/1.1 {status}\r\nConnection: close\r\nContent-Type: text/css\r\n{size}{header}\r\n"
                    );
                    let response = head + payload;
                    let _ = socket.get_mut().write_all(response.as_bytes()).await;
                });
            }
        });
        let profile = crate::js::WebStorage::default();
        let page = fetch_navigation_with_type(
            &base,
            None,
            None,
            &profile,
            false,
            NavigationType::Navigate,
            "",
        )
        .await
        .unwrap()
        .service_client
        .unwrap();
        let reload_page = fetch_navigation_with_type(
            &base,
            None,
            None,
            &profile,
            false,
            NavigationType::Reload,
            "",
        )
        .await
        .unwrap()
        .service_client
        .unwrap();
        let style = |path| {
            Request::subresource(
                base.join(path).unwrap(),
                &base,
                "style",
                Some(CredentialsMode::Omit),
            )
        };
        let mut request = style("main.css");
        request.service_worker = for_document(&page);
        for (body, state) in [
            ("body{color:blue}", HttpCacheState::None),
            ("body{color:green}", HttpCacheState::None),
            ("body{color:green}", HttpCacheState::Validated),
            ("body{color:green}", HttpCacheState::Local),
        ] {
            let response = fetch(&request).await.unwrap();
            assert_eq!(response.status, 200);
            assert_eq!(response.body, body.as_bytes());
            let timing = response.timing.unwrap();
            assert_eq!(timing.http_cache_state, state);
            assert_eq!(
                timing.resource_data(request.url.as_str(), "link")["transferSize"],
                match state {
                    HttpCacheState::Local => 0,
                    HttpCacheState::Validated => 300,
                    HttpCacheState::None => body.len() + 300,
                }
            );
        }

        let mut no_store = request.clone();
        no_store.web.cache = "no-store";
        let bypassed = fetch(&no_store).await.unwrap();
        assert_eq!(bypassed.body, b"body{color:red}");
        assert_eq!(
            bypassed.timing.unwrap().http_cache_state,
            HttpCacheState::None
        );
        let still_local = fetch(&request).await.unwrap();
        assert_eq!(still_local.body, b"body{color:green}");
        assert_eq!(
            still_local.timing.unwrap().http_cache_state,
            HttpCacheState::Local
        );

        let mut reload = request.clone();
        reload.service_worker = for_document(&reload_page);
        let reloaded = fetch(&reload).await.unwrap();
        assert_eq!(reloaded.body, b"body{color:orange}");
        assert_eq!(
            reloaded.timing.unwrap().http_cache_state,
            HttpCacheState::None
        );

        let mut explicit = request.clone();
        explicit
            .headers
            .push(("If-None-Match".into(), "\"reload\"".into()));
        let status = fetch(&explicit).await.unwrap();
        assert_eq!(status.status, 304);
        assert!(status.body.is_empty());
        assert_eq!(
            status.timing.unwrap().http_cache_state,
            HttpCacheState::None
        );

        let mut recovery = style("recovery.css");
        recovery.service_worker = for_document(&page);
        assert_eq!(fetch(&recovery).await.unwrap().body, b"body{color:blue}");
        assert_eq!(fetch(&recovery).await.unwrap().body, b"body{color:green}");
        let local_recovery = fetch(&recovery).await.unwrap();
        assert_eq!(local_recovery.body, b"body{color:green}");
        assert_eq!(
            local_recovery.timing.unwrap().http_cache_state,
            HttpCacheState::Local
        );

        let mut redirect = style("redirect.css");
        redirect.service_worker = for_document(&page);
        assert_eq!(fetch(&redirect).await.unwrap().body, b"body{color:blue}");
        let redirected = fetch(&redirect).await.unwrap();
        assert_eq!(redirected.url.path(), "/target.css");
        assert_eq!(redirected.body, b"body{color:pink}");

        let requests = requests.lock().unwrap();
        let validators = |path| {
            requests
                .iter()
                .filter(|(seen, _, _)| seen == path)
                .map(|(_, tag, changed)| (tag.as_deref(), changed.as_deref()))
                .collect::<Vec<_>>()
        };
        assert_eq!(
            validators("/main.css"),
            [
                (None, None),
                (Some("\"first\""), Some("Wed, 21 Oct 2015 07:28:00 GMT")),
                (Some("\"second\""), None),
                (None, None),
                (None, None),
                (Some("\"reload\""), None),
            ]
        );
        assert_eq!(
            validators("/recovery.css"),
            [(None, None), (Some("\"initial\""), None), (None, None)]
        );
        assert_eq!(
            validators("/redirect.css"),
            [(None, None), (Some("\"initial\""), None)]
        );
        assert_eq!(validators("/target.css"), [(None, None)]);
        server.abort();
    }
}
