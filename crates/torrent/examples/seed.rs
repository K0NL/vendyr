//! Seeds one file on 127.0.0.1 for VRV's end-to-end tests: nothing leaves this
//! PC (no DHT, no trackers, no LSD, no UPnP).
//!
//!   cargo run -p torrent --release --example seed -- <file> <out.torrent> [KiB/s]
//!
//! Writes the .torrent, prints "seeding on 127.0.0.1:<port>" and runs until
//! stopped. The optional upload limit makes a download slow enough to watch
//! while it is still downloading.
use std::num::NonZeroU32;
use std::path::PathBuf;

use librqbit::limits::LimitsConfig;
use librqbit::{AddTorrent, AddTorrentOptions, ListenerOptions, Session, SessionOptions};

#[tokio::main]
async fn main() -> anyhow::Result<()> {
    let mut args = std::env::args().skip(1);
    let file = PathBuf::from(args.next().expect("usage: seed <file> <out.torrent> [KiB/s]"));
    let out = PathBuf::from(args.next().expect("usage: seed <file> <out.torrent> [KiB/s]"));
    let limit = args.next().and_then(|v| v.parse::<u32>().ok()).and_then(|k| NonZeroU32::new(k * 1024));
    // A folder becomes a torrent of several files; rqbit then reads them from
    // the folder itself (their paths in the torrent start below it).
    let dir = if file.is_dir() { file.clone() } else { file.parent().expect("file has a folder").to_path_buf() };

    let spawner = librqbit::spawn_utils::BlockingSpawner::new(2);
    let created = librqbit::create_torrent(
        &file,
        librqbit::CreateTorrentOptions { name: None, trackers: vec![], piece_length: Some(1 << 20) },
        &spawner,
    )
    .await?;
    let bytes = created.as_bytes()?;
    std::fs::write(&out, &bytes)?;

    let session = Session::new_with_opts(
        dir.clone(),
        SessionOptions {
            dht: None,
            disable_local_service_discovery: true,
            listen: Some(ListenerOptions { listen_addr: "127.0.0.1:0".parse()?, ..Default::default() }),
            ratelimits: LimitsConfig { upload_bps: limit, download_bps: None },
            ..Default::default()
        },
    )
    .await?;
    let handle = session
        .add_torrent(
            AddTorrent::TorrentFileBytes(bytes),
            Some(AddTorrentOptions { output_folder: Some(dir.to_string_lossy().into_owned()), overwrite: true, ..Default::default() }),
        )
        .await?
        .into_handle()
        .expect("added");
    handle.wait_until_completed().await?;
    println!("seeding on {}", session.listen_addr().expect("listening"));
    println!("torrent: {}", out.display());
    std::future::pending::<()>().await;
    Ok(())
}
