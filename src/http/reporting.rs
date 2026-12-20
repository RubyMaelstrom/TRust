//! W3C Reporting fddb77695 #generate-report and #notify-observers.
//! Snapshot the settings that initiated a load. Replacing a Document in
//! a reused Window must never send a pending report to its successor.

mod endpoints;
use super::cross_origin::EmbedderPolicy;
use crate::service_worker::Client;
#[cfg(test)]
pub(crate) use endpoints::tests::receive as receive_test_report;
use endpoints::{Endpoint, Endpoints};
use std::sync::{Arc, Weak};
use url::Url;

/// One response's COOP delivery targets. The enforcing and report-only
/// headers can name different endpoints. Keep them separate even across
/// redirects and replacement of a Window.
#[derive(Clone, Debug)]
pub(super) struct OpenerTarget(Arc<Endpoint>);

impl OpenerTarget {
    pub(super) fn for_response(url: &Url, headers: &[(String, String)]) -> [Option<Self>; 2] {
        let names = [
            "cross-origin-opener-policy",
            "cross-origin-opener-policy-report-only",
        ]
        .map(|name| endpoints::report_to(headers, name));
        if names.iter().all(Option::is_none) {
            return [None, None];
        }
        let endpoints = Endpoints::parse(url, headers);
        names.map(|name| endpoints.named(&name?).map(Self))
    }

    pub(super) fn enqueue(&self, url: &Url, body: serde_json::Value) {
        let report = serde_json::json!({"type":"coop","url":strip_url(url),"body":body});
        let size = report.to_string().len();
        self.0.enqueue(report, size);
    }
}

/// The settings object owns this information, independently of a
/// document's changing base URL, session history or service worker.
#[derive(Debug)]
pub(crate) struct Source {
    creation: String,
    pub(crate) report_only: EmbedderPolicy,
    endpoint: Option<Arc<Endpoint>>,
    reporting_endpoint: Option<Arc<Endpoint>>,
    /// Permissions Policy uses a token parameter on individual features.
    permissions: Endpoints,
}

impl Source {
    pub(crate) fn from_response(
        url: &Url,
        headers: &[(String, String)],
        secure: bool,
        policy: EmbedderPolicy,
    ) -> Option<Arc<Self>> {
        let report_only = EmbedderPolicy::report_only(headers, secure);
        let permissions = headers.iter().any(|(name, _)| {
            name.eq_ignore_ascii_case("permissions-policy")
                || name.eq_ignore_ascii_case("permissions-policy-report-only")
        });
        if !policy.compatible() && !report_only.compatible() && !permissions {
            return None;
        }
        let endpoints = Endpoints::parse(url, headers);
        let lookup = |policy: EmbedderPolicy, name| {
            if !policy.compatible() {
                return None;
            }
            endpoints.named(&endpoints::report_to(headers, name)?)
        };
        Some(Arc::new(Self {
            creation: strip_url(url),
            report_only,
            endpoint: lookup(policy, "cross-origin-embedder-policy"),
            reporting_endpoint: lookup(report_only, "cross-origin-embedder-policy-report-only"),
            permissions: if permissions {
                endpoints
            } else {
                Endpoints::default()
            },
        }))
    }

    pub(crate) fn local(
        url: &Url,
        policy: EmbedderPolicy,
        creator: Option<&Self>,
    ) -> Option<Arc<Self>> {
        Self::for_document(
            url,
            policy,
            creator.map_or_else(Default::default, |source| source.report_only),
        )
    }

    pub(crate) fn for_document(
        url: &Url,
        enforced: EmbedderPolicy,
        report_only: EmbedderPolicy,
    ) -> Option<Arc<Self>> {
        (enforced.compatible() || report_only.compatible()).then(|| {
            Arc::new(Self {
                creation: strip_url(url),
                report_only,
                endpoint: None,
                reporting_endpoint: None,
                permissions: Endpoints::default(),
            })
        })
    }
}

#[derive(Clone, Debug)]
pub(crate) struct Notification {
    pub(crate) source: Arc<Source>,
    pub(crate) category: &'static str,
    pub(crate) json: String,
}

#[derive(Clone, Debug)]
pub(crate) struct Reporter {
    pub(crate) source: Arc<Source>,
    pub(crate) client: Weak<Client>,
}

impl Reporter {
    /// HTML #queue-a-cross-origin-embedder-policy-inheritance-violation
    /// and Fetch #queue-a-cross-origin-embedder-policy-corp-violation-report.
    pub(crate) fn coep(
        &self,
        kind: &'static str,
        url: &Url,
        destination: Option<&str>,
        report_only: bool,
    ) {
        let Some(client) = self.client.upgrade() else {
            return;
        };
        let mut body = serde_json::json!({
            "type":kind,
            "blockedURL":response_url(url),
            "disposition":if report_only {"reporting"} else {"enforce"},
        });
        if let Some(destination) = destination {
            body["destination"] = destination.into();
        }
        // Web IDL dictionary members are created in lexicographic order.
        let report = serde_json::json!({"body":body,"type":"coep","url":self.source.creation});
        let json = report.to_string();
        let size = json.len();
        if client.report(Notification {
            source: self.source.clone(),
            category: "coep",
            json,
        }) && let Some(endpoint) = if report_only {
            &self.source.reporting_endpoint
        } else {
            &self.source.endpoint
        } {
            endpoint.enqueue(report, size);
        }
    }
}

/// Permissions Policy #algo-report-permissions-policy-violation. Deliver
/// the observer copy synchronously to the caller's notification queue and
/// keep network delivery on the existing bounded endpoint queues.
pub(crate) fn permissions_violation(
    reporter: Option<&Reporter>,
    url: &Url,
    feature: &str,
    disposition: &str,
    endpoint: Option<&str>,
    location: Option<(String, u32, u32)>,
    container: Option<(Option<&str>, Option<&str>)>,
) -> String {
    let source = location
        .as_ref()
        .and_then(|(file, _, _)| Url::parse(file).ok())
        .map(|script| {
            if script.origin() == url.origin() {
                strip_url(&script)
            } else if script.origin().is_tuple() {
                script.origin().ascii_serialization()
            } else {
                strip_url(&script)
            }
        });
    let kind = if container.is_some() {
        "potential-permissions-policy-violation"
    } else {
        "permissions-policy-violation"
    };
    let mut report = serde_json::json!({
        "type":kind,
        "url":strip_url(url),
        "body":{
            "featureId":feature,
            "sourceFile":source,
            "lineNumber":location.as_ref().map(|(_,line,_)|*line),
            "columnNumber":location.as_ref().map(|(_,_,column)|*column),
            "disposition":disposition,
        },
    });
    if let Some((allow, src)) = container {
        report["body"]["allowAttribute"] = allow.into();
        report["body"]["srcAttribute"] = src.into();
    }
    let serialized = report.to_string();
    if let Some(endpoint) = endpoint
        && let Some(reporter) = reporter
        && let Some(target) = reporter.source.permissions.named(endpoint)
    {
        target.enqueue(report, serialized.len());
    }
    serialized
}

/// Fetch #serialize-a-response-url-for-reporting uses URL list[0].
/// The final URL can disclose a cross-origin redirect target.
pub(super) fn response_url(first: &Url) -> String {
    let mut url = first.clone();
    url.set_fragment(None);
    let _ = url.set_username("");
    let _ = url.set_password(None);
    url.into()
}

/// Reporting #strip-url-for-use-in-reports. A local resource can
/// contain its entire payload in its URL.
fn strip_url(url: &Url) -> String {
    if matches!(url.scheme(), "http" | "https") {
        response_url(url)
    } else {
        url.scheme().into()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn permissions_violation_reports_remove_credentials_fragments_and_cross_site_paths() {
        let page = Url::parse("https://user:pw@site.test/doc#secret").unwrap();
        let data = permissions_violation(
            None,
            &page,
            "autoplay",
            "report",
            None,
            Some(("https://other.test/path?key=1#secret".into(), 33, 4)),
            None,
        );
        let json: serde_json::Value = serde_json::from_str(&data).unwrap();
        assert_eq!(json["url"], "https://site.test/doc");
        assert_eq!(json["body"]["sourceFile"], "https://other.test");
        assert_eq!(json["body"]["lineNumber"], 33);
        assert_eq!(json["body"]["columnNumber"], 4);
        assert_eq!(json["body"]["disposition"], "report");
        assert!(!data.contains("secret"));
        let local = Url::parse("data:text/html,secret").unwrap();
        let data = permissions_violation(None, &local, "fullscreen", "enforce", None, None, None);
        assert!(!data.contains("secret"));
        let json: serde_json::Value = serde_json::from_str(&data).unwrap();
        assert_eq!(json["url"], "data");
        assert!(json["body"]["sourceFile"].is_null());
    }

    #[test]
    fn reporting_observer_distinguishes_the_global_and_response_url_serializers() {
        let u = Url::parse("https://me:pass@example.org:443/file?q=a#secret").unwrap();
        assert_eq!(strip_url(&u), "https://example.org/file?q=a");
        assert_eq!(response_url(&u), strip_url(&u));
        let local = Url::parse("data:text/plain,local#private").unwrap();
        assert_eq!(strip_url(&local), "data");
        assert_eq!(response_url(&local), "data:text/plain,local");
    }
}
