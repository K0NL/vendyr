//! Working through a queue of episodes, one after another, for either
//! service. Everything is reported through [`progress`], which the window
//! listens to; nothing here knows the window exists.
//!
//! The Crunchyroll half is the Sylarys queue: it rests before the service's
//! request allowance runs out, waits out a refusal instead of writing the
//! episode off, and gives each plain failure one more try at the end.

use std::future::Future;
use std::path::PathBuf;
use std::sync::Arc;
use std::time::Duration;

use crate::config::Config;
use crate::crunchy::{self, Cli};
use crate::http::normalize_locale;
use crate::progress::{self, GuiEvent};
use crate::{cr_auth, cr_drm, http, mux, pacer, runlog, EpisodeJob};

/// One episode waiting its turn: the service's id for it and what to call it.
pub struct Queued {
    pub id: String,
    pub title: String,
}

/// This many episodes failing back to back means the trouble is not with the
/// episodes, so the queue stops instead of failing its way to the end.
const MAX_FAILURES_IN_A_ROW: usize = 3;

pub const CANCELLED_NOTE: &str = "Cancelled before the queue finished.";

fn start(index: usize, total: usize, title: &str) {
    progress::emit(GuiEvent::EpisodeStart { index: index + 1, total, title: title.to_string() });
}

fn finish(ok: usize, failed: usize, stopped: Option<String>) {
    let stopped = stopped.or_else(|| progress::cancelled().then(|| CANCELLED_NOTE.to_string()));
    progress::emit(GuiEvent::AllDone { ok, failed, notes: progress::take_notes(), stopped });
}

// ---------------------------------------------------------------------------
// HIDIVE
// ---------------------------------------------------------------------------

/// Download HIDIVE episodes in order. `token` hands back a usable access
/// token each time it is asked, since one does not outlive a long queue.
pub async fn run_hidive<F, Fut>(
    token: F,
    http: reqwest::Client,
    cfg: Config,
    series: String,
    season: i64,
    jobs: Vec<Queued>,
    signed_in: bool,
) where
    F: Fn() -> Fut,
    Fut: Future<Output = Result<String, String>>,
{
    let _ = progress::take_notes();
    mux::set_ffmpeg_override(cfg.ffmpeg_path.as_deref());
    runlog::line(&format!("run started: {} HIDIVE episode(s)", jobs.len()));

    let total = jobs.len();
    let (mut ok, mut failed, mut failed_in_a_row) = (0usize, 0usize, 0usize);
    let mut stopped = None;

    for (i, job) in jobs.iter().enumerate() {
        if progress::cancelled() {
            break;
        }
        start(i, total, &job.title);
        let result = match (job.id.parse::<u64>(), token().await) {
            (Err(_), _) => Err(format!("'{}' is not a HIDIVE episode id", job.id)),
            (_, Err(e)) => Err(e),
            (Ok(vod_id), Ok(token)) => {
                let episode = EpisodeJob { vod_id, series_title: &series, episode_title: &job.title, season };
                let done = crate::download_episode(&http, &token, &cfg, &episode).await;
                if done.is_err() && !cfg.keep_raw {
                    let _ = std::fs::remove_dir_all(crate::work_dir(vod_id));
                }
                done
            }
        };
        match result {
            Ok(path) => {
                ok += 1;
                failed_in_a_row = 0;
                progress::emit(GuiEvent::EpisodeEnd { ok: true, name: path.display().to_string(), err: String::new() });
            }
            Err(e) if e == progress::CANCELLED || progress::cancelled() => {
                progress::emit(GuiEvent::EpisodeEnd { ok: false, name: String::new(), err: progress::CANCELLED.to_string() });
                break;
            }
            Err(e) => {
                failed += 1;
                failed_in_a_row += 1;
                let left = total - (i + 1);
                let err = hidive_error(&e, signed_in);
                progress::emit(GuiEvent::EpisodeEnd { ok: false, name: String::new(), err });
                if failed_in_a_row >= MAX_FAILURES_IN_A_ROW && left > 0 {
                    stopped = Some(format!(
                        "{failed_in_a_row} episodes failed in a row, so {left} were not attempted. See vendyr.log for why."
                    ));
                    break;
                }
            }
        }
    }
    finish(ok, failed, stopped);
}

/// The one HIDIVE failure worth rewording: an episode the session may not play.
fn hidive_error(e: &str, signed_in: bool) -> String {
    if !e.contains("playerUrlCallback") {
        e.to_string()
    } else if signed_in {
        "this account cannot play that episode (subscription or region)".to_string()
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

async fn note_rotation(auth: &cr_auth::AuthClient) {
    if auth.persist_rotation().await.is_some() {
        progress::emit(GuiEvent::Status(
            "Crunchyroll rotated the cookie — new one saved automatically.".to_string(),
        ));
    }
}

/// Download Crunchyroll episodes in order, the way the Sylarys queue did.
pub async fn run_crunchyroll(auth: Arc<cr_auth::AuthClient>, cfg: Config, jobs: Vec<Queued>) {
    let _ = progress::take_notes();
    mux::set_ffmpeg_override(cfg.ffmpeg_path.as_deref());

    let out_dir = PathBuf::from(&cfg.output_dir);
    let ready = std::fs::create_dir_all(&out_dir)
        .map_err(|e| format!("cannot create output dir: {e}"))
        .and_then(|_| cr_drm::find_wvd(cfg.wvd.as_deref()));
    let wvd = match ready {
        Ok(w) => w,
        Err(e) => return finish(0, 0, Some(e)),
    };

    // The second language rides along as a dub: the pipeline already muxes
    // however many audio tracks it is handed.
    let mut audio = vec![normalize_locale(&cfg.audio_lang)];
    let second = normalize_locale(cfg.audio_lang2.trim());
    if !cfg.audio_lang2.trim().is_empty() && !second.eq_ignore_ascii_case(&audio[0]) {
        audio.push(second);
    }
    let cli = Cli::for_queue(audio, cfg.include_dubs);

    let total = jobs.len();
    let (mut ok, mut failed, mut failed_in_a_row) = (0usize, 0usize, 0usize);
    // failures worth one more try once the rest of the queue is through
    let mut retry_later: Vec<usize> = Vec::new();
    let mut stopped: Option<String> = None;

    runlog::line(&format!("run started: {total} Crunchyroll episode(s)"));

    for (i, job) in jobs.iter().enumerate() {
        if progress::cancelled() {
            break;
        }
        // Rest before the allowance runs out rather than after: once the
        // service starts refusing, every further request only prolongs it.
        if !rest_if_needed(&cfg).await {
            break;
        }
        start(i, total, &job.title);

        // A refusal is the service saying "not now", so the same episode is
        // tried again after a wait instead of being written off.
        let mut waits_used = 0usize;
        let outcome = loop {
            match crunchy::process_episode(&auth, &cfg, &wvd, &out_dir, &cli, &job.id).await {
                Ok(p) => break Ok(p),
                Err(e) if progress::cancelled() => break Err(e),
                Err(e) => match refusal_wait(&e, waits_used) {
                    Some(secs) => {
                        waits_used += 1;
                        let of = refusal_waits(&e).len();
                        runlog::line(&format!("  refused: {e} | waiting {secs}s, then retry {waits_used} of {of}"));
                        let waited = count_down(secs, |left| {
                            format!("{RETRY_NOTICE} {}:{:02} (retry {waits_used} of {of})", left / 60, left % 60)
                        })
                        .await;
                        if !waited {
                            break Err(e);
                        }
                    }
                    None => break Err(e),
                },
            }
        };

        match outcome {
            Ok(p) => {
                ok += 1;
                failed_in_a_row = 0;
                progress::emit(GuiEvent::EpisodeEnd { ok: true, name: p.display().to_string(), err: String::new() });
            }
            Err(_) if progress::cancelled() => {
                let _ = std::fs::remove_dir_all(crunchy::work_dir(&job.id));
                progress::emit(GuiEvent::EpisodeEnd { ok: false, name: String::new(), err: progress::CANCELLED.to_string() });
            }
            Err(e) => {
                failed += 1;
                failed_in_a_row += 1;
                let left = total - (i + 1);
                if http::is_refusal(&e) {
                    // every wait was used up and it is still saying no; the
                    // episodes after this one would only be refused as well
                    stopped = Some(format!(
                        "Crunchyroll kept refusing requests, so {left} episode(s) were not attempted. Try again later."
                    ));
                } else {
                    retry_later.push(i);
                    if failed_in_a_row >= MAX_FAILURES_IN_A_ROW && left > 0 {
                        stopped = Some(format!(
                            "{failed_in_a_row} episodes failed in a row, so {left} were not attempted. See vendyr.log for why."
                        ));
                    }
                }
                progress::emit(GuiEvent::EpisodeEnd { ok: false, name: String::new(), err: e });
            }
        }
        // if auth rotated the etp_rt cookie mid-run, persist the fresh one
        note_rotation(&auth).await;
        if stopped.is_some() {
            break;
        }
    }

    // One more try for whatever failed for its own reasons. Not after a stop:
    // if the queue was abandoned, the same thing would only happen again.
    if stopped.is_none() && !retry_later.is_empty() && !progress::cancelled() {
        runlog::line(&format!("retrying {} failed episode(s) once", retry_later.len()));
        for i in retry_later {
            if progress::cancelled() || !rest_if_needed(&cfg).await {
                break;
            }
            let job = &jobs[i];
            start(i, total, &format!("{} (second try)", job.title));
            match crunchy::process_episode(&auth, &cfg, &wvd, &out_dir, &cli, &job.id).await {
                Ok(p) => {
                    ok += 1;
                    failed -= 1;
                    progress::emit(GuiEvent::EpisodeEnd { ok: true, name: p.display().to_string(), err: String::new() });
                }
                Err(_) if progress::cancelled() => {
                    progress::emit(GuiEvent::EpisodeEnd { ok: false, name: String::new(), err: progress::CANCELLED.to_string() });
                }
                Err(e) => {
                    progress::emit(GuiEvent::EpisodeEnd { ok: false, name: String::new(), err: e });
                }
            }
            note_rotation(&auth).await;
        }
    }

    finish(ok, failed, stopped);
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
