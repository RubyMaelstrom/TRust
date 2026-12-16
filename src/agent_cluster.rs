//! HTML #obtain-a-similar-origin-window-agent. A browsing context
//! group remembers each origin's first key across navigations and
//! discarded Documents. The maps contain no page, DOM or Realm handles.
//! A logical cluster identifies which agents can deserialize data that
//! is restricted to the same agent cluster (HTML §2.7, WebAssembly Web
//! API #serialization). Windows may still execute on the same thread.

use std::collections::HashMap;
use std::sync::{
    Arc, Mutex,
    atomic::{AtomicU64, Ordering},
};
use url::{Host, Origin};

pub(crate) fn next_id() -> u64 {
    static NEXT: AtomicU64 = AtomicU64::new(1);
    NEXT.fetch_add(1, Ordering::Relaxed)
}

/// HTML #initialise-the-document-object and Fetch #concept-header-list-get-structured-header.
/// RFC 9651 §4.2.3: parse the entire Item, including any parameters.
/// Duplicate response fields combine to a List and cannot be an Item.
pub(crate) fn requested(headers: &[(String, String)]) -> bool {
    let Some(value) = crate::http::header_list_get(headers, "origin-agent-cluster") else {
        return false;
    };
    let item: Result<sfv::Item, _> = sfv::Parser::new(value.as_ref()).parse();
    item.is_ok_and(|item| item.bare_item.as_boolean() == Some(true))
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) struct Cluster {
    pub(crate) id: u64,
    pub(crate) origin_keyed: bool,
}

/// HTML #obtain-a-site. Separate key spaces even for a site whose
/// registrable domain equals the host of an origin-keyed document.
#[derive(Debug, Default)]
struct Keys {
    historical: HashMap<Origin, Cluster>,
    sites: HashMap<(String, Host), u64>,
}

#[derive(Default, Clone, Debug)]
pub(crate) struct Group {
    keys: Arc<Mutex<Keys>>,
    /// HTML #cross-origin-isolation-mode. A logical group partitions
    /// by origin without granting crossOriginIsolated or its gated APIs.
    logical: bool,
}

impl Group {
    pub(crate) fn new(logical: bool) -> Self {
        Self {
            logical,
            ..Self::default()
        }
    }

    pub(crate) fn obtain(&self, origin: Origin, request: bool, isolated: bool) -> Cluster {
        let mut keys = self.keys.lock().unwrap();
        if let Some(cluster) = keys.historical.get(&origin) {
            return *cluster;
        }
        let site = match &origin {
            Origin::Tuple(scheme, host, _) if !self.logical && !isolated && !request => {
                let registrable = match host {
                    Host::Domain(domain) => {
                        Host::Domain(crate::site_storage::registrable_or_host(domain).to_owned())
                    }
                    _ => host.clone(),
                };
                Some((scheme.clone(), registrable))
            }
            // An opaque origin is its own site and hence origin-keyed.
            _ => None,
        };
        let cluster = Cluster {
            origin_keyed: site.is_none(),
            id: match site {
                Some(key) => *keys.sites.entry(key).or_insert_with(next_id),
                None => next_id(),
            },
        };
        keys.historical.insert(origin, cluster);
        cluster
    }
    pub(crate) fn storage(&self) -> usize {
        let keys = self.keys.lock().unwrap();
        keys.historical.capacity() * std::mem::size_of::<(Origin, Cluster)>()
            + keys.sites.capacity() * std::mem::size_of::<((String, Host), u64)>()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use url::Url;

    #[test]
    fn origin_agent_cluster_requires_a_single_boolean_item() {
        assert!(!requested(&[]));
        for (value, expected) in [
            ("?1", true),
            ("?1;v=\"a,b\";foo=?0", true),
            ("?0", false),
            ("1", false),
            ("?1, ?1", false),
            ("?1;X", false),
            ("?1;param=", false),
            ("?1x", false),
            ("\"?1\"", false),
            ("?1 ?0", false),
            ("", false),
        ] {
            assert_eq!(
                requested(&[("ORigin-Agent-Cluster".into(), value.into())]),
                expected,
                "{value:?}"
            );
        }
        assert!(!requested(&[
            ("origin-agent-cluster".into(), "?1".into()),
            ("Origin-Agent-Cluster".into(), "?1".into())
        ]));
    }

    #[test]
    fn origin_agent_cluster_history_is_scoped_to_the_browsing_context_group() {
        let group = Group::default();
        let get =
            |url: &str, request| group.obtain(Url::parse(url).unwrap().origin(), request, false);
        let site = get("https://www.example.org/", false);
        assert!(!site.origin_keyed);
        assert_eq!(site, get("https://www.example.org:443/other", true));
        assert_eq!(site, get("https://a.example.org:8443/", false));
        assert_ne!(site, get("http://a.example.org/", false));
        assert_ne!(site, get("https://a.example.org./", false));
        let keyed = get("https://example.org/", true);
        assert!(keyed.origin_keyed);
        assert_eq!(keyed, get("https://example.org/", false));
        assert_ne!(keyed.id, site.id);
        assert_ne!(keyed, get("https://example.org:8443/", true));
        assert_ne!(site, get("https://www.example.net", false));
        let opaque = Origin::new_opaque();
        let one = group.obtain(opaque.clone(), false, false);
        assert!(one.origin_keyed);
        assert_eq!(one, group.obtain(opaque, false, false));
        assert_ne!(one, group.obtain(Origin::new_opaque(), false, false));
        let other = Group::default();
        let origin = Url::parse("https://www.example.org/").unwrap().origin();
        assert!(other.obtain(origin.clone(), true, false).origin_keyed);
        assert!(Group::default().obtain(origin, false, true).origin_keyed);
        assert_ne!(
            Group::default().obtain(
                Url::parse("https://www.example.org").unwrap().origin(),
                false,
                false
            ),
            site
        );
    }
}
