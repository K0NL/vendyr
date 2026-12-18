//! The Torrents section of the window: search with the plugins, the files of
//! the torrent on show, the transfers, and the network they are held to.
//!
//! The engine itself lives in [`crate::torrents::Manager`], which starts it
//! when first needed and watches it once a second. Everything here that
//! waits on the network (a search, a magnet link's details, adding) runs on
//! a worker thread and hands its answer back to the UI thread.

use std::collections::HashSet;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use slint::{ComponentHandle, Model, ModelRc, SharedString, VecModel, Weak};

use crate::config::{self, Config};
use crate::gui::{AppWindow, TorrentFile, TorrentHit, TorrentRow};
use crate::torrents::{self, Finder, Manager, Net, Pick, Snapshot};
use crate::{links, native, runlog};

/// How long a passing message keeps the dock's line.
const MESSAGE_FOR: Duration = Duration::from_secs(8);

#[derive(Default)]
struct State {
    finder: Finder,
    hits: Vec<search::Hit>,
    pick: Option<Pick>,
    /// Stops the "read the details" step that is running.
    cancel: Option<Arc<AtomicBool>>,
    /// Torrents whose Remove button is asking what to do with the files.
    confirming: HashSet<usize>,
    message: Option<(String, Instant)>,
    /// Info hashes already seen finished; None until the first look, so the
    /// torrents that were finished at launch are not announced.
    finished: Option<HashSet<String>>,
    /// The network dropdown's values, in the order shown.
    net_values: Vec<String>,
    net_labels: Vec<String>,
    refreshed: Option<Instant>,
    plugins_checked: Option<Instant>,
}

pub struct View {
    pub manager: Arc<Manager>,
    state: Mutex<State>,
    /// The window is showing the Torrents section.
    active: AtomicBool,
    searching: AtomicU64,
    resolving: AtomicU64,
}

impl View {
    pub fn new() -> Arc<View> {
        Arc::new(View {
            manager: Manager::new(),
            state: Mutex::new(State::default()),
            active: AtomicBool::new(false),
            searching: AtomicU64::new(0),
            resolving: AtomicU64::new(0),
        })
    }

    fn state(&self) -> std::sync::MutexGuard<'_, State> {
        self.state.lock().unwrap_or_else(|e| e.into_inner())
    }

    pub fn is_active(&self) -> bool {
        self.active.load(Ordering::SeqCst)
    }

    fn say(&self, text: impl Into<String>) {
        self.state().message = Some((text.into(), Instant::now()));
    }

    /// The window is closing: stop the engine, which saves every torrent.
    pub fn shutdown(&self) {
        if let Some(c) = self.state().cancel.take() {
            c.store(true, Ordering::Relaxed);
        }
        self.manager.shutdown();
    }
}

fn on_ui(weak: &Weak<AppWindow>, f: impl FnOnce(AppWindow) + Send + 'static) {
    let _ = weak.upgrade_in_event_loop(f);
}

fn strings(items: impl IntoIterator<Item = String>) -> ModelRc<SharedString> {
    ModelRc::new(VecModel::from(items.into_iter().map(SharedString::from).collect::<Vec<_>>()))
}

// ---------------------------------------------------------------------------
// What is on show
// ---------------------------------------------------------------------------

fn show_options(ui: &AppWindow, cfg: &Config) {
    ui.set_t_folder(cfg.torrent_dir.as_str().into());
    ui.set_t_down_index(torrents::limit_index(cfg.torrent_down_kib) as i32);
    ui.set_t_up_index(torrents::limit_index(cfg.torrent_up_kib) as i32);
    ui.set_t_seed(cfg.torrent_seed);
    ui.set_t_forward(cfg.torrent_port_forward);
}

/// The switch for opening links, as Windows has it right now.
fn show_links(ui: &AppWindow) {
    let status = links::status();
    ui.set_t_links(status.ours);
    ui.set_t_links_note(if status.ours { status.note() } else { String::new() }.into());
    ui.set_t_links_other(status.ours && status.other_choice);
}

fn show_plugins(ui: &AppWindow, view: &View) {
    let st = view.state();
    ui.set_t_has_plugins(!st.finder.plugins.is_empty());
    ui.set_t_by_imdb(st.finder.plugin().is_some_and(|p| p.by_imdb));
    ui.set_t_plugins(strings(st.finder.plugins.iter().map(|p| p.name.clone())));
    ui.set_t_plugin_index(st.finder.plugin_index() as i32);
    ui.set_t_cats(strings(st.finder.categories().iter().map(|c| torrents::title_case(c))));
    ui.set_t_cat_index(st.finder.category_index() as i32);
    if !st.finder.broken.is_empty() && st.hits.is_empty() && !ui.get_t_searching() {
        ui.set_t_search_note(format!("Skipped a plugin: {}", st.finder.broken.join("; ")).into());
        ui.set_t_search_warn(true);
    }
}

/// The network dropdown: the adapters that are up, the saved choice even if
/// it is away, and "any network". `setting_up`: the saved choice is connected
/// (it can be and still be missing from the adapters offered).
fn net_choices(s: &Snapshot, setting: &str, setting_up: bool) -> (Vec<String>, Vec<String>, i32) {
    let setting = setting.trim();
    let (mut values, mut labels) = (Vec::new(), Vec::new());
    // with nothing chosen yet, no row is marked
    let mut index = -1;
    for a in &s.adapters {
        if setting.eq_ignore_ascii_case(&a.name) {
            index = values.len() as i32;
        }
        values.push(a.name.clone());
        labels.push(if a.vpn { format!("{} \u{00b7} VPN", a.name) } else { a.name.clone() });
    }
    if !setting.is_empty() && setting != "*" && index < 0 {
        // Not in the list: disconnected, or one the list leaves out.
        let up = setting_up || matches!(&s.net, Net::Running(Some(n)) if n.eq_ignore_ascii_case(setting));
        index = values.len() as i32;
        values.push(setting.to_string());
        labels.push(if up { setting.to_string() } else { format!("{setting} (not connected)") });
    }
    if setting == "*" {
        index = values.len() as i32;
    }
    values.push("*".to_string());
    labels.push("Any network (no VPN)".to_string());
    (values, labels, index)
}

fn pill(net: &Net) -> (String, bool) {
    match net {
        Net::Off => ("Torrents \u{00b7} not started".to_string(), false),
        Net::NeedsChoice => ("Torrents \u{00b7} choose a network".to_string(), false),
        Net::Starting(_) => ("Torrents \u{00b7} starting\u{2026}".to_string(), false),
        Net::Running(Some(n)) => (format!("Torrents \u{00b7} only {n}"), true),
        Net::Running(None) => ("Torrents \u{00b7} any network".to_string(), true),
        Net::Waiting(n) => (format!("Torrents \u{00b7} waiting for {n}"), false),
        Net::Failed(_) => ("Torrents \u{00b7} couldn\u{2019}t start".to_string(), false),
    }
}

fn row_of(t: &torrent::Status, confirming: bool) -> TorrentRow {
    let (state, trouble) = torrents::state_text(t);
    TorrentRow {
        id: t.id.0 as i32,
        name: t.name.as_str().into(),
        state: state.into(),
        detail: torrents::detail_text(t).into(),
        progress: if t.total > 0 { (t.done as f64 / t.total as f64) as f32 } else { 0.0 },
        paused: matches!(t.state, torrent::State::Paused),
        done: t.finished(),
        trouble,
        confirming,
    }
}

/// Is this torrent still fetching what was asked of it?
fn downloading(t: &torrent::Status) -> bool {
    !t.finished() && matches!(t.state, torrent::State::Downloading | torrent::State::Checking)
}

/// The transfers, the network line, the dock and the pill, from one look at
/// the engine.
fn refresh(ui: &AppWindow, view: &View) {
    let snap = view.manager.snapshot();
    let cfg = Config::load();
    let mut st = view.state();
    st.refreshed = Some(Instant::now());

    // ---- torrents that finished since the last look ----
    let done_now: HashSet<String> = snap.statuses.iter().filter(|t| t.finished()).map(|t| t.info_hash.clone()).collect();
    match st.finished.clone() {
        Some(before) => {
            let fresh: Vec<&torrent::Status> = snap.statuses.iter().filter(|t| t.finished() && !before.contains(&t.info_hash)).collect();
            if let Some(first) = fresh.first() {
                let text = if fresh.len() == 1 { format!("Finished: {}", first.name) } else { format!("{} torrents finished", fresh.len()) };
                runlog::line(&format!("torrent: {text}"));
                if cfg.notify_done && !native::window_in_front() {
                    native::notify("Torrent finished", &text);
                }
                st.message = Some((text, Instant::now()));
            }
            // a hash stays known while its torrent is listed, so removing a
            // torrent and adding it again announces it again
            st.finished = Some(done_now);
        }
        // nothing is known until the engine has been looked at once
        None if matches!(snap.net, Net::Running(_)) => st.finished = Some(done_now),
        None => {}
    }

    // ---- the rows, changed in place so the list keeps its place ----
    let listed: HashSet<usize> = snap.statuses.iter().map(|t| t.id.0).collect();
    st.confirming.retain(|id| listed.contains(id));
    let rows: Vec<TorrentRow> = snap.statuses.iter().map(|t| row_of(t, st.confirming.contains(&t.id.0))).collect();
    let model = ui.get_t_rows();
    let same = model.row_count() == rows.len() && rows.iter().enumerate().all(|(i, r)| model.row_data(i).is_some_and(|old| old.id == r.id));
    if same {
        for (i, r) in rows.into_iter().enumerate() {
            if model.row_data(i).as_ref() != Some(&r) {
                model.set_row_data(i, r);
            }
        }
    } else {
        ui.set_t_rows(ModelRc::new(VecModel::from(rows)));
    }

    let active: Vec<&torrent::Status> = snap.statuses.iter().filter(|t| downloading(t)).collect();
    ui.set_t_active(active.len() as i32);
    let (done, total) = active.iter().fold((0u64, 0u64), |(d, t), s| (d + s.done, t + s.total));
    ui.set_t_overall(if total > 0 { (done as f64 / total as f64) as f32 } else { 0.0 });
    let sharing = snap.statuses.iter().filter(|t| matches!(t.state, torrent::State::Seeding)).count();
    let (down, up) = snap.statuses.iter().fold((0u64, 0u64), |(d, u), s| (d + s.down_bps, u + s.up_bps));
    let mut parts: Vec<String> = Vec::new();
    if !active.is_empty() {
        parts.push(format!("{} downloading", active.len()));
        parts.push(format!("\u{2193} {}", torrents::speed(down)));
    }
    if sharing > 0 || up > 0 {
        parts.push(format!("\u{2191} {}", torrents::speed(up)));
    }
    if sharing > 0 {
        parts.push(format!("{sharing} sharing"));
    }
    ui.set_t_speed_text(parts.join(" \u{00b7} ").into());
    ui.set_t_transfers_note(
        match snap.statuses.len() {
            0 => String::new(),
            n => {
                let (d, t) = snap.statuses.iter().fold((0u64, 0u64), |(d, t), s| (d + s.done, t + s.total));
                format!("{n} torrent{} \u{00b7} {} of {}", if n == 1 { "" } else { "s" }, torrents::size(d), torrents::size(t))
            }
        }
        .into(),
    );

    // ---- the network ----
    let (line, warn) = torrents::net_line(&snap, &cfg.torrent_interface);
    // saved torrents that are not listed because nothing may run yet
    let held = snap.statuses.is_empty() && matches!(snap.net, Net::NeedsChoice | Net::Waiting(_) | Net::Failed(_)) && torrents::has_saved_torrents();
    ui.set_t_held_note(if held { line.as_str() } else { "" }.into());
    ui.set_t_net_line(line.as_str().into());
    ui.set_t_net_warn(warn);
    ui.set_t_net_ok(matches!(snap.net, Net::Running(Some(_))));
    let chosen = cfg.torrent_interface.trim();
    let listed_already = chosen.is_empty() || chosen == "*" || snap.adapters.iter().any(|a| a.name.eq_ignore_ascii_case(chosen));
    let chosen_up = !listed_already && torrent::net::find(chosen).is_some_and(|a| a.usable());
    let (values, labels, index) = net_choices(&snap, &cfg.torrent_interface, chosen_up);
    if labels != st.net_labels {
        ui.set_t_net_model(strings(labels.iter().cloned()));
        st.net_labels = labels;
    }
    st.net_values = values;
    if ui.get_t_net_index() != index {
        ui.set_t_net_index(index);
    }

    // ---- the dock's line and the pill ----
    if st.message.as_ref().is_some_and(|(_, at)| at.elapsed() > MESSAGE_FOR) {
        st.message = None;
    }
    let status = st.message.as_ref().map(|(m, _)| m.clone()).unwrap_or(line);
    ui.set_t_status(status.into());
    if view.is_active() {
        let (text, on) = pill(&snap.net);
        ui.set_auth_status(text.into());
        ui.set_signed_in(on);
    }
}

fn file_row(f: &torrent::FileEntry, on: bool) -> TorrentFile {
    TorrentFile { name: f.path.as_str().into(), size: torrents::size(f.len).into(), selected: on }
}

/// The pick's header and count, after it or a tick box changed.
fn show_pick_summary(ui: &AppWindow, pick: Option<&Pick>) {
    let Some(p) = pick else {
        ui.set_t_pick_name("".into());
        ui.set_t_pick_meta("".into());
        ui.set_t_pick_folder("".into());
        ui.set_t_chosen(0);
        ui.set_t_chosen_size("".into());
        return;
    };
    let chosen = p.on.iter().filter(|o| **o).count();
    let total = p.listing.files.len();
    let all: u64 = p.listing.files.iter().map(|f| f.len).sum();
    ui.set_t_pick_name(p.listing.name.as_str().into());
    ui.set_t_pick_meta(
        format!("{chosen} of {total} file{} chosen \u{00b7} {} of {}", if total == 1 { "" } else { "s" }, torrents::size(p.chosen_bytes()), torrents::size(all)).into(),
    );
    let target = torrents::target_folder(&torrents::download_dir(&Config::load()), &p.listing);
    ui.set_t_pick_folder(format!("Saves to {}", target.display()).into());
    ui.set_t_chosen(chosen as i32);
    ui.set_t_chosen_size(torrents::size(p.chosen_bytes()).into());
}

fn show_pick(ui: &AppWindow, view: &View) {
    let st = view.state();
    match &st.pick {
        Some(p) => {
            let rows: Vec<TorrentFile> = p.listing.files.iter().zip(&p.on).map(|(f, on)| file_row(f, *on)).collect();
            ui.set_t_files(ModelRc::new(VecModel::from(rows)));
            ui.set_t_files_note("Tick the files you want. Subtitle files that go with a chosen video come along.".into());
        }
        None => ui.set_t_files(ModelRc::default()),
    }
    show_pick_summary(ui, st.pick.as_ref());
}

// ---------------------------------------------------------------------------
// Search, and opening a torrent
// ---------------------------------------------------------------------------

/// The search box was used while the Torrents section is on show: words are
/// searched for with the chosen plugin, a link or a file is opened.
pub fn search(ui: &AppWindow, view: &Arc<View>, query: &str) {
    let query = query.trim().to_string();
    if query.is_empty() {
        return;
    }
    if torrents::looks_like_source(&query) {
        open(ui, view, query, String::new());
        return;
    }
    {
        let remembered = query.clone();
        config::update(move |c| c.last_search_torrents = remembered);
    }
    let (plugin, category) = {
        let st = view.state();
        (st.finder.plugin().cloned(), st.finder.category())
    };
    ui.set_t_tab(0);
    let Some(plugin) = plugin else {
        ui.set_t_search_note("No search plugins yet. Paste a magnet link or a .torrent instead, or add a plugin to the plugins folder.".into());
        ui.set_t_search_warn(true);
        return;
    };
    let ticket = view.searching.fetch_add(1, Ordering::SeqCst) + 1;
    view.state().hits.clear();
    ui.set_t_hits(ModelRc::default());
    ui.set_t_searching(true);
    ui.set_t_search_warn(false);
    ui.set_t_search_note(format!("Searching {}\u{2026}", plugin.name).into());

    let weak = ui.as_weak();
    let view = Arc::clone(view);
    std::thread::spawn(move || {
        // A search goes out the way the torrents do, so with no network
        // chosen it does not go out at all.
        let found = match view.manager.search_interface() {
            Ok(interface) => torrents::run_search(&plugin, &query, &category, interface.as_deref()),
            Err(net) => Err(net.refusal()),
        };
        on_ui(&weak, move |ui| {
            if view.searching.load(Ordering::SeqCst) != ticket {
                return;
            }
            ui.set_t_searching(false);
            match found {
                Ok(mut hits) => {
                    let all = hits.len();
                    hits.truncate(torrents::MAX_HITS);
                    let note = match all {
                        0 => format!("Nothing found for \u{201c}{query}\u{201d}."),
                        n if n > hits.len() => format!("{n} results, the {} with the most seeders shown", hits.len()),
                        n => format!("{n} result{}", if n == 1 { "" } else { "s" }),
                    };
                    let rows: Vec<TorrentHit> = hits
                        .iter()
                        .map(|h| TorrentHit {
                            name: h.name.as_str().into(),
                            info: torrents::hit_info(h).into(),
                            seeds: if h.seeds >= 0 { format!("{} seeding", h.seeds) } else { String::new() }.into(),
                            alive: h.seeds > 0,
                        })
                        .collect();
                    view.state().hits = hits;
                    ui.set_t_hits(ModelRc::new(VecModel::from(rows)));
                    ui.set_t_search_note(note.into());
                    ui.set_t_search_warn(false);
                }
                Err(e) => {
                    ui.set_t_search_note(format!("The search didn\u{2019}t work: {e}").into());
                    ui.set_t_search_warn(true);
                }
            }
        });
    });
}

/// Opens a torrent that came from outside the window: a link clicked in a
/// browser, a .torrent file opened from Explorer.
pub fn open_link(ui: &AppWindow, view: &Arc<View>, source: String) {
    runlog::line("torrent link opened from outside");
    ui.set_search_text(source.as_str().into());
    open(ui, view, source, String::new());
}

/// Reads a torrent's details and lists its files to choose from. `name`: what
/// to call it while the details are on their way.
fn open(ui: &AppWindow, view: &Arc<View>, source: String, name: String) {
    let ticket = view.resolving.fetch_add(1, Ordering::SeqCst) + 1;
    let cancel = Arc::new(AtomicBool::new(false));
    {
        let mut st = view.state();
        if let Some(old) = st.cancel.replace(cancel.clone()) {
            old.store(true, Ordering::Relaxed);
        }
        st.pick = None;
    }
    ui.set_t_tab(1);
    ui.set_t_files(ModelRc::default());
    ui.set_t_resolving(true);
    show_pick_summary(ui, None);
    ui.set_t_files_note(if name.is_empty() { String::new() } else { name }.into());

    let weak = ui.as_weak();
    let view = Arc::clone(view);
    std::thread::spawn(move || {
        let listing = view.manager.ensure().and_then(|engine| torrents::resolve(&engine, &source, &cancel));
        on_ui(&weak, move |ui| {
            if view.resolving.load(Ordering::SeqCst) != ticket {
                return;
            }
            view.state().cancel = None;
            ui.set_t_resolving(false);
            match listing {
                Ok(listing) => {
                    view.state().pick = Some(Pick::new(listing));
                    show_pick(&ui, &view);
                }
                Err(e) if e == "cancelled" => ui.set_t_files_note("".into()),
                Err(e) => {
                    ui.set_t_files_note(format!("Couldn\u{2019}t open it: {e}").into());
                    view.say(format!("Couldn\u{2019}t open the torrent: {e}"));
                }
            }
            refresh(&ui, &view);
        });
    });
}

/// Download pressed: add the chosen files of the torrent on show.
fn download(ui: &AppWindow, view: &Arc<View>) {
    let Some(pick) = view.state().pick.take() else { return };
    let files = pick.chosen();
    let target = torrents::target_folder(&torrents::download_dir(&Config::load()), &pick.listing);
    let put_back = |pick: Pick, why: String| {
        view.state().pick = Some(pick);
        view.say(why);
        refresh(ui, view);
    };
    if files.is_empty() {
        return put_back(pick, "Tick at least one file first.".to_string());
    }
    // A torrent already on the list is adding files to its own; only a new
    // one can meet a stranger's file.
    let known = view.manager.engine().is_some_and(|e| e.find(&pick.listing.info_hash).is_some());
    if !known {
        if let Some(file) = torrents::clash(&target, &pick.listing, &files) {
            return put_back(pick, format!("A different file named {file} is already in {}. Move it away first.", target.display()));
        }
    }
    ui.set_t_adding(true);
    let weak = ui.as_weak();
    let view = Arc::clone(view);
    std::thread::spawn(move || {
        let added = view.manager.ensure().and_then(|engine| torrents::add(&engine, &pick.listing, &files, &target));
        let name = pick.listing.name.clone();
        if added.is_err() {
            // still there to try again
            view.state().pick.get_or_insert(pick);
        }
        on_ui(&weak, move |ui| {
            ui.set_t_adding(false);
            match added {
                Ok(_) => {
                    runlog::line(&format!("torrent added: {name}"));
                    view.say(format!("Added: {name}"));
                    ui.set_t_tab(2);
                    ui.set_t_files_note("".into());
                }
                Err(e) => view.say(format!("Couldn\u{2019}t add it: {e}")),
            }
            show_pick(&ui, &view);
            refresh(&ui, &view);
        });
    });
}

/// Runs one engine call on a worker thread and says so if it fails.
fn with_engine(ui: &AppWindow, view: &Arc<View>, what: &'static str, f: impl FnOnce(&torrent::Engine) -> Result<(), String> + Send + 'static) {
    let Some(engine) = view.manager.engine() else {
        view.say(format!("Couldn\u{2019}t {what}: {}", view.manager.net().refusal()));
        refresh(ui, view);
        return;
    };
    let weak = ui.as_weak();
    let view = Arc::clone(view);
    std::thread::spawn(move || {
        let done = f(&engine);
        on_ui(&weak, move |ui| {
            if let Err(e) = done {
                view.say(format!("Couldn\u{2019}t {what}: {e}"));
            }
            refresh(&ui, &view);
        });
    });
}

// ---------------------------------------------------------------------------
// Wiring
// ---------------------------------------------------------------------------

/// Saves the torrent options the settings panel shows.
fn save_options(ui: &AppWindow, view: &Arc<View>) {
    let before = Config::load();
    let limit = |i: i32| torrents::LIMITS.get(i.max(0) as usize).map(|(v, _)| *v).unwrap_or(0);
    let (dir, down, up, seed, forward) =
        (ui.get_t_folder().trim().to_string(), limit(ui.get_t_down_index()), limit(ui.get_t_up_index()), ui.get_t_seed(), ui.get_t_forward());
    let cfg = config::update(move |c| {
        c.torrent_dir = dir;
        c.torrent_down_kib = down;
        c.torrent_up_kib = up;
        c.torrent_seed = seed;
        c.torrent_port_forward = forward;
    });
    view.manager.apply_live(&cfg);
    if cfg.torrent_port_forward != before.torrent_port_forward && view.manager.engine().is_some() {
        // listening moves to, or off, the forwarded port
        view.manager.restart();
    }
    let st = view.state();
    show_pick_summary(ui, st.pick.as_ref());
}

/// Fills in the Torrents section, hooks up its buttons, and starts the
/// engine if an earlier run left torrents to carry on with.
pub fn init(ui: &AppWindow, view: &Arc<View>) {
    let cfg = Config::load();
    ui.set_t_limit_model(strings(torrents::LIMITS.iter().map(|(_, l)| l.to_string())));
    show_options(ui, &cfg);
    // the folder may have moved since Windows was told where Vendyr is
    if cfg.torrent_links {
        links::keep_registered();
    }
    show_links(ui);
    view.state().finder.reload(&cfg.torrent_plugin);
    show_plugins(ui, view);
    show_pick(ui, view);
    refresh(ui, view);

    if torrents::has_saved_torrents() {
        view.manager.start();
    }

    let hook = |f: fn(&AppWindow, &Arc<View>)| {
        let (weak, view) = (ui.as_weak(), Arc::clone(view));
        move || {
            if let Some(ui) = weak.upgrade() {
                f(&ui, &view);
            }
        }
    };

    {
        let (weak, view) = (ui.as_weak(), Arc::clone(view));
        ui.on_t_plugin_changed(move |i| {
            let Some(ui) = weak.upgrade() else { return };
            let file = {
                let mut st = view.state();
                st.finder.choose_plugin(i.max(0) as usize);
                st.finder.plugin_file()
            };
            config::update(move |c| c.torrent_plugin = file);
            show_plugins(&ui, &view);
        });
    }
    {
        let (weak, view) = (ui.as_weak(), Arc::clone(view));
        ui.on_t_cat_changed(move |i| {
            let Some(ui) = weak.upgrade() else { return };
            view.state().finder.choose_category(i.max(0) as usize);
            show_plugins(&ui, &view);
        });
    }
    ui.on_t_open_plugins(hook(|ui, view| {
        let dir = torrents::plugins_dir();
        let _ = std::fs::create_dir_all(&dir);
        if let Err(e) = native::open_folder(&dir.to_string_lossy()) {
            view.say(e);
            refresh(ui, view);
        }
    }));
    {
        let (weak, view) = (ui.as_weak(), Arc::clone(view));
        ui.on_t_hit_clicked(move |i| {
            let Some(ui) = weak.upgrade() else { return };
            let hit = usize::try_from(i).ok().and_then(|i| view.state().hits.get(i).cloned());
            if let Some(hit) = hit {
                open(&ui, &view, hit.link, hit.name);
            }
        });
    }
    {
        let (weak, view) = (ui.as_weak(), Arc::clone(view));
        ui.on_t_file_toggled(move |i, on| {
            let Some(ui) = weak.upgrade() else { return };
            let mut st = view.state();
            let Some(pick) = st.pick.as_mut() else { return };
            let Some(slot) = usize::try_from(i).ok().and_then(|i| pick.on.get_mut(i)) else { return };
            *slot = on;
            let model = ui.get_t_files();
            if let Some(mut row) = model.row_data(i as usize) {
                row.selected = on;
                model.set_row_data(i as usize, row);
            }
            show_pick_summary(&ui, st.pick.as_ref());
        });
    }
    {
        let (weak, view) = (ui.as_weak(), Arc::clone(view));
        ui.on_t_select_all(move |on| {
            let Some(ui) = weak.upgrade() else { return };
            if let Some(pick) = view.state().pick.as_mut() {
                pick.on.iter_mut().for_each(|o| *o = on);
            }
            show_pick(&ui, &view);
        });
    }
    ui.on_t_cancel_resolve(hook(|ui, view| {
        if let Some(c) = view.state().cancel.take() {
            c.store(true, Ordering::Relaxed);
        }
        view.resolving.fetch_add(1, Ordering::SeqCst);
        ui.set_t_resolving(false);
        ui.set_t_files_note("".into());
    }));
    ui.on_t_download_clicked(hook(download));
    {
        let (weak, view) = (ui.as_weak(), Arc::clone(view));
        ui.on_t_pause(move |id| {
            let Some(ui) = weak.upgrade() else { return };
            with_engine(&ui, &view, "pause it", move |e| e.pause(torrent::Id(id as usize)).map_err(|e| format!("{e:#}")));
        });
    }
    {
        let (weak, view) = (ui.as_weak(), Arc::clone(view));
        ui.on_t_resume(move |id| {
            let Some(ui) = weak.upgrade() else { return };
            with_engine(&ui, &view, "resume it", move |e| e.resume(torrent::Id(id as usize)).map_err(|e| format!("{e:#}")));
        });
    }
    {
        let (weak, view) = (ui.as_weak(), Arc::clone(view));
        ui.on_t_remove_asked(move |id| {
            let Some(ui) = weak.upgrade() else { return };
            view.state().confirming.insert(id as usize);
            refresh(&ui, &view);
        });
    }
    {
        let (weak, view) = (ui.as_weak(), Arc::clone(view));
        ui.on_t_remove_cancel(move |id| {
            let Some(ui) = weak.upgrade() else { return };
            view.state().confirming.remove(&(id as usize));
            refresh(&ui, &view);
        });
    }
    {
        let (weak, view) = (ui.as_weak(), Arc::clone(view));
        ui.on_t_remove(move |id, delete_files| {
            let Some(ui) = weak.upgrade() else { return };
            view.state().confirming.remove(&(id as usize));
            with_engine(&ui, &view, "remove it", move |e| torrents::remove(e, torrent::Id(id as usize), delete_files));
        });
    }
    {
        let (weak, view) = (ui.as_weak(), Arc::clone(view));
        ui.on_t_open_folder(move |id| {
            let Some(ui) = weak.upgrade() else { return };
            let folder = view.manager.snapshot().statuses.iter().find(|t| t.id.0 == id as usize).map(|t| t.folder.clone());
            if let Some(folder) = folder {
                if let Err(e) = native::open_folder(&folder.to_string_lossy()) {
                    view.say(e);
                    refresh(&ui, &view);
                }
            }
        });
    }
    ui.on_t_open_dir(hook(|ui, view| {
        let dir = torrents::download_dir(&Config::load());
        let _ = std::fs::create_dir_all(&dir);
        if let Err(e) = native::open_folder(&dir.to_string_lossy()) {
            view.say(e);
            refresh(ui, view);
        }
    }));
    {
        let (weak, view) = (ui.as_weak(), Arc::clone(view));
        ui.on_t_net_changed(move |i| {
            let Some(ui) = weak.upgrade() else { return };
            let chosen = usize::try_from(i).ok().and_then(|i| view.state().net_values.get(i).cloned());
            let Some(chosen) = chosen.filter(|c| !c.is_empty()) else { return };
            if Config::load().torrent_interface.trim().eq_ignore_ascii_case(&chosen) {
                return;
            }
            runlog::line(&format!("torrent network: {}", if chosen == "*" { "any" } else { chosen.as_str() }));
            config::update(move |c| c.torrent_interface = chosen);
            // every connection moves to the new adapter, or stops
            view.manager.restart();
            refresh(&ui, &view);
        });
    }
    ui.on_t_options_changed(hook(save_options));
    ui.on_t_links_toggled(hook(|ui, view| {
        let on = ui.get_t_links();
        match links::set_registered(on) {
            Ok(()) => {
                config::update(move |c| c.torrent_links = on);
                runlog::line(if on { "magnet links: opened with Vendyr" } else { "magnet links: no longer opened with Vendyr" });
                view.say(if on { "Windows now opens magnet links with Vendyr." } else { "Vendyr no longer opens magnet links." });
            }
            Err(e) => view.say(format!("Couldn\u{2019}t change it: {e}")),
        }
        show_links(ui);
        refresh(ui, view);
    }));
    ui.on_t_open_default_apps(hook(|ui, view| {
        // Windows' own page for choosing what opens what
        if std::process::Command::new("explorer").arg("ms-settings:defaultapps").spawn().is_err() {
            view.say("Open Settings > Apps > Default apps, and choose Vendyr for magnet.");
            refresh(ui, view);
        }
    }));
    ui.on_t_browse_folder(hook(|ui, view| {
        if let Some(dir) = native::pick_folder("Where should torrents be saved?") {
            ui.set_t_folder(dir.into());
            save_options(ui, view);
        }
    }));
}

/// The Torrents section came on show.
pub fn enter(ui: &AppWindow, view: &Arc<View>) {
    view.active.store(true, Ordering::SeqCst);
    let cfg = Config::load();
    ui.set_search_text(cfg.last_search_torrents.as_str().into());
    ui.set_connecting(false);
    view.state().finder.reload(&cfg.torrent_plugin);
    show_plugins(ui, view);
    show_links(ui);
    refresh(ui, view);
}

/// Another source came on show.
pub fn leave(view: &View) {
    view.active.store(false, Ordering::SeqCst);
}

/// Called by the window's timer many times a second; does something about
/// once a second, or sooner when the engine has news.
pub fn tick(ui: &AppWindow, view: &Arc<View>) {
    let changed = view.manager.take_changed();
    let (stale, check_plugins) = {
        let st = view.state();
        (
            st.refreshed.is_none_or(|t| t.elapsed() >= Duration::from_secs(1)),
            st.plugins_checked.is_none_or(|t| t.elapsed() >= Duration::from_secs(2)),
        )
    };
    // off screen, only the engine's own news matters (a finished torrent)
    if changed || (stale && view.is_active()) {
        refresh(ui, view);
    }
    if view.is_active() && check_plugins {
        let reloaded = {
            let mut st = view.state();
            st.plugins_checked = Some(Instant::now());
            !ui.get_t_searching() && st.finder.reload_if_changed()
        };
        if reloaded {
            ui.set_t_search_note("".into());
            ui.set_t_search_warn(false);
            show_plugins(ui, view);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn adapter_names(s: &Snapshot, setting: &str) -> (Vec<String>, i32) {
        let (values, _, index) = net_choices(s, setting, false);
        (values, index)
    }

    #[test]
    fn with_nothing_chosen_no_network_is_marked_and_any_network_is_still_offered() {
        let (values, labels, index) = net_choices(&Snapshot::default(), "", false);
        assert_eq!(values, ["*"]);
        assert_eq!(labels, ["Any network (no VPN)"]);
        assert_eq!(index, -1, "nothing is marked until a network is chosen");
    }

    #[test]
    fn a_chosen_adapter_that_is_away_stays_in_the_list_marked_as_such() {
        let (values, labels, index) = net_choices(&Snapshot::default(), "ProtonVPN", false);
        assert_eq!(values, ["ProtonVPN", "*"]);
        assert_eq!(labels[0], "ProtonVPN (not connected)");
        assert_eq!(index, 0);
        let (_, labels, _) = net_choices(&Snapshot::default(), "ProtonVPN", true);
        assert_eq!(labels[0], "ProtonVPN", "connected, though not among the adapters offered");
        let (values, index) = adapter_names(&Snapshot::default(), "*");
        assert_eq!(values, ["*"]);
        assert_eq!(index, 0);
    }

    #[test]
    fn the_pill_only_lights_while_torrents_run() {
        assert!(!pill(&Net::Off).1);
        assert!(!pill(&Net::NeedsChoice).1);
        assert!(!pill(&Net::Waiting("ProtonVPN".into())).1);
        assert_eq!(pill(&Net::Running(Some("ProtonVPN".into()))), ("Torrents \u{00b7} only ProtonVPN".to_string(), true));
        assert!(pill(&Net::Running(None)).0.contains("any network"));
    }
}
