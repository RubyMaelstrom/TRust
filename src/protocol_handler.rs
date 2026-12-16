//! HTML #custom-handlers, #normalize-protocol-handler-parameters and
//! #attempt-to-create-a-non-fetch-scheme-document (WHATWG c4aab9ee4477).
//!
//! Registrations are session suggestions. Merely registering a handler
//! cannot open any UI or send it data. When following a link the user can
//! choose a handler for that link only, in trusted browser chrome. The
//! registry never changes OS associations or starts an external program.

use percent_encoding::{AsciiSet, NON_ALPHANUMERIC, utf8_percent_encode};
use std::sync::{Arc, Mutex};
use url::{Origin, Url};

const MAX_ENTRIES: usize = 128;
const MAX_PER_ORIGIN: usize = 16;
const MAX_TEMPLATES_PER_SCHEME: usize = 12;
const MAX_TEMPLATE: usize = 8192;
const MAX_SCHEME: usize = 96;
pub(crate) const MAX_INPUT: usize = 1024 * 1024;

// URL #component-percent-encode-set. This also encodes % itself. In
// particular, an already escaped octet must survive one decoding step.
const COMPONENT: &AsciiSet = &NON_ALPHANUMERIC
    .remove(b'!')
    .remove(b'\'')
    .remove(b'(')
    .remove(b')')
    .remove(b'*')
    .remove(b'-')
    .remove(b'.')
    .remove(b'_')
    .remove(b'~');

fn allowed(scheme: &str) -> bool {
    matches!(
        scheme,
        "bitcoin"
            | "ftp"
            | "ftps"
            | "geo"
            | "im"
            | "irc"
            | "ircs"
            | "magnet"
            | "mailto"
            | "matrix"
            | "mms"
            | "news"
            | "nntp"
            | "openpgp4fpr"
            | "sftp"
            | "sip"
            | "sms"
            | "smsto"
            | "ssh"
            | "tel"
            | "urn"
            | "webcal"
            | "wtai"
            | "xmpp"
    ) || scheme
        .strip_prefix("web+")
        .is_some_and(|s| !s.is_empty() && s.bytes().all(|c| c.is_ascii_lowercase()))
}

/// Keep these schemes out of host:port inference even if no handler is
/// registered, or if their URL fails to parse.
pub(crate) fn is_candidate(address: &str) -> bool {
    address.split_once(':').is_some_and(|(scheme, _)| {
        if matches!(
            scheme,
            "http" | "https" | "file" | "blob" | "about" | "data"
        ) {
            return false;
        }
        allowed(scheme)
            || (scheme.bytes().any(|c| c.is_ascii_uppercase())
                && allowed(&scheme.to_ascii_lowercase()))
    })
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Exception {
    Security,
    Syntax,
}

#[derive(PartialEq, Eq)]
pub(crate) struct Handler {
    scheme: String,
    template: Url,
}

impl Handler {
    /// HTML #resolve-a-url: the settings object's API base URL and the
    /// associated Document's encoding. Compare the origin *before* any
    /// document.domain relaxation. Validation is shared with unregister.
    pub(crate) fn normalize(
        scheme: &str,
        template: &str,
        base: &Url,
        origin: &Origin,
        encoding: &'static encoding_rs::Encoding,
    ) -> Result<Self, Exception> {
        let scheme = scheme.to_ascii_lowercase();
        if !allowed(&scheme) {
            return Err(Exception::Security);
        }
        if !template.contains("%s") {
            return Err(Exception::Syntax);
        }
        let template = crate::form_encoding::encoding_parse_url(template, Some(base), encoding)
            .map_err(|_| Exception::Syntax)?;
        if !matches!(template.scheme(), "https" | "http")
            || template.origin() != *origin
            || !crate::http::potentially_trustworthy(&template)
        {
            return Err(Exception::Security);
        }
        Ok(Self { scheme, template })
    }

    pub(crate) fn update(self, register: bool) {
        session().update(self, register);
    }

    /// Only the first placeholder is replaced (HTML #custom-handlers).
    fn destination(&self, input: &Url) -> Option<Url> {
        if input.scheme() != self.scheme {
            return None;
        }
        let mut output = self.template.clone();
        if let Some((left, right)) = self.template.as_str().split_once("%s") {
            use std::fmt::Write as _;
            let mut text = String::with_capacity(left.len() + input.as_str().len() + right.len());
            text.push_str(left);
            write!(text, "{}", utf8_percent_encode(input.as_str(), COMPONENT)).ok()?;
            text.push_str(right);
            output = Url::parse(&text).ok()?;
        }
        (output.origin() == self.template.origin()).then_some(output)
    }
}

// The session never persists these URLs. Use the Arc's identity to revoke
// outstanding choices on unregister, even on a later identical registration.
#[derive(Default)]
struct Registry(Vec<Arc<Handler>>);
static SESSION: Mutex<Registry> = Mutex::new(Registry(Vec::new()));

fn session() -> std::sync::MutexGuard<'static, Registry> {
    SESSION.lock().unwrap_or_else(|e| e.into_inner())
}

impl Registry {
    fn update(&mut self, handler: Handler, register: bool) {
        if !register {
            self.0.retain(|item| **item != handler);
            return;
        }
        // Resource limits affect only collection of suggestions. Always do
        // the specified argument validation, even when the registry is full.
        if self.0.len() >= MAX_ENTRIES
            || handler.scheme.len() > MAX_SCHEME
            || handler.template.as_str().len() > MAX_TEMPLATE
            || !handler.template.as_str().contains("%s")
        {
            return;
        }
        let mut per_origin = 0;
        let mut per_scheme = 0;
        for item in &self.0 {
            if **item == handler {
                return;
            }
            if item.scheme == handler.scheme {
                per_scheme += 1;
            }
            if crate::http::same_origin_for_host(&item.template, &handler.template) {
                per_origin += 1;
            }
        }
        if per_origin < MAX_PER_ORIGIN && per_scheme < MAX_TEMPLATES_PER_SCHEME {
            self.0.push(Arc::new(handler));
        }
    }

    fn owns(&self, handler: &Arc<Handler>) -> bool {
        self.0.iter().any(|current| Arc::ptr_eq(current, handler))
    }
}

/// A user-facing choice, with a stable snapshot so a concurrent registration
/// cannot replace the displayed handler. Never expose the original URL to
/// the prompt text, Debug output, or a site that did not receive consent.
#[derive(Clone, PartialEq, Eq)]
pub struct Choice {
    input: Arc<Url>,
    handlers: Arc<[Arc<Handler>]>,
    index: usize,
    code: u16,
}

pub(crate) enum Answer {
    Open(Url),
    Another(Choice),
    Closed(&'static str),
}

fn confirmation_code() -> Option<u16> {
    let mut random = [0; 2];
    getrandom::fill(&mut random).ok()?;
    Some(100 + u16::from_ne_bytes(random) % 900)
}

impl Choice {
    pub(crate) fn for_address(address: &str) -> Option<Self> {
        if address.len() > MAX_INPUT || !is_candidate(address) {
            return None;
        }
        let mut input = Url::parse(address).ok()?;
        // Opaque URLs cannot have credentials. Hierarchical ones can.
        if !input.username().is_empty() || input.password().is_some() {
            input.set_username("").ok()?;
            input.set_password(None).ok()?;
        }
        let handlers: Arc<[_]> = session()
            .0
            .iter()
            .filter(|h| h.scheme == input.scheme())
            .cloned()
            .collect();
        if handlers.is_empty() {
            return None;
        }
        Some(Self {
            input: Arc::new(input),
            handlers,
            index: 0,
            code: confirmation_code()?,
        })
    }

    pub(crate) fn question(&self) -> String {
        // Only validated ASCII scheme and canonical ASCII origin. Keep the
        // confirmation code *after* the origin: a clipped or hidden origin
        // must never let a blind Enter or an old draft authorize a handoff.
        let handler = &self.handlers[self.index];
        let origin = handler.template.origin().ascii_serialization();
        let next = if self.handlers.len() > 1 {
            format!(" · next ({}/{})", self.index + 1, self.handlers.len())
        } else {
            String::new()
        };
        format!(
            "Send {}: link to {origin}? Type {}{next} · forget · Esc",
            handler.scheme, self.code
        )
    }

    pub(crate) fn answer(&self, text: &str) -> Answer {
        let text = text.trim();
        let handler = &self.handlers[self.index];
        if text.eq_ignore_ascii_case("next") {
            let registry = session();
            for offset in 1..self.handlers.len() {
                let index = (self.index + offset) % self.handlers.len();
                if registry.owns(&self.handlers[index]) {
                    drop(registry);
                    let Some(code) = confirmation_code() else {
                        return Answer::Closed("Link canceled.");
                    };
                    return Answer::Another(Self {
                        index,
                        code,
                        ..self.clone()
                    });
                }
            }
            return Answer::Closed("No other handler for this link.");
        }
        if text.eq_ignore_ascii_case("forget") {
            session().0.retain(|item| !Arc::ptr_eq(item, handler));
            return Answer::Closed("Handler removed from this session.");
        }
        if text != self.code.to_string() {
            return Answer::Closed("Link canceled.");
        }
        if !session().owns(handler) {
            return Answer::Closed("This handler is no longer registered.");
        }
        match handler.destination(&self.input) {
            Some(url) => Answer::Open(url),
            None => Answer::Closed("Could not open the handler URL."),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn normalize(scheme: &str, value: &str, base: &Url) -> Result<Handler, Exception> {
        Handler::normalize(scheme, value, base, &base.origin(), encoding_rs::UTF_8)
    }

    #[test]
    fn protocol_handler_normalization_checks_scheme_before_url_and_uses_the_settings_origin() {
        let base = Url::parse("https://Example.org:443/dir/base").unwrap();
        for scheme in [
            "web+",
            "web+a0",
            "web+a.",
            "ψ",
            "web+K",
            "mailto:",
            "mailТО",
            "http",
            "https",
            "file",
            "telnet",
            "javascript",
            "",
        ] {
            assert!(
                matches!(normalize(scheme, "broken", &base), Err(Exception::Security)),
                "{scheme}"
            );
        }
        for input in ["", "?%S", "//%s.test/", "//x.test:%s/", "//[/%s"] {
            assert!(
                matches!(normalize("TEL", input, &base), Err(Exception::Syntax)),
                "{input}"
            );
        }
        for input in [
            "http://example.org/%s",
            "//example.org:80/%s",
            "//other.org/%s",
            "blob:https://example.org/%s",
            "data:,%s",
        ] {
            assert!(
                matches!(normalize("sms", input, &base), Err(Exception::Security)),
                "{input}"
            );
        }
        let target = Handler::normalize(
            "WeB+Demo",
            "../run?q=é%s",
            &base,
            &base.origin(),
            encoding_rs::WINDOWS_1252,
        )
        .unwrap();
        assert_eq!(target.scheme, "web+demo");
        assert_eq!(target.template.as_str(), "https://example.org/run?q=%E9%s");
        assert!(matches!(
            Handler::normalize(
                "sms",
                "/%s",
                &base,
                &Origin::new_opaque(),
                encoding_rs::UTF_8
            ),
            Err(Exception::Security)
        ));
        for host in ["localhost", "127.1.2.3", "[::1]", "service.localhost."] {
            assert!(
                normalize(
                    "MAILTO",
                    "%s",
                    &Url::parse(&format!("http://{host}/")).unwrap()
                )
                .is_ok()
            );
        }
        assert!(matches!(
            normalize("sms", "/%s", &Url::parse("http://example.org").unwrap()),
            Err(Exception::Security)
        ));
    }

    #[test]
    fn protocol_handler_credentials_and_component_encoding_are_applied_once_on_use() {
        let base = Url::parse("https://example.org/dir/page").unwrap();
        let handler = || normalize("web+payload", "send?url=%s&literal=%s#tail", &base).unwrap();
        handler().update(true);
        let offer =
            Choice::for_address("WeB+payload://alice:secret@host/path?q=x+y&escaped=%23#frag")
                .unwrap();
        assert!(!offer.question().contains("alice") && !offer.question().contains("secret"));
        assert_eq!(
            offer.input.as_str(),
            "web+payload://host/path?q=x+y&escaped=%23#frag"
        );
        let Answer::Open(url) = offer.answer(&offer.code.to_string()) else {
            panic!("link refused")
        };
        assert_eq!(
            url.as_str(),
            "https://example.org/dir/send?url=web%2Bpayload%3A%2F%2Fhost%2Fpath%3Fq%3Dx%2By%26escaped%3D%2523%23frag&literal=%s#tail"
        );
        let opaque = Choice::for_address("web+payload:a!$&'()*+,-./:;=?@_~#é").unwrap();
        let Answer::Open(url) = opaque.answer(&opaque.code.to_string()) else {
            panic!("link refused")
        };
        assert_eq!(
            url.query().unwrap(),
            "url=web%2Bpayload%3Aa!%24%26%27()*%2B%2C-.%2F%3A%3B%3D%3F%40_~%23%25C3%25A9&literal=%s"
        );
        handler().update(false);
    }

    #[test]
    fn protocol_handler_stale_or_unconfirmed_choices_never_send_anything() {
        let a = Url::parse("https://a.test/").unwrap();
        let b = Url::parse("https://b.test/").unwrap();
        let add = |url| normalize("web+consent", "handle#%s", url).unwrap();
        let address = "web+consent:private";
        add(&a).update(true);
        add(&a).update(true);
        add(&b).update(true);
        let offer = Choice::for_address(address).unwrap();
        assert_eq!(offer.handlers.len(), 2);
        assert!(
            offer.question().contains("https://a.test") && !offer.question().contains("private")
        );
        for answer in ["", "yes", "cancel", "0", "no"] {
            assert!(matches!(offer.answer(answer), Answer::Closed(_)));
        }
        let Answer::Another(next) = offer.answer("next") else {
            panic!("missing second choice")
        };
        assert!(next.question().contains("https://b.test"));
        add(&a).update(false);
        add(&a).update(true);
        assert!(matches!(
            offer.answer(&offer.code.to_string()),
            Answer::Closed(_)
        ));
        let Answer::Open(url) = next.answer(&next.code.to_string()) else {
            panic!("second choice")
        };
        assert_eq!(
            url.as_str(),
            "https://b.test/handle#web%2Bconsent%3Aprivate"
        );
        assert!(matches!(next.answer("forget"), Answer::Closed(_)));
        add(&a).update(false);
        assert!(Choice::for_address(address).is_none());
    }

    #[test]
    fn protocol_handler_registration_spam_is_bounded_and_never_evicts_another_origin() {
        let mut r = Registry::default();
        let base = Url::parse("https://a.test/").unwrap();
        for i in 0..200 {
            for scheme in ["mailto", "geo", "web+many"] {
                r.update(normalize(scheme, &format!("/{i}/%s"), &base).unwrap(), true);
            }
        }
        assert_eq!(r.0.len(), MAX_PER_ORIGIN);
        for i in 0..250 {
            let url = Url::parse(&format!("https://h{i}.test/")).unwrap();
            r.update(normalize("mailto", "%s", &url).unwrap(), true);
        }
        assert_eq!(
            r.0.iter().filter(|h| h.scheme == "mailto").count(),
            MAX_TEMPLATES_PER_SCHEME
        );
        assert!(
            r.0.iter()
                .any(|h| h.template == base.join("/0/%s").unwrap())
        );
    }
}
