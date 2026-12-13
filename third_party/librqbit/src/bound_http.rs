// VRV (REBORN MP) change, 2026-11-29. On Windows, rqbit's HTTP client (HTTP
// trackers, .torrent links) ignored `bind_device_name`: reqwest's `interface()`
// does not exist there. The client is instead bound to the interface's own
// address (reqwest `local_address`).
//
// reqwest binds only connections of that address's family; one to the other
// family would leave unbound and could take another route. So the client
// resolves host names to that family only (`FamilyResolver`), and URLs whose
// host is an IP address of the other family are refused (`url_allowed`).

use std::net::SocketAddr;

/// Resolves host names to the addresses of one family only.
pub(crate) struct FamilyResolver {
    pub v6: bool,
}

impl reqwest::dns::Resolve for FamilyResolver {
    fn resolve(&self, name: reqwest::dns::Name) -> reqwest::dns::Resolving {
        let v6 = self.v6;
        let host = name.as_str().to_owned();
        Box::pin(async move {
            let found: Vec<SocketAddr> = tokio::net::lookup_host((host.as_str(), 0))
                .await?
                .filter(|a| a.is_ipv6() == v6)
                .collect();
            if found.is_empty() {
                let e = std::io::Error::new(
                    std::io::ErrorKind::AddrNotAvailable,
                    format!(
                        "{host} has no {} address reachable through the bound network interface",
                        if v6 { "IPv6" } else { "IPv4" }
                    ),
                );
                return Err(Box::new(e) as Box<dyn std::error::Error + Send + Sync>);
            }
            Ok(Box::new(found.into_iter()) as reqwest::dns::Addrs)
        })
    }
}

/// `bound_v6`: None when the client isn't bound (everything allowed), else the
/// family it is bound to.
pub(crate) fn url_allowed(bound_v6: Option<bool>, url: &url::Url) -> bool {
    match (bound_v6, url.host()) {
        (None, _) => true,
        (Some(v6), Some(url::Host::Ipv4(_))) => !v6,
        (Some(v6), Some(url::Host::Ipv6(_))) => v6,
        _ => true,
    }
}

#[cfg(test)]
mod tests {
    use super::url_allowed;

    #[test]
    fn literals_of_the_other_family_are_refused() {
        let u = |s: &str| url::Url::parse(s).unwrap();
        assert!(url_allowed(None, &u("http://[2001:db8::1]/announce")));
        assert!(url_allowed(Some(false), &u("http://192.0.2.1/announce")));
        assert!(!url_allowed(Some(false), &u("http://[2001:db8::1]/announce")));
        assert!(url_allowed(Some(true), &u("http://[2001:db8::1]/announce")));
        assert!(!url_allowed(Some(true), &u("http://192.0.2.1/announce")));
        assert!(url_allowed(Some(false), &u("http://tracker.example/announce")));
    }
}
