//! The Windows interface binding in third_party/librqbit-dualstack-sockets.
//! Everything here stays on this PC: the one outside address used is
//! TEST-NET-3 (RFC 5737), which is never routed.
use std::net::{IpAddr, SocketAddr};
use std::time::Duration;

use librqbit_dualstack_sockets::{BindDevice, BindOpts, ConnectOpts, UdpSocket, tcp_connect};

fn loopback_name() -> String {
    torrent::net::adapters().unwrap().into_iter().find(|a| a.loopback).expect("loopback adapter").name
}

/// Held to the loopback interface, a connection to an outside address must be
/// refused at once: without the binding Windows would send it out the default
/// route (and it would time out, TEST-NET goes nowhere).
#[tokio::test]
async fn loopback_bound_connection_cannot_leave() {
    let lo = BindDevice::new_from_name(&loopback_name()).unwrap();
    let target: SocketAddr = "203.0.113.1:80".parse().unwrap();
    let opts = ConnectOpts { bind_device: Some(&lo), ..Default::default() };
    match tokio::time::timeout(Duration::from_secs(5), tcp_connect(target, opts)).await {
        Ok(Err(e)) => println!("refused, as it should be: {e:#}"),
        Ok(Ok(_)) => panic!("connected to an outside address through the loopback"),
        Err(_) => panic!("timed out: the connection attempt left the PC"),
    }
}

/// UDP from a loopback-held socket to an outside address must not be sent.
#[tokio::test]
async fn loopback_bound_udp_cannot_leave() {
    let lo = BindDevice::new_from_name(&loopback_name()).unwrap();
    let sock = UdpSocket::bind_udp("[::]:0".parse().unwrap(), BindOpts { device: Some(&lo), ..Default::default() }).unwrap();
    assert_eq!(sock.bind_addr().ip(), IpAddr::from([127, 0, 0, 1]));
    let r = sock.socket().send_to(b"x", "203.0.113.1:9").await;
    println!("send_to outside from a loopback-held socket: {r:?}");
    assert!(r.is_err(), "Windows accepted the datagram for sending");
}

/// For every interface that is up: connections and UDP sockets held to it use
/// its own address.
#[tokio::test]
async fn bound_sockets_use_the_interface_address() {
    let mut checked = 0;
    for a in torrent::net::adapters().unwrap().into_iter().filter(|a| a.usable()) {
        let bd = BindDevice::new_from_name(&a.name).unwrap();
        let ip = a.v4.first().map(|v| IpAddr::V4(*v)).unwrap_or_else(|| IpAddr::V6(a.v6[0]));
        let listener = tokio::net::TcpListener::bind((ip, 0)).await.unwrap();
        let to = listener.local_addr().unwrap();
        let opts = ConnectOpts { bind_device: Some(&bd), ..Default::default() };
        let (c, s) = tokio::join!(tcp_connect(to, opts), listener.accept());
        let c = c.unwrap_or_else(|e| panic!("{}: {e:#}", a.name));
        let (_s, peer) = s.unwrap();
        assert_eq!(c.local_addr().unwrap().ip(), ip, "{}", a.name);
        assert_eq!(peer.ip(), ip, "{}", a.name);
        let udp = UdpSocket::bind_udp("[::]:0".parse().unwrap(), BindOpts { device: Some(&bd), ..Default::default() }).unwrap();
        assert_eq!(udp.bind_addr().ip(), ip, "{}", a.name);
        println!("{} ({}): bound to {ip}", a.name, a.description);
        checked += 1;
    }
    assert!(checked >= 1);
}

#[test]
fn unknown_interface_is_an_error() {
    assert!(BindDevice::new_from_name("No Such Adapter 1234").is_err());
}
