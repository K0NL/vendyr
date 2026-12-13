//! Keeps the app inside Crunchyroll's allowance of playback requests.
//!
//! The service answers `HTTP 429` once too many playback requests have been
//! made. Two long queues were each refused on their 49th request, after 48
//! had gone through. Once refused, ten minutes of silence did not lift it,
//! and every retry in between was itself a request; a run started seventeen
//! minutes after the previous one had ended got a full fresh allowance.
//!
//! So the allowance is treated as a fixed number of requests that is
//! restored by a quiet spell, and the rule here is simple: count requests,
//! rest before the count runs out, and after a refusal say nothing at all
//! until the quiet spell has passed. This spends the allowance carefully. It
//! does not, and cannot, raise it.

use std::path::PathBuf;
use std::sync::Mutex;

use serde::{Deserialize, Serialize};

/// Requests allowed before a rest. A few short of the 48 observed, to leave
/// room for a retry and for requests made by anything else on the account.
pub const BUDGET: u32 = 44;

/// How long without a request before the allowance is taken to be restored.
/// Seventeen minutes was seen to be enough and ten was not.
pub const QUIET_SECS: u64 = 20 * 60;

/// How many playback requests have been made since the last quiet spell, and
/// when the latest one was (seconds since 1970).
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct Pacer {
    pub count: u32,
    pub last: u64,
}

impl Pacer {
    /// Whether enough time has passed for the allowance to be whole again. A
    /// clock that has gone backwards is treated the same way: an impossible
    /// timestamp must not turn into a rest that never ends.
    fn is_fresh(&self, now: u64) -> bool {
        self.last == 0 || now < self.last || now - self.last >= QUIET_SECS
    }

    /// Note a playback request made at `now`.
    pub fn record(&mut self, now: u64) {
        if self.is_fresh(now) {
            self.count = 0;
        }
        self.count = self.count.saturating_add(1);
        self.last = now;
    }

    /// Note that the service refused at `now`: the allowance is spent,
    /// whatever our own count says, and the quiet spell starts over.
    pub fn record_refusal(&mut self, now: u64) {
        self.count = self.count.max(BUDGET);
        self.last = now;
    }

    /// Seconds to rest before making `upcoming` more requests at `now`, or
    /// zero when there is room for them.
    pub fn rest_before(&self, now: u64, upcoming: u32) -> u64 {
        if self.is_fresh(now) || self.count.saturating_add(upcoming) <= BUDGET {
            0
        } else {
            (self.last + QUIET_SECS).saturating_sub(now)
        }
    }
}

static STATE: Mutex<Option<Pacer>> = Mutex::new(None);

fn state_path() -> PathBuf {
    crate::config::config_path().join("vendyr.pace.json")
}

fn now() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0)
}

/// Run `f` on the saved state, then save it again if `f` changed it. The
/// state lives in a file because the limit is on the service's side:
/// closing and reopening the app does nothing to it.
fn with_state<T>(f: impl FnOnce(&mut Pacer) -> T) -> T {
    let mut guard = STATE.lock().unwrap_or_else(|e| e.into_inner());
    let pacer = guard.get_or_insert_with(|| {
        std::fs::read_to_string(state_path())
            .ok()
            .and_then(|s| serde_json::from_str(&s).ok())
            .unwrap_or_default()
    });
    let before = *pacer;
    let out = f(pacer);
    if *pacer != before {
        if let Ok(json) = serde_json::to_string(pacer) {
            let _ = std::fs::write(state_path(), json);
        }
    }
    out
}

/// Call just before each playback request.
pub fn note_request() {
    with_state(|p| p.record(now()));
}

/// Call when a playback request comes back "too many requests".
pub fn note_refusal() {
    with_state(|p| p.record_refusal(now()));
}

/// Seconds to rest before an episode expected to make `upcoming` playback
/// requests, or zero.
pub fn rest_needed(upcoming: u32) -> u64 {
    with_state(|p| p.rest_before(now(), upcoming))
}

#[cfg(test)]
mod tests {
    use super::*;

    const T0: u64 = 1_800_000_000;

    /// A pacer that has made `n` requests, one a second, ending at `T0`.
    fn after(n: u32) -> Pacer {
        let mut p = Pacer::default();
        for i in 0..n {
            p.record(T0 - (n - 1 - i) as u64);
        }
        p
    }

    #[test]
    fn a_short_queue_is_never_slowed() {
        let p = after(10);
        assert_eq!(p.rest_before(T0 + 1, 3), 0);
    }

    #[test]
    fn it_rests_before_the_allowance_runs_out_not_after() {
        // 42 made, and the next episode needs 3: that would be 45, over 44
        let p = after(42);
        assert_eq!(p.rest_before(T0 + 60, 3), QUIET_SECS - 60);
        // but an episode needing only 2 still fits
        assert_eq!(p.rest_before(T0 + 60, 2), 0);
        assert!(BUDGET < 48, "the budget must stay under what the service allowed");
    }

    #[test]
    fn the_rest_ends_when_the_quiet_spell_does_and_the_count_starts_again() {
        let mut p = after(BUDGET);
        assert!(p.rest_before(T0 + QUIET_SECS - 1, 2) > 0);
        assert_eq!(p.rest_before(T0 + QUIET_SECS, 2), 0);
        p.record(T0 + QUIET_SECS);
        assert_eq!(p.count, 1, "a request after the quiet spell is the first of a new allowance");
    }

    #[test]
    fn requests_close_together_keep_counting_and_keep_the_spell_from_ending() {
        // one every nineteen minutes: never quiet long enough to start again
        let mut p = Pacer::default();
        for i in 0..5 {
            p.record(T0 + i * (QUIET_SECS - 60));
        }
        assert_eq!(p.count, 5);
    }

    #[test]
    fn a_refusal_spends_the_allowance_even_if_our_count_was_low() {
        // the app had made only 6, but something else used the rest
        let mut p = after(6);
        p.record_refusal(T0 + 10);
        assert_eq!(p.rest_before(T0 + 20, 1), QUIET_SECS - 10);
        // and asking again while refused starts the quiet spell over
        p.record_refusal(T0 + 600);
        assert_eq!(p.rest_before(T0 + 601, 1), QUIET_SECS - 1);
    }

    #[test]
    fn a_first_run_and_a_clock_set_backwards_are_both_treated_as_fresh() {
        assert_eq!(Pacer::default().rest_before(T0, 3), 0);
        let p = after(BUDGET);
        // the clock now reads earlier than our last request
        assert_eq!(p.rest_before(T0 - 5_000, 3), 0);
    }

    #[test]
    fn a_counted_request_reaches_the_disk() {
        // the file is what lets the count outlive the app being closed
        let path = state_path();
        let _ = std::fs::remove_file(&path);
        note_request();
        let saved: Pacer = serde_json::from_str(&std::fs::read_to_string(&path).expect("state file"))
            .expect("valid state");
        assert_eq!(saved.count, 1);
        assert!(saved.last > 1_700_000_000, "a real timestamp: {}", saved.last);
        // a fresh allowance has room, so nothing to wait for
        assert_eq!(rest_needed(3), 0);
        let _ = std::fs::remove_file(&path);
    }

    #[test]
    fn the_saved_form_round_trips_and_tolerates_missing_fields() {
        let p = after(7);
        let json = serde_json::to_string(&p).unwrap();
        assert_eq!(serde_json::from_str::<Pacer>(&json).unwrap(), p);
        assert_eq!(serde_json::from_str::<Pacer>("{}").unwrap(), Pacer::default());
    }
}
