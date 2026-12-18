//! Torrents in Vendyr: the engine from crates/torrent (rqbit, the same crate
//! VRV uses) and the search plugins from crates/search, with what the window
//! and the command line both need on top: where files go, which network
//! carries the traffic, and one running engine kept an eye on.
//!
//! The rule carried over from VRV: torrent traffic is held to one network
//! adapter. With none chosen, a connected VPN is taken; with no VPN, nothing
//! starts until the user says which network to use. If the chosen adapter
//! goes away the engine stops, and starts again when it is back.

use std::collections::HashSet;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, Weak};
use std::time::{Duration, Instant};

use crate::config::{self, Config};

const VIDEO_EXT: &[&str] = &["mkv", "mp4", "m4v", "avi", "mov", "webm", "ts", "m2ts", "wmv", "flv"];
const SUBTITLE_EXT: &[&str] = &[".ass", ".ssa", ".srt", ".vtt", ".sup"];

/// How long a magnet link may take to bring a torrent's details from peers.
pub const RESOLVE_TIMEOUT: Duration = Duration::from_secs(120);
/// Search results shown: the ones with the most seeders.
pub const MAX_HITS: usize = 100;

pub fn is_video(name: &str) -> bool {
    Path::new(name).extension().is_some_and(|x| VIDEO_EXT.contains(&x.to_string_lossy().to_lowercase().as_str()))
}

fn is_subtitle(name: &str) -> bool {
    let lower = name.to_lowercase();
    SUBTITLE_EXT.iter().any(|x| lower.ends_with(x))
}

// ------------------------------------------------------------------ places

/// Where torrents are saved: the setting, else "Torrents" in the output folder.
pub fn download_dir(cfg: &Config) -> PathBuf {
    let dir = cfg.torrent_dir.trim();
    if dir.is_empty() {
        cfg.output_path().join("Torrents")
    } else {
        config::resolve_output(dir)
    }
}

/// rqbit's own files: the torrent list, resume data, DHT nodes.
pub fn state_dir() -> PathBuf {
    config::config_path().join("torrents")
}

/// Where search plugins are put.
pub fn plugins_dir() -> PathBuf {
    config::config_path().join("plugins")
}

/// rqbit saved torrents in an earlier run (start at launch to carry on).
pub fn has_saved_torrents() -> bool {
    std::fs::read_dir(state_dir().join("session"))
        .map(|d| d.flatten().any(|e| e.path().extension().is_some_and(|x| x == "torrent")))
        .unwrap_or(false)
}

/// The folder a torrent's files go in: `base` for a single file, and for
/// several a folder named after the torrent, so two torrents never mix.
pub fn target_folder(base: &Path, listing: &torrent::Listing) -> PathBuf {
    if listing.files.len() == 1 {
        base.to_path_buf()
    } else {
        base.join(safe_folder_name(&listing.name))
    }
}

/// A torrent's name as a folder name Windows accepts.
pub fn safe_folder_name(name: &str) -> String {
    let clean = crate::mux::sanitize_filename(name);
    let clean = clean.trim().trim_end_matches(['.', ' ']);
    if clean.is_empty() {
        "torrent".to_string()
    } else {
        clean.to_string()
    }
}

/// A chosen file whose place in `dir` is taken by a different file: one of
/// the same name and another size. rqbit takes a file it finds where it is
/// about to write as its own and rewrites the parts that don't match, so
/// that file would be destroyed. A file of the torrent's own size is the
/// torrent's own (an earlier download carried on), and is left to rqbit.
pub fn clash(dir: &Path, listing: &torrent::Listing, files: &[usize]) -> Option<String> {
    listing
        .files
        .iter()
        .filter(|f| files.contains(&f.index))
        .find(|f| std::fs::metadata(dir.join(&f.path)).is_ok_and(|m| m.is_file() && m.len() != f.len))
        .map(|f| f.path.clone())
}

/// Takes a torrent off the list. With `delete_files` its downloaded files go
/// too. Without, the files that were chosen stay, and the placeholders rqbit
/// made for the ones that weren't (empty, or with a sliver of a shared piece)
/// are cleared away with any folder that leaves empty.
pub fn remove(engine: &torrent::Engine, id: torrent::Id, delete_files: bool) -> Result<(), String> {
    let status = engine.status(id);
    engine.remove(id, delete_files).map_err(|e| format!("{e:#}"))?;
    if delete_files {
        return Ok(());
    }
    if let Some(st) = status {
        for f in st.files.iter().filter(|f| !f.wanted && f.done < f.len) {
            let path = st.folder.join(&f.path);
            if std::fs::remove_file(&path).is_ok() {
                // only ever an empty folder: remove_dir refuses any other
                let mut dir = path.parent();
                while let Some(d) = dir.filter(|d| *d != st.folder && d.starts_with(&st.folder)) {
                    if std::fs::remove_dir(d).is_err() {
                        break;
                    }
                    dir = d.parent();
                }
            }
        }
    }
    Ok(())
}

// ----------------------------------------------------------------- network

/// What the engine is doing, as the network line says it.
#[derive(Clone, Debug, PartialEq, Eq, Default)]
pub enum Net {
    /// Not started (no torrents yet).
    #[default]
    Off,
    /// No adapter chosen and no VPN found: the user has to choose.
    NeedsChoice,
    Starting(Option<String>),
    /// Held to that adapter (None: any network).
    Running(Option<String>),
    /// The chosen adapter isn't connected: nothing runs until it is.
    Waiting(String),
    Failed(String),
}

impl Net {
    /// Why nothing can be downloaded right now, in a sentence.
    pub fn refusal(&self) -> String {
        match self {
            Net::NeedsChoice => "no VPN is connected, so choose which network torrents may use".to_string(),
            Net::Waiting(n) => format!("{n} isn't connected"),
            Net::Failed(e) => format!("torrents couldn't start: {e}"),
            Net::Off | Net::Starting(_) => "torrents haven't started yet".to_string(),
            Net::Running(_) => String::new(),
        }
    }
}

/// The adapter to hold torrent traffic to: Ok(Some(name)), Ok(None) for any
/// network, or why nothing can start. `setting` is "" for not chosen yet (a
/// connected VPN is taken), "*" for any network, else the adapter's name.
pub fn choose_interface(setting: &str) -> Result<Option<String>, Net> {
    match setting.trim() {
        "*" => Ok(None),
        "" => match torrent::net::choices().into_iter().find(|a| a.vpn) {
            Some(a) => Ok(Some(a.name)),
            None => Err(Net::NeedsChoice),
        },
        name => {
            if torrent::net::find(name).is_some_and(|a| a.usable()) {
                Ok(Some(name.to_string()))
            } else {
                Err(Net::Waiting(name.to_string()))
            }
        }
    }
}

pub fn engine_config(cfg: &Config, interface: Option<String>, port: Option<u16>) -> torrent::Config {
    let mut c = torrent::Config::new(download_dir(cfg), state_dir());
    c.interface = interface;
    c.listen_port = port;
    c.upload_limit_kib = (cfg.torrent_up_kib > 0).then_some(cfg.torrent_up_kib);
    c.download_limit_kib = (cfg.torrent_down_kib > 0).then_some(cfg.torrent_down_kib);
    c.seed = cfg.torrent_seed;
    // Tests: VENDYR_TEST_NO_DHT=1 keeps a run on this PC (with a local seeder).
    c.dht = std::env::var_os("VENDYR_TEST_NO_DHT").is_none();
    c
}

/// Asks the VPN behind `interface` to forward a port (Proton's NAT-PMP).
/// Only for Proton adapters: other VPNs do it their own way, if at all.
pub fn forward_port(interface: &str) -> Option<Result<u16, String>> {
    let a = torrent::net::find(interface)?;
    if !a.name.to_lowercase().contains("proton") && !a.description.to_lowercase().contains("proton") {
        return None;
    }
    let local = *a.v4.first()?;
    let gateway = a.gateway.unwrap_or(torrent::natpmp::PROTON_GATEWAY);
    Some(torrent::natpmp::proton(gateway, local).map_err(|e| format!("{e:#}")))
}

/// Held while an engine runs on this profile's state folder. Two engines on
/// one folder would each write the torrent list over the other's.
fn take_lock() -> Result<std::fs::File, String> {
    let dir = state_dir();
    std::fs::create_dir_all(&dir).map_err(|e| format!("create {}: {e}", dir.display()))?;
    let mut open = std::fs::OpenOptions::new();
    open.write(true).create(true).truncate(false);
    #[cfg(windows)]
    {
        use std::os::windows::fs::OpenOptionsExt;
        open.share_mode(0);
    }
    open.open(dir.join("in-use.lock")).map_err(|_| "torrents are already running in another Vendyr; close that one first".to_string())
}

/// A running engine. Dropping it without `shutdown` leaves rqbit to stop on
/// its own; `shutdown` pauses every torrent and saves where each one is.
pub struct Running {
    pub engine: Arc<torrent::Engine>,
    pub interface: Option<String>,
    pub forwarded: Option<Result<u16, String>>,
    _lock: std::fs::File,
}

/// Starts an engine held to `interface` (None: any network). Blocks while
/// the VPN is asked for a port and rqbit reads its saved torrents.
pub fn start_engine(cfg: &Config, interface: Option<String>) -> Result<Running, String> {
    let lock = take_lock()?;
    // The VPN's forwarded port first: torrents listen on it.
    let forwarded = match (&interface, cfg.torrent_port_forward) {
        (Some(n), true) => forward_port(n),
        _ => None,
    };
    let port = forwarded.as_ref().and_then(|f| f.as_ref().ok().copied());
    let engine = torrent::Engine::start(&engine_config(cfg, interface.clone(), port)).map_err(|e| format!("{e:#}"))?;
    Ok(Running { engine: Arc::new(engine), interface, forwarded, _lock: lock })
}

// ----------------------------------------------------------------- manager

/// What the window shows of the engine, copied out in one go.
#[derive(Clone, Default)]
pub struct Snapshot {
    pub net: Net,
    pub statuses: Vec<torrent::Status>,
    pub adapters: Vec<torrent::net::Adapter>,
    /// Port forwarding: the port the VPN forwards, or why there is none.
    pub forwarded: Option<Result<u16, String>>,
}

#[derive(Default)]
struct Inner {
    running: Option<Running>,
    net: Net,
    statuses: Vec<torrent::Status>,
    adapters: Vec<torrent::net::Adapter>,
    forwarded: Option<Result<u16, String>>,
    port_checked: Option<Instant>,
    adapters_checked: Option<Instant>,
}

/// The one engine of a running window: started when first needed, watched
/// once a second, stopped while its adapter is away.
pub struct Manager {
    inner: Mutex<Inner>,
    /// Starting and stopping, one at a time.
    gate: Mutex<()>,
    changed: AtomicBool,
    closing: AtomicBool,
}

impl Manager {
    /// A manager with its once-a-second watch running.
    pub fn new() -> Arc<Manager> {
        let m = Arc::new(Manager {
            inner: Mutex::new(Inner::default()),
            gate: Mutex::new(()),
            changed: AtomicBool::new(true),
            closing: AtomicBool::new(false),
        });
        let weak: Weak<Manager> = Arc::downgrade(&m);
        let _ = std::thread::Builder::new().name("torrent-watch".into()).spawn(move || loop {
            std::thread::sleep(Duration::from_secs(1));
            let Some(m) = weak.upgrade() else { return };
            if m.closing.load(Ordering::Relaxed) {
                return;
            }
            m.tick();
        });
        m
    }

    fn lock(&self) -> std::sync::MutexGuard<'_, Inner> {
        self.inner.lock().unwrap_or_else(|e| e.into_inner())
    }

    fn touch(&self) {
        self.changed.store(true, Ordering::Relaxed);
    }

    /// Something changed since this was last asked.
    pub fn take_changed(&self) -> bool {
        self.changed.swap(false, Ordering::Relaxed)
    }

    pub fn snapshot(&self) -> Snapshot {
        let g = self.lock();
        Snapshot { net: g.net.clone(), statuses: g.statuses.clone(), adapters: g.adapters.clone(), forwarded: g.forwarded.clone() }
    }

    pub fn net(&self) -> Net {
        self.lock().net.clone()
    }

    pub fn engine(&self) -> Option<Arc<torrent::Engine>> {
        self.lock().running.as_ref().map(|r| r.engine.clone())
    }

    /// The adapter searches go out through: the engine's, or with no engine
    /// running the one it would be held to.
    pub fn search_interface(&self) -> Result<Option<String>, Net> {
        if let Some(r) = &self.lock().running {
            return Ok(r.interface.clone());
        }
        choose_interface(&Config::load().torrent_interface)
    }

    /// The running engine, started first if need be. Blocks; call it from a
    /// worker thread. The error is why torrents can't run.
    pub fn ensure(&self) -> Result<Arc<torrent::Engine>, String> {
        let _gate = self.gate.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(e) = self.engine() {
            return Ok(e);
        }
        let cfg = Config::load();
        let interface = match choose_interface(&cfg.torrent_interface) {
            Ok(i) => i,
            Err(net) => {
                let why = net.refusal();
                self.lock().net = net;
                self.touch();
                return Err(why);
            }
        };
        // A VPN taken because nothing was chosen yet becomes the choice.
        if cfg.torrent_interface.trim().is_empty() {
            if let Some(n) = interface.clone() {
                config::update(|c| c.torrent_interface = n);
            }
        }
        self.lock().net = Net::Starting(interface.clone());
        self.touch();
        match start_engine(&cfg, interface.clone()) {
            Ok(running) => {
                let engine = running.engine.clone();
                let mut g = self.lock();
                g.statuses = engine.torrents();
                g.forwarded = running.forwarded.clone();
                g.port_checked = Some(Instant::now());
                g.net = Net::Running(interface);
                g.running = Some(running);
                drop(g);
                self.touch();
                Ok(engine)
            }
            Err(e) => {
                self.lock().net = Net::Failed(e.clone());
                self.touch();
                Err(format!("torrents couldn't start: {e}"))
            }
        }
    }

    /// Starts the engine on a worker thread.
    pub fn start(self: &Arc<Self>) {
        let m = self.clone();
        std::thread::spawn(move || {
            let _ = m.ensure();
        });
    }

    /// Stops the engine (rqbit pauses every torrent and saves first) and
    /// leaves the network line saying `net`. Blocks.
    pub fn stop(&self, net: Net) {
        let _gate = self.gate.lock().unwrap_or_else(|e| e.into_inner());
        let running = {
            let mut g = self.lock();
            g.net = net;
            g.forwarded = None;
            g.running.take()
        };
        if let Some(r) = running {
            r.engine.shutdown();
        }
        self.touch();
    }

    /// Stops and starts again, for a setting that needs it (the network, the
    /// folder, port forwarding). Runs on a worker thread.
    pub fn restart(self: &Arc<Self>) {
        let m = self.clone();
        std::thread::spawn(move || {
            let was_running = m.engine().is_some();
            m.stop(Net::Off);
            if was_running || has_saved_torrents() {
                let _ = m.ensure();
            } else {
                m.tick();
            }
        });
    }

    /// Limits and seeding change without a restart.
    pub fn apply_live(&self, cfg: &Config) {
        if let Some(e) = self.engine() {
            e.set_limits((cfg.torrent_up_kib > 0).then_some(cfg.torrent_up_kib), (cfg.torrent_down_kib > 0).then_some(cfg.torrent_down_kib));
            e.set_seeding(cfg.torrent_seed);
        }
    }

    /// The window is closing: stop the watch and the engine. Blocks.
    pub fn shutdown(&self) {
        self.closing.store(true, Ordering::Relaxed);
        self.stop(Net::Off);
    }

    /// The once-a-second look: fresh statuses, the adapter still there, the
    /// forwarded port kept.
    fn tick(self: &Arc<Self>) {
        // The adapters to offer, every few seconds.
        let stale = self.lock().adapters_checked.is_none_or(|t| t.elapsed() >= Duration::from_secs(3));
        if stale {
            let adapters = torrent::net::choices();
            let mut g = self.lock();
            if !same_adapters(&g.adapters, &adapters) {
                g.adapters = adapters;
                self.touch();
            }
            g.adapters_checked = Some(Instant::now());
        }

        match self.net() {
            Net::Running(Some(name)) => {
                if !torrent::net::find(&name).is_some_and(|a| a.usable()) {
                    // The VPN dropped: nothing may leave another way.
                    self.stop(Net::Waiting(name));
                    return;
                }
            }
            Net::Waiting(name) => {
                if torrent::net::find(&name).is_some_and(|a| a.usable()) {
                    let _ = self.ensure();
                }
                return;
            }
            _ => {}
        }

        let Some(engine) = self.engine() else { return };
        let statuses = engine.torrents();
        self.lock().statuses = statuses;
        self.touch();

        // Proton's mapping lasts 60 s: ask again well before that. If the VPN
        // gives another port, torrents restart on it.
        let renew = {
            let g = self.lock();
            match (&g.net, &g.forwarded) {
                (Net::Running(Some(n)), Some(Ok(port))) if g.port_checked.is_none_or(|t| t.elapsed() >= Duration::from_secs(40)) => Some((n.clone(), *port)),
                _ => None,
            }
        };
        if let Some((name, port)) = renew {
            self.lock().port_checked = Some(Instant::now());
            match forward_port(&name) {
                Some(Ok(p)) if p != port => self.restart(),
                Some(Err(e)) => {
                    self.lock().forwarded = Some(Err(e));
                    self.touch();
                }
                _ => {}
            }
        }
    }
}

fn same_adapters(a: &[torrent::net::Adapter], b: &[torrent::net::Adapter]) -> bool {
    a.len() == b.len() && a.iter().zip(b).all(|(x, y)| x.name == y.name && x.up == y.up && x.v4 == y.v4 && x.vpn == y.vpn)
}

/// The network line: what carries torrent traffic, and whether that is a
/// warning. `setting` is the saved choice, for the line before anything runs.
pub fn net_line(s: &Snapshot, setting: &str) -> (String, bool) {
    match &s.net {
        Net::Off => match setting.trim() {
            "" => ("Not started. Torrents will use your VPN if one is connected.".to_string(), false),
            "*" => ("Not started. Torrents will use any network (no VPN).".to_string(), false),
            n => (format!("Not started. Torrents will use only {n}."), false),
        },
        Net::NeedsChoice => ("No VPN is connected. Choose the network torrents may use in Settings.".to_string(), true),
        Net::Starting(_) => ("Starting…".to_string(), false),
        Net::Running(Some(n)) => {
            let ip = s.adapters.iter().find(|a| a.name.eq_ignore_ascii_case(n)).and_then(|a| a.v4.first().map(|v| v.to_string()));
            let fwd = match &s.forwarded {
                Some(Ok(port)) => format!(" Port {port} is forwarded."),
                Some(Err(_)) => " No port forwarding: downloads work, a little slower.".to_string(),
                None => String::new(),
            };
            (format!("Only {n}{} carries torrent traffic.{fwd}", ip.map(|i| format!(" ({i})")).unwrap_or_default()), false)
        }
        Net::Running(None) => ("Any network: torrents use your normal connection, without a VPN.".to_string(), true),
        Net::Waiting(n) => (format!("{n} isn't connected, so torrents are paused. They carry on when it's back."), true),
        Net::Failed(e) => (format!("Torrents couldn't start: {e}"), true),
    }
}

// ------------------------------------------------------------ choosing files

/// Reads a torrent's details (see `torrent::Engine::resolve`). Blocks.
pub fn resolve(engine: &torrent::Engine, source: &str, cancel: &AtomicBool) -> Result<torrent::Listing, String> {
    let source = source.trim().trim_matches('"');
    let mut listing = engine.resolve(source, RESOLVE_TIMEOUT, cancel).map_err(|e| format!("{e:#}"))?;
    // Tests: VENDYR_TEST_TORRENT_PEER=<ip:port> gives every torrent a peer to
    // start with (a seeder on this PC), since a test run has no DHT to ask.
    if let Some(peer) = std::env::var("VENDYR_TEST_TORRENT_PEER").ok().and_then(|p| p.parse().ok()) {
        listing.peers.push(peer);
    }
    Ok(listing)
}

/// Starts downloading `files` of a torrent into `folder` (see
/// `torrent::Engine::add`). Blocks. A torrent that is already here and still
/// being read back from disk can't take more files yet, so that is waited out.
pub fn add(engine: &torrent::Engine, listing: &torrent::Listing, files: &[usize], folder: &Path) -> Result<torrent::Id, String> {
    std::fs::create_dir_all(folder).map_err(|e| format!("create {}: {e}", folder.display()))?;
    let started = Instant::now();
    loop {
        match engine.add(listing, files, Some(folder)) {
            Ok(id) => return Ok(id),
            Err(e) => {
                let text = format!("{e:#}");
                if !text.contains("initializing") || started.elapsed() > Duration::from_secs(60) {
                    return Err(text);
                }
                std::thread::sleep(Duration::from_millis(500));
            }
        }
    }
}

/// A torrent's details, waiting for files to be chosen.
pub struct Pick {
    pub listing: torrent::Listing,
    /// One per file of the listing, in its order.
    pub on: Vec<bool>,
}

impl Pick {
    pub fn new(mut listing: torrent::Listing) -> Pick {
        sort_files(&mut listing);
        let on = default_choice(&listing);
        Pick { listing, on }
    }

    /// The chosen files' indexes in the torrent, with the subtitle files
    /// that belong to the chosen videos.
    pub fn chosen(&self) -> Vec<usize> {
        with_subtitles(&self.listing, &self.on)
    }

    pub fn chosen_bytes(&self) -> u64 {
        self.listing.files.iter().zip(&self.on).filter(|(_, on)| **on).map(|(f, _)| f.len).sum()
    }
}

/// Videos first (episode order), then subtitle files, then the rest.
pub fn sort_files(listing: &mut torrent::Listing) {
    let rank = |p: &str| {
        if is_video(p) {
            0
        } else if is_subtitle(p) {
            1
        } else {
            2
        }
    };
    listing.files.sort_by(|a, b| rank(&a.path).cmp(&rank(&b.path)).then_with(|| natural(&a.path.to_lowercase(), &b.path.to_lowercase())));
}

/// "Show - 2" before "Show - 10".
fn natural(a: &str, b: &str) -> std::cmp::Ordering {
    use std::cmp::Ordering as O;
    let (mut x, mut y) = (a.chars().peekable(), b.chars().peekable());
    loop {
        match (x.peek().copied(), y.peek().copied()) {
            (None, None) => return O::Equal,
            (None, _) => return O::Less,
            (_, None) => return O::Greater,
            (Some(c), Some(d)) if c.is_ascii_digit() && d.is_ascii_digit() => {
                let take = |it: &mut std::iter::Peekable<std::str::Chars>| {
                    let mut n = String::new();
                    while let Some(c) = it.peek().copied().filter(char::is_ascii_digit) {
                        n.push(c);
                        it.next();
                    }
                    n.trim_start_matches('0').to_string()
                };
                let (n1, n2) = (take(&mut x), take(&mut y));
                let o = n1.len().cmp(&n2.len()).then_with(|| n1.cmp(&n2));
                if o != O::Equal {
                    return o;
                }
            }
            (Some(c), Some(d)) => {
                if c != d {
                    return c.cmp(&d);
                }
                x.next();
                y.next();
            }
        }
    }
}

/// The files to start with: every video (a batch), or with no video at all,
/// every file.
pub fn default_choice(listing: &torrent::Listing) -> Vec<bool> {
    let any_video = listing.files.iter().any(|f| is_video(&f.path));
    listing.files.iter().map(|f| !any_video || is_video(&f.path)).collect()
}

/// Subtitle files of the same torrent that belong with the chosen videos
/// (same name, or in a subs folder): small, so they come along.
pub fn with_subtitles(listing: &torrent::Listing, on: &[bool]) -> Vec<usize> {
    let stems: Vec<String> = listing
        .files
        .iter()
        .zip(on)
        .filter(|(f, on)| **on && is_video(&f.path))
        .filter_map(|(f, _)| Path::new(&f.path).file_stem().map(|s| s.to_string_lossy().to_lowercase()))
        .collect();
    let mut out: Vec<usize> = listing.files.iter().zip(on).filter(|(_, on)| **on).map(|(f, _)| f.index).collect();
    for f in &listing.files {
        let lower = f.path.to_lowercase();
        if is_subtitle(&f.path) && !out.contains(&f.index) && stems.iter().any(|s| lower.contains(s.as_str())) {
            out.push(f.index);
        }
    }
    out
}

/// Whether this text is a torrent to open rather than words to search for:
/// a magnet link, a web link, an info hash, or a .torrent file on this PC.
pub fn looks_like_source(text: &str) -> bool {
    let t = text.trim();
    let lower = t.to_lowercase();
    if lower.starts_with("magnet:") || lower.starts_with("http://") || lower.starts_with("https://") {
        return true;
    }
    let hex = t.len() == 40 && t.chars().all(|c| c.is_ascii_hexdigit());
    let base32 = t.len() == 32 && t.chars().all(|c| c.is_ascii_alphanumeric());
    hex || (base32 && t.chars().any(|c| c.is_ascii_digit())) || (lower.ends_with(".torrent") && Path::new(t.trim_matches('"')).is_file())
}

// ------------------------------------------------------------------- search

/// What the plugins folder holds: each plugin file's name, size and when it
/// was written. The plugins are listed again when this changes.
type Folder = Vec<(String, u64, Option<std::time::SystemTime>)>;

fn folder() -> Folder {
    let Ok(entries) = std::fs::read_dir(plugins_dir()) else { return Vec::new() };
    let mut files: Folder = entries
        .flatten()
        .filter(|e| e.path().extension().is_some_and(|x| x.eq_ignore_ascii_case("toml") || x.eq_ignore_ascii_case("lua")))
        .filter_map(|e| {
            let m = e.metadata().ok()?;
            Some((e.file_name().to_string_lossy().into_owned(), m.len(), m.modified().ok()))
        })
        .collect();
    files.sort();
    files
}

/// The search plugins in the plugins folder and which one is chosen.
#[derive(Default)]
pub struct Finder {
    pub plugins: Vec<search::Plugin>,
    /// Plugins that didn't load, with why.
    pub broken: Vec<String>,
    /// The plugins folder as it was when they were listed.
    seen: Folder,
    plugin: usize,
    category: Option<String>,
}

impl Finder {
    /// Reads the plugins folder again, keeping the chosen plugin if it is
    /// still there. `prefer`: the plugin file chosen in an earlier run.
    pub fn reload(&mut self, prefer: &str) {
        let _ = std::fs::create_dir_all(plugins_dir());
        self.seen = folder();
        let (plugins, broken) = search::plugins(&plugins_dir());
        let keep = self.plugin().map(|p| file_name(&p.path)).unwrap_or_else(|| prefer.to_string());
        self.plugins = plugins;
        self.broken = broken;
        let at = self.plugins.iter().position(|p| file_name(&p.path).eq_ignore_ascii_case(&keep));
        if at.is_none() {
            self.category = None;
        }
        self.plugin = at.unwrap_or(0);
    }

    /// A plugin was added, changed or removed since they were listed.
    pub fn reload_if_changed(&mut self) -> bool {
        if folder() == self.seen {
            return false;
        }
        self.reload("");
        true
    }

    pub fn plugin(&self) -> Option<&search::Plugin> {
        self.plugins.get(self.plugin)
    }

    pub fn plugin_index(&self) -> usize {
        self.plugin
    }

    /// The chosen plugin's file name, to remember it by.
    pub fn plugin_file(&self) -> String {
        self.plugin().map(|p| file_name(&p.path)).unwrap_or_default()
    }

    pub fn choose_plugin(&mut self, i: usize) {
        if i < self.plugins.len() && i != self.plugin {
            self.plugin = i;
            self.category = None;
        }
    }

    pub fn choose_category(&mut self, i: usize) {
        if let Some(c) = self.categories().get(i) {
            self.category = Some(c.clone());
        }
    }

    /// The plugin's categories, "all" first.
    pub fn categories(&self) -> Vec<String> {
        let mut c = self.plugin().map(|p| p.categories.clone()).unwrap_or_default();
        if c.is_empty() {
            c.push("all".into());
        }
        if let Some(i) = c.iter().position(|x| x == "all") {
            let a = c.remove(i);
            c.insert(0, a);
        }
        c
    }

    pub fn category(&self) -> String {
        self.category.clone().unwrap_or_else(|| self.categories()[0].clone())
    }

    pub fn category_index(&self) -> usize {
        let cat = self.category();
        self.categories().iter().position(|c| *c == cat).unwrap_or(0)
    }
}

fn file_name(path: &Path) -> String {
    path.file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_default()
}

/// "anime" -> "Anime", for a category's label.
pub fn title_case(s: &str) -> String {
    let mut c = s.chars();
    c.next().map(|f| f.to_uppercase().collect::<String>() + c.as_str()).unwrap_or_default()
}

/// Runs one search; the plugin's pages come through a web client held to
/// `interface` (None: any network), the way the torrents themselves go.
/// Blocks. The results come back with the most seeders first.
pub fn run_search(plugin: &search::Plugin, query: &str, category: &str, interface: Option<&str>) -> Result<Vec<search::Hit>, String> {
    let client = Arc::new(torrent::http::Client::new(interface, Duration::from_secs(20)).map_err(|e| format!("{e:#}"))?);
    let fetch: search::Fetch = Arc::new(move |url: &str| client.get_text(url, search::MAX_PAGE));
    let mut hits = search::search(plugin, query, category, fetch).map_err(|e| format!("{e:#}"))?;
    hits.sort_by(|a, b| b.seeds.cmp(&a.seeds));
    Ok(hits)
}

/// "1.4 GiB · 120 seeders · 4 leechers · 2026-11-29".
pub fn hit_info(h: &search::Hit) -> String {
    // The site's own size text ("1.4 GiB"), so it matches the site.
    let mut info = vec![if !h.size.trim().is_empty() && h.size.parse::<u64>().is_err() { h.size.clone() } else { size(h.bytes) }];
    if h.seeds >= 0 {
        info.push(format!("{} seeder{}", h.seeds, if h.seeds == 1 { "" } else { "s" }));
    }
    if h.leech >= 0 {
        info.push(format!("{} leecher{}", h.leech, if h.leech == 1 { "" } else { "s" }));
    }
    if h.date > 0 {
        info.push(date(h.date));
    }
    info.join(" · ")
}

/// Unix time -> "2026-11-29" (UTC).
fn date(t: i64) -> String {
    // Civil-from-days (Howard Hinnant's algorithm).
    let z = t.div_euclid(86_400) + 719_468;
    let era = z.div_euclid(146_097);
    let doe = z - era * 146_097;
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = doy - (153 * mp + 2) / 5 + 1;
    let m = if mp < 10 { mp + 3 } else { mp - 9 };
    let y = yoe + era * 400 + i64::from(m <= 2);
    format!("{y:04}-{m:02}-{d:02}")
}

// ------------------------------------------------------------------ wording

/// Speed limits offered: KiB/s (0 = none) and their labels.
pub const LIMITS: &[(u32, &str)] = &[
    (0, "No limit"),
    (128, "128 KB/s"),
    (256, "256 KB/s"),
    (512, "512 KB/s"),
    (1024, "1 MB/s"),
    (2048, "2 MB/s"),
    (5120, "5 MB/s"),
    (10240, "10 MB/s"),
    (25600, "25 MB/s"),
];

/// The offered limit closest to `kib`.
pub fn limit_index(kib: u32) -> usize {
    LIMITS.iter().enumerate().min_by_key(|(_, (v, _))| v.abs_diff(kib)).map(|(i, _)| i).unwrap_or(0)
}

pub fn size(b: u64) -> String {
    let b = b as f64;
    if b >= 1e9 {
        format!("{:.2} GB", b / 1e9)
    } else if b >= 1e6 {
        format!("{:.0} MB", b / 1e6)
    } else if b >= 1e3 {
        format!("{:.0} KB", b / 1e3)
    } else {
        format!("{b:.0} B")
    }
}

pub fn speed(bps: u64) -> String {
    let b = bps as f64;
    if b >= 1e6 {
        format!("{:.1} MB/s", b / 1e6)
    } else {
        format!("{:.0} KB/s", b / 1e3)
    }
}

/// A torrent's state in a word or two, and whether it is trouble.
pub fn state_text(t: &torrent::Status) -> (String, bool) {
    let pct = if t.total > 0 { t.done as f64 * 100.0 / t.total as f64 } else { 0.0 };
    match &t.state {
        torrent::State::Checking => ("Checking files".to_string(), false),
        torrent::State::Downloading => (format!("{pct:.0}%"), false),
        torrent::State::Seeding => ("Done · sharing".to_string(), false),
        torrent::State::Paused if t.finished() => ("Done".to_string(), false),
        torrent::State::Paused => (format!("Paused at {pct:.0}%"), false),
        torrent::State::Error(e) => (format!("Error: {e}"), true),
    }
}

/// "1.20 GB of 2.90 GB · ↓ 5.1 MB/s · ↑ 300 KB/s · 12 peers · shared 40 MB".
pub fn detail_text(t: &torrent::Status) -> String {
    let mut detail = format!("{} of {}", size(t.done), size(t.total));
    if matches!(t.state, torrent::State::Downloading | torrent::State::Seeding) {
        detail += &format!(" · ↓ {} · ↑ {} · {} peer{}", speed(t.down_bps), speed(t.up_bps), t.peers, if t.peers == 1 { "" } else { "s" });
    }
    if t.uploaded > 0 {
        detail += &format!(" · shared {}", size(t.uploaded));
    }
    detail
}

// ------------------------------------------------------------- command line

fn flag(args: &[String], name: &str) -> bool {
    args.iter().any(|a| a == name)
}

fn value(args: &[String], name: &str) -> Option<String> {
    args.iter().position(|a| a == name).and_then(|i| args.get(i + 1)).cloned()
}

/// The torrent commands of the command line. None: `args` has none of them.
/// Runs outside the async runtime: the engine has its own.
pub fn cli(args: &[String]) -> Option<Result<(), String>> {
    if flag(args, "--adapters") {
        return Some(cli_adapters());
    }
    if flag(args, "--plugins") {
        return Some(cli_plugins());
    }
    if let Some(query) = value(args, "--torrent-search") {
        return Some(cli_search(args, &query));
    }
    if let Some(source) = value(args, "--torrent-info") {
        return Some(cli_torrent(args, &source, false));
    }
    if let Some(source) = value(args, "--torrent") {
        return Some(cli_torrent(args, &source, true));
    }
    None
}

pub fn print_help() {
    println!("torrents (rqbit):\n");
    println!("  --torrent <magnet|link|file|hash>   download a torrent\n");
    println!("      --files 0,2,5       only these files, by the numbers --torrent-info shows\n");
    println!("      --to <folder>       save here instead of the torrents folder\n");
    println!("  --torrent-info <magnet|link|file|hash>  list a torrent's files\n");
    println!("  --open <magnet|link|file|hash>  open the window on that torrent's files\n");
    println!("      (a magnet link or a .torrent file alone does the same)\n");
    println!("  --torrent-search <words>  search with a plugin from the plugins folder\n");
    println!("      --plugin <name>     which plugin (default: the first)\n");
    println!("      --category <name>   one of the plugin's categories (default: all)\n");
    println!("  --plugins               list the search plugins\n");
    println!("  --adapters              list the network adapters torrents can be held to\n");
    println!("  --interface <name>      hold torrent traffic to this adapter, this run\n");
    println!("  --any-network           use any network (no VPN), this run\n\n");
    println!("With neither, torrents use the adapter chosen in Settings, else a connected VPN.\n");
}

/// The adapter for this run: the command line's, else the setting's.
fn cli_interface(args: &[String], cfg: &Config) -> Result<Option<String>, String> {
    if flag(args, "--any-network") {
        return Ok(None);
    }
    let chosen = value(args, "--interface").unwrap_or_else(|| cfg.torrent_interface.clone());
    choose_interface(&chosen).map_err(|net| match net {
        Net::NeedsChoice => "no VPN is connected. Pass --interface <name> (see --adapters) or --any-network".to_string(),
        other => other.refusal(),
    })
}

fn cli_adapters() -> Result<(), String> {
    let all = torrent::net::adapters().map_err(|e| e.to_string())?;
    let setting = Config::load().torrent_interface;
    for a in all.iter().filter(|a| !a.loopback) {
        let ip = a.v4.first().map(|v| v.to_string()).unwrap_or_else(|| "no address".to_string());
        let mut notes: Vec<&str> = Vec::new();
        if a.vpn {
            notes.push("VPN");
        }
        if !a.usable() {
            notes.push("not connected");
        }
        if a.name.eq_ignore_ascii_case(setting.trim()) {
            notes.push("chosen");
        }
        let notes = if notes.is_empty() { String::new() } else { format!("  [{}]", notes.join(", ")) };
        println!("{:<28} {:<16} {}{notes}", a.name, ip, a.description);
    }
    match setting.trim() {
        "" => println!("\nnone chosen: torrents use a connected VPN, and wait without one"),
        "*" => println!("\nchosen: any network (no VPN)"),
        _ => {}
    }
    Ok(())
}

fn cli_plugins() -> Result<(), String> {
    let dir = plugins_dir();
    let _ = std::fs::create_dir_all(&dir);
    let (plugins, broken) = search::plugins(&dir);
    println!("plugins folder: {}", dir.display());
    if plugins.is_empty() && broken.is_empty() {
        println!("no plugins yet: put a site description (.toml) or a script (.lua) in that folder");
    }
    for p in &plugins {
        let cats = if p.by_imdb {
            "films and shows, by title or IMDb id".to_string()
        } else if p.categories.is_empty() {
            "all".to_string()
        } else {
            p.categories.join(", ")
        };
        println!("{:<20} {:<24} {cats}", p.name, file_name(&p.path));
    }
    for b in &broken {
        println!("skipped: {b}");
    }
    Ok(())
}

fn cli_search(args: &[String], query: &str) -> Result<(), String> {
    let cfg = Config::load();
    let (plugins, broken) = search::plugins(&plugins_dir());
    for b in &broken {
        eprintln!("skipped a plugin: {b}");
    }
    let plugin = match value(args, "--plugin") {
        Some(want) => plugins
            .iter()
            .find(|p| p.name.eq_ignore_ascii_case(&want) || file_name(&p.path).eq_ignore_ascii_case(&want))
            .ok_or_else(|| format!("no plugin called {want:?} (see --plugins)"))?,
        None => plugins.first().ok_or_else(|| format!("no search plugins in {}", plugins_dir().display()))?,
    };
    let category = value(args, "--category").unwrap_or_else(|| "all".to_string());
    let interface = cli_interface(args, &cfg)?;
    let hits = run_search(plugin, query, &category, interface.as_deref())?;
    println!("{}: {} result{}", plugin.name, hits.len(), if hits.len() == 1 { "" } else { "s" });
    for h in hits.iter().take(25) {
        println!("\n{}\n  {}\n  {}", h.name, hit_info(h), h.link);
    }
    Ok(())
}

fn cli_torrent(args: &[String], source: &str, download: bool) -> Result<(), String> {
    let cfg = Config::load();
    let interface = cli_interface(args, &cfg)?;
    match &interface {
        Some(n) => println!("network: only {n}"),
        None => println!("network: any (no VPN)"),
    }
    let running = start_engine(&cfg, interface)?;
    let engine = running.engine.clone();
    let result = cli_torrent_run(args, &cfg, &engine, source, download);
    engine.shutdown();
    result
}

fn cli_torrent_run(args: &[String], cfg: &Config, engine: &torrent::Engine, source: &str, download: bool) -> Result<(), String> {
    println!("reading the torrent's details...");
    let never = AtomicBool::new(false);
    let listing = resolve(engine, source, &never)?;
    let pick = Pick::new(listing);
    println!("{}  ({})", pick.listing.name, pick.listing.info_hash);
    for (f, on) in pick.listing.files.iter().zip(&pick.on) {
        println!("  {:>3}  {:>9}  {}{}", f.index, size(f.len), f.path, if *on { "" } else { "  (not chosen by default)" });
    }
    if !download {
        return Ok(());
    }

    let files: Vec<usize> = match value(args, "--files") {
        Some(list) => {
            let known: HashSet<usize> = pick.listing.files.iter().map(|f| f.index).collect();
            let mut out = Vec::new();
            for part in list.split(',').map(str::trim).filter(|p| !p.is_empty()) {
                let n: usize = part.parse().map_err(|_| format!("--files takes numbers, not {part:?}"))?;
                if !known.contains(&n) {
                    return Err(format!("the torrent has no file {n}"));
                }
                out.push(n);
            }
            out
        }
        None => pick.chosen(),
    };
    let base = value(args, "--to").map(PathBuf::from).unwrap_or_else(|| download_dir(cfg));
    let target = target_folder(&base, &pick.listing);
    let id = add(engine, &pick.listing, &files, &target)?;
    println!("downloading {} file{} to {}", files.len(), if files.len() == 1 { "" } else { "s" }, target.display());

    let mut last = String::new();
    loop {
        std::thread::sleep(Duration::from_secs(1));
        let Some(st) = engine.status(id) else { return Err("the torrent is gone".to_string()) };
        if let torrent::State::Error(e) = &st.state {
            return Err(format!("the torrent stopped: {e}"));
        }
        if st.finished() {
            println!("done: {}", size(st.total));
            for f in st.files.iter().filter(|f| f.wanted) {
                println!("  {}", st.folder.join(&f.path).display());
            }
            return Ok(());
        }
        let line = format!("{} · {}", state_text(&st).0, detail_text(&st));
        if line != last {
            println!("{line}");
            last = line;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn listing(files: &[&str]) -> torrent::Listing {
        torrent::Listing::for_test(files.iter().enumerate().map(|(i, p)| torrent::FileEntry { index: i, path: p.to_string(), len: 1000 }).collect())
    }

    #[test]
    fn chooses_videos_and_their_subtitles() {
        let l = listing(&["Show\\Show - 01.mkv", "Show\\Show - 02.mkv", "Show\\Subs\\Show - 01.ass", "Show\\Subs\\Show - 02.ass", "Show\\readme.txt"]);
        let on = default_choice(&l);
        assert_eq!(on, vec![true, true, false, false, false]);
        let only_first = [true, false, false, false, false];
        assert_eq!(with_subtitles(&l, &only_first), vec![0, 2]);
        let single = listing(&["notes.txt"]);
        assert_eq!(default_choice(&single), vec![true]);
    }

    #[test]
    fn a_torrent_without_video_starts_with_every_file_chosen() {
        let l = listing(&["Album\\01.flac", "Album\\02.flac", "Album\\cover.jpg"]);
        assert_eq!(default_choice(&l), vec![true, true, true]);
    }

    #[test]
    fn videos_first_in_episode_order() {
        let mut l = listing(&["readme.txt", "Subs\\Show - 01.ass", "Show - 10.mkv", "Show - 2.mkv", "Show - 01.mkv"]);
        sort_files(&mut l);
        let order: Vec<&str> = l.files.iter().map(|f| f.path.as_str()).collect();
        assert_eq!(order, ["Show - 01.mkv", "Show - 2.mkv", "Show - 10.mkv", "Subs\\Show - 01.ass", "readme.txt"]);
        // The torrent's own indexes go along with each file.
        assert_eq!(l.files[0].index, 4);
    }

    #[test]
    fn a_pick_reports_the_torrents_own_indexes_after_sorting() {
        let p = Pick::new(listing(&["readme.txt", "Show - 02.mkv", "Show - 01.mkv", "Show - 01.ass"]));
        let names: Vec<&str> = p.listing.files.iter().map(|f| f.path.as_str()).collect();
        assert_eq!(names, ["Show - 01.mkv", "Show - 02.mkv", "Show - 01.ass", "readme.txt"]);
        assert_eq!(p.on, vec![true, true, false, false]);
        assert_eq!(p.chosen(), vec![2, 1, 3], "both videos and the subtitle that goes with one of them");
        assert_eq!(p.chosen_bytes(), 2000);
    }

    #[test]
    fn one_file_goes_straight_in_the_folder_and_several_get_their_own() {
        let base = Path::new("D:\\Torrents");
        assert_eq!(target_folder(base, &listing(&["Film.mkv"])), PathBuf::from("D:\\Torrents"));
        let mut many = listing(&["a.mkv", "b.mkv"]);
        many.name = "Show: Season 1?".to_string();
        assert_eq!(target_folder(base, &many), PathBuf::from("D:\\Torrents\\Show_ Season 1_"));
        assert_eq!(safe_folder_name("ends with a dot. "), "ends with a dot");
        assert_eq!(safe_folder_name(" . "), "torrent");
    }

    #[test]
    fn never_over_a_different_file_of_the_same_name() {
        let dir = std::env::temp_dir().join(format!("vendyr-torrent-clash-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(dir.join("Show - 01.mkv"), b"mine").unwrap();
        std::fs::write(dir.join("Show - 02.mkv"), vec![0u8; 1000]).unwrap();
        let l = listing(&["Show - 01.mkv", "Show - 02.mkv", "Show - 03.mkv"]);
        assert_eq!(clash(&dir, &l, &[1, 2]), None, "a file of the torrent's own size is its own; a missing one is free");
        assert_eq!(clash(&dir, &l, &[0, 1]).as_deref(), Some("Show - 01.mkv"), "four bytes where the torrent has a thousand");
        assert_eq!(clash(&dir, &l, &[]), None);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn tells_a_torrent_from_words_to_search_for() {
        assert!(looks_like_source("magnet:?xt=urn:btih:abc"));
        assert!(looks_like_source("  https://example.org/a.torrent "));
        assert!(looks_like_source("c12fe1c06bba254a9dc9f519b335aa7c1367a88a"));
        assert!(!looks_like_source("frieren 1080p"));
        assert!(!looks_like_source("my show.torrent"), "a .torrent name that isn't a file here is just words");
        assert!(!looks_like_source("supercalifragilisticexpialidocio"), "32 letters without a digit is a word");
    }

    #[test]
    fn the_network_setting_decides_what_may_carry_torrents() {
        assert_eq!(choose_interface("*"), Ok(None));
        assert_eq!(choose_interface(" * "), Ok(None));
        let gone = "No Such Adapter 7c1367";
        assert_eq!(choose_interface(gone), Err(Net::Waiting(gone.to_string())), "a chosen adapter that is away is waited for, never replaced");
    }

    #[test]
    fn the_network_line_says_what_carries_the_traffic() {
        let mut s = Snapshot::default();
        assert!(net_line(&s, "").0.contains("VPN if one is connected"));
        assert!(net_line(&s, "*").0.contains("any network"));
        s.net = Net::Running(None);
        assert!(net_line(&s, "*").1, "running without a VPN is flagged");
        s.net = Net::Running(Some("ProtonVPN".to_string()));
        s.forwarded = Some(Ok(34613));
        let (line, warn) = net_line(&s, "ProtonVPN");
        assert!(line.contains("Only ProtonVPN") && line.contains("Port 34613"), "{line}");
        assert!(!warn);
        s.net = Net::Waiting("ProtonVPN".to_string());
        assert!(net_line(&s, "ProtonVPN").1);
    }

    #[test]
    fn sizes_speeds_and_dates() {
        assert_eq!(size(1_400_000_000), "1.40 GB");
        assert_eq!(size(12_300_000), "12 MB");
        assert_eq!(speed(2_100_000), "2.1 MB/s");
        assert_eq!(speed(300_000), "300 KB/s");
        assert_eq!(date(0), "1970-01-01");
        assert_eq!(date(1_732_900_000), "2024-11-29");
        assert_eq!(date(951_782_400), "2000-02-29");
        assert_eq!(limit_index(0), 0);
        assert_eq!(limit_index(1000), 4);
    }

    #[test]
    fn a_result_line_uses_the_sites_own_size_text() {
        let h = search::Hit { name: "x".into(), link: "magnet:?xt=urn:btih:x".into(), size: "1.4 GiB".into(), bytes: 1_503_238_553, seeds: 1, leech: 0, date: 1_732_900_000, page: String::new() };
        assert_eq!(hit_info(&h), "1.4 GiB · 1 seeder · 0 leechers · 2024-11-29");
        let bare = search::Hit { size: "1503238553".into(), seeds: -1, leech: -1, date: -1, ..h };
        assert_eq!(hit_info(&bare), "1.50 GB");
    }
}
