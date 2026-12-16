//! Fetch #cross-origin-resource-policy-check and
//! #cross-origin-resource-policy-internal-check. The check belongs to
//! the response consumer, including for cache hits and service worker
//! responses. The HTTP cache can keep an otherwise usable response.

use super::{Response, header_list_get, same_origin, site_domain};
use url::{Host, Url};

pub(super) fn same_site_hosts<S: AsRef<str> + PartialEq>(a: &Host<S>, b: &Host<S>) -> bool {
    match (a, b) {
        (Host::Domain(a), Host::Domain(b)) => site_domain(a.as_ref()) == site_domain(b.as_ref()),
        _ => a == b,
    }
}

/// Fetch #http-fetch. An intercepted response can be opaque even if
/// the original URL had the client's origin. Test its internal URL and
/// headers before exposing any part of it to the resource consumer.
pub(super) fn permits_subresource(client: &Url, response: &Response, opaque: bool) -> bool {
    let internal = response.internal.as_deref();
    if !opaque && internal.is_none_or(|i| i.kind != "opaque") {
        return true;
    }
    let (target, headers) = internal.map_or((&response.url, &response.headers), |i| {
        (i.url_list.last().unwrap_or(&response.url), &i.headers)
    });
    permits(client, target, headers)
}

fn permits(client: &Url, target: &Url, headers: &[(String, String)]) -> bool {
    // This is a case-sensitive field value, not a token list or a
    // structured field. Duplicate lines combine into an invalid value.
    match header_list_get(headers, "cross-origin-resource-policy").as_deref() {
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
        _ => true,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::http::{Request, fetch_script, referer_server::Server, set_fetch_metadata};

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
        assert!(permits(&a, &a, &protected));
        assert!(!permits(&a, &url("https://a.example.org:8000"), &protected));
        let by_site = [field("same-site")];
        assert!(permits(&a, &host, &by_site));
        assert!(!permits(&http, &host, &by_site));
        assert!(permits(&a, &http, &by_site));
        assert!(!permits(&a, &url("https://example.org."), &by_site));
        assert!(!permits(
            &url("https://one.github.io"),
            &url("https://two.github.io"),
            &by_site
        ));
        assert!(permits(
            &url("http://[::1]:77"),
            &url("http://[::1]:78"),
            &by_site
        ));
        assert!(!permits(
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
            assert!(permits(&a, &host, &[field(invalid)]));
        }
        assert!(permits(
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
        assert!(!permits_subresource(&client, &reply, false));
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
        let origin = url("https://other.test/");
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
