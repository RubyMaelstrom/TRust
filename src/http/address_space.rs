//! Local Network Access §IP address spaces, WICG draft 067168a92.
//! Order the spaces from public to most restricted. The draft's table
//! is deliberately narrower than IANA's "not globally reachable" set.
//! Use this only to limit requests. Secure Contexts, Fetch Metadata,
//! origin comparison and cookie scope have their own algorithms.

use std::net::IpAddr;
use url::{Host, Url};

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, PartialOrd, Ord)]
pub(crate) enum AddressSpace {
    #[default]
    Public,
    Local,
    Loopback,
}

impl AddressSpace {
    pub(crate) fn of(address: IpAddr) -> Self {
        // LNA #ip-address-space-section. Unwrap IPv4-mapped IPv6 first, including
        // the representations returned by dual-stack sockets.
        match address.to_canonical() {
            IpAddr::V4(ip) => match ip.octets() {
                [0, 0, 0, 0] | [127, ..] | [198, 18..=19, ..] => Self::Loopback,
                [0, ..]
                | [10, ..]
                | [100, 64..=127, ..]
                | [169, 254, ..]
                | [172, 16..=31, ..]
                | [192, 168, ..] => Self::Local,
                _ => Self::Public,
            },
            IpAddr::V6(ip) if ip.is_unspecified() || ip.is_loopback() => Self::Loopback,
            IpAddr::V6(ip) => match ip.segments() {
                // fc00::/7, fe80::/10, fec0::/10, 2001:db8::/32, 3fff::/20.
                [0xfc00..=0xfdff, ..]
                | [0xfe80..=0xfebf, ..]
                | [0xfec0..=0xfeff, ..]
                | [0x2001, 0x0db8, ..]
                | [0x3fff, 0x0000..=0x0fff, ..] => Self::Local,
                _ => Self::Public,
            },
        }
    }

    /// Fetch #resolve-an-origin fixes the address of localhost and every
    /// subdomain. Other names need the address of the actual connection.
    pub(super) fn known(url: &Url) -> Option<Self> {
        match url.host()? {
            Host::Ipv4(ip) => Some(Self::of(ip.into())),
            Host::Ipv6(ip) => Some(Self::of(ip.into())),
            Host::Domain(d) if crate::net::localhost_name(d) => Some(Self::Loopback),
            Host::Domain(_) => None,
        }
    }

    /// Prefer a real response classification. Before a connection exists
    /// use only a literal address, a reserved name or a blob URL's origin.
    pub(crate) fn from_source(url: &Url) -> Self {
        if url.scheme() == "blob" {
            return Url::parse(url.path())
                .ok()
                .filter(|u| matches!(u.scheme(), "http" | "https"))
                .and_then(|u| Self::known(&u))
                .unwrap_or_default();
        }
        Self::known(url).unwrap_or_default()
    }

    /// Only real loopback addresses and Fetch-reserved names are
    /// aliases for local development. The draft also classifies some
    /// special-purpose addresses as loopback for *protection*.
    pub(super) fn loopback_endpoint(url: &Url) -> bool {
        match url.host() {
            Some(Host::Ipv6(ip)) => IpAddr::V6(ip).to_canonical().is_loopback(),
            Some(Host::Ipv4(ip)) => ip.is_loopback(),
            Some(Host::Domain(host)) => crate::net::localhost_name(host),
            None => false,
        }
    }

    pub(super) fn public_destination(url: &Url) -> bool {
        url.host().is_some() && Self::known(url).is_none_or(|space| space == Self::Public)
    }
}

/// LNA #local-network-request-section leaves stricter cross-origin checks
/// to the user agent. Retain TRust's separate limit on cross-host LAN
/// requests. A local page may load from loopback aliases without gaining
/// permission for unrelated devices on the local network.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) enum PeerAccess {
    Any,
    PublicOr(AddressSpace),
}

impl PeerAccess {
    pub(super) fn permits(self, target: AddressSpace) -> bool {
        target == AddressSpace::Public || self == Self::Any || self == Self::PublicOr(target)
    }
    pub(super) fn check(self, target: AddressSpace) -> Result<(), String> {
        if !self.permits(target) {
            return Err("Local network access denied".into());
        }
        Ok(())
    }

    /// Check candidates before opening a TCP socket or QUIC endpoint.
    pub(crate) fn check_ip(self, ip: IpAddr) -> std::io::Result<()> {
        if !self.permits(AddressSpace::of(ip)) {
            return Err(std::io::Error::new(
                std::io::ErrorKind::PermissionDenied,
                "Local network access denied",
            ));
        }
        Ok(())
    }
}

impl super::Request {
    /// LNA draft #integration-with-fetch. A request keeps the policy
    /// container of its initiator across preflight, workers and redirects.
    /// Resolve the secure same-origin exemption against each current URL.
    pub(crate) fn peer_limit(&self) -> PeerAccess {
        if self.destination() == "document"
            || (self.web.client_space.is_none() && self.fetch_metadata.is_none())
        {
            return PeerAccess::Any;
        }
        let source = self.origin_client();
        if source.is_some_and(|url| {
            super::potentially_trustworthy(url) && super::same_origin(url, &self.url)
        }) {
            return PeerAccess::Any;
        }
        let space = self
            .web
            .client_space
            .unwrap_or_else(|| source.map(AddressSpace::from_source).unwrap_or_default());
        if source.is_some_and(|url| url.host().is_some() && url.host() == self.url.host()) {
            return PeerAccess::PublicOr(space);
        }
        if space == AddressSpace::Loopback
            && (AddressSpace::known(&self.url).is_none()
                || AddressSpace::loopback_endpoint(&self.url))
        {
            return PeerAccess::PublicOr(space);
        }
        PeerAccess::PublicOr(AddressSpace::Public)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use AddressSpace::*;

    #[test]
    fn local_network_literal_scope_does_not_grant_origin_trust() {
        let url = |s: &str| Url::parse(s).unwrap();
        let public = url("https://news.example/");
        let local = url("http://[fd00::1]/");
        let own = url("http://reader.localhost/");
        let mapped = url("http://[::ffff:127.0.0.1]/");
        for target in [
            &mapped,
            &local,
            &own,
            &url("http://[::ffff:192.168.4.9]/"),
            &url("http://[fe80::1]/"),
            &url("http://100.64.1.1/"),
            &url("http://198.18.1.1/"),
            &url("http://0.1.2.3/"),
        ] {
            assert!(
                !crate::http::subresource_allowed(&public, target),
                "{target}"
            );
            assert_eq!(
                crate::http::client_subresource_allowed(&public, &public, target, || Loopback),
                AddressSpace::loopback_endpoint(target),
                "{target}"
            );
            assert_eq!(
                crate::http::subresource_allowed(&own, target),
                AddressSpace::loopback_endpoint(target),
                "{target}"
            );
        }
        assert!(!crate::http::subresource_allowed(&local, &own));
        assert!(crate::http::subresource_allowed(&own, &mapped));
        assert!(crate::http::subresource_allowed(&mapped, &own));
        assert!(!crate::http::subresource_allowed(
            &local,
            &url("http://192.168.4.9/")
        ));
        assert!(crate::http::subresource_allowed(&local, &public));
        assert!(!crate::http::potentially_trustworthy(&mapped));
        assert!(!crate::http::same_origin(&mapped, &own));
        assert!(!crate::http::subresource_allowed(
            &public,
            &url("file:///index.html")
        ));
        assert!(!crate::http::client_subresource_allowed(
            &public,
            &public,
            &url("file:///index.html"),
            || Loopback
        ));
    }

    #[test]
    fn local_network_rechecks_the_current_url_without_granting_the_next_hop() {
        let source = Url::parse("https://reader.example/a").unwrap();
        let mut request = crate::http::Request::subresource(source.clone(), &source, "empty", None);
        // The trustworthy same-origin exemption is limited to this hop.
        assert_eq!(request.peer_limit(), PeerAccess::Any);
        request.url = source.join("https://static.reader.example/b").unwrap();
        assert_eq!(request.peer_limit(), PeerAccess::PublicOr(Public));
        request.web.client_space = Some(Local);
        assert_eq!(request.peer_limit(), PeerAccess::PublicOr(Public));
        request.url = source.join("https://reader.example:9000/c").unwrap();
        assert_eq!(request.peer_limit(), PeerAccess::PublicOr(Local));
        assert!(request.peer_limit().check(Loopback).is_err());
        request.url = source.join("http://reader.example/d").unwrap();
        assert_eq!(request.peer_limit(), PeerAccess::PublicOr(Local));
        // Suppressing the referrer or sandboxing the origin cannot
        // rewrite the network scope selected by the policy container.
        let mut opaque = crate::http::Request::subresource(
            request.url.clone(),
            &Url::parse("about:blank").unwrap(),
            "image",
            None,
        );
        opaque.web.client_space = Some(Local);
        assert_eq!(opaque.peer_limit(), PeerAccess::PublicOr(Public));
        assert_eq!(opaque.web.client_space, Some(Local));
        opaque.web.client_space = None;
        assert_eq!(opaque.peer_limit(), PeerAccess::PublicOr(Public));
        let mut navigation = crate::http::Request::get(request.url);
        crate::http::set_navigation_metadata(&mut navigation, Some(&source));
        assert_eq!(navigation.peer_limit(), PeerAccess::Any);
    }

    #[test]
    fn local_network_loopback_access_does_not_include_unrelated_devices() {
        let page = Url::parse("http://127.0.0.1:9000/page").unwrap();
        let mut request =
            crate::http::Request::subresource(page.join("/first").unwrap(), &page, "empty", None);
        assert!(request.peer_limit().permits(Loopback));
        for value in [
            "http://10.255.255.1/x",
            "http://[::ffff:192.168.0.1]/",
            "http://[fd00::1]/",
            "http://0.0.0.0/",
            "http://198.18.0.1/",
        ] {
            request.url = Url::parse(value).unwrap();
            assert!(
                !crate::http::client_subresource_allowed(&page, &page, &request.url, || Loopback),
                "{value}"
            );
            assert!(
                !request
                    .peer_limit()
                    .permits(AddressSpace::known(&request.url).unwrap()),
                "{value}"
            );
        }
        request.url = Url::parse("http://redirect.example/").unwrap();
        assert!(request.peer_limit().permits(Public));
        assert!(!request.peer_limit().permits(Local));
    }

    #[tokio::test]
    async fn local_network_denies_socket_before_http_and_preflight() {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        let page = Url::parse("https://news.example/").unwrap();
        let target = Url::parse(&format!("http://127.0.0.1:{port}/asset")).unwrap();
        let mut request = crate::http::Request::subresource(
            target,
            &page,
            "empty",
            Some(crate::http::CredentialsMode::Omit),
        );
        for method in ["GET", "PUT"] {
            request.method = method.to_owned();
            let attempt = crate::http::fetch(&request);
            tokio::select! {
                result=attempt=>assert!(result.err().is_some_and(|e|e.contains("Local network access denied")),"{method}"),
                _=listener.accept()=>panic!("sent a socket to a blocked destination for {method}"),
                _=tokio::time::sleep(std::time::Duration::from_secs(3))=>panic!("unexpected {method} stall")
            }
        }
        let ws = crate::http::ws_dial(false, "127.0.0.1", port, PeerAccess::PublicOr(Public)).await;
        assert!(
            ws.err()
                .is_some_and(|e| e.contains("Local network access denied"))
        );
        // Same endpoint with a local client is still reachable.
        let (client, server) = tokio::join!(
            crate::http::ws_dial(false, "127.0.0.1", port, PeerAccess::PublicOr(Loopback)),
            listener.accept()
        );
        assert!(client.is_ok() && server.is_ok());
    }

    #[test]
    fn local_network_address_space_classification_and_mapped_ipv4_agree() {
        for (space, samples) in [
            (
                Loopback,
                &[
                    "0.0.0.0",
                    "127.0.0.0",
                    "127.255.255.255",
                    "198.18.0.0",
                    "198.19.255.255",
                    "::",
                    "::1",
                ][..],
            ),
            (
                Local,
                &[
                    "0.0.0.1",
                    "0.255.255.255",
                    "10.0.0.0",
                    "10.255.255.255",
                    "100.64.0.0",
                    "100.127.255.255",
                    "169.254.0.0",
                    "169.254.255.255",
                    "172.16.0.0",
                    "172.31.255.255",
                    "192.168.0.0",
                    "192.168.255.255",
                    "fc00::",
                    "fdff::1",
                    "fe80::",
                    "febf::1",
                    "fec0::",
                    "feff::1",
                    "2001:db8::",
                    "3fff::1",
                    "3fff:fff::1",
                ][..],
            ),
            (
                Public,
                &[
                    "1.0.0.0",
                    "11.0.0.0",
                    "100.63.255.255",
                    "100.128.0.0",
                    "126.0.0.1",
                    "128.0.0.1",
                    "169.253.255.255",
                    "169.255.0.0",
                    "172.15.255.255",
                    "172.32.0.0",
                    "192.167.255.255",
                    "192.169.0.0",
                    "198.17.255.255",
                    "198.20.0.0",
                    "192.0.2.1",
                    "2001:db9::1",
                    "3fff:1000::",
                    "fe7f::",
                    "fbff::",
                    "ff00::1",
                    "::2",
                ][..],
            ),
        ] {
            for &text in samples {
                let ip = text.parse().unwrap();
                assert_eq!(AddressSpace::of(ip), space, "{ip}");
                if let IpAddr::V4(v4) = ip {
                    let mapped = v4.to_ipv6_mapped();
                    assert_eq!(AddressSpace::of(mapped.into()), space, "{mapped}");
                    let url = Url::parse(&format!("http://[{mapped}]/")).unwrap();
                    assert_eq!(AddressSpace::known(&url), Some(space), "{url}");
                }
            }
        }
        assert!(Public < Local && Local < Loopback);
        for (name, expected) in [
            ("example.localhost.", Some(Loopback)),
            ("localhost.example", None),
            ("localhost", Some(Loopback)),
            ("local", None),
            ("example.test", None),
            ("127.1", Some(Loopback)),
            ("0x7f000001", Some(Loopback)),
        ] {
            assert_eq!(
                AddressSpace::known(&Url::parse(&format!("http://{name}")).unwrap()),
                expected,
                "{name}"
            );
        }
    }
}
