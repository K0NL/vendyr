# Patched crates

VRV's torrent engine (`crates/torrent`) is [rqbit](https://github.com/ikatson/rqbit) by Igor Katson, Apache-2.0. Two of its crates are copied here from crates.io with changes. The workspace's `Cargo.toml` uses them in place of the crates.io versions (`[patch.crates-io]`). Each keeps its own licence (`LICENSE` in its folder), and VRV's changes to them are under that licence too.

## librqbit-dualstack-sockets 0.7.0

Upstream can't hold a socket to one network interface on Windows (it returns "binding to device is not supported on your OS"). VRV adds that, to keep all torrent traffic on a VPN's adapter.

| File | Change |
|---|---|
| `src/bind_device.rs` | `BindDevice::new_from_name` finds the interface by the name Windows shows for it (its FriendlyName, e.g. "ProtonVPN") and remembers its addresses. `bind_sref` sets `IP_UNICAST_IF` / `IPV6_UNICAST_IF`. New: `local_ip`, `replace_unspecified`. |
| `src/connect.rs` | With a bind device, an outgoing TCP connection is bound to the interface's own address before it connects. An interface without an address of the peer's family refuses the connection instead of letting Windows route it elsewhere. |
| `src/socket.rs` | With a bind device, listening and UDP sockets bind to the interface's own address instead of `0.0.0.0` / `[::]`. |
| `Cargo.toml` | The `windows-sys` dependency for the socket options. |

Why it holds: Windows sends by the strong host model, so a socket bound to an address can leave only through the interface that owns it, and stops working once that address is gone (a VPN that disconnects). `crates/torrent/tests/bind.rs` checks this on this PC: held to the loopback adapter, a connection or datagram to an outside address is refused at once instead of going out.

## librqbit 9.1.0

Copied without `webui/` (the web interface feature, unused) and `resources/` (test files).

| File | Change |
|---|---|
| `src/bound_http.rs` (new), `src/session.rs`, `src/lib.rs` | On Windows, rqbit's HTTP client (HTTP trackers, links to .torrent files) ignored the bind device. It now binds to the interface's address and resolves host names to that address family only. An HTTP tracker given as an IP address of the other family is skipped, because a connection to it would leave unbound. |
