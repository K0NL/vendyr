//! The engine end to end without the internet: a seeder session and VRV's
//! engine on this PC, the engine held to the loopback interface (the Windows
//! binding patch carrying real rqbit traffic). No DHT, no trackers.
use std::path::{Path, PathBuf};
use std::sync::atomic::AtomicBool;
use std::time::{Duration, Instant};

use librqbit::{AddTorrent, AddTorrentOptions, ListenerOptions, Session, SessionOptions};
use torrent::{Config, Engine, State};

pub fn temp_dir(tag: &str) -> PathBuf {
    let d = std::env::temp_dir().join(format!("vrv-torrent-{tag}-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&d);
    std::fs::create_dir_all(&d).unwrap();
    d
}

/// Deterministic bytes that don't compress or repeat.
pub fn test_bytes(len: usize) -> Vec<u8> {
    let mut x: u64 = 0x9E37_79B9_7F4A_7C15;
    (0..len)
        .map(|_| {
            x ^= x << 13;
            x ^= x >> 7;
            x ^= x << 17;
            (x >> 24) as u8
        })
        .collect()
}

pub struct Seeder {
    pub rt: tokio::runtime::Runtime,
    pub session: std::sync::Arc<Session>,
    pub torrent_file: PathBuf,
    pub data: Vec<u8>,
}

/// A torrent of one file, seeded on 127.0.0.1.
pub fn seeder(dir: &Path, name: &str, len: usize) -> Seeder {
    let data = test_bytes(len);
    let file = dir.join(name);
    std::fs::write(&file, &data).unwrap();
    let rt = tokio::runtime::Runtime::new().unwrap();
    let (session, torrent_file) = rt.block_on(async {
        let spawner = librqbit::spawn_utils::BlockingSpawner::new(1);
        let created = librqbit::create_torrent(
            &file,
            librqbit::CreateTorrentOptions { name: None, trackers: vec![], piece_length: Some(256 * 1024) },
            &spawner,
        )
        .await
        .unwrap();
        let bytes = created.as_bytes().unwrap();
        let torrent_file = dir.join(format!("{name}.torrent"));
        std::fs::write(&torrent_file, &bytes).unwrap();
        let session = Session::new_with_opts(
            dir.to_path_buf(),
            SessionOptions {
                dht: None,
                disable_local_service_discovery: true,
                listen: Some(ListenerOptions { listen_addr: "127.0.0.1:0".parse().unwrap(), ..Default::default() }),
                ..Default::default()
            },
        )
        .await
        .unwrap();
        let h = session
            .add_torrent(
                AddTorrent::TorrentFileBytes(bytes),
                Some(AddTorrentOptions { output_folder: Some(dir.to_string_lossy().into_owned()), overwrite: true, ..Default::default() }),
            )
            .await
            .unwrap()
            .into_handle()
            .unwrap();
        h.wait_until_completed().await.unwrap();
        (session, torrent_file)
    });
    Seeder { rt, session, torrent_file, data }
}

pub fn loopback() -> String {
    torrent::net::adapters().unwrap().into_iter().find(|a| a.loopback).unwrap().name
}

pub fn engine(tag: &str) -> (Engine, PathBuf) {
    let root = temp_dir(tag);
    let mut cfg = Config::new(root.join("downloads"), root.join("state"));
    cfg.interface = Some(loopback());
    cfg.dht = false;
    (Engine::start(&cfg).unwrap(), root)
}

#[test]
fn downloads_from_a_local_seeder_through_the_bound_interface() {
    let seed_dir = temp_dir("seed");
    let s = seeder(&seed_dir, "clip.bin", 6 * 1024 * 1024 + 12345);
    let (engine, root) = engine("leech");

    let mut listing = engine.resolve(&s.torrent_file.to_string_lossy(), Duration::from_secs(10), &AtomicBool::new(false)).unwrap();
    assert_eq!(listing.files.len(), 1);
    assert_eq!(listing.files[0].len, s.data.len() as u64);
    listing.peers.push(s.session.listen_addr().unwrap());
    let id = engine.add(&listing, &[0], None).unwrap();

    let start = Instant::now();
    let st = loop {
        let st = engine.status(id).unwrap();
        if st.finished() {
            break st;
        }
        assert!(start.elapsed() < Duration::from_secs(60), "not finished: {st:?}");
        std::thread::sleep(Duration::from_millis(200));
    };
    println!("finished in {:?}: {st:?}", start.elapsed());
    assert!(matches!(st.state, State::Seeding));
    let path = st.file_path(0).unwrap();
    assert_eq!(std::fs::read(&path).unwrap(), s.data, "{}", path.display());

    // Removing with its files deletes the download.
    engine.remove(id, true).unwrap();
    assert!(engine.status(id).is_none());
    assert!(!path.exists());
    engine.shutdown();
    let _ = std::fs::remove_dir_all(root);
    drop(s);
    let _ = std::fs::remove_dir_all(seed_dir);
}

#[test]
fn refuses_to_start_on_an_interface_that_is_not_there() {
    let root = temp_dir("noif");
    let mut cfg = Config::new(root.join("downloads"), root.join("state"));
    cfg.interface = Some("No Such Adapter 1234".into());
    cfg.dht = false;
    let e = Engine::start(&cfg).err().expect("must not start");
    println!("{e:#}");
    let _ = std::fs::remove_dir_all(root);
}

/// A plain HTTP/1.1 exchange on one connection: (status, head, body).
fn http(addr: &str, request: &str) -> (u16, String, Vec<u8>) {
    use std::io::{Read, Write};
    let mut s = std::net::TcpStream::connect(addr).unwrap();
    s.set_read_timeout(Some(Duration::from_secs(60))).unwrap();
    s.write_all(request.as_bytes()).unwrap();
    let mut all = Vec::new();
    s.read_to_end(&mut all).unwrap();
    let split = all.windows(4).position(|w| w == b"\r\n\r\n").expect("response head");
    let head = String::from_utf8_lossy(&all[..split]).into_owned();
    let code = head.split_whitespace().nth(1).unwrap().parse().unwrap();
    (code, head, all[split + 4..].to_vec())
}

fn get(url: &str, range: Option<&str>) -> (u16, String, Vec<u8>) {
    let rest = url.strip_prefix("http://").unwrap();
    let (addr, path) = rest.split_at(rest.find('/').unwrap());
    let range = range.map(|r| format!("Range: {r}\r\n")).unwrap_or_default();
    http(addr, &format!("GET {path} HTTP/1.1\r\nHost: {addr}\r\n{range}Connection: close\r\n\r\n"))
}

#[test]
fn streams_a_file_while_it_downloads() {
    let seed_dir = temp_dir("seed2");
    let s = seeder(&seed_dir, "[Test] Clip - 01 (1080p).mkv", 9 * 1024 * 1024 + 777);
    let root = temp_dir("stream");
    let mut cfg = Config::new(root.join("downloads"), root.join("state"));
    cfg.interface = Some(loopback());
    cfg.dht = false;
    // Slow enough that the reads below happen before the download ends.
    cfg.download_limit_kib = Some(1024);
    let engine = Engine::start(&cfg).unwrap();

    let mut listing = engine.resolve(&s.torrent_file.to_string_lossy(), Duration::from_secs(10), &AtomicBool::new(false)).unwrap();
    listing.peers.push(s.session.listen_addr().unwrap());
    let id = engine.add(&listing, &[0], None).unwrap();
    let url = engine.stream_url(id, 0).unwrap();
    println!("{url}");
    assert!(url.ends_with("/%5BTest%5D%20Clip%20-%2001%20%281080p%29.mkv"), "{url}");
    let len = s.data.len();

    // The end first: rqbit fetches what a reader waits on ahead of the rest.
    let (code, head, body) = get(&url, Some(&format!("bytes={}-", len - 200_000)));
    let st = engine.status(id).unwrap();
    println!("tail read with {} of {} bytes downloaded", st.done, st.total);
    assert!(st.done < st.total, "the download had already finished; the test proves nothing");
    assert_eq!(code, 206, "{head}");
    assert!(head.contains(&format!("Content-Range: bytes {}-{}/{len}", len - 200_000, len - 1)), "{head}");
    assert!(head.contains("Content-Type: video/x-matroska"), "{head}");
    assert_eq!(body, s.data[len - 200_000..]);

    let (code, _, body) = get(&url, Some("bytes=3000000-3999999"));
    assert_eq!(code, 206);
    assert_eq!(body, s.data[3_000_000..4_000_000]);

    let (code, head, body) = get(&url, None);
    assert_eq!(code, 200, "{head}");
    assert!(head.contains(&format!("Content-Length: {len}")), "{head}");
    assert_eq!(body, s.data);

    // Two requests on one connection (FFmpeg keeps them open).
    let rest = url.strip_prefix("http://").unwrap();
    let (addr, path) = rest.split_at(rest.find('/').unwrap());
    let (code, _, body) = http(addr, &format!(
        "HEAD {path} HTTP/1.1\r\nHost: {addr}\r\n\r\nGET {path} HTTP/1.1\r\nHost: {addr}\r\nRange: bytes=0-9\r\nConnection: close\r\n\r\n"
    ));
    assert_eq!(code, 200);
    let second = String::from_utf8_lossy(&body);
    assert!(second.starts_with("HTTP/1.1 206"), "{second}");
    assert!(body.ends_with(&s.data[..10]));

    // Refusals.
    assert_eq!(get(&url, Some(&format!("bytes={len}-"))).0, 416);
    assert_eq!(http(addr, &format!("GET {path} HTTP/1.1\r\nHost: evil.example:80\r\n\r\n")).0, 403);
    let wrong = path.replacen('/', "/x", 1);
    assert_eq!(http(addr, &format!("GET {wrong} HTTP/1.1\r\nHost: {addr}\r\n\r\n")).0, 404);

    assert!(engine.prepare(id, 0, Duration::from_secs(30), &AtomicBool::new(false)).is_ok());
    engine.shutdown();
    drop(s);
    let _ = std::fs::remove_dir_all(root);
    let _ = std::fs::remove_dir_all(seed_dir);
}

#[test]
fn saves_to_a_chosen_folder_and_remove_keeps_finished_files() {
    let seed_dir = temp_dir("seed3");
    let s = seeder(&seed_dir, "Episode 07.mkv", 3 * 1024 * 1024 + 99);
    let (engine, root) = engine("custom");
    let chosen = root.join("Elsewhere").join("My Show");
    let mut listing = engine.resolve(&s.torrent_file.to_string_lossy(), Duration::from_secs(10), &AtomicBool::new(false)).unwrap();
    listing.peers.push(s.session.listen_addr().unwrap());
    let id = engine.add(&listing, &[0], Some(&chosen)).unwrap();
    let start = Instant::now();
    let st = loop {
        let st = engine.status(id).unwrap();
        if st.finished() {
            break st;
        }
        assert!(start.elapsed() < Duration::from_secs(60), "not finished: {st:?}");
        std::thread::sleep(Duration::from_millis(200));
    };
    let path = st.file_path(0).unwrap();
    assert_eq!(path, chosen.join("Episode 07.mkv"), "saved where chosen");
    assert_eq!(std::fs::read(&path).unwrap(), s.data);
    // Remove without deleting: off the list, the finished file stays.
    engine.remove(id, false).unwrap();
    assert!(engine.status(id).is_none());
    assert_eq!(std::fs::read(&path).unwrap(), s.data);
    engine.shutdown();
    drop(s);
    let _ = std::fs::remove_dir_all(root);
    let _ = std::fs::remove_dir_all(seed_dir);
}
