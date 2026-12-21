//! Fetch #cross-origin-resource-policy-check and
//! #cross-origin-resource-policy-internal-check. The check belongs to
//! the response consumer, including for cache hits and service worker
//! responses. The HTTP cache can keep an otherwise usable response.

use super::reporting::Reporter;
use super::{Response, header_list_get, same_origin, site_domain};
use std::sync::Arc;
use url::{Host, Url};

/// HTML #obtain-an-embedder-policy. Only the enforced value is used
/// for the Fetch checks. A report-only header cannot grant isolation
/// or change the credentials sent by a request.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(crate) enum EmbedderPolicy {
    #[default]
    UnsafeNone,
    RequireCorp,
    Credentialless,
}

pub(super) fn token(headers: &[(String, String)], name: &str) -> Option<sfv::Item> {
    // Fetch #concept-header-list-get-structured-header, RFC 9651 §4.2.3.
    // Parsing the entire Item rejects a second value or invalid parameter.
    let item: sfv::Item = sfv::Parser::new(header_list_get(headers, name)?.as_ref())
        .parse()
        .ok()?;
    item.bare_item.as_token()?;
    Some(item)
}

impl EmbedderPolicy {
    pub(crate) fn obtain(headers: &[(String, String)], secure: bool) -> Self {
        Self::from_header(headers, "cross-origin-embedder-policy", secure)
    }

    pub(crate) fn report_only(headers: &[(String, String)], secure: bool) -> Self {
        Self::from_header(headers, "cross-origin-embedder-policy-report-only", secure)
    }

    fn from_header(headers: &[(String, String)], name: &str, secure: bool) -> Self {
        if !secure {
            return Self::UnsafeNone;
        }
        match token(headers, name)
            .as_ref()
            .and_then(|item| item.bare_item.as_token())
            .map(|t| t.as_str())
        {
            Some("require-corp") => Self::RequireCorp,
            Some("credentialless") => Self::Credentialless,
            _ => Self::UnsafeNone,
        }
    }

    /// HTML #determine-navigation-params-policy-container. Like CSP,
    /// carry the inherited policy on a synthetic document response,
    /// independently of its local URL's origin.
    pub(super) fn inherit_into(self, response: &mut Response) {
        let value = match self {
            Self::RequireCorp => "require-corp",
            Self::Credentialless => "credentialless",
            Self::UnsafeNone => return,
        };
        response
            .headers
            .push(("cross-origin-embedder-policy".into(), value.into()));
    }

    pub(crate) fn compatible(self) -> bool {
        self != Self::UnsafeNone
    }

    /// Fetch #cross-origin-embedder-policy-allows-credentials.
    /// Once a redirect has crossed origins, returning to the original
    /// origin does not restore the request's credentials.
    pub(super) fn omits_credentials(
        self,
        client: Option<&Url>,
        target: &Url,
        mode: &str,
        crossed: bool,
    ) -> bool {
        self == Self::Credentialless
            && mode == "no-cors"
            && client.is_some_and(|client| crossed || !same_origin(client, target))
    }
}

/// HTML #create-navigation-params-by-fetching. Nested navigation checks
/// always use the container's policy and origin. Its initiator can be
/// a different Window, including the navigating frame itself.
#[derive(Clone, Debug)]
pub(crate) struct Container {
    origin: Url,
    policy: EmbedderPolicy,
    reporter: Option<Reporter>,
}

impl Container {
    pub(crate) fn snapshot(
        client: &Arc<crate::service_worker::Client>,
        origin: &Url,
    ) -> Option<Box<Self>> {
        let (policy, reporter) = client.reporting();
        (policy.compatible() || reporter.is_some()).then(|| {
            Box::new(Self {
                origin: origin.clone(),
                policy,
                reporter,
            })
        })
    }

    pub(super) fn permits_response(
        &self,
        response: &Response,
        first: &Url,
        destination: &str,
    ) -> bool {
        !matches!(response.url.scheme(), "http" | "https")
            || check(
                &self.origin,
                &response.url,
                &response.headers,
                self.policy,
                true,
                self.reporter.as_ref().map(|reporter| Violation {
                    reporter,
                    first,
                    destination,
                    navigation: true,
                }),
            )
    }
}

/// HTML #check-a-navigation-response's-adherence-to-its-embedder-policy.
/// Run after CSP and before X-Frame-Options, using the container's
/// settings. CORP has already been checked on each hop.
pub(crate) fn permits_document(
    owner: Option<&Arc<crate::service_worker::Client>>,
    response: &Response,
    first: &Url,
) -> bool {
    let Some(client) = owner else { return true };
    let (policy, reporter) = client.reporting();
    if !policy.compatible() && reporter.is_none() {
        return true;
    }
    let compatible = EmbedderPolicy::obtain(
        &response.headers,
        client.secure_context() && super::potentially_trustworthy(&response.url),
    )
    .compatible();
    compatible || permits_inheritance(policy, reporter.as_ref(), "navigation", first)
}

pub(crate) fn permits_inheritance(
    policy: EmbedderPolicy,
    reporter: Option<&Reporter>,
    kind: &'static str,
    first: &Url,
) -> bool {
    if let Some(reporter) = reporter {
        if reporter.source.report_only.compatible() {
            reporter.coep(kind, first, None, true);
        }
        if policy.compatible() {
            reporter.coep(kind, first, None, false);
        }
    }
    !policy.compatible()
}

pub(super) fn same_site_hosts<S: AsRef<str> + PartialEq>(a: &Host<S>, b: &Host<S>) -> bool {
    match (a, b) {
        (Host::Domain(a), Host::Domain(b)) => site_domain(a.as_ref()) == site_domain(b.as_ref()),
        _ => a == b,
    }
}

#[derive(Clone, Copy)]
pub(super) struct Violation<'a> {
    pub reporter: &'a Reporter,
    pub first: &'a Url,
    pub destination: &'a str,
    pub navigation: bool,
}

/// Fetch #http-fetch. An intercepted response can be opaque even if
/// the original URL had the client's origin. Test its internal URL and
/// headers before exposing any part of it to the resource consumer.
pub(super) fn permits_subresource(
    client: &Url,
    response: &Response,
    opaque: bool,
    embedder: EmbedderPolicy,
    credentials: bool,
    reporting: Option<Violation<'_>>,
) -> bool {
    let internal = response.internal.as_deref();
    if !opaque && internal.is_none_or(|i| i.kind != "opaque") {
        return true;
    }
    if let Some(inner) = internal {
        // The intercepted request might be same-origin and credentialed
        // even though the worker fetched this response without credentials.
        return permits_internal(
            client,
            inner,
            embedder,
            reporting.map(|v| (v.reporter, v.destination)),
        );
    }
    check(
        client,
        &response.url,
        &response.headers,
        embedder,
        credentials,
        reporting,
    )
}

pub(crate) fn permits_internal(
    client: &Url,
    response: &super::InternalResponse,
    embedder: EmbedderPolicy,
    reporting: Option<(&Reporter, &str)>,
) -> bool {
    response.url_list.last().is_some_and(|target| {
        check(
            client,
            target,
            &response.headers,
            embedder,
            response.request_includes_credentials,
            reporting.map(|(reporter, destination)| Violation {
                reporter,
                first: &response.url_list[0],
                destination,
                navigation: false,
            }),
        )
    })
}

fn check(
    client: &Url,
    target: &Url,
    headers: &[(String, String)],
    embedder: EmbedderPolicy,
    credentials_or_navigation: bool,
    reporting: Option<Violation<'_>>,
) -> bool {
    // This is a case-sensitive field value, not a token list or a
    // structured field. Duplicate lines combine into an invalid value.
    let field = header_list_get(headers, "cross-origin-resource-policy");
    let permits = |embedder| match field.as_deref() {
        Some("same-origin") => same_origin(client, target),
        Some("same-site") => {
            // The comparison is schemeless, except that an insecure
            // origin cannot collect a protected HTTPS response.
            (client.scheme() == "https" || target.scheme() != "https")
                && client
                    .host()
                    .zip(target.host())
                    .is_some_and(|(a, b)| same_site_hosts(&a, &b))
        }
        Some("cross-origin") => true,
        _ if embedder == EmbedderPolicy::RequireCorp
            || (embedder == EmbedderPolicy::Credentialless && credentials_or_navigation) =>
        {
            same_origin(client, target)
        }
        _ => true,
    };
    let Some(report) = reporting else {
        return permits(embedder);
    };
    // Fetch #cross-origin-resource-policy-check. A pre-existing CORP
    // refusal is not attributed to COEP. For navigations unsafe-none
    // succeeds without considering even explicit CORP headers.
    if !report.navigation && !permits(EmbedderPolicy::UnsafeNone) {
        return false;
    }
    let reporting_policy = report.reporter.source.report_only;
    if reporting_policy.compatible() && !permits(reporting_policy) {
        report
            .reporter
            .coep("corp", report.first, Some(report.destination), true);
    }
    if !embedder.compatible() || permits(embedder) {
        return true;
    }
    report
        .reporter
        .coep("corp", report.first, Some(report.destination), false);
    false
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::http::{Request, fetch_script, referer_server::Server, set_fetch_metadata};

    fn permits(
        client: &Url,
        target: &Url,
        headers: &[(String, String)],
        policy: EmbedderPolicy,
        credentials: bool,
    ) -> bool {
        check(client, target, headers, policy, credentials, None)
    }

    fn without_embedder(client: &Url, target: &Url, headers: &[(String, String)]) -> bool {
        permits(client, target, headers, EmbedderPolicy::UnsafeNone, false)
    }

    #[test]
    fn cross_origin_embedder_policy_uses_structured_tokens_only_in_secure_contexts() {
        let field = |s: &str| ("Cross-Origin-Embedder-Policy".into(), s.to_owned());
        let enforced = [field(r#"require-corp;report-to="default""#)];
        assert_eq!(
            EmbedderPolicy::obtain(&enforced, true),
            EmbedderPolicy::RequireCorp
        );
        assert_eq!(
            EmbedderPolicy::obtain(&enforced, false),
            EmbedderPolicy::UnsafeNone
        );
        for value in [
            "REQUIRE-CORP",
            r#""require-corp""#,
            "require-corp;bad=",
            "require-corp, credentialless",
        ] {
            assert!(
                !EmbedderPolicy::obtain(&[field(value)], true).compatible(),
                "{value}"
            );
        }
        assert!(
            !EmbedderPolicy::obtain(&[field("require-corp"), field("require-corp")], true)
                .compatible()
        );
        assert!(
            !EmbedderPolicy::obtain(
                &[(
                    "cross-origin-embedder-policy-report-only".into(),
                    "require-corp".into()
                )],
                true
            )
            .compatible()
        );
        assert_eq!(
            EmbedderPolicy::obtain(&[field("credentialless")], true),
            EmbedderPolicy::Credentialless
        );
    }

    #[test]
    fn cross_origin_embedder_policy_checks_credentialless_redirects_and_explicit_policies() {
        let a = url("https://example.test");
        let b = url("https://x.example.test");
        let policy = EmbedderPolicy::Credentialless;
        assert!(policy.omits_credentials(Some(&a), &b, "no-cors", false));
        assert!(policy.omits_credentials(Some(&a), &a, "no-cors", true));
        assert!(!policy.omits_credentials(Some(&a), &a, "no-cors", false));
        assert!(!policy.omits_credentials(Some(&a), &b, "cors", false));
        assert!(!policy.omits_credentials(Some(&a), &b, "navigate", false));
        let same = [("cross-origin-resource-policy".into(), "same-origin".into())];
        let cross = [("cross-origin-resource-policy".into(), "cross-origin".into())];
        assert!(!permits(&a, &b, &[], EmbedderPolicy::RequireCorp, false));
        assert!(permits(&a, &b, &cross, EmbedderPolicy::RequireCorp, true));
        assert!(permits(&a, &b, &[], policy, false));
        assert!(!permits(&a, &b, &same, policy, false));
        assert!(!permits(&a, &b, &[], policy, true));
        assert!(permits(&a, &a, &[], policy, true));
    }

    fn url(value: &str) -> Url {
        Url::parse(value).unwrap()
    }

    #[test]
    fn cross_origin_resource_policy_checks_ports_sites_and_secure_transport() {
        let a = url("https://a.example.org");
        let host = url("https://b.example.org:8000");
        let http = url("http://a.example.org/");
        let field = |value: &str| ("Cross-Origin-Resource-Policy".to_owned(), value.to_owned());
        let protected = [field("same-origin")];
        assert!(without_embedder(&a, &a, &protected));
        assert!(!without_embedder(
            &a,
            &url("https://a.example.org:8000"),
            &protected
        ));
        let by_site = [field("same-site")];
        assert!(without_embedder(&a, &host, &by_site));
        assert!(!without_embedder(&http, &host, &by_site));
        assert!(without_embedder(&a, &http, &by_site));
        assert!(!without_embedder(
            &a,
            &url("https://example.org."),
            &by_site
        ));
        assert!(!without_embedder(
            &url("https://one.github.io"),
            &url("https://two.github.io"),
            &by_site
        ));
        assert!(without_embedder(
            &url("http://[::1]:77"),
            &url("http://[::1]:78"),
            &by_site
        ));
        assert!(!without_embedder(
            &url("http://127.0.0.1"),
            &url("http://127.0.0.2"),
            &by_site
        ));
        for invalid in [
            "same",
            "Same-Origin",
            "same-origin, same-origin",
            "same-site;foo",
            "\"same-origin\"",
        ] {
            assert!(without_embedder(&a, &host, &[field(invalid)]));
        }
        assert!(without_embedder(
            &a,
            &host,
            &[field("same-origin"), field("same-origin")]
        ));
    }

    #[test]
    fn cross_origin_resource_policy_checks_intercepted_opaque_responses() {
        let client = url("https://example.com/a");
        let mut reply = crate::http::blank_response(&client);
        reply
            .headers
            .push(("cross-origin-resource-policy".into(), "same-origin".into()));
        reply.filter("opaque");
        reply.internal.as_mut().unwrap().url_list =
            vec![client.clone(), url("https://example.net/b")];
        assert!(!permits_subresource(
            &client,
            &reply,
            false,
            EmbedderPolicy::UnsafeNone,
            false,
            None
        ));
        let internal = reply.internal.as_mut().unwrap();
        internal.headers.clear();
        let policy = EmbedderPolicy::Credentialless;
        assert!(!permits_internal(&client, internal, policy, None));
        internal.request_includes_credentials = false;
        assert!(permits_internal(&client, internal, policy, None));
        assert!(!permits_internal(
            &client,
            internal,
            EmbedderPolicy::RequireCorp,
            None
        ));
        assert!(permits_subresource(
            &client, &reply, false, policy, true, None
        ));
    }

    #[tokio::test]
    async fn cross_origin_resource_policy_handles_navigation_and_script_fetches() {
        let server = Server::start(|_| {
            (
                "text/plain".into(),
                "Cross-Origin-Resource-Policy: same-origin\r\n".into(),
                b"response".to_vec(),
            )
        })
        .await;
        // Isolate CORP from the earlier cross-network check.
        let origin = url("https://other.localhost/");
        let mut request = Request::get(url(&format!("{}/protected", server.base)));
        let own = request.url.clone();
        set_fetch_metadata(&mut request, &own, "script", "no-cors");
        assert!(fetch_script(&request).await.is_ok());
        set_fetch_metadata(&mut request, &origin, "script", "no-cors");
        assert!(
            fetch_script(&request)
                .await
                .unwrap_err()
                .contains("Cross-Origin-Resource-Policy")
        );
        set_fetch_metadata(&mut request, &origin, "iframe", "navigate");
        assert!(fetch_script(&request).await.is_ok());
    }

    #[tokio::test]
    async fn cross_origin_resource_policy_checks_redirects_before_following_location() {
        use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
        let target =
            Server::start(|_| ("text/plain".into(), String::new(), b"unexpected".to_vec())).await;
        let source = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let redirect = url(&format!("http://{}/redirect", source.local_addr().unwrap()));
        let reply = format!(
            "HTTP/1.1 302 Found\r\nLocation: {}/next\r\nCross-Origin-Resource-Policy: same-origin\r\nContent-Length: 0\r\nConnection: close\r\n\r\n",
            target.base
        );
        let send = tokio::spawn(async move {
            let mut socket = BufReader::new(source.accept().await.unwrap().0);
            loop {
                let mut line = String::new();
                if socket.read_line(&mut line).await.unwrap() == 0 || line == "\r\n" {
                    break;
                }
            }
            socket.get_mut().write_all(reply.as_bytes()).await.unwrap();
        });
        let mut request = Request::get(redirect);
        set_fetch_metadata(&mut request, &url(&target.base), "image", "no-cors");
        let error = fetch_script(&request).await.unwrap_err();
        assert!(error.contains("Cross-Origin-Resource-Policy"), "{error}");
        send.await.unwrap();
        assert!(target.log.lock().unwrap().is_empty());
    }
}
