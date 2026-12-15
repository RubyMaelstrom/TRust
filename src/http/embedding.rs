//! Admission of a child Document from a navigation response. HTML
//! #process-a-navigate-response and #the-x-frame-options-header
//! (c4aab9ee4477), CSP3 #frame-ancestors-navigation-response (e3461f7cc529).
//! The matching inputs are the real origins of *every* container document,
//! not the referrer-policy-filtered Location.ancestorOrigins exposed to JS.

use url::{Host, Origin};

/// Only enforced response headers participate. A meta element cannot
/// supply frame-ancestors, and default-src is not a fallback for it.
pub(crate) fn allows(
    headers: &[(String, String)],
    destination: &Origin,
    ancestors: &[Origin],
) -> bool {
    if ancestors.is_empty() {
        return true;
    }
    let mut enforced = false;
    for (_, value) in headers
        .iter()
        .filter(|(name, _)| name.eq_ignore_ascii_case("content-security-policy"))
    {
        for policy in value.split(',') {
            for directive in policy.split(';').filter(|s| s.is_ascii()) {
                let mut tokens = directive.split_ascii_whitespace();
                if !tokens
                    .next()
                    .is_some_and(|key| key.eq_ignore_ascii_case("frame-ancestors"))
                {
                    continue;
                }
                enforced = true;
                if ancestors.iter().any(|origin| {
                    !tokens
                        .clone()
                        .any(|source| matches_source(source, origin, destination))
                }) {
                    return false;
                }
                break; // Only the first instance in this policy participates.
            }
        }
    }
    if enforced {
        return true;
    }
    let Some(header) = super::header_list_get(headers, "x-frame-options") else {
        return true;
    };
    // Fetch #concept-header-list-get-decode-split. Keep commas and escapes
    // within a quoted string in that one (unrecognized) header value.
    let mut quoted = false;
    let mut escaped = false;
    let values = header
        .split(|c| {
            if escaped {
                escaped = false;
            } else if quoted && c == '\\' {
                escaped = true;
            } else if c == '"' {
                quoted = !quoted;
            } else if !quoted && c == ',' {
                return true;
            }
            false
        })
        .map(|s| s.trim_matches([' ', '\t']));
    let mut first: Option<&str> = None;
    let mut conflict = false;
    let mut recognized = false;
    for value in values {
        if value.eq_ignore_ascii_case("deny") {
            return false;
        }
        let same = value.eq_ignore_ascii_case("sameorigin");
        if same && ancestors.iter().any(|origin| origin != destination) {
            return false;
        }
        recognized |= same || value.eq_ignore_ascii_case("allowall");
        conflict |= !first.get_or_insert(value).eq_ignore_ascii_case(value);
    }
    !(recognized && conflict)
}

fn scheme_matches(pattern: &str, scheme: &str) -> bool {
    pattern.eq_ignore_ascii_case(scheme)
        || (scheme == "https"
            && (pattern.eq_ignore_ascii_case("http") || pattern.eq_ignore_ascii_case("wss")))
        || (pattern.eq_ignore_ascii_case("ws") && matches!(scheme, "wss" | "http" | "https"))
}

fn default_port(scheme: &str) -> Option<u16> {
    match scheme {
        "https" | "wss" => Some(443),
        "http" | "ws" => Some(80),
        "ftp" => Some(21),
        _ => None,
    }
}

// CSP3 #match-url-to-source-expression. For frame-ancestors the URL
// is parsed from a serialized origin: its only possible path is "/".
fn matches_source(source: &str, ancestor: &Origin, destination: &Origin) -> bool {
    let Origin::Tuple(scheme, host, port) = ancestor else {
        return false;
    };
    let Origin::Tuple(own_scheme, own_host, own_port) = destination else {
        return false;
    };
    if source == "*" {
        return matches!(scheme.as_str(), "http" | "https") || scheme == own_scheme;
    }
    if source.eq_ignore_ascii_case("'self'") {
        return destination == ancestor
            || (host == own_host
                && (port == own_port
                    || (default_port(scheme) == Some(*port)
                        && default_port(own_scheme) == Some(*own_port)))
                && (matches!(scheme.as_str(), "https" | "wss")
                    || (own_scheme == "http" && matches!(scheme.as_str(), "http" | "ws"))));
    }
    if let Some(pattern) = source.strip_suffix(':') {
        return scheme_matches(pattern, scheme);
    }
    let (pattern, authority) = source.split_once("://").unwrap_or((own_scheme, source));
    if !scheme_matches(pattern, scheme) {
        return false;
    }
    let authority = authority.strip_suffix('/').unwrap_or(authority);
    let domain = if let Some((name, raw)) = authority.rsplit_once(':') {
        if raw != "*"
            && (!raw.bytes().all(|b| b.is_ascii_digit()) || raw.parse::<u16>().ok() != Some(*port))
        {
            return false;
        }
        name
    } else {
        if default_port(scheme) != Some(*port) {
            return false;
        }
        authority
    };
    let Host::Domain(host) = host else {
        return false;
    };
    if domain == "*" {
        return true;
    }
    if let Some(suffix) = domain.strip_prefix("*.") {
        return host.len() > suffix.len()
            && host.as_bytes()[host.len() - suffix.len() - 1] == b'.'
            && host[host.len() - suffix.len()..].eq_ignore_ascii_case(suffix);
    }
    host.eq_ignore_ascii_case(domain)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn origin(url: &str) -> Origin {
        url::Url::parse(url).unwrap().origin()
    }

    #[test]
    fn embedding_checks_every_ancestor_and_enforced_policy_before_xfo() {
        let own = origin("https://a.example.org/");
        let parents = [own.clone(), origin("https://b.example.org:444")];
        let check = |xfo: &str, policy: &str| {
            allows(
                &[
                    ("X-Frame-Options".into(), xfo.into()),
                    ("Content-Security-Policy".into(), policy.into()),
                    (
                        "Content-Security-Policy-Report-Only".into(),
                        "frame-ancestors 'none'".into(),
                    ),
                ],
                &own,
                &parents,
            )
        };
        assert!(!check("sameorigin", "default-src *"));
        assert!(!check("deny", "frame-ancestors 'self'"));
        assert!(check(
            "deny",
            "frame-ancestors 'self' http://*.example.org:444/; frame-ancestors 'none'"
        ));
        assert!(!check(
            "allowall",
            "frame-ancestors *;default-src 'none', frame-ancestors https://a.example.org"
        ));
        assert!(!check("", "frame-ancestors https://*.example.org"));
        assert!(check("", "frame-ancestors https://*.example.org:*"));
        assert!(!check("", "frame-ancestors"));
        assert!(!check("", "frame-ancestors 'none'"));
        assert!(check("", "default-src 'none'"));
        assert!(check("unknown,invalid", ""));
        assert!(check("\"unknown, deny\"", ""));
        assert!(!check("allowall,unknown", ""));
        assert!(!check(
            "",
            "frame-ancestors https://*.example.org:*/subpath"
        ));
        assert!(!allows(
            &[("x-frame-options".into(), "SameOrigin, odd".into())],
            &own,
            &parents[..1]
        ));
        assert!(allows(
            &[("x-frame-options".into(), "SameOrigin, sameorigin".into())],
            &own,
            &parents[..1]
        ));
    }
}
