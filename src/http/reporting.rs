//! W3C Reporting fddb77695 #generate-report and #notify-observers.
//! Snapshot the settings that initiated a load. Replacing a Document in
//! a reused Window must never send a pending report to its successor.

mod endpoints;
use super::cross_origin::EmbedderPolicy;
use crate::service_worker::Client;
use endpoints::{Endpoint, Endpoints};
use std::sync::{Arc, Weak};
use url::Url;

/// The settings object owns this information, independently of a
/// document's changing base URL, session history or service worker.
#[derive(Debug)]
pub(crate) struct Source {
    creation: String,
    pub(crate) report_only: EmbedderPolicy,
    endpoint: Option<Arc<Endpoint>>,
    reporting_endpoint: Option<Arc<Endpoint>>,
}

impl Source {
    pub(crate) fn from_response(
        url: &Url,
        headers: &[(String, String)],
        secure: bool,
        policy: EmbedderPolicy,
    ) -> Option<Arc<Self>> {
        let report_only = EmbedderPolicy::report_only(headers, secure);
        if !policy.compatible() && !report_only.compatible() {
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

/// Fetch #serialize-a-response-url-for-reporting uses URL list[0].
/// The final URL can disclose a cross-origin redirect target.
fn response_url(first: &Url) -> String {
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
    fn reporting_observer_distinguishes_the_global_and_response_url_serializers() {
        let u = Url::parse("https://me:pass@example.org:443/file?q=a#secret").unwrap();
        assert_eq!(strip_url(&u), "https://example.org/file?q=a");
        assert_eq!(response_url(&u), strip_url(&u));
        let local = Url::parse("data:text/plain,local#private").unwrap();
        assert_eq!(strip_url(&local), "data");
        assert_eq!(response_url(&local), "data:text/plain,local");
    }
}
