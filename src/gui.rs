//! The window: one frontend over two services, and torrents.
//!
//! A switch chooses between HIDIVE, Crunchyroll and Torrents. For the two
//! services it changes how you sign in and where a search looks; the queue,
//! the options and the progress dock are shared, and the queue takes episodes
//! from both. Torrents have a section of their own ([`crate::torrent_view`]),
//! which takes over the middle of the window and the dock while it is chosen.
//!
//! Network work runs on a background tokio runtime and hands its results back
//! to the UI thread; a running queue reports through [`progress`]'s channel,
//! which a timer drains.

slint::include_modules!();

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU32, AtomicU64, AtomicU8, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use slint::{
    ComponentHandle, Model, ModelRc, Rgba8Pixel, SharedPixelBuffer, SharedString, Timer, TimerMode, VecModel, Weak,
};
use tokio::sync::mpsc;

use crate::config::{self, Config};
use crate::cr_api::{self, UrlType};
use crate::hidive_auth::HidiveAuth;
use crate::progress::{self, GuiEvent};
use crate::queue::{self, NewItem, Queue, Service, State};
use crate::{cdms, cr_auth, crunchy, dates, hidive_api, http, links, mux, naming, native, runlog, torrent_view, update};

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
const CUSTOM_NAME_LABEL: &str = "Custom\u{2026}";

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

fn search_hint(service: Service) -> &'static str {
    match service {
        Service::Hidive => "Search for a series by name.",
        Service::Crunchyroll => "Search for a series by name, or paste a Crunchyroll link.",
    }
}

// ---------------------------------------------------------------------------
// What is on show
// ---------------------------------------------------------------------------

/// A series as a search, or a link, gave it.
#[derive(Clone, Default)]
struct Hit {
    id: String,
    title: String,
    description: String,
    /// A line of facts: the year, how many seasons and episodes.
    meta: String,
    /// Addresses of its artwork: small and wide, tall, and large and wide.
    thumb: String,
    poster: String,
    banner: String,
}

#[derive(Clone)]
struct Season {
    id: String,
    title: String,
    number: i64,
}

/// An episode of the series on show.
#[derive(Clone)]
struct Ep {
    id: String,
    /// What the listing calls it, and what the queue and pipeline are told.
    title: String,
    season: i64,
    episode: Option<i64>,
    /// Its length, for the row.
    length: String,
    /// Set when it is listed ahead of its release, with what to say about when.
    soon: Option<String>,
    /// The facts its file name is built from.
    name_series: String,
    name_title: String,
    /// How its file was named before names followed a template.
    legacy_base: String,
    /// Whether its finished file is already in the output folder.
    have: bool,
}

impl Ep {
    fn naming(&self) -> naming::Episode<'_> {
        naming::Episode {
            series: &self.name_series,
            season: self.season,
            episode: self.episode.unwrap_or(1),
            title: &self.name_title,
        }
    }
}

/// What the lists on screen stand for, by row.
#[derive(Default)]
struct Data {
    results: Vec<Hit>,
    series_title: String,
    seasons: Vec<Season>,
    episodes: Vec<Ep>,
}

type Picture = SharedPixelBuffer<Rgba8Pixel>;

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
    queue: Arc<Queue>,
    /// Bumped whenever the episode list is asked to show something else, so a
    /// slow answer to an older request is dropped.
    listing: AtomicU64,
    searching: AtomicU64,
    /// The encoders the dropdown is showing, as (ffmpeg id, label).
    encoders: Mutex<Vec<(String, String)>>,
    /// Artwork already fetched, by address. None for one that would not load.
    pictures: Mutex<HashMap<String, Option<Picture>>>,
    /// Keeps a page of results from asking for all its artwork at once.
    picture_gate: tokio::sync::Semaphore,
    /// The Torrents section and its engine.
    torrents: Arc<torrent_view::View>,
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
                .map_err(|e| format!("HIDIVE session expired \u{2014} sign in again. ({})", brief(&e)));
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

fn plural(n: i64, one: &str) -> String {
    if n == 1 {
        format!("1 {one}")
    } else {
        format!("{n} {one}s")
    }
}

fn on_ui(weak: &Weak<AppWindow>, f: impl FnOnce(AppWindow) + Send + 'static) {
    let _ = weak.upgrade_in_event_loop(f);
}

fn minutes(secs: u32) -> String {
    if secs == 0 {
        String::new()
    } else {
        format!("{} min", ((secs as f32) / 60.0).round().max(1.0) as u32)
    }
}

/// How long is left, in words fit for a glance.
fn time_left(secs: f32) -> String {
    let secs = secs.max(0.0).round() as u64;
    if secs >= 3600 {
        format!("about {} h {:02} min left", secs / 3600, (secs % 3600) / 60)
    } else {
        format!("about {}:{:02} left", secs / 60, secs % 60)
    }
}

/// A download speed, in the unit that keeps the number readable.
fn speed_text(bytes_per_sec: f64) -> String {
    let mb = bytes_per_sec / 1_048_576.0;
    if mb >= 1.0 {
        format!("{mb:.1} MB/s")
    } else if bytes_per_sec >= 20_000.0 {
        format!("{:.0} KB/s", bytes_per_sec / 1024.0)
    } else {
        String::new()
    }
}

/// The finished files in the folders being asked about, read once each.
#[derive(Default)]
struct Shelf {
    folders: HashMap<PathBuf, Vec<String>>,
}

impl Shelf {
    /// Lower-cased names of the finished episodes in one folder.
    fn files(&mut self, dir: &Path) -> &[String] {
        self.folders.entry(dir.to_path_buf()).or_insert_with(|| {
            let Ok(entries) = std::fs::read_dir(dir) else { return Vec::new() };
            entries
                .flatten()
                .map(|e| e.file_name().to_string_lossy().to_lowercase())
                .filter(|n| n.ends_with(".mkv") || n.ends_with(".mp4"))
                .collect()
        })
    }

    /// Whether a finished file's name in `dir` begins the way this episode's
    /// would: the base, then the extension, a name tag or the audio tag.
    fn holds(&mut self, dir: &Path, base: &str) -> bool {
        starts_a_file(self.files(dir), base)
    }
}

fn starts_a_file(files: &[String], base: &str) -> bool {
    let base = base.trim().to_lowercase();
    !base.is_empty()
        && files
            .iter()
            .any(|f| f.strip_prefix(base.as_str()).is_some_and(|rest| rest.starts_with(['.', ' '])))
}

/// Whether an episode's file is already in the output folder, under the name
/// it would be given now or the one it would have been given before.
fn on_disk(shelf: &mut Shelf, cfg: &Config, out: &Path, ep: &Ep) -> bool {
    let named = ep.naming();
    let folder = out.join(naming::folder(&cfg.folders, &named));
    shelf.holds(&folder, &naming::stem(&cfg.name_template, &named)) || shelf.holds(out, &ep.legacy_base)
}

fn listing_note(total: usize, have: usize, soon: usize) -> String {
    let mut note = match total {
        0 => String::new(),
        1 => "1 episode".to_string(),
        n => format!("{n} episodes"),
    };
    if have > 0 {
        note.push_str(&format!(" \u{00b7} {have} already downloaded"));
    }
    if soon > 0 {
        note.push_str(&format!(" \u{00b7} {soon} not out yet"));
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

/// What a row says about its episode: where it stands in the queue if it is
/// in it, otherwise what the listing knows.
fn row_status(queue: &Queue, service: Service, ep: &Ep) -> &'static str {
    match queue.state_of(service, &ep.id) {
        Some(State::Queued) => "queued",
        Some(State::Running) => "run",
        Some(State::Done) => "ok",
        Some(State::Failed(_)) => "fail",
        None if ep.soon.is_some() => "soon",
        None if ep.have => "have",
        None => "",
    }
}

fn episode_row(queue: &Queue, service: Service, ep: &Ep) -> EpisodeRow {
    let status = row_status(queue, service, ep);
    EpisodeRow {
        title: ep.title.as_str().into(),
        meta: ep.soon.as_deref().unwrap_or(&ep.length).into(),
        status: status.into(),
        // ticked to begin with, unless there is nothing left to do for it
        selected: status.is_empty() || status == "fail",
    }
}

/// Bring the episode rows in line with the queue, without disturbing the
/// ticks the user has set on rows the queue has nothing to say about.
fn sync_rows(ui: &AppWindow, sh: &Shared) {
    let service = sh.service();
    let data = sh.data.lock().unwrap();
    let model = ui.get_episodes();
    for (i, ep) in data.episodes.iter().enumerate() {
        let Some(mut row) = model.row_data(i) else { break };
        let status = row_status(&sh.queue, service, ep);
        if row.status.as_str() != status {
            row.status = status.into();
            if matches!(status, "queued" | "run" | "ok" | "soon" | "have") {
                row.selected = false;
            }
            model.set_row_data(i, row);
        }
    }
    drop(data);
    refresh_count(ui);
}

/// Put the queue on screen: its rows, its counts, and the episode rows that
/// it has something to say about.
fn refresh_queue(ui: &AppWindow, sh: &Shared) {
    let items = sh.queue.snapshot();
    let (mut waiting, mut running, mut done, mut failed) = (0, 0, 0, 0);
    let rows: Vec<QueueRow> = items
        .iter()
        .map(|item| {
            let (status, note) = match &item.state {
                State::Queued => {
                    waiting += 1;
                    ("queued", String::new())
                }
                State::Running => {
                    running += 1;
                    ("run", String::new())
                }
                State::Done => {
                    done += 1;
                    ("ok", String::new())
                }
                State::Failed(why) => {
                    failed += 1;
                    ("fail", brief(why))
                }
            };
            QueueRow {
                key: item.key as i32,
                service: item.service.name().to_uppercase().into(),
                label: item.label().into(),
                note: note.into(),
                status: status.into(),
            }
        })
        .collect();
    let mut parts: Vec<String> = Vec::new();
    for (n, what) in [(waiting, "waiting"), (running, "downloading"), (done, "done"), (failed, "failed")] {
        if n > 0 {
            parts.push(format!("{n} {what}"));
        }
    }
    ui.set_queue_rows(ModelRc::new(VecModel::from(rows)));
    ui.set_queue_count(waiting + running);
    ui.set_queue_waiting(waiting);
    ui.set_queue_summary(parts.join(" \u{00b7} ").into());
    sync_rows(ui, sh);
}

/// What the account area and the pill in the top bar say for the service on show.
fn refresh_account(ui: &AppWindow, sh: &Shared) {
    // while torrents are on show the pill is theirs: it says which network
    if sh.torrents.is_active() {
        return;
    }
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
    ui.set_results_note(search_hint(service).into());
    clear_listing(ui, "Nothing here yet", "Search above, then pick a series to list its episodes.");
}

fn clear_listing(ui: &AppWindow, title: &str, hint: &str) {
    ui.set_series_title("".into());
    ui.set_series_meta("".into());
    ui.set_series_description("".into());
    ui.set_has_poster(false);
    ui.set_has_banner(false);
    ui.set_seasons(ModelRc::default());
    ui.set_season_idx(0);
    ui.set_episodes(ModelRc::default());
    ui.set_queue_note("".into());
    ui.set_empty_title(title.into());
    ui.set_empty_hint(hint.into());
    refresh_count(ui);
}

// ---------------------------------------------------------------------------
// Artwork
// ---------------------------------------------------------------------------

fn decode_picture(bytes: &[u8], max_width: u32, max_height: u32) -> Option<Picture> {
    let img = image::load_from_memory(bytes).ok()?;
    let img = if img.width() > max_width || img.height() > max_height {
        img.thumbnail(max_width, max_height)
    } else {
        img
    };
    let rgba = img.to_rgba8();
    Some(SharedPixelBuffer::clone_from_slice(rgba.as_raw(), rgba.width(), rgba.height()))
}

/// A picture from an address, scaled down to fit, or None if it cannot be
/// had. Each address is fetched once and remembered, failures included.
async fn picture(sh: &Shared, url: &str, max_width: u32, max_height: u32) -> Option<Picture> {
    if url.is_empty() {
        return None;
    }
    if let Some(known) = sh.pictures.lock().unwrap().get(url) {
        return known.clone();
    }
    let _turn = sh.picture_gate.acquire().await.ok()?;
    let bytes = async {
        let resp = sh.http.get(url).send().await.ok()?;
        if !resp.status().is_success() {
            return None;
        }
        resp.bytes().await.ok()
    }
    .await;
    let picture = match bytes {
        Some(bytes) => tokio::task::spawn_blocking(move || decode_picture(&bytes, max_width, max_height))
            .await
            .ok()
            .flatten(),
        None => None,
    };
    let mut known = sh.pictures.lock().unwrap();
    // a long session must not hold every poster it has ever shown
    if known.len() > 400 {
        known.clear();
    }
    known.insert(url.to_string(), picture.clone());
    picture
}

/// Fetch the thumbnails for a page of results and put each on its row, as
/// long as that page is still the one on show.
fn load_thumbnails(sh: &Arc<Shared>, weak: &Weak<AppWindow>, search_ticket: u64, hits: &[Hit]) {
    for (row, hit) in hits.iter().enumerate() {
        if hit.thumb.is_empty() {
            continue;
        }
        let (sh, weak, url) = (Arc::clone(sh), weak.clone(), hit.thumb.clone());
        let rt = sh.rt.clone();
        rt.spawn(async move {
            let Some(pixels) = picture(&sh, &url, 160, 90).await else { return };
            on_ui(&weak, move |ui| {
                if sh.searching.load(Ordering::SeqCst) != search_ticket {
                    return;
                }
                let model = ui.get_results();
                if let Some(mut r) = model.row_data(row) {
                    r.thumb = slint::Image::from_rgba8(pixels);
                    r.has_thumb = true;
                    model.set_row_data(row, r);
                }
            });
        });
    }
}

/// Fetch the poster and the wide artwork for the series on show.
fn load_series_art(sh: &Arc<Shared>, weak: &Weak<AppWindow>, ticket: u64, poster: String, banner: String) {
    for (url, tall) in [(poster, true), (banner, false)] {
        if url.is_empty() {
            continue;
        }
        let (sh, weak) = (Arc::clone(sh), weak.clone());
        let rt = sh.rt.clone();
        rt.spawn(async move {
            let (w, h) = if tall { (240, 320) } else { (960, 540) };
            let Some(pixels) = picture(&sh, &url, w, h).await else { return };
            on_ui(&weak, move |ui| {
                if !sh.listing_is(ticket) {
                    return;
                }
                let image = slint::Image::from_rgba8(pixels);
                if tall {
                    ui.set_series_poster(image);
                    ui.set_has_poster(true);
                } else {
                    ui.set_series_banner(image);
                    ui.set_has_banner(true);
                }
            });
        });
    }
}

// ---------------------------------------------------------------------------
// Listing: series -> seasons -> episodes, for either service
// ---------------------------------------------------------------------------

fn cr_hit(card: cr_api::SeriesCard) -> Hit {
    let mut facts: Vec<String> = Vec::new();
    if let Some(year) = card.year {
        facts.push(year.to_string());
    }
    if let Some(n) = card.seasons {
        facts.push(plural(n, "season"));
    }
    if let Some(n) = card.episodes {
        facts.push(plural(n, "episode"));
    }
    Hit {
        id: card.id,
        title: card.title,
        description: card.description,
        meta: facts.join(" \u{00b7} "),
        thumb: card.thumb_wide,
        poster: card.poster_tall,
        banner: card.poster_wide,
    }
}

fn hidive_hit(hit: hidive_api::SeriesHit) -> Hit {
    Hit {
        id: hit.id.to_string(),
        title: hit.title,
        description: hit.description,
        meta: if hit.seasons > 0 { plural(hit.seasons as i64, "season") } else { String::new() },
        thumb: hidive_api::sized(&hit.cover_url, 320, 180),
        poster: String::new(),
        banner: hidive_api::sized(&hit.cover_url, 960, 540),
    }
}

/// A series' seasons, and anything more the service says about the series
/// than the search did.
async fn seasons_of(sh: &Shared, service: Service, hit: &Hit) -> Result<(Vec<Season>, Hit), String> {
    let mut hit = hit.clone();
    match service {
        Service::Hidive => {
            let id: u64 = hit.id.parse().map_err(|_| format!("'{}' is not a HIDIVE series id", hit.id))?;
            let token = sh.hd_token().await?;
            let series = hidive_api::get_series(&sh.http, &token, id).await?;
            let seasons = series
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
                .collect::<Vec<_>>();
            // the series itself says more than its search entry did
            let long = series.long_description.trim();
            if !long.is_empty() && !long.eq_ignore_ascii_case("Missing translation") {
                hit.description = long.to_string();
            } else if !series.description.trim().is_empty() {
                hit.description = series.description.trim().to_string();
            }
            if !series.poster_url.is_empty() {
                hit.poster = hidive_api::sized(&series.poster_url, 300, 400);
            }
            if hit.banner.is_empty() && !series.cover_url.is_empty() {
                hit.banner = hidive_api::sized(&series.cover_url, 960, 540);
            }
            if hit.meta.is_empty() && !seasons.is_empty() {
                hit.meta = plural(seasons.len() as i64, "season");
            }
            Ok((seasons, hit))
        }
        Service::Crunchyroll => {
            let auth = sh.cr();
            let seasons = cr_api::get_seasons(&auth, &hit.id).await;
            auth.persist_rotation().await;
            let seasons = seasons?
                .into_iter()
                .map(|s| {
                    let name = s.title.trim().to_string();
                    Season {
                        title: if name.is_empty() { format!("Season {}", s.season_number) } else { name },
                        id: s.id,
                        number: s.season_number,
                    }
                })
                .collect();
            Ok((seasons, hit))
        }
    }
}

fn cr_episode(e: &cr_api::EpisodeListing, now: i64) -> Ep {
    let soon = if dates::is_never(&e.available_from) {
        Some("Unavailable".to_string())
    } else if dates::is_future(&e.available_from, now) {
        Some(dates::short_day(&e.available_from).map_or("Not out yet".to_string(), |d| format!("Coming {d}")))
    } else {
        None
    };
    Ep {
        id: e.id.clone(),
        title: crunchy::episode_label(e),
        season: e.season_number,
        episode: Some(e.episode_number),
        length: minutes(e.duration_secs),
        soon,
        name_series: e.series_title.trim().to_string(),
        name_title: e.title.trim().to_string(),
        legacy_base: format!(
            "S{:02}E{:02} - {}",
            e.season_number,
            e.episode_number,
            mux::sanitize_filename(&e.title)
        ),
        have: false,
    }
}

fn hidive_episode(e: &hidive_api::Episode, series_title: &str, season: &Season) -> Ep {
    let title = e.title.trim().to_string();
    let (numbered, plain) = naming::split_numbered_title(&title);
    let info = e.episode_information.as_ref();
    let soon = (!e.is_released()).then(|| {
        e.release_date()
            .and_then(dates::short_day)
            .map_or("Not out yet".to_string(), |d| format!("Coming {d}"))
    });
    let legacy = if series_title.trim().is_empty() {
        title.clone()
    } else {
        format!("{} - {}", series_title.trim(), title)
    };
    // a few responses carry milliseconds instead of seconds
    let secs = if e.duration > 100_000 { e.duration / 1000 } else { e.duration };
    Ep {
        id: e.id.to_string(),
        season: info.map(|i| i.season_number).filter(|n| *n > 0).unwrap_or(season.number),
        episode: info.map(|i| i.episode_number).filter(|n| *n > 0).or(numbered),
        length: minutes(secs),
        soon,
        name_series: series_title.trim().to_string(),
        name_title: plain.to_string(),
        legacy_base: mux::sanitize_filename(&legacy),
        have: false,
        title,
    }
}

/// A season's episodes, and the series title when the listing carries one.
async fn episodes_of(
    sh: &Shared,
    service: Service,
    season: &Season,
    series_title: &str,
) -> Result<(Vec<Ep>, Option<String>), String> {
    match service {
        Service::Hidive => {
            let id: u64 = season.id.parse().map_err(|_| format!("'{}' is not a HIDIVE season id", season.id))?;
            let token = sh.hd_token().await?;
            let page = hidive_api::get_season(&sh.http, &token, id).await?;
            Ok((page.episodes.iter().map(|e| hidive_episode(e, series_title, season)).collect(), None))
        }
        Service::Crunchyroll => {
            let auth = sh.cr();
            let episodes = cr_api::get_season_episodes(&auth, &season.id).await;
            auth.persist_rotation().await;
            let episodes = episodes?;
            let now = dates::now();
            let series = episodes.iter().map(|e| e.series_title.trim()).find(|t| !t.is_empty()).map(str::to_string);
            Ok((episodes.iter().map(|e| cr_episode(e, now)).collect(), series))
        }
    }
}

/// Mark which episodes are already in the output folder.
fn mark_on_disk(episodes: &mut [Ep]) {
    let cfg = Config::load();
    let out = cfg.output_path();
    let mut shelf = Shelf::default();
    for ep in episodes.iter_mut() {
        ep.have = on_disk(&mut shelf, &cfg, &out, ep);
    }
}

/// Put a listing on screen, unless the list has since been asked for
/// something else. Episodes already in the output folder, already queued or
/// not yet released start unticked.
fn present(sh: &Shared, weak: &Weak<AppWindow>, ticket: u64, service: Service, mut episodes: Vec<Ep>) {
    if !sh.listing_is(ticket) {
        return;
    }
    mark_on_disk(&mut episodes);
    let rows: Vec<EpisodeRow> = episodes.iter().map(|ep| episode_row(&sh.queue, service, ep)).collect();
    let have = episodes.iter().filter(|e| e.have && e.soon.is_none()).count();
    let soon = episodes.iter().filter(|e| e.soon.is_some()).count();
    let note = listing_note(rows.len(), have, soon);
    sh.data.lock().unwrap().episodes = episodes;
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
    match episodes_of(sh, service, &season, &series_title).await {
        Ok((episodes, _)) => present(sh, weak, ticket, service, episodes),
        Err(e) => listing_failed(sh, weak, ticket, &e),
    }
}

async fn show_series(sh: &Arc<Shared>, weak: &Weak<AppWindow>, ticket: u64, service: Service, hit: Hit) {
    let (seasons, hit) = match seasons_of(sh, service, &hit).await {
        Ok(found) => found,
        Err(e) => return listing_failed(sh, weak, ticket, &e),
    };
    if !sh.listing_is(ticket) {
        return;
    }
    {
        let mut data = sh.data.lock().unwrap();
        data.series_title = hit.title.trim().to_string();
        data.seasons = seasons.clone();
        data.episodes.clear();
    }
    let names: Vec<SharedString> = seasons.iter().map(|s| s.title.as_str().into()).collect();
    let (meta, description) = (hit.meta.clone(), hit.description.clone());
    on_ui(weak, move |ui| {
        ui.set_series_meta(meta.into());
        ui.set_series_description(description.into());
        ui.set_seasons(ModelRc::new(VecModel::from(names)));
        ui.set_season_idx(0);
    });
    load_series_art(sh, weak, ticket, hit.poster.clone(), hit.banner.clone());
    let Some(first) = seasons.first().cloned() else {
        return listing_failed(sh, weak, ticket, "This series lists no seasons.");
    };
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
    Series { hits: Vec<Hit>, open: bool },
    /// A link that named a season or an episode outright.
    Episodes { series: String, episodes: Vec<Ep> },
}

async fn search(sh: &Shared, service: Service, query: &str) -> Result<Found, String> {
    match service {
        Service::Hidive => {
            let token = sh.hd_token().await?;
            let hits = hidive_api::search_series_detailed(&sh.http, &token, query).await?;
            Ok(Found::Series { hits: hits.into_iter().map(hidive_hit).collect(), open: false })
        }
        Service::Crunchyroll => {
            let auth = sh.cr();
            let now = dates::now();
            let found = match crunchyroll_target(query) {
                None => cr_api::search_series_cards(&auth, query)
                    .await
                    .map(|cards| Found::Series { hits: cards.into_iter().map(cr_hit).collect(), open: false }),
                Some((UrlType::Series, id)) => {
                    let card = cr_api::get_series_card(&auth, &id)
                        .await
                        .unwrap_or_else(|_| cr_api::SeriesCard { id: id.clone(), title: id.clone(), ..Default::default() });
                    Ok(Found::Series { hits: vec![cr_hit(card)], open: true })
                }
                Some((UrlType::Season, id)) => cr_api::get_season_episodes(&auth, &id).await.map(|episodes| {
                    Found::Episodes {
                        series: episodes
                            .iter()
                            .map(|e| e.series_title.trim())
                            .find(|t| !t.is_empty())
                            .unwrap_or("")
                            .to_string(),
                        episodes: episodes.iter().map(|e| cr_episode(e, now)).collect(),
                    }
                }),
                Some((UrlType::Episode, id)) => cr_api::get_episode_info(&auth, &id).await.map(|info| {
                    let meta = &info.episode_metadata;
                    let episode = cr_api::EpisodeListing {
                        id: id.clone(),
                        title: info.title.clone(),
                        duration_secs: 0,
                        available_from: String::new(),
                        season_number: meta.season_number,
                        episode_number: meta.episode_number,
                        series_title: meta.series_title.clone(),
                        dub_guids: Default::default(),
                    };
                    Found::Episodes {
                        series: meta.series_title.trim().to_string(),
                        episodes: vec![cr_episode(&episode, now)],
                    }
                }),
            };
            auth.persist_rotation().await;
            found
        }
    }
}

// ---------------------------------------------------------------------------
// The queue, from the window's side
// ---------------------------------------------------------------------------

/// Put every ticked episode in the queue. Returns how many went in.
fn queue_ticked(ui: &AppWindow, sh: &Shared) -> usize {
    let service = sh.service();
    let ticked: Vec<usize> = ui
        .get_episodes()
        .iter()
        .enumerate()
        .filter_map(|(i, r)| (r.selected && r.status.as_str() != "soon").then_some(i))
        .collect();
    if ticked.is_empty() {
        return 0;
    }
    if service == Service::Crunchyroll && !sh.signed_in(service) {
        ui.set_status_text("Crunchyroll needs your etp_rt cookie to download. Add it under Account.".into());
        return 0;
    }
    let mut added = 0usize;
    {
        let data = sh.data.lock().unwrap();
        for &i in &ticked {
            let Some(ep) = data.episodes.get(i) else { continue };
            let new = NewItem {
                service,
                id: ep.id.clone(),
                series: if ep.name_series.is_empty() { data.series_title.clone() } else { ep.name_series.clone() },
                season: ep.season.max(1),
                episode: ep.episode,
                title: ep.title.clone(),
            };
            added += sh.queue.add(new) as usize;
        }
    }
    for &i in &ticked {
        set_row(ui, i, |r| r.selected = false);
    }
    sh.queue.take_changed();
    refresh_queue(ui, sh);
    added
}

/// Start working through the queue, if it is not already being worked.
fn start_queue(ui: &AppWindow, sh: &Arc<Shared>) {
    if ui.get_busy() || sh.queue.waiting() == 0 {
        return;
    }
    progress::set_cancel(false);
    ui.set_busy(true);
    ui.set_overall_progress(0.0);
    ui.set_episode_progress(0.0);
    ui.set_episode_index(0);
    ui.set_episode_total(sh.queue.waiting() as i32);
    ui.set_stage_text("".into());
    ui.set_progress_text("".into());
    ui.set_speed_text("".into());
    ui.set_eta_text("".into());
    ui.set_status_text("Starting\u{2026}".into());
    let sh = Arc::clone(sh);
    // Its own thread: the pipelines block on ffmpeg, and their futures are not Send.
    std::thread::spawn(move || {
        let rt = sh.rt.clone();
        rt.block_on(queue::run(&sh.queue, || sh.hd_token(), || sh.hd_signed_in(), sh.http.clone(), || sh.cr()));
    });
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
    ui.set_name_index(naming::preset_index(&cfg.name_template).unwrap_or(naming::PRESETS.len()) as i32);
    ui.set_name_template(cfg.name_template.as_str().into());
    ui.set_folders_index(naming::FOLDERS.iter().position(|(_, v)| *v == cfg.folders).unwrap_or(0) as i32);
    ui.set_video_crf(cfg.video_crf.as_str().into());
    ui.set_preset_index(PRESETS.iter().position(|p| *p == cfg.video_preset).unwrap_or(1) as i32);
    ui.set_depth_index(DEPTHS.iter().position(|(_, v)| *v == cfg.video_bit_depth).unwrap_or(0) as i32);
    ui.set_audio_reencode(cfg.audio_reencode);
    ui.set_audio_bitrate(cfg.audio_quality.as_str().into());
    ui.set_ffmpeg_path(cfg.ffmpeg_path.clone().unwrap_or_default().as_str().into());
    ui.set_ffmpeg_extra(cfg.ffmpeg_extra.as_str().into());
    ui.set_keep_raw(cfg.keep_raw);
    ui.set_notify_done(cfg.notify_done);
}

/// Save what the options show. Called on every change, so the settings on
/// screen are always the settings the next episode will use.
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
    // a ready-made pattern, or the one typed by hand once it has a token in it
    let template = match pick(ui.get_name_index()).and_then(|i| naming::PRESETS.get(i)) {
        Some((_, preset)) => Some(preset.to_string()),
        None => Some(ui.get_name_template().trim().to_string()).filter(|t| t.contains('{')),
    };
    let folders = pick(ui.get_folders_index()).and_then(|i| naming::FOLDERS.get(i)).map(|(_, v)| v.to_string());
    let crf = ui.get_video_crf().trim().to_string();
    let reencode = ui.get_audio_reencode();
    let bitrate = ui.get_audio_bitrate().trim().to_string();
    let ffmpeg = Some(ui.get_ffmpeg_path().trim().to_string()).filter(|p| !p.is_empty());
    let extra = ui.get_ffmpeg_extra().trim().to_string();
    let keep_raw = ui.get_keep_raw();
    let notify = ui.get_notify_done();

    let before = Config::load();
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
        if let Some(t) = template {
            c.name_template = t;
        }
        if let Some(f) = folders {
            c.folders = f;
        }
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
        c.notify_done = notify;
    });
    mux::set_ffmpeg_override(cfg.ffmpeg_path.as_deref());

    // where files go or what they are called changed: look again at which
    // of the episodes on show are already there
    if before.output_dir != cfg.output_dir || before.name_template != cfg.name_template || before.folders != cfg.folders {
        recheck_disk(ui, sh);
    }
    cfg
}

/// Look again at which episodes on show are already in the output folder.
fn recheck_disk(ui: &AppWindow, sh: &Shared) {
    let service = sh.service();
    let mut data = sh.data.lock().unwrap();
    mark_on_disk(&mut data.episodes);
    let model = ui.get_episodes();
    for (i, ep) in data.episodes.iter().enumerate() {
        let Some(mut row) = model.row_data(i) else { break };
        let status = row_status(&sh.queue, service, ep);
        if row.status.as_str() != status {
            // newly found on disk: nothing to do for it; no longer there: worth ticking again
            row.selected = status.is_empty();
            row.status = status.into();
            model.set_row_data(i, row);
        }
    }
    let have = data.episodes.iter().filter(|e| e.have && e.soon.is_none()).count();
    let soon = data.episodes.iter().filter(|e| e.soon.is_some()).count();
    ui.set_queue_note(listing_note(data.episodes.len(), have, soon).into());
    drop(data);
    refresh_count(ui);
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
    let buffer = SharedPixelBuffer::<Rgba8Pixel>::clone_from_slice(rgba.as_raw(), rgba.width(), rgba.height());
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

/// The newer release the last check found, if it found one.
type Latest = Arc<Mutex<Option<update::Release>>>;

/// Ask whether a newer release exists, off the UI thread, and show the
/// answer. `asked` is whether the user pressed the button: a check made
/// unprompted at start-up stays out of the status bar unless it finds
/// something, so a machine that is simply offline is not nagged about it.
fn check_for_update(ui: &AppWindow, sh: &Shared, latest: &Latest, asked: bool) {
    ui.set_update_checking(true);
    let weak = ui.as_weak();
    let latest = Arc::clone(latest);
    sh.rt.spawn(async move {
        let result = update::check(env!("CARGO_PKG_VERSION")).await;
        let status = update_status(&result);
        runlog::line(&format!("update check: {status}"));
        on_ui(&weak, move |ui| {
            ui.set_update_checking(false);
            ui.set_update_status(status.as_str().into());
            match &result {
                Ok(Some(release)) => {
                    ui.set_update_tag(release.tag.as_str().into());
                    ui.set_update_can_install(release.archive.is_some() && release.checksum.is_some());
                    *latest.lock().unwrap() = Some(release.clone());
                    // never over the top of a run's own progress
                    if asked || !ui.get_busy() {
                        ui.set_status_text(
                            format!("{} is available \u{2014} see Updates, or the notice by the name.", release.tag).into(),
                        );
                    }
                }
                Ok(None) => {
                    ui.set_update_tag("".into());
                    *latest.lock().unwrap() = None;
                }
                // a failed check says nothing about what was known before
                Err(_) => {}
            }
            if asked && !matches!(result, Ok(Some(_))) && !ui.get_busy() {
                ui.set_status_text(status.into());
            }
        });
    });
}

/// Fetch the release the check found, swap it in, and start it.
fn install_update(ui: &AppWindow, sh: &Shared, latest: &Latest) {
    if ui.get_update_installing() {
        return;
    }
    if ui.get_busy() {
        ui.set_status_text("Let the queue finish, or cancel it, before updating.".into());
        return;
    }
    let Some(release) = latest.lock().unwrap().clone() else { return };
    let Ok(exe) = std::env::current_exe() else {
        ui.set_status_text("Could not work out where this program is, so it was not updated.".into());
        return;
    };
    ui.set_update_installing(true);
    ui.set_update_status(format!("Downloading {}\u{2026}", release.tag).into());
    let weak = ui.as_weak();
    sh.rt.spawn(async move {
        let shown = AtomicU32::new(u32::MAX);
        let tag = release.tag.clone();
        let progress_weak = weak.clone();
        let outcome = update::install(&release, &exe, |done| {
            let percent = (done * 100.0) as u32;
            if shown.swap(percent, Ordering::Relaxed) != percent {
                let line = format!("Downloading {tag}\u{2026} {percent}%");
                on_ui(&progress_weak, move |ui| ui.set_update_status(line.into()));
            }
        })
        .await;
        runlog::line(&match &outcome {
            Ok(()) => format!("update: installed {}", release.tag),
            Err(e) => format!("update: {e}"),
        });
        on_ui(&weak, move |ui| match outcome {
            Ok(()) => {
                ui.set_update_status(format!("{} is installed. Restarting\u{2026}", release.tag).into());
                match update::relaunch(&exe) {
                    Ok(()) => {
                        remember_window(&ui);
                        let _ = slint::quit_event_loop();
                    }
                    Err(e) => {
                        ui.set_update_installing(false);
                        ui.set_update_status(
                            format!("{} is installed. Close and reopen Vendyr to use it. ({e})", release.tag).into(),
                        );
                    }
                }
            }
            Err(e) => {
                ui.set_update_installing(false);
                ui.set_update_status(format!("Not updated: {e}.").into());
                ui.set_status_text(format!("Not updated: {e}.").into());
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

/// Where the run stands, as far as the window has been told.
#[derive(Default)]
struct RunView {
    index: usize,
    total: usize,
    last_error: String,
    /// When the episode in progress began, and how far through it is.
    started: Option<Instant>,
    fraction: f32,
    /// How long each finished episode of this run took, in seconds.
    took: Vec<f32>,
    /// For the speed: bytes counted, and when, at the last reading.
    bytes_then: u64,
    read_at: Option<Instant>,
    speed: f64,
}

impl RunView {
    fn overall(&self, fraction: f32) -> f32 {
        let total = self.total.max(1) as f32;
        ((self.index.saturating_sub(1) as f32 + fraction.clamp(0.0, 1.0)) / total).clamp(0.0, 1.0)
    }

    /// Once a second while a queue runs: how fast, and how long is left.
    fn measure(&mut self, ui: &AppWindow, waiting: usize) {
        let now = Instant::now();
        let Some(then) = self.read_at else {
            self.read_at = Some(now);
            self.bytes_then = progress::bytes();
            return;
        };
        let span = now.duration_since(then).as_secs_f64();
        if span < 1.0 {
            return;
        }
        let bytes = progress::bytes();
        let latest = bytes.saturating_sub(self.bytes_then) as f64 / span;
        // eased, so one slow second does not make the figure jump about
        self.speed = if self.speed <= 0.0 { latest } else { self.speed * 0.6 + latest * 0.4 };
        self.bytes_then = bytes;
        self.read_at = Some(now);
        ui.set_speed_text(speed_text(self.speed).into());
        ui.set_eta_text(self.left(waiting).map(time_left).unwrap_or_default().into());
    }

    /// Seconds left for the whole queue, once there is enough to go on: the
    /// rest of this episode at the pace it has kept, and the usual time for
    /// each one still waiting.
    fn left(&self, waiting: usize) -> Option<f32> {
        let elapsed = self.started?.elapsed().as_secs_f32();
        if self.fraction < 0.04 || elapsed < 3.0 {
            return None;
        }
        let whole = elapsed / self.fraction;
        let usual = if self.took.is_empty() { whole } else { self.took.iter().sum::<f32>() / self.took.len() as f32 };
        Some((whole - elapsed).max(0.0) + usual * waiting as f32)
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
                self.fraction = fraction.clamp(0.0, 1.0);
                ui.set_episode_progress(self.fraction);
                ui.set_overall_progress(self.overall(fraction));
            }
            GuiEvent::EpisodeStart { index, total, title } => {
                self.index = index;
                self.total = total.max(1);
                self.started = Some(Instant::now());
                self.fraction = 0.0;
                ui.set_status_text(format!("Episode {index}/{total}: {}", truncate_line(title.trim(), 70)).into());
                ui.set_progress_text("".into());
                ui.set_stage_text("".into());
                ui.set_eta_text("".into());
                ui.set_episode_index(index as i32);
                ui.set_episode_total(self.total as i32);
                ui.set_episode_progress(0.0);
                ui.set_overall_progress(self.overall(0.0));
            }
            GuiEvent::EpisodeEnd { ok, name, err } => {
                if let Some(started) = self.started.take() {
                    if ok {
                        self.took.push(started.elapsed().as_secs_f32());
                    }
                }
                if ok {
                    ui.set_status_text(format!("Finished: {name}").into());
                } else if err != progress::CANCELLED {
                    self.last_error = format!("FAILED: {}", brief(&err));
                    ui.set_status_text(self.last_error.as_str().into());
                }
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
                // one failure is worth naming outright; more are in the queue and the log
                if failed == 1 && !self.last_error.is_empty() {
                    line.push_str(" \u{00b7} ");
                    line.push_str(&self.last_error);
                }
                runlog::line(&line);
                // worth a nudge only when nobody is looking at the window
                if Config::load().notify_done && !native::window_in_front() {
                    let shown = native::notify("Vendyr", &truncate_line(&line, 200));
                    runlog::line(&format!("notification {}", if shown { "shown" } else { "not taken by Windows" }));
                }
                ui.set_status_text(line.into());
                ui.set_overall_progress(if finished && ok > 0 { 1.0 } else { 0.0 });
                ui.set_episode_progress(0.0);
                ui.set_stage_text("".into());
                ui.set_progress_text("".into());
                ui.set_speed_text("".into());
                ui.set_eta_text("".into());
                *self = RunView::default();
                // what just landed on disk should say so the next time it is listed
                recheck_disk(ui, sh);
                refresh_queue(ui, sh);
            }
            _ => {}
        }
    }
}

// ---------------------------------------------------------------------------
// The window
// ---------------------------------------------------------------------------

/// Where a window of this size sits centred in an area, kept inside it: the
/// top-left corner, and the height to use if the area is too short for it.
fn centred(area: (i32, i32, i32, i32), width: i32, height: i32) -> (i32, i32, i32) {
    let (ax, ay, aw, ah) = area;
    let height = height.min(ah);
    (ax + ((aw - width) / 2).max(0), ay + ((ah - height) / 2).max(0), height)
}

/// Put the window back where it was, at the size it was, when that still
/// makes sense. The first time, with nowhere to go back to, centre it on the
/// main monitor: left to itself Windows can start it far enough down that the
/// bottom of the window, where the buttons are, is off the screen.
fn restore_window(ui: &AppWindow, cfg: &Config) {
    let window = ui.window();
    if cfg.window.is_none() && !cfg.window_maximized {
        if let Some(area) = native::work_area() {
            // the frame Windows adds around the 1280 by 840 the window asks for
            let scale = window.scale_factor().max(1.0);
            let (frame_w, frame_h) = (16, 39);
            let (width, height) = ((1280.0 * scale) as i32 + frame_w, (840.0 * scale) as i32 + frame_h);
            let (x, y, fitted) = centred(area, width, height);
            if fitted < height {
                window.set_size(slint::PhysicalSize::new((width - frame_w) as u32, (fitted - frame_h).max(400) as u32));
            }
            window.set_position(slint::PhysicalPosition::new(x, y));
        }
    }
    if let Some([x, y, width, height]) = cfg.window {
        if (900..=16_000).contains(&width) && (560..=16_000).contains(&height) {
            window.set_size(slint::PhysicalSize::new(width as u32, height as u32));
        }
        // a place that was on a monitor since unplugged is not worth going back to
        if native::on_a_screen(x, y, width) {
            window.set_position(slint::PhysicalPosition::new(x, y));
        }
    }
    if cfg.window_maximized {
        window.set_maximized(true);
    }
}

/// Remember where the window is and how big, for next time.
fn remember_window(ui: &AppWindow) {
    let window = ui.window();
    if window.is_minimized() {
        return;
    }
    let maximized = window.is_maximized();
    let (size, at) = (window.size(), window.position());
    config::update(|c| {
        c.window_maximized = maximized;
        // a maximised window says nothing about the size to go back to
        if !maximized {
            c.window = Some([at.x, at.y, size.width as i32, size.height as i32]);
        }
    });
}

fn last_search(cfg: &Config, service: Service) -> &str {
    match service {
        Service::Hidive => &cfg.last_search_hidive,
        Service::Crunchyroll => &cfg.last_search_crunchyroll,
    }
}

/// Shows the Torrents section, if it is not on show, and opens a torrent
/// that came from outside the window in it.
fn open_torrent_link(ui: &AppWindow, sh: &Shared, link: String) {
    if !sh.torrents.is_active() {
        // whatever was on its way for the source left behind is no longer wanted
        sh.bump_listing();
        sh.searching.fetch_add(1, Ordering::SeqCst);
        ui.set_service(2);
        torrent_view::enter(ui, &sh.torrents);
    }
    torrent_view::open_link(ui, &sh.torrents, link);
}

/// `open`: a torrent to open straight away (the program was started with
/// one). `window`: the lock that makes this the window links are handed to;
/// None when another window already is.
pub fn run_gui(open: Option<String>, window: Option<std::fs::File>) -> Result<(), slint::PlatformError> {
    // Tests: VENDYR_TEST_BACKGROUND=1 opens the window behind the others and
    // leaves the keyboard with whatever had it.
    let mut step_back = std::env::var_os("VENDYR_TEST_BACKGROUND").map(|_| native::foreground_window());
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
        queue: Arc::new(Queue::default()),
        listing: AtomicU64::new(0),
        searching: AtomicU64::new(0),
        encoders: Mutex::new(vec![("copy".to_string(), "Copy (no re-encode)".to_string())]),
        pictures: Mutex::new(HashMap::new()),
        picture_gate: tokio::sync::Semaphore::new(6),
        torrents: torrent_view::View::new(),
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
    ui.set_name_model(strings(naming::PRESETS.iter().map(|(l, _)| *l).chain([CUSTOM_NAME_LABEL])));
    ui.set_folders_model(strings(naming::FOLDERS.iter().map(|(l, _)| *l)));
    show_options(&ui, &cfg);
    show_devices(&ui, &cfg);
    ui.set_service(service.index());
    ui.set_search_text(last_search(&cfg, service).into());
    clear_lists(&ui, service);
    refresh_account(&ui, &sh);
    refresh_queue(&ui, &sh);
    if let Err(e) = apply_appearance(&ui, &cfg) {
        ui.set_status_text(format!("The saved background could not be loaded: {e}").into());
    }
    restore_window(&ui, &cfg);

    // ---- torrents: their section, and any left running last time ----
    torrent_view::init(&ui, &sh.torrents);
    if cfg.service.trim().eq_ignore_ascii_case("torrents") {
        ui.set_service(2);
        torrent_view::enter(&ui, &sh.torrents);
    }
    if let Some(link) = open {
        open_torrent_link(&ui, &sh, link);
    }

    // ---- pipeline events, the queue, and the speed ----
    let (tx, mut rx) = mpsc::unbounded_channel::<GuiEvent>();
    progress::attach(tx);
    let timer = Timer::default();
    {
        let weak = ui.as_weak();
        let sh = Arc::clone(&sh);
        let mut view = RunView::default();
        let takes_links = window.is_some();
        let mut links_checked = Instant::now();
        timer.start(TimerMode::Repeated, Duration::from_millis(80), move || {
            let Some(ui) = weak.upgrade() else { return };
            if let Some(previous) = step_back {
                if native::step_back(previous) {
                    step_back = None;
                }
            }
            while let Ok(event) = rx.try_recv() {
                view.apply(&ui, &sh, event);
            }
            if sh.queue.take_changed() {
                refresh_queue(&ui, &sh);
            }
            if ui.get_busy() {
                view.measure(&ui, sh.queue.waiting());
            }
            torrent_view::tick(&ui, &sh.torrents);
            // a link clicked while this window is open arrives here
            if takes_links && links_checked.elapsed() >= Duration::from_millis(300) {
                links_checked = Instant::now();
                let handed = links::take_handed_over();
                if !handed.is_empty() {
                    // several at once: the last one is the one on show
                    for link in handed {
                        open_torrent_link(&ui, &sh, link);
                    }
                    if step_back.is_none() && std::env::var_os("VENDYR_TEST_BACKGROUND").is_none() {
                        native::come_forward();
                    }
                }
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
            // whatever was on its way for the source left behind is no longer wanted
            if idx == 2 {
                config::update(|c| c.service = "torrents".to_string());
                sh.bump_listing();
                sh.searching.fetch_add(1, Ordering::SeqCst);
                torrent_view::enter(&ui, &sh.torrents);
                return;
            }
            torrent_view::leave(&sh.torrents);
            let service = Service::from_index(idx);
            sh.service.store(service.index() as u8, Ordering::SeqCst);
            let cfg = config::update(|c| c.service = service.key().to_string());
            // whatever was on its way for the other service is no longer wanted
            sh.bump_listing();
            sh.searching.fetch_add(1, Ordering::SeqCst);
            *sh.data.lock().unwrap() = Data::default();
            ui.set_search_text(last_search(&cfg, service).into());
            ui.set_connecting(false);
            ui.set_tab(0);
            clear_lists(&ui, service);
            refresh_account(&ui, &sh);
            if !ui.get_busy() {
                ui.set_status_text(format!("{} selected", service.name()).into());
            }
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
            if query.is_empty() {
                return;
            }
            if sh.torrents.is_active() {
                torrent_view::search(&ui, &sh.torrents, &query);
                return;
            }
            let service = sh.service();
            let search_ticket = sh.searching.fetch_add(1, Ordering::SeqCst) + 1;
            {
                let remembered = query.clone();
                config::update(move |c| match service {
                    Service::Hidive => c.last_search_hidive = remembered,
                    Service::Crunchyroll => c.last_search_crunchyroll = remembered,
                });
            }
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
                        let rows: Vec<(String, String)> =
                            hits.iter().map(|h| (h.title.trim().to_string(), h.meta.clone())).collect();
                        let note = if rows.is_empty() { format!("Nothing found for \u{201c}{query}\u{201d}.") } else { String::new() };
                        let first = hits.first().cloned().filter(|_| open);
                        sh2.data.lock().unwrap().results = hits.clone();
                        let ticket = first.as_ref().map(|_| sh2.bump_listing());
                        let title = first.as_ref().map(|h| h.title.trim().to_string()).unwrap_or_default();
                        let opening = first.is_some();
                        on_ui(&weak, move |ui| {
                            let rows: Vec<ResultRow> = rows
                                .into_iter()
                                .map(|(title, meta)| ResultRow {
                                    title: title.into(),
                                    meta: meta.into(),
                                    thumb: slint::Image::default(),
                                    has_thumb: false,
                                })
                                .collect();
                            ui.set_results(ModelRc::new(VecModel::from(rows)));
                            ui.set_results_note(note.into());
                            if opening {
                                ui.set_selected_result(0);
                                ui.set_tab(0);
                                clear_listing(&ui, "Loading\u{2026}", "");
                                ui.set_series_title(title.into());
                            }
                        });
                        load_thumbnails(&sh2, &weak, search_ticket, &hits);
                        if let (Some(hit), Some(ticket)) = (first, ticket) {
                            show_series(&sh2, &weak, ticket, service, hit).await;
                        }
                    }
                    Ok(Found::Episodes { series, episodes }) => {
                        let ticket = sh2.bump_listing();
                        {
                            let mut data = sh2.data.lock().unwrap();
                            data.results.clear();
                            data.series_title = series.clone();
                            data.seasons.clear();
                        }
                        on_ui(&weak, move |ui| {
                            ui.set_results_note("Opened from the link.".into());
                            ui.set_tab(0);
                            clear_listing(&ui, "Loading\u{2026}", "");
                            ui.set_series_title(series.into());
                        });
                        present(&sh2, &weak, ticket, service, episodes);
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
            let picked = usize::try_from(idx).ok().and_then(|i| sh.data.lock().unwrap().results.get(i).cloned());
            let Some(hit) = picked else { return };
            let service = sh.service();
            let ticket = sh.bump_listing();
            ui.set_selected_result(idx);
            ui.set_tab(0);
            clear_listing(&ui, "Loading\u{2026}", "");
            ui.set_series_title(hit.title.trim().into());
            ui.set_series_meta(hit.meta.as_str().into());
            ui.set_series_description(hit.description.as_str().into());
            let weak = weak.clone();
            let sh2 = Arc::clone(&sh);
            sh.rt.spawn(async move {
                show_series(&sh2, &weak, ticket, service, hit).await;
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
                set_row(&ui, row, |r| r.selected = on && r.status.as_str() != "soon");
            }
            refresh_count(&ui);
        });
    }
    {
        let weak = ui.as_weak();
        ui.on_select_all(move |on| {
            let Some(ui) = weak.upgrade() else { return };
            for row in 0..ui.get_episodes().row_count() {
                // "all" means all that can be downloaded and are not already under way
                set_row(&ui, row, |r| r.selected = on && !matches!(r.status.as_str(), "soon" | "queued" | "run"));
            }
            refresh_count(&ui);
        });
    }

    // ---- The queue ----
    {
        let weak = ui.as_weak();
        let sh = Arc::clone(&sh);
        ui.on_add_to_queue_clicked(move || {
            let Some(ui) = weak.upgrade() else { return };
            let added = queue_ticked(&ui, &sh);
            if added > 0 && !ui.get_busy() {
                ui.set_status_text(
                    format!("{} added to the queue. Press Start queue when you are ready.", plural(added as i64, "episode")).into(),
                );
            }
        });
    }
    {
        let weak = ui.as_weak();
        let sh = Arc::clone(&sh);
        ui.on_start_clicked(move || {
            let Some(ui) = weak.upgrade() else { return };
            if ui.get_busy() {
                return;
            }
            save_options(&ui, &sh);
            queue_ticked(&ui, &sh);
            start_queue(&ui, &sh);
        });
    }
    {
        let weak = ui.as_weak();
        let sh = Arc::clone(&sh);
        ui.on_queue_remove(move |key| {
            let Some(ui) = weak.upgrade() else { return };
            if let Ok(key) = u64::try_from(key) {
                sh.queue.remove(key);
                refresh_queue(&ui, &sh);
            }
        });
    }
    {
        let weak = ui.as_weak();
        let sh = Arc::clone(&sh);
        ui.on_queue_clear_finished(move || {
            let Some(ui) = weak.upgrade() else { return };
            sh.queue.clear_finished();
            refresh_queue(&ui, &sh);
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
        let sh = Arc::clone(&sh);
        ui.on_browse_output_clicked(move || {
            let Some(ui) = weak.upgrade() else { return };
            if let Some(dir) = native::pick_folder("Where should downloads go?") {
                ui.set_output_dir(dir.into());
                save_options(&ui, &sh);
            }
        });
    }
    {
        let weak = ui.as_weak();
        ui.on_open_output_clicked(move || {
            let Some(ui) = weak.upgrade() else { return };
            let dir = config::resolve_output(&ui.get_output_dir());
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
        let latest: Latest = Arc::new(Mutex::new(None));
        ui.set_check_updates(cfg.check_updates);
        ui.set_update_status(
            if cfg.check_updates { "Not checked yet." } else { "Not checked. Checking at start is off." }.into(),
        );

        let weak = ui.as_weak();
        let sh2 = Arc::clone(&sh);
        let for_check = Arc::clone(&latest);
        ui.on_check_update_clicked(move || {
            if let Some(ui) = weak.upgrade() {
                check_for_update(&ui, &sh2, &for_check, true);
            }
        });

        let weak = ui.as_weak();
        let for_open = Arc::clone(&latest);
        ui.on_open_update_clicked(move || {
            let Some(ui) = weak.upgrade() else { return };
            let page = for_open.lock().unwrap().as_ref().map(|r| r.page.clone());
            if let Err(why) = native::open_url(page.as_deref().unwrap_or(update::RELEASES_PAGE)) {
                ui.set_status_text(why.into());
            }
        });

        let weak = ui.as_weak();
        let sh2 = Arc::clone(&sh);
        let for_install = Arc::clone(&latest);
        ui.on_install_update_clicked(move || {
            if let Some(ui) = weak.upgrade() {
                install_update(&ui, &sh2, &for_install);
            }
        });

        let weak = ui.as_weak();
        ui.on_update_setting_changed(move || {
            let Some(ui) = weak.upgrade() else { return };
            let on = ui.get_check_updates();
            config::update(|c| c.check_updates = on);
        });

        if cfg.check_updates {
            check_for_update(&ui, &sh, &latest, false);
        }
    }

    // ---- Remember the window for next time ----
    {
        let weak = ui.as_weak();
        ui.window().on_close_requested(move || {
            if let Some(ui) = weak.upgrade() {
                remember_window(&ui);
            }
            slint::CloseRequestResponse::HideWindow
        });
    }

    let result = ui.run();
    drop(timer);
    // pauses every torrent and saves where each one is
    sh.torrents.shutdown();
    drop(window);
    runtime.shutdown_background();
    result
}

#[cfg(test)]
mod tests {
    use super::*;

    fn eps(v: &[&str]) -> Vec<String> {
        v.iter().map(|s| s.to_string()).collect()
    }

    fn episode(series: &str, season: i64, number: i64, title: &str) -> Ep {
        Ep {
            id: number.to_string(),
            title: format!("E{number} - {title}"),
            season,
            episode: Some(number),
            length: "24 min".to_string(),
            soon: None,
            name_series: series.to_string(),
            name_title: title.to_string(),
            legacy_base: mux::sanitize_filename(&format!("{series} - E{number} - {title}")),
            have: false,
        }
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
        let newer = Ok(Some(update::Release { tag: "v99.0.0".into(), page: String::new(), archive: None, checksum: None }));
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
        assert!(starts_a_file(&files, "S01E03 - The Journey"));
        assert!(starts_a_file(&files, "Nia Liston - E1 - Rising From the Darkness"));
        assert!(starts_a_file(&files, "S01E04 - Killing Magic"));
        assert!(!starts_a_file(&files, "S01E05 - Phantoms"));
        assert!(!starts_a_file(&files, ""));
    }

    #[test]
    fn one_episode_is_not_mistaken_for_another_that_starts_the_same() {
        let files = vec!["show - e10 - racing.mkv".to_string()];
        assert!(!starts_a_file(&files, "Show - E1"));
        assert!(!starts_a_file(&files, "Show - E1 - Rising"));
    }

    #[test]
    fn a_file_is_found_under_the_new_name_in_its_folder_or_the_old_name_beside_it() {
        let out = std::env::temp_dir().join(format!("vendyr_shelf_test_{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&out);
        let season = out.join("Show").join("Season 01");
        std::fs::create_dir_all(&season).unwrap();
        std::fs::write(season.join("Show - S01E02 - Second [K0NL].mkv"), b"x").unwrap();
        std::fs::write(out.join("Show - E3 - Third.mkv"), b"x").unwrap();

        let cfg = Config { folders: "season".to_string(), ..Config::default() };
        let mut shelf = Shelf::default();
        assert!(!on_disk(&mut shelf, &cfg, &out, &episode("Show", 1, 1, "First")));
        assert!(on_disk(&mut shelf, &cfg, &out, &episode("Show", 1, 2, "Second")), "the template's name, in its folder");
        assert!(on_disk(&mut shelf, &cfg, &out, &episode("Show", 1, 3, "Third")), "the old name, beside the folders");

        // with folders off, the file inside the season folder is not where it is looked for
        let flat = Config::default();
        assert!(!on_disk(&mut Shelf::default(), &flat, &out, &episode("Show", 1, 2, "Second")));
        let _ = std::fs::remove_dir_all(&out);
    }

    #[test]
    fn a_row_follows_the_queue_first_and_the_listing_otherwise() {
        let q = Queue::default();
        let mut ep = episode("Show", 1, 1, "First");
        assert_eq!(row_status(&q, Service::Hidive, &ep), "");
        assert!(episode_row(&q, Service::Hidive, &ep).selected, "nothing known about it: ticked");

        ep.have = true;
        assert_eq!(row_status(&q, Service::Hidive, &ep), "have");
        assert!(!episode_row(&q, Service::Hidive, &ep).selected);

        ep.soon = Some("Coming Dec 22".to_string());
        let row = episode_row(&q, Service::Hidive, &ep);
        assert_eq!((row.status.as_str(), row.meta.as_str(), row.selected), ("soon", "Coming Dec 22", false));

        q.add(NewItem {
            service: Service::Hidive,
            id: ep.id.clone(),
            series: "Show".into(),
            season: 1,
            episode: Some(1),
            title: ep.title.clone(),
        });
        assert_eq!(row_status(&q, Service::Hidive, &ep), "queued");
        assert_eq!(row_status(&q, Service::Crunchyroll, &ep), "soon", "the other service's queue entries are not this one");
    }

    #[test]
    fn the_listing_note_counts_what_is_here_and_what_is_not_out() {
        assert_eq!(listing_note(0, 0, 0), "");
        assert_eq!(listing_note(1, 0, 0), "1 episode");
        assert_eq!(listing_note(12, 3, 0), "12 episodes \u{00b7} 3 already downloaded");
        assert_eq!(listing_note(12, 2, 2), "12 episodes \u{00b7} 2 already downloaded \u{00b7} 2 not out yet");
    }

    #[test]
    fn a_hidive_episode_takes_its_numbers_from_the_listing_and_its_state_from_playback() {
        let season = Season { id: "39540".into(), title: "Season 1".into(), number: 1 };
        let out: hidive_api::Episode = serde_json::from_value(serde_json::json!({
            "id": 1025219, "title": "E1 - Rising From the Darkness", "duration": 1442,
            "onlinePlayback": "AVAILABLE",
            "episodeInformation": {"seasonNumber": 1, "episodeNumber": 1}
        }))
        .unwrap();
        let ep = hidive_episode(&out, "Nia Liston", &season);
        assert_eq!((ep.episode, ep.season, ep.name_title.as_str()), (Some(1), 1, "Rising From the Darkness"));
        assert_eq!((ep.soon.clone(), ep.length.as_str()), (None, "24 min"));
        assert_eq!(ep.legacy_base, "Nia Liston - E1 - Rising From the Darkness");

        let coming: hidive_api::Episode = serde_json::from_value(serde_json::json!({
            "id": 1025228, "title": "E12 - Coming 12/22/26 12:55 UTC", "duration": 0,
            "onlinePlayback": "NOT_AVAILABLE",
            "computedReleases": [{"date": "2026-12-22T12:55:00Z"}],
            "episodeInformation": {"seasonNumber": 1, "episodeNumber": 12}
        }))
        .unwrap();
        let ep = hidive_episode(&coming, "Nia Liston", &season);
        assert_eq!(ep.soon.as_deref(), Some("Coming Dec 22"));
        assert_eq!(ep.episode, Some(12));
    }

    #[test]
    fn a_crunchyroll_episode_is_held_back_until_subscribers_can_watch_it() {
        let listing = |from: &str| cr_api::EpisodeListing {
            id: "G1".into(),
            title: "Shall We Go, Then?".into(),
            duration_secs: 1440,
            available_from: from.into(),
            season_number: 2,
            episode_number: 1,
            series_title: "Frieren".into(),
            dub_guids: Default::default(),
        };
        let now = dates::parse("2026-12-12T18:00:00Z").unwrap();
        assert_eq!(cr_episode(&listing("2026-03-27T15:00:00Z"), now).soon, None);
        assert_eq!(cr_episode(&listing(""), now).soon, None);
        assert_eq!(cr_episode(&listing("2026-12-19T15:00:00Z"), now).soon.as_deref(), Some("Coming Dec 19"));
        assert_eq!(cr_episode(&listing("9998-11-30T17:45:00Z"), now).soon.as_deref(), Some("Unavailable"));
        let ep = cr_episode(&listing(""), now);
        assert_eq!(ep.legacy_base, "S02E01 - Shall We Go, Then_");
        assert_eq!(naming::stem(naming::DEFAULT_TEMPLATE, &ep.naming()), "Frieren - S02E01 - Shall We Go, Then_");
    }

    #[test]
    fn a_first_window_is_centred_and_never_hangs_off_the_bottom() {
        // a 1080p monitor with a taskbar: the window fits, and is centred
        assert_eq!(centred((0, 0, 1920, 1032), 1296, 879), (312, 76, 879));
        // a short screen: it starts at the top and is cut down to fit
        assert_eq!(centred((0, 0, 1366, 728), 1296, 879), (35, 0, 728));
        // a work area that does not start at the corner, as with a taskbar on the left
        assert_eq!(centred((60, 0, 1860, 1080), 1296, 879), (342, 100, 879));
        // a screen narrower than the window: flush left rather than off to the left
        assert_eq!(centred((0, 0, 1024, 728), 1296, 879).0, 0);
    }

    #[test]
    fn speed_and_time_left_read_at_a_glance() {
        assert_eq!(speed_text(12.4 * 1_048_576.0), "12.4 MB/s");
        assert_eq!(speed_text(512.0 * 1024.0), "512 KB/s");
        assert_eq!(speed_text(900.0), "", "a trickle is not worth a figure");
        assert_eq!(time_left(42.0), "about 0:42 left");
        assert_eq!(time_left(190.4), "about 3:10 left");
        assert_eq!(time_left(4320.0), "about 1 h 12 min left");
    }

    #[test]
    fn time_left_waits_until_there_is_something_to_go_on() {
        let mut view = RunView::default();
        assert_eq!(view.left(3), None, "nothing has started");
        view.started = Some(Instant::now() - Duration::from_secs(20));
        view.fraction = 0.01;
        assert_eq!(view.left(3), None, "too little of the episode to judge by");
        view.fraction = 0.5;
        let alone = view.left(0).unwrap();
        assert!((alone - 20.0).abs() < 1.5, "half done in 20s leaves about 20s, got {alone}");
        // two more waiting, each expected to take what this one is taking
        let queued = view.left(2).unwrap();
        assert!((queued - 100.0).abs() < 4.0, "got {queued}");
        // once episodes have finished, their real times are what the rest are judged by
        view.took = vec![10.0, 14.0];
        let learned = view.left(2).unwrap();
        assert!((learned - 44.0).abs() < 2.0, "got {learned}");
    }
}
