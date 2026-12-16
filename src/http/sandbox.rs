//! HTML #parse-a-sandboxing-directive and #forced-sandboxing-flag-set
//! (WHATWG c4aab9ee). Restrictions are additive across the creation flags
//! and the response's CSP list. A missing directive contributes no flags.
//! CSP #directive-sandbox only applies to enforced header policies.

use super::embedding::ContentPolicy;

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Sandbox(u16);

impl Sandbox {
    pub const NONE: Self = Self(0);

    // The navigation and document.domain flags are always set together.
    // The scripts and automatic features flags have the same exception.
    pub const NAVIGATION: u16 = 1 << 0;
    pub const AUXILIARY: u16 = 1 << 1;
    pub const TOP_WITHOUT_ACTIVATION: u16 = 1 << 2;
    pub const TOP_WITH_ACTIVATION: u16 = 1 << 3;
    pub const ORIGIN: u16 = 1 << 4;
    pub const FORMS: u16 = 1 << 5;
    pub const POINTER_LOCK: u16 = 1 << 6;
    pub const SCRIPTS: u16 = 1 << 7;
    pub const PROPAGATES: u16 = 1 << 8;
    pub const MODALS: u16 = 1 << 9;
    pub const ORIENTATION_LOCK: u16 = 1 << 10;
    pub const PRESENTATION: u16 = 1 << 11;
    pub const DOWNLOADS: u16 = 1 << 12;
    pub const CUSTOM_PROTOCOLS: u16 = 1 << 13;
    const ALL: u16 = (1 << 14) - 1;

    const ALLOW: [(&'static str, u16); 13] = [
        ("allow-same-origin", Self::ORIGIN),
        ("allow-scripts", Self::SCRIPTS),
        ("allow-forms", Self::FORMS),
        ("allow-downloads", Self::DOWNLOADS),
        ("allow-popups", Self::AUXILIARY | Self::CUSTOM_PROTOCOLS),
        (
            "allow-top-navigation",
            Self::TOP_WITH_ACTIVATION | Self::TOP_WITHOUT_ACTIVATION | Self::CUSTOM_PROTOCOLS,
        ),
        (
            "allow-top-navigation-by-user-activation",
            Self::TOP_WITH_ACTIVATION,
        ),
        (
            "allow-top-navigation-to-custom-protocols",
            Self::CUSTOM_PROTOCOLS,
        ),
        ("allow-pointer-lock", Self::POINTER_LOCK),
        ("allow-popups-to-escape-sandbox", Self::PROPAGATES),
        ("allow-modals", Self::MODALS),
        ("allow-orientation-lock", Self::ORIENTATION_LOCK),
        ("allow-presentation", Self::PRESENTATION),
    ];

    pub fn contains(self, flags: u16) -> bool {
        self.0 & flags != 0
    }

    pub fn union(self, other: Self) -> Self {
        Self(self.0 | other.0)
    }

    pub fn bits(self) -> u16 {
        self.0
    }

    pub fn from_bits(bits: u16) -> Self {
        Self(bits & Self::ALL)
    }

    /// #the-rules-for-choosing-a-navigable sets this after creating
    /// the initial blank document. The set survives later navigations.
    pub(crate) fn for_popup(self) -> Self {
        if self.contains(Self::PROPAGATES) {
            self
        } else {
            Self::NONE
        }
    }

    fn tokens<'a>(tokens: impl Iterator<Item = &'a str>) -> Self {
        let mut flags = Self::ALL;
        for token in tokens {
            if let Some((_, mask)) = Self::ALLOW
                .iter()
                .find(|(name, _)| name.eq_ignore_ascii_case(token))
            {
                flags &= !mask;
            }
        }
        Self(flags)
    }

    pub fn attribute(value: Option<&str>) -> Self {
        value
            .map(|s| Self::tokens(s.split_ascii_whitespace()))
            .unwrap_or_default()
    }

    /// Take the last directive across enforced policies, the first
    /// occurrence per policy. Keep this path allocation-free for the
    /// loader when it only needs to decide if refresh is enabled.
    pub fn headers(headers: &[(String, String)]) -> Self {
        headers
            .iter()
            .rev()
            .filter(|(name, _)| name.eq_ignore_ascii_case("content-security-policy"))
            .flat_map(|(_, value)| value.rsplit(','))
            .find_map(|policy| ContentPolicy::tokens_in(policy, "sandbox"))
            .map(Self::tokens)
            .unwrap_or_default()
    }

    pub(crate) fn policies(list: &[ContentPolicy]) -> Self {
        list.iter()
            .rev()
            .filter(|p| p.header && !p.report_only)
            .find_map(|policy| policy.directive_tokens("sandbox"))
            .map(Self::tokens)
            .unwrap_or_default()
    }

    /// CSP #sandbox-initialization checks each enforced policy when
    /// initializing a worker. This is distinct from the document rule.
    pub(crate) fn blocks_worker(list: &[ContentPolicy]) -> bool {
        list.iter()
            .filter(|p| p.header && !p.report_only)
            .filter_map(|policy| policy.directive_tokens("sandbox"))
            .any(|tokens| Self::tokens(tokens).contains(Self::SCRIPTS | Self::ORIGIN))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn sandbox_directive_combines_flags_but_cannot_lift_ancestor_restrictions() {
        assert_eq!(Sandbox::attribute(None), Sandbox::default());
        assert_eq!(Sandbox::attribute(Some("")), Sandbox(Sandbox::ALL));
        let parent = Sandbox::attribute(Some(
            "allow-popups allow-scripts ALLOW-TOP-NAVIGATION-BY-USER-ACTIVATION",
        ));
        assert!(
            parent.contains(Sandbox::NAVIGATION)
                && parent.contains(Sandbox::TOP_WITHOUT_ACTIVATION)
        );
        assert!(
            !parent.contains(
                Sandbox::TOP_WITH_ACTIVATION | Sandbox::CUSTOM_PROTOCOLS | Sandbox::SCRIPTS
            )
        );
        assert!(parent.contains(Sandbox::ORIGIN));
        let child = Sandbox::attribute(Some("allow-same-origin allow-top-navigation"));
        assert!(!child.contains(
            Sandbox::TOP_WITH_ACTIVATION
                | Sandbox::TOP_WITHOUT_ACTIVATION
                | Sandbox::CUSTOM_PROTOCOLS
        ));
        let both = parent.union(child);
        assert!(both.contains(Sandbox::ORIGIN) && both.contains(Sandbox::SCRIPTS));
        assert!(
            Sandbox::attribute(Some("allow-scripts\u{a0}allow-forms")).contains(Sandbox::SCRIPTS)
        );
    }

    #[test]
    fn sandbox_headers_and_worker_initialization_respect_delivery_and_disposition() {
        let headers = [
            (
                "Content-Security-Policy",
                "sandbox allow-forms; sandbox allow-scripts",
            ),
            (
                "content-security-policy",
                "sandbox allow-scripts allow-same-origin; sandbox, default-src 'self'",
            ),
            ("content-security-policy-report-only", "sandbox"),
        ]
        .map(|(k, v)| (k.into(), v.into()));
        let mut policies = ContentPolicy::headers(&headers);
        policies.push(ContentPolicy::meta("sandbox").unwrap());
        let flags = Sandbox::policies(&policies);
        assert_eq!(Sandbox::headers(&headers), flags);
        assert!(!flags.contains(Sandbox::ORIGIN | Sandbox::SCRIPTS));
        assert!(flags.contains(Sandbox::FORMS));
        assert!(Sandbox::blocks_worker(&policies));
        assert!(!Sandbox::blocks_worker(&policies[1..]));
        assert_eq!(Sandbox::policies(&policies[2..]), Sandbox::default());
    }
}
