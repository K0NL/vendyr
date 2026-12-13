//! NAT-PMP (RFC 6886): asking a VPN's gateway to forward a port to this PC,
//! so peers can connect in, not only out. Proton VPN offers it on its P2P
//! servers. Requests leave from the VPN adapter's own address, so they can
//! only go through the VPN.

use std::net::{Ipv4Addr, SocketAddr, UdpSocket};
use std::time::Duration;

use anyhow::{Context, Result, bail};

pub const PORT: u16 = 5351;
/// Proton's VPN gateway for WireGuard connections (their port forwarding guide).
pub const PROTON_GATEWAY: Ipv4Addr = Ipv4Addr::new(10, 2, 0, 1);

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Mapping {
    pub external_port: u16,
    pub lifetime: u32,
}

fn result_text(code: u16) -> &'static str {
    match code {
        1 => "unsupported version",
        2 => "refused (port forwarding may be off for this server or this account)",
        3 => "the gateway's network failed",
        4 => "the gateway is out of ports",
        5 => "unsupported request",
        _ => "unknown error",
    }
}

/// One mapping request, retried as RFC 6886 says (250 ms, then doubling).
pub fn request(gateway: SocketAddr, local: Ipv4Addr, tcp: bool, internal_port: u16, external_port: u16, lifetime: u32) -> Result<Mapping> {
    request_with(gateway, local, tcp, internal_port, external_port, lifetime, 4)
}

fn request_with(
    gateway: SocketAddr,
    local: Ipv4Addr,
    tcp: bool,
    internal_port: u16,
    external_port: u16,
    lifetime: u32,
    attempts: u32,
) -> Result<Mapping> {
    let sock = UdpSocket::bind((local, 0)).with_context(|| format!("bind to {local}"))?;
    sock.connect(gateway).with_context(|| format!("reach {gateway}"))?;
    let op = if tcp { 2u8 } else { 1 };
    let mut req = [0u8; 12];
    req[1] = op;
    req[4..6].copy_from_slice(&internal_port.to_be_bytes());
    req[6..8].copy_from_slice(&external_port.to_be_bytes());
    req[8..12].copy_from_slice(&lifetime.to_be_bytes());
    let mut wait = Duration::from_millis(250);
    for _ in 0..attempts {
        sock.send(&req)?;
        sock.set_read_timeout(Some(wait))?;
        let mut buf = [0u8; 16];
        match sock.recv(&mut buf) {
            Ok(n) if n >= 16 && buf[0] == 0 && buf[1] == 128 + op => {
                let code = u16::from_be_bytes([buf[2], buf[3]]);
                if code != 0 {
                    bail!("port forwarding {} ({code})", result_text(code));
                }
                return Ok(Mapping {
                    external_port: u16::from_be_bytes([buf[10], buf[11]]),
                    lifetime: u32::from_be_bytes([buf[12], buf[13], buf[14], buf[15]]),
                });
            }
            Ok(_) => {}
            Err(e) if matches!(e.kind(), std::io::ErrorKind::WouldBlock | std::io::ErrorKind::TimedOut) => wait *= 2,
            // Windows reports a closed UDP port as a reset.
            Err(e) if e.kind() == std::io::ErrorKind::ConnectionReset => bail!("the VPN's gateway doesn't offer port forwarding"),
            Err(e) => return Err(e.into()),
        }
    }
    bail!("the VPN's gateway didn't answer: port forwarding may be off for this server")
}

/// Proton's way (their guide: `natpmpc -a 1 0 udp 60` and `... tcp 60`): ask
/// for any port, on UDP and on TCP, for 60 s. The port Proton gives is the
/// one to listen on. Ask again before the 60 s are up to keep it.
pub fn proton(gateway: Ipv4Addr, local: Ipv4Addr) -> Result<u16> {
    proton_at(SocketAddr::from((gateway, PORT)), local)
}

fn proton_at(gateway: SocketAddr, local: Ipv4Addr) -> Result<u16> {
    let udp = request(gateway, local, false, 0, 1, 60)?;
    let tcp = request(gateway, local, true, 0, 1, 60)?;
    if tcp.external_port == 0 {
        bail!("the gateway gave no port");
    }
    let _ = udp;
    Ok(tcp.external_port)
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A fake gateway on 127.0.0.1: answers every request with `port`, or
    /// with error `code`.
    fn gateway(port: u16, code: u16) -> SocketAddr {
        let s = UdpSocket::bind("127.0.0.1:0").unwrap();
        let addr = s.local_addr().unwrap();
        std::thread::spawn(move || {
            let mut buf = [0u8; 64];
            while let Ok((n, from)) = s.recv_from(&mut buf) {
                assert_eq!(n, 12);
                let mut r = [0u8; 16];
                r[1] = 128 + buf[1];
                r[2..4].copy_from_slice(&code.to_be_bytes());
                r[8..10].copy_from_slice(&buf[4..6]);
                r[10..12].copy_from_slice(&port.to_be_bytes());
                r[12..16].copy_from_slice(&buf[8..12]);
                s.send_to(&r, from).unwrap();
            }
        });
        addr
    }

    #[test]
    fn gets_a_port() {
        let gw = gateway(34613, 0);
        assert_eq!(proton_at(gw, Ipv4Addr::LOCALHOST).unwrap(), 34613);
        let m = request(gw, Ipv4Addr::LOCALHOST, true, 0, 1, 60).unwrap();
        assert_eq!(m, Mapping { external_port: 34613, lifetime: 60 });
    }

    #[test]
    fn says_why_it_was_refused() {
        let gw = gateway(0, 2);
        let e = proton_at(gw, Ipv4Addr::LOCALHOST).unwrap_err();
        assert!(format!("{e:#}").contains("refused"), "{e:#}");
    }

    #[test]
    fn no_gateway_is_an_error_not_a_hang() {
        // A closed port on this PC: Windows answers with a reset at once.
        let closed = UdpSocket::bind("127.0.0.1:0").unwrap().local_addr().unwrap();
        let start = std::time::Instant::now();
        let e = request_with(closed, Ipv4Addr::LOCALHOST, true, 0, 1, 60, 2).unwrap_err();
        println!("{e:#} after {:?}", start.elapsed());
        assert!(start.elapsed() < Duration::from_secs(3));
    }
}
