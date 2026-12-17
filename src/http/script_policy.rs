//! CSP3 #directive-script-src-elem / #directive-script-src-attr and
//! #script-checks (W3C webappsec-csp e3461f7c). Every policy has an
//! independent fallback list. Only URL-bound requests need checking again
//! at redirects; parser metadata, nonce and integrity are preparation-time
//! values and cannot be reread from a mutated element.

use super::embedding::{ContentPolicy, url_source_matches};
use sha2::{Digest, Sha256, Sha384, Sha512};
use std::sync::Mutex;
use url::{Origin, Url};

/// CSP #create-violation-for-request: only the *initial* URL can be
/// reported to the client. Do not expose a redirect target, which can
/// contain private data. The network task records only policy indices.
#[derive(Debug)]
pub(crate) struct RequestPolicy {
    pub(crate) origin: Origin,
    pub(crate) lists: Vec<ContentPolicy>,
    pub(crate) target: Target,
}

#[derive(Debug)]
pub(crate) enum Target {
    Script,
    Connection(Connection),
    Resource(Box<Resource>),
}

/// CSP3 #effective-directive-for-a-request and #directive-fallback-list.
/// Fetch checks the client policy before caches and on each redirect. The
/// report goes to the initial client even if a request finishes off-thread.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) enum Directive {
    Image,
    Style,
    Font,
    Media,
    Connect,
}

impl Directive {
    pub(crate) fn for_destination(destination: &str) -> Option<Self> {
        Some(match destination {
            "image" => Self::Image,
            "style" => Self::Style,
            "font" => Self::Font,
            "audio" | "video" | "track" => Self::Media,
            "" | "json" | "text" => Self::Connect,
            _ => return None,
        })
    }

    pub(crate) fn name(self) -> &'static str {
        match self {
            Self::Image => "img-src",
            Self::Style => "style-src-elem",
            Self::Font => "font-src",
            Self::Media => "media-src",
            Self::Connect => "connect-src",
        }
    }

    fn sources(self, policy: &ContentPolicy) -> Option<std::str::SplitAsciiWhitespace<'_>> {
        policy
            .directive_tokens(self.name())
            .or_else(|| {
                if self == Self::Style {
                    policy.directive_tokens("style-src")
                } else {
                    None
                }
            })
            .or_else(|| policy.directive_tokens("default-src"))
    }
}

pub(crate) type Reporter = std::sync::Arc<dyn Fn(&str, Directive, &ContentPolicy) + Send + Sync>;

pub(crate) struct Resource {
    directive: Directive,
    initial: String,
    report: Option<Reporter>,
    reported: Mutex<Vec<usize>>,
}

impl std::fmt::Debug for Resource {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Resource")
            .field("directive", &self.directive)
            .finish_non_exhaustive()
    }
}

#[derive(Debug)]
pub(crate) struct Connection {
    pub(crate) initial: String,
    pub(crate) violations: Mutex<Vec<usize>>,
}

impl RequestPolicy {
    pub(crate) fn resource(
        origin: Origin,
        policies: &[ContentPolicy],
        directive: Directive,
        nonce: &str,
        initial: &str,
        report: Option<Reporter>,
    ) -> Option<Self> {
        let lists: Vec<_> = policies
            .iter()
            .filter(|p| {
                let Some(mut sources) = directive.sources(p) else {
                    return false;
                };
                // CSP3 #style-src-elem-pre-request and post-request. A
                // matching nonce permits the request independently of its URL.
                directive != Directive::Style
                    || nonce.is_empty()
                    || !sources.any(|s| {
                        nonce_or_hash(s).is_some_and(|(kind, value)| {
                            kind.eq_ignore_ascii_case("nonce") && value == nonce
                        })
                    })
            })
            .cloned()
            .collect();
        (!lists.is_empty()).then(|| Self {
            origin,
            lists,
            target: Target::Resource(Box::new(Resource {
                directive,
                initial: initial.to_owned(),
                report,
                reported: Mutex::default(),
            })),
        })
    }

    /// An enforced font policy can stop a redirect. Share in-flight
    /// bytes and failures only with clients that can follow the same hops.
    /// A report-only list still checks the result in each client.
    pub(crate) fn enforced_font_policies(&self) -> Option<Vec<ContentPolicy>> {
        if !matches!(&self.target,Target::Resource(resource) if resource.directive==Directive::Font)
        {
            return None;
        }
        let enforced: Vec<_> = self
            .lists
            .iter()
            .filter(|p| !p.report_only)
            .cloned()
            .collect();
        (!enforced.is_empty()).then_some(enforced)
    }

    /// Fetch #main-fetch checks a request before following each
    /// redirect. Reusing a response from another consumer must preserve
    /// those checks against the new client's policy.
    pub(crate) fn permits_url_list(&self, urls: &[Url]) -> bool {
        urls.iter()
            .enumerate()
            .all(|(i, url)| self.permits(url, i != 0))
    }

    pub(crate) fn permits(&self, url: &Url, redirected: bool) -> bool {
        let connect = match &self.target {
            Target::Script => {
                return self
                    .lists
                    .iter()
                    .all(|p| p.report_only || p.permits_script_url(url, &self.origin, redirected));
            }
            Target::Resource(resource) => {
                let mut allowed = true;
                for (index, policy) in self.lists.iter().enumerate() {
                    if policy.permits_resource(resource.directive, url, &self.origin, redirected) {
                        continue;
                    }
                    allowed &= policy.report_only;
                    if let Some(report) = &resource.report {
                        // A response check can encounter the same violation
                        // the request already reported (including a preload).
                        let mut sent = resource.reported.lock().unwrap_or_else(|e| e.into_inner());
                        if !sent.contains(&index) {
                            sent.push(index);
                            drop(sent);
                            report(&resource.initial, resource.directive, policy);
                        }
                    }
                }
                return allowed;
            }
            Target::Connection(connect) => connect,
        };
        let mut allowed = true;
        for (index, policy) in self.lists.iter().enumerate() {
            if !policy.permits_connection(url, &self.origin, redirected) {
                allowed &= policy.report_only;
                // The prelude already handled the initial URL, including
                // for local schemes that never enter the HTTP layer.
                if redirected {
                    connect
                        .violations
                        .lock()
                        .unwrap_or_else(|e| e.into_inner())
                        .push(index);
                }
            }
        }
        allowed
    }

    pub(crate) fn take_reports(&self) -> Option<(&str, Vec<&ContentPolicy>)> {
        let Target::Connection(connect) = &self.target else {
            return None;
        };
        let mut slots = connect.violations.lock().unwrap_or_else(|e| e.into_inner());
        if slots.is_empty() {
            return None;
        }
        Some((
            &connect.initial,
            slots.drain(..).map(|i| &self.lists[i]).collect(),
        ))
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub(crate) enum Behavior {
    Style,
    StyleAttribute,
    Script,
    Attribute,
    Navigation,
    SpeculationRules,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Match {
    Allowed,
    Blocked,
    CheckUrl,
}

fn sources(policy: &str, attribute: bool) -> Option<std::str::SplitAsciiWhitespace<'_>> {
    let primary = if attribute {
        "script-src-attr"
    } else {
        "script-src-elem"
    };
    let mut chosen = None;
    let mut priority = 3;
    for directive in policy.split(';').filter(|d| d.is_ascii()) {
        let mut words = directive.split_ascii_whitespace();
        let Some(name) = words.next() else {
            continue;
        };
        if name.eq_ignore_ascii_case(primary) {
            return Some(words);
        }
        if name.eq_ignore_ascii_case("script-src") && priority > 1 {
            chosen = Some(words);
            priority = 1;
        } else if name.eq_ignore_ascii_case("default-src") && priority > 2 {
            chosen = Some(words);
            priority = 2;
        }
    }
    chosen
}

fn nonce_or_hash(token: &str) -> Option<(&str, &str)> {
    let (kind, value) = token
        .strip_prefix('\'')?
        .strip_suffix('\'')?
        .split_once('-')?;
    if !["nonce", "sha256", "sha384", "sha512"]
        .iter()
        .any(|k| kind.eq_ignore_ascii_case(k))
    {
        return None;
    }
    let bytes = value.trim_end_matches('=');
    if bytes.is_empty()
        || value.len() - bytes.len() > 2
        || !bytes
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'+' | b'/' | b'-' | b'_'))
    {
        return None;
    }
    Some((kind, value))
}

fn hash_matches(kind: &str, expected: &str, body: &str) -> bool {
    let bytes = body.as_bytes();
    let actual = if kind.eq_ignore_ascii_case("sha256") {
        crate::img::base64_encode(&Sha256::digest(bytes))
    } else if kind.eq_ignore_ascii_case("sha384") {
        crate::img::base64_encode(&Sha384::digest(bytes))
    } else {
        crate::img::base64_encode(&Sha512::digest(bytes))
    };
    expected
        .bytes()
        .map(|b| match b {
            b'-' => b'+',
            b'_' => b'/',
            other => other,
        })
        .eq(actual.bytes())
}

impl ContentPolicy {
    pub(crate) fn controls_fonts(&self) -> bool {
        Directive::Font.sources(self).is_some()
    }

    pub(crate) fn controls_images(&self) -> bool {
        Directive::Image.sources(self).is_some()
    }

    pub(crate) fn permits_resource(
        &self,
        directive: Directive,
        url: &Url,
        origin: &Origin,
        redirected: bool,
    ) -> bool {
        directive.sources(self).is_none_or(|mut list| {
            list.any(|word| url_source_matches(word, url, origin, redirected))
        })
    }

    fn inline_sources(&self, behavior: Behavior) -> Option<std::str::SplitAsciiWhitespace<'_>> {
        match behavior {
            Behavior::Style => Directive::Style.sources(self),
            Behavior::StyleAttribute => self
                .directive_tokens("style-src-attr")
                .or_else(|| self.directive_tokens("style-src"))
                .or_else(|| self.directive_tokens("default-src")),
            _ => sources(&self.text, behavior == Behavior::Attribute),
        }
    }

    pub(crate) fn controls_styles(&self, attribute: bool) -> bool {
        self.inline_sources(if attribute {
            Behavior::StyleAttribute
        } else {
            Behavior::Style
        })
        .is_some()
    }

    pub(crate) fn report_sample(&self, behavior: Behavior) -> bool {
        self.inline_sources(behavior)
            .is_some_and(|mut list| list.any(|token| token.eq_ignore_ascii_case("'report-sample'")))
    }

    pub(crate) fn controls_scripts(&self) -> bool {
        sources(&self.text, false).is_some()
    }

    /// #match-element-to-source-list: a nonce or hash disables the broad
    /// unsafe-inline permission. Handlers and navigation never use a nonce.
    pub(crate) fn permits_inline(
        &self,
        behavior: Behavior,
        source: &str,
        nonce: &str,
        parser: bool,
    ) -> bool {
        let Some(list) = self.inline_sources(behavior) else {
            return true;
        };
        let element = matches!(
            behavior,
            Behavior::Script | Behavior::SpeculationRules | Behavior::Style
        );
        let mut unsafe_inline = false;
        let mut strict = false;
        let mut hashes_or_nonces = false;
        let mut unsafe_hashes = false;
        let mut speculation = false;
        for word in list.clone() {
            if let Some((kind, value)) = nonce_or_hash(word) {
                hashes_or_nonces = true;
                if element && kind.eq_ignore_ascii_case("nonce") && nonce == value {
                    return true;
                }
            }
            unsafe_inline |= word.eq_ignore_ascii_case("'unsafe-inline'");
            unsafe_hashes |= word.eq_ignore_ascii_case("'unsafe-hashes'");
            strict |= !matches!(behavior, Behavior::Style | Behavior::StyleAttribute)
                && word.eq_ignore_ascii_case("'strict-dynamic'");
            speculation |= word.eq_ignore_ascii_case("'inline-speculation-rules'");
        }
        if strict && element && !parser {
            return true;
        }
        if (unsafe_inline || (speculation && behavior == Behavior::SpeculationRules))
            && !hashes_or_nonces
            && !strict
        {
            return true;
        }
        (element || unsafe_hashes)
            && hashes_or_nonces
            && list.filter_map(nonce_or_hash).any(|(kind, expected)| {
                !kind.eq_ignore_ascii_case("nonce") && hash_matches(kind, expected, source)
            })
    }

    /// #script-pre-request / #script-post-request, before URL matching.
    pub(crate) fn script_request(&self, parser: bool, nonce: &str, integrity: &str) -> Match {
        let Some(list) = sources(&self.text, false) else {
            return Match::Allowed;
        };
        if !nonce.is_empty()
            && list
                .clone()
                .filter_map(nonce_or_hash)
                .any(|(k, v)| k.eq_ignore_ascii_case("nonce") && v == nonce)
        {
            return Match::Allowed;
        }
        if !integrity.is_empty() {
            let mut seen = false;
            // CSP requires *all* supported integrity metadata to be listed.
            // SRI still verifies the strongest one against the response.
            let matched =
                crate::import_maps::integrity_tokens(integrity).all(|(algorithm, digest)| {
                    seen = true;
                    list.clone()
                        .filter_map(nonce_or_hash)
                        .any(|(name, hash)| name.eq_ignore_ascii_case(algorithm) && hash == digest)
                });
            if seen && matched {
                return Match::Allowed;
            }
        }
        if list
            .clone()
            .any(|word| word.eq_ignore_ascii_case("'strict-dynamic'"))
        {
            return if parser {
                Match::Blocked
            } else {
                Match::Allowed
            };
        }
        Match::CheckUrl
    }

    pub(crate) fn permits_script_url(&self, url: &Url, origin: &Origin, redirected: bool) -> bool {
        sources(&self.text, false).is_none_or(|mut list| {
            list.any(|word| url_source_matches(word, url, origin, redirected))
        })
    }
}

// Trusted Types §§4.3.1–4.3.5 (W3C afcdd463). Directive names and
// quoted keywords are ASCII case-insensitive. Policy names are not.
// Each directive is independent of default-src. A first, empty
// trusted-types directive blocks every name.
impl ContentPolicy {
    pub(crate) fn directive_tokens(
        &self,
        directive: &str,
    ) -> Option<std::str::SplitAsciiWhitespace<'_>> {
        Self::tokens_in(&self.text, directive)
    }

    pub(super) fn tokens_in<'a>(
        policy: &'a str,
        directive: &str,
    ) -> Option<std::str::SplitAsciiWhitespace<'a>> {
        policy.split(';').filter(|d| d.is_ascii()).find_map(|item| {
            let mut words = item.split_ascii_whitespace();
            words
                .next()?
                .eq_ignore_ascii_case(directive)
                .then_some(words)
        })
    }

    /// CSP3 #can-compile-strings. Unlike an inline script element, a
    /// dynamically compiled string is never governed by script-src-elem.
    /// Some(sample) indicates a violation and whether to include a sample.
    pub(crate) fn compilation_violation(&self, trusted_required: bool) -> Option<bool> {
        let words = self
            .directive_tokens("script-src")
            .or_else(|| self.directive_tokens("default-src"))?;
        let mut sample = false;
        for word in words {
            if word.eq_ignore_ascii_case("'unsafe-eval'")
                || (trusted_required && word.eq_ignore_ascii_case("'trusted-types-eval'"))
            {
                return None;
            }
            sample |= word.eq_ignore_ascii_case("'report-sample'");
        }
        Some(sample)
    }

    pub(crate) fn has_connection_directive(&self) -> bool {
        self.directive_tokens("connect-src").is_some()
            || self.directive_tokens("default-src").is_some()
    }

    /// CSP3 #directive-connect-src (pre/post request checks). The
    /// default directive participates only if connect-src is absent.
    pub(crate) fn permits_connection(&self, url: &Url, origin: &Origin, redirected: bool) -> bool {
        self.permits_resource(Directive::Connect, url, origin, redirected)
    }

    pub(crate) fn requires_trusted_types(&self) -> bool {
        self.directive_tokens("require-trusted-types-for")
            .is_some_and(|mut words| words.any(|word| word.eq_ignore_ascii_case("'script'")))
    }

    pub(crate) fn permits_policy(&self, name: &str, duplicate: bool) -> bool {
        let Some(words) = self.directive_tokens("trusted-types") else {
            return true;
        };
        let mut allowed = false;
        let mut unique = true;
        for word in words {
            if word.eq_ignore_ascii_case("'allow-duplicates'") {
                unique = false;
            } else if word == "*"
                || (word == name
                    && word
                        .bytes()
                        .all(|c| c.is_ascii_alphanumeric() || b"-#=_/@.%".contains(&c)))
            {
                allowed = true;
            }
        }
        allowed && (!duplicate || !unique)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    fn policy(text: &str) -> ContentPolicy {
        ContentPolicy::meta(text).unwrap()
    }

    #[test]
    fn trusted_types_compilation_uses_script_sources_and_only_enforced_requirements() {
        let p = policy(
            "default-src 'unsafe-eval'; script-src 'trusted-types-eval' 'report-sample';script-src-elem 'none'",
        );
        assert_eq!(p.compilation_violation(true), None);
        assert_eq!(p.compilation_violation(false), Some(true));
        assert_eq!(
            policy("script-src 'unsafe-eval'").compilation_violation(false),
            None
        );
        assert_eq!(
            policy("script-src-elem 'none'").compilation_violation(false),
            None
        );
        assert_eq!(
            policy("default-src 'none'").compilation_violation(true),
            Some(false)
        );
    }

    #[test]
    fn inline_style_policy_separates_attributes_from_elements_and_script_keywords() {
        use Behavior::{Style, StyleAttribute};
        let text = "color:red";
        let hash = crate::img::base64_encode(&Sha256::digest(text.as_bytes()));
        let p = policy(&format!(
            "default-src 'none'; style-src 'nonce-good' 'unsafe-inline';style-src-attr 'sha256-{hash}' 'report-sample'"
        ));
        assert!(p.permits_inline(Style, text, "good", true));
        assert!(!p.permits_inline(Style, text, "", false));
        assert!(!p.permits_inline(StyleAttribute, text, "good", true));
        assert!(p.report_sample(StyleAttribute));
        assert!(!p.report_sample(Style));
        let p = policy(&format!(
            "style-src 'sha256-{hash}'; style-src-attr 'unsafe-hashes' 'sha256-{hash}'"
        ));
        for b in [Style, StyleAttribute] {
            assert!(p.permits_inline(b, text, "", true));
            assert!(!p.permits_inline(b, "color:RED", "", true));
            assert!(
                policy("style-src 'strict-dynamic' 'unsafe-inline'")
                    .permits_inline(b, text, "", true)
            );
            assert!(!policy("style-src 'strict-dynamic'").permits_inline(b, text, "", false));
        }
    }

    #[test]
    fn subresource_policy_uses_directive_precedence_nonce_and_initial_url_on_redirects() {
        use std::sync::Arc;
        let initial = Url::parse("https://a.test/assets/open").unwrap();
        let origin = initial.origin();
        let policies = ContentPolicy::headers(&[
            ("content-security-policy".into(),
            "default-src 'none'; img-src https://a.test/assets/; img-src *; style-src 'none'; style-src-elem 'nonce-good'".into()),
            ("content-security-policy-report-only".into(), "img-src 'none'".into()),
        ]);
        let logs = Arc::new(Mutex::new(Vec::new()));
        let out = logs.clone();
        let check = RequestPolicy::resource(
            origin.clone(),
            &policies,
            Directive::Image,
            "good",
            initial.as_str(),
            Some(Arc::new(move |url, directive, policy| {
                out.lock()
                    .unwrap()
                    .push((url.to_owned(), directive.name(), policy.report_only))
            })),
        )
        .unwrap();
        assert!(check.permits(&initial, false));
        assert!(check.permits(&initial, true));
        assert!(check.permits(&initial.join("/elsewhere").unwrap(), true));
        assert!(!check.permits(&Url::parse("https://b.test/secret").unwrap(), true));
        assert_eq!(
            *logs.lock().unwrap(),
            [
                (initial.to_string(), "img-src", true),
                (initial.to_string(), "img-src", false)
            ]
        );
        assert!(
            RequestPolicy::resource(
                origin.clone(),
                &policies,
                Directive::Style,
                "good",
                initial.as_str(),
                None
            )
            .is_none()
        );
        assert!(
            !RequestPolicy::resource(
                origin.clone(),
                &policies,
                Directive::Style,
                "GOOD",
                initial.as_str(),
                None
            )
            .unwrap()
            .permits(&initial, false)
        );
        for dest in ["font", "video", ""] {
            assert!(
                !RequestPolicy::resource(
                    origin.clone(),
                    &policies,
                    Directive::for_destination(dest).unwrap(),
                    "good",
                    initial.as_str(),
                    None
                )
                .unwrap()
                .permits(&initial, false)
            );
        }
    }

    #[test]
    fn connection_policy_redirect_reports_only_initial_url_and_follows_disposition() {
        let mut p = policy("connect-src 'self'");
        p.report_only = true;
        let mut check = RequestPolicy {
            origin: Url::parse("https://a.test").unwrap().origin(),
            lists: vec![p],
            target: Target::Connection(Connection {
                initial: "https://a.test/begin".into(),
                violations: Mutex::default(),
            }),
        };
        let target = Url::parse("https://b.test/redirected").unwrap();
        assert!(check.permits(&target, true));
        let (reported, list) = check.take_reports().unwrap();
        assert_eq!(reported, "https://a.test/begin");
        assert_eq!(list.len(), 1);
        assert!(check.take_reports().is_none());
        check.lists[0].report_only = false;
        assert!(!check.permits(&target, true));
        assert_eq!(check.take_reports().unwrap().0, "https://a.test/begin");
    }

    #[test]
    fn connection_policy_uses_websocket_request_urls_and_rechecks_redirect_hosts() {
        let origin = Url::parse("https://a.test").unwrap().origin();
        let c = policy("default-src 'none';connect-src 'self' wss://b.test/path/;connect-src *");
        assert!(c.permits_connection(&Url::parse("https://a.test/x").unwrap(), &origin, false));
        assert!(c.permits_connection(
            &Url::parse("https://b.test/path/y").unwrap(),
            &origin,
            false
        ));
        let other = Url::parse("https://b.test/other").unwrap();
        assert!(!c.permits_connection(&other, &origin, false));
        assert!(c.permits_connection(&other, &origin, true));
        assert!(!c.permits_connection(&Url::parse("https://c.test/other").unwrap(), &origin, true));
        assert!(!policy("default-src 'none'").permits_connection(&other, &origin, false));
    }

    #[test]
    fn trusted_types_csp_keeps_names_case_keywords_duplicates_and_first_directives_distinct() {
        let p = policy(
            "require-trusted-types-for 'script'; trusted-types Foo 'NONE' Extra; trusted-types *",
        );
        assert!(p.requires_trusted_types());
        assert!(p.permits_policy("Foo", false));
        assert!(!p.permits_policy("foo", false));
        assert!(!p.permits_policy("Foo", true));
        assert!(!p.permits_policy("'NONE'", false));
        let p = policy(
            "trusted-types * 'Allow-Duplicates'; require-trusted-types-for;require-trusted-types-for 'script'",
        );
        assert!(p.permits_policy("Any name", true));
        assert!(!p.requires_trusted_types());
        assert!(!policy("trusted-types").permits_policy("a", false));
        assert!(policy("default-src 'none'").permits_policy("a", true));
    }

    #[test]
    fn script_policy_uses_first_directive_per_name_and_specific_fallbacks() {
        let p = policy(
            "default-src 'none'; script-src 'unsafe-inline'; SCRIPT-src-ELEM 'nonce-aBC'; script-src-elem 'unsafe-inline'",
        );
        assert!(!p.permits_inline(Behavior::Script, "", "abc", true));
        assert!(p.permits_inline(Behavior::Script, "", "aBC", true));
        assert!(p.permits_inline(Behavior::Attribute, "f()", "", false));
        assert!(
            !policy("default-src 'nonce-abc' 'unsafe-inline'").permits_inline(
                Behavior::Attribute,
                "f()",
                "abc",
                false
            )
        );
        assert!(!policy("script-src 'nonce-abc'").permits_inline(
            Behavior::Navigation,
            "f()",
            "abc",
            false
        ));
        assert!(
            policy("script-src 'inline-speculation-rules'").permits_inline(
                Behavior::SpeculationRules,
                "{}",
                "",
                true
            )
        );
        assert!(
            !policy("script-src 'inline-speculation-rules'").permits_inline(
                Behavior::Script,
                "{}",
                "",
                true
            )
        );
    }
    #[test]
    fn script_policy_strict_dynamic_recognizes_the_parser_and_all_integrity_hashes() {
        let p =
            policy("script-src 'strict-DYNAMIC' 'nonce-a_' 'sha256-abc' https: 'unsafe-inline'");
        assert_eq!(p.script_request(true, "", ""), Match::Blocked);
        assert_eq!(p.script_request(false, "", ""), Match::Allowed);
        assert_eq!(p.script_request(true, "a_", ""), Match::Allowed);
        assert_eq!(
            p.script_request(true, "", "sha256-abc sha512-unknown"),
            Match::Blocked
        );
        assert_eq!(
            p.script_request(true, "", "sha256-abc other-x"),
            Match::Allowed
        );
        assert!(!p.permits_inline(Behavior::Script, "x()", "", true));
        assert!(p.permits_inline(Behavior::Script, "x()", "", false));
        let source = "é漢🦀";
        let hash = crate::img::base64_encode(&Sha384::digest(source.as_bytes()));
        let p = policy(&format!("script-src 'sha384-{hash}' 'unsafe-hashes'"));
        assert!(p.permits_inline(Behavior::Attribute, source, "", true));
        assert!(p.permits_inline(Behavior::Script, source, "", true));
        assert!(!p.permits_inline(Behavior::Script, source.trim_end_matches('🦀'), "", true));
    }

    #[test]
    fn script_policy_redirect_preserves_host_and_drops_only_the_path_constraint() {
        let origin = Url::parse("https://example.test/").unwrap().origin();
        let p = RequestPolicy {
            origin,
            target: Target::Script,
            lists: vec![policy("default-src https://cdn.test/lib/")],
        };
        assert!(p.permits(&Url::parse("https://cdn.test/lib/j.js").unwrap(), false));
        let other = Url::parse("https://cdn.test/other").unwrap();
        assert!(!p.permits(&other, false));
        assert!(p.permits(&other, true));
        assert!(!p.permits(
            &Url::parse("https://elsewhere.test/lib/j.js").unwrap(),
            true
        ));
    }
}
