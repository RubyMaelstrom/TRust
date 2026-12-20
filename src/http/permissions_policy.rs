//! Permissions Policy §§4–6 and §9 (webappsec-permissions-policy@0ee9044d).
//! A document's policy consists of inherited permissions and response
//! declarations. The container uses its parent's declarations for *both*
//! origins before considering allow/allowfullscreen. Attribute edits affect
//! a prospective navigation, never an already installed policy.

use super::embedding::url_source_matches;
use serde::{Deserialize, Serialize};
use url::{Origin, Url};

/// Features controlled by TRust. Each has a default allowlist of 'self'
/// (HTML #policy-controlled-features, Fullscreen, EME, Device Orientation,
/// Media Capture and Streams, and Screen Capture).
/// The bit position is private and shared only by policies in this process.
pub(crate) const FEATURES: [&str; 11] = [
    "accelerometer",
    "autoplay",
    "camera",
    "cross-origin-isolated",
    "display-capture",
    "encrypted-media",
    "focus-without-user-activation",
    "fullscreen",
    "gyroscope",
    "magnetometer",
    "microphone",
];
const _: () = assert!(FEATURES.len() <= u16::BITS as usize);

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) struct Feature(u8);
impl Feature {
    pub(crate) fn all() -> impl Iterator<Item = Self> {
        (0..FEATURES.len()).map(|index| Self(index as u8))
    }
    pub(crate) fn name(self) -> &'static str {
        FEATURES[usize::from(self.0)]
    }
    pub(crate) fn parse(name: &str) -> Option<Self> {
        FEATURES
            .iter()
            .position(|s| *s == name)
            .map(|i| Self(i as u8))
    }
    fn bit(self) -> u16 {
        1 << self.0
    }
}

#[derive(Debug, Default, Clone, Serialize, Deserialize)]
struct Allowlist {
    all: bool,
    own: bool,
    src: bool,
    expressions: Vec<String>,
}

impl Allowlist {
    fn matches(&self, origin: &Origin, own: Option<&Origin>, src: Option<&Origin>) -> bool {
        if self.all || self.own && Some(origin) == own || self.src && Some(origin) == src {
            return true;
        }
        if self.expressions.is_empty() || !origin.is_tuple() {
            return false;
        }
        let Ok(url) = Url::parse(&origin.ascii_serialization()) else {
            return false;
        };
        self.expressions
            .iter()
            .any(|source| url_source_matches(source, &url, origin, false))
    }
    fn serialize(&self, own: &Origin) -> Vec<String> {
        if self.all {
            return vec!["*".into()];
        }
        // Only response declarations are observable. A frame's observable
        // policy has inherited values and an empty declared policy.
        let mut result = Vec::with_capacity(self.expressions.len() + usize::from(self.own));
        if self.own {
            result.push(own.ascii_serialization());
        }
        result.extend(self.expressions.iter().cloned());
        result
    }
}

/// CSP 3 #grammardef-host-source and #grammardef-scheme-source. The header
/// grammar accepts expressions, whereas the allow attribute parses URLs.
fn source_expression(source: &str) -> bool {
    let scheme = |value: &str| {
        value
            .as_bytes()
            .first()
            .is_some_and(u8::is_ascii_alphabetic)
            && value
                .bytes()
                .all(|c| c.is_ascii_alphanumeric() || matches!(c, b'+' | b'-' | b'.'))
    };
    if let Some(candidate) = source.strip_suffix(':') {
        return scheme(candidate);
    }
    let authority = if let Some((s, rest)) = source.split_once("://") {
        if !scheme(s) {
            return false;
        }
        rest
    } else {
        source
    };
    let (host, path) = authority.split_once('/').unwrap_or((authority, ""));
    if path.starts_with('/') {
        return false;
    }
    let mut bytes = path.bytes();
    while let Some(c) = bytes.next() {
        if c == b'%' {
            if !(bytes.next().is_some_and(|c| c.is_ascii_hexdigit())
                && bytes.next().is_some_and(|c| c.is_ascii_hexdigit()))
            {
                return false;
            }
        } else if !(c.is_ascii_alphanumeric() || b"-._~!$&'()*+=:@/".contains(&c)) {
            return false;
        }
    }
    let host = if let Some((name, port)) = host.split_once(':') {
        if port != "*" && (port.is_empty() || !port.bytes().all(|c| c.is_ascii_digit())) {
            return false;
        }
        name
    } else {
        host
    };
    if host == "*" {
        return true;
    }
    let domain = host.strip_prefix("*.").unwrap_or(host);
    domain
        .strip_suffix('.')
        .unwrap_or(domain)
        .split('.')
        .all(|label| {
            !label.is_empty()
                && label
                    .bytes()
                    .all(|c| c.is_ascii_alphanumeric() || c == b'-')
        })
}

#[derive(Debug, Clone, Serialize, Deserialize)]
struct Rule {
    feature: Feature,
    allow: Allowlist,
    endpoint: Option<String>,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
struct Declarations(Vec<Rule>);

impl Declarations {
    fn is_empty(&self) -> bool {
        self.0.is_empty()
    }

    fn get(&self, feature: Feature) -> Option<&Rule> {
        self.0.iter().find(|rule| rule.feature == feature)
    }

    /// §§5.2, 9.1 and 9.2. Combine repeated field lines before parsing.
    /// RFC 9651 §4.2.2 specifies last-wins dictionary keys. Ignore unknown
    /// members and invalid inner items, retaining explicit empty lists.
    fn header(headers: &[(String, String)], name: &str) -> Self {
        let mut result = Self::default();
        let Some(raw) = super::header_list_get(headers, name) else {
            return result;
        };
        let Ok(items) = sfv::Parser::new(raw.as_ref()).parse::<sfv::Dictionary>() else {
            return result;
        };
        for (key, value) in items {
            let Some(feature) = Feature::parse(key.as_str()) else {
                continue;
            };
            let (parts, params, inner) = match &value {
                sfv::ListEntry::Item(item) => (std::slice::from_ref(item), &item.params, false),
                sfv::ListEntry::InnerList(list) => (list.items.as_slice(), &list.params, true),
            };
            let mut allow = Allowlist::default();
            let mut expressions = std::collections::HashSet::new();
            for item in parts {
                if let Some(token) = item.bare_item.as_token() {
                    match token.as_str() {
                        "*" => {
                            allow = Allowlist {
                                all: true,
                                ..Default::default()
                            };
                            break;
                        }
                        "self" => allow.own = true,
                        _ => {}
                    }
                } else if let Some(source) = item.bare_item.as_string().map(|s| s.as_str())
                    && source_expression(source)
                    && expressions.insert(source)
                {
                    allow.expressions.push(source.to_owned());
                }
            }
            if !inner && !allow.all && !allow.own && allow.expressions.is_empty() {
                continue;
            }
            let endpoint = params
                .get("report-to")
                .and_then(|p| p.as_token())
                .map(|t| t.as_str().to_owned());
            result.0.push(Rule {
                feature,
                allow,
                endpoint,
            });
        }
        result
    }
}

/// §9.3–4. An iframe's first occurrence of a feature wins. Store the
/// keywords separately to preserve opaque origin identity until resolution.
#[derive(Debug, Default)]
pub(crate) struct Container {
    directives: Declarations,
    /// HTML #initialise-the-document-object. A freshly navigated document
    /// cannot already have set document.domain like its parent.
    pub(crate) parent_relaxed: bool,
}
impl Container {
    pub(crate) fn parse(allow: &str, fullscreen: bool) -> Self {
        let mut result = Declarations::default();
        for declaration in allow.split(';') {
            let mut tokens = declaration.split_ascii_whitespace();
            let Some(feature) = tokens.next().and_then(Feature::parse) else {
                continue;
            };
            if result.get(feature).is_some() {
                continue;
            }
            let mut list = Allowlist::default();
            let mut tokens = tokens.peekable();
            list.src = tokens.peek().is_none();
            let mut expressions = std::collections::HashSet::new();
            for token in tokens {
                if token == "*" {
                    list = Allowlist {
                        all: true,
                        ..Default::default()
                    };
                    break;
                }
                if token.eq_ignore_ascii_case("'self'") {
                    list.own = true;
                } else if token.eq_ignore_ascii_case("'src'") {
                    list.src = true;
                } else if let Ok(url) = Url::parse(token)
                    && url.scheme() != "blob"
                    && url.username().is_empty()
                    && url.password().is_none()
                    // §5.1 accepts a complete "*" token. Do not turn a
                    // literal '*' in a URL host into a header wildcard.
                    && !url.host_str().is_some_and(|s|s.contains('*'))
                    && let origin = url.origin()
                    && origin.is_tuple()
                {
                    let serialized = origin.ascii_serialization();
                    if expressions.insert(serialized.clone()) {
                        list.expressions.push(serialized);
                    }
                }
            }
            result.0.push(Rule {
                feature,
                allow: list,
                endpoint: None,
            });
        }
        if fullscreen
            && let Some(feature) = Feature::parse("fullscreen")
            && result.get(feature).is_none()
        {
            result.0.push(Rule {
                feature,
                allow: Allowlist {
                    all: true,
                    ..Default::default()
                },
                endpoint: None,
            });
        }
        Self {
            directives: result,
            parent_relaxed: false,
        }
    }
}

/// Immutable on a Document after navigation. Only declarations are sent
/// through the private navigation response boundary. A response cannot
/// choose its own inherited policy.
#[derive(Debug, Default, Clone, Serialize, Deserialize)]
pub(crate) struct Policy {
    #[serde(skip)]
    disabled: u16,
    enforce: Declarations,
    report: Declarations,
}
impl Policy {
    pub(crate) fn headers(headers: &[(String, String)]) -> Self {
        Self {
            disabled: 0,
            enforce: Declarations::header(headers, "permissions-policy"),
            report: Declarations::header(headers, "permissions-policy-report-only"),
        }
    }
    pub(crate) fn is_empty(&self) -> bool {
        self.disabled == 0 && self.enforce.is_empty() && self.report.is_empty()
    }
    pub(crate) fn bytes(&self) -> usize {
        [&self.enforce, &self.report]
            .into_iter()
            .map(|d| {
                d.0.capacity() * std::mem::size_of::<Rule>()
                    + d.0
                        .iter()
                        .map(|r| {
                            r.allow.expressions.capacity() * std::mem::size_of::<String>()
                                + r.allow
                                    .expressions
                                    .iter()
                                    .map(String::capacity)
                                    .sum::<usize>()
                                + r.endpoint.as_ref().map_or(0, String::capacity)
                        })
                        .sum::<usize>()
            })
            .sum()
    }

    /// §9.7. A missing response declaration permits delegation, but
    /// without a container directive the feature's default still applies.
    pub(crate) fn inherit(
        &mut self,
        parent: &Self,
        container: &Container,
        parent_origin: &Origin,
        src: &Origin,
        target: &Origin,
    ) {
        self.disabled = parent.inherited(&parent.enforce, container, parent_origin, src, target);
    }

    fn inherited(
        &self,
        declarations: &Declarations,
        container: &Container,
        parent_origin: &Origin,
        src: &Origin,
        target: &Origin,
    ) -> u16 {
        if container.directives.is_empty() && declarations.is_empty() {
            return if parent_origin == target {
                self.disabled
            } else {
                u16::MAX >> (u16::BITS - FEATURES.len() as u32)
            };
        }
        let mut disabled = self.disabled;
        let own = (!container.parent_relaxed).then_some(parent_origin);
        for feature in Feature::all() {
            let bit = feature.bit();
            if self.disabled & bit != 0 {
                continue;
            }
            if let Some(rule) = declarations.get(feature)
                && (!rule.allow.matches(parent_origin, Some(parent_origin), None)
                    || !rule.allow.matches(target, own, None))
            {
                disabled |= bit;
                continue;
            }
            let delegated = container
                .directives
                .get(feature)
                .map_or(parent_origin == target, |rule| {
                    rule.allow.matches(target, own, Some(src))
                });
            if !delegated {
                disabled |= bit;
            }
        }
        disabled
    }

    /// Permissions Policy #algo-check-potential-violation-in-container.
    /// Enforced violations take precedence. Inspect the container and
    /// declared origin without exposing a loaded child's actual policy.
    pub(crate) fn potential<'a>(
        &'a self,
        container: &Container,
        own: &Origin,
        src: &Origin,
    ) -> impl Iterator<Item = (Feature, &'static str, Option<&'a str>)> {
        let mask = self.inherited(&self.enforce, container, own, src, src);
        let report = if self.report.is_empty() {
            0
        } else {
            self.inherited(&self.report, container, own, src, src)
        };
        Feature::all().filter_map(move |feature| {
            let (disposition, rules) = if mask & feature.bit() != 0 {
                ("enforce", &self.enforce)
            } else if report & feature.bit() != 0 {
                ("report", &self.report)
            } else {
                return None;
            };
            Some((
                feature,
                disposition,
                rules.get(feature).and_then(|r| r.endpoint.as_deref()),
            ))
        })
    }

    /// §9.9. An absent declaration falls back to the default allowlist.
    pub(crate) fn allows(&self, feature: Feature, own: &Origin, target: &Origin) -> bool {
        if self.disabled & feature.bit() != 0 {
            return false;
        }
        self.enforce
            .get(feature)
            .map_or(own == target, |r| r.allow.matches(target, Some(own), None))
    }
    pub(crate) fn allowlist(&self, feature: Feature, own: &Origin) -> Vec<String> {
        if !self.allows(feature, own, own) {
            return vec![];
        }
        self.enforce.get(feature).map_or_else(
            || vec![own.ascii_serialization()],
            |r| r.allow.serialize(own),
        )
    }
    pub(crate) fn violation(
        &self,
        feature: Feature,
        own: &Origin,
    ) -> Option<(&'static str, Option<&str>)> {
        if !self.allows(feature, own, own) {
            return Some((
                "enforce",
                self.enforce
                    .get(feature)
                    .and_then(|r| r.endpoint.as_deref()),
            ));
        }
        if let Some(rule) = self.report.get(feature)
            && !rule.allow.matches(own, Some(own), None)
        {
            return Some(("report", rule.endpoint.as_deref()));
        }
        None
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    fn origin(s: &str) -> Origin {
        Url::parse(s).unwrap().origin()
    }
    fn policy(value: &str) -> Policy {
        Policy::headers(&[("Permissions-Policy".into(), value.into())])
    }
    fn fullscreen() -> Feature {
        Feature::parse("fullscreen").unwrap()
    }

    #[test]
    fn header_members_follow_structured_fields_and_permissions_grammar() {
        let own = origin("https://a.test/");
        let other = origin("https://b.test");
        let f = fullscreen();
        let pp = Policy::headers(&[
            (
                "PERMISSIONS-policy".into(),
                "fullscreen=*, autoplay=()".into(),
            ),
            (
                "permissions-policy".into(),
                r#"fullscreen=(self "https://*.test" ?0 "https://*.test");report-to=first"#.into(),
            ),
        ]);
        assert_eq!(pp.allowlist(f, &own), ["https://a.test", "https://*.test"]);
        assert!(pp.allows(f, &own, &other));
        assert!(!pp.allows(f, &own, &origin("https://test")));
        assert!(!pp.allows(f, &own, &origin("https://b.test:8080")));
        assert!(!pp.allows(Feature::parse("autoplay").unwrap(), &own, &own));
        assert!(pp.bytes() > 0);
        assert!(policy("fullscreen=(), invalid=(").is_empty());
        assert!(policy("fullscreen=?0, unknown=self").is_empty());
        assert!(policy("fullscreen=(?)").is_empty());
        assert!(!policy("fullscreen=()").allows(f, &own, &own));
        assert!(policy("fullscreen=(?0 12)").allowlist(f, &own).is_empty());
        assert!(policy("fullscreen=(?0 * self)").allows(f, &own, &Origin::new_opaque()));
        assert!(policy(r#"fullscreen="https://a.test""#).allows(f, &own, &own));
        assert!(!policy(r#"fullscreen=("https://user@a.test")"#).allows(f, &own, &own));
        assert!(policy(r#"fullscreen=("https:")"#).allows(f, &own, &other));
        assert!(!policy(r#"fullscreen=("https://b.test")"#).allows(f, &own, &own));
        assert!(policy("fullscreen=self").allowlist(f, &own) == ["https://a.test"]);
        assert!(Feature::parse("FullScreen").is_none());
    }

    #[test]
    fn frame_inheritance_needs_both_origins_and_cannot_be_reenabled() {
        let a = origin("https://a.test");
        let b = origin("https://b.test");
        let c = origin("https://c.test");
        let f = fullscreen();
        let parent = policy(r#"fullscreen=(self "https://b.test")"#);
        let mut child = policy("fullscreen=*");
        let wildcard = Container::parse("fullscreen *", false);
        let first = Container::parse("fullscreen 'none'; fullscreen *", true);
        child.inherit(&parent, &first, &a, &a, &a);
        assert!(!child.allows(f, &a, &a));
        let mut grandchild = policy("fullscreen=*");
        grandchild.inherit(&child, &wildcard, &a, &b, &b);
        assert!(!grandchild.allows(f, &b, &b));
        child.inherit(&parent, &Container::default(), &a, &b, &b);
        assert!(!child.allows(f, &b, &b));
        child.inherit(&parent, &Container::parse("", true), &a, &b, &b);
        assert!(child.allows(f, &b, &b));
        child.inherit(&parent, &wildcard, &a, &b, &c);
        assert!(!child.allows(f, &c, &c));
        child.inherit(
            &policy(r#"fullscreen=("https://b.test")"#),
            &wildcard,
            &a,
            &b,
            &b,
        );
        assert!(!child.allows(f, &b, &b));
        child.inherit(&parent, &Container::parse("fullscreen", false), &a, &b, &b);
        assert!(child.allows(f, &b, &b));
        child.inherit(
            &parent,
            &Container::parse("fullscreen 'sRc'", false),
            &a,
            &b,
            &a,
        );
        assert!(!child.allows(f, &a, &a));
        child.inherit(
            &parent,
            &Container::parse("fullscreen https://b.test/path", false),
            &a,
            &a,
            &b,
        );
        assert!(child.allows(f, &b, &b));
    }

    #[test]
    fn container_sources_distinguish_origins_domain_relaxation_and_reporting() {
        let own = origin("https://example.test");
        let grandchild = origin("https://a.example.test");
        let parent = Policy::headers(&[
            (
                "permissions-policy".into(),
                "fullscreen=self,camera=()".into(),
            ),
            (
                "permissions-policy-report-only".into(),
                "autoplay=(),camera=()".into(),
            ),
        ]);
        let mut rules = Container::parse("fullscreen 'self'; camera *", false);
        let potential: Vec<_> = parent
            .potential(&rules, &own, &own)
            .map(|(f, d, _)| (f.name(), d))
            .collect();
        assert_eq!(potential, [("autoplay", "report"), ("camera", "enforce")]);
        let mut child = Policy::default();
        rules.parent_relaxed = true;
        child.inherit(&parent, &rules, &own, &own, &own);
        assert!(!child.allows(fullscreen(), &own, &own));
        let literal = Container::parse("fullscreen https://*.example.test", false);
        child.inherit(&Policy::default(), &literal, &own, &grandchild, &grandchild);
        assert!(!child.allows(fullscreen(), &grandchild, &grandchild));
    }

    #[test]
    fn opaque_origins_keep_identity_and_reporting_is_separate() {
        let opaque = Origin::new_opaque();
        let f = fullscreen();
        let mut child = Policy::default();
        let c = Container::parse("fullscreen 'src'", true);
        let parent = origin("https://a.test");
        child.inherit(&Policy::default(), &c, &parent, &opaque, &opaque);
        assert!(child.allows(f, &opaque, &opaque));
        assert!(!child.allows(f, &opaque, &Origin::new_opaque()));
        let pp = Policy::headers(&[(
            "Permissions-Policy-Report-Only".into(),
            "fullscreen=();report-to=reporting".into(),
        )]);
        assert!(pp.allows(f, &parent, &parent));
        assert_eq!(
            pp.violation(f, &parent),
            Some(("report", Some("reporting")))
        );
        assert_eq!(
            policy("fullscreen=();report-to=site").violation(f, &parent),
            Some(("enforce", Some("site")))
        );
        assert_eq!(
            policy(r#"fullscreen=();report-to="site""#).violation(f, &parent),
            Some(("enforce", None))
        );
    }
}
