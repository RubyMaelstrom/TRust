//! W3C Reporting #process-header, #send-reports, #try-delivery.
//! The set of endpoints belongs to one global. There is no process-wide
//! map of URLs, and no long-lived dispatcher or polling task.
use super::super::{self as http, CredentialsMode, Request};
use std::{
    collections::HashMap,
    sync::{Arc, Mutex},
    time::Instant,
};
use tokio::runtime::Handle;
use url::Url;

#[derive(Debug, Default)]
pub(super) struct Endpoints(HashMap<String, Arc<Endpoint>>);

impl Endpoints {
    pub(super) fn parse(page: &Url, headers: &[(String, String)]) -> Self {
        let mut result = Self::default();
        if !trusted_http(page) {
            return result;
        }
        let Some(raw) = http::header_list_get(headers, "reporting-endpoints") else {
            return result;
        };
        // RFC 9651 §4.2.2. Parse once as a dictionary, including any
        // repeated lines. A malformed dictionary has no members.
        let Ok(items) = sfv::Parser::new(raw.as_ref()).parse::<sfv::Dictionary>() else {
            return result;
        };
        for (key, member) in items {
            let sfv::ListEntry::Item(item) = member else {
                continue;
            };
            let Some(value) = item.bare_item.as_string() else {
                continue;
            };
            let Ok(mut url) = page.join(value.as_str()) else {
                continue;
            };
            if !trusted_http(&url)
                || !url.username().is_empty()
                || url.password().is_some()
                || !http::subresource_allowed(page, &url)
            {
                continue;
            }
            url.set_fragment(None);
            result.0.insert(
                key.as_str().to_string(),
                Arc::new(Endpoint {
                    url,
                    origin: page
                        .origin()
                        .ascii_serialization()
                        .parse()
                        .expect("tuple origin"),
                    runtime: Handle::try_current().ok(),
                    queue: Default::default(),
                }),
            );
        }
        result
    }

    pub(super) fn named(&self, name: &str) -> Option<Arc<Endpoint>> {
        self.0.get(name).cloned()
    }
}

fn trusted_http(url: &Url) -> bool {
    matches!(url.scheme(), "https" | "http") && http::potentially_trustworthy(url)
}

/// HTML #obtain-an-embedder-policy and #obtain-an-opener-policy.
/// The parameter must be a structured field String, never a token.
pub(super) fn report_to(headers: &[(String, String)], name: &str) -> Option<String> {
    let item = http::cross_origin::token(headers, name)?;
    Some(
        item.params
            .get("report-to")?
            .as_string()?
            .as_str()
            .to_string(),
    )
}

#[derive(Debug)]
pub(super) struct Endpoint {
    url: Url,
    origin: Url,
    runtime: Option<Handle>,
    queue: Mutex<Queue>,
}

#[derive(Debug)]
struct Pending {
    created: Instant,
    report: serde_json::Value,
}

#[derive(Default, Debug)]
struct Queue {
    running: bool,
    removed: bool,
    failures: u8,
    bytes: usize,
    pending: Vec<Pending>,
}

// Reporting permits resource limits and best-effort delivery. Bound
// concurrent requests across documents, then bound each pending batch.
static DELIVERIES: tokio::sync::Semaphore = tokio::sync::Semaphore::const_new(16);
const MAX_BATCH_BYTES: usize = 256 * 1024;
const MAX_BATCH_REPORTS: usize = 64;

impl Endpoint {
    pub(super) fn enqueue(self: &Arc<Self>, report: serde_json::Value, size: usize) {
        let mut queue = self.queue.lock().unwrap();
        if queue.removed
            || queue.pending.len() >= MAX_BATCH_REPORTS
            || size > MAX_BATCH_BYTES.saturating_sub(queue.bytes)
        {
            return;
        }
        if !queue.running {
            let Some(handle) = self.runtime.clone().or_else(|| Handle::try_current().ok()) else {
                return;
            };
            let Ok(permit) = DELIVERIES.try_acquire() else {
                return;
            };
            queue.running = true;
            let endpoint = self.clone();
            handle.spawn(async move {
                let _permit = permit;
                // Coalesce reports generated together without delaying
                // rendering, holding a lock over I/O, or an idle timer.
                tokio::task::yield_now().await;
                endpoint.drain().await;
            });
        }
        queue.bytes += size;
        queue.pending.push(Pending {
            created: Instant::now(),
            report,
        });
    }

    async fn drain(&self) {
        loop {
            let batch = {
                let mut queue = self.queue.lock().unwrap();
                if queue.removed || queue.pending.is_empty() {
                    *queue = Queue {
                        removed: queue.removed,
                        failures: queue.failures,
                        ..Queue::default()
                    };
                    return;
                }
                queue.bytes = 0;
                std::mem::take(&mut queue.pending)
            };
            let request = self.request(batch);
            let status = http::fetch(&request).await.map(|r| r.status);
            let mut queue = self.queue.lock().unwrap();
            match status {
                Ok(200..=299) => queue.failures = 0,
                Ok(410) => queue.removed = true,
                _ => {
                    queue.failures += 1;
                    if queue.failures >= 5 {
                        queue.removed = true;
                    }
                }
            }
        }
    }

    fn request(&self, batch: Vec<Pending>) -> Request {
        let reports: Vec<_> = batch
            .into_iter()
            .map(|mut entry| {
                entry.report["age"] = (entry.created.elapsed().as_millis() as u64).into();
                entry.report["user_agent"] = http::user_agent().into();
                entry.report
            })
            .collect();
        // Fetch #concept-request-unsafe-request-flag. The non-safelisted
        // MIME type invokes the ordinary CORS preflight on other origins.
        let mut request = Request::get(self.url.clone());
        request.method = "POST".into();
        request.body = Some((
            "application/reports+json".into(),
            serde_json::to_vec(&reports).expect("JSON values"),
        ));
        request.fetch_policy = Some(http::FetchPolicy {
            origin: self.origin.clone(),
            mode: http::RequestMode::Cors,
            credentials: CredentialsMode::SameOrigin,
        });
        http::set_fetch_metadata(&mut request, &self.origin, "report", "cors");
        request.referrer_policy = Some(crate::referrer_policy::ReferrerPolicy::NoReferrer);
        request.web.priority = "low";
        request
    }
}

#[cfg(test)]
pub(super) mod tests {
    use super::*;
    use tokio::io::{AsyncBufReadExt as _, AsyncReadExt as _, AsyncWriteExt as _, BufReader};

    #[test]
    fn reporting_endpoints_use_structured_dictionary_fields_and_trustworthy_urls() {
        let page = Url::parse("https://example.test/docs/page").unwrap();
        let field = |v: &str| ("Reporting-Endpoints".to_owned(), v.to_owned());
        let endpoints = Endpoints::parse(
            &page,
            &[
                field(
                    r#"first="old", bool, token=word, list=("url"),bad="http://insecure.example/test""#,
                ),
                field(
                    r#"first="new?key=a,b";level=1, other="/other#private", failed="http://[bad]""#,
                ),
            ],
        );
        assert_eq!(endpoints.0.len(), 2);
        assert_eq!(
            endpoints.named("first").unwrap().url.as_str(),
            "https://example.test/docs/new?key=a,b"
        );
        assert_eq!(
            endpoints.named("other").unwrap().url.as_str(),
            "https://example.test/other"
        );
        assert!(
            Endpoints::parse(&page, &[field(r#"a="/test","#)])
                .0
                .is_empty()
        );
        assert!(
            Endpoints::parse(
                &Url::parse("http://example.test/").unwrap(),
                &[field(r#"a="https://example.test/log""#)]
            )
            .0
            .is_empty()
        );
        for (input, expected) in [
            (r#"require-corp;report-to="logs""#, Some("logs")),
            ("require-corp;report-to=logs", None),
            ("require-corp;report-to", None),
            (
                r#"require-corp;report-to="old";report-to="new""#,
                Some("new"),
            ),
            (r#"require-corp;report-to="logs", unsafe-none"#, None),
        ] {
            assert_eq!(
                report_to(&[("coep".into(), input.into())], "coep").as_deref(),
                expected
            );
        }
    }

    pub(crate) async fn receive(
        listener: &tokio::net::TcpListener,
        status: &str,
    ) -> (String, Vec<u8>) {
        let (socket, _) = listener.accept().await.unwrap();
        let mut input = BufReader::new(socket);
        let mut headers = String::new();
        loop {
            let mut line = String::new();
            assert!(input.read_line(&mut line).await.unwrap() > 0);
            if line == "\r\n" {
                break;
            }
            headers.push_str(&line.to_ascii_lowercase());
        }
        let size = headers
            .lines()
            .find_map(|l| l.strip_prefix("content-length:"))
            .map_or(0, |v| v.trim().parse().unwrap());
        let mut body = vec![0; size];
        input.read_exact(&mut body).await.unwrap();
        input.get_mut().write_all(format!(
            "HTTP/1.1 {status}\r\nAccess-Control-Allow-Origin: *\r\nAccess-Control-Allow-Headers: content-type\r\nAccess-Control-Allow-Methods: POST\r\nContent-Length: 0\r\nConnection: close\r\n\r\n"
        ).as_bytes()).await.unwrap();
        (headers, body)
    }

    #[tokio::test]
    async fn coop_navigation_reports_are_per_hop_and_hide_cross_origin_paths() {
        use crate::http::opener::{Navigation, Policy, Selection};
        use tokio::{
            net::TcpListener,
            time::{Duration, timeout},
        };
        timeout(Duration::from_secs(12), async {
            let collector = TcpListener::bind("127.0.0.1:0").await.unwrap();
            let base = format!("http://{}", collector.local_addr().unwrap());
            let url = Url::parse(&format!("{base}/hop?test=1#private")).unwrap();
            let foreign = Url::parse("https://somewhere.test/before#hidden").unwrap();
            let mut response = http::blank_response(&url);
            response.headers.extend([
                (
                    "reporting-endpoints".into(),
                    r#"active="/real", check="/check""#.into(),
                ),
                (
                    "cross-origin-opener-policy".into(),
                    r#"same-origin;report-to="active""#.into(),
                ),
                (
                    "cross-origin-opener-policy-report-only".into(),
                    r#"same-origin;report-to="check""#.into(),
                ),
            ]);
            response.referrer = "https://name:secret@example.test/start#fragment".into();
            let hop = Policy::for_response(&response);
            let active = Policy::for_response(&http::blank_response(&foreign));
            let shared = Some(Navigation {
                source: false,
                previous: Some(foreign.clone()),
            });
            let selection = Selection::new(&active, false, &[hop], active.clone(), shared);
            assert!(selection.replacement.is_some());
            let mut seen = std::collections::HashSet::new();
            // Both reports for each destination are enqueued before the
            // bounded upload tasks get a turn in this single-thread test.
            for _ in 0..2 {
                let (headers, body) = receive(&collector, "204 No Content").await;
                let disposition = if headers.starts_with("post /real ") {
                    "enforce"
                } else {
                    assert!(headers.starts_with("post /check "));
                    "reporting"
                };
                assert!(seen.insert(disposition));
                let batch: serde_json::Value = serde_json::from_slice(&body).unwrap();
                assert_eq!(batch.as_array().unwrap().len(), 2);
                for report in batch.as_array().unwrap() {
                    assert_eq!(report["type"], "coop");
                    assert_eq!(report["url"], format!("{base}/hop?test=1"));
                    assert_eq!(report["body"]["disposition"], disposition);
                    assert_eq!(report["body"]["effectivePolicy"], "same-origin");
                }
                assert_eq!(batch[0]["body"]["type"], "navigation-to-response");
                assert_eq!(batch[0]["body"]["referrer"], "https://example.test/start");
                assert_eq!(
                    batch[0]["body"]["previousResponseURL"],
                    serde_json::Value::Null
                );
                assert_eq!(batch[1]["body"]["type"], "navigation-from-response");
                assert_eq!(
                    batch[1]["body"]["nextResponseURL"],
                    "https://somewhere.test/before"
                );
            }
            // A navigation requested by a different origin cannot disclose
            // its new cross-origin destination to the old document.
            response.headers.pop();
            let prior = Policy::for_response(&response);
            Selection::new(
                &prior,
                false,
                &[],
                active,
                Some(Navigation {
                    source: false,
                    previous: Some(url),
                }),
            );
            let (_, body) = receive(&collector, "204 No Content").await;
            let batch: serde_json::Value = serde_json::from_slice(&body).unwrap();
            assert_eq!(batch[0]["body"]["nextResponseURL"], serde_json::Value::Null);
        })
        .await
        .unwrap();
    }

    #[tokio::test]
    async fn reporting_endpoints_uploads_preflight_only_across_origins_and_retire_on_410() {
        use tokio::net::TcpListener;
        use tokio::time::{Duration, timeout};
        timeout(Duration::from_secs(12),async {
            let collector=TcpListener::bind("127.0.0.1:0").await.unwrap();
            let origin=TcpListener::bind("127.0.0.1:0").await.unwrap();
            let target=Url::parse(&format!("http://{}/reporting-test/ingest",collector.local_addr().unwrap())).unwrap();
            http::store_cookie(&target,"reporting_test=secret; Path=/reporting-test",false);
            for cross in [false,true] {
                let page=Url::parse(&format!("http://{}/page?private#hidden",if cross{&origin}else{&collector}.local_addr().unwrap())).unwrap();
                let fields=[("Reporting-Endpoints".into(),format!(r#"sink="{target}""#))];
                let sink=Endpoints::parse(&page,&fields).named("sink").unwrap();
                let data=serde_json::json!({"type":"coep","url":super::super::strip_url(&page),"body":{"disposition":"enforce"}});
                sink.enqueue(data.clone(),128);
                if cross {
                    let (headers,body)=receive(&collector,"204 No Content").await;
                    assert!(headers.starts_with("options /reporting-test/ingest "));
                    assert!(!headers.contains("cookie:") && body.is_empty());
                    assert!(headers.contains("access-control-request-headers: content-type"));
                }
                let (headers,body)=receive(&collector,"410 Gone").await;
                assert!(headers.starts_with("post /reporting-test/ingest "));
                assert!(headers.contains("content-type: application/reports+json"));
                assert!(headers.contains("sec-fetch-dest: report"));
                assert!(!headers.contains("referer:"));
                assert_eq!(headers.contains("reporting_test=secret"),!cross,"{headers}");
                let reports:Vec<serde_json::Value>=serde_json::from_slice(&body).unwrap();
                assert_eq!(reports.len(),1);
                let report=&reports[0];
                assert_eq!(report["url"],data["url"]);
                assert_eq!(report["user_agent"],http::user_agent());
                assert!(report["age"].as_u64().is_some());
                while sink.queue.lock().unwrap().running { tokio::task::yield_now().await; }
                assert!(sink.queue.lock().unwrap().removed);
                sink.enqueue(data,128);
                assert!(!sink.queue.lock().unwrap().running);
            }
            http::store_cookie(&target,"reporting_test=; Path=/reporting-test; Max-Age=0",false);
        }).await.expect("report delivery timed out");
    }
}
