//! VRV's torrent engine: rqbit (librqbit) inside the app, with every peer,
//! tracker and DHT connection held to one network interface when asked
//! (normally the VPN's; see third_party/README.md for the Windows patch).
mod engine;
pub mod http;
pub mod natpmp;
pub mod net;
mod stream;

pub use engine::{Config, Engine, FileEntry, FileStatus, Id, Listing, State, Status};
