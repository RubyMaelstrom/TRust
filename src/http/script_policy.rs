//! CSP3 #directive-script-src-elem / #directive-script-src-attr and
//! #script-checks (W3C webappsec-csp e3461f7c). Every policy has an
//! independent fallback list. Only URL-bound requests need checking again
//! at redirects; parser metadata, nonce and integrity are preparation-time
//! values and cannot be reread from a mutated element.

use super::embedding::{ContentPolicy, url_source_matches};
use sha2::{Digest, Sha256, Sha384, Sha512};
use url::{Origin, Url};

#[derive(Clone, Debug)]
pub(crate) struct RequestPolicy {
    pub(crate) origin: Origin,
    pub(crate) lists: Vec<ContentPolicy>,
}

impl RequestPolicy {
    pub(crate) fn permits(&self, url: &Url, redirected: bool) -> bool {
        self.lists.iter().all(|policy| {
            policy.report_only || policy.permits_script_url(url, &self.origin, redirected)
        })
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub(crate) enum Behavior {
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
    pub(crate) fn report_sample(&self, behavior: Behavior) -> bool {
        sources(&self.text, behavior == Behavior::Attribute)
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
        let Some(list) = sources(&self.text, behavior == Behavior::Attribute) else {
            return true;
        };
        let element = matches!(behavior, Behavior::Script | Behavior::SpeculationRules);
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
            strict |= word.eq_ignore_ascii_case("'strict-dynamic'");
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

#[cfg(test)]
mod tests {
    use super::*;
    fn policy(text: &str) -> ContentPolicy {
        ContentPolicy::meta(text).unwrap()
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
