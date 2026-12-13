//! Persistent settings stored next to the executable as `vendyr.json`.

use serde::{Deserialize, Serialize};
use std::fs;
use std::path::PathBuf;

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(default)]
pub struct Config {
    /// Which source the window opens on: "hidive", "crunchyroll" or "torrents".
    pub service: String,
    /// Crunchyroll's `etp_rt` refresh cookie from a browser session.
    pub etp_rt: String,
    /// HIDIVE refresh token, persisted after every login/rotation. This is
    /// the long-lived secret; the 10-minute access token is never stored.
    pub hidive_refresh_token: String,
    /// The last access token issued. A refresh must present it alongside the
    /// refresh token (even once expired), so without it a cold start cannot
    /// sign in silently.
    pub hidive_access_token: String,
    /// Stable device identifier sent to the auth endpoint.
    pub device_id: String,
    /// Video quality: "best", "2160p", "1440p", "1080p", "720p", "480p", "360p"
    pub video_quality: String,
    /// Primary audio locale, e.g. "ja-JP" or "en-US".
    pub audio_lang: String,
    /// A second audio locale muxed alongside the first. Empty = just the one.
    pub audio_lang2: String,
    /// Audio bitrate used when `audio_reencode` is on, e.g. "128k" / "192k".
    pub audio_quality: String,
    /// Re-encode audio to AAC instead of copying the original stream.
    pub audio_reencode: bool,
    /// ffmpeg video encoder id, or "copy" to remux without re-encoding.
    pub video_encoder: String,
    /// Constant-quality value for the video encoder.
    pub video_crf: String,
    /// Encoder preset: the speed against size tradeoff.
    pub video_preset: String,
    /// Encoded bit depth, "8" or "10". Only applies when re-encoding.
    pub video_bit_depth: String,
    /// Output container: "mkv" or "mp4".
    pub container: String,
    /// Path to a specific ffmpeg binary (None = bundled, then PATH).
    pub ffmpeg_path: Option<String>,
    /// Extra arguments spliced into the mux command.
    pub ffmpeg_extra: String,
    /// Subtitle locales to download, e.g. ["en-US"]. Empty = no subtitles.
    pub subs_langs: Vec<String>,
    /// Also download every available dub track (--dubs).
    pub include_dubs: bool,
    /// Output folder for finished MKV files.
    pub output_dir: String,
    /// Appended verbatim to the end of each MKV filename, e.g. "[K0NL]".
    pub name_tag: String,
    /// Parallel segment downloads.
    pub concurrency: usize,
    /// Keep intermediate raw/decrypted files for debugging.
    pub keep_raw: bool,
    /// Path to a .wvd device file (None = auto-discover).
    pub wvd: Option<String>,
    /// A picture shown behind the whole window (None = plain background).
    pub background_image: Option<String>,
    /// How strongly that picture is darkened, 0.0 (not at all) to 0.9.
    pub background_dim: f32,
    /// Take the interface's colours from the picture.
    pub theme_from_background: bool,
    /// Ask the project's page for a newer release when the window opens.
    pub check_updates: bool,
    /// How finished files are named, with the tokens `{series}`, `{season}`,
    /// `{episode}` and `{title}`.
    pub name_template: String,
    /// Subfolders made under the output folder: "none", "series" or "season".
    pub folders: String,
    /// Tell Windows when a queue finishes while the window is not in front.
    pub notify_done: bool,
    /// Where the window last was and how big: x, y, width, height.
    pub window: Option<[i32; 4]>,
    /// Whether the window was maximised when it was last closed.
    pub window_maximized: bool,
    /// What was last searched for on each service, put back on start.
    pub last_search_hidive: String,
    pub last_search_crunchyroll: String,
    pub last_search_torrents: String,
    /// Where torrents are saved. Blank: "Torrents" in the output folder.
    pub torrent_dir: String,
    /// The network adapter all torrent traffic is held to, by the name
    /// Windows shows (e.g. "ProtonVPN"). "" = not chosen yet (a connected VPN
    /// is taken, and nothing starts without one), "*" = any network.
    pub torrent_interface: String,
    /// Torrent speed limits in KiB/s; 0 = no limit.
    pub torrent_up_kib: u32,
    pub torrent_down_kib: u32,
    /// Keep uploading finished torrents while the app is open.
    pub torrent_seed: bool,
    /// Ask a Proton VPN gateway to forward a port, so peers can connect in.
    pub torrent_port_forward: bool,
    /// The search plugin last used, by its file name.
    pub torrent_plugin: String,
    /// Windows has been told that this program opens magnet links and
    /// .torrent files (see links.rs).
    pub torrent_links: bool,
}

impl Config {
    /// Load the config stored as `vendyr.json` next to the executable.
    pub fn load() -> Config {
        load()
    }

    /// Save this config to `vendyr.json` next to the executable.
    pub fn save(&self) {
        save(self)
    }

    /// The output folder as a full path. A relative one, such as the default
    /// "downloads", means beside the program wherever it was started from.
    pub fn output_path(&self) -> PathBuf {
        resolve_output(&self.output_dir)
    }
}

impl Default for Config {
    fn default() -> Self {
        Self {
            service: "hidive".to_string(),
            etp_rt: String::new(),
            hidive_refresh_token: String::new(),
            hidive_access_token: String::new(),
            device_id: String::new(),
            video_quality: "best".to_string(),
            audio_lang: "ja-JP".to_string(),
            audio_lang2: String::new(),
            audio_quality: "192k".to_string(),
            audio_reencode: false,
            video_encoder: "copy".to_string(),
            video_crf: "23".to_string(),
            video_preset: "medium".to_string(),
            video_bit_depth: "8".to_string(),
            container: "mkv".to_string(),
            ffmpeg_path: None,
            ffmpeg_extra: String::new(),
            subs_langs: vec!["en-US".to_string()],
            include_dubs: false,
            output_dir: "downloads".to_string(),
            name_tag: String::new(),
            concurrency: 8,
            keep_raw: false,
            wvd: None,
            background_image: None,
            background_dim: 0.55,
            theme_from_background: true,
            check_updates: true,
            name_template: crate::naming::DEFAULT_TEMPLATE.to_string(),
            folders: "none".to_string(),
            notify_done: true,
            window: None,
            window_maximized: false,
            last_search_hidive: String::new(),
            last_search_crunchyroll: String::new(),
            last_search_torrents: String::new(),
            torrent_dir: String::new(),
            torrent_interface: String::new(),
            torrent_up_kib: 0,
            torrent_down_kib: 0,
            torrent_seed: true,
            torrent_port_forward: true,
            torrent_plugin: String::new(),
            torrent_links: false,
        }
    }
}

/// A full path for an output folder setting; blank means "downloads".
pub fn resolve_output(dir: &str) -> PathBuf {
    let dir = if dir.trim().is_empty() { "downloads" } else { dir.trim() };
    let p = PathBuf::from(dir);
    if p.is_absolute() {
        p
    } else {
        config_path().join(p)
    }
}

/// Where the app keeps its own files: settings, the bundled device files,
/// the run log and the request count.
///
/// On Windows that is beside the executable, which is what "extract and run"
/// means there. Elsewhere it is beside the executable only if that folder can
/// be written to. A program installed under /usr, or run from an AppImage,
/// cannot write next to itself, so it uses the user's config folder instead.
/// Setting `VENDYR_HOME` overrides both.
pub fn config_path() -> PathBuf {
    static DIR: std::sync::OnceLock<PathBuf> = std::sync::OnceLock::new();
    DIR.get_or_init(|| {
        let dir = choose_data_dir(
            std::env::var_os("VENDYR_HOME").map(PathBuf::from),
            cfg!(windows),
            exe_dir(),
            user_config_dir(),
            is_writable,
        );
        let _ = std::fs::create_dir_all(&dir);
        dir
    })
    .clone()
}

fn exe_dir() -> PathBuf {
    std::env::current_exe()
        .ok()
        .and_then(|exe| exe.parent().map(|d| d.to_path_buf()))
        .unwrap_or_else(|| PathBuf::from("."))
}

/// `$XDG_CONFIG_HOME/sylarys`, or `~/.config/sylarys` when that is unset.
fn user_config_dir() -> Option<PathBuf> {
    let xdg = std::env::var_os("XDG_CONFIG_HOME")
        .map(PathBuf::from)
        .filter(|p| p.is_absolute());
    let base = xdg.or_else(|| {
        std::env::var_os("HOME")
            .map(PathBuf::from)
            .filter(|p| p.is_absolute())
            .map(|home| home.join(".config"))
    })?;
    Some(base.join("vendyr"))
}

/// Whether a file can be created in `dir`, found out by creating one.
fn is_writable(dir: &std::path::Path) -> bool {
    let probe = dir.join(format!(".vendyr-write-test-{}", std::process::id()));
    let ok = std::fs::write(&probe, b"").is_ok();
    let _ = std::fs::remove_file(&probe);
    ok
}

/// The rule behind [`config_path`], with everything it depends on passed in.
fn choose_data_dir(
    override_dir: Option<PathBuf>,
    windows: bool,
    exe_dir: PathBuf,
    user_dir: Option<PathBuf>,
    writable: impl Fn(&std::path::Path) -> bool,
) -> PathBuf {
    if let Some(dir) = override_dir.filter(|d| !d.as_os_str().is_empty()) {
        return dir;
    }
    if windows || writable(&exe_dir) {
        return exe_dir;
    }
    user_dir.unwrap_or(exe_dir)
}

#[cfg(test)]
mod data_dir_tests {
    use super::choose_data_dir;
    use std::path::PathBuf;

    fn p(s: &str) -> PathBuf {
        PathBuf::from(s)
    }

    #[test]
    fn windows_always_keeps_its_files_beside_the_program() {
        let dir = choose_data_dir(None, true, p("C:/Apps/sylarys"), Some(p("C:/cfg")), |_| false);
        assert_eq!(dir, p("C:/Apps/sylarys"));
    }

    #[test]
    fn elsewhere_a_writable_program_folder_is_used_the_same_way() {
        let dir = choose_data_dir(None, false, p("/home/me/sylarys"), Some(p("/home/me/.config/sylarys")), |_| true);
        assert_eq!(dir, p("/home/me/sylarys"));
    }

    #[test]
    fn a_read_only_install_falls_back_to_the_users_config_folder() {
        let dir = choose_data_dir(None, false, p("/usr/bin"), Some(p("/home/me/.config/sylarys")), |_| false);
        assert_eq!(dir, p("/home/me/.config/sylarys"));
    }

    #[test]
    fn with_nowhere_else_to_go_the_program_folder_is_still_the_answer() {
        let dir = choose_data_dir(None, false, p("/usr/bin"), None, |_| false);
        assert_eq!(dir, p("/usr/bin"));
    }

    #[test]
    fn an_explicit_override_wins_on_every_platform_and_an_empty_one_is_ignored() {
        for windows in [true, false] {
            let dir = choose_data_dir(Some(p("/data/syl")), windows, p("/app"), Some(p("/cfg")), |_| true);
            assert_eq!(dir, p("/data/syl"));
        }
        let dir = choose_data_dir(Some(p("")), false, p("/app"), Some(p("/cfg")), |_| true);
        assert_eq!(dir, p("/app"));
    }
}

pub fn load() -> Config {
    let path = config_path().join("vendyr.json");
    let mut cfg: Config = match fs::read_to_string(&path) {
        // Notepad and PowerShell put a byte-order mark at the front of a file
        // they save; without this the whole file would be thrown away as corrupt.
        Ok(text) => serde_json::from_str(text.trim_start_matches('\u{feff}')).unwrap_or_else(|e| {
            eprintln!("[config] {path:?} is corrupt ({e}); using defaults");
            Config::default()
        }),
        Err(_) => Config::default(),
    };
    // Auto-create a stable device id so the cookie/device pair stays consistent.
    if cfg.device_id.trim().is_empty() {
        cfg.device_id = uuid::Uuid::new_v4().to_string();
        save(&cfg);
    }
    cfg
}

/// Load, change and save in one step. Serialised, so a token refresh on one
/// thread cannot undo a setting saved from another.
pub fn update(change: impl FnOnce(&mut Config)) -> Config {
    static LOCK: std::sync::Mutex<()> = std::sync::Mutex::new(());
    let _guard = LOCK.lock().unwrap_or_else(|e| e.into_inner());
    let mut cfg = load();
    change(&mut cfg);
    save(&cfg);
    cfg
}

pub fn save(cfg: &Config) {
    let path = config_path().join("vendyr.json");
    if let Err(e) = fs::write(&path, serde_json::to_string_pretty(cfg).unwrap()) {
        eprintln!("[config] could not write {path:?}: {e}");
    }
}
