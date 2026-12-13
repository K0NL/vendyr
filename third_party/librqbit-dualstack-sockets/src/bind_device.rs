#[cfg(test)]
pub(crate) mod tests;

// VRV (REBORN MP) change, 2026-11-29: Windows support for binding to a network
// interface (upstream returned BindDeviceNotSupported). Windows has no
// SO_BINDTODEVICE, so a socket is held to the interface two ways:
//   1. it is bound to the interface's own address (Windows sends by the strong
//      host model, so a socket bound to an address can only leave through the
//      interface that owns it, and fails once that address is gone), and
//   2. IP_UNICAST_IF / IPV6_UNICAST_IF names the interface for unicast sends.
// connect.rs and socket.rs ask `local_ip` for the address to bind to.

use crate::Error;
#[cfg(windows)]
use std::net::{IpAddr, Ipv4Addr, Ipv6Addr};
use std::{ffi::CString, num::NonZeroU32, str::FromStr};

#[derive(Debug, Clone)]
pub struct BindDevice {
    #[allow(unused)]
    index: NonZeroU32,
    #[allow(unused)]
    name: CString,
    /// The interface's addresses when it was looked up (Windows binds to them).
    #[cfg(windows)]
    v4: Option<Ipv4Addr>,
    #[cfg(windows)]
    v6: Option<Ipv6Addr>,
}

impl BindDevice {
    #[cfg(not(windows))]
    pub fn new_from_name(name: &str) -> crate::Result<Self> {
        let name = CString::new(name).map_err(|_| Error::BindDeviceInvalid)?;

        let index = unsafe { libc::if_nametoindex(name.as_ptr()) };
        let index = NonZeroU32::new(index)
            .ok_or_else(|| Error::BindDeviceInvalidError(std::io::Error::last_os_error()))?;
        Ok(Self { index, name })
    }

    /// `name` is the interface's name as Windows shows it (its FriendlyName,
    /// e.g. "ProtonVPN" or "Ethernet"), matched without regard to case. The
    /// interface must have an address: one that is down has none to bind to.
    #[cfg(windows)]
    pub fn new_from_name(name: &str) -> crate::Result<Self> {
        use network_interface::{Addr, NetworkInterface, NetworkInterfaceConfig};

        let cname = CString::new(name).map_err(|_| Error::BindDeviceInvalid)?;
        let nics = NetworkInterface::show()
            .map_err(|e| Error::BindDeviceInvalidError(std::io::Error::other(e.to_string())))?;
        let nic = nics
            .iter()
            .find(|n| n.name.eq_ignore_ascii_case(name))
            .ok_or_else(|| {
                Error::BindDeviceInvalidError(std::io::Error::new(
                    std::io::ErrorKind::NotFound,
                    format!("no network interface named {name:?}"),
                ))
            })?;
        let index = NonZeroU32::new(nic.index).ok_or(Error::BindDeviceInvalid)?;
        let v4 = nic.addr.iter().find_map(|a| match a {
            Addr::V4(a) if !a.ip.is_unspecified() && !a.ip.is_link_local() => Some(a.ip),
            _ => None,
        });
        // Link-local fe80:: addresses need a scope id and reach only the local link.
        let v6 = nic.addr.iter().find_map(|a| match a {
            Addr::V6(a) if !a.ip.is_unspecified() && !a.ip.is_unicast_link_local() => Some(a.ip),
            _ => None,
        });
        if v4.is_none() && v6.is_none() {
            return Err(Error::BindDeviceInvalidError(std::io::Error::new(
                std::io::ErrorKind::AddrNotAvailable,
                format!("network interface {name:?} has no address (is it connected?)"),
            )));
        }
        Ok(Self {
            index,
            name: cname,
            v4,
            v6,
        })
    }

    pub fn index(&self) -> NonZeroU32 {
        self.index
    }

    pub fn name(&self) -> &str {
        // We constructed from a string so this can't fail
        unsafe { std::str::from_utf8_unchecked(self.name.to_bytes()) }
    }

    /// Windows: the interface address a socket of this family binds to, if the
    /// interface has one.
    #[cfg(windows)]
    pub fn local_ip(&self, v6: bool) -> Option<IpAddr> {
        if v6 {
            self.v6.map(IpAddr::V6)
        } else {
            self.v4.map(IpAddr::V4)
        }
    }

    /// Windows: the address to bind in place of an unspecified one (0.0.0.0 or
    /// [::]). For [::] with dual stack wanted, IPv4 comes first: one socket
    /// can hold only one address, and most peers are on IPv4.
    #[cfg(windows)]
    pub fn replace_unspecified(
        &self,
        addr: std::net::SocketAddr,
        request_dualstack: bool,
    ) -> crate::Result<std::net::SocketAddr> {
        if !addr.ip().is_unspecified() {
            return Ok(addr);
        }
        let ip = match addr {
            std::net::SocketAddr::V4(_) => self.local_ip(false),
            std::net::SocketAddr::V6(_) if request_dualstack => {
                self.local_ip(false).or(self.local_ip(true))
            }
            std::net::SocketAddr::V6(_) => self.local_ip(true),
        };
        ip.map(|ip| std::net::SocketAddr::new(ip, addr.port()))
            .ok_or_else(|| self.no_address(addr.is_ipv6()))
    }

    #[cfg(windows)]
    pub(crate) fn no_address(&self, v6: bool) -> Error {
        Error::BindDeviceSetDeviceError(std::io::Error::new(
            std::io::ErrorKind::AddrNotAvailable,
            format!(
                "network interface {:?} has no {} address",
                self.name(),
                if v6 { "IPv6" } else { "IPv4" }
            ),
        ))
    }

    #[cfg(target_os = "macos")]
    pub fn bind_sref(&self, sref: &socket2::Socket, is_v6: bool) -> crate::Result<()> {
        if is_v6 {
            sref.bind_device_by_index_v6(Some(self.index))
                .map_err(Error::BindDeviceSetDeviceError)
        } else {
            sref.bind_device_by_index_v4(Some(self.index))
                .map_err(Error::BindDeviceSetDeviceError)
        }
    }

    #[cfg(not(any(target_os = "macos", windows)))]
    pub fn bind_sref(&self, sref: &socket2::Socket, _is_v6: bool) -> crate::Result<()> {
        let name = self.name.as_bytes_with_nul();
        sref.bind_device(Some(name))
            .map_err(Error::BindDeviceSetDeviceError)
    }

    /// Windows: names the interface for unicast sends (IP_UNICAST_IF takes the
    /// index in network byte order, IPV6_UNICAST_IF in host order). An IPv6
    /// socket also gets the IPv4 option, for IPv4-mapped traffic on a dual-stack
    /// socket; that one may be refused on an IPv6-only socket.
    #[cfg(windows)]
    pub fn bind_sref(&self, sref: &socket2::Socket, is_v6: bool) -> crate::Result<()> {
        use std::os::windows::io::AsRawSocket;
        use windows_sys::Win32::Networking::WinSock::{
            IP_UNICAST_IF, IPPROTO_IP, IPPROTO_IPV6, IPV6_UNICAST_IF, SOCKET, setsockopt,
        };

        let socket = sref.as_raw_socket() as SOCKET;
        let set = |level: i32, option: i32, value: u32| -> std::io::Result<()> {
            let r = unsafe {
                setsockopt(
                    socket,
                    level,
                    option,
                    (&value as *const u32).cast(),
                    std::mem::size_of::<u32>() as i32,
                )
            };
            if r == 0 {
                Ok(())
            } else {
                Err(std::io::Error::last_os_error())
            }
        };
        let index = self.index.get();
        if is_v6 {
            set(IPPROTO_IPV6, IPV6_UNICAST_IF, index).map_err(Error::BindDeviceSetDeviceError)?;
            let _ = set(IPPROTO_IP, IP_UNICAST_IF, index.to_be());
        } else {
            set(IPPROTO_IP, IP_UNICAST_IF, index.to_be())
                .map_err(Error::BindDeviceSetDeviceError)?;
        }
        Ok(())
    }
}

impl FromStr for BindDevice {
    type Err = crate::Error;

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        Self::new_from_name(s)
    }
}
