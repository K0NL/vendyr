//! The download queue: episodes from any series and either service, worked
//! through one after another.
//!
//! The queue is shared between the window, which adds to it and shows it, and
//! the runner, which takes the next waiting episode until none are left.
//! Episodes can be added while it runs. Progress is reported through
//! [`progress`]; nothing here knows the window exists.
//!
//! Crunchyroll episodes keep the care the Sylarys queue took: resting before
//! the service's request allowance runs out, waiting out a refusal instead of
//! writing the episode off, and one more try at the end for a plain failure.

use std::future::Future;
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use crate::config::Config;
use crate::crunchy::{self, Cli};
use crate::http::normalize_locale;
use crate::progress::{self, GuiEvent};
use crate::{cr_auth, cr_drm, http, mux, pacer, runlog, EpisodeJob};

/// Which of the two services an episode comes from.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum Service {
    Hidive,
    Crunchyroll,
}

impl Service {
    pub fn from_index(i: i32) -> Self {
        if i == 1 {
            Service::Crunchyroll
        } else {
            Service::Hidive
        }
    }

    pub fn from_key(key: &str) -> Self {
        if key.trim().eq_ignore_ascii_case("crunchyroll") {
            Service::Crunchyroll
        } else {
            Service::Hidive
        }
    }

    pub fn index(self) -> i32 {
        self as i32
    }

    pub fn key(self) -> &'static str {
        match self {
            Service::Hidive => "hidive",
            Service::Crunchyroll => "crunchyroll",
        }
    }

    pub fn name(self) -> &'static str {
        match self {
            Service::Hidive => "HIDIVE",
            Service::Crunchyroll => "Crunchyroll",
        }
    }
}

/// Where a queued episode stands.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum State {
    Queued,
    Running,
    Done,
    /// With why, in words fit to show.
    Failed(String),
}

/// An episode to add to the queue.
#[derive(Debug, Clone)]
pub struct NewItem {
    pub service: Service,
    /// The service's own id for the episode.
    pub id: String,
    pub series: String,
    pub season: i64,
    /// The episode's number when the listing gave one.
    pub episode: Option<i64>,
    /// What the listing calls the episode.
    pub title: String,
}

/// One episode in the queue.
#[derive(Debug, Clone)]
pub struct Item {
    /// Its handle in the queue, which outlives any reordering.
    pub key: u64,
    pub service: Service,
    pub id: String,
    pub series: String,
    pub season: i64,
    pub episode: Option<i64>,
    pub title: String,
    pub state: State,
    /// Set once it has failed and been put back for its one further try.
    second_try: bool,
}

impl Item {
    /// What the queue calls it: the series, then the episode.
    pub fn label(&self) -> String {
        let (series, title) = (self.series.trim(), self.title.trim());
        if series.is_empty() {
            title.to_string()
        } else {
            format!("{series} \u{00b7} {title}")
        }
    }
}

/// The queue itself. Cheap to share: every method takes `&self`.
#[derive(Default)]
pub struct Queue {
    items: Mutex<Vec<Item>>,
    next_key: AtomicU64,
    changed: AtomicBool,
}

impl Queue {
    fn touch(&self) {
        self.changed.store(true, Ordering::SeqCst);
    }

    /// Whether anything has changed since this was last asked.
    pub fn take_changed(&self) -> bool {
        self.changed.swap(false, Ordering::SeqCst)
    }

    /// Add an episode to the end. One that is already waiting or running is
    /// left where it is; one that finished or failed is put back to wait.
    /// Returns whether the queue now has it waiting because of this call.
    pub fn add(&self, new: NewItem) -> bool {
        let mut items = self.items.lock().unwrap();
        if let Some(at) = items.iter().position(|i| i.service == new.service && i.id == new.id) {
            if matches!(items[at].state, State::Queued | State::Running) {
                return false;
            }
            items.remove(at);
        }
        let key = self.next_key.fetch_add(1, Ordering::SeqCst) + 1;
        items.push(Item {
            key,
            service: new.service,
            id: new.id,
            series: new.series,
            season: new.season,
            episode: new.episode,
            title: new.title,
            state: State::Queued,
            second_try: false,
        });
        drop(items);
        self.touch();
        true
    }

    /// Take a waiting or finished episode out. The one in progress stays.
    pub fn remove(&self, key: u64) {
        let mut items = self.items.lock().unwrap();
        let before = items.len();
        items.retain(|i| i.key != key || i.state == State::Running);
        let removed = items.len() != before;
        drop(items);
        if removed {
            self.touch();
        }
    }

    /// Drop everything that finished or failed, keeping what is still to do.
    pub fn clear_finished(&self) {
        let mut items = self.items.lock().unwrap();
        items.retain(|i| matches!(i.state, State::Queued | State::Running));
        drop(items);
        self.touch();
    }

    /// Every item, in order, as it stands now.
    pub fn snapshot(&self) -> Vec<Item> {
        self.items.lock().unwrap().clone()
    }

    /// How many are waiting their turn.
    pub fn waiting(&self) -> usize {
        self.items.lock().unwrap().iter().filter(|i| i.state == State::Queued).count()
    }

    /// Where an episode stands, if it is in the queue at all.
    pub fn state_of(&self, service: Service, id: &str) -> Option<State> {
        self.items
            .lock()
            .unwrap()
            .iter()
            .find(|i| i.service == service && i.id == id)
            .map(|i| i.state.clone())
    }

    /// The next waiting episode, marked as running.
    fn take_next(&self) -> Option<Item> {
        let mut items = self.items.lock().unwrap();
        let next = items.iter_mut().find(|i| i.state == State::Queued)?;
        next.state = State::Running;
        let taken = next.clone();
        drop(items);
        self.touch();
        Some(taken)
    }

    fn set_state(&self, key: u64, state: State) {
        let mut items = self.items.lock().unwrap();
        if let Some(item) = items.iter_mut().find(|i| i.key == key) {
            item.state = state;
        }
        drop(items);
        self.touch();
    }

    /// Put failed episodes back to wait for their one further try.
    fn second_try(&self, keys: &[u64]) {
        let mut items = self.items.lock().unwrap();
        for item in items.iter_mut().filter(|i| keys.contains(&i.key)) {
            if matches!(item.state, State::Failed(_)) {
                item.state = State::Queued;
                item.second_try = true;
            }
        }
        drop(items);
        self.touch();
    }
}

/// This many episodes failing back to back means the trouble is not with the
/// episodes, so the queue stops instead of failing its way to the end.
const MAX_FAILURES_IN_A_ROW: usize = 3;

pub const CANCELLED_NOTE: &str = "Cancelled. What was still waiting is still in the queue.";

/// Work through the queue until nothing is waiting, it is cancelled, or it
/// has to stop. `hidive_token` hands back a usable HIDIVE token each time it
/// is asked; `crunchyroll` hands back the current Crunchyroll session.
pub async fn run<F, Fut, S, C>(queue: &Queue, hidive_token: F, hidive_signed_in: S, http: reqwest::Client, crunchyroll: C)
where
    F: Fn() -> Fut,
    Fut: Future<Output = Result<String, String>>,
    S: Fn() -> bool,
    C: Fn() -> Arc<cr_auth::AuthClient>,
{
    let _ = progress::take_notes();
    runlog::line(&format!("run started: {} episode(s) waiting", queue.waiting()));

    let (mut ok, mut failed, mut failed_in_a_row, mut position) = (0usize, 0usize, 0usize, 0usize);
    // plain Crunchyroll failures, worth one more try once the rest is through
    let mut retry_later: Vec<u64> = Vec::new();
    let mut stopped: Option<String> = None;

    loop {
        if progress::cancelled() {
            break;
        }
        let item = match queue.take_next() {
            Some(item) => item,
            None if retry_later.is_empty() => break,
            None => {
                runlog::line(&format!("retrying {} failed episode(s) once", retry_later.len()));
                queue.second_try(&std::mem::take(&mut retry_later));
                continue;
            }
        };
        position += 1;

        // The settings as they stand now, so a change made while the queue
        // runs applies from the next episode on.
        let mut cfg = Config::load();
        cfg.output_dir = cfg.output_path().to_string_lossy().into_owned();
        mux::set_ffmpeg_override(cfg.ffmpeg_path.as_deref());

        // Rest before the allowance runs out rather than after: once the
        // service starts refusing, every further request only prolongs it.
        if item.service == Service::Crunchyroll && !rest_if_needed(&cfg).await {
            queue.set_state(item.key, State::Queued);
            break;
        }

        let title = if item.second_try { format!("{} (second try)", item.label()) } else { item.label() };
        progress::emit(GuiEvent::EpisodeStart { index: position, total: position + queue.waiting(), title });

        let outcome = match item.service {
            Service::Hidive => hidive_episode(&item, &hidive_token, &http, &cfg, hidive_signed_in()).await,
            Service::Crunchyroll => {
                let auth = crunchyroll();
                let done = crunchyroll_episode(&item, &auth, &cfg).await;
                // if auth rotated the etp_rt cookie mid-run, persist the fresh one
                if auth.persist_rotation().await.is_some() {
                    progress::emit(GuiEvent::Status(
                        "Crunchyroll rotated the cookie \u{2014} new one saved automatically.".to_string(),
                    ));
                }
                done
            }
        };

        match outcome {
            Ok(path) => {
                ok += 1;
                failed_in_a_row = 0;
                if item.second_try {
                    failed = failed.saturating_sub(1);
                }
                queue.set_state(item.key, State::Done);
                progress::emit(GuiEvent::EpisodeEnd { ok: true, name: path.display().to_string(), err: String::new() });
            }
            Err(_) if progress::cancelled() => {
                // not its fault: it goes back to wait for the next run
                queue.set_state(item.key, State::Queued);
                progress::emit(GuiEvent::EpisodeEnd { ok: false, name: String::new(), err: progress::CANCELLED.to_string() });
                break;
            }
            Err(e) => {
                if !item.second_try {
                    failed += 1;
                }
                failed_in_a_row += 1;
                let left = queue.waiting();
                if item.service == Service::Crunchyroll && http::is_refusal(&e) {
                    // every wait was used up and it is still saying no; the
                    // episodes after this one would only be refused as well
                    stopped = Some(format!(
                        "Crunchyroll kept refusing requests, so {left} episode(s) were left waiting. Try again later."
                    ));
                } else {
                    if item.service == Service::Crunchyroll && !item.second_try {
                        retry_later.push(item.key);
                    }
                    if failed_in_a_row >= MAX_FAILURES_IN_A_ROW && left > 0 {
                        stopped = Some(format!(
                            "{failed_in_a_row} episodes failed in a row, so {left} were left waiting. See vendyr.log for why."
                        ));
                    }
                }
                queue.set_state(item.key, State::Failed(e.clone()));
                progress::emit(GuiEvent::EpisodeEnd { ok: false, name: String::new(), err: e });
            }
        }
        if stopped.is_some() {
            break;
        }
    }

    let stopped = stopped.or_else(|| progress::cancelled().then(|| CANCELLED_NOTE.to_string()));
    progress::emit(GuiEvent::AllDone { ok, failed, notes: progress::take_notes(), stopped });
}

// ---------------------------------------------------------------------------
// HIDIVE
// ---------------------------------------------------------------------------

async fn hidive_episode<F, Fut>(
    item: &Item,
    token: &F,
    http: &reqwest::Client,
    cfg: &Config,
    signed_in: bool,
) -> Result<PathBuf, String>
where
    F: Fn() -> Fut,
    Fut: Future<Output = Result<String, String>>,
{
    let vod_id: u64 = item.id.parse().map_err(|_| format!("'{}' is not a HIDIVE episode id", item.id))?;
    let token = token().await?;
    let episode = EpisodeJob {
        vod_id,
        series_title: &item.series,
        episode_title: &item.title,
        season: item.season.max(1),
        episode: item.episode,
    };
    let done = crate::download_episode(http, &token, cfg, &episode).await;
    if done.is_err() && !cfg.keep_raw {
        let _ = std::fs::remove_dir_all(crate::work_dir(vod_id));
    }
    done.map_err(|e| hidive_error(&e, signed_in))
}

/// The one HIDIVE failure worth rewording: an episode the session may not play.
fn hidive_error(e: &str, signed_in: bool) -> String {
    if !e.contains("playerUrlCallback") {
        e.to_string()
    } else if signed_in {
        "this account cannot play that episode (not released yet, or outside the subscription or region)".to_string()
    } else {
        "sign in to HIDIVE to download this episode".to_string()
    }
}

// ---------------------------------------------------------------------------
// Crunchyroll
// ---------------------------------------------------------------------------

/// Waits before retrying when too many playback sessions are open. Stale
/// sessions expire within minutes, so short waits are enough.
const SESSION_CAP_WAITS_SECS: [u64; 3] = [120, 300, 600];

/// Waits before retrying after "too many requests". This limit is on requests
/// over a long stretch: a run that hit it was still refused 22 minutes later,
/// and had cleared after 50 minutes left alone. So the waits are long, and
/// few, in case asking again while refused is itself counted.
const RATE_LIMIT_WAITS_SECS: [u64; 3] = [1800, 1800, 1800];

/// Opens the countdown shown while waiting. Named so the log can leave the
/// once-a-second repeats of it out.
pub const RETRY_NOTICE: &str = "Crunchyroll refused the request. Trying again in";

/// Opens the countdown shown while resting ahead of the request limit.
pub const REST_NOTICE: &str = "Pausing to stay within Crunchyroll's request limit. Continuing in";

/// The retry schedule for a refusal, or none if `err` is not one.
fn refusal_waits(err: &str) -> &'static [u64] {
    if http::is_stream_limit_message(err) {
        &SESSION_CAP_WAITS_SECS
    } else if http::is_refusal(err) {
        &RATE_LIMIT_WAITS_SECS
    } else {
        &[]
    }
}

/// The wait before retrying, if `err` is a refusal and waits remain.
fn refusal_wait(err: &str, waits_used: usize) -> Option<u64> {
    refusal_waits(err).get(waits_used).copied()
}

/// Count down a second at a time, so Cancel is honoured promptly. Returns
/// false if the run was cancelled while waiting.
async fn count_down(secs: u64, line: impl Fn(u64) -> String) -> bool {
    for left in (1..=secs).rev() {
        if progress::cancelled() {
            return false;
        }
        progress::emit(GuiEvent::Status(line(left)));
        tokio::time::sleep(Duration::from_secs(1)).await;
    }
    !progress::cancelled()
}

/// The most playback requests one episode can make with these settings: one
/// for the episode, and one more for each audio language, since any of them
/// may live on another release. Erring high only means resting a little early.
fn requests_per_episode(cfg: &Config) -> u32 {
    if cfg.include_dubs {
        return 6;
    }
    let second = cfg.audio_lang2.trim();
    let languages = if second.is_empty() || second.eq_ignore_ascii_case(cfg.audio_lang.trim()) {
        1
    } else {
        2
    };
    1 + languages
}

/// Rest, if the request allowance is nearly spent, until it is whole again.
/// Returns false if the run was cancelled while resting.
async fn rest_if_needed(cfg: &Config) -> bool {
    let secs = pacer::rest_needed(requests_per_episode(cfg));
    if secs == 0 {
        return true;
    }
    runlog::line(&format!("  pausing {secs}s: the playback request allowance is nearly spent"));
    count_down(secs, |left| format!("{REST_NOTICE} {}:{:02}", left / 60, left % 60)).await
}

/// One Crunchyroll episode, waiting out a refusal and trying again.
async fn crunchyroll_episode(item: &Item, auth: &cr_auth::AuthClient, cfg: &Config) -> Result<PathBuf, String> {
    let out_dir = PathBuf::from(&cfg.output_dir);
    std::fs::create_dir_all(&out_dir).map_err(|e| format!("cannot create output dir: {e}"))?;
    let wvd = cr_drm::find_wvd(cfg.wvd.as_deref())?;

    // The second language rides along as a dub: the pipeline already muxes
    // however many audio tracks it is handed.
    let mut audio = vec![normalize_locale(&cfg.audio_lang)];
    let second = normalize_locale(cfg.audio_lang2.trim());
    if !cfg.audio_lang2.trim().is_empty() && !second.eq_ignore_ascii_case(&audio[0]) {
        audio.push(second);
    }
    let cli = Cli::for_queue(audio, cfg.include_dubs);

    // A refusal is the service saying "not now", so the same episode is
    // tried again after a wait instead of being written off.
    let mut waits_used = 0usize;
    loop {
        let e = match crunchy::process_episode(auth, cfg, &wvd, &out_dir, &cli, &item.id).await {
            Ok(path) => return Ok(path),
            Err(e) => e,
        };
        if progress::cancelled() {
            let _ = std::fs::remove_dir_all(crunchy::work_dir(&item.id));
            return Err(e);
        }
        let Some(secs) = refusal_wait(&e, waits_used) else { return Err(e) };
        waits_used += 1;
        let of = refusal_waits(&e).len();
        runlog::line(&format!("  refused: {e} | waiting {secs}s, then retry {waits_used} of {of}"));
        let waited = count_down(secs, |left| {
            format!("{RETRY_NOTICE} {}:{:02} (retry {waits_used} of {of})", left / 60, left % 60)
        })
        .await;
        if !waited {
            return Err(e);
        }
    }
}

#[cfg(test)]
mod queue_tests {
    use super::*;

    fn new(service: Service, id: &str) -> NewItem {
        NewItem {
            service,
            id: id.to_string(),
            series: "Show".to_string(),
            season: 1,
            episode: None,
            title: format!("Episode {id}"),
        }
    }

    fn ids(q: &Queue) -> Vec<String> {
        q.snapshot().into_iter().map(|i| i.id).collect()
    }

    #[test]
    fn episodes_wait_in_the_order_they_were_added_across_services() {
        let q = Queue::default();
        assert!(q.add(new(Service::Hidive, "1")));
        assert!(q.add(new(Service::Crunchyroll, "G2")));
        assert!(q.add(new(Service::Hidive, "3")));
        assert_eq!(q.waiting(), 3);
        assert_eq!(q.take_next().unwrap().id, "1");
        assert_eq!(q.take_next().unwrap().id, "G2");
        assert_eq!(q.waiting(), 1);
    }

    #[test]
    fn the_same_episode_is_not_queued_twice_but_the_same_id_on_the_other_service_is() {
        let q = Queue::default();
        assert!(q.add(new(Service::Hidive, "7")));
        assert!(!q.add(new(Service::Hidive, "7")), "already waiting");
        assert!(q.add(new(Service::Crunchyroll, "7")), "a different service is a different episode");
        let running = q.take_next().unwrap();
        assert!(!q.add(new(Service::Hidive, "7")), "already running");
        assert_eq!(running.state, State::Running);
        assert_eq!(ids(&q).len(), 2);
    }

    #[test]
    fn a_finished_or_failed_episode_can_be_queued_again_and_goes_to_the_back() {
        let q = Queue::default();
        q.add(new(Service::Hidive, "1"));
        q.add(new(Service::Hidive, "2"));
        let first = q.take_next().unwrap();
        q.set_state(first.key, State::Failed("no".into()));
        assert!(q.add(new(Service::Hidive, "1")));
        assert_eq!(ids(&q), ["2", "1"]);
        assert_eq!(q.state_of(Service::Hidive, "1"), Some(State::Queued));
    }

    #[test]
    fn removing_leaves_the_running_episode_alone() {
        let q = Queue::default();
        q.add(new(Service::Hidive, "1"));
        q.add(new(Service::Hidive, "2"));
        let running = q.take_next().unwrap();
        let waiting = q.snapshot()[1].key;
        q.remove(running.key);
        q.remove(waiting);
        assert_eq!(ids(&q), ["1"]);
    }

    #[test]
    fn clearing_finished_keeps_what_is_still_to_do() {
        let q = Queue::default();
        for id in ["1", "2", "3", "4"] {
            q.add(new(Service::Hidive, id));
        }
        let a = q.take_next().unwrap();
        q.set_state(a.key, State::Done);
        let b = q.take_next().unwrap();
        q.set_state(b.key, State::Failed("x".into()));
        q.take_next().unwrap();
        q.clear_finished();
        assert_eq!(ids(&q), ["3", "4"]);
    }

    #[test]
    fn a_failed_episode_put_back_for_a_second_try_says_so() {
        let q = Queue::default();
        q.add(new(Service::Crunchyroll, "G1"));
        let first = q.take_next().unwrap();
        assert!(!first.second_try);
        q.set_state(first.key, State::Failed("x".into()));
        q.second_try(&[first.key]);
        let again = q.take_next().unwrap();
        assert!(again.second_try);
        assert_eq!(again.key, first.key);
    }

    #[test]
    fn every_change_is_noticed_once() {
        let q = Queue::default();
        assert!(!q.take_changed());
        q.add(new(Service::Hidive, "1"));
        assert!(q.take_changed());
        assert!(!q.take_changed());
        q.take_next();
        assert!(q.take_changed());
    }

    #[test]
    fn a_label_names_the_series_and_the_episode() {
        let q = Queue::default();
        q.add(new(Service::Hidive, "1"));
        assert_eq!(q.snapshot()[0].label(), "Show \u{00b7} Episode 1");
        q.add(NewItem { series: String::new(), ..new(Service::Hidive, "2") });
        assert_eq!(q.snapshot()[1].label(), "Episode 2");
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

#[cfg(test)]
mod pacing_tests {
    use super::requests_per_episode;
    use crate::config::Config;

    fn cfg(audio: &str, audio2: &str, dubs: bool) -> Config {
        Config {
            audio_lang: audio.to_string(),
            audio_lang2: audio2.to_string(),
            include_dubs: dubs,
            ..Config::default()
        }
    }

    #[test]
    fn one_language_is_budgeted_two_requests_and_two_languages_three() {
        assert_eq!(requests_per_episode(&cfg("ja-JP", "", false)), 2);
        assert_eq!(requests_per_episode(&cfg("en-US", "ja-JP", false)), 3);
    }

    #[test]
    fn the_same_language_twice_is_one_language() {
        assert_eq!(requests_per_episode(&cfg("en-US", "EN-us", false)), 2);
    }

    #[test]
    fn all_dubs_is_budgeted_generously() {
        assert!(requests_per_episode(&cfg("en-US", "", true)) >= 6);
    }
}

#[cfg(test)]
mod retry_tests {
    use super::{hidive_error, refusal_wait, RATE_LIMIT_WAITS_SECS, SESSION_CAP_WAITS_SECS};

    // the refusal a real run hit, as the log recorded it
    const RATE_LIMITED: &str = "playback failed: HTTP 429: {\"error\":4294,\"reason\":\"Too many requests\"}";

    #[test]
    fn a_refusal_is_retried_after_each_wait_in_turn_and_then_given_up_on() {
        for (used, secs) in RATE_LIMIT_WAITS_SECS.iter().enumerate() {
            assert_eq!(refusal_wait(RATE_LIMITED, used), Some(*secs));
        }
        assert_eq!(refusal_wait(RATE_LIMITED, RATE_LIMIT_WAITS_SECS.len()), None);
    }

    #[test]
    fn a_rate_limit_waits_far_longer_than_the_session_cap() {
        // 17 minutes of waiting was not enough for the rate limit
        assert!(RATE_LIMIT_WAITS_SECS[0] >= 25 * 60);
        assert!(RATE_LIMIT_WAITS_SECS.iter().sum::<u64>() >= 60 * 60);
        assert_eq!(refusal_wait(crate::http::STREAM_LIMIT_MESSAGE, 0), Some(SESSION_CAP_WAITS_SECS[0]));
        assert!(SESSION_CAP_WAITS_SECS[0] < RATE_LIMIT_WAITS_SECS[0]);
    }

    #[test]
    fn the_session_cap_message_we_raise_ourselves_is_retried() {
        assert!(refusal_wait(crate::http::STREAM_LIMIT_MESSAGE, 0).is_some());
    }

    #[test]
    fn a_failure_of_the_episode_itself_is_never_waited_on() {
        assert_eq!(refusal_wait("ffmpeg mux failed: Invalid data found", 0), None);
        assert_eq!(refusal_wait("playback failed: HTTP 404: not found", 0), None);
    }

    #[test]
    fn no_schedule_keeps_the_queue_waiting_for_more_than_two_hours() {
        for waits in [&SESSION_CAP_WAITS_SECS, &RATE_LIMIT_WAITS_SECS] {
            assert!(waits.iter().sum::<u64>() <= 2 * 60 * 60);
        }
    }

    #[test]
    fn an_episode_the_session_may_not_play_says_what_to_do_about_it() {
        let raw = "no playerUrlCallback — cannot access this episode";
        assert!(hidive_error(raw, false).contains("sign in"));
        assert!(hidive_error(raw, true).contains("account"));
        assert_eq!(hidive_error("ffmpeg mux failed", true), "ffmpeg mux failed");
    }
}
