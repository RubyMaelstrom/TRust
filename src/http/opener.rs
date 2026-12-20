//! HTML #obtain-an-opener-policy and #enforce-a-response's-opener-policy.
//! A navigation proposes a new group. Only a committed Document can
//! change the traversable's policy or historical agent cluster keys.

pub(crate) mod access;
use super::reporting::{OpenerTarget, response_url};
use super::{
    Response,
    cross_origin::{self, EmbedderPolicy},
    sandbox::Sandbox,
};
use std::sync::Arc;
use url::{Origin, Url};

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub(crate) enum Value {
    #[default]
    UnsafeNone,
    SameOrigin,
    SameOriginAllowPopups,
    NoopenerAllowPopups,
    SameOriginPlusCoep,
}
impl Value {
    pub(crate) fn obtain(headers: &[(String, String)], secure: bool) -> Self {
        Self::read(headers, secure, false)
    }

    /// HTML #obtain-an-opener-policy. A report-only embedder policy
    /// contributes only to the report-only combination.
    fn read(headers: &[(String, String)], secure: bool, report: bool) -> Self {
        if !secure {
            return Self::UnsafeNone;
        }
        let header = if report {
            "cross-origin-opener-policy-report-only"
        } else {
            "cross-origin-opener-policy"
        };
        let Some(item) = cross_origin::token(headers, header) else {
            return Self::UnsafeNone;
        };
        match item.bare_item.as_token().map(|t| t.as_str()) {
            Some("same-origin")
                if EmbedderPolicy::obtain(headers, true).compatible()
                    || report && EmbedderPolicy::report_only(headers, true).compatible() =>
            {
                Self::SameOriginPlusCoep
            }
            Some("same-origin") => Self::SameOrigin,
            Some("same-origin-allow-popups") => Self::SameOriginAllowPopups,
            Some("noopener-allow-popups") if !report => Self::NoopenerAllowPopups,
            _ => Self::UnsafeNone,
        }
    }

    fn label(self) -> &'static str {
        match self {
            Self::UnsafeNone => "unsafe-none",
            Self::SameOrigin => "same-origin",
            Self::SameOriginAllowPopups => "same-origin-allow-popups",
            Self::NoopenerAllowPopups => "noopener-allow-popups",
            Self::SameOriginPlusCoep => "same-origin-plus-COEP",
        }
    }

    pub(crate) fn bind(self, origin: Origin) -> Policy {
        Policy {
            value: self,
            origin: Some(origin),
            ..Policy::default()
        }
    }

    pub(crate) fn isolates(self) -> bool {
        self == Self::SameOriginPlusCoep
    }
}

#[derive(Debug)]
struct Document {
    url: Url,
    referrer: String,
    endpoints: [Option<OpenerTarget>; 2],
}

/// These inputs are browser-owned. They are never read back from a
/// script-controlled Window, the document base URL or history.state.
#[derive(Clone, Debug, Default)]
pub(crate) struct Policy {
    pub(crate) value: Value,
    origin: Option<Origin>,
    report_only: Value,
    virtual_group: u64,
    document: Option<Arc<Document>>,
    initial_url: Option<Arc<Url>>,
    creator_origin: Option<Arc<Origin>>,
}

impl Policy {
    pub(crate) fn for_response(response: &Response) -> Self {
        Self::for_navigation(response, &response.referrer, Sandbox::NONE, None)
    }

    /// HTML #determining-the-origin and #process-a-navigate-fetch.
    /// A redirect has its own origin. In particular, a sandbox without
    /// allow-same-origin must not disclose a same-site URL as same-origin.
    pub(crate) fn for_navigation(
        response: &Response,
        referrer: &str,
        inherited: Sandbox,
        blank: Option<&super::BlankDocument>,
    ) -> Self {
        let secure = response.service_client.as_ref().map_or_else(
            || super::potentially_trustworthy(&response.url),
            |doc| doc.client().secure_context(),
        );
        let flags = inherited.union(Sandbox::headers(&response.headers));
        let origin = if flags.contains(Sandbox::ORIGIN)
            || blank
                .is_some_and(|source| Sandbox::policies(&source.policies).contains(Sandbox::ORIGIN))
        {
            Origin::new_opaque()
        } else if let Some(source) = blank {
            source.origin.clone()
        } else {
            response
                .service_client
                .as_ref()
                .map_or_else(|| response.url.origin(), |doc| doc.client().origin())
        };
        let mut result = Value::obtain(&response.headers, secure).bind(origin);
        result.report_only = Value::read(&response.headers, secure, true);
        result.document = Some(Arc::new(Document {
            url: response.url.clone(),
            referrer: clean_referrer(referrer),
            endpoints: if secure {
                OpenerTarget::for_response(&response.url, &response.headers)
            } else {
                [None, None]
            },
        }));
        result
    }

    /// HTML #creating-a-new-browsing-context. An initial about:blank
    /// inherits the virtual group even if a cross-origin subframe opened
    /// it. Only a same-origin creator inherits its top document's policy.
    pub(crate) fn popup(&self, origin: Origin, inherit: bool, creator: &Url) -> Self {
        let mut value = if inherit {
            self.value
        } else {
            Value::UnsafeNone
        }
        .bind(origin.clone());
        if inherit {
            value.report_only = self.report_only;
        }
        value.virtual_group = self.virtual_group;
        value.creator_origin = Some(Arc::new(origin));
        value.document = Some(Arc::new(Document {
            url: Url::parse("about:blank").unwrap(),
            referrer: response_url(creator),
            endpoints: [None, None],
        }));
        value
    }

    pub(crate) fn is_source(&self, initiator: Option<&Url>) -> bool {
        initiator.is_some_and(|url| self.origin.as_ref() == Some(&url.origin()))
    }

    /// HTML #check-if-coop-values-require-a-browsing-context-group-switch.
    /// Neither the reporting disposition nor its destination can change
    /// the enforcing decision.
    fn mismatch(&self, next: &Self, initial: bool, a: Value, b: Value) -> bool {
        if initial {
            if b == Value::NoopenerAllowPopups {
                return true;
            }
            if b == Value::UnsafeNone
                && matches!(a, Value::SameOriginAllowPopups | Value::NoopenerAllowPopups)
            {
                return false;
            }
        }
        a != b || (a != Value::UnsafeNone && (self.origin.is_none() || self.origin != next.origin))
    }

    fn switches(&self, next: &Self, initial: bool) -> bool {
        self.mismatch(next, initial, self.value, next.value)
    }

    fn virtual_switch(&self, next: &Self, initial: bool) -> bool {
        self.mismatch(next, initial, self.report_only, next.report_only)
            && (self.mismatch(next, initial, self.report_only, next.value)
                || self.mismatch(next, initial, self.value, next.report_only))
    }

    fn address(&self) -> Option<&Url> {
        self.document.as_deref().map(|d| &d.url)
    }

    /// HTML #coop-violation-navigation-to and -from. Report each hop
    /// against its own response. Only a same-origin navigation source
    /// can disclose a cross-origin next URL.
    fn navigation(&self, next: &Self, report_only: bool, source: bool, previous: Option<&Url>) {
        let same = self.origin.is_some() && self.origin == next.origin;
        let i = usize::from(report_only);
        let disposition = if report_only { "reporting" } else { "enforce" };
        let value = |p: &Self| {
            if report_only {
                p.report_only.label()
            } else {
                p.value.label()
            }
        };
        if let Some(to) = next.document.as_ref()
            && let Some(endpoint) = &to.endpoints[i]
        {
            let prior = previous
                .or_else(|| self.address())
                .filter(|_| same)
                .map(response_url);
            endpoint.enqueue(&to.url,serde_json::json!({
                "type":"navigation-to-response","disposition":disposition,"effectivePolicy":value(next),
                "previousResponseURL":prior,"referrer":to.referrer,
            }));
        }
        if let Some(from) = self.document.as_ref()
            && let Some(endpoint) = &from.endpoints[i]
        {
            let next_url = next.address().filter(|_| same || source).map(response_url);
            endpoint.enqueue(previous.unwrap_or(&from.url),serde_json::json!({
                "type":"navigation-from-response","disposition":disposition,"effectivePolicy":value(self),
                "nextResponseURL":next_url,
            }));
        }
    }
}

fn clean_referrer(text: &str) -> String {
    Url::parse(text)
        .ok()
        .filter(|url| matches!(url.scheme(), "http" | "https"))
        .as_ref()
        .map(response_url)
        .unwrap_or_default()
}

/// A group with more than one traversable can be observed by another
/// Window. Its current URL can differ from the response URL after
/// pushState or a fragment navigation.
pub(crate) struct Navigation {
    pub(crate) source: bool,
    pub(crate) previous: Option<Url>,
}

#[derive(Clone, Debug)]
pub(crate) struct Selection {
    pub(crate) policy: Policy,
    pub(crate) replacement: Option<crate::agent_cluster::Group>,
}
impl Selection {
    /// HTML #evaluate-a-javascript:-url uses the existing opener
    /// policy without a fetch. Reporting #initialize-endpoint-list
    /// scopes resolved destinations to the response of each global.
    pub(crate) fn script(active: &Policy, response: &Response) -> Self {
        let policy = Policy {
            document: Some(Arc::new(Document {
                url: response.url.clone(),
                referrer: clean_referrer(&response.referrer),
                endpoints: [None, None],
            })),
            ..active.clone()
        };
        Self {
            policy,
            replacement: None,
        }
    }

    /// HTML #enforce-a-response's-opener-policy. Process all redirects
    /// even after the first switch, as each may have its own endpoint.
    pub(crate) fn new(
        active: &Policy,
        initial: bool,
        redirects: &[Policy],
        mut policy: Policy,
        shared: Option<Navigation>,
    ) -> Self {
        let mut previous = active;
        let mut change = false;
        let mut virtual_change = false;
        for (index, next) in redirects.iter().chain(std::iter::once(&policy)).enumerate() {
            let enforce = previous.switches(next, initial);
            let report = previous.virtual_switch(next, initial);
            if let Some(nav) = &shared {
                let source = index > 0 || nav.source;
                let prior = nav.previous.as_ref().filter(|_| index == 0);
                if enforce {
                    previous.navigation(next, false, source, prior);
                }
                if report {
                    previous.navigation(next, true, source, prior);
                }
            }
            change |= enforce;
            virtual_change |= report;
            previous = next;
        }
        let replacement = change.then(|| crate::agent_cluster::Group::new(policy.value.isolates()));
        if !change {
            policy.virtual_group = if virtual_change {
                crate::agent_cluster::next_id()
            } else {
                active.virtual_group
            };
            policy.creator_origin = active.creator_origin.clone();
            policy.initial_url = active.initial_url.clone().or_else(|| {
                if initial {
                    redirects
                        .first()
                        .unwrap_or(&policy)
                        .address()
                        .cloned()
                        .map(Arc::new)
                } else {
                    None
                }
            });
        }
        Self {
            policy,
            replacement,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn coop_report_only_combination_does_not_grant_isolation_or_cut_off_popups() {
        let page = Url::parse("https://a.example.test/top").unwrap();
        let headers = [
            (
                "cross-origin-opener-policy-report-only".to_owned(),
                r#"same-origin;report-to="log""#.to_owned(),
            ),
            (
                "cross-origin-embedder-policy-report-only".to_owned(),
                "require-corp".to_owned(),
            ),
        ];
        let mut response = super::super::blank_response(&page);
        response.headers.extend(headers);
        let first = Policy::for_response(&response);
        assert_eq!(first.value, Value::UnsafeNone);
        assert_eq!(first.report_only, Value::SameOriginPlusCoep);
        assert_eq!(
            Value::read(&response.headers, false, true),
            Value::UnsafeNone
        );
        let group = Selection::new(&Policy::default(), false, &[], first, None);
        assert!(group.replacement.is_none());
        let old = group.policy;
        assert_ne!(old.virtual_group, 0);
        let creator = old.popup(page.origin(), true, &page);
        assert_eq!(creator.virtual_group, old.virtual_group);
        assert_eq!(creator.report_only, old.report_only);
        let aligned = Selection::new(&creator, true, &[], Policy::for_response(&response), None);
        assert_eq!(aligned.policy.virtual_group, old.virtual_group);
        assert!(aligned.replacement.is_none());
        let plain = Policy::for_response(&super::super::blank_response(&page));
        let unmatched = Selection::new(
            &creator,
            true,
            &[plain],
            Policy::for_response(&response),
            None,
        );
        assert_ne!(unmatched.policy.virtual_group, old.virtual_group);
        assert_eq!(unmatched.policy.initial_url.as_deref(), Some(&page));
        assert!(unmatched.replacement.is_none());
        let other = Url::parse("https://other.test/child").unwrap();
        let foreign = old.popup(other.origin(), false, &other);
        assert_eq!(foreign.virtual_group, old.virtual_group);
        assert_eq!(foreign.report_only, Value::UnsafeNone);
        response.headers.push((
            "Cross-Origin-Opener-Policy-Report-Only".into(),
            "same-origin".into(),
        ));
        assert_eq!(
            Policy::for_response(&response).report_only,
            Value::UnsafeNone
        );
    }

    #[test]
    fn coop_report_only_switch_considers_both_mixed_dispositions() {
        let page = Url::parse("https://a.test").unwrap();
        let mut active = Value::UnsafeNone.bind(page.origin());
        active.report_only = Value::SameOrigin;
        let mut next = Value::SameOrigin.bind(page.origin());
        next.report_only = Value::UnsafeNone;
        // Opposite policies agree in both mixed comparisons.
        assert!(!active.virtual_switch(&next, false));
        next.report_only = Value::SameOriginAllowPopups;
        assert!(active.virtual_switch(&next, false));
        assert!(active.switches(&next, false));
        let mut opener = Value::UnsafeNone.bind(page.origin());
        opener.report_only = Value::SameOriginAllowPopups;
        let plain = Policy::default();
        assert!(!opener.virtual_switch(&plain, true));
        assert!(opener.virtual_switch(&plain, false));
    }

    #[test]
    fn coop_sandboxed_response_does_not_borrow_its_network_urls_origin() {
        let url = Url::parse("https://a.example.test/private").unwrap();
        let mut response = super::super::blank_response(&url);
        response.headers.push((
            "Content-Security-Policy-Report-Only".into(),
            "sandbox".into(),
        ));
        assert_eq!(
            Policy::for_response(&response).known_origin(),
            Some(&url.origin())
        );
        response
            .headers
            .push(("Content-Security-Policy".into(), "sandbox".into()));
        let first = Policy::for_response(&response);
        let second = Policy::for_response(&response);
        assert_ne!(first.known_origin(), Some(&url.origin()));
        assert_ne!(first.known_origin(), second.known_origin());
        assert!(!first.is_source(Some(&url)));
        response.headers.push((
            "Content-Security-Policy".into(),
            "sandbox allow-same-origin".into(),
        ));
        assert_eq!(
            Policy::for_response(&response).known_origin(),
            Some(&url.origin())
        );
        let popup = Policy::for_navigation(
            &response,
            "",
            Sandbox::attribute(Some("allow-scripts")),
            None,
        );
        assert!(!popup.is_source(Some(&url)));
    }

    #[test]
    fn coop_javascript_replacement_keeps_both_dispositions_but_no_previous_sink() {
        let url = Url::parse("https://a.example.test/page").unwrap();
        let mut response = super::super::blank_response(&url);
        response.headers.extend([
            (
                "Cross-Origin-Opener-Policy".into(),
                "same-origin-allow-popups".into(),
            ),
            (
                "Cross-Origin-Opener-Policy-Report-Only".into(),
                r#"same-origin;report-to="log""#.into(),
            ),
            ("Reporting-Endpoints".into(), r#"log="/report""#.into()),
        ]);
        let mut active = Policy::for_response(&response);
        active.virtual_group = 31;
        assert!(active.reports_access());
        let current = url.join("new#part").unwrap();
        let selection = Selection::script(&active, &super::super::blank_response(&current));
        assert!(selection.replacement.is_none());
        let replaced = selection.policy;
        assert_eq!(replaced.address(), Some(&current));
        assert_eq!(replaced.report_only, Value::SameOrigin);
        assert_eq!(replaced.value, Value::SameOriginAllowPopups);
        assert_eq!(replaced.virtual_group, 31);
        assert!(!replaced.reports_access());
    }

    #[test]
    fn cross_origin_opener_policy_parses_the_entire_item_and_requires_secure_transport() {
        let field = |s: &str| ("Cross-Origin-Opener-Policy".into(), s.to_owned());
        let strict = field(r#"same-origin; report-to="endpoint""#);
        assert_eq!(
            Value::obtain(std::slice::from_ref(&strict), true),
            Value::SameOrigin
        );
        assert_eq!(
            Value::obtain(std::slice::from_ref(&strict), false),
            Value::UnsafeNone
        );
        assert_eq!(
            Value::obtain(&[strict.clone(), strict.clone()], true),
            Value::UnsafeNone
        );
        for bad in [
            "Same-Origin",
            "same-origin-plus-COEP",
            r#""same-origin""#,
            "same-origin;bad=",
            "same-origin, unsafe-none",
        ] {
            assert_eq!(
                Value::obtain(&[field(bad)], true),
                Value::UnsafeNone,
                "{bad}"
            );
        }
        for coep in ["require-corp", "credentialless"] {
            assert_eq!(
                Value::obtain(
                    &[
                        strict.clone(),
                        ("cross-origin-embedder-policy".into(), coep.into())
                    ],
                    true
                ),
                Value::SameOriginPlusCoep
            );
        }
    }

    #[test]
    fn cross_origin_opener_policy_exception_is_for_the_initial_navigation_only() {
        let origin = url::Url::parse("https://a.example.test").unwrap().origin();
        let other = url::Url::parse("https://a.example.test:8443")
            .unwrap()
            .origin();
        let plain = Policy::default();
        for value in [Value::SameOriginAllowPopups, Value::NoopenerAllowPopups] {
            let a = value.bind(origin.clone());
            assert!(!a.switches(&plain, true));
            assert!(a.switches(&plain, false));
            assert!(!a.switches(&a, false));
            assert_eq!(a.switches(&a, true), value == Value::NoopenerAllowPopups);
            assert!(a.switches(&value.bind(other.clone()), false));
        }
        let strict = Value::SameOrigin.bind(origin.clone());
        assert!(strict.switches(&plain, true));
        assert!(!strict.switches(&strict, true));
        let isolated = Value::SameOriginPlusCoep.bind(origin.clone());
        assert!(strict.switches(&isolated, false));
        let selected = Selection::new(&isolated, false, &[plain], isolated.clone(), None);
        let group = selected.replacement.unwrap();
        assert!(group.obtain(other, false, false).origin_keyed);
        assert!(group.obtain(origin, false, false).origin_keyed);
        assert!(
            Selection::new(&strict, false, &[], strict.clone(), None)
                .replacement
                .is_none()
        );
    }
}
