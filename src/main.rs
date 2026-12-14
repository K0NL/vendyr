//! Vendyr — HIDIVE to MKV downloader (probe-first build).
//!
//! The whole point of this first milestone is `--probe`: one command that
//! walks the full chain (auth -> episode -> playback -> MPD -> Widevine PSSH
//! -> license challenge from a bundled .wvd -> shield-drm license response)
//! and reports whether the device satisfies HIDIVE's DRM. If the license
//! request comes back with keys, the rest of the pipeline (download, decrypt,
//! mux — all shared with sylarys) will work; if not, we know before writing
//! any adapter code.
//!
//! Pipeline once the probe passes:
//!   HIDIVE login/guest -> access token -> playback API -> DASH MPD
//!   -> Widevine license -> parallel segment download -> CENC decrypt
//!   -> FFmpeg mux -> MKV with subtitles

#![cfg_attr(not(debug_assertions), windows_subsystem = "windows")]

mod cdms;
mod chapters;
mod config;
mod cr_api;
mod cr_auth;
mod cr_drm;
mod crunchy;
mod dates;
mod decrypt;
mod download;
mod fonts;
mod gui;
mod hidive_api;
mod hidive_auth;
mod http;
mod links;
mod mpd;
mod mux;
mod naming;
mod native;
mod pacer;
mod progress;
mod queue;
mod runlog;
mod theme;
mod torrent_view;
mod torrents;
mod update;

use config::Config;
use std::path::{Path, PathBuf};
use std::time::Instant;

pub(crate) const VERSION: &str = env!("CARGO_PKG_VERSION");

#[cfg(windows)]
mod win32 {
    use std::ffi::c_void;

    pub const STD_OUTPUT_HANDLE: u32 = -11i32 as u32;
    pub const STD_ERROR_HANDLE: u32 = -12i32 as u32;
    pub const ATTACH_PARENT_PROCESS: u32 = u32::MAX;

    #[link(name = "kernel32")]
    extern "system" {
        pub fn AllocConsole() -> i32;
        pub fn AttachConsole(process_id: u32) -> i32;
        pub fn GetStdHandle(which: u32) -> *mut c_void;
        pub fn SetStdHandle(which: u32, handle: *mut c_void) -> i32;
        pub fn CreateFileW(
            name: *const u16,
            access: u32,
            share: u32,
            security: *mut c_void,
            disposition: u32,
            flags: u32,
            template: *mut c_void,
        ) -> *mut c_void;
    }

    pub fn usable(handle: *mut c_void) -> bool {
        !handle.is_null() && handle as isize != -1
    }
}

/// The release build is a windows-subsystem program, so that opening the GUI
/// shows no console. CLI mode therefore has to find somewhere to print: output
/// that is already redirected is left alone, otherwise the terminal that
/// started us is used, and only failing that is a new console opened.
fn ensure_console_for_cli() {
    #[cfg(windows)]
    unsafe {
        use win32::*;
        if usable(GetStdHandle(STD_OUTPUT_HANDLE)) {
            return;
        }
        if AttachConsole(ATTACH_PARENT_PROCESS) == 0 {
            AllocConsole();
        }
        // Attaching does not always hand out the standard handles; point any
        // that are still missing at the console we now have.
        for which in [STD_OUTPUT_HANDLE, STD_ERROR_HANDLE] {
            if !usable(GetStdHandle(which)) {
                let name: Vec<u16> = "CONOUT$\0".encode_utf16().collect();
                let h = CreateFileW(
                    name.as_ptr(),
                    0xC000_0000, // GENERIC_READ | GENERIC_WRITE
                    0x3,         // FILE_SHARE_READ | FILE_SHARE_WRITE
                    std::ptr::null_mut(),
                    3, // OPEN_EXISTING
                    0,
                    std::ptr::null_mut(),
                );
                if usable(h) {
                    SetStdHandle(which, h);
                }
            }
        }
    }
}

fn main() {
    let args: Vec<String> = std::env::args().skip(1).collect();

    // An update leaves the program it replaced beside this one, since a
    // running program cannot be deleted. It can be now.
    if let Ok(exe) = std::env::current_exe() {
        update::clean_leftovers(&exe);
    }

    // No arguments (or an explicit --gui) opens the window instead of the CLI.
    // So does a torrent to open: a magnet link clicked in a browser, a
    // .torrent file opened from Explorer.
    let link = links::link_argument(&args);
    if args.is_empty() || args.iter().any(|a| a == "--gui") || link.is_some() {
        // One window takes links for this profile. With one already open, a
        // link goes to it and this copy leaves: two would fight over the
        // torrents.
        let window = links::claim_window();
        match (&link, &window) {
            (Some(link), None) => {
                if links::hand_over(link).is_ok() {
                    return;
                }
            }
            (_, Some(_)) => links::forget_handed_over(),
            (None, None) => {}
        }
        if let Err(e) = gui::run_gui(link, window) {
            eprintln!("gui error: {e}");
            std::process::exit(1);
        }
        return;
    }
    ensure_console_for_cli();

    // Torrent commands run before the async runtime exists: the torrent
    // engine brings its own.
    if let Some(result) = torrents::cli(&args) {
        if let Err(e) = result {
            eprintln!("error: {e}");
            std::process::exit(1);
        }
        return;
    }

    let runtime = tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()
        .expect("tokio runtime");

    // `--cr` hands everything after it to the Crunchyroll command line, which
    // takes the options Sylarys did.
    if let Some(at) = args.iter().position(|a| a == "--cr" || a == "--crunchyroll") {
        let mut rest = args.clone();
        rest.remove(at);
        let cli = match crunchy::Cli::parse(rest) {
            Ok(c) => c,
            Err(msg) => {
                eprintln!("error: {msg}");
                eprintln!("run with --cr --help for usage");
                std::process::exit(2);
            }
        };
        if let Err(e) = runtime.block_on(crunchy::run_cli(cli)) {
            eprintln!("error: {e}");
            std::process::exit(1);
        }
        return;
    }

    if let Err(e) = runtime.block_on(run(args)) {
        eprintln!("error: {e}");
        std::process::exit(1);
    }
}

async fn run(args: Vec<String>) -> Result<(), String> {
    if args.iter().any(|a| a == "--version") {
        println!("vendyr {VERSION}");
        return Ok(());
    }
    if args.iter().any(|a| a == "--help" || a == "-h") {
        print_help();
        return Ok(());
    }

    if args.iter().any(|a| a == "--update") {
        return update_cmd(args.iter().any(|a| a == "--force")).await;
    }

    let mut cfg = config::load();
    // The device files are inside the program. A copy that has only ever been
    // run from the command line has none on disk yet, so write them out here
    // as the window does when it opens.
    if cdms::list_bundled().is_empty() {
        cdms::ensure_bundled();
    }
    let http = http::build_client();
    let mut auth = hidive_auth::HidiveAuth::new(&cfg, http.clone());

    // Login handling: --hidive-login email:password performs a full login and
    // persists the rotated tokens. Otherwise reuse the saved refresh token,
    // falling back to guest checkin when there is none (free content only).
    if let Some(cred) = arg_value(&args, "--hidive-login") {
        let (email, password) = cred.split_once(':').ok_or("--hidive-login wants email:password")?;
        println!("logging in as {email}...");
        let pair = auth.login(email.trim(), password).await?;
        let mut cfg2 = Config::load();
        cfg2.hidive_refresh_token = pair.refresh_token.clone();
        Config::save(&cfg2);
        cfg.hidive_refresh_token = pair.refresh_token.clone();
        // Rebuild the client so it holds the fresh refresh token; the one
        // built above was constructed before login and still has an empty one.
        auth = hidive_auth::HidiveAuth::new(&cfg, http.clone());
        // Seed the cache with the access token from the login response so the
        // probe can use it immediately (the 90s refresh window doesn't apply).
        auth.seed_cache(&pair.authorisation_token).await;
        println!("login ok, tokens saved to vendyr.json");
    }

    // Probe mode is the priority for this build.
    if let Some(target) = arg_value(&args, "--probe") {
        return probe(&auth, &mut cfg, target.trim()).await;
    }

    // Download mode: vendyr --download "show name" (or a bare vod id)
    if let Some(target) = arg_value(&args, "--download") {
        return download_cmd(&auth, &mut cfg, target.trim()).await;
    }

    // Search convenience: vendyr --search "show name"
    if let Some(query) = arg_value(&args, "--search") {
        let token = ensure_token(&auth, &mut cfg).await?;
        let hits = hidive_api::search_series(&http, &token, query.as_str()).await?;
        if hits.is_empty() {
            println!("no results for '{query}'");
        }
        for (id, title) in &hits {
            println!("{id}  {title}");
        }
        return Ok(());
    }

    print_help();
    Ok(())
}

/// `--update`: install the latest release over this program, if it is newer.
/// `--force` installs it even when it is not, which puts back a clean copy.
async fn update_cmd(force: bool) -> Result<(), String> {
    let latest = update::latest().await?;
    if !force && !update::is_newer(&latest.tag, VERSION) {
        println!("vendyr {VERSION} is the latest version");
        return Ok(());
    }
    let exe = std::env::current_exe().map_err(|e| e.to_string())?;
    println!("installing {} over vendyr {VERSION}...", latest.tag);
    let shown = std::sync::atomic::AtomicU32::new(0);
    update::install(&latest, &exe, |done| {
        let tenth = (done * 10.0) as u32;
        if shown.swap(tenth, std::sync::atomic::Ordering::Relaxed) != tenth {
            println!("  downloaded {}%", tenth * 10);
        }
    })
    .await?;
    println!("installed {}. It takes effect the next time vendyr starts.", latest.tag);
    Ok(())
}

/// Make sure we have a usable access token: saved refresh token first, else
/// guest checkin (and persist nothing — guest tokens expire quickly anyway).
async fn ensure_token(auth: &hidive_auth::HidiveAuth, cfg: &mut Config) -> Result<String, String> {
    if cfg.hidive_refresh_token.trim().is_empty() {
        println!("no saved tokens; using guest checkin (free/preview content only)");
        let pair = auth.guest_checkin().await?;
        println!("guest session ok (access token lasts ~10 min)");
        return Ok(pair.authorisation_token);
    }
    // The API refuses refreshes until the access token has <=90s left, so on a
    // cold start (no cached access token) a refresh attempt gets a 429/400.
    // That's expected: only the last-90s window works. Tell the user clearly
    // instead of silently demoting them to a guest session.
    match auth.token().await {
        Ok(t) => Ok(t),
        Err(e) => {
            println!("saved token failed ({e})");
            println!("note: HIDIVE only allows a refresh when the old access token has <=90s left,");
            println!("      so cold starts can't refresh. Falling back to guest checkin.");
            let pair = auth.guest_checkin().await?;
            Ok(pair.authorisation_token)
        }
    }
}


/// The make-or-break test: full chain for one episode, ending at the
/// shield-drm license server with a real challenge from a bundled .wvd.
async fn probe(auth: &hidive_auth::HidiveAuth, cfg: &mut Config, target: &str) -> Result<(), String> {
    let started = Instant::now();
    let http = auth.http().clone();

    println!("== vendyr probe ==");
    println!("target: {target}");

    // 1. Auth.
    let token = ensure_token(auth, cfg).await?;
    println!("[1/6] auth ok ({:.1}s)", started.elapsed().as_secs_f64());

    // 2. Resolve target: bare vod id, or search -> first series -> first season -> first episode.
    let vod_id: u64 = if let Ok(id) = target.parse() {
        id
    } else {
        println!("[2/6] searching '{target}'...");
        let hits = hidive_api::search_series(&http, &token, target).await?;
        let (series_id, series_title) = hits.first().ok_or_else(|| format!("no series found for '{target}'"))?;
        println!("      series: {series_title} (id {series_id})");
        let series = hidive_api::get_series(&http, &token, *series_id).await?;
        let season = series.seasons.first().ok_or("series has no seasons")?;
        println!("      season: {} (id {})", season.title, season.id);
        let page = hidive_api::get_season(&http, &token, season.id).await?;
        let ep = page.episodes.first().ok_or("season has no episodes")?;
        println!("      episode: {} (vod id {})", ep.title, ep.id);
        ep.id
    };
    println!("[2/6] resolved vod id {vod_id}");

    // 3. Episode detail -> playback callback.
    let detail = hidive_api::get_episode(&http, &token, vod_id).await?;
    let callback = detail
        .player_url_callback
        .as_deref()
        .ok_or("no playerUrlCallback — account cannot access this episode (subscription/geo)?")?;
    println!("[3/6] episode '{}' ok", detail.title);

    // 4. Playback context -> DASH url + DRM jwt.
    let playback = hidive_api::get_playback(&http, &token, callback).await?;
    let dash = playback.dash.first().ok_or("playback returned no DASH manifests")?;
    println!(
        "[4/6] playback ok: key systems {:?}, {} subtitle tracks",
        dash.drm.key_systems,
        dash.subtitles.len()
    );

    // 5. MPD -> Widevine PSSH.
    let mpd_resp = http
        .get(&dash.url)
        .send()
        .await
        .map_err(|e| format!("MPD fetch failed: {e}"))?;
    if !mpd_resp.status().is_success() {
        return Err(format!("MPD fetch: HTTP {}", mpd_resp.status().as_u16()));
    }
    let mpd_xml = mpd_resp.text().await.map_err(|e| e.to_string())?;
    println!("[5/6] MPD fetched ({} bytes)", mpd_xml.len());
    let pssh = hidive_api::widevine_pssh_from_mpd(&mpd_xml).ok_or_else(|| {
        // Dump the head of the MPD so a parse failure is diagnosable.
        let head: String = mpd_xml.chars().take(200).collect();
        format!("no Widevine PSSH found in the MPD; head: {head}")
    })?;
    println!("[5/6] Widevine PSSH found");

    // 6. License: real challenge from each bundled .wvd until one works.
    println!("[6/6] license probe against {} ...", dash.drm.url);
    let wvd_dir = bundled_wvd_dir();
    let mut devices: Vec<PathBuf> = Vec::new();
    if let Some(dir) = &wvd_dir {
        if let Ok(entries) = std::fs::read_dir(dir) {
            for e in entries.flatten() {
                if e.path().extension().map(|x| x == "wvd").unwrap_or(false) {
                    devices.push(e.path());
                }
            }
        }
    }
    if let Some(explicit) = cfg.wvd.as_ref() {
        devices.insert(0, PathBuf::from(explicit));
    }
    if devices.is_empty() {
        return Err("no .wvd device files found (cdms/ beside the exe, or --wvd)".into());
    }

    let mut any_keys = false;
    for dev in &devices {
        let name = dev.file_name().map(|n| n.to_string_lossy().to_string()).unwrap_or_default();
        match probe_device(&dev, &pssh, &dash.drm.jwt_token, &dash.drm.url).await {
            Ok(keys) => {
                println!("  [OK]   {name}: {} content keys", keys.len());
                any_keys = true;
                // One working device is enough to prove the concept.
                break;
            }
            Err(e) => println!("  [fail] {name}: {}", hidive_auth::truncate(&e)),
        }
    }

    if any_keys {
        println!("\nPROBE PASSED — shield-drm accepts the bundled devices.");
        println!("Total: {:.1}s", started.elapsed().as_secs_f64());
        Ok(())
    } else {
        println!("\nPROBE FAILED — no device satisfied the license server.");
        println!("Total: {:.1}s", started.elapsed().as_secs_f64());
        Err("all devices rejected".into())
    }
}

/// One license round-trip with a single .wvd device. Returns the content
/// key (kid, key) pairs on success.
async fn probe_device(
    wvd_path: &Path,
    pssh_b64: &str,
    jwt: &str,
    license_url: &str,
) -> Result<Vec<(Vec<u8>, Vec<u8>)>, String> {
    use std::io::BufReader;
    use widevine::{Cdm, Device, LicenseType, Pssh};

    let wvd_owned = wvd_path.to_path_buf();
    let pssh_owned = pssh_b64.to_string();
    let (challenge, request) = tokio::task::spawn_blocking(move || -> Result<(Vec<u8>, widevine::CdmLicenseRequest), String> {
        let file = std::fs::File::open(&wvd_owned).map_err(|e| format!("cannot open device: {e}"))?;
        let device = Device::read_wvd(BufReader::new(file)).map_err(|e| format!("bad wvd: {e}"))?;
        let cdm = Cdm::new(device);
        let pssh = Pssh::from_b64(&pssh_owned).map_err(|e| format!("bad pssh: {e}"))?;
        let request = cdm
            .open()
            .get_license_request(pssh, LicenseType::STREAMING)
            .map_err(|e| format!("license request failed: {e}"))?;
        let challenge = request.challenge().map_err(|e| format!("challenge failed: {e}"))?;
        Ok((challenge, request))
    })
    .await
    .map_err(|e| format!("task panicked: {e}"))??;

    let http = http::build_client();
    let resp = http
        .post(license_url)
        .header(reqwest::header::AUTHORIZATION, format!("Bearer {jwt}"))
        // Same X-Drm-Info aniDL sends: base64 of {"system":"com.widevine.alpha"}
        .header("X-Drm-Info", "eyJzeXN0ZW0iOiJjb20ud2lkZXZpbmUuYWxwaGEifQ==")
        .header(reqwest::header::CONTENT_TYPE, "application/octet-stream")
        .header(reqwest::header::ORIGIN, "https://www.hidive.com")
        .header(reqwest::header::REFERER, "https://www.hidive.com/")
        .body(challenge)
        .send()
        .await
        .map_err(|e| format!("license request send failed: {e}"))?;

    let status = resp.status();
    let bytes = resp.bytes().await.map_err(|e| e.to_string())?;
    if !status.is_success() {
        return Err(format!(
            "HTTP {}: {}",
            status.as_u16(),
            hidive_auth::truncate(&String::from_utf8_lossy(&bytes))
        ));
    }

    // shield-drm may return the raw license protobuf or a {"license": "<b64>"} wrapper.
    use base64::Engine;
    let license: Vec<u8> = if bytes.first() == Some(&b'{') {
        #[derive(serde::Deserialize)]
        struct Wrapper {
            #[serde(default)]
            license: String,
        }
        let text = String::from_utf8_lossy(&bytes).to_string();
        let parsed: Wrapper = serde_json::from_str(&text).map_err(|e| format!("bad license wrapper: {e}"))?;
        base64::engine::general_purpose::STANDARD
            .decode(parsed.license.trim())
            .map_err(|e| format!("license not base64: {e}"))? 
    } else {
        bytes.to_vec()
    };

    decrypt_keys(&request, &license)
}

const VALIDATE_SECONDS: u32 = 5;

/// Base for resolving relative segment urls: everything up to and including
/// the last '/' of the manifest url (DASH relative resolution).
fn mpd_base_url(mpd_url: &str) -> String {
    // Strip query/fragment first: the hdnea token embeds raw slashes in its
    // acl, so a plain rfind('/') would cut the base mid-query.
    let clean = mpd_url.split(['?', '#']).next().unwrap_or(mpd_url);
    match clean.rfind('/') {
        Some(i) => clean[..=i].to_string(),
        None => clean.to_string(),
    }
}

/// Download one track (init + segments) and concatenate into one raw file.
/// HIDIVE CDN urls are path-signed (hdntl); no bearer needed.
async fn fetch_track(
    track: &mpd::Track,
    label: &str,
    work: &Path,
    concurrency: usize,
) -> Result<PathBuf, String> {
    let mut urls: Vec<String> = Vec::new();
    if !track.init_url.is_empty() {
        urls.push(track.init_url.clone());
    }
    if track.media_urls.is_empty() {
        return Err(format!("{label} track has no segment URLs"));
    }
    urls.extend(track.media_urls.iter().cloned());
    let seg_dir = work.join(format!("{label}_segs"));
    download::download_segments(&urls, &seg_dir, concurrency, None).await?;
    let ordered: Vec<PathBuf> = urls
        .iter()
        .enumerate()
        .map(|(i, u)| seg_dir.join(download::segment_name(u, i)))
        .collect();
    let raw = work.join(format!("{label}_raw.mp4"));
    download::concat_files(&ordered, &raw)?;
    Ok(raw)
}

/// Full download: resolve -> playback -> MPD -> license -> segments ->
/// decrypt -> mux. Everything here is the proven probe chain plus the
/// sylarys download/decrypt/mux machinery, minus Crunchyroll specifics.
async fn download_cmd(
    auth: &hidive_auth::HidiveAuth,
    cfg: &mut Config,
    target: &str,
) -> Result<(), String> {
    let token = ensure_token(auth, cfg).await?;
    let http = auth.http().clone();

    // 1. Resolve target to a vod id (+ display titles for metadata).
    let (vod_id, series_title, episode_title) = if let Ok(id) = target.parse::<u64>() {
        let detail = hidive_api::get_episode(&http, &token, id).await?;
        (id, String::new(), detail.title)
    } else {
        println!("searching '{target}'...");
        let hits = hidive_api::search_series(&http, &token, target).await?;
        let (series_id, series_title) = hits
            .first()
            .ok_or_else(|| format!("no series found for '{target}'"))?;
        let series = hidive_api::get_series(&http, &token, *series_id).await?;
        let season = series.seasons.first().ok_or("series has no seasons")?;
        let page = hidive_api::get_season(&http, &token, season.id).await?;
        let ep = page.episodes.first().ok_or("season has no episodes")?;
        (ep.id, series_title.clone(), ep.title.clone())
    };
    let job = EpisodeJob { vod_id, series_title: &series_title, episode_title: &episode_title, season: 1, episode: None };
    download_episode(&http, &token, cfg, &job).await.map(|_| ())
}

#[derive(Clone, Copy)]
pub(crate) struct EpisodeJob<'a> {
    pub vod_id: u64,
    pub series_title: &'a str,
    pub episode_title: &'a str,
    pub season: i64,
    /// The episode's number when the listing gave one; otherwise it is read
    /// off the front of the title.
    pub episode: Option<i64>,
}

/// Where one episode's intermediate files live while it is being made.
pub(crate) fn work_dir(vod_id: u64) -> PathBuf {
    std::env::temp_dir().join(format!("vendyr_{vod_id}"))
}

/// One episode, from playback context to the finished file, whose path is
/// returned. Reports its stages through `progress` and stops between them
/// once a cancel has been requested; both are no-ops for the CLI.
pub(crate) async fn download_episode(
    http: &reqwest::Client,
    token: &str,
    cfg: &Config,
    job: &EpisodeJob<'_>,
) -> Result<PathBuf, String> {
    let started = Instant::now();
    let EpisodeJob { vod_id, series_title, episode_title, season, episode } = *job;
    progress::begin_episode();
    progress::stage("Preparing", 0.0, 0.03);
    println!("downloading: {series_title} - {episode_title} (vod {vod_id})");

    // 2. Playback context.
    let detail = hidive_api::get_episode(&http, &token, vod_id).await?;
    let callback = detail
        .player_url_callback
        .as_deref()
        .ok_or("no playerUrlCallback — cannot access this episode")?;
    let playback = hidive_api::get_playback(&http, &token, callback).await?;
    let dash = playback.dash.first().ok_or("playback returned no DASH manifests")?;
    // where the intro and credits are, for the chapters written at the end
    let markers = chapters::hidive_markers(&playback.skip_markers, &playback.extended_skip_markers);

    // 3. MPD -> tracks.
    let mpd_xml = http
        .get(&dash.url)
        .send()
        .await
        .map_err(|e| format!("MPD fetch failed: {e}"))?
        .error_for_status()
        .map_err(|e| format!("MPD fetch: {e}"))?
        .text()
        .await
        .map_err(|e| e.to_string())?;
    mux::set_ffmpeg_override(cfg.ffmpeg_path.as_deref());
    // Segment urls in the manifest are relative; the DASH base is the MPD's own url.
    let mpd_base = mpd_base_url(&dash.url);
    // Every audio track is asked for; which ones are kept is decided below,
    // where a language can be matched loosely ("ja" against "ja-JP").
    let streams = mpd::parse_streams(&mpd_xml, &cfg.video_quality, &[], mpd::Addressing::hidive(&mpd_base))?;
    println!(
        "manifest: {} video track, {} audio track(s)",
        streams.video.representation_id,
        streams.audio.len()
    );

    // 4. License: try bundled devices until one returns keys.
    progress::check_cancel()?;
    progress::stage("Getting license", 0.03, 0.06);
    let pssh = hidive_api::widevine_pssh_from_mpd(&mpd_xml)
        .or_else(|| streams.pssh.clone())
        .ok_or("no Widevine PSSH found")?;
    let mut keys: Option<Vec<(Vec<u8>, Vec<u8>)>> = None;
    let mut devices: Vec<PathBuf> = Vec::new();
    if let Some(dir) = bundled_wvd_dir() {
        if let Ok(entries) = std::fs::read_dir(dir) {
            for e in entries.flatten() {
                if e.path().extension().map(|x| x == "wvd").unwrap_or(false) {
                    devices.push(e.path());
                }
            }
        }
    }
    if let Some(explicit) = cfg.wvd.as_ref() {
        devices.insert(0, PathBuf::from(explicit));
    }
    for dev in &devices {
        match probe_device(dev, &pssh, &dash.drm.jwt_token, &dash.drm.url).await {
            Ok(k) if !k.is_empty() => {
                keys = Some(k);
                break;
            }
            Ok(_) => continue,
            Err(e) => println!("  device {} failed: {}", dev.display(), hidive_auth::truncate(&e)),
        }
    }
    let keys = keys.ok_or("no .wvd device could obtain a license")?;
    println!("license ok: {} key(s)", keys.len());

    // 5. Temp workspace + track downloads.
    let work = work_dir(vod_id);
    let _ = std::fs::remove_dir_all(&work);
    std::fs::create_dir_all(&work).map_err(|e| e.to_string())?;

    progress::check_cancel()?;
    progress::stage("Downloading video", 0.06, 0.72);
    let video_raw = fetch_track(&streams.video, "video", &work, cfg.concurrency).await?;

    // Pick the audio: the wanted language first, else whatever is there,
    // then the second language or every other track when those are asked for.
    let episode_tag = episode_title.split(" - ").next().unwrap_or(episode_title).trim();
    let picked = pick_audio_tracks(&streams.audio, cfg, episode_tag)?;
    let mut audio_raws: Vec<(String, PathBuf)> = Vec::new();
    for (i, (lang, track)) in picked.iter().enumerate() {
        progress::check_cancel()?;
        let each = (0.80 - 0.72) / picked.len() as f32;
        let from = 0.72 + each * i as f32;
        let name = if lang.is_empty() { "audio".to_string() } else { format!("{lang} audio") };
        progress::stage(&format!("Downloading {name}"), from, from + each);
        let label = if i == 0 { "audio".to_string() } else { format!("audio{i}") };
        let raw = fetch_track(track, &label, &work, cfg.concurrency).await?;
        audio_raws.push((lang.clone(), raw));
    }
    println!("downloads complete ({:.1}s)", started.elapsed().as_secs_f64());

    // 6. Decrypt with the first key that produces a decodable file.
    progress::check_cancel()?;
    progress::stage("Decrypting", 0.80, 0.88);
    let out_dir = PathBuf::from(&cfg.output_dir);
    std::fs::create_dir_all(&out_dir).map_err(|e| e.to_string())?;
    let video_plain = work.join("video_dec.mp4");
    let mut dec_err = "no candidate keys".to_string();
    let mut video_ok = false;
    for key in &keys {
        if decrypt::decrypt_file(&video_raw, &key.1, &video_plain).is_err() {
            continue;
        }
        let size = std::fs::metadata(&video_plain).map(|m| m.len()).unwrap_or(0);
        if size < 1024 {
            continue;
        }
        match decrypt::validate_media(&video_plain, VALIDATE_SECONDS) {
            Ok(()) => {
                video_ok = true;
                break;
            }
            Err(e) => dec_err = format!("did not decode after decryption: {e}"),
        }
    }
    if !video_ok {
        return Err(format!("video decrypt failed ({dec_err})"));
    }
    let mut audio_plains: Vec<PathBuf> = Vec::new();
    let mut audio_langs: Vec<String> = Vec::new();
    for (i, (lang, audio_raw)) in audio_raws.iter().enumerate() {
        let audio_plain = work.join(if i == 0 { "audio_dec.m4a".to_string() } else { format!("audio{i}_dec.m4a") });
        let audio_ok = keys.iter().any(|key| {
            decrypt::decrypt_file(audio_raw, &key.1, &audio_plain).is_ok()
                && std::fs::metadata(&audio_plain).map(|m| m.len()).unwrap_or(0) > 1024
        });
        if audio_ok {
            audio_plains.push(audio_plain);
            audio_langs.push(lang.clone());
        } else if i == 0 {
            return Err("audio decrypt failed with every key".into());
        } else {
            progress::emit(progress::GuiEvent::Status(format!("{lang} audio skipped: it did not decrypt")));
            progress::note(&format!("{lang} audio did not decrypt"), episode_tag);
        }
    }
    println!("decrypted ({:.1}s)", started.elapsed().as_secs_f64());

    // 7. Subtitles: vtt tracks from the playback JSON, matching cfg.subs_langs.
    progress::check_cancel()?;
    progress::stage("Fetching subtitles", 0.88, 0.90);
    let mut sub_files: Vec<(PathBuf, String)> = Vec::new();
    if !cfg.subs_langs.is_empty() {
        // only the vtt tracks can be used, so only they count as offered
        let offered: Vec<String> =
            dash.subtitles.iter().filter(|st| st.format == "vtt").map(|st| st.language.clone()).collect();

        // Say what the episode carries and name each requested language it
        // lacks, now and in the closing summary: skipped quietly, a missing
        // language looks exactly like one that was never asked for.
        let listed = if offered.is_empty() { "none".to_string() } else { offered.join(", ") };
        println!("subtitle tracks offered: {listed}");
        progress::emit(progress::GuiEvent::Status(format!("subtitle tracks offered: {listed}")));
        for lang in missing_subtitle_langs(&cfg.subs_langs, &offered) {
            println!("no {lang} subtitles on this episode");
            progress::emit(progress::GuiEvent::Status(format!("no {lang} subtitles on this episode")));
            progress::note(&format!("no {lang} subtitles"), episode_tag);
        }

        for st in dash.subtitles.iter().filter(|st| st.format == "vtt" && subtitle_wanted(&st.language, &cfg.subs_langs)) {
            // Muxed into the output below, so it stays with the other
            // intermediates instead of being left beside the finished file.
            let dest = work.join(mux::sanitize_filename(&format!("subs_{}.vtt", st.language)));
            let fetched = match http.get(&st.url).send().await {
                Ok(resp) if resp.status().is_success() => match resp.bytes().await {
                    Ok(bytes) => std::fs::write(&dest, &bytes).map_err(|e| e.to_string()),
                    Err(e) => Err(e.to_string()),
                },
                Ok(resp) => Err(format!("HTTP {}", resp.status().as_u16())),
                Err(e) => Err(e.to_string()),
            };
            match fetched {
                Ok(()) => sub_files.push((dest, st.language.clone())),
                // a track that is offered but would not come down is worth
                // knowing about too: the file is finished without it
                Err(e) => {
                    eprintln!("subtitle {} failed: {e}", st.language);
                    progress::emit(progress::GuiEvent::Status(format!("{} subtitles could not be fetched: {e}", st.language)));
                    progress::note(&format!("{} subtitles could not be fetched", st.language), episode_tag);
                }
            }
        }
    }

    // 8. Mux.
    progress::check_cancel()?;
    let encoding = !cfg.video_encoder.trim().is_empty() && !cfg.video_encoder.trim().eq_ignore_ascii_case("copy");
    progress::stage(if encoding { "Encoding video" } else { "Muxing" }, 0.90, 1.0);
    // HIDIVE titles carry their own number ("E3 - ..."); the name is built
    // from the number and the title apart, the same way for both services.
    let (numbered, plain_title) = naming::split_numbered_title(episode_title);
    let episode_num: i64 = episode.or(numbered).unwrap_or(1);
    let named = naming::Episode { series: series_title, season, episode: episode_num, title: plain_title };
    let mut file_name = naming::stem(&cfg.name_template, &named);
    if audio_langs.len() > 1 {
        file_name.push_str(&format!(" [{}]", audio_langs.join("+")));
    }
    // verbatim, as the setting says: brackets are the user's to type
    let tag = mux::sanitize_filename(cfg.name_tag.trim());
    if !tag.is_empty() {
        file_name.push_str(&format!(" {tag}"));
    }
    let ext = if cfg.container.eq_ignore_ascii_case("mp4") { "mp4" } else { "mkv" };
    let folder = out_dir.join(naming::folder(&cfg.folders, &named));
    std::fs::create_dir_all(&folder).map_err(|e| format!("cannot create {}: {e}", folder.display()))?;
    let output = folder.join(format!("{file_name}.{ext}"));
    let shown_title = if plain_title.is_empty() { episode_title } else { plain_title };
    let subs_refs: Vec<(&Path, &str, &str)> = sub_files
        .iter()
        .map(|(p, l)| (p.as_path(), l.as_str(), l.as_str()))
        .collect();
    let lang_refs: Vec<&str> = audio_langs.iter().map(|l| l.as_str()).collect();
    let audio_refs: Vec<&Path> = audio_plains.iter().map(|p| p.as_path()).collect();
    // Skip markers: where the intro, credits, recap and preview are, written
    // into the file as chapters so a player can offer to skip them as the
    // service's own does.
    let chapter_list = chapters::build_chapters(&markers, streams.duration_seconds);
    let chapters_file = if chapter_list.is_empty() {
        None
    } else {
        let path = work.join("chapters.ffmeta");
        std::fs::write(&path, chapters::to_ffmetadata(&chapter_list)).ok().map(|_| path)
    };
    let line = match &chapters_file {
        Some(_) => format!("skip markers: {}", chapters::describe(&chapter_list)),
        None => "skip markers: none published for this episode".to_string(),
    };
    println!("{line}");
    progress::emit(progress::GuiEvent::Status(line));

    let opts = mux::MuxOptions {
        container: ext,
        audio_bitrate: cfg.audio_reencode.then_some(cfg.audio_quality.as_str()),
        video_encoder: &cfg.video_encoder,
        video_crf: &cfg.video_crf,
        video_preset: &cfg.video_preset,
        video_bit_depth: &cfg.video_bit_depth,
        extra_args: &cfg.ffmpeg_extra,
        duration_secs: streams.duration_seconds,
        chapters: chapters_file.as_deref(),
        fonts: &[],
    };
    mux::mux_tracks(
        &output,
        &video_plain,
        &audio_refs,
        &subs_refs,
        &lang_refs,
        shown_title,
        &series_title,
        season,
        episode_num,
        &opts,
    )?;
    println!("muxed: {}", output.display());

    // 9. Cleanup.
    if cfg.keep_raw {
        println!("keeping raw files in {}", work.display());
    } else {
        let _ = std::fs::remove_dir_all(&work);
    }
    println!("done in {:.1}s", started.elapsed().as_secs_f64());
    Ok(output)
}

/// Whether two language tags name the same language. The manifest and the
/// settings do not always spell one alike: "ja" against "ja-JP", "jpn",
/// "en_US". A region only tells two apart when both carry one, so "es-419"
/// and "es-ES" stay different while "es" matches either.
fn same_language(a: &str, b: &str) -> bool {
    fn parts(tag: &str) -> (String, String) {
        let t = tag.trim().to_lowercase().replace('_', "-");
        let (lang, region) = t.split_once('-').unwrap_or((t.as_str(), ""));
        let lang = match lang {
            "jpn" => "ja",
            "eng" => "en",
            "spa" => "es",
            "por" => "pt",
            "fra" | "fre" => "fr",
            "deu" | "ger" => "de",
            "ita" => "it",
            "kor" => "ko",
            "zho" | "chi" => "zh",
            "ara" => "ar",
            "rus" => "ru",
            other => other,
        };
        (lang.to_string(), region.to_string())
    }
    let (la, ra) = parts(a);
    let (lb, rb) = parts(b);
    !la.is_empty() && la == lb && (ra.is_empty() || rb.is_empty() || ra == rb)
}

/// Whether a subtitle track is in one of the languages asked for. A requested
/// "en" takes "en-US"; two tags for the same language match however they are
/// spelt, as with audio.
fn subtitle_wanted(language: &str, wanted: &[String]) -> bool {
    let offered = language.to_lowercase();
    wanted.iter().map(|w| w.trim()).filter(|w| !w.is_empty()).any(|w| offered.contains(&w.to_lowercase()) || same_language(language, w))
}

/// The requested subtitle languages that none of the offered tracks covers,
/// in the order they were asked for.
fn missing_subtitle_langs(wanted: &[String], offered: &[String]) -> Vec<String> {
    wanted
        .iter()
        .map(|w| w.trim())
        .filter(|w| !w.is_empty())
        .filter(|w| !offered.iter().any(|o| subtitle_wanted(o, &[w.to_string()])))
        .map(str::to_string)
        .collect()
}

#[cfg(test)]
mod subtitle_choice_tests {
    use super::*;

    fn langs(v: &[&str]) -> Vec<String> {
        v.iter().map(|s| s.to_string()).collect()
    }

    #[test]
    fn a_language_the_episode_lacks_is_named_and_one_it_has_is_not() {
        let offered = langs(&["en-US", "es-419"]);
        assert_eq!(missing_subtitle_langs(&langs(&["en-US", "ja-JP"]), &offered), ["ja-JP"]);
        assert!(missing_subtitle_langs(&langs(&["en-US"]), &offered).is_empty());
        assert_eq!(missing_subtitle_langs(&langs(&["ja-JP", "de-DE"]), &offered), ["ja-JP", "de-DE"], "in the order asked for");
    }

    #[test]
    fn every_requested_language_is_missing_from_an_episode_with_no_subtitles() {
        assert_eq!(missing_subtitle_langs(&langs(&["en-US", "ja-JP"]), &[]), ["en-US", "ja-JP"]);
        assert!(missing_subtitle_langs(&[], &[]).is_empty(), "nothing asked for, nothing missing");
        assert!(missing_subtitle_langs(&langs(&["", "  "]), &[]).is_empty(), "a blank entry is not a language");
    }

    #[test]
    fn tags_for_one_language_count_as_present_however_they_are_spelt() {
        assert!(missing_subtitle_langs(&langs(&["en-US"]), &langs(&["en"])).is_empty());
        assert!(missing_subtitle_langs(&langs(&["en"]), &langs(&["en-US"])).is_empty());
        assert!(missing_subtitle_langs(&langs(&["ja-JP"]), &langs(&["jpn"])).is_empty());
        assert!(missing_subtitle_langs(&langs(&["EN-us"]), &langs(&["en-US"])).is_empty());
    }

    #[test]
    fn a_different_region_of_the_same_language_does_not_stand_in() {
        assert_eq!(missing_subtitle_langs(&langs(&["es-ES"]), &langs(&["es-419"])), ["es-ES"]);
        assert_eq!(missing_subtitle_langs(&langs(&["pt-PT"]), &langs(&["pt-BR", "en-US"])), ["pt-PT"]);
    }

    #[test]
    fn only_tracks_in_a_requested_language_are_taken() {
        let wanted = langs(&["en-US", "ja-JP"]);
        assert!(subtitle_wanted("en-US", &wanted));
        assert!(subtitle_wanted("ja-JP", &wanted));
        assert!(!subtitle_wanted("es-419", &wanted));
        assert!(!subtitle_wanted("en-US", &[]));
    }
}

/// The audio tracks to keep from a manifest, the main one first: the wanted
/// language (or the first track when it is absent), then the second language
/// if one is set, or every other track when all dubs are wanted.
fn pick_audio_tracks(
    available: &[(String, mpd::Track)],
    cfg: &Config,
    episode: &str,
) -> Result<Vec<(String, mpd::Track)>, String> {
    let want = cfg.audio_lang.trim();
    let main = available
        .iter()
        .position(|(lang, _)| !want.is_empty() && same_language(lang, want))
        .unwrap_or(0);
    let (main_lang, main_track) = available.get(main).ok_or("manifest carries no audio track")?;
    if !want.is_empty() && !main_lang.is_empty() && !same_language(main_lang, want) {
        progress::emit(progress::GuiEvent::Status(format!("no {want} audio here; using {main_lang}")));
        progress::note(&format!("no {want} audio, used {main_lang}"), episode);
    }
    let mut picked = vec![(main_lang.clone(), main_track.clone())];

    if cfg.include_dubs {
        for (i, (lang, track)) in available.iter().enumerate() {
            if i != main && !picked.iter().any(|(l, _)| !l.is_empty() && l.eq_ignore_ascii_case(lang)) {
                picked.push((lang.clone(), track.clone()));
            }
        }
    } else {
        let second = cfg.audio_lang2.trim();
        if !second.is_empty() && !same_language(second, main_lang) {
            match available.iter().enumerate().find(|(i, (lang, _))| *i != main && same_language(lang, second)) {
                Some((_, (lang, track))) => picked.push((lang.clone(), track.clone())),
                None => {
                    progress::emit(progress::GuiEvent::Status(format!("no {second} audio on this episode")));
                    progress::note(&format!("no {second} audio"), episode);
                }
            }
        }
    }
    Ok(picked)
}

#[cfg(test)]
mod audio_choice_tests {
    use super::*;

    fn track(id: &str) -> mpd::Track {
        mpd::Track {
            base_url: String::new(),
            representation_id: id.to_string(),
            init_url: String::new(),
            media_urls: Vec::new(),
            bandwidth: 0,
        }
    }

    fn manifest(langs: &[&str]) -> Vec<(String, mpd::Track)> {
        langs.iter().map(|l| (l.to_string(), track(l))).collect()
    }

    fn picked(langs: &[&str], cfg: &Config) -> Vec<String> {
        pick_audio_tracks(&manifest(langs), cfg, "E1").unwrap().into_iter().map(|(l, _)| l).collect()
    }

    #[test]
    fn tags_for_one_language_match_however_they_are_spelt() {
        assert!(same_language("ja", "ja-JP"));
        assert!(same_language("jpn", "ja-JP"));
        assert!(same_language("en_US", "en-us"));
        assert!(same_language("es", "es-419"));
        assert!(!same_language("es-ES", "es-419"));
        assert!(!same_language("en", "ja"));
        assert!(!same_language("", "ja-JP"));
    }

    #[test]
    fn the_wanted_language_is_taken_alone_by_default() {
        let cfg = Config::default(); // ja-JP, no second language, no dubs
        assert_eq!(picked(&["en", "ja"], &cfg), ["ja"]);
        assert_eq!(picked(&["ja"], &cfg), ["ja"]);
    }

    #[test]
    fn a_manifest_without_the_wanted_language_gives_its_first_track() {
        let cfg = Config::default();
        assert_eq!(picked(&["en", "es"], &cfg), ["en"]);
        assert_eq!(picked(&[""], &cfg), [""]);
    }

    #[test]
    fn a_second_language_rides_along_when_the_episode_has_it() {
        let cfg = Config { audio_lang2: "en-US".into(), ..Config::default() };
        assert_eq!(picked(&["en", "ja", "es"], &cfg), ["ja", "en"]);
        assert_eq!(picked(&["ja", "es"], &cfg), ["ja"]);
    }

    #[test]
    fn all_dubs_takes_every_track_with_the_wanted_one_first() {
        let cfg = Config { include_dubs: true, ..Config::default() };
        assert_eq!(picked(&["en", "ja", "es"], &cfg), ["ja", "en", "es"]);
    }

    #[test]
    fn an_empty_manifest_is_an_error() {
        assert!(pick_audio_tracks(&[], &Config::default(), "E1").is_err());
    }
}

/// Parse a Widevine license response into (kid, key) pairs. Same protobuf
/// walk sylarys' drm.rs uses.
fn decrypt_keys(
    request: &widevine::CdmLicenseRequest,
    license: &[u8],
) -> Result<Vec<(Vec<u8>, Vec<u8>)>, String> {
    // Decrypt the license with the same CDM session that made the challenge,
    // exactly like sylarys' drm.rs does for Crunchyroll.
    let keyset = request
        .get_keys(license)
        .map_err(|e| format!("key decryption failed: {e}"))?;
    let mut out = Vec::new();
    for key in keyset.of_type(widevine::KeyType::CONTENT) {
        out.push((key.kid.to_vec(), key.key.clone()));
    }
    if out.is_empty() {
        return Err("license contained no usable keys".into());
    }
    Ok(out)
}

/// The folder holding the device files: beside the program, or in the app's
/// own folder when that is somewhere else (`VENDYR_HOME`), which is where the
/// bundled ones are unpacked. The first that actually has a device in it.
fn bundled_wvd_dir() -> Option<PathBuf> {
    let has_devices = |dir: &PathBuf| {
        std::fs::read_dir(dir)
            .map(|entries| entries.flatten().any(|e| e.path().extension().is_some_and(|x| x == "wvd")))
            .unwrap_or(false)
    };
    let beside = std::env::current_exe().ok().and_then(|exe| exe.parent().map(|d| d.join("cdms")));
    beside.into_iter().chain(cdms::bundled_dir()).find(has_devices)
}

fn arg_value(args: &[String], name: &str) -> Option<String> {
    let pos = args.iter().position(|a| a == name)?;
    args.get(pos + 1).cloned()
}

fn print_help() {
    println!(
        "vendyr {VERSION} — HIDIVE and Crunchyroll to MKV downloader, and a torrent client\n
usage:\n
");
    println!("  --probe <query|vodId>   run the full DRM chain test and exit\n");
    println!("  --download <query|vodId>  download the episode to MKV\n");
    println!("  --search <query>        search HIDIVE for series ids\n");
    println!("  --hidive-login <email:password>  log in and persist tokens\n");
    println!("  --wvd <path>            specific .wvd device for the probe\n");
    println!("  --cr <options> <url>    Crunchyroll instead of HIDIVE; see --cr --help\n");
    println!("  --update [--force]      install the latest release over this program\n");
    println!("  --version | --help\n\n");
    println!("With no --hidive-login, a guest session is used (free content only).\n");
    torrents::print_help();
}
