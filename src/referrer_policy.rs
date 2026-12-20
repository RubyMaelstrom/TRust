//! Referrer Policy §8.1–8.4 (recorded W3C snapshot cc435b05, 2026-09-06).
//! This operates on request metadata, not a reconstruction from a destination
//! Document's URL. Redirects carry the already-reduced referrer forward.
use std::sync::{
    OnceLock,
    atomic::{AtomicU8, Ordering},
};
use url::{Host, Url};

#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub enum ReferrerPolicy {
    NoReferrer,
    NoReferrerWhenDowngrade,
    Origin,
    OriginWhenCrossOrigin,
    SameOrigin,
    StrictOrigin,
    #[default]
    StrictOriginWhenCrossOrigin,
    UnsafeUrl,
}

/// Referrer Policy #determine-requests-referrer and #user-controls.
/// A browser preference can remove information from the author's result.
/// This setting is process-wide, like the cookie preference, and stores no
/// browsing data. Changing it cannot recover a referrer lost on a redirect.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
#[repr(u8)]
pub(crate) enum Limit {
    #[default]
    Standard,
    Strict,
    SameOrigin,
    Off,
}

impl Limit {
    const VALUES: [Self; 4] = [Self::Standard, Self::Strict, Self::SameOrigin, Self::Off];

    pub(crate) fn parse(value: &str) -> Option<Self> {
        Self::VALUES.into_iter().find(|limit| limit.name() == value)
    }

    pub(crate) fn name(self) -> &'static str {
        match self {
            Self::Standard => "standard",
            Self::Strict => "strict",
            Self::SameOrigin => "same-origin",
            Self::Off => "off",
        }
    }

    fn setting() -> &'static AtomicU8 {
        static SETTING: OnceLock<AtomicU8> = OnceLock::new();
        SETTING.get_or_init(|| {
            let limit = std::env::var("TRUST_REFERRER_LIMIT")
                .ok()
                .and_then(|s| Self::parse(&s))
                .unwrap_or_default();
            AtomicU8::new(limit as u8)
        })
    }

    pub(crate) fn current() -> Self {
        Self::VALUES[Self::setting().load(Ordering::Relaxed) as usize]
    }

    pub(crate) fn apply(self) {
        Self::setting().store(self as u8, Ordering::Relaxed);
    }
}

impl ReferrerPolicy {
    pub fn parse(value: &str) -> Option<Self> {
        Some(match value {
            "no-referrer" => Self::NoReferrer,
            "no-referrer-when-downgrade" => Self::NoReferrerWhenDowngrade,
            "origin" => Self::Origin,
            "origin-when-cross-origin" => Self::OriginWhenCrossOrigin,
            "same-origin" => Self::SameOrigin,
            "strict-origin" => Self::StrictOrigin,
            "strict-origin-when-cross-origin" => Self::StrictOriginWhenCrossOrigin,
            "unsafe-url" => Self::UnsafeUrl,
            _ => return None,
        })
    }

    /// The policy's keyword (Referrer Policy §3).
    pub fn as_str(self) -> &'static str {
        match self {
            Self::NoReferrer => "no-referrer",
            Self::NoReferrerWhenDowngrade => "no-referrer-when-downgrade",
            Self::Origin => "origin",
            Self::OriginWhenCrossOrigin => "origin-when-cross-origin",
            Self::SameOrigin => "same-origin",
            Self::StrictOrigin => "strict-origin",
            Self::StrictOriginWhenCrossOrigin => "strict-origin-when-cross-origin",
            Self::UnsafeUrl => "unsafe-url",
        }
    }

    /// HTML #meta-referrer steps 4-6: the `content` value of a
    /// `<meta name=referrer>`, ASCII-lowercased, with its legacy keywords
    /// ("never", "default", "always", "origin-when-crossorigin") mapped to the
    /// policies they stand for. None when the value is not a referrer policy.
    pub fn parse_meta(value: &str) -> Option<Self> {
        let value = value.to_ascii_lowercase();
        match value.as_str() {
            "never" => Some(Self::NoReferrer),
            "default" => Some(Self::default()),
            "always" => Some(Self::UnsafeUrl),
            "origin-when-crossorigin" => Some(Self::OriginWhenCrossOrigin),
            other => Self::parse(other),
        }
    }

    /// A referrer policy attribute's state (HTML #referrer-policy-attributes): an
    /// ASCII case-insensitive keyword, with the empty string as the missing and
    /// invalid value default (None).
    pub fn parse_attribute(value: &str) -> Option<Self> {
        Self::parse(&value.to_ascii_lowercase())
    }

    pub fn from_headers(headers: &[(String, String)]) -> Option<Self> {
        // §8.1 keeps the last recognized policy across the header list.
        headers
            .iter()
            .filter(|(name, _)| name.eq_ignore_ascii_case("referrer-policy"))
            .flat_map(|(_, value)| value.split(','))
            .filter_map(|value| Self::parse(value.trim_matches([' ', '\t'])))
            .next_back()
    }

    pub fn determine(self, source: &Url, destination: &Url) -> Option<Url> {
        self.determine_with_limit(source, destination, Limit::current())
    }

    fn determine_with_limit(self, source: &Url, destination: &Url, limit: Limit) -> Option<Url> {
        // A local scheme is never an HTTP referrer source. Avoid copying
        // any URL until we know the request is allowed to send a referrer.
        if !matches!(source.scheme(), "http" | "https")
            || self == Self::NoReferrer
            || limit == Limit::Off
        {
            return None;
        }
        let same = if destination.scheme() == "blob" {
            source.origin() == destination.origin()
        } else {
            crate::http::same_origin_for_host(source, destination)
        };
        if !same && (limit == Limit::SameOrigin || self == Self::SameOrigin) {
            return None;
        }
        let strict = limit == Limit::Strict
            || matches!(
                self,
                Self::StrictOrigin
                    | Self::StrictOriginWhenCrossOrigin
                    | Self::NoReferrerWhenDowngrade
            );
        if !same && strict && trustworthy(source) && !trustworthy(destination) {
            return None;
        }
        let origin_only = matches!(self, Self::Origin | Self::StrictOrigin)
            || (!same
                && (limit == Limit::Strict
                    || matches!(
                        self,
                        Self::OriginWhenCrossOrigin | Self::StrictOriginWhenCrossOrigin
                    )));
        // Referrer Policy §8.4. Check the size of the stripped URL. The
        // credentials and fragment do not count toward the 4096 limit.
        let mut result = source.clone();
        result.set_fragment(None);
        if !result.username().is_empty() || result.password().is_some() {
            let _ = result.set_username("");
            let _ = result.set_password(None);
        }
        if origin_only || result.as_str().len() > 4096 {
            result.set_query(None);
            result.set_path("/");
        }
        Some(result)
    }
}

fn trustworthy(url: &Url) -> bool {
    // Secure Contexts #potentially-trustworthy-url: about:blank, about:srcdoc
    // and data: URLs are; a blob: URL is as its origin, that of the URL in
    // its path (URL #concept-url-origin).
    if matches!(url.as_str(), "about:blank" | "about:srcdoc") || url.scheme() == "data" {
        return true;
    }
    if url.scheme() == "blob" {
        return Url::parse(url.path())
            .ok()
            .filter(|inner| inner.scheme() != "blob")
            .is_some_and(|inner| trustworthy(&inner));
    }
    // Secure Contexts §3.1. The shared resolver confines the reserved
    // localhost namespace to loopback, even on IPv6-only networks.
    matches!(url.scheme(), "https" | "wss" | "file")
        || match url.host() {
            Some(Host::Ipv4(ip)) => ip.is_loopback(),
            Some(Host::Ipv6(ip)) => ip.is_loopback(),
            Some(Host::Domain(host)) => crate::net::localhost_name(host),
            _ => false,
        }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn referrer_policy_sanitizes_and_applies_all_eight_policies() {
        let source = Url::parse("https://user:secret@example.test/path?q=1#fragment").unwrap();
        let same = Url::parse("https://example.test/next").unwrap();
        let cross = Url::parse("https://other.test/").unwrap();
        let insecure = Url::parse("http://other.test/").unwrap();
        let full = Some("https://example.test/path?q=1");
        let origin = Some("https://example.test/");
        for (policy, expected) in [
            (ReferrerPolicy::NoReferrer, [None, None, None]),
            (ReferrerPolicy::NoReferrerWhenDowngrade, [full, full, None]),
            (ReferrerPolicy::Origin, [origin, origin, origin]),
            (
                ReferrerPolicy::OriginWhenCrossOrigin,
                [full, origin, origin],
            ),
            (ReferrerPolicy::SameOrigin, [full, None, None]),
            (ReferrerPolicy::StrictOrigin, [origin, origin, None]),
            (
                ReferrerPolicy::StrictOriginWhenCrossOrigin,
                [full, origin, None],
            ),
            (ReferrerPolicy::UnsafeUrl, [full, full, full]),
        ] {
            for (destination, expected) in [&same, &cross, &insecure].into_iter().zip(expected) {
                assert_eq!(
                    policy
                        .determine(&source, destination)
                        .as_ref()
                        .map(Url::as_str),
                    expected,
                    "{policy:?}"
                );
            }
        }
        let long = Url::parse(&format!("https://example.test/{}", "x".repeat(4096))).unwrap();
        assert_eq!(
            ReferrerPolicy::UnsafeUrl
                .determine(&long, &same)
                .as_ref()
                .map(Url::as_str),
            origin
        );
        let loopback = Url::parse("http://127.0.0.1:1234/").unwrap();
        for host in ["localhost", "media.localhost."] {
            let local = Url::parse(&format!("http://{host}:8000/private?view=1")).unwrap();
            assert_eq!(ReferrerPolicy::default().determine(&local, &insecure), None);
            assert_eq!(
                ReferrerPolicy::default().determine(&local, &local),
                Some(local)
            );
        }
        assert!(
            ReferrerPolicy::default()
                .determine(&source, &loopback)
                .is_some()
        );
        assert!(
            ReferrerPolicy::default()
                .determine(&loopback, &insecure)
                .is_none()
        );
        let data = Url::parse("data:text/html,hello").unwrap();
        assert!(ReferrerPolicy::UnsafeUrl.determine(&data, &same).is_none());
        assert_eq!(
            ReferrerPolicy::from_headers(&[(
                "Referrer-Policy".into(),
                "origin, nonsense, no-referrer, UNKNOWN".into()
            )]),
            Some(ReferrerPolicy::NoReferrer)
        );
    }

    #[test]
    fn referrer_limits_only_reduce_page_policy_on_each_hop() {
        let source = Url::parse("https://user:private@news.test/story?article=42#part").unwrap();
        let local = Url::parse("https://news.test/reply").unwrap();
        let cdn = Url::parse("https://cdn.news.test/lib").unwrap();
        let port = Url::parse("https://news.test:8443/avatar").unwrap();
        let public = Url::parse("http://plain.test/path").unwrap();
        let inner = Url::parse("blob:https://news.test/id").unwrap();
        let full = Url::parse("https://news.test/story?article=42").unwrap();
        let origin = Url::parse("https://news.test/").unwrap();
        for (slot, limit) in Limit::VALUES.into_iter().enumerate() {
            assert_eq!(slot, limit as usize);
            assert_eq!(Limit::parse(limit.name()), Some(limit));
            for destination in [&local, &cdn, &port, &public, &inner] {
                assert_eq!(
                    ReferrerPolicy::NoReferrer.determine_with_limit(&source, destination, limit),
                    None
                );
            }
            for destination in [&local, &inner] {
                let unsafe_url =
                    ReferrerPolicy::UnsafeUrl.determine_with_limit(&source, destination, limit);
                assert_eq!(unsafe_url.as_ref(), (limit != Limit::Off).then_some(&full));
                let reduced =
                    ReferrerPolicy::Origin.determine_with_limit(&source, destination, limit);
                assert_eq!(reduced.as_ref(), (limit != Limit::Off).then_some(&origin));
            }
            for destination in [&cdn, &port] {
                let result =
                    ReferrerPolicy::UnsafeUrl.determine_with_limit(&source, destination, limit);
                let expected = match limit {
                    Limit::Standard => Some(&full),
                    Limit::Strict => Some(&origin),
                    _ => None,
                };
                assert_eq!(result.as_ref(), expected);
                assert_eq!(
                    ReferrerPolicy::SameOrigin.determine_with_limit(&source, destination, limit),
                    None
                );
            }
            for policy in [ReferrerPolicy::UnsafeUrl, ReferrerPolicy::Origin] {
                let downgraded = policy.determine_with_limit(&source, &public, limit);
                assert_eq!(downgraded.is_some(), limit == Limit::Standard);
            }
        }
        let hop = ReferrerPolicy::UnsafeUrl
            .determine_with_limit(&source, &cdn, Limit::Strict)
            .unwrap();
        assert_eq!(
            ReferrerPolicy::UnsafeUrl.determine_with_limit(&hop, &local, Limit::Standard),
            Some(origin)
        );
        assert_eq!(Limit::parse("unsafe-url"), None);
    }

    #[test]
    fn meta_and_attribute_values_follow_html() {
        // HTML #meta-referrer steps 4-6 (ASCII-lowercased content; legacy
        // keywords) and #referrer-policy-attributes (case-insensitive
        // keywords; missing, empty and invalid values are the empty state).
        for (value, expected) in [
            ("never", Some(ReferrerPolicy::NoReferrer)),
            ("DEFAULT", Some(ReferrerPolicy::StrictOriginWhenCrossOrigin)),
            ("Always", Some(ReferrerPolicy::UnsafeUrl)),
            (
                "origin-when-crossorigin",
                Some(ReferrerPolicy::OriginWhenCrossOrigin),
            ),
            ("Same-Origin", Some(ReferrerPolicy::SameOrigin)),
            ("", None),
            (" origin", None),
            ("bogus", None),
        ] {
            assert_eq!(ReferrerPolicy::parse_meta(value), expected, "{value}");
        }
        assert_eq!(
            ReferrerPolicy::parse_attribute("NO-REFERRER"),
            Some(ReferrerPolicy::NoReferrer)
        );
        assert_eq!(ReferrerPolicy::parse_attribute("never"), None);
        assert_eq!(ReferrerPolicy::parse_attribute(""), None);
        // #parse-referrer-policy-from-header: the last recognized token wins.
        let headers = [
            (
                String::from("Referrer-Policy"),
                String::from("origin, bogus"),
            ),
            (
                String::from("referrer-policy"),
                String::from("unsafe-url,  ,nonsense"),
            ),
        ];
        assert_eq!(
            ReferrerPolicy::from_headers(&headers),
            Some(ReferrerPolicy::UnsafeUrl)
        );
        for policy in [
            ReferrerPolicy::NoReferrer,
            ReferrerPolicy::NoReferrerWhenDowngrade,
            ReferrerPolicy::Origin,
            ReferrerPolicy::OriginWhenCrossOrigin,
            ReferrerPolicy::SameOrigin,
            ReferrerPolicy::StrictOrigin,
            ReferrerPolicy::StrictOriginWhenCrossOrigin,
            ReferrerPolicy::UnsafeUrl,
        ] {
            assert_eq!(ReferrerPolicy::parse(policy.as_str()), Some(policy));
        }
    }
}
