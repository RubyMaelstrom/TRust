//! Fetch #override-fetch and #potentially-override-response-for-a-request.
//! User-agent policy for subresources. Check the actual client, destination
//! and current URL on every hop before the service worker or network sees it.
//! A blocked request fails locally. Never supply a replacement script, send
//! the URL to a reputation service, or rewrite a signed resource URL.
//!
//! Both subscriptions are compiled together by build.rs. The matcher is
//! process-wide and thread-safe. It keeps rules, not a browsing history.

use std::borrow::Cow;
use std::sync::OnceLock;

use adblock::Engine;
use url::{Host, Position, Url};

pub(crate) fn enabled() -> bool {
    static ENABLED: OnceLock<bool> = OnceLock::new();
    *ENABLED.get_or_init(|| {
        std::env::var_os("TRUST_CONTENT_BLOCKING").as_deref() != Some("off".as_ref())
    })
}

struct Resolver;
impl adblock::url_parser::ResolvesDomain for Resolver {
    fn get_host_domain(&self, host: &str) -> (usize, usize) {
        let domain = super::site_domain(host);
        (host.len() - domain.len(), host.len())
    }
}

pub(crate) fn engine() -> &'static Engine {
    static FILTERS: OnceLock<Engine> = OnceLock::new();
    FILTERS.get_or_init(|| {
        // Network requests are preparsed. Page-specific hiding exceptions
        // also need a resolver for URLs parsed by the engine itself.
        let _ = adblock::url_parser::set_domain_resolver(Box::new(Resolver));
        load_index(include_bytes!(concat!(
            env!("OUT_DIR"),
            "/content-filter.dat"
        )))
    })
}

fn load_index(data: &[u8]) -> Engine {
    let mut filters = Engine::default();
    filters
        .deserialize(data)
        .expect("embedded content filter index must match its build-time codec");
    filters
}

/// Ad and tracker hosts blocked for subresource requests. A rule covers the
/// host and its subdomains. Blocking the VAST ad tag lets the player handle
/// an unavailable ad before it selects or downloads the pre-roll media.
const AD_TRACKER_HOSTS: &[&str] = &[
    "tsyndicate.com",
    "youradexchange.com",
    "rokavitynagejy.com",
    "ad.twinrdengine.com",
    "magsrv.com",
    "pemsrv.com",
    "exoclick.com",
    "exosrv.com",
    "doubleclick.net",
    "googlesyndication.com",
    "googletagservices.com",
    "googletagmanager.com",
    "google-analytics.com",
    "adservice.google.com",
    "amazon-adsystem.com",
    "adnxs.com",
    "criteo.com",
    "taboola.com",
    "outbrain.com",
    "scorecardresearch.com",
    "quantserve.com",
    "moatads.com",
    "popads.net",
    "popcash.net",
    "propellerads.com",
    "juicyads.com",
    "trafficjunky.net",
    "adsterra.com",
];

pub(crate) fn blocked_host(url: &Url) -> bool {
    if !enabled() {
        return false;
    }
    let Some(Host::Domain(host)) = url.host() else {
        return false;
    };
    // HTTP(S) URL parsing already lowercases the domain.
    let host = host.trim_end_matches('.');
    AD_TRACKER_HOSTS.iter().any(|&rule| {
        host.strip_suffix(rule)
            .is_some_and(|prefix| prefix.is_empty() || prefix.ends_with('.'))
    })
}

/// An ad zone may move between delivery domains. Recognize the ad decision
/// endpoint, not a player library, a URL inside a query value, or the media
/// URL itself. An unavailable VAST request leaves ad fallback and content
/// selection to the player (IAB VAST 4.3 §§2.3.6 and 3).
fn video_ad_tag(url: &Url) -> bool {
    let path = url.path().trim_end_matches('/');
    let Some((prefix, last)) = path.rsplit_once('/') else {
        return false;
    };
    if last.eq_ignore_ascii_case("vast") || last.eq_ignore_ascii_case("vmap") {
        if let Some((parent, zone)) = prefix.rsplit_once('/')
            && !zone.is_empty()
            && parent
                .rsplit('/')
                .next()
                .is_some_and(|s| s.eq_ignore_ascii_case("do2"))
        {
            return true;
        }
    } else if !["vast.php", "vast.xml", "vast.aspx", "vmap.xml", "adraw"]
        .iter()
        .any(|name| last.eq_ignore_ascii_case(name))
    {
        return false;
    }
    if prefix.rsplit('/').next().is_some_and(|part| {
        ["ads", "adserver", "adtag", "preroll"]
            .iter()
            .any(|name| part.eq_ignore_ascii_case(name))
    }) {
        return true;
    }
    url.query().is_some_and(|query| {
        query.split('&').take(64).any(|pair| {
            pair.split_once('=').is_some_and(|(key, value)| {
                !value.is_empty()
                    && [
                        "zone",
                        "zoneid",
                        "idzone",
                        "zid",
                        "adunit",
                        "ad_unit",
                        "adslot",
                        "ad_type",
                        "vast_version",
                    ]
                    .iter()
                    .any(|name| key.eq_ignore_ascii_case(name))
            })
        })
    })
}

fn request_type(destination: &str, beacon: bool) -> &'static str {
    match destination {
        "image" => "image",
        "style" | "xslt" => "stylesheet",
        "script" | "worker" | "sharedworker" | "serviceworker" | "audioworklet"
        | "paintworklet" => "script",
        "audio" | "video" | "track" => "media",
        "frame" | "iframe" => "subdocument",
        "object" | "embed" => "object",
        "font" => "font",
        "report" => "csp_report",
        "empty" | "" if beacon => "beacon",
        "empty" | "" => "xmlhttprequest",
        _ => "other",
    }
}

/// Match the wire URL without credentials or fragment. Fetch's origin,
/// cookies, redirect taint and CSP all use the original URLs independently.
/// Treat a final DNS dot as an alias for blocking, never for granting access.
fn match_url<'a>(url: &'a Url, host: &str) -> Cow<'a, str> {
    // Bound the temporary lowercase URL, token vector and regex work on
    // very long queries. The authority and beginning of the path always
    // participate. Special URLs parsed by url have ASCII serialization.
    const LIMIT: usize = 64 * 1024;
    let bounded = |s: &'a str| &s[..s.floor_char_boundary(LIMIT)];
    if url.username().is_empty() && url.password().is_none() && url.host_str() == Some(host) {
        Cow::Borrowed(bounded(&url[..Position::AfterQuery]))
    } else {
        let suffix = bounded(&url[Position::AfterHost..Position::AfterQuery]);
        Cow::Owned(format!("{}://{host}{suffix}", url.scheme()))
    }
}

/// A page's own URL supplies any selector exceptions. Do not give
/// matching code credentials or fragments.
pub(crate) fn cosmetic_key(url: &Url) -> Cow<'_, str> {
    let host = url.host_str().unwrap_or("").trim_end_matches('.');
    match_url(url, host)
}

fn matches(url: &Url, client: Option<&Url>, kind: &str, method: &str) -> bool {
    check(engine(), url, client, kind, method)
}

fn check(filters: &Engine, url: &Url, client: Option<&Url>, kind: &str, method: &str) -> bool {
    let Some(host) = url.host_str() else {
        return false;
    };
    let host = host.trim_end_matches('.');
    if host.is_empty() {
        return false;
    }
    let source = client
        .and_then(Url::host_str)
        .unwrap_or("")
        .trim_end_matches('.');
    let third_party = host != source && super::site_domain(host) != super::site_domain(source);
    let wire = match_url(url, host);
    let input =
        adblock::request::Request::preparsed(&wire, host, source, kind, third_party, method);
    filters.check_network_request(&input).should_block()
}

/// HTML #the-rules-for-choosing-a-navigable. Consult only the explicit
/// new-window rules before allocating a traversable or consuming the
/// gesture. Address-bar navigation and existing targets take no part.
pub(crate) fn popup(url: &Url, client: &Url, method: &str) -> bool {
    static POPUPS: OnceLock<Engine> = OnceLock::new();
    if !enabled() || !matches!(url.scheme(), "http" | "https") {
        return false;
    }
    let filters = POPUPS.get_or_init(|| {
        load_index(include_bytes!(concat!(
            env!("OUT_DIR"),
            "/popup-filter.dat"
        )))
    });
    check(filters, url, Some(client), "document", method)
}

pub(super) fn blocked(request: &super::Request) -> bool {
    let Some(metadata) = request.fetch_metadata else {
        return false;
    };
    if metadata.destination == "document" {
        // Fetch #http-redirect-fetch uses the same request and client for
        // the entire chain. Recheck the actual destination at each hop,
        // including the first assignment into an auxiliary about:blank.
        return request.web.new_window
            && request
                .origin_client()
                .is_some_and(|client| popup(&request.url, client, &request.method));
    }
    if !enabled() || !matches!(request.url.scheme(), "http" | "https") {
        return false;
    }
    let kind = request_type(metadata.destination, request.web.beacon);
    blocked_host(&request.url)
        || (matches!(kind, "xmlhttprequest" | "media" | "subdocument" | "object")
            && video_ad_tag(&request.url))
        || matches(&request.url, request.origin_client(), kind, &request.method)
}

/// WebSockets #concept-websocket-establish uses a dedicated transport.
/// Its opening handshake must make the same decision before DNS or TLS.
pub(crate) fn websocket(url: &Url, client: &Url) -> bool {
    enabled() && (blocked_host(url) || matches(url, Some(client), "websocket", "GET"))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn url(value: &str) -> Url {
        Url::parse(value).unwrap()
    }

    #[test]
    fn content_filter_covers_rotating_video_decisions_but_keeps_the_player() {
        let page = url("https://www.erome.com/");
        for ad in [
            "https://tsyndicate.com/do2/zone/vast",
            "https://ad.twinrdengine.com/adraw?zone=1",
            "https://youradexchange.com/video/select.php",
            "https://edge.YOURADEXCHANGE.COM./video/select.php",
            "https://cdn.example.test/do2/new-zone/vast",
            "https://pool.example.test/api/Do2/41/VAST/?key=value",
            "https://pool.example.test/api/vast.php?zoneid=55",
            "https://pool.example.test/preroll/vast.xml",
        ] {
            assert!(
                blocked(&super::super::Request::subresource(
                    url(ad),
                    &page,
                    "empty",
                    None
                )),
                "{ad}"
            );
        }
        for (dest, allowed) in [
            ("script", "https://www.erome.com/js/video-js.js"),
            ("script", "https://www.erome.com/videojs/vastpro.js"),
            ("script", "https://www.erome.com/videojs/nuevo.min.js"),
            ("video", "https://v104.erome.com/album/video.mp4"),
            ("video", "https://media.example.test/vast-scenery.mp4"),
            ("empty", "https://api.example.test/video/select.php"),
            ("empty", "https://api.example.test/articles/vast?title=zone"),
            (
                "empty",
                "https://api.example.test/docs?name=youradexchange.com",
            ),
            ("empty", "https://youradexchange.com.publisher.test/api"),
            ("empty", "https://notyouradexchange.com/api"),
        ] {
            assert!(
                !blocked(&super::super::Request::subresource(
                    url(allowed),
                    &page,
                    dest,
                    None
                )),
                "{allowed}"
            );
        }
    }

    #[test]
    fn content_filter_applies_subscriptions_to_the_real_client_and_destination() {
        let page = url("https://news.publisher.example/");
        let local = url("https://www.hotjar.com/");
        assert!(matches(
            &url("https://api.hotjar.com/"),
            Some(&page),
            "script",
            "GET"
        ));
        assert!(!matches(
            &url("https://api.hotjar.com/"),
            Some(&local),
            "script",
            "GET"
        ));
        assert!(matches(
            &url("https://cdn.adform.net./"),
            Some(&page),
            "media",
            "GET"
        ));
        assert!(matches(
            &url("https://www.facebook.com/tr/?id=0"),
            Some(&page),
            "beacon",
            "POST"
        ));
        assert!(matches(
            &url("https://a.clarity.ms/collect"),
            Some(&page),
            "image",
            "GET"
        ));
        assert!(websocket(&url("wss://example.duckdns.org/ws"), &page));
        assert!(!websocket(&url("wss://chat.publisher.example/ws"), &page));
        assert_eq!(request_type("empty", false), "xmlhttprequest");
        assert_eq!(request_type("empty", true), "beacon");
        assert_eq!(request_type("iframe", false), "subdocument");
        assert_eq!(request_type("video", false), "media");
        assert_eq!(request_type("sharedworker", false), "script");
    }

    #[test]
    fn content_filter_uses_bounded_wire_urls_without_credentials_or_fragment() {
        let ordinary = url("https://media.test/movie#player");
        assert!(matches!(
            match_url(&ordinary, "media.test"),
            Cow::Borrowed(_)
        ));
        let private = url("https://user:secret@media.test.:8443/movie?container=mp4#time");
        assert_eq!(
            match_url(&private, "media.test"),
            "https://media.test:8443/movie?container=mp4"
        );
        let long = url(&format!("https://media.test/?q={}", "a".repeat(500_000)));
        assert!(match_url(&long, "media.test").len() <= 64 * 1024);
        assert!(!video_ad_tag(&url(
            "https://example.test/player?next=/do2/tag/vast"
        )));
        assert!(!video_ad_tag(&url(
            "https://example.test/player?next=/vast.php?zoneid=1"
        )));
    }

    #[test]
    fn content_filter_popup_rules_have_their_own_exceptions() {
        let page = url("https://publisher.test/");
        let blocked = |s: &str| popup(&url(s), &page, "GET");
        assert!(blocked("https://youradexchange.com/video/select.php"));
        assert!(blocked("https://ad.doubleclick.net/banner"));
        assert!(!blocked(
            "https://ad.doubleclick.net/clk?ref=ad&destinationURL=shop"
        ));
        assert!(!blocked("https://accounts.google.com/Login"));
        assert!(!blocked("https://publisher.test/checkout"));
        assert!(!blocked("about:blank"));
    }

    #[test]
    fn content_filter_popup_policy_survives_only_the_opening_request() {
        let page = url("https://publisher.test/");
        let mut source = super::super::NavigationInitiator::document(&page, Default::default());
        // noreferrer changes neither the policy nor its first-party context.
        source.referrer = None;
        let hop = url("https://go.test/article");
        let target = url("https://offer.test/link?x=1&popunder=yes");
        for method in ["GET", "POST"] {
            for opening in [false, true] {
                source.new_window = opening;
                let body = (method == "POST").then(|| ("text/plain".into(), vec![]));
                let mut request =
                    super::super::navigation_request(page.clone(), body, Some(&source));
                request.follow_redirect(hop.clone());
                assert!(!blocked(&request));
                request.follow_redirect(target.clone());
                assert_eq!(blocked(&request), opening, "{method}");
                request.follow_redirect(url(
                    "https://ad.doubleclick.net/clk?ref=ad&destinationURL=shop",
                ));
                assert!(!blocked(&request));
            }
        }
        assert!(!blocked(&super::super::navigation_request(
            target, None, None
        )));
    }

    #[tokio::test]
    async fn content_filter_rejects_before_cache_and_suppresses_transport_timing() {
        let page = url("https://publisher.test/");
        for (destination, target) in [
            ("script", "https://js.adform.net/file.js"),
            ("empty", "https://api.hotjar.com/v1"),
            ("image", "https://a.clarity.ms/c.png"),
            ("video", "https://cdn.youradexchange.com/creative.mp4"),
            ("iframe", "https://adform.net/creative.html"),
            ("empty", "https://unfamiliar.example/do2/new/vast"),
        ] {
            let mut request =
                super::super::Request::subresource(url(target), &page, destination, None);
            request.web.cache = "only-if-cached";
            let Err(error) = super::super::fetch_with_timing(&request, Default::default()).await
            else {
                panic!("matched {target}")
            };
            assert_eq!(
                error.message, "Subresource blocked by ad filter",
                "{target}"
            );
            assert!(error.timing.is_none());
            let mut nav = super::super::Request::get(url(target));
            super::super::set_navigation_metadata(&mut nav, Some(&page));
            assert!(!blocked(&nav));
        }
    }
}
