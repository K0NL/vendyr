//! The torrent engine: one rqbit session inside VRV, on its own tokio runtime.
//! Every method blocks the calling thread (VRV calls them from worker threads,
//! never from the UI thread for the slow ones: `resolve` and `add`).

use std::collections::HashSet;
use std::net::{Ipv4Addr, Ipv6Addr, SocketAddr};
use std::num::NonZeroU32;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

use anyhow::{Context, Result, bail};
use librqbit::api::TorrentIdOrHash;
use librqbit::dht::DhtPersistenceConfig;
use librqbit::limits::LimitsConfig;
use librqbit::{
    AddTorrent, AddTorrentOptions, AddTorrentResponse, DhtSessionConfig, ListenerMode,
    ListenerOptions, ManagedTorrent, Session, SessionOptions, SessionPersistenceConfig,
    TorrentStatsState,
};

/// How the engine runs. Changing `interface`, `listen_port` or `dht` needs a
/// restart (a new `Engine`); limits and seeding change live.
#[derive(Clone, Debug)]
pub struct Config {
    /// Where downloads go (VRV's "VRV Downloads" folder).
    pub download_dir: PathBuf,
    /// rqbit's own state: the torrent list, resume data, DHT nodes.
    pub state_dir: PathBuf,
    /// Hold all torrent traffic to this network interface, by the name Windows
    /// shows (e.g. "ProtonVPN"). None: any interface. The engine refuses to
    /// start when the interface isn't up, rather than fall back to another.
    pub interface: Option<String>,
    /// Port for incoming connections from peers. None: one the system picks.
    pub listen_port: Option<u16>,
    /// KiB/s, None for no limit.
    pub upload_limit_kib: Option<u32>,
    pub download_limit_kib: Option<u32>,
    /// Keep uploading finished torrents while VRV is open. Off: a torrent is
    /// paused as soon as its wanted files are complete.
    pub seed: bool,
    /// Find peers through the DHT (normally on; tests switch it off).
    pub dht: bool,
}

impl Config {
    pub fn new(download_dir: PathBuf, state_dir: PathBuf) -> Self {
        Self {
            download_dir,
            state_dir,
            interface: None,
            listen_port: None,
            upload_limit_kib: None,
            download_limit_kib: None,
            seed: true,
            dht: true,
        }
    }
}

/// A torrent's identity inside this session.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct Id(pub usize);

/// A torrent's details, read before anything is downloaded (see `resolve`).
#[derive(Clone, Debug)]
pub struct Listing {
    pub info_hash: String,
    pub name: String,
    pub files: Vec<FileEntry>,
    /// Peers that answered while the details were fetched; `add` starts with
    /// them. Tests add their own.
    pub peers: Vec<SocketAddr>,
    torrent: bytes::Bytes,
}

impl Listing {
    /// A listing with file details only, for tests of code that chooses files.
    #[doc(hidden)]
    pub fn for_test(files: Vec<FileEntry>) -> Self {
        Self { info_hash: String::new(), name: "test".into(), files, peers: Vec::new(), torrent: bytes::Bytes::new() }
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct FileEntry {
    /// The file's index in the torrent (what `add` and `stream` take).
    pub index: usize,
    /// Path inside the torrent, e.g. "Show S1\Show - 01.mkv".
    pub path: String,
    pub len: u64,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum State {
    /// Checking data already on disk.
    Checking,
    Downloading,
    /// Wanted files complete, still uploading.
    Seeding,
    Paused,
    Error(String),
}

#[derive(Clone, Debug)]
pub struct Status {
    pub id: Id,
    pub info_hash: String,
    pub name: String,
    pub state: State,
    /// Bytes of the wanted files that are downloaded and checked.
    pub done: u64,
    /// Bytes of the wanted files.
    pub total: u64,
    pub down_bps: u64,
    pub up_bps: u64,
    /// Peers connected now.
    pub peers: u32,
    /// Peers known (connected or not).
    pub peers_seen: u32,
    pub uploaded: u64,
    /// The folder the torrent's files are in.
    pub folder: PathBuf,
    pub files: Vec<FileStatus>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct FileStatus {
    pub index: usize,
    pub path: String,
    pub len: u64,
    /// Bytes downloaded and checked.
    pub done: u64,
    pub wanted: bool,
}

impl Status {
    pub fn finished(&self) -> bool {
        self.total > 0 && self.done >= self.total
    }

    /// Where file `index` is (or will be) on disk.
    pub fn file_path(&self, index: usize) -> Option<PathBuf> {
        self.files.iter().find(|f| f.index == index).map(|f| self.folder.join(&f.path))
    }
}

pub struct Engine {
    // Declared before `rt`: dropped first, while the runtime still runs.
    session: Arc<Session>,
    server: crate::stream::Server,
    seed: Arc<AtomicBool>,
    interface: Option<String>,
    rt: tokio::runtime::Runtime,
}

fn bps(kib: Option<u32>) -> Option<NonZeroU32> {
    kib.and_then(|k| NonZeroU32::new(k.saturating_mul(1024)))
}

impl Engine {
    pub fn start(cfg: &Config) -> Result<Engine> {
        std::fs::create_dir_all(&cfg.download_dir)
            .with_context(|| format!("create {}", cfg.download_dir.display()))?;
        std::fs::create_dir_all(cfg.state_dir.join("session"))
            .with_context(|| format!("create {}", cfg.state_dir.display()))?;

        let adapter = match &cfg.interface {
            Some(name) => Some(
                crate::net::find(name)
                    .filter(|a| a.usable())
                    .with_context(|| format!("network interface {name:?} is not connected"))?,
            ),
            None => None,
        };
        // An interface without IPv6 can't carry it: say so to rqbit instead of
        // letting every IPv6 attempt fail.
        let ipv4_only = adapter.as_ref().is_some_and(|a| a.v6.is_empty());
        let bound = cfg.interface.is_some();
        let port = cfg.listen_port.unwrap_or(0);

        let rt = tokio::runtime::Builder::new_multi_thread()
            .worker_threads(4)
            .thread_name("vrv-torrent")
            .enable_all()
            .build()
            .context("start the torrent runtime")?;

        let opts = SessionOptions {
            dht: cfg.dht.then(|| DhtSessionConfig {
                bootstrap_addrs: None,
                // The same number as the TCP port: one forwarded port serves both.
                port: cfg.listen_port,
                persistence: Some(DhtPersistenceConfig {
                    dump_interval: None,
                    config_filename: Some(cfg.state_dir.join("dht.json")),
                }),
            }),
            bind_device_name: cfg.interface.clone(),
            fastresume: true,
            persistence: Some(SessionPersistenceConfig::Json {
                folder: Some(cfg.state_dir.join("session")),
            }),
            listen: Some(ListenerOptions {
                // rqbit's own default; its uTP listener is still experimental.
                mode: ListenerMode::TcpOnly,
                listen_addr: if ipv4_only {
                    (Ipv4Addr::UNSPECIFIED, port).into()
                } else {
                    (Ipv6Addr::UNSPECIFIED, port).into()
                },
                // UPnP asks the home router to forward a port to this PC's own
                // address: never while traffic is held to a VPN.
                enable_upnp_port_forwarding: !bound,
                ipv4_only,
                ..Default::default()
            }),
            // Local Service Discovery announces on the home network.
            disable_local_service_discovery: bound,
            ratelimits: LimitsConfig {
                upload_bps: bps(cfg.upload_limit_kib),
                download_bps: bps(cfg.download_limit_kib),
            },
            // Each open stream holds one of these for as long as it is open
            // (rqbit's default is 8): playback, the subtitle scan and their
            // reconnects can hold several at once.
            runtime_worker_threads: Some(16),
            ipv4_only,
            ..Default::default()
        };
        let session = rt
            .block_on(Session::new_with_opts(cfg.download_dir.clone(), opts))
            .context("start the torrent session")?;

        let server = crate::stream::Server::start(&rt, Arc::downgrade(&session))?;
        let engine = Engine {
            session,
            server,
            seed: Arc::new(AtomicBool::new(cfg.seed)),
            interface: cfg.interface.clone(),
            rt,
        };
        engine.spawn_seed_policy();
        Ok(engine)
    }

    /// The interface traffic is held to, if any.
    pub fn interface(&self) -> Option<&str> {
        self.interface.as_deref()
    }

    /// The address peers can connect to (the port to forward).
    pub fn listen_addr(&self) -> Option<SocketAddr> {
        self.session.listen_addr()
    }

    pub fn set_limits(&self, upload_kib: Option<u32>, download_kib: Option<u32>) {
        self.session.ratelimits.set_upload_bps(bps(upload_kib));
        self.session.ratelimits.set_download_bps(bps(download_kib));
    }

    pub fn set_seeding(&self, on: bool) {
        self.seed.store(on, Ordering::Relaxed);
    }

    /// With seeding off, pause each torrent once its wanted files are complete.
    fn spawn_seed_policy(&self) {
        let session = Arc::downgrade(&self.session);
        let seed = self.seed.clone();
        self.rt.spawn(async move {
            loop {
                tokio::time::sleep(Duration::from_secs(2)).await;
                let Some(session) = session.upgrade() else { return };
                if seed.load(Ordering::Relaxed) {
                    continue;
                }
                let done: Vec<Arc<ManagedTorrent>> = session.with_torrents(|it| {
                    it.filter(|(_, h)| {
                        let s = h.stats();
                        matches!(s.state, TorrentStatsState::Live) && s.finished
                    })
                    .map(|(_, h)| h.clone())
                    .collect()
                });
                for h in done {
                    let _ = session.pause(&h).await;
                }
            }
        });
    }

    /// Reads a torrent's details without downloading it: `source` is a magnet
    /// link, an http(s) link to a .torrent, an info hash, or a .torrent file on
    /// this PC. For a magnet the details come from peers, so this can take a
    /// while; `cancel` stops waiting.
    pub fn resolve(&self, source: &str, timeout: Duration, cancel: &AtomicBool) -> Result<Listing> {
        let source = source.trim();
        let add = if Path::new(source).is_file() {
            AddTorrent::from_local_filename(source)?
        } else {
            AddTorrent::from_url(source)
        };
        let opts = AddTorrentOptions { list_only: true, ..Default::default() };
        let session = &self.session;
        let response = self.rt.block_on(async move {
            let work = tokio::time::timeout(timeout, session.add_torrent(add, Some(opts)));
            let stop = async {
                while !cancel.load(Ordering::Relaxed) {
                    tokio::time::sleep(Duration::from_millis(100)).await;
                }
            };
            tokio::select! {
                r = work => r.map_err(|_| anyhow::anyhow!("no peer sent the torrent's details within {} s", timeout.as_secs()))?,
                _ = stop => bail!("cancelled"),
            }
        })?;
        match response {
            AddTorrentResponse::ListOnly(l) => {
                let files = l
                    .info
                    .iter_file_details()
                    .enumerate()
                    .filter(|(_, f)| !f.attrs().padding)
                    .map(|(index, f)| FileEntry {
                        index,
                        path: f.filename.to_pathbuf().to_string_lossy().into_owned(),
                        len: f.len,
                    })
                    .collect();
                Ok(Listing {
                    info_hash: l.info_hash.as_string(),
                    name: l.info.name().map(|n| n.into_owned()).unwrap_or_else(|| l.info_hash.as_string()),
                    files,
                    peers: l.seen_peers,
                    torrent: l.torrent_bytes,
                })
            }
            AddTorrentResponse::AlreadyManaged(_, h) | AddTorrentResponse::Added(_, h) => {
                let st = status_of(h.id(), &h);
                let torrent = h.with_metadata(|m| m.torrent_bytes.clone())?;
                Ok(Listing {
                    info_hash: st.info_hash,
                    name: st.name,
                    files: st
                        .files
                        .into_iter()
                        .map(|f| FileEntry { index: f.index, path: f.path, len: f.len })
                        .collect(),
                    peers: Vec::new(),
                    torrent,
                })
            }
        }
    }

    /// Starts downloading `files` (indexes from the listing). A torrent already
    /// here gets them added to the files it wants. `folder`: where its files
    /// go, their paths in the torrent below it (None: the download folder,
    /// plus a folder named after the torrent when it has several files).
    pub fn add(&self, listing: &Listing, files: &[usize], folder: Option<&Path>) -> Result<Id> {
        if files.is_empty() {
            bail!("no files chosen");
        }
        let opts = AddTorrentOptions {
            only_files: Some(files.to_vec()),
            output_folder: folder.map(|f| f.to_string_lossy().into_owned()),
            // Lets rqbit pick up files already on disk (it checks them).
            overwrite: true,
            initial_peers: (!listing.peers.is_empty()).then(|| listing.peers.clone()),
            ..Default::default()
        };
        let session = &self.session;
        let add = AddTorrent::TorrentFileBytes(listing.torrent.clone());
        self.rt.block_on(async move {
            match session.add_torrent(add, Some(opts)).await? {
                AddTorrentResponse::Added(id, _) => Ok(Id(id)),
                AddTorrentResponse::AlreadyManaged(id, h) => {
                    let all = h.with_metadata(|m| (0..m.file_infos.len()).collect::<Vec<_>>())?;
                    let mut wanted: HashSet<usize> = h.only_files().unwrap_or(all).into_iter().collect();
                    wanted.extend(files.iter().copied());
                    session.update_only_files(&h, &wanted).await?;
                    if h.is_paused() {
                        session.unpause(&h).await?;
                    }
                    Ok(Id(id))
                }
                AddTorrentResponse::ListOnly(_) => bail!("unexpected list-only response"),
            }
        })
    }

    /// The address Veyra plays file `file` of torrent `id` from, also while it
    /// downloads (see stream.rs).
    pub fn stream_url(&self, id: Id, file: usize) -> Result<String> {
        let name = self.file_name(id, file)?;
        Ok(self.server.url(id.0, file, &name))
    }

    fn file_name(&self, id: Id, file: usize) -> Result<String> {
        self.handle(id)?
            .with_metadata(|m| m.file_infos.get(file).map(|f| f.relative_filename.to_string_lossy().into_owned()))?
            .with_context(|| format!("torrent {} has no file {file}", id.0))
    }

    /// Waits until the start and the end of a file are downloaded: the player
    /// reads both when it opens a file (headers, fonts, the seek index), and
    /// would give up on a slow start. Reading them also moves those pieces to
    /// the front of the queue. Progress: `status`.
    pub fn prepare(&self, id: Id, file: usize, timeout: Duration, cancel: &AtomicBool) -> Result<()> {
        use tokio::io::AsyncSeekExt;
        const HEAD: u64 = 8 << 20;
        const TAIL: u64 = 4 << 20;
        let h = self.handle(id)?;
        let len = h
            .with_metadata(|m| m.file_infos.get(file).map(|f| f.len))?
            .with_context(|| format!("torrent {} has no file {file}", id.0))?;
        self.rt.block_on(async move {
            let work = async {
                let mut s = h.clone().stream(file).await?;
                let mut buf = vec![0u8; 256 * 1024];
                skip(&mut s, &mut buf, len.min(HEAD)).await?;
                let tail = len.min(TAIL);
                s.seek(std::io::SeekFrom::Start(len - tail)).await?;
                skip(&mut s, &mut buf, tail).await?;
                Ok::<_, anyhow::Error>(())
            };
            let stop = async {
                while !cancel.load(Ordering::Relaxed) {
                    tokio::time::sleep(Duration::from_millis(100)).await;
                }
            };
            tokio::select! {
                r = tokio::time::timeout(timeout, work) => r.map_err(|_| anyhow::anyhow!("the start of the file didn't arrive within {} s", timeout.as_secs()))?,
                _ = stop => bail!("cancelled"),
            }
        })
    }

    /// Replaces the files a torrent wants.
    pub fn set_files(&self, id: Id, files: &[usize]) -> Result<()> {
        if files.is_empty() {
            bail!("no files chosen");
        }
        let h = self.handle(id)?;
        let wanted: HashSet<usize> = files.iter().copied().collect();
        let session = &self.session;
        self.rt.block_on(async move {
            session.update_only_files(&h, &wanted).await?;
            if h.is_paused() {
                session.unpause(&h).await?;
            }
            Ok(())
        })
    }

    pub fn torrents(&self) -> Vec<Status> {
        self.session.with_torrents(|it| it.map(|(id, h)| status_of(id, h)).collect())
    }

    pub fn status(&self, id: Id) -> Option<Status> {
        self.session.get(TorrentIdOrHash::Id(id.0)).map(|h| status_of(id.0, &h))
    }

    pub fn find(&self, info_hash: &str) -> Option<Id> {
        self.session.with_torrents(|it| {
            for (id, h) in it {
                if h.info_hash().as_string().eq_ignore_ascii_case(info_hash) {
                    return Some(Id(id));
                }
            }
            None
        })
    }

    pub fn pause(&self, id: Id) -> Result<()> {
        let h = self.handle(id)?;
        self.rt.block_on(self.session.pause(&h))
    }

    pub fn resume(&self, id: Id) -> Result<()> {
        let h = self.handle(id)?;
        self.rt.block_on(self.session.unpause(&h))
    }

    /// Pauses every torrent (the bound interface went away).
    pub fn pause_all(&self) {
        for t in self.torrents() {
            if !matches!(t.state, State::Paused) {
                let _ = self.pause(t.id);
            }
        }
    }

    /// Removes a torrent; with `delete_files`, its downloaded files too.
    pub fn remove(&self, id: Id, delete_files: bool) -> Result<()> {
        self.rt.block_on(self.session.delete(TorrentIdOrHash::Id(id.0), delete_files))
    }

    /// Pauses every torrent (rqbit saves where each one is) and stops the
    /// session: no more connections. The engine can't be used after this.
    pub fn shutdown(&self) {
        let session = self.session.clone();
        self.rt.block_on(async move {
            let _ = tokio::time::timeout(Duration::from_secs(3), session.stop()).await;
        });
    }

    pub(crate) fn handle(&self, id: Id) -> Result<Arc<ManagedTorrent>> {
        self.session.get(TorrentIdOrHash::Id(id.0)).with_context(|| format!("no torrent {}", id.0))
    }
}

/// Reads and drops `left` bytes (fewer at the end of the stream).
async fn skip<R: tokio::io::AsyncRead + Unpin>(s: &mut R, buf: &mut [u8], mut left: u64) -> std::io::Result<()> {
    use tokio::io::AsyncReadExt;
    while left > 0 {
        let want = buf.len().min(usize::try_from(left).unwrap_or(usize::MAX));
        let n = s.read(&mut buf[..want]).await?;
        if n == 0 {
            break;
        }
        left -= n as u64;
    }
    Ok(())
}

fn status_of(id: usize, h: &Arc<ManagedTorrent>) -> Status {
    let st = h.stats();
    let wanted: Option<HashSet<usize>> = h.only_files().map(|v| v.into_iter().collect());
    let files = h
        .with_metadata(|m| {
            m.file_infos
                .iter()
                .enumerate()
                .filter(|(_, f)| !f.attrs.padding)
                .map(|(index, f)| FileStatus {
                    index,
                    path: f.relative_filename.to_string_lossy().into_owned(),
                    len: f.len,
                    done: st.file_progress.get(index).copied().unwrap_or(0),
                    wanted: wanted.as_ref().is_none_or(|w| w.contains(&index)),
                })
                .collect::<Vec<_>>()
        })
        .unwrap_or_default();
    let state = match st.state {
        TorrentStatsState::Initializing { .. } => State::Checking,
        TorrentStatsState::Live if st.finished => State::Seeding,
        TorrentStatsState::Live => State::Downloading,
        TorrentStatsState::Paused => State::Paused,
        TorrentStatsState::Error => State::Error(st.error.clone().unwrap_or_else(|| "error".into())),
    };
    let (down_bps, up_bps, peers, peers_seen) = match &st.live {
        Some(l) => (
            l.download_speed.as_bytes(),
            l.upload_speed.as_bytes(),
            l.snapshot.peer_stats.live,
            l.snapshot.peer_stats.seen,
        ),
        None => (0, 0, 0, 0),
    };
    let info_hash = h.info_hash().as_string();
    Status {
        id: Id(id),
        name: h.name().unwrap_or_else(|| info_hash.clone()),
        info_hash,
        state,
        done: st.progress_bytes,
        total: st.total_bytes,
        down_bps,
        up_bps,
        peers,
        peers_seen,
        uploaded: st.uploaded_bytes,
        folder: h.output_folder().to_path_buf(),
        files,
    }
}
