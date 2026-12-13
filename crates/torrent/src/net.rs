//! The PC's network interfaces (adapters), for holding torrent traffic to one of
//! them, normally a VPN's. Names are what Windows shows for each connection
//! (its FriendlyName, e.g. "ProtonVPN" or "Ethernet 2"); rqbit's bind device
//! (third_party/librqbit-dualstack-sockets) looks them up the same way.

use std::net::{Ipv4Addr, Ipv6Addr};

use windows_sys::Win32::NetworkManagement::IpHelper::{
    GAA_FLAG_INCLUDE_GATEWAYS, GAA_FLAG_SKIP_ANYCAST, GAA_FLAG_SKIP_DNS_SERVER, GAA_FLAG_SKIP_MULTICAST, GetAdaptersAddresses,
    IP_ADAPTER_ADDRESSES_LH,
};
use windows_sys::Win32::NetworkManagement::Ndis::IfOperStatusUp;
use windows_sys::Win32::Networking::WinSock::{AF_INET, AF_INET6, AF_UNSPEC};

const ERROR_BUFFER_OVERFLOW: u32 = 111;
const IF_TYPE_SOFTWARE_LOOPBACK: u32 = 24;

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Adapter {
    /// The connection's name as Windows shows it, e.g. "ProtonVPN".
    pub name: String,
    /// The driver's description, e.g. "WireGuard Tunnel".
    pub description: String,
    pub index: u32,
    /// Windows reports the connection as up.
    pub up: bool,
    pub v4: Vec<Ipv4Addr>,
    /// Global and unique-local IPv6 addresses (link-local ones left out).
    pub v6: Vec<Ipv6Addr>,
    /// The first IPv4 gateway, when Windows lists one (a VPN's may not).
    pub gateway: Option<Ipv4Addr>,
    pub loopback: bool,
    /// Its name or driver says VPN (a hint for the interface list).
    pub vpn: bool,
}

impl Adapter {
    /// Up, with an address to bind to.
    pub fn usable(&self) -> bool {
        self.up && (!self.v4.is_empty() || !self.v6.is_empty())
    }
}

/// Words in a VPN adapter's name or driver description.
const VPN_WORDS: &[&str] = &[
    "vpn", "wireguard", "wintun", "openvpn", "tap-windows", "nordlynx", "mullvad", "proton",
    "surfshark", "windscribe", "tailscale", "zerotier",
];

pub fn looks_like_vpn(name: &str, description: &str) -> bool {
    let text = format!("{name} {description}").to_lowercase();
    VPN_WORDS.iter().any(|w| text.contains(w))
}

/// Every network interface Windows has, up or not.
pub fn adapters() -> std::io::Result<Vec<Adapter>> {
    let flags = GAA_FLAG_SKIP_ANYCAST | GAA_FLAG_SKIP_MULTICAST | GAA_FLAG_SKIP_DNS_SERVER | GAA_FLAG_INCLUDE_GATEWAYS;
    // u64 elements keep the buffer aligned for the structures written into it.
    let mut buf: Vec<u64> = vec![0; 2048];
    let mut tries = 0;
    loop {
        let mut size = (buf.len() * 8) as u32;
        let r = unsafe {
            GetAdaptersAddresses(
                AF_UNSPEC as u32,
                flags,
                std::ptr::null(),
                buf.as_mut_ptr().cast(),
                &mut size,
            )
        };
        if r == 0 {
            break;
        }
        tries += 1;
        if r == ERROR_BUFFER_OVERFLOW && tries < 8 {
            buf = vec![0; (size as usize).div_ceil(8) + 256];
            continue;
        }
        return Err(std::io::Error::from_raw_os_error(r as i32));
    }

    let mut out = Vec::new();
    let mut p = buf.as_ptr() as *const IP_ADAPTER_ADDRESSES_LH;
    while !p.is_null() {
        let a = unsafe { &*p };
        let name = unsafe { wide(a.FriendlyName) };
        let description = unsafe { wide(a.Description) };
        let mut v4 = Vec::new();
        let mut v6 = Vec::new();
        let mut u = a.FirstUnicastAddress;
        while !u.is_null() {
            let ua = unsafe { &*u };
            let sa = ua.Address.lpSockaddr as *const u8;
            if !sa.is_null() {
                let family = unsafe { (sa as *const u16).read_unaligned() };
                if family == AF_INET && ua.Address.iSockaddrLength >= 16 {
                    // SOCKADDR_IN: family(2) port(2) address(4)
                    let mut b = [0u8; 4];
                    unsafe { std::ptr::copy_nonoverlapping(sa.add(4), b.as_mut_ptr(), 4) };
                    v4.push(Ipv4Addr::from(b));
                } else if family == AF_INET6 && ua.Address.iSockaddrLength >= 24 {
                    // SOCKADDR_IN6: family(2) port(2) flowinfo(4) address(16)
                    let mut b = [0u8; 16];
                    unsafe { std::ptr::copy_nonoverlapping(sa.add(8), b.as_mut_ptr(), 16) };
                    let ip = Ipv6Addr::from(b);
                    if !ip.is_unicast_link_local() {
                        v6.push(ip);
                    }
                }
            }
            u = ua.Next;
        }
        let mut gateway = None;
        let mut gw = a.FirstGatewayAddress;
        while !gw.is_null() && gateway.is_none() {
            let g = unsafe { &*gw };
            let sa = g.Address.lpSockaddr as *const u8;
            if !sa.is_null() && unsafe { (sa as *const u16).read_unaligned() } == AF_INET && g.Address.iSockaddrLength >= 16 {
                let mut b = [0u8; 4];
                unsafe { std::ptr::copy_nonoverlapping(sa.add(4), b.as_mut_ptr(), 4) };
                let ip = Ipv4Addr::from(b);
                if !ip.is_unspecified() {
                    gateway = Some(ip);
                }
            }
            gw = g.Next;
        }
        let index = unsafe { a.Anonymous1.Anonymous.IfIndex };
        let loopback = a.IfType == IF_TYPE_SOFTWARE_LOOPBACK;
        out.push(Adapter {
            vpn: !loopback && looks_like_vpn(&name, &description),
            name,
            description,
            index,
            up: a.OperStatus == IfOperStatusUp,
            v4,
            v6,
            gateway,
            loopback,
        });
        p = a.Next;
    }
    Ok(out)
}

/// The adapter Windows calls `name` (without regard to case).
pub fn find(name: &str) -> Option<Adapter> {
    adapters().ok()?.into_iter().find(|a| a.name.eq_ignore_ascii_case(name))
}

/// The adapters to offer in the interface list: up, with an address, not the
/// loopback; VPNs first.
pub fn choices() -> Vec<Adapter> {
    let mut list: Vec<Adapter> = adapters()
        .unwrap_or_default()
        .into_iter()
        .filter(|a| a.usable() && !a.loopback)
        .collect();
    list.sort_by_key(|a| !a.vpn);
    list
}

unsafe fn wide(p: *const u16) -> String {
    if p.is_null() {
        return String::new();
    }
    let mut n = 0;
    while unsafe { *p.add(n) } != 0 {
        n += 1;
    }
    String::from_utf16_lossy(unsafe { std::slice::from_raw_parts(p, n) })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn vpn_words() {
        assert!(looks_like_vpn("ProtonVPN", "WireGuard Tunnel"));
        assert!(looks_like_vpn("Ethernet 3", "TAP-Windows Adapter V9"));
        assert!(!looks_like_vpn("Ethernet 2", "Realtek PCIe 2.5GbE Family Controller"));
        assert!(!looks_like_vpn("Wi-Fi", "Intel(R) Wi-Fi 6E AX211 160MHz"));
    }

    #[test]
    fn lists_the_loopback() {
        let all = adapters().expect("GetAdaptersAddresses");
        for a in &all {
            println!("{a:?}");
        }
        let lo = all.iter().find(|a| a.loopback).expect("a loopback adapter");
        assert!(lo.v4.contains(&Ipv4Addr::LOCALHOST), "{lo:?}");
        assert!(find(&lo.name.to_uppercase()).is_some(), "lookup ignores case");
    }
}
