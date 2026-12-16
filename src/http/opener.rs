//! HTML #obtain-an-opener-policy and #enforce-a-response's-opener-policy.
//! A navigation proposes a new group. Only a committed Document can
//! change the traversable's policy or historical agent cluster keys.

use super::{
    Response,
    cross_origin::{self, EmbedderPolicy},
};
use url::Origin;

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
        if !secure {
            return Self::UnsafeNone;
        }
        let Some(item) = cross_origin::token(headers, "cross-origin-opener-policy") else {
            return Self::UnsafeNone;
        };
        match item.bare_item.as_token().map(|t| t.as_str()) {
            Some("same-origin") if EmbedderPolicy::obtain(headers, true).compatible() => {
                Self::SameOriginPlusCoep
            }
            Some("same-origin") => Self::SameOrigin,
            Some("same-origin-allow-popups") => Self::SameOriginAllowPopups,
            Some("noopener-allow-popups") => Self::NoopenerAllowPopups,
            _ => Self::UnsafeNone,
        }
    }

    pub(crate) fn bind(self, origin: Origin) -> Policy {
        Policy {
            value: self,
            origin: (self != Self::UnsafeNone).then_some(origin),
        }
    }

    pub(super) fn inherit_into(self, response: &mut Response) {
        let value = match self {
            Self::SameOrigin | Self::SameOriginPlusCoep => "same-origin",
            Self::SameOriginAllowPopups => "same-origin-allow-popups",
            Self::NoopenerAllowPopups => "noopener-allow-popups",
            Self::UnsafeNone => return,
        };
        response
            .headers
            .push(("cross-origin-opener-policy".into(), value.into()));
    }

    pub(crate) fn isolates(self) -> bool {
        self == Self::SameOriginPlusCoep
    }
}

/// Matching two unsafe-none policies is independent of origin. A
/// restrictive policy additionally requires identical tuple origins.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub(crate) struct Policy {
    pub(crate) value: Value,
    origin: Option<Origin>,
}

impl Policy {
    pub(crate) fn for_response(response: &Response) -> Self {
        let secure = response.service_client.as_ref().map_or_else(
            || super::potentially_trustworthy(&response.url),
            |doc| doc.client().secure_context(),
        );
        let value = Value::obtain(&response.headers, secure);
        if value == Value::UnsafeNone {
            return Self::default();
        }
        let origin = response
            .service_client
            .as_ref()
            .map_or_else(|| response.url.origin(), |doc| doc.client().origin());
        value.bind(origin)
    }

    /// HTML #check-if-coop-values-require-a-browsing-context-group-switch.
    fn switches(&self, next: &Self, initial: bool) -> bool {
        if initial {
            if next.value == Value::NoopenerAllowPopups {
                return true;
            }
            if next.value == Value::UnsafeNone
                && matches!(
                    self.value,
                    Value::SameOriginAllowPopups | Value::NoopenerAllowPopups
                )
            {
                return false;
            }
        }
        self != next
    }
}

#[derive(Clone, Debug)]
pub(crate) struct Selection {
    pub(crate) policy: Policy,
    pub(crate) replacement: Option<crate::agent_cluster::Group>,
}

impl Selection {
    /// Process redirect hops in order. A later match can never undo
    /// an earlier decision to switch. Only the final policy determines
    /// the new group's cross-origin isolation mode.
    pub(crate) fn new(
        active: &Policy,
        initial: bool,
        redirects: &[Policy],
        policy: Policy,
    ) -> Self {
        let mut previous = active;
        let mut change = false;
        for next in redirects.iter().chain(std::iter::once(&policy)) {
            if previous.switches(next, initial) {
                change = true;
                break;
            }
            previous = next;
        }
        let replacement = change.then(|| crate::agent_cluster::Group::new(policy.value.isolates()));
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
        let selected = Selection::new(&isolated, false, &[plain], isolated.clone());
        let group = selected.replacement.unwrap();
        assert!(group.obtain(other, false, false).origin_keyed);
        assert!(group.obtain(origin, false, false).origin_keyed);
        assert!(
            Selection::new(&strict, false, &[], strict.clone())
                .replacement
                .is_none()
        );
    }
}
