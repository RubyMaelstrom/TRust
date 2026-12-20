//! HTML #coop-check-access-report, #coop-violation-access. A virtual
//! switch has no effect on the WindowProxy or same-origin checks.

use super::{Policy, clean_referrer, response_url};
use url::{Origin, Url};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Relation {
    Opener,
    Opened,
    Other,
}

pub(crate) struct Participant<'a> {
    pub(crate) policy: &'a Policy,
    pub(crate) origin: &'a Origin,
    pub(crate) url: &'a Url,
}

impl Policy {
    pub(crate) fn reports_access(&self) -> bool {
        self.document
            .as_ref()
            .is_some_and(|doc| doc.endpoints[1].is_some())
    }

    pub(crate) fn known_origin(&self) -> Option<&Origin> {
        self.origin.as_ref()
    }

    pub(crate) fn active_address<'a>(&'a self, current: Option<&'a Url>) -> Option<&'a Url> {
        let page = self.address();
        if page.is_some_and(|url| url.scheme() == "about") {
            page
        } else {
            current.or(page)
        }
    }
}

/// HTML #cross-origin-accessible-window-property-name. Named child
/// navigables and the promise-assimilation fallback are not in this set.
pub(crate) fn eligible(name: &str) -> bool {
    matches!(
        name,
        "window"
            | "self"
            | "location"
            | "close"
            | "closed"
            | "focus"
            | "blur"
            | "frames"
            | "length"
            | "top"
            | "opener"
            | "parent"
            | "postMessage"
    ) || (name.len() <= 10
        && !name.is_empty()
        && (!name.starts_with('0') || name == "0")
        && name.bytes().all(|c| c.is_ascii_digit())
        && name.parse::<u32>().is_ok_and(|i| i < u32::MAX))
}

enum Side {
    Caller(Option<(String, u32, u32)>),
    Target,
}

impl Participant<'_> {
    fn notify(&self, other: &Self, relation: Relation, name: &str, side: Side) {
        let Some(doc) = self.policy.document.as_ref() else {
            return;
        };
        let Some(endpoint) = doc.endpoints[1].as_ref() else {
            return;
        };
        // The HTML reporting tables use the same literal type for
        // all six cases. Their URL fields distinguish the relationship.
        let mut body = serde_json::json!({
            "type":"access-to-opener", "disposition":"reporting",
            "effectivePolicy":self.policy.report_only.label(),"property":name,
        });
        let address = (self.origin == other.origin).then(|| response_url(other.url));
        match relation {
            Relation::Opener => {
                body["openedWindowURL"] = address.into();
                body["openedWindowInitialURL"] = other
                    .policy
                    .initial_url
                    .as_deref()
                    .filter(|_| other.policy.creator_origin.as_deref() == Some(self.origin))
                    .map(response_url)
                    .into();
            }
            Relation::Opened => {
                body["openerURL"] = address.into();
                body["referrer"] = doc.referrer.clone().into();
            }
            Relation::Other => body["otherURL"] = address.into(),
        }
        if let Side::Caller(location) = side {
            // Only the script making the access receives source details.
            let location = location.as_ref();
            body["sourceFile"] = location.map(|(file, _, _)| clean_referrer(file)).into();
            body["lineNumber"] = location.map(|(_, line, _)| *line).into();
            body["columnNumber"] = location.map(|(_, _, col)| *col).into();
        }
        endpoint.enqueue(self.url, body);
    }

    pub(crate) fn access(
        &self,
        other: &Self,
        relation: Relation,
        name: &str,
        location: impl FnOnce() -> Option<(String, u32, u32)>,
    ) {
        if self.policy.virtual_group == other.policy.virtual_group || !eligible(name) {
            return;
        }
        if self.policy.reports_access() {
            self.notify(other, relation, name, Side::Caller(location()));
        }
        let reverse = match relation {
            Relation::Opener => Relation::Opened,
            Relation::Opened => Relation::Opener,
            Relation::Other => Relation::Other,
        };
        // Reporting #concept-report-type. HTML explicitly exposes
        // coep to ReportingObserver. It gives coop no such visibility.
        // Delivery must not leak this access to script in either page.
        other.notify(self, reverse, name, Side::Target);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn coop_access_handles_only_the_window_cross_origin_property_set() {
        for name in [
            "window",
            "self",
            "location",
            "close",
            "closed",
            "focus",
            "blur",
            "frames",
            "length",
            "top",
            "opener",
            "parent",
            "postMessage",
            "0",
            "1",
            "4294967294",
        ] {
            assert!(eligible(name), "{name}");
        }
        for name in [
            "",
            "postmessage",
            "name",
            "href",
            "document",
            "then",
            "01",
            "-0",
            "4294967295",
            "4294967296",
            "+1",
            "1e1",
        ] {
            assert!(!eligible(name), "{name}");
        }
    }

    #[test]
    fn coop_access_preserves_a_shared_virtual_group() {
        let url = Url::parse("https://a.test/top").unwrap();
        let origin = url.origin();
        let mut response = crate::http::blank_response(&url);
        response.headers.extend([
            (
                "Cross-Origin-Opener-Policy-Report-Only".into(),
                "same-origin;report-to=\"sink\"".into(),
            ),
            ("Reporting-Endpoints".into(), "sink=\"/reports\"".into()),
        ]);
        let p = Policy::for_response(&response);
        assert!(p.reports_access());
        let first = Participant {
            policy: &p,
            origin: &origin,
            url: &url,
        };
        let second = Participant {
            policy: &p,
            origin: &origin,
            url: &url,
        };
        first.access(&second, Relation::Other, "opener", || {
            panic!("same group must not capture a stack")
        });
    }
}
