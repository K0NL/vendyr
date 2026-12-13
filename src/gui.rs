//! The window: one frontend over two services.
//!
//! A switch chooses between HIDIVE and Crunchyroll. It changes how you sign
//! in and which pipeline a download runs through; the search box, the queue,
//! the options and the progress dock are the same for both.
//!
//! Network work runs on a background tokio runtime and hands its results back
//! to the UI thread; a running queue reports through [`progress`]'s channel,
//! which a timer drains.

slint::include_modules!();

use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicU8, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use slint::{ComponentHandle, Model, ModelRc, SharedString, Timer, TimerMode, VecModel, Weak};
use tokio::sync::mpsc;

use crate::config::{self, Config};
use crate::cr_api::{self, UrlType};
use crate::hidive_auth::HidiveAuth;
use crate::progress::{self, GuiEvent};
use crate::queue::{self, Queued};
use crate::{cdms, cr_auth, crunchy, hidive_api, http, mux, native, runlog, update};

// ---------------------------------------------------------------------------
// What the dropdowns offer
// ---------------------------------------------------------------------------

/// (dropdown label, internal value) for every video quality option.
const QUALITIES: [(&str, &str); 7] = [
    ("Best available", "best"),
    ("2160p (4K)", "2160p"),
    ("1440p", "1440p"),
    ("1080p", "1080p"),
    ("720p", "720p"),
    ("480p", "480p"),
    ("360p", "360p"),
];

/// Encoder presets accepted by both the NVENC and the CPU encoders.
const PRESETS: [&str; 3] = ["fast", "medium", "slow"];

/// (dropdown label, stored value) for the encoded bit depth.
const DEPTHS: [(&str, &str); 2] = [("8-bit", "8"), ("10-bit", "10")];

/// (dropdown label, locale code) for every audio/subtitle language option.
const LOCALES: [(&str, &str); 21] = [
    ("Japanese (ja-JP)", "ja-JP"),
    ("English (en-US)", "en-US"),
    ("English (UK) (en-GB)", "en-GB"),
    ("Spanish (Latin America) (es-LATAM)", "es-LATAM"),
    ("Spanish (Spain) (es-ES)", "es-ES"),
    ("Spanish (Latin America 419) (es-419)", "es-419"),
    ("Portuguese (Brazil) (pt-BR)", "pt-BR"),
    ("Portuguese (Portugal) (pt-PT)", "pt-PT"),
    ("French (fr-FR)", "fr-FR"),
    ("German (de-DE)", "de-DE"),
    ("Italian (it-IT)", "it-IT"),
    ("Korean (ko-KR)", "ko-KR"),
    ("Chinese Simplified (zh-Hans)", "zh-Hans"),
    ("Chinese Traditional (zh-Hant)", "zh-Hant"),
    ("Arabic (ar)", "ar"),
    ("Russian (ru-RU)", "ru-RU"),
    ("Thai (th-TH)", "th-TH"),
    ("Indonesian (id-ID)", "id-ID"),
    ("Vietnamese (vi-VN)", "vi-VN"),
    ("Hindi (hi-IN)", "hi-IN"),
    ("Tagalog (tl-PH)", "tl-PH"),
];

const NO_SUBS_LABEL: &str = "No subtitles";
const NONE_LABEL: &str = "None";
const CUSTOM_CDM_LABEL: &str = "Custom (.wvd) \u{2014} pick a file...";

/// Index of a locale code in the dropdown list. Case-insensitive, so a config
/// written before locales were canonicalised ("en-us") still finds its entry.
fn locale_index(code: &str) -> Option<usize> {
    LOCALES.iter().position(|(_, v)| v.eq_ignore_ascii_case(code.trim()))
}

fn strings<'a>(items: impl IntoIterator<Item = &'a str>) -> ModelRc<SharedString> {
    ModelRc::new(VecModel::from(items.into_iter().map(SharedString::from).collect::<Vec<_>>()))
}

fn with_first<'a>(first: &'a str) -> impl Iterator<Item = &'a str> {
    std::iter::once(first).chain(LOCALES.iter().map(|(l, _)| *l))
}

// ---------------------------------------------------------------------------
// The two services
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Service {
    Hidive,
    Crunchyroll,
}

impl Service {
    fn from_index(i: i32) -> Self {
        if i == 1 {
            Service::Crunchyroll
        } else {
            Service::Hidive
        }
    }

    fn from_key(key: &str) -> Self {
        if key.trim().eq_ignore_ascii_case("crunchyroll") {
            Service::Crunchyroll
        } else {
            Service::Hidive
        }
    }

    fn index(self) -> i32 {
        self as i32
    }

    fn key(self) -> &'static str {
        match self {
            Service::Hidive => "hidive",
            Service::Crunchyroll => "crunchyroll",
        }
    }

    fn name(self) -> &'static str {
        match self {
            Service::Hidive => "HIDIVE",
            Service::Crunchyroll => "Crunchyroll",
        }
    }

    fn search_hint(self) -> &'static str {
        match self {
            Service::Hidive => "Search for a series by name.",
            Service::Crunchyroll => "Search for a series by name, or paste a Crunchyroll link.",
        }
    }
}

#[derive(Clone)]
struct Season {
    id: String,
    title: String,
    number: i64,
}

/// An episode as a listing gives it, before it becomes a queue row.
struct Listed {
    id: String,
    /// The queue label, and what the pipeline is told the episode is called.
    title: String,
    meta: String,
    /// How its finished file's name begins, for spotting it on disk.
    file_base: String,
}

/// What the lists on screen stand for, by row.
#[derive(Default)]
struct Data {
    results: Vec<(String, String)>,
    series_title: String,
    seasons: Vec<Season>,
    season_number: i64,
    episodes: Vec<(String, String)>,
    /// Episode row of each queued job, in queue order.
    job_rows: Vec<usize>,
}

struct Shared {
    rt: tokio::runtime::Handle,
    http: reqwest::Client,
    service: AtomicU8,
    hidive: Mutex<Arc<HidiveAuth>>,
    hd_signed_in: AtomicBool,
    /// A guest session for browsing HIDIVE while signed out, and when it was made.
    guest: tokio::sync::Mutex<Option<(String, Instant)>>,
    crunchyroll: Mutex<Arc<cr_auth::AuthClient>>,
    data: Mutex<Data>,
    /// Bumped whenever the episode list is asked to show something else, so a
    /// slow answer to an older request is dropped.
    listing: AtomicU64,
    searching: AtomicU64,
    /// The encoders the dropdown is showing, as (ffmpeg id, label).
    encoders: Mutex<Vec<(String, String)>>,
}

impl Shared {
    fn service(&self) -> Service {
        Service::from_index(self.service.load(Ordering::SeqCst) as i32)
    }

    fn hidive(&self) -> Arc<HidiveAuth> {
        self.hidive.lock().unwrap().clone()
    }

    fn cr(&self) -> Arc<cr_auth::AuthClient> {
        self.crunchyroll.lock().unwrap().clone()
    }

    fn hd_signed_in(&self) -> bool {
        self.hd_signed_in.load(Ordering::SeqCst)
    }

    fn signed_in(&self, service: Service) -> bool {
        match service {
            Service::Hidive => self.hd_signed_in(),
            Service::Crunchyroll => self.cr().has_cookie(),
        }
    }

    /// HIDIVE: the account's token when signed in, otherwise a guest one,
    /// which is enough to search and list episodes but not to play most.
    async fn hd_token(&self) -> Result<String, String> {
        let auth = self.hidive();
        if self.hd_signed_in() {
            return auth
                .token()
                .await
                .map_err(|e| format!("HIDIVE session expired — sign in again. ({})", brief(&e)));
        }
        let mut guest = self.guest.lock().await;
        if let Some((token, made)) = guest.as_ref() {
            if made.elapsed() < Duration::from_secs(8 * 60) {
                return Ok(token.clone());
            }
        }
        let pair = auth.guest_checkin().await?;
        *guest = Some((pair.authorisation_token.clone(), Instant::now()));
        Ok(pair.authorisation_token)
    }

    fn bump_listing(&self) -> u64 {
        self.listing.fetch_add(1, Ordering::SeqCst) + 1
    }

    fn listing_is(&self, ticket: u64) -> bool {
        self.listing.load(Ordering::SeqCst) == ticket
    }
}

// ---------------------------------------------------------------------------
// Small helpers
// ---------------------------------------------------------------------------

fn brief(e: &str) -> String {
    truncate_line(e.lines().next().unwrap_or("").trim(), 160)
}

fn truncate_line(s: &str, max: usize) -> String {
    if s.chars().count() <= max {
        s.to_string()
    } else {
        let mut t: String = s.chars().take(max.saturating_sub(3)).collect();
        t.push_str("...");
        t
    }
}

/// One clause of the closing summary: names the episodes while the list is
/// short, counts them once it is not.
fn summarise_note(what: &str, episodes: &[String]) -> String {
    if episodes.len() <= 3 {
        format!("{what} on {}", episodes.join(", "))
    } else {
        format!("{what} on {} episodes", episodes.len())
    }
}

fn on_ui(weak: &Weak<AppWindow>, f: impl FnOnce(AppWindow) + Send + 'static) {
    let _ = weak.upgrade_in_event_loop(f);
}

/// A relative output folder means "beside the program", wherever it was started from.
fn output_path(dir: &str) -> PathBuf {
    let dir = if dir.trim().is_empty() { "downloads" } else { dir.trim() };
    let p = PathBuf::from(dir);
    if p.is_absolute() {
        p
    } else {
        config::config_path().join(p)
    }
}

fn minutes(secs: u32) -> String {
    if secs == 0 {
        String::new()
    } else {
        format!("{} min", ((secs as f32) / 60.0).round().max(1.0) as u32)
    }
}

/// Lower-cased names of the finished episodes in the output folder.
fn finished_files(dir: &Path) -> Vec<String> {
    let Ok(entries) = std::fs::read_dir(dir) else { return Vec::new() };
    entries
        .flatten()
        .map(|e| e.file_name().to_string_lossy().to_lowercase())
        .filter(|n| n.ends_with(".mkv") || n.ends_with(".mp4"))
        .collect()
}

/// Whether a finished file's name begins the way this episode's would: the
/// base, then the extension, a name tag or the audio tag.
fn on_disk(files: &[String], file_base: &str) -> bool {
    let base = file_base.trim().to_lowercase();
    !base.is_empty()
        && files.iter().any(|f| {
            f.strip_prefix(base.as_str())
                .is_some_and(|rest| rest.starts_with(['.', ' ']))
        })
}

fn queue_note(total: usize, have: usize) -> String {
    let mut note = match total {
        0 => String::new(),
        1 => "1 episode".to_string(),
        n => format!("{n} episodes"),
    };
    if have > 0 {
        note.push_str(&format!(" \u{00b7} {have} already downloaded"));
    }
    note
}

fn refresh_count(ui: &AppWindow) {
    let n = ui.get_episodes().iter().filter(|r| r.selected).count();
    ui.set_selected_count(n as i32);
}

fn set_row(ui: &AppWindow, row: usize, change: impl FnOnce(&mut EpisodeRow)) {
    let model = ui.get_episodes();
    if let Some(mut r) = model.row_data(row) {
        change(&mut r);
        model.set_row_data(row, r);
    }
}

/// What the account area and the pill in the top bar say for the service on show.
fn refresh_account(ui: &AppWindow, sh: &Shared) {
    let service = sh.service();
    let on = sh.signed_in(service);
    ui.set_signed_in(on);
    let (pill, note) = match (service, on) {
        (Service::Hidive, true) => ("HIDIVE \u{00b7} signed in", "Signed in"),
        (Service::Hidive, false) => ("HIDIVE \u{00b7} browsing as guest", ""),
        (Service::Crunchyroll, true) => ("Crunchyroll \u{00b7} cookie saved", "Cookie saved"),
        (Service::Crunchyroll, false) => ("Crunchyroll \u{00b7} browsing only", ""),
    };
    ui.set_auth_status(pill.into());
    ui.set_account_note(note.into());
}

/// Empty the lists and say what to do next, for a fresh service or search.
fn clear_lists(ui: &AppWindow, service: Service) {
    ui.set_results(ModelRc::default());
    ui.set_selected_result(-1);
    ui.set_results_note(service.search_hint().into());
    clear_queue(ui, "Nothing queued yet", "Search above, then pick a series to list its episodes.");
}

fn clear_queue(ui: &AppWindow, title: &str, hint: &str) {
    ui.set_series_title("".into());
    ui.set_seasons(ModelRc::default());
    ui.set_season_idx(0);
    ui.set_episodes(ModelRc::default());
    ui.set_queue_note("".into());
    ui.set_empty_title(title.into());
    ui.set_empty_hint(hint.into());
    refresh_count(ui);
}

// ---------------------------------------------------------------------------
// Listing: series -> seasons -> episodes, for either service
// ---------------------------------------------------------------------------

async fn seasons_of(sh: &Shared, service: Service, series_id: &str) -> Result<Vec<Season>, String> {
    match service {
        Service::Hidive => {
            let id: u64 = series_id.parse().map_err(|_| format!("'{series_id}' is not a HIDIVE series id"))?;
            let token = sh.hd_token().await?;
            let series = hidive_api::get_series(&sh.http, &token, id).await?;
            Ok(series
                .seasons
                .iter()
                .enumerate()
                .map(|(i, s)| {
                    let name = s.title.trim();
                    Season {
                        id: s.id.to_string(),
                        title: if name.is_empty() { format!("Season {}", i + 1) } else { name.to_string() },
                        number: i as i64 + 1,
                    }
                })
                .collect())
        }
        Service::Crunchyroll => {
            let auth = sh.cr();
            let seasons = cr_api::get_seasons(&auth, series_id).await;
            auth.persist_rotation().await;
            Ok(seasons?
                .into_iter()
                .map(|s| {
                    let name = s.title.trim().to_string();
                    Season {
                        title: if name.is_empty() { format!("Season {}", s.season_number) } else { name },
                        id: s.id,
                        number: s.season_number,
                    }
                })
                .collect())
        }
    }
}

fn cr_listed(e: &cr_api::EpisodeListing) -> Listed {
    Listed {
        id: e.id.clone(),
        title: crunchy::episode_label(e),
        meta: minutes(e.duration_secs),
        file_base: format!(
            "S{:02}E{:02} - {}",
            e.season_number,
            e.episode_number,
            mux::sanitize_filename(&e.title)
        ),
    }
}

/// A season's episodes, and the series title when the listing carries one.
async fn episodes_of(
    sh: &Shared,
    service: Service,
    season_id: &str,
    series_title: &str,
) -> Result<(Vec<Listed>, Option<String>), String> {
    match service {
        Service::Hidive => {
            let id: u64 = season_id.parse().map_err(|_| format!("'{season_id}' is not a HIDIVE season id"))?;
            let token = sh.hd_token().await?;
            let page = hidive_api::get_season(&sh.http, &token, id).await?;
            let listed = page
                .episodes
                .iter()
                .map(|e| {
                    let title = e.title.trim().to_string();
                    let base = if series_title.trim().is_empty() {
                        title.clone()
                    } else {
                        format!("{} - {}", series_title.trim(), title)
                    };
                    // a few responses carry milliseconds instead of seconds
                    let secs = if e.duration > 100_000 { e.duration / 1000 } else { e.duration };
                    Listed {
                        id: e.id.to_string(),
                        title,
                        meta: minutes(secs),
                        file_base: mux::sanitize_filename(&base),
                    }
                })
                .collect();
            Ok((listed, None))
        }
        Service::Crunchyroll => {
            let auth = sh.cr();
            let episodes = cr_api::get_season_episodes(&auth, season_id).await;
            auth.persist_rotation().await;
            let episodes = episodes?;
            let series = episodes.iter().map(|e| e.series_title.trim()).find(|t| !t.is_empty()).map(str::to_string);
            Ok((episodes.iter().map(cr_listed).collect(), series))
        }
    }
}

/// Put a listing on screen, unless the list has since been asked for
/// something else. Episodes already in the output folder start unticked.
fn present(sh: &Shared, weak: &Weak<AppWindow>, ticket: u64, season_number: i64, listed: Vec<Listed>) {
    if !sh.listing_is(ticket) {
        return;
    }
    let files = finished_files(&output_path(&Config::load().output_dir));
    let mut have = 0usize;
    let rows: Vec<EpisodeRow> = listed
        .iter()
        .map(|e| {
            let done = on_disk(&files, &e.file_base);
            have += done as usize;
            EpisodeRow {
                title: e.title.as_str().into(),
                meta: e.meta.as_str().into(),
                status: if done { "have" } else { "" }.into(),
                selected: !done,
            }
        })
        .collect();
    let note = queue_note(rows.len(), have);
    {
        let mut data = sh.data.lock().unwrap();
        data.season_number = season_number;
        data.episodes = listed.into_iter().map(|e| (e.id, e.title)).collect();
    }
    on_ui(weak, move |ui| {
        if rows.is_empty() {
            ui.set_empty_title("No episodes here".into());
            ui.set_empty_hint("This season lists nothing to download.".into());
        }
        ui.set_episodes(ModelRc::new(VecModel::from(rows)));
        ui.set_queue_note(note.into());
        refresh_count(&ui);
    });
}

fn listing_failed(sh: &Shared, weak: &Weak<AppWindow>, ticket: u64, e: &str) {
    if !sh.listing_is(ticket) {
        return;
    }
    sh.data.lock().unwrap().episodes.clear();
    let hint = brief(e);
    on_ui(weak, move |ui| {
        ui.set_episodes(ModelRc::default());
        ui.set_queue_note("".into());
        ui.set_empty_title("Could not load that".into());
        ui.set_empty_hint(hint.into());
        refresh_count(&ui);
    });
}

async fn show_season(sh: &Shared, weak: &Weak<AppWindow>, ticket: u64, service: Service, season: Season) {
    let series_title = sh.data.lock().unwrap().series_title.clone();
    match episodes_of(sh, service, &season.id, &series_title).await {
        Ok((listed, _)) => present(sh, weak, ticket, season.number, listed),
        Err(e) => listing_failed(sh, weak, ticket, &e),
    }
}

async fn show_series(sh: &Shared, weak: &Weak<AppWindow>, ticket: u64, service: Service, id: String, title: String) {
    let seasons = match seasons_of(sh, service, &id).await {
        Ok(s) => s,
        Err(e) => return listing_failed(sh, weak, ticket, &e),
    };
    if !sh.listing_is(ticket) {
        return;
    }
    {
        let mut data = sh.data.lock().unwrap();
        data.series_title = title.trim().to_string();
        data.seasons = seasons.clone();
        data.episodes.clear();
    }
    let Some(first) = seasons.first().cloned() else {
        return listing_failed(sh, weak, ticket, "This series lists no seasons.");
    };
    let names: Vec<SharedString> = seasons.iter().map(|s| s.title.as_str().into()).collect();
    on_ui(weak, move |ui| {
        ui.set_seasons(ModelRc::new(VecModel::from(names)));
        ui.set_season_idx(0);
    });
    show_season(sh, weak, ticket, service, first).await;
}

/// A Crunchyroll link or bare id in the search box, as opposed to a name.
fn crunchyroll_target(query: &str) -> Option<(UrlType, String)> {
    let q = query.trim();
    let link = q.contains("://")
        || q.contains("crunchyroll.com")
        || ["series/", "season/", "episode/", "watch/"].iter().any(|p| q.starts_with(p));
    let bare_id = (8..=12).contains(&q.len())
        && q.starts_with('G')
        && q.chars().all(|c| c.is_ascii_uppercase() || c.is_ascii_digit());
    if link || bare_id {
        cr_api::parse_url_type(q).ok()
    } else {
        None
    }
}

/// What a search came back with.
enum Found {
    /// Series to choose from; `open` shows the first straight away.
    Series { hits: Vec<(String, String)>, open: bool },
    /// A link that named a season or an episode outright.
    Episodes { series: String, season_number: i64, listed: Vec<Listed> },
}

async fn search(sh: &Shared, service: Service, query: &str) -> Result<Found, String> {
    match service {
        Service::Hidive => {
            let token = sh.hd_token().await?;
            let hits = hidive_api::search_series(&sh.http, &token, query).await?;
            Ok(Found::Series {
                hits: hits.into_iter().map(|(id, title)| (id.to_string(), title)).collect(),
                open: false,
            })
        }
        Service::Crunchyroll => {
            let auth = sh.cr();
            let found = match crunchyroll_target(query) {
                None => cr_api::search_series(&auth, query).await.map(|hits| Found::Series { hits, open: false }),
                Some((UrlType::Series, id)) => {
                    let title = cr_api::get_series_title(&auth, &id).await.unwrap_or_else(|_| id.clone());
                    Ok(Found::Series { hits: vec![(id, title)], open: true })
                }
                Some((UrlType::Season, id)) => cr_api::get_season_episodes(&auth, &id).await.map(|episodes| {
                    Found::Episodes {
                        series: episodes
                            .iter()
                            .map(|e| e.series_title.trim())
                            .find(|t| !t.is_empty())
                            .unwrap_or("")
                            .to_string(),
                        season_number: episodes.first().map(|e| e.season_number).unwrap_or(1),
                        listed: episodes.iter().map(cr_listed).collect(),
                    }
                }),
                Some((UrlType::Episode, id)) => cr_api::get_episode_info(&auth, &id).await.map(|info| {
                    let meta = &info.episode_metadata;
                    let episode = cr_api::EpisodeListing {
                        id: id.clone(),
                        title: info.title.clone(),
                        duration_secs: 0,
                        season_number: meta.season_number,
                        episode_number: meta.episode_number,
                        series_title: meta.series_title.clone(),
                        dub_guids: Default::default(),
                    };
                    Found::Episodes {
                        series: meta.series_title.trim().to_string(),
                        season_number: meta.season_number,
                        listed: vec![cr_listed(&episode)],
                    }
                }),
            };
            auth.persist_rotation().await;
            found
        }
    }
}

// ---------------------------------------------------------------------------
// Options
// ---------------------------------------------------------------------------

/// Put the saved options on screen.
fn show_options(ui: &AppWindow, cfg: &Config) {
    ui.set_quality_index(QUALITIES.iter().position(|(_, v)| *v == cfg.video_quality).unwrap_or(0) as i32);
    ui.set_audio_index(locale_index(&cfg.audio_lang).unwrap_or(0) as i32);
    let or_none = |code: Option<&String>| code.and_then(|c| locale_index(c)).map(|i| i as i32 + 1).unwrap_or(0);
    ui.set_audio2_index(or_none(Some(&cfg.audio_lang2).filter(|c| !c.trim().is_empty())));
    ui.set_sub_index(or_none(cfg.subs_langs.first()));
    ui.set_sub2_index(or_none(cfg.subs_langs.get(1)));
    ui.set_include_dubs(cfg.include_dubs);
    ui.set_output_dir(cfg.output_dir.as_str().into());
    ui.set_container_index(if cfg.container.eq_ignore_ascii_case("mp4") { 1 } else { 0 });
    ui.set_name_tag(cfg.name_tag.as_str().into());
    ui.set_video_crf(cfg.video_crf.as_str().into());
    ui.set_preset_index(PRESETS.iter().position(|p| *p == cfg.video_preset).unwrap_or(1) as i32);
    ui.set_depth_index(DEPTHS.iter().position(|(_, v)| *v == cfg.video_bit_depth).unwrap_or(0) as i32);
    ui.set_audio_reencode(cfg.audio_reencode);
    ui.set_audio_bitrate(cfg.audio_quality.as_str().into());
    ui.set_ffmpeg_path(cfg.ffmpeg_path.clone().unwrap_or_default().as_str().into());
    ui.set_ffmpeg_extra(cfg.ffmpeg_extra.as_str().into());
    ui.set_keep_raw(cfg.keep_raw);
}

/// Save what the options show. Called on every change, so the settings on
/// screen are always the settings a download will use.
fn save_options(ui: &AppWindow, sh: &Shared) -> Config {
    let pick = |i: i32| usize::try_from(i).ok();
    let locale = |i: i32| pick(i).and_then(|i| LOCALES.get(i)).map(|(_, c)| http::normalize_locale(c));
    let locale_or_none = |i: i32| if i <= 0 { None } else { locale(i - 1) };

    let quality = pick(ui.get_quality_index()).and_then(|i| QUALITIES.get(i)).map(|(_, v)| v.to_string());
    let audio = locale(ui.get_audio_index());
    let audio2 = locale_or_none(ui.get_audio2_index());
    let mut subs: Vec<String> = Vec::new();
    for l in [locale_or_none(ui.get_sub_index()), locale_or_none(ui.get_sub2_index())].into_iter().flatten() {
        if !subs.iter().any(|s| s.eq_ignore_ascii_case(&l)) {
            subs.push(l);
        }
    }
    let encoder = pick(ui.get_encoder_index()).and_then(|i| sh.encoders.lock().unwrap().get(i).map(|(id, _)| id.clone()));
    let preset = pick(ui.get_preset_index()).and_then(|i| PRESETS.get(i)).map(|p| p.to_string());
    let depth = pick(ui.get_depth_index()).and_then(|i| DEPTHS.get(i)).map(|(_, v)| v.to_string());
    let dubs = ui.get_include_dubs();
    let output = ui.get_output_dir().trim().to_string();
    let mp4 = ui.get_container_index() == 1;
    let tag = ui.get_name_tag().trim().to_string();
    let crf = ui.get_video_crf().trim().to_string();
    let reencode = ui.get_audio_reencode();
    let bitrate = ui.get_audio_bitrate().trim().to_string();
    let ffmpeg = Some(ui.get_ffmpeg_path().trim().to_string()).filter(|p| !p.is_empty());
    let extra = ui.get_ffmpeg_extra().trim().to_string();
    let keep_raw = ui.get_keep_raw();

    let cfg = config::update(|c| {
        if let Some(q) = quality {
            c.video_quality = q;
        }
        if let Some(a) = audio {
            c.audio_lang = a;
        }
        c.audio_lang2 = audio2.filter(|l| !l.eq_ignore_ascii_case(&c.audio_lang)).unwrap_or_default();
        c.subs_langs = subs;
        c.include_dubs = dubs;
        c.output_dir = if output.is_empty() { "downloads".to_string() } else { output };
        c.container = if mp4 { "mp4" } else { "mkv" }.to_string();
        c.name_tag = tag;
        if let Some(e) = encoder {
            c.video_encoder = e;
        }
        if !crf.is_empty() {
            c.video_crf = crf;
        }
        if let Some(p) = preset {
            c.video_preset = p;
        }
        if let Some(d) = depth {
            c.video_bit_depth = d;
        }
        c.audio_reencode = reencode;
        if !bitrate.is_empty() {
            c.audio_quality = bitrate;
        }
        c.ffmpeg_path = ffmpeg;
        c.ffmpeg_extra = extra;
        c.keep_raw = keep_raw;
    });
    mux::set_ffmpeg_override(cfg.ffmpeg_path.as_deref());
    cfg
}

/// The device dropdown: every bundled device, then the custom entry.
fn show_devices(ui: &AppWindow, cfg: &Config) {
    let bundled = cdms::list_bundled();
    let labels: Vec<&str> = bundled.iter().map(|(n, _)| n.as_str()).chain([CUSTOM_CDM_LABEL]).collect();
    ui.set_cdm_model(strings(labels));
    let chosen = cfg.wvd.as_deref().and_then(|w| bundled.iter().position(|(_, p)| Path::new(w) == p));
    match (cfg.wvd.as_deref(), chosen) {
        (Some(_), Some(i)) => {
            ui.set_cdm_index(i as i32);
            ui.set_wvd_path(format!("Using bundled device: {}", bundled[i].0).into());
        }
        (Some(w), None) => {
            ui.set_cdm_index(bundled.len() as i32);
            ui.set_wvd_path(format!("Using custom device file: {w}").into());
        }
        (None, _) => {
            ui.set_cdm_index(0);
            ui.set_wvd_path("Using the bundled devices, first one first.".into());
        }
    }
}

fn use_custom_device(ui: &AppWindow, path: String) {
    let cfg = config::update(|c| c.wvd = Some(path));
    show_devices(ui, &cfg);
    ui.set_status_text("Custom decryption device loaded.".into());
}

// ---------------------------------------------------------------------------
// Appearance
// ---------------------------------------------------------------------------

/// How opaque the panels are over a background picture: enough to read on,
/// with enough left over for the picture to show.
const PANEL_OPACITY_OVER_IMAGE: f32 = 0.82;

/// A background is scaled to fit inside a square of this many pixels before
/// it is used. A phone photo is several times the size of the window, and
/// holding all of it costs memory for detail nobody can see.
const MAX_BACKGROUND_EDGE: u32 = 2560;

fn to_color(c: crate::theme::Rgb) -> slint::Color {
    slint::Color::from_rgb_u8(c.0, c.1, c.2)
}

/// Hand a palette to the interface. `over_image` makes the panels let a
/// background picture show through.
fn apply_palette(ui: &AppWindow, p: &crate::theme::Palette, over_image: bool) {
    let t = ui.global::<Theme>();
    t.set_bg(to_color(p.bg));
    t.set_surface(to_color(p.surface));
    t.set_raised(to_color(p.raised));
    t.set_border(to_color(p.border));
    t.set_border_strong(to_color(p.border_strong));
    t.set_fg(to_color(p.fg));
    t.set_fg_muted(to_color(p.fg_muted));
    t.set_fg_dim(to_color(p.fg_dim));
    t.set_accent(to_color(p.accent));
    t.set_accent_lit(to_color(p.accent_lit));
    t.set_accent_press(to_color(p.accent_press));
    t.set_accent_soft(slint::Color::from_argb_u8(0x24, p.accent.0, p.accent.1, p.accent.2));
    t.set_panel_opacity(if over_image { PANEL_OPACITY_OVER_IMAGE } else { 1.0 });
}

/// Decode a background picture: the image to show, and a small copy of its
/// pixels (RGBA) to read colours from.
fn load_background(path: &str) -> Result<(slint::Image, Vec<u8>), String> {
    let img = image::open(path).map_err(|e| format!("could not open that image: {e}"))?;
    let img = if img.width() > MAX_BACKGROUND_EDGE || img.height() > MAX_BACKGROUND_EDGE {
        img.resize(MAX_BACKGROUND_EDGE, MAX_BACKGROUND_EDGE, image::imageops::FilterType::Triangle)
    } else {
        img
    };
    let rgba = img.to_rgba8();
    let buffer =
        slint::SharedPixelBuffer::<slint::Rgba8Pixel>::clone_from_slice(rgba.as_raw(), rgba.width(), rgba.height());
    let small = img.thumbnail(96, 96).to_rgba8().into_raw();
    Ok((slint::Image::from_rgba8(buffer), small))
}

/// Put the saved appearance on screen. A picture that will not load is
/// reported and treated as no picture, never left half applied.
fn apply_appearance(ui: &AppWindow, cfg: &Config) -> Result<(), String> {
    use crate::theme::Palette;

    ui.set_background_dim(cfg.background_dim.clamp(0.0, 0.9));
    ui.set_match_theme(cfg.theme_from_background);

    let path = cfg.background_image.as_deref().map(str::trim).filter(|p| !p.is_empty());
    match path.map(|p| (p, load_background(p))) {
        Some((p, Ok((image, small)))) => {
            // a picture with no colour of its own keeps the built-in look
            let palette = if cfg.theme_from_background {
                Palette::from_rgba(&small).unwrap_or(Palette::built_in())
            } else {
                Palette::built_in()
            };
            ui.set_background_image(image);
            ui.set_has_background(true);
            ui.set_background_path(p.into());
            apply_palette(ui, &palette, true);
            Ok(())
        }
        other => {
            ui.set_has_background(false);
            ui.set_background_image(slint::Image::default());
            ui.set_background_path("".into());
            apply_palette(ui, &Palette::built_in(), false);
            match other {
                Some((_, Err(e))) => Err(e),
                _ => Ok(()),
            }
        }
    }
}

// ---------------------------------------------------------------------------
// Updates
// ---------------------------------------------------------------------------

/// What the Updates section says once a check has come back.
fn update_status(result: &Result<Option<update::Release>, String>) -> String {
    match result {
        Ok(Some(release)) => format!("{} is available. You have v{}.", release.tag, env!("CARGO_PKG_VERSION")),
        Ok(None) => format!("You have the latest version, v{}.", env!("CARGO_PKG_VERSION")),
        Err(why) => format!("Could not check for updates: {why}."),
    }
}

/// Ask whether a newer release exists, off the UI thread, and show the
/// answer. `asked` is whether the user pressed the button: a check made
/// unprompted at start-up stays out of the status bar unless it finds
/// something, so a machine that is simply offline is not nagged about it.
fn check_for_update(ui: &AppWindow, sh: &Shared, page: &Arc<Mutex<String>>, asked: bool) {
    ui.set_update_checking(true);
    let weak = ui.as_weak();
    let page = Arc::clone(page);
    sh.rt.spawn(async move {
        let result = update::check(env!("CARGO_PKG_VERSION")).await;
        let status = update_status(&result);
        runlog::line(&format!("update check: {status}"));
        on_ui(&weak, move |ui| {
            ui.set_update_checking(false);
            ui.set_update_status(status.as_str().into());
            match &result {
                Ok(Some(release)) => {
                    *page.lock().unwrap() = release.page.clone();
                    ui.set_update_tag(release.tag.as_str().into());
                    // never over the top of a run's own progress
                    if asked || !ui.get_busy() {
                        ui.set_status_text(
                            format!("{} is available \u{2014} see Updates, or the notice by the name.", release.tag).into(),
                        );
                    }
                }
                Ok(None) => ui.set_update_tag("".into()),
                // a failed check says nothing about what was known before
                Err(_) => {}
            }
            if asked && !matches!(result, Ok(Some(_))) && !ui.get_busy() {
                ui.set_status_text(status.into());
            }
        });
    });
}

// ---------------------------------------------------------------------------
// A running queue, as the window shows it
// ---------------------------------------------------------------------------

/// Record the events worth reading back later. Progress ticks and the
/// once-a-second countdowns are left out; they would bury the rest.
fn log_event(e: &GuiEvent) {
    match e {
        GuiEvent::Status(s) if !s.starts_with(queue::RETRY_NOTICE) && !s.starts_with(queue::REST_NOTICE) => {
            runlog::line(&format!("  {s}"))
        }
        GuiEvent::EpisodeStart { index, total, title } => {
            runlog::line(&format!("episode {index}/{total}: {}", title.trim()))
        }
        GuiEvent::EpisodeEnd { ok: true, name, .. } => runlog::line(&format!("  finished: {name}")),
        GuiEvent::EpisodeEnd { ok: false, err, .. } => runlog::line(&format!("  FAILED: {err}")),
        GuiEvent::Error(m) => runlog::line(&format!("error: {m}")),
        _ => {}
    }
}

/// Where the queue stands, as far as the window has been told.
#[derive(Default)]
struct QueueView {
    index: usize,
    total: usize,
    row: Option<usize>,
    last_error: String,
}

impl QueueView {
    fn overall(&self, fraction: f32) -> f32 {
        let total = self.total.max(1) as f32;
        ((self.index.saturating_sub(1) as f32 + fraction.clamp(0.0, 1.0)) / total).clamp(0.0, 1.0)
    }

    fn apply(&mut self, ui: &AppWindow, sh: &Shared, event: GuiEvent) {
        log_event(&event);
        match event {
            GuiEvent::Status(s) => ui.set_status_text(s.into()),
            GuiEvent::Error(m) => ui.set_status_text(format!("Error: {m}").into()),
            GuiEvent::Progress(f) => ui.set_overall_progress(f.clamp(0.0, 1.0)),
            GuiEvent::Segment { done, total } => ui.set_progress_text(format!("segments {done}/{total}").into()),
            GuiEvent::Stage { label, fraction } => {
                if !ui.get_busy() {
                    return;
                }
                // a new stage: the last one's segment count no longer applies
                if ui.get_stage_text().as_str() != label.as_str() {
                    runlog::line(&format!("  stage: {label}"));
                    ui.set_stage_text(label.into());
                    ui.set_progress_text("".into());
                }
                ui.set_episode_progress(fraction.clamp(0.0, 1.0));
                ui.set_overall_progress(self.overall(fraction));
            }
            GuiEvent::EpisodeStart { index, total, title } => {
                self.index = index;
                self.total = total.max(1);
                self.row = sh.data.lock().unwrap().job_rows.get(index.saturating_sub(1)).copied();
                if let Some(row) = self.row {
                    set_row(ui, row, |r| r.status = "run".into());
                }
                ui.set_status_text(format!("Episode {index}/{total}: {}", truncate_line(title.trim(), 60)).into());
                ui.set_progress_text("".into());
                ui.set_stage_text("".into());
                ui.set_episode_index(index as i32);
                ui.set_episode_total(self.total as i32);
                ui.set_episode_progress(0.0);
                ui.set_overall_progress(self.overall(0.0));
            }
            GuiEvent::EpisodeEnd { ok, name, err } => {
                let cancelled = err == progress::CANCELLED;
                if let Some(row) = self.row.take() {
                    set_row(ui, row, |r| {
                        r.status = if ok { "ok" } else if cancelled { "" } else { "fail" }.into();
                        if ok {
                            r.selected = false;
                        }
                    });
                }
                if ok {
                    ui.set_status_text(format!("Finished: {name}").into());
                } else if !cancelled {
                    self.last_error = format!("FAILED: {}", brief(&err));
                    ui.set_status_text(self.last_error.as_str().into());
                }
                refresh_count(ui);
            }
            GuiEvent::AllDone { ok, failed, notes, stopped } => {
                ui.set_busy(false);
                let finished = stopped.is_none();
                let mut line = match stopped {
                    Some(why) => format!("Stopped \u{2014} {ok} ok, {failed} failed. {why}"),
                    None => format!("All done \u{2014} {ok} ok, {failed} failed"),
                };
                for (what, episodes) in &notes {
                    line.push_str(" \u{00b7} ");
                    line.push_str(&summarise_note(what, episodes));
                }
                // one failure is worth naming outright; more are in the log
                if failed == 1 && !self.last_error.is_empty() {
                    line.push_str(" \u{00b7} ");
                    line.push_str(&self.last_error);
                }
                runlog::line(&line);
                ui.set_status_text(line.into());
                ui.set_overall_progress(if finished && ok > 0 { 1.0 } else { 0.0 });
                ui.set_episode_progress(0.0);
                ui.set_stage_text("".into());
                ui.set_progress_text("".into());
                *self = QueueView::default();
                refresh_count(ui);
            }
            _ => {}
        }
    }
}

// ---------------------------------------------------------------------------
// The window
// ---------------------------------------------------------------------------

pub fn run_gui() -> Result<(), slint::PlatformError> {
    let ui = AppWindow::new()?;
    let cfg = Config::load();

    // A fresh folder has no device files yet; unpack the bundled ones.
    if cdms::list_bundled().is_empty() {
        cdms::ensure_bundled();
    }
    mux::set_ffmpeg_override(cfg.ffmpeg_path.as_deref());

    let runtime = tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()
        .expect("tokio runtime");
    let http = http::build_client();
    let service = Service::from_key(&cfg.service);
    let sh = Arc::new(Shared {
        rt: runtime.handle().clone(),
        http: http.clone(),
        service: AtomicU8::new(service.index() as u8),
        hidive: Mutex::new(Arc::new(HidiveAuth::new(&cfg, http.clone()))),
        hd_signed_in: AtomicBool::new(false),
        guest: tokio::sync::Mutex::new(None),
        crunchyroll: Mutex::new(Arc::new(cr_auth::AuthClient::new(&cfg, http))),
        data: Mutex::new(Data::default()),
        listing: AtomicU64::new(0),
        searching: AtomicU64::new(0),
        encoders: Mutex::new(vec![("copy".to_string(), "Copy (no re-encode)".to_string())]),
    });

    // ---- what the dropdowns offer, and what is saved ----
    ui.set_app_version(format!("v{}", env!("CARGO_PKG_VERSION")).into());
    ui.set_quality_model(strings(QUALITIES.iter().map(|(l, _)| *l)));
    ui.set_audio_model(strings(LOCALES.iter().map(|(l, _)| *l)));
    ui.set_audio2_model(strings(with_first(NONE_LABEL)));
    ui.set_sub_model(strings(with_first(NO_SUBS_LABEL)));
    ui.set_sub2_model(strings(with_first(NONE_LABEL)));
    ui.set_container_model(strings(["MKV", "MP4"]));
    ui.set_encoder_model(strings(["Copy (no re-encode)"]));
    ui.set_preset_model(strings(PRESETS));
    ui.set_depth_model(strings(DEPTHS.iter().map(|(l, _)| *l)));
    show_options(&ui, &cfg);
    show_devices(&ui, &cfg);
    ui.set_service(service.index());
    clear_lists(&ui, service);
    refresh_account(&ui, &sh);
    if let Err(e) = apply_appearance(&ui, &cfg) {
        ui.set_status_text(format!("The saved background could not be loaded: {e}").into());
    }

    // ---- pipeline events ----
    let (tx, mut rx) = mpsc::unbounded_channel::<GuiEvent>();
    progress::attach(tx);
    let timer = Timer::default();
    {
        let weak = ui.as_weak();
        let sh = Arc::clone(&sh);
        let mut view = QueueView::default();
        timer.start(TimerMode::Repeated, Duration::from_millis(80), move || {
            let Some(ui) = weak.upgrade() else { return };
            while let Ok(event) = rx.try_recv() {
                view.apply(&ui, &sh, event);
            }
        });
    }

    // ---- which encoders this machine can run ----
    // Each probe is a one-frame encode, so it happens off the UI thread and
    // the dropdown fills in once the results land.
    {
        let weak = ui.as_weak();
        let sh = Arc::clone(&sh);
        let want = cfg.video_encoder.clone();
        std::thread::spawn(move || {
            let found = mux::probe_encoders();
            if found.is_empty() {
                return;
            }
            let labels: Vec<SharedString> = found.iter().map(|(_, l)| l.as_str().into()).collect();
            let index = found.iter().position(|(id, _)| *id == want).unwrap_or(0) as i32;
            *sh.encoders.lock().unwrap() = found;
            on_ui(&weak, move |ui| {
                ui.set_encoder_model(ModelRc::new(VecModel::from(labels)));
                ui.set_encoder_index(index);
            });
        });
    }

    // ---- HIDIVE: silent sign-in from the saved session ----
    if !cfg.hidive_refresh_token.trim().is_empty() {
        if service == Service::Hidive {
            ui.set_connecting(true);
            ui.set_auth_status("HIDIVE \u{00b7} connecting\u{2026}".into());
        }
        let weak = ui.as_weak();
        let sh2 = Arc::clone(&sh);
        sh.rt.spawn(async move {
            let outcome = sh2.hidive().token().await;
            if let Err(e) = &outcome {
                runlog::line(&format!("saved HIDIVE session: {e}"));
            }
            sh2.hd_signed_in.store(outcome.is_ok(), Ordering::SeqCst);
            on_ui(&weak, move |ui| {
                ui.set_connecting(false);
                if sh2.service() == Service::Hidive {
                    refresh_account(&ui, &sh2);
                    if outcome.is_err() {
                        ui.set_account_note("The saved session has expired \u{2014} sign in again.".into());
                    }
                }
            });
        });
    }

    // ---- Switch service ----
    {
        let weak = ui.as_weak();
        let sh = Arc::clone(&sh);
        ui.on_service_changed(move |idx| {
            let Some(ui) = weak.upgrade() else { return };
            let service = Service::from_index(idx);
            sh.service.store(service.index() as u8, Ordering::SeqCst);
            config::update(|c| c.service = service.key().to_string());
            // whatever was on its way for the other service is no longer wanted
            sh.bump_listing();
            sh.searching.fetch_add(1, Ordering::SeqCst);
            *sh.data.lock().unwrap() = Data::default();
            ui.set_search_text("".into());
            ui.set_connecting(false);
            clear_lists(&ui, service);
            refresh_account(&ui, &sh);
            ui.set_status_text(format!("{} selected", service.name()).into());
        });
    }

    // ---- Connect ----
    {
        let weak = ui.as_weak();
        let sh = Arc::clone(&sh);
        ui.on_connect_clicked(move || {
            let Some(ui) = weak.upgrade() else { return };
            if ui.get_connecting() || ui.get_signed_in() {
                return;
            }
            let service = sh.service();
            let weak = weak.clone();
            let sh2 = Arc::clone(&sh);
            match service {
                Service::Hidive => {
                    let email = ui.get_hd_email().trim().to_string();
                    let password = ui.get_hd_password().to_string();
                    if email.is_empty() || password.is_empty() {
                        ui.set_account_note("Enter your email and password.".into());
                        return;
                    }
                    ui.set_connecting(true);
                    ui.set_account_note("".into());
                    sh.rt.spawn(async move {
                        let outcome = sh2.hidive().login(&email, &password).await;
                        drop(password);
                        let outcome = outcome.map(|pair| {
                            let cfg = config::update(|c| {
                                c.hidive_refresh_token = pair.refresh_token.clone();
                                c.hidive_access_token = pair.authorisation_token.clone();
                            });
                            *sh2.hidive.lock().unwrap() = Arc::new(HidiveAuth::new(&cfg, sh2.http.clone()));
                            sh2.hd_signed_in.store(true, Ordering::SeqCst);
                        });
                        on_ui(&weak, move |ui| {
                            ui.set_connecting(false);
                            if outcome.is_ok() {
                                ui.set_hd_password("".into());
                            }
                            if sh2.service() != Service::Hidive {
                                return;
                            }
                            refresh_account(&ui, &sh2);
                            if let Err(e) = outcome {
                                let rejected = ["HTTP 400", "HTTP 401", "HTTP 403", "HTTP 404"].iter().any(|c| e.contains(c));
                                ui.set_account_note(
                                    if rejected { "Sign-in failed \u{2014} check the email and password.".to_string() } else { brief(&e) }
                                        .into(),
                                );
                            }
                        });
                    });
                }
                Service::Crunchyroll => {
                    let cookie = ui.get_cr_cookie().trim().to_string();
                    if cookie.is_empty() {
                        ui.set_account_note("Paste your etp_rt cookie first.".into());
                        return;
                    }
                    ui.set_connecting(true);
                    ui.set_account_note("".into());
                    sh.rt.spawn(async move {
                        let mut trial = Config::load();
                        trial.etp_rt = cookie.clone();
                        let client = cr_auth::AuthClient::new(&trial, sh2.http.clone());
                        let outcome = client.account_token().await.map(|_| ());
                        if outcome.is_ok() {
                            // saved only once it is known to work; a rotation
                            // during the check replaces it straight away
                            config::update(|c| c.etp_rt = cookie.clone());
                            client.persist_rotation().await;
                            *sh2.crunchyroll.lock().unwrap() = Arc::new(client);
                        }
                        on_ui(&weak, move |ui| {
                            ui.set_connecting(false);
                            if outcome.is_ok() {
                                ui.set_cr_cookie("".into());
                            }
                            if sh2.service() != Service::Crunchyroll {
                                return;
                            }
                            refresh_account(&ui, &sh2);
                            match outcome {
                                Ok(()) => ui.set_auth_status("Crunchyroll \u{00b7} connected".into()),
                                Err(e) => ui.set_account_note(brief(&e).into()),
                            }
                        });
                    });
                }
            }
        });
    }

    // ---- Sign out / forget the cookie ----
    {
        let weak = ui.as_weak();
        let sh = Arc::clone(&sh);
        ui.on_signout_clicked(move || {
            let Some(ui) = weak.upgrade() else { return };
            match sh.service() {
                Service::Hidive => {
                    let cfg = config::update(|c| {
                        c.hidive_refresh_token.clear();
                        c.hidive_access_token.clear();
                    });
                    *sh.hidive.lock().unwrap() = Arc::new(HidiveAuth::new(&cfg, sh.http.clone()));
                    sh.hd_signed_in.store(false, Ordering::SeqCst);
                }
                Service::Crunchyroll => {
                    let cfg = config::update(|c| c.etp_rt.clear());
                    *sh.crunchyroll.lock().unwrap() = Arc::new(cr_auth::AuthClient::new(&cfg, sh.http.clone()));
                }
            }
            refresh_account(&ui, &sh);
        });
    }

    // ---- Search ----
    {
        let weak = ui.as_weak();
        let sh = Arc::clone(&sh);
        ui.on_search_clicked(move || {
            let Some(ui) = weak.upgrade() else { return };
            let query = ui.get_search_text().trim().to_string();
            if query.is_empty() || ui.get_busy() {
                return;
            }
            let service = sh.service();
            let search_ticket = sh.searching.fetch_add(1, Ordering::SeqCst) + 1;
            ui.set_results(ModelRc::default());
            ui.set_selected_result(-1);
            ui.set_results_note("Searching\u{2026}".into());
            let weak = weak.clone();
            let sh2 = Arc::clone(&sh);
            sh.rt.spawn(async move {
                let found = search(&sh2, service, &query).await;
                if sh2.searching.load(Ordering::SeqCst) != search_ticket {
                    return;
                }
                match found {
                    Ok(Found::Series { hits, open }) => {
                        let rows: Vec<ResultRow> = hits
                            .iter()
                            .map(|(id, title)| ResultRow { title: title.trim().into(), id: id.as_str().into() })
                            .collect();
                        let note = if rows.is_empty() { format!("Nothing found for \u{201c}{query}\u{201d}.") } else { String::new() };
                        let first = hits.first().cloned().filter(|_| open);
                        sh2.data.lock().unwrap().results = hits;
                        let ticket = first.as_ref().map(|_| sh2.bump_listing());
                        let title = first.as_ref().map(|(_, t)| t.trim().to_string()).unwrap_or_default();
                        let opening = first.is_some();
                        on_ui(&weak, move |ui| {
                            ui.set_results(ModelRc::new(VecModel::from(rows)));
                            ui.set_results_note(note.into());
                            if opening {
                                ui.set_selected_result(0);
                                clear_queue(&ui, "Loading\u{2026}", "");
                                ui.set_series_title(title.into());
                            }
                        });
                        if let (Some((id, title)), Some(ticket)) = (first, ticket) {
                            show_series(&sh2, &weak, ticket, service, id, title).await;
                        }
                    }
                    Ok(Found::Episodes { series, season_number, listed }) => {
                        let ticket = sh2.bump_listing();
                        {
                            let mut data = sh2.data.lock().unwrap();
                            data.results.clear();
                            data.series_title = series.clone();
                            data.seasons.clear();
                        }
                        on_ui(&weak, move |ui| {
                            ui.set_results_note("Opened from the link.".into());
                            clear_queue(&ui, "Loading\u{2026}", "");
                            ui.set_series_title(series.into());
                        });
                        present(&sh2, &weak, ticket, season_number, listed);
                    }
                    Err(e) => {
                        sh2.data.lock().unwrap().results.clear();
                        let note = brief(&e);
                        on_ui(&weak, move |ui| ui.set_results_note(note.into()));
                    }
                }
            });
        });
    }

    // ---- Pick a series ----
    {
        let weak = ui.as_weak();
        let sh = Arc::clone(&sh);
        ui.on_result_clicked(move |idx| {
            let Some(ui) = weak.upgrade() else { return };
            if ui.get_busy() {
                return;
            }
            let picked = usize::try_from(idx).ok().and_then(|i| sh.data.lock().unwrap().results.get(i).cloned());
            let Some((id, title)) = picked else { return };
            let service = sh.service();
            let ticket = sh.bump_listing();
            ui.set_selected_result(idx);
            clear_queue(&ui, "Loading\u{2026}", "");
            ui.set_series_title(title.trim().into());
            let weak = weak.clone();
            let sh2 = Arc::clone(&sh);
            sh.rt.spawn(async move {
                show_series(&sh2, &weak, ticket, service, id, title).await;
            });
        });
    }

    // ---- Switch season ----
    {
        let weak = ui.as_weak();
        let sh = Arc::clone(&sh);
        ui.on_season_changed(move |idx| {
            let Some(ui) = weak.upgrade() else { return };
            let season = usize::try_from(idx).ok().and_then(|i| sh.data.lock().unwrap().seasons.get(i).cloned());
            let Some(season) = season else { return };
            let service = sh.service();
            let ticket = sh.bump_listing();
            ui.set_episodes(ModelRc::default());
            ui.set_queue_note("".into());
            ui.set_empty_title("Loading\u{2026}".into());
            ui.set_empty_hint("".into());
            refresh_count(&ui);
            let weak = weak.clone();
            let sh2 = Arc::clone(&sh);
            sh.rt.spawn(async move {
                show_season(&sh2, &weak, ticket, service, season).await;
            });
        });
    }

    // ---- Episode selection ----
    {
        let weak = ui.as_weak();
        ui.on_episode_toggled(move |idx, on| {
            let Some(ui) = weak.upgrade() else { return };
            if let Ok(row) = usize::try_from(idx) {
                set_row(&ui, row, |r| r.selected = on);
            }
            refresh_count(&ui);
        });
    }
    {
        let weak = ui.as_weak();
        ui.on_select_all(move |on| {
            let Some(ui) = weak.upgrade() else { return };
            for row in 0..ui.get_episodes().row_count() {
                set_row(&ui, row, |r| r.selected = on);
            }
            refresh_count(&ui);
        });
    }

    // ---- Download ----
    {
        let weak = ui.as_weak();
        let sh = Arc::clone(&sh);
        ui.on_start_clicked(move || {
            let Some(ui) = weak.upgrade() else { return };
            if ui.get_busy() {
                return;
            }
            let rows: Vec<usize> = ui
                .get_episodes()
                .iter()
                .enumerate()
                .filter_map(|(i, r)| r.selected.then_some(i))
                .collect();
            let (jobs, series, season) = {
                let mut data = sh.data.lock().unwrap();
                let jobs: Vec<Queued> = rows
                    .iter()
                    .filter_map(|&i| data.episodes.get(i))
                    .map(|(id, title)| Queued { id: id.clone(), title: title.clone() })
                    .collect();
                data.job_rows = rows;
                (jobs, data.series_title.clone(), data.season_number.max(1))
            };
            if jobs.is_empty() {
                ui.set_status_text("Nothing is ticked \u{2014} tick the episodes you want first.".into());
                return;
            }
            let service = sh.service();
            if service == Service::Crunchyroll && !sh.signed_in(service) {
                ui.set_status_text("Crunchyroll needs your etp_rt cookie to download. Add it under Account.".into());
                return;
            }

            let mut cfg = save_options(&ui, &sh);
            cfg.output_dir = output_path(&cfg.output_dir).to_string_lossy().into_owned();

            progress::set_cancel(false);
            ui.set_busy(true);
            ui.set_overall_progress(0.0);
            ui.set_episode_progress(0.0);
            ui.set_episode_index(0);
            ui.set_episode_total(jobs.len() as i32);
            ui.set_stage_text("".into());
            ui.set_progress_text("".into());
            ui.set_status_text("Starting\u{2026}".into());
            let sh2 = Arc::clone(&sh);
            // Its own thread: the pipelines block on ffmpeg, and their futures are not Send.
            std::thread::spawn(move || {
                let rt = sh2.rt.clone();
                match service {
                    Service::Hidive => {
                        let signed_in = sh2.hd_signed_in();
                        rt.block_on(queue::run_hidive(
                            || sh2.hd_token(),
                            sh2.http.clone(),
                            cfg,
                            series,
                            season,
                            jobs,
                            signed_in,
                        ));
                    }
                    Service::Crunchyroll => rt.block_on(queue::run_crunchyroll(sh2.cr(), cfg, jobs)),
                }
            });
        });
    }
    {
        let weak = ui.as_weak();
        ui.on_cancel_clicked(move || {
            let Some(ui) = weak.upgrade() else { return };
            if ui.get_busy() {
                progress::set_cancel(true);
                ui.set_status_text("Cancelling \u{2014} stopping at the next safe point\u{2026}".into());
            }
        });
    }

    // ---- Options ----
    {
        let weak = ui.as_weak();
        let sh = Arc::clone(&sh);
        ui.on_options_changed(move || {
            let Some(ui) = weak.upgrade() else { return };
            save_options(&ui, &sh);
        });
    }
    {
        let weak = ui.as_weak();
        ui.on_browse_output_clicked(move || {
            let Some(ui) = weak.upgrade() else { return };
            if let Some(dir) = native::pick_folder("Where should downloads go?") {
                config::update(|c| c.output_dir = dir.clone());
                ui.set_output_dir(dir.into());
            }
        });
    }
    {
        let weak = ui.as_weak();
        ui.on_open_output_clicked(move || {
            let Some(ui) = weak.upgrade() else { return };
            let dir = output_path(&ui.get_output_dir());
            let _ = std::fs::create_dir_all(&dir);
            if let Err(e) = native::open_folder(&dir.to_string_lossy()) {
                ui.set_status_text(e.into());
            }
        });
    }
    {
        let weak = ui.as_weak();
        ui.on_cdm_selected(move |idx| {
            let Some(ui) = weak.upgrade() else { return };
            let bundled = cdms::list_bundled();
            match usize::try_from(idx).ok().and_then(|i| bundled.get(i)) {
                Some((_, path)) => {
                    let chosen = path.to_string_lossy().into_owned();
                    let cfg = config::update(|c| c.wvd = Some(chosen));
                    show_devices(&ui, &cfg);
                    ui.set_status_text("Decryption device updated.".into());
                }
                // the "Custom..." entry: ask for a .wvd file
                None => match native::pick_file("Choose a Widevine device file", "*.wvd") {
                    Some(path) => use_custom_device(&ui, path),
                    None => show_devices(&ui, &Config::load()),
                },
            }
        });
    }
    {
        let weak = ui.as_weak();
        ui.on_pick_wvd_clicked(move || {
            let Some(ui) = weak.upgrade() else { return };
            if let Some(path) = native::pick_file("Choose a Widevine device file", "*.wvd") {
                use_custom_device(&ui, path);
            }
        });
    }
    {
        let weak = ui.as_weak();
        let sh = Arc::clone(&sh);
        ui.on_pick_ffmpeg_clicked(move || {
            let Some(ui) = weak.upgrade() else { return };
            if let Some(path) = native::pick_file("Choose an ffmpeg binary", native::PROGRAM_FILTER) {
                ui.set_ffmpeg_path(path.into());
                save_options(&ui, &sh);
                ui.set_status_text("Using a custom ffmpeg binary.".into());
            }
        });
    }

    // ---- Appearance: a background picture, and colours that follow it ----
    {
        let weak = ui.as_weak();
        ui.on_pick_background_clicked(move || {
            let Some(ui) = weak.upgrade() else { return };
            let Some(path) = native::pick_file("Choose a background image", "*.png;*.jpg;*.jpeg;*.webp") else { return };
            let mut cfg = Config::load();
            let before = cfg.background_image.replace(path.clone());
            match apply_appearance(&ui, &cfg) {
                Ok(()) => {
                    config::update(|c| c.background_image = Some(path));
                    ui.set_status_text("Background set.".into());
                }
                Err(e) => {
                    // put back what was there, rather than save a picture
                    // that cannot be shown
                    cfg.background_image = before;
                    let _ = apply_appearance(&ui, &cfg);
                    ui.set_status_text(format!("Background not changed: {e}").into());
                }
            }
        });
    }
    {
        let weak = ui.as_weak();
        ui.on_clear_background_clicked(move || {
            let Some(ui) = weak.upgrade() else { return };
            let cfg = config::update(|c| c.background_image = None);
            let _ = apply_appearance(&ui, &cfg);
            ui.set_status_text("Background cleared.".into());
        });
    }
    {
        let weak = ui.as_weak();
        ui.on_appearance_changed(move || {
            let Some(ui) = weak.upgrade() else { return };
            let dim = ui.get_background_dim().clamp(0.0, 0.9);
            let follow = ui.get_match_theme();
            let cfg = config::update(|c| {
                c.background_dim = dim;
                c.theme_from_background = follow;
            });
            if let Err(e) = apply_appearance(&ui, &cfg) {
                ui.set_status_text(format!("The background could not be loaded: {e}").into());
            }
        });
    }

    // ---- Updates: ask at start if allowed, and whenever asked ----
    {
        // where the notice leads once a newer release is known
        let page = Arc::new(Mutex::new(update::RELEASES_PAGE.to_string()));
        ui.set_check_updates(cfg.check_updates);
        ui.set_update_status(
            if cfg.check_updates { "Not checked yet." } else { "Not checked. Checking at start is off." }.into(),
        );

        let weak = ui.as_weak();
        let sh2 = Arc::clone(&sh);
        let page_for_check = Arc::clone(&page);
        ui.on_check_update_clicked(move || {
            if let Some(ui) = weak.upgrade() {
                check_for_update(&ui, &sh2, &page_for_check, true);
            }
        });

        let weak = ui.as_weak();
        let page_for_open = Arc::clone(&page);
        ui.on_open_update_clicked(move || {
            let Some(ui) = weak.upgrade() else { return };
            let url = page_for_open.lock().unwrap().clone();
            if let Err(why) = native::open_url(&url) {
                ui.set_status_text(why.into());
            }
        });

        let weak = ui.as_weak();
        ui.on_update_setting_changed(move || {
            let Some(ui) = weak.upgrade() else { return };
            let on = ui.get_check_updates();
            config::update(|c| c.check_updates = on);
        });

        if cfg.check_updates {
            check_for_update(&ui, &sh, &page, false);
        }
    }

    let result = ui.run();
    drop(timer);
    runtime.shutdown_background();
    result
}

#[cfg(test)]
mod tests {
    use super::*;

    fn eps(v: &[&str]) -> Vec<String> {
        v.iter().map(|s| s.to_string()).collect()
    }

    #[test]
    fn a_short_list_names_its_episodes_and_a_long_one_is_counted() {
        assert_eq!(
            summarise_note("no ja-JP subtitles", &eps(&["S01E03", "S01E07"])),
            "no ja-JP subtitles on S01E03, S01E07"
        );
        let all = eps(&["S01E01", "S01E02", "S01E03", "S01E04"]);
        assert_eq!(summarise_note("no ja-JP subtitles", &all), "no ja-JP subtitles on 4 episodes");
    }

    #[test]
    fn each_outcome_of_an_update_check_is_said_plainly() {
        let now = env!("CARGO_PKG_VERSION");
        let newer = Ok(Some(update::Release { tag: "v99.0.0".into(), page: String::new() }));
        assert_eq!(update_status(&newer), format!("v99.0.0 is available. You have v{now}."));
        assert_eq!(update_status(&Ok(None)), format!("You have the latest version, v{now}."));
        assert_eq!(
            update_status(&Err("could not reach gitlab.com".into())),
            "Could not check for updates: could not reach gitlab.com."
        );
    }

    #[test]
    fn a_name_typed_into_the_search_box_is_searched_for_not_opened() {
        assert!(crunchyroll_target("Frieren").is_none());
        assert!(crunchyroll_target("one piece").is_none());
        assert!(crunchyroll_target("GHOSTSTORIES").is_some(), "an id-shaped word is taken as an id");
        assert!(crunchyroll_target("Gintama").is_none());
    }

    #[test]
    fn links_and_ids_are_opened_as_what_they_point_at() {
        let series = crunchyroll_target("https://www.crunchyroll.com/series/GG5H5XQX4/frieren").unwrap();
        assert_eq!(series, (UrlType::Series, "GG5H5XQX4".to_string()));
        let episode = crunchyroll_target("https://www.crunchyroll.com/watch/GZ7UV8KWZ/the-journeys-end").unwrap();
        assert_eq!(episode, (UrlType::Episode, "GZ7UV8KWZ".to_string()));
        assert_eq!(crunchyroll_target("GG5H5XQX4").unwrap(), (UrlType::Series, "GG5H5XQX4".to_string()));
        assert_eq!(crunchyroll_target("season/GYE5CQMQ5").unwrap().0, UrlType::Season);
    }

    #[test]
    fn a_finished_episode_is_recognised_by_how_its_name_begins() {
        let files = vec![
            "s01e03 - the journey.mkv".to_string(),
            "nia liston - e1 - rising from the darkness [k0nl].mkv".to_string(),
            "s01e04 - killing magic [ja-jp+en-us].mp4".to_string(),
        ];
        assert!(on_disk(&files, "S01E03 - The Journey"));
        assert!(on_disk(&files, "Nia Liston - E1 - Rising From the Darkness"));
        assert!(on_disk(&files, "S01E04 - Killing Magic"));
        assert!(!on_disk(&files, "S01E05 - Phantoms"));
        assert!(!on_disk(&files, ""));
    }

    #[test]
    fn one_episode_is_not_mistaken_for_another_that_starts_the_same() {
        let files = vec!["show - e10 - racing.mkv".to_string()];
        assert!(!on_disk(&files, "Show - E1"));
        assert!(!on_disk(&files, "Show - E1 - Rising"));
    }

    #[test]
    fn the_queue_note_counts_episodes_and_those_already_here() {
        assert_eq!(queue_note(0, 0), "");
        assert_eq!(queue_note(1, 0), "1 episode");
        assert_eq!(queue_note(12, 3), "12 episodes \u{00b7} 3 already downloaded");
    }

    #[test]
    fn the_saved_service_is_read_leniently() {
        assert_eq!(Service::from_key("crunchyroll"), Service::Crunchyroll);
        assert_eq!(Service::from_key(" Crunchyroll "), Service::Crunchyroll);
        assert_eq!(Service::from_key("hidive"), Service::Hidive);
        assert_eq!(Service::from_key(""), Service::Hidive);
        assert_eq!(Service::from_index(Service::Crunchyroll.index()), Service::Crunchyroll);
    }
}
