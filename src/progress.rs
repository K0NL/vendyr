//! Global event bridge between the download pipeline and the Slint GUI.
//!
//! The pipeline calls [`emit`] from anywhere. In CLI mode no sink is attached,
//! so every emit is a silent no-op.

use std::sync::OnceLock;

use tokio::sync::mpsc;

#[derive(Debug)]
pub enum GuiEvent {
    /// Free-form status line for the window status bar.
    Status(String),
    /// Overall progress fraction (0.0..=1.0) for the progress bar.
    Progress(f32),
    /// Segment-level progress inside the track currently downloading.
    Segment { done: usize, total: usize },
    /// What the current episode is doing, and how far through it is (0.0..=1.0).
    Stage { label: String, fraction: f32 },
    /// An episode is about to be processed.
    EpisodeStart { index: usize, total: usize, title: String },
    /// An episode finished; `err` is set when `ok` is false.
    EpisodeEnd { ok: bool, name: String, err: String },
    /// Replace the queue rows, plus the short note shown beside them.
    QueueUpdate { labels: Vec<String>, note: String },
    /// All queued episodes finished.
    /// `stopped` says why, when the queue was abandoned before its end.
    AllDone { ok: usize, failed: usize, notes: Vec<(String, Vec<String>)>, stopped: Option<String> },
    /// Fatal error for the current action.
    Error(String),
    /// Cookie check succeeded.
    Connected(String),
}

static SINK: OnceLock<mpsc::UnboundedSender<GuiEvent>> = OnceLock::new();

/// Things worth repeating once the run is over, grouped by what happened and
/// listing the episodes it happened to. The status line is overwritten within
/// seconds, so a warning that matters has to be kept somewhere that outlives it.
static NOTES: std::sync::Mutex<Vec<(String, Vec<String>)>> = std::sync::Mutex::new(Vec::new());

/// Record that `what` happened to `episode`, for the closing summary.
pub fn note(what: &str, episode: &str) {
    if let Ok(mut notes) = NOTES.lock() {
        match notes.iter_mut().find(|(w, _)| w == what) {
            Some((_, eps)) => eps.push(episode.to_string()),
            None => notes.push((what.to_string(), vec![episode.to_string()])),
        }
    }
}

/// Hand over everything recorded so far and start again from empty.
pub fn take_notes() -> Vec<(String, Vec<String>)> {
    NOTES.lock().map(|mut n| std::mem::take(&mut *n)).unwrap_or_default()
}

static CANCEL: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);

/// Ask the running pipeline to stop at its next checkpoint (`on = false` re-arms it).
pub fn set_cancel(on: bool) {
    CANCEL.store(on, std::sync::atomic::Ordering::SeqCst);
}

pub fn cancelled() -> bool {
    CANCEL.load(std::sync::atomic::Ordering::SeqCst)
}

pub const CANCELLED: &str = "cancelled";

/// `Err(CANCELLED)` once a stop was requested; the pipeline calls this between stages.
pub fn check_cancel() -> Result<(), String> {
    if cancelled() {
        Err(CANCELLED.to_string())
    } else {
        Ok(())
    }
}

static BYTES: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);

/// Count bytes as they come down, for the speed shown while a queue runs.
pub fn add_bytes(n: u64) {
    BYTES.fetch_add(n, std::sync::atomic::Ordering::Relaxed);
}

/// Every byte downloaded since the program started.
pub fn bytes() -> u64 {
    BYTES.load(std::sync::atomic::Ordering::Relaxed)
}

/// Attach the GUI receiver. Only the first attach wins.
pub fn attach(tx: mpsc::UnboundedSender<GuiEvent>) {
    let _ = SINK.set(tx);
}

/// Fire-and-forget emit; silently dropped when no GUI is attached.
pub fn emit(e: GuiEvent) {
    if let Some(tx) = SINK.get() {
        let _ = tx.send(e);
    }
}

/// Where the episode in progress stands on its own 0..1 bar. Each stage of the
/// pipeline claims a stretch of that bar; work inside a stage moves along it.
struct StageState {
    start: f32,
    span: f32,
    /// The furthest point reported so far, so the bar never slides backwards.
    reached: f32,
    label: String,
}

impl StageState {
    const fn new() -> Self {
        StageState { start: 0.0, span: 0.0, reached: 0.0, label: String::new() }
    }

    fn reset(&mut self) {
        *self = StageState::new();
    }

    /// Enter a stage that runs from `start` to `end` of the episode.
    fn begin(&mut self, label: &str, start: f32, end: f32) -> f32 {
        self.start = start.clamp(0.0, 1.0);
        self.span = (end.clamp(0.0, 1.0) - self.start).max(0.0);
        self.label = label.to_string();
        self.reached = self.reached.max(self.start);
        self.reached
    }

    /// Move to `done` (0..1) of the current stage. `None` when that is too
    /// small a step to be worth redrawing for.
    fn advance(&mut self, done: f32) -> Option<f32> {
        let done = done.clamp(0.0, 1.0);
        let at = (self.start + self.span * done).max(self.reached);
        if at - self.reached < 0.002 && done < 1.0 {
            return None;
        }
        self.reached = at;
        Some(at)
    }
}

static STAGE: std::sync::Mutex<StageState> = std::sync::Mutex::new(StageState::new());

/// Start a new episode's bar from nothing.
pub fn begin_episode() {
    if let Ok(mut s) = STAGE.lock() {
        s.reset();
    }
}

/// Announce the stage now starting and the stretch of the episode it covers.
pub fn stage(label: &str, start: f32, end: f32) {
    let fraction = match STAGE.lock() {
        Ok(mut s) => s.begin(label, start, end),
        Err(_) => return,
    };
    emit(GuiEvent::Stage { label: label.to_string(), fraction });
}

/// Report how far through the current stage the work is, from 0 to 1.
pub fn stage_progress(done: f32) {
    let event = match STAGE.lock() {
        Ok(mut s) => s.advance(done).map(|fraction| GuiEvent::Stage { label: s.label.clone(), fraction }),
        Err(_) => return,
    };
    if let Some(e) = event {
        emit(e);
    }
}

#[cfg(test)]
mod stage_tests {
    use super::StageState;

    #[test]
    fn work_inside_a_stage_maps_onto_its_stretch_of_the_bar() {
        let mut s = StageState::new();
        assert_eq!(s.begin("video", 0.10, 0.60), 0.10);
        assert_eq!(s.advance(0.5), Some(0.35));
        assert_eq!(s.advance(1.0), Some(0.60));
    }

    #[test]
    fn the_bar_never_moves_backwards() {
        let mut s = StageState::new();
        s.begin("video", 0.0, 0.5);
        s.advance(1.0);
        // a stage that claims ground already covered starts from where we are
        assert_eq!(s.begin("audio", 0.3, 0.6), 0.5);
        assert_eq!(s.advance(0.1), None, "0.33 is behind 0.5, so nothing to draw");
        assert_eq!(s.advance(1.0), Some(0.6));
    }

    #[test]
    fn steps_too_small_to_see_are_skipped_but_the_end_is_always_reported() {
        let mut s = StageState::new();
        s.begin("video", 0.0, 1.0);
        assert_eq!(s.advance(0.001), None);
        assert_eq!(s.advance(0.01), Some(0.01));
        s.advance(0.9995);
        assert_eq!(s.advance(1.0), Some(1.0));
    }
}

#[cfg(test)]
mod note_tests {
    use super::{note, take_notes};

    #[test]
    fn notes_group_by_what_happened_and_drain_on_take() {
        let _ = take_notes();
        note("no ja-JP subtitles", "S01E01");
        note("no de-DE subtitles", "S01E01");
        note("no ja-JP subtitles", "S01E02");
        assert_eq!(
            take_notes(),
            vec![
                ("no ja-JP subtitles".to_string(), vec!["S01E01".to_string(), "S01E02".to_string()]),
                ("no de-DE subtitles".to_string(), vec!["S01E01".to_string()]),
            ]
        );
        assert!(take_notes().is_empty(), "taking must leave nothing behind");
    }
}
