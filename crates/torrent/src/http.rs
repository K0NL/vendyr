//! Web requests held to the torrent network interface, for search plugins:
//! a search goes out the same way as the torrents it finds. Same rule as the
//! rqbit patch (third_party/librqbit/src/bound_http.rs): bound to the
//! interface's address, host names resolved to that address family only, IP
//! addresses of the other family refused.

use std::io::Read;
use std::net::{IpAddr, SocketAddr};
use std::time::Duration;

use anyhow::{Context, Result, bail};

pub struct Client {
    inner: reqwest::blocking::Client,
    /// The address family requests are bound to (None: not bound).
    bound_v6: Option<bool>,
}

/// Resolves host names to the addresses of one family only.
struct FamilyResolver {
    v6: bool,
}

impl reqwest::dns::Resolve for FamilyResolver {
    fn resolve(&self, name: reqwest::dns::Name) -> reqwest::dns::Resolving {
        let v6 = self.v6;
        let host = name.as_str().to_owned();
        Box::pin(async move {
            let found: Vec<SocketAddr> = tokio::net::lookup_host((host.as_str(), 0)).await?.filter(|a| a.is_ipv6() == v6).collect();
            if found.is_empty() {
                let e = std::io::Error::new(
                    std::io::ErrorKind::AddrNotAvailable,
                    format!("{host} has no {} address reachable through the chosen network", if v6 { "IPv6" } else { "IPv4" }),
                );
                return Err(Box::new(e) as Box<dyn std::error::Error + Send + Sync>);
            }
            Ok(Box::new(found.into_iter()) as reqwest::dns::Addrs)
        })
    }
}

impl Client {
    /// `interface`: the network all requests must use (None: any).
    pub fn new(interface: Option<&str>, timeout: Duration) -> Result<Client> {
        let mut b = reqwest::blocking::Client::builder()
            .timeout(timeout)
            .connect_timeout(timeout.min(Duration::from_secs(15)))
            .redirect(reqwest::redirect::Policy::limited(5))
            .user_agent("Mozilla/5.0 (Windows NT 10.0; Win64; x64) VRV");
        let mut bound_v6 = None;
        if let Some(name) = interface {
            let a = crate::net::find(name).filter(|a| a.usable()).with_context(|| format!("{name} isn't connected"))?;
            let (ip, v6) = match (a.v4.first(), a.v6.first()) {
                (Some(v4), _) => (IpAddr::V4(*v4), false),
                (None, Some(v6)) => (IpAddr::V6(*v6), true),
                _ => bail!("{name} has no address"),
            };
            b = b.local_address(ip).dns_resolver(std::sync::Arc::new(FamilyResolver { v6 }));
            bound_v6 = Some(v6);
        }
        Ok(Client { inner: b.build().context("start the web client")?, bound_v6 })
    }

    /// GETs `url` as text (at most `max` bytes; longer bodies are cut).
    pub fn get_text(&self, url: &str, max: usize) -> Result<String> {
        let parsed = reqwest::Url::parse(url).with_context(|| format!("not a web address: {url}"))?;
        if !matches!(parsed.scheme(), "http" | "https") {
            bail!("only http and https addresses: {url}");
        }
        if let (Some(v6), Some(host)) = (self.bound_v6, parsed.host()) {
            let other = match host {
                url::Host::Ipv4(_) => v6,
                url::Host::Ipv6(_) => !v6,
                url::Host::Domain(_) => false,
            };
            if other {
                bail!("{url} can't be reached through the chosen network");
            }
        }
        let resp = self.inner.get(parsed).send().with_context(|| format!("GET {url}"))?.error_for_status()?;
        let mut body = Vec::new();
        resp.take(max as u64).read_to_end(&mut body)?;
        Ok(String::from_utf8_lossy(&body).into_owned())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A one-shot HTTP server on 127.0.0.1, and a client held to the loopback.
    #[test]
    fn fetches_through_the_bound_interface() {
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let port = listener.local_addr().unwrap().port();
        let server = std::thread::spawn(move || {
            use std::io::{BufRead, BufReader, Write};
            let (s, peer) = listener.accept().unwrap();
            let mut r = BufReader::new(s.try_clone().unwrap());
            let mut line = String::new();
            while r.read_line(&mut line).unwrap() > 2 {
                line.clear();
            }
            let body = "<html>hello</html>";
            write!(&s, "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}", body.len()).unwrap();
            peer
        });
        let lo = crate::net::adapters().unwrap().into_iter().find(|a| a.loopback).unwrap().name;
        let c = Client::new(Some(&lo), Duration::from_secs(10)).unwrap();
        assert_eq!(c.get_text(&format!("http://127.0.0.1:{port}/x"), 1 << 20).unwrap(), "<html>hello</html>");
        let peer = server.join().unwrap();
        assert_eq!(peer.ip(), IpAddr::from([127, 0, 0, 1]));
        // An IPv6 address can't be reached from an IPv4-bound client.
        assert!(c.get_text("http://[::1]:9/x", 10).is_err());
        assert!(c.get_text("file:///C:/Windows/win.ini", 10).is_err());
    }
}
