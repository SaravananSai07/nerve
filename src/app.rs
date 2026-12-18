use std::cell::Cell;
use std::collections::HashMap;
use std::path::PathBuf;
use std::time::{Duration, Instant};

use crossterm::event::{self, Event, KeyCode, KeyModifiers, MouseButton, MouseEvent, MouseEventKind};
use ratatui::buffer::Buffer;
use ratatui::DefaultTerminal;

use crate::config::{Config, Prefs};
use crate::detect::{codex, worker::DiscoveryWorker};
use crate::log_info;
use crate::notify::NotifyBook;
use crate::notify::{self, Alert, Click, Notifier};
use crate::paths::Paths;
use crate::platform::Bridge;
use crate::state::registry::SessionRegistry;
use crate::state::session::{DiscoverySnapshot, SessionState};
use crate::terminal::ShutdownFlag;
use crate::tui::dialog::Dialog;
use crate::tui::model::{self, Band, Group, Origin, Row, RowKey, Said, Status};
use crate::tui::theme::Theme;
use crate::tui::{Body, DetailView, Footer, Page, View};
use crate::util::sanitize::Sanitised;

mod dialog;
mod fleet;
mod selection;
mod sessions;
use sessions::WHEEL;
mod settings;
mod sync;

/// Lower bound on iteration time. Defends the loop against runaway poll-true
/// situations (closed stdin returning POLLHUP, etc.) without introducing
/// noticeable input lag for human typing (50 ms ≈ 20 Hz cap).
const MIN_LOOP_INTERVAL: Duration = Duration::from_millis(50);
/// A spinner frame, and how often the screen redraws while one shows.
const FRAME: Duration = Duration::from_millis(100);
/// Maximum interval between two clicks on the same session.
const DOUBLE_CLICK: Duration = Duration::from_millis(400);
/// How long a message stays on the bottom line.
const TOAST: Duration = Duration::from_millis(3500);
/// How long a row that arrived or was landed on stays lit, in two beats.
const FLASH: Duration = Duration::from_millis(2200);

/// Detect the host terminal, leaving nerve's own tab id where
/// notification clicks find it.
fn detect_bridge(paths: &Paths) -> Bridge {
    let file = paths.focus_file();
    Bridge::detect(move |id| {
        let _ = std::fs::write(file, id.to_string());
    })
}

/// A question on the bottom line, answered with `y`.
enum Confirm {
    Stop {
        key: RowKey,
        label: String,
    },
    /// Capturing a screen briefly switches tabs; `d` stops asking.
    Capture {
        key: RowKey,
    },
    /// Stop syncing a folder on this device.
    StopSync {
        name: String,
        path: String,
    },
    /// Drop a device from every device.
    Forget {
        device: String,
    },
}

/// What is on screen and where the cursor is: everything a fresh app
/// starts empty.
#[derive(Default)]
struct Ui {
    page: Page,
    /// The session under the cursor, by identity.
    cur: Option<RowKey>,
    /// Its panel is open.
    open: bool,
    /// The prompt being typed into the panel.
    compose: Option<crate::tui::editor::Editor>,
    /// A reply to or interrupt of one Codex session, while one is open.
    codex: Option<sessions::Codex>,
    codex_notice: Option<(&'static str, Instant)>,
    filter: Option<Origin>,
    expanded: bool,
    find: Option<String>,
    finding: bool,
    toast: Option<(String, Instant)>,
    confirm: Option<Confirm>,
    flash: Option<(RowKey, Instant)>,
    dialog: Option<Dialog>,
    settings_cursor: usize,
    settings_col: u8,
    sharing_edit: Option<(crate::sync::fleet::ShareAgent, crate::sync::fleet::Share)>,
    sharing_pending: Option<(String, Instant)>,
    /// The folder under the cursor on the Sync page.
    sync_cursor: usize,
    /// Lines the panel is scrolled up, and the session it is for.
    scroll: Cell<usize>,
    scroll_for: Option<RowKey>,
    /// The open conversation grew below while scrolled up.
    unread: bool,
    screen: Option<(RowKey, Vec<String>)>,
    /// An answer on its way: shown under the question until it resolves.
    sending: Option<(RowKey, String, Instant)>,
    /// A notification click waiting for its session to show up.
    landing: Option<(RowKey, Instant)>,
    /// Sessions asked of a device, until it reports them.
    starting: Vec<fleet::Starting>,
    /// The open session last told to the sync agent: (device, session).
    viewing: Option<(String, String)>,
    /// Each row's group last frame, to light up rows that start needing you.
    seen_bands: HashMap<RowKey, Band>,
    /// The screen's width at the last draw, to place mouse events.
    width: u16,
    /// The window title last set, so it is only written on change.
    title: String,
    /// The session drawn on each screen line last frame, for clicks.
    hits: Vec<Option<RowKey>>,
    /// Text being dragged over, or dragged over and waiting for `c`.
    selection: Option<selection::Selection>,
    /// The last plain left click's session and when, for a double click.
    last_click: Option<(RowKey, Instant)>,
    /// Until when the tmux mouse reminder may show.
    tmux_mouse_until: Option<Instant>,
}

/// Shown briefly when discovery finds mouse off in nerve's tmux.
const TMUX_MOUSE: &str = "tmux mouse off · Enable: tmux set mouse on";

/// Only the open conversation. Spinner frames and scrolling reuse wrapped lines.
struct Layout {
    fingerprint: u64,
    /// Width, theme, tools and session: what must hold to keep the reading place.
    frame: u64,
    lines: Vec<crate::tui::paint::Ln>,
    /// Each message's hash and lines to the end, to match a later layout.
    ids: Vec<u64>,
    tails: Vec<usize>,
}

/// Shown while scrolled up when the open conversation grew below.
const NEW_MESSAGES: &str = "New messages · End to follow";

/// How many lines the conversation grew below lines both layouts share,
/// and whether anything new came. Messages match by hash, so older ones
/// leaving the retained window above don't count. None if none match.
fn grew(old_ids: &[u64], old_tails: &[usize], ids: &[u64], tails: &[usize], scroll: usize) -> Option<(isize, bool)> {
    let first = *ids.first()?;
    // Where the new window starts in the old one: prefer an agreement that
    // runs to the old end (bar a message still being written), then the longest.
    let (d, mut m) = (0..old_ids.len())
        .filter(|&d| old_ids[d] == first)
        .map(|d| (d, old_ids[d..].iter().zip(ids).take_while(|(a, b)| a == b).count()))
        .max_by_key(|&(d, m)| (d + m + 1 >= old_ids.len(), m, std::cmp::Reverse(d)))?;
    // A tool finishing or an assistant streaming into the same item is
    // not a new message. Only count items beyond the old window.
    let fresh = ids.len() > old_ids.len() - d;
    // An edit *above* the reader (e.g. a folded tool becoming a failure)
    // must not move them. Prefer the last visible message if it survived.
    if let Some(i) = old_tails.iter().rposition(|&tail| tail > scroll) {
        if i >= d && i - d > m && ids.get(i - d) == Some(&old_ids[i]) {
            return Some((tails[i - d] as isize - old_tails[i] as isize, fresh));
        }
    }
    // A run of tools folds as one: start the changed part at its run.
    while m > 0
        && (tails.get(m).is_some_and(|t| *t == tails[m - 1])
            || old_tails.get(d + m).is_some_and(|t| *t == old_tails[d + m - 1]))
    {
        m -= 1;
    }
    // The old start had a blank line above it that a new first message lacks.
    let blank = usize::from(m == 0 && d > 0);
    let new = tails.get(m).copied().unwrap_or(0) + blank;
    Some((new as isize - old_tails.get(d + m).copied().unwrap_or(0) as isize, fresh))
}

pub(crate) struct App {
    layout: Option<Layout>,
    paths: Paths,
    shutdown: ShutdownFlag,
    config: Config,
    registry: SessionRegistry,
    /// Discovery runs on its own thread; the UI never blocks on `ps -eo`
    /// forks or slow JSONL reads.
    discovery: DiscoveryWorker,
    observed: codex::Snapshot,
    /// While the host terminal is in the background nerve skips drawing
    /// and the worker keeps the registry warm.
    focused: bool,
    claude_installed: bool,
    themes: Vec<Theme>,
    theme_index: usize,
    bridge: Bridge,
    prefs: Prefs,
    /// Shows this device's notifications when no sync agent does.
    notifier: Notifier,
    /// Who hears about what, when there is no sync agent to keep it.
    book: NotifyBook,
    /// This device's name.
    me: String,
    ui: Ui,
    /// Local transcripts read so far, so a session opens on the last
    /// one at once while discovery reads it again.
    transcripts: HashMap<PathBuf, Vec<Said>>,
    /// The transcript the open session wants.
    transcript_path: Option<PathBuf>,
    rows: Vec<Row>,
    groups: Vec<Group>,
    /// When the app started: the spinner turns by the clock.
    epoch: Instant,
    last_tick: Instant,
    last_stale_sweep: Instant,
    /// Set once the "discovery stopped" message has shown.
    discovery_warned: bool,
    /// Outcomes of slow external actions (`claude stop`, SIGTERM via a
    /// fresh `ps`), run off the UI thread.
    action_tx: std::sync::mpsc::Sender<String>,
    action_rx: std::sync::mpsc::Receiver<String>,
    should_quit: bool,
    /// Cross-device sync agent, once this device is connected.
    sync: Option<crate::sync::agent::AgentHandle>,
    /// The agent's view as of this tick.
    agent: crate::sync::agent::SyncView,
    /// A worker connecting this device, when one runs.
    conn: Option<std::sync::mpsc::Receiver<fleet::ConnEvent>>,
    remote: fleet::Remote,
}

impl App {
    pub(crate) fn new(paths: Paths, shutdown: ShutdownFlag) -> Self {
        let config = Config::load(&paths);
        let prefs = Prefs::load(&paths);
        let themes = Theme::catalog(Some(&paths.themes_dir()));
        let wanted = prefs.theme.clone().unwrap_or_else(|| config.appearance.theme.clone());
        let theme_index = themes.iter().position(|t| t.name.as_str() == wanted).unwrap_or(0);
        let bridge = detect_bridge(&paths);
        crate::updater::maybe_check_in_background(&paths, config.updates.check_on_launch);
        let update = crate::updater::pending_update(&paths, env!("CARGO_PKG_VERSION"));
        let first_message = [config.load_error.clone(), prefs.load_error.clone()]
            .into_iter()
            .flatten()
            .next()
            .or_else(|| update.map(|v| format!("nerve {v} is out. Run nerve update to get it.")));

        let sync = crate::sync::start_for_tui(&paths, config.notifications.sound);
        let me = sync.as_ref().map(|h| h.snapshot().me).unwrap_or_else(crate::util::hostname);

        let (action_tx, action_rx) = std::sync::mpsc::channel();
        let claude_roots = crate::detect::claude_roots();
        let claude_installed = claude_roots.iter().any(|r| r.exists());
        let discovery = crate::detect::worker::spawn(
            Duration::from_millis(config.general.refresh_interval_ms),
            Duration::from_millis(config.general.process_scan_interval_ms),
            claude_roots.iter().map(|r| r.join("sessions")).collect(),
            paths.statusline_dir(),
            paths.land_file(),
            shutdown.clone(),
            codex::Source::from_config(&config.codex),
        )
        .expect("discovery worker must start");

        Self {
            notifier: Notifier::new(config.notifications.sound),
            book: NotifyBook::load(paths.config_dir()),
            ui: Ui { toast: first_message.map(|m| (m, Instant::now() + Duration::from_secs(5))), ..Ui::default() },
            paths,
            shutdown,
            observed: Default::default(),
            config,
            layout: None,
            registry: SessionRegistry::new(),
            discovery,
            focused: true,
            claude_installed,
            themes,
            theme_index,
            bridge,
            prefs,
            me,
            transcripts: HashMap::new(),
            transcript_path: None,
            rows: Vec::new(),
            groups: Vec::new(),
            epoch: Instant::now(),
            last_tick: Instant::now(),
            last_stale_sweep: Instant::now(),
            discovery_warned: false,
            action_tx,
            action_rx,
            should_quit: false,
            sync,
            agent: Default::default(),
            conn: None,
            remote: Default::default(),
        }
    }

    fn theme(&self) -> &Theme {
        &self.themes[self.theme_index]
    }

    /// A message on the bottom line for a few seconds.
    fn say(&mut self, text: impl Into<String>) {
        self.ui.toast = Some((text.into(), Instant::now() + TOAST));
    }

    /// Run a slow external action on its own thread so a wedged CLI can't
    /// freeze the UI; its outcome comes back as a message.
    fn run_action(&mut self, pending: String, action: impl FnOnce() -> String + Send + 'static) {
        self.say(pending);
        let tx = self.action_tx.clone();
        let spawned = std::thread::Builder::new().name("nerve-action".into()).spawn(move || {
            let _ = tx.send(action());
        });
        if let Err(e) = spawned {
            self.say(format!("Could not start that: {e}"));
        }
    }

    /// Floor each loop iteration to `MIN_LOOP_INTERVAL` so a runaway
    /// poll-true (closed stdin returning `POLLHUP`, etc.) can't burn
    /// CPU at MHz rates.
    fn floor_iteration(&self, loop_start: Instant) {
        let elapsed = loop_start.elapsed();
        if elapsed < MIN_LOOP_INTERVAL {
            std::thread::sleep(MIN_LOOP_INTERVAL - elapsed);
        }
    }

    pub(crate) fn run(&mut self, terminal: &mut DefaultTerminal) -> std::io::Result<()> {
        crate::terminal::spawn_tty_watchdog();
        // Seed from the worker's first snapshot so the first frame isn't
        // blank; it usually arrives within 50–100 ms.
        if let Some(scan) = self.discovery.first_sessions(Duration::from_millis(500)) {
            self.take_scan(scan);
        }
        self.tick();

        while !self.should_quit && !self.shutdown.requested() && crate::terminal::tty_alive() {
            let loop_start = Instant::now();
            // Copy from the frame actually on screen, without storing it.
            let frame = if self.focused { Some(self.draw(terminal)?) } else { None };
            let buf = frame.as_ref().map(|f| f.buffer);
            let refresh = Duration::from_millis(self.config.general.refresh_interval_ms);
            let wait = match (self.focused, self.animating()) {
                (false, _) => Duration::from_millis(250),
                (true, true) => FRAME.min(refresh),
                (true, false) => refresh,
            };
            if event::poll(wait)? {
                // Drain bursts of keys, wheel steps and drags without
                // dropping intervening resize or focus events.
                let mut displayed = buf;
                loop {
                    let ev = event::read()?;
                    if matches!(ev, Event::Resize(..) | Event::FocusGained | Event::FocusLost) {
                        displayed = None;
                    }
                    self.handle_event(ev, displayed);
                    if !event::poll(Duration::ZERO)? {
                        break;
                    }
                }
                self.rebuild();
            }
            // Discovery is drained every pass, so a transcript shows the
            // moment it is read; the rest waits for the refresh tick.
            if self.last_tick.elapsed() >= refresh {
                self.tick();
            } else if self.drain() {
                self.rebuild();
            }
            self.discovery.want_codex(self.open_codex_here().map(|k| k.id.as_str()));
            self.share_viewing();
            self.floor_iteration(loop_start);
        }

        // Straight to the spool: a viewing TUI's agent dies with it before
        // it could pass the request on.
        if self.sync.is_some() && self.ui.viewing.is_some() {
            let (dir, id) = (crate::sync::fleet::sync_dir(&self.paths), crate::sync::protocol::new_id());
            let _ = crate::sync::ipc::put(&dir, &id, &crate::sync::agent::Request::Viewing(None));
        }
        let _ = std::fs::remove_file(self.paths.focus_file());
        if !crate::terminal::tty_alive() {
            log_info!("app: lost controlling tty; exiting cleanly");
        } else if self.shutdown.requested() {
            log_info!("app: shutdown signal received; exiting cleanly");
        }
        Ok(())
    }

    /// Something on screen moves: a working or starting session's
    /// spinner, or the panel waiting for its transcript.
    fn animating(&self) -> bool {
        // Codex's answer is polled each pass: keep passes short meanwhile.
        if self.ui.codex.as_ref().is_some_and(|c| c.waiting()) {
            return true;
        }
        if self.ui.page != Page::Sessions {
            return false;
        }
        let list = !self.ui.open || self.ui.width >= crate::tui::SPLIT_AT;
        let spinner = list
            && self
                .groups
                .iter()
                .flat_map(|g| &g.rows)
                .any(|&i| matches!(self.rows[i].status, Status::Working | Status::Starting));
        spinner
            || self.transcript_path.as_ref().is_some_and(|p| !self.transcripts.contains_key(p))
            || (self.ui.open
                && self.cur_row().is_some_and(|r| {
                    r.status == Status::Starting
                        || (r.key.origin == Origin::Codex
                            && r.is_local()
                            && r.status != Status::Offline
                            && self.observed.online
                            && self.observed.transcript(&r.key.id).is_none())
                }))
    }

    /// Background work for one quiet tick: discovery, the agent's view,
    /// outcomes of actions, expired messages.
    fn tick(&mut self) {
        self.last_tick = Instant::now();
        self.drain();
        if self.last_stale_sweep.elapsed() >= Duration::from_secs(5) {
            self.registry.remove_stale(60);
            self.last_stale_sweep = Instant::now();
            // Keep only the transcripts of sessions still here.
            let live: Vec<&PathBuf> = self.registry.sessions().filter_map(|s| s.jsonl_path.as_ref()).collect();
            self.transcripts.retain(|p, _| live.contains(&p));
        }
        if !self.discovery.is_alive() && !self.discovery_warned {
            self.say(format!("Session discovery stopped. See {}", self.paths.log_file().display()));
            self.discovery_warned = true;
        }
        if let Some(h) = &self.sync {
            self.agent = h.snapshot();
            if self.agent.share_codex != crate::sync::fleet::Share::Off
                && self.discovery.is_alive()
                && self.config.codex.socket.is_none()
                && self.config.codex.enabled
            {
                h.observe_codex(&self.observed, self.open_codex_here().map(|k| k.id.as_str()));
            }
        }
        self.follow_sharing();
        self.follow_connect();
        self.follow_start();
        let now = Instant::now();
        if self.ui.toast.as_ref().is_some_and(|(_, until)| now >= *until) {
            self.ui.toast = None;
        }
        if self.ui.tmux_mouse_until.is_some_and(|until| now >= until) {
            self.ui.tmux_mouse_until = None;
        }
        self.rebuild();
        self.follow_transcript();
    }

    /// New messages below the open panel's reading place, or the tmux
    /// mouse reminder, only over the plain Sessions list.
    fn notice(&self, now: Instant) -> Option<&'static str> {
        let ui = &self.ui;
        if let Some((text, until)) = ui.codex_notice {
            if ui.page == Page::Sessions && ui.open && now < until && ui.toast.is_none() {
                return Some(text);
            }
        }
        let calm = self.focused
            && ui.page == Page::Sessions
            && ui.dialog.is_none()
            && ui.confirm.is_none()
            && ui.compose.is_none()
            && ui.codex.is_none()
            && !ui.finding
            && ui.selection.is_none();
        if calm && ui.open && ui.unread && ui.scroll.get() > 0 && ui.screen.is_none() {
            return Some(if ui.width < 30 { "New messages" } else { NEW_MESSAGES });
        }
        let plain = calm && !ui.open && ui.toast.is_none() && ui.find.is_none();
        ui.tmux_mouse_until.filter(|until| plain && now < *until).map(|_| TMUX_MOUSE)
    }

    /// Take what discovery and finished actions sent; true if anything
    /// arrived. Channel reads only, so it runs every pass.
    fn drain(&mut self) -> bool {
        let drained = self.discovery.drain();
        let mut any = drained.sessions.is_some() || drained.transcript.is_some() || drained.land.is_some();
        if let Some(latest) = drained.codex {
            self.notify_codex(&latest);
            self.observed = latest;
            any = true;
        }
        if let Some(scan) = drained.sessions {
            self.take_scan(scan);
        }
        if let Some((path, entries)) = drained.transcript {
            self.transcripts.insert(path, model::conversation(&entries));
        }
        if let Some(land) = drained.land {
            self.land(&land);
        }
        if drained.tmux_mouse_off {
            self.ui.tmux_mouse_until = Some(Instant::now() + Duration::from_secs(6));
            any = true;
        }
        while let Ok(msg) = self.action_rx.try_recv() {
            self.say(msg);
            any = true;
        }
        any |= self.poll_codex();
        any
    }

    /// Peers never issue Codex notifications. Only this TUI can
    /// announce a verified transition, never initial discovery/reconnection.
    fn notify_codex(&self, next: &codex::Snapshot) {
        if !next.online || std::sync::Arc::ptr_eq(&next.threads, &self.observed.threads) {
            return;
        }
        for t in next.threads.iter() {
            let Some(alert) = self.codex_alert(t, next.epoch) else { continue };
            let click =
                Click { device: self.me.clone(), session: format!("codex:{}", t.id), focus: self.bridge.own_tab() };
            self.notifier.send(&format!("Codex · {}", alert.title(&self.me)), t.name.as_str(), &click);
        }
    }

    fn codex_alert(&self, t: &codex::Thread, epoch: u64) -> Option<Alert> {
        use codex::Activity;
        if self.observed.epoch != epoch {
            return None;
        }
        let prev = self.observed.threads.iter().find(|p| p.id == t.id)?;
        // Only an owner (epoch != 0) confirms a finish, possibly after an
        // earlier status lookup failed and already put the runtime in Idle.
        // A writer row, an empty epoch or a flag already seen never does.
        let confirmed = epoch != 0 && t.activity == Activity::Idle && t.completed && !prev.completed;
        if prev.activity == t.activity && !confirmed {
            return None;
        }
        let prefs = &self.notify_book().prefs;
        let open = self.open_codex_here().is_some_and(|k| k.id == t.id.as_str());
        match t.activity {
            Activity::Permission if prefs.attention_on(&self.me) => Some(Alert::Permission),
            Activity::Question if prefs.attention_on(&self.me) => Some(Alert::Question),
            Activity::Failed if prefs.attention_on(&self.me) => Some(Alert::Failed),
            Activity::Idle if confirmed && notify::tell_finished(&prefs.finished, &self.me, open) => {
                Some(Alert::Finished)
            }
            _ => None,
        }
    }

    /// Apply a discovery scan and show this device's notifications,
    /// unless a running sync agent does: it knows every device and must
    /// not double them. One still connecting, or retrying an unreachable
    /// relay, notifies nobody, so this device's own still show here.
    fn take_scan(&mut self, scan: Vec<DiscoverySnapshot>) {
        let pending = self.registry.apply(scan, &self.config.session_names);
        if self.sync.is_some() && self.agent.running {
            return;
        }
        let book = self.notify_book();
        let prefs = &book.prefs;
        for note in pending {
            let why = note.waiting_for.as_ref().map(Sanitised::as_str);
            let (alert, detail) = match note.state {
                SessionState::WaitingForInput if prefs.attention_on(&self.me) => {
                    (Alert::waiting(why), why.unwrap_or("Needs input").to_string())
                }
                SessionState::Error if prefs.attention_on(&self.me) => {
                    (Alert::Failed, why.unwrap_or("Stopped with an error").to_string())
                }
                SessionState::Idle
                    if notify::tell_finished(
                        book.finished_to(&note.id),
                        &self.me,
                        self.open_here()
                            .is_some_and(|k| k.origin == Origin::Claude && k.device.is_none() && k.id == note.id),
                    ) =>
                {
                    (Alert::Finished, note.name.to_string())
                }
                _ => continue,
            };
            let click = Click { device: self.me.clone(), session: note.id, focus: self.bridge.own_tab() };
            self.notifier.send(&alert.title(&self.me), &format!("{}: {detail}", note.project), &click);
        }
    }

    /// The session open in nerve while its terminal has focus. Its finished
    /// turns don't notify this device: you are reading it.
    fn open_here(&self) -> Option<&RowKey> {
        self.ui.cur.as_ref().filter(|_| self.focused && self.ui.open && self.ui.page == Page::Sessions)
    }

    /// `open_here` when it is a Codex thread on this device. A peer's
    /// preview may share its id, but is never this device's thread.
    fn open_codex_here(&self) -> Option<&RowKey> {
        self.open_here().filter(|k| k.origin == Origin::Codex && k.device.is_none())
    }

    /// Tell the sync agent what `open_here` became, on change only. It may
    /// be another process (`nerve sync agent`), so the agent notifies.
    fn share_viewing(&mut self) {
        let now = self
            .open_here()
            .filter(|k| k.origin == Origin::Claude)
            .map(|k| (k.device.clone().unwrap_or_else(|| self.me.clone()), k.id.clone()));
        if now == self.ui.viewing {
            return;
        }
        if let Some(h) = &self.sync {
            h.request(crate::sync::agent::Request::Viewing(now.clone()));
        }
        self.ui.viewing = now;
    }

    /// Rebuild the rows from discovery and the agent's view, keep the
    /// cursor on its session, and follow the open session's transcript.
    fn rebuild(&mut self) {
        let mut rows: Vec<Row> = {
            let facts = self.local_facts();
            self.registry.sessions().map(|s| model::local_row(s, facts.as_ref())).collect()
        };
        let now = crate::util::now_secs();
        rows.extend(self.observed.threads.iter().map(|t| model::codex_row(t, self.observed.online, now)));
        // Don't let a vanished owner turn ongoing typing into shortcuts
        // on the next row. Keep only the editor's row, visibly offline,
        // until the user copies or dismisses the draft.
        if let Some(c) = self.ui.codex.as_ref().filter(|_| self.ui.compose.is_some()) {
            if !rows.iter().any(|r| &r.key == c.key()) {
                if let Some(mut r) = self.row(c.key()).cloned() {
                    r.status = Status::Offline;
                    rows.push(r);
                }
            }
        }
        rows.extend(self.peer_rows());
        rows.extend(self.start_rows());
        rows.extend(self.approval_rows());
        // Light up a row the moment it starts needing you.
        let first = self.ui.seen_bands.is_empty();
        for r in &rows {
            let band = r.status.band();
            let before = self.ui.seen_bands.insert(r.key.clone(), band);
            if !first && band == Band::Need && before.is_some_and(|b| b != Band::Need) {
                self.ui.flash = Some((r.key.clone(), Instant::now()));
            }
        }
        self.ui.seen_bands.retain(|k, _| rows.iter().any(|r| r.key == *k));
        // An answer resolves once the question is gone.
        if let Some((key, _, at)) = &self.ui.sending {
            let still_asking = rows.iter().any(|r| r.key == *key && r.ask.is_some());
            if (!still_asking && at.elapsed() > Duration::from_secs(2)) || at.elapsed() > Duration::from_secs(20) {
                self.ui.sending = None;
            }
        }
        // A downgrade keeps the same session identity, but must not keep
        // controls or cached full text from the earlier sharing level.
        if self.cur_row().is_some_and(|r| {
            !r.preview
                && !r.is_local()
                && r.key.origin == Origin::Claude
                && rows.iter().any(|next| next.key == r.key && next.preview)
        }) {
            self.ui.scroll_for = None;
            self.layout = None;
            self.ui.screen = None;
            self.ui.selection = None;
            if self.ui.compose.take().is_some() {
                self.say("Now read-only. Prompt closed without sending.");
            }
            if matches!(self.ui.dialog, Some(Dialog::Notify { .. } | Dialog::Handoff { .. })) {
                self.ui.dialog = None;
            }
        }
        if let Some(Confirm::Stop { key, .. }) = &self.ui.confirm {
            if !rows.iter().any(|r| &r.key == key && !r.preview) {
                self.ui.confirm = None;
            }
        }
        self.rows = rows;
        if let Some((key, at)) = self.ui.landing.take() {
            if let Some(r) = self.rows.iter().find(|r| {
                r.key == key
                    || (r.status == Status::Request
                        && key.origin == Origin::Claude
                        && key.device == r.key.device
                        && key.id == r.key.id)
            }) {
                let key = r.key.clone();
                self.ui.open = r.status != Status::Request;
                self.ui.cur = Some(key.clone());
                self.ui.flash = Some((key, Instant::now()));
            } else if at.elapsed() < Duration::from_secs(10) {
                self.ui.landing = Some((key, at));
            }
        }
        self.groups = model::arrange(&self.rows, self.prefs.grouping, self.ui.filter, self.ui.find.as_deref());
        let mut visible = self.groups.iter().flat_map(|g| &g.rows).map(|&i| &self.rows[i].key);
        if !visible.clone().any(|k| Some(k) == self.ui.cur.as_ref()) {
            self.ui.cur = visible.next().cloned();
            self.ui.compose = None;
        }
        // A Codex box never follows the cursor to another session.
        if self.ui.codex.as_ref().is_some_and(|c| Some(c.key()) != self.ui.cur.as_ref()) {
            self.ui.compose = None;
            self.drop_codex();
        }
        let want = match (&self.ui.cur, self.ui.open && self.ui.page == Page::Sessions) {
            (Some(k), true) if k.origin == Origin::Claude && k.device.is_none() => {
                self.registry.get(&k.id).and_then(|s| s.jsonl_path.clone())
            }
            _ => None,
        };
        if want != self.transcript_path {
            self.discovery.want_transcript(want.clone());
            self.transcript_path = want;
        }
        // Another session starts at its newest lines.
        if self.ui.scroll_for != self.ui.cur {
            self.ui.codex_notice = None;
            self.layout = None;
            self.ui.screen = None;
            self.ui.scroll.set(0);
            self.ui.unread = false;
            self.ui.expanded = false;
            self.ui.scroll_for = self.ui.cur.clone();
        }
    }

    /// Row keys in screen order, after the find filter.
    fn order(&self) -> Vec<RowKey> {
        self.groups.iter().flat_map(|g| &g.rows).map(|&i| self.rows[i].key.clone()).collect()
    }

    fn row(&self, key: &RowKey) -> Option<&Row> {
        self.rows.iter().find(|r| r.key == *key)
    }

    fn cur_row(&self) -> Option<&Row> {
        self.ui.cur.as_ref().and_then(|k| self.row(k))
    }

    /// A notification click: `<device>/<session>`.
    fn land(&mut self, land: &str) {
        let Some((device, id)) = land.split_once('/') else { return };
        let (origin, id) = match id.strip_prefix("codex:") {
            Some(tid) if device == self.me => (Origin::Codex, tid),
            _ => (Origin::Claude, id),
        };
        let key = RowKey {
            origin,
            device: (device != self.me).then(|| device.to_string()),
            id: Sanitised::new(id).into_string(),
        };
        self.ui.filter = None;
        self.ui.compose = None;
        self.drop_codex();
        self.ui.sharing_edit = None;
        self.ui.page = Page::Sessions;
        self.ui.dialog = None;
        self.ui.confirm = None;
        self.ui.find = None;
        self.ui.finding = false;
        self.ui.selection = None;
        self.ui.last_click = None;
        self.ui.landing = Some((key, Instant::now()));
    }
}

impl App {
    /// `buf` is the last displayed frame, borrowed only while handling input.
    pub(super) fn handle_event(&mut self, ev: Event, buf: Option<&Buffer>) {
        if !matches!(&ev, Event::Mouse(m) if matches!(m.kind, MouseEventKind::Down(MouseButton::Left) | MouseEventKind::Up(MouseButton::Left) | MouseEventKind::Moved))
        {
            self.ui.last_click = None;
        }
        match ev {
            Event::Key(k)
                if k.code == KeyCode::Char('c')
                    && k.modifiers.is_empty()
                    && self.ui.selection.as_ref().is_some_and(selection::Selection::moved) =>
            {
                if let (Some(s), Some(frame)) = (self.ui.selection.take(), buf) {
                    self.copy_text(s.text(frame), "Selection");
                }
            }
            Event::Key(k) => self.handle_key(k.code, k.modifiers),
            Event::Paste(text) => {
                self.ui.selection = None;
                self.paste(&text);
            }
            Event::Mouse(m) => self.mouse(m, buf),
            Event::FocusGained | Event::FocusLost => {
                self.ui.selection = None;
                self.focused = ev == Event::FocusGained;
                if self.focused && !self.bridge.is_active() {
                    self.bridge = detect_bridge(&self.paths);
                }
            }
            Event::Resize(..) => self.ui.selection = None,
        }
    }

    /// The wheel scrolls the transcript under the pointer, and moves
    /// through lists everywhere else, as arrows would. On the Sessions
    /// page a left drag selects text and a left click (on release, without
    /// moving) selects the session. A second click opens its panel.
    fn mouse(&mut self, m: MouseEvent, buf: Option<&Buffer>) {
        let free = self.ui.dialog.is_none()
            && self.ui.confirm.is_none()
            && self.ui.compose.is_none()
            && self.ui.codex.is_none()
            && !self.ui.finding;
        let sessions = free && self.ui.page == Page::Sessions;
        let up = match m.kind {
            MouseEventKind::ScrollUp => true,
            MouseEventKind::ScrollDown => false,
            MouseEventKind::Down(MouseButton::Left) => {
                let open = self.ui.open && self.cur_row().is_some();
                self.ui.selection = buf.filter(|_| sessions).and_then(|b| {
                    let key = crate::tui::sessions::hit(&self.ui.hits, open, b.area.width, m.column, m.row).cloned();
                    selection::Selection::new(b.area, m.column, m.row, open, key)
                });
                return;
            }
            MouseEventKind::Drag(MouseButton::Left) => {
                if let Some(s) = &mut self.ui.selection {
                    // Even dragging back to the initial cell is not a click.
                    s.pressed = None;
                    s.to(m.column, m.row);
                }
                return;
            }
            MouseEventKind::Up(MouseButton::Left) => {
                let last = self.ui.last_click.take();
                let Some(mut s) = self.ui.selection.take() else { return };
                s.to(m.column, m.row);
                if s.moved() {
                    self.ui.selection = Some(s);
                    return;
                }
                let Some(key) = s.pressed.filter(|_| sessions) else { return };
                let Some(row) = self.row(&key) else { return };
                let request = row.status == Status::Request;
                let now = Instant::now();
                let double = last.is_some_and(|(k, at)| k == key && now.duration_since(at) < DOUBLE_CLICK);
                // A device's request is reviewed, never opened or approved by a click.
                if !request {
                    if double {
                        self.ui.open = true;
                    } else {
                        self.ui.last_click = Some((key.clone(), now));
                    }
                }
                self.select_row(key);
                return;
            }
            MouseEventKind::Down(_) => {
                self.ui.selection = None;
                return;
            }
            _ => return,
        };
        self.ui.selection = None;
        if sessions && self.ui.open && crate::tui::sessions::over_panel(self.ui.width, m.column) {
            self.scroll_by(if up { WHEEL as isize } else { -(WHEEL as isize) });
        } else if self.ui.codex.is_none() {
            self.handle_key(if up { KeyCode::Up } else { KeyCode::Down }, KeyModifiers::NONE);
        }
    }

    pub(super) fn handle_key(&mut self, code: KeyCode, modifiers: KeyModifiers) {
        // Ctrl+C always quits, whatever is open. Both cases, so Caps Lock
        // or Shift can't defeat it.
        if matches!(code, KeyCode::Char('c' | 'C')) && modifiers.contains(KeyModifiers::CONTROL) {
            self.should_quit = true;
            return;
        }
        if self.ui.selection.take().is_some() && code == KeyCode::Esc {
            return;
        }
        if let Some(c) = self.ui.confirm.take() {
            self.confirm_key(c, code);
            return;
        }
        if self.ui.dialog.is_some() {
            self.dialog_key(code, modifiers);
            return;
        }
        if self.ui.finding {
            self.find_key(code);
            return;
        }
        if self.ui.compose.is_some() || self.ui.codex.is_some() {
            self.compose_key(code, modifiers);
            return;
        }
        match code {
            KeyCode::Tab | KeyCode::BackTab => {
                let i = Page::ALL.iter().position(|p| *p == self.ui.page).unwrap_or(0);
                let n = Page::ALL.len();
                self.ui.sharing_edit = None;
                self.ui.page = Page::ALL[if code == KeyCode::Tab { (i + 1) % n } else { (i + n - 1) % n }];
                return;
            }
            KeyCode::Char('?') => {
                self.ui.dialog = Some(Dialog::Keys);
                return;
            }
            KeyCode::Char('q') => {
                self.should_quit = true;
                return;
            }
            _ => {}
        }
        match self.ui.page {
            Page::Sessions => self.sessions_key(code),
            Page::Sync => self.sync_key(code),
            Page::Settings => self.settings_key(code),
        }
    }

    fn current_transcript(&self) -> Option<&[Said]> {
        let r = self.cur_row()?;
        if r.preview || matches!(r.status, Status::Starting | Status::NotStarted) {
            return Some(&r.tail);
        }
        if r.key.origin == Origin::Codex {
            let chat = self.observed.transcript(&r.key.id);
            return if self.observed.online { chat } else { Some(chat.unwrap_or_default()) };
        }
        if !r.is_local() {
            return Some(self.remote_transcript(&r.key).unwrap_or(&r.tail));
        }
        match &self.transcript_path {
            Some(p) => self.transcripts.get(p).map(Vec::as_slice),
            None => Some(&[]),
        }
    }

    fn prepare_layout(&mut self) {
        use std::hash::{DefaultHasher, Hash, Hasher};
        let Some(said) = self.open_here().and_then(|_| self.current_transcript()) else {
            // While away on another page or waiting for the same history
            // to reload, retain only the existing, scrolled panel. Switching
            // sessions clears it in rebuild, closing it releases it here.
            if !self.ui.open || self.ui.scroll.get() == 0 {
                self.layout = None;
                self.ui.unread = false;
            }
            return;
        };
        let width = crate::tui::sessions::panel_width(self.ui.width);
        let mut hash = DefaultHasher::new();
        (width, self.theme_index, self.ui.expanded, &self.ui.cur).hash(&mut hash);
        let frame = hash.finish();
        said.hash(&mut hash);
        let fingerprint = hash.finish();
        if self.layout.as_ref().is_none_or(|l| l.fingerprint != fingerprint) {
            let ink = crate::tui::paint::Ink::new(self.theme());
            let (lines, tails) = crate::tui::detail::transcript_tails(said, &ink, width, self.ui.expanded);
            let ids: Vec<u64> = said
                .iter()
                .map(|s| {
                    let mut h = DefaultHasher::new();
                    s.hash(&mut h);
                    h.finish()
                })
                .collect();
            // Scrolled up: keep the lines being read where they are.
            let s = self.ui.scroll.get();
            let old = self.layout.take().filter(|l| l.frame == frame && s > 0 && self.ui.screen.is_none());
            if let Some((by, fresh)) = old.and_then(|o| grew(&o.ids, &o.tails, &ids, &tails, s)) {
                self.ui.scroll.set(s.saturating_add_signed(by).max(1));
                self.ui.unread |= fresh;
            }
            self.layout = Some(Layout { fingerprint, frame, lines, ids, tails });
        }
        if self.ui.scroll.get() == 0 {
            self.ui.unread = false;
        }
    }

    /// Draw a frame. Until nerve has found its own Ghostty tab, the window
    /// title is the probe's marker.
    pub(super) fn draw<'a>(
        &mut self,
        terminal: &'a mut DefaultTerminal,
    ) -> std::io::Result<ratatui::CompletedFrame<'a>> {
        self.ui.width = terminal.size()?.width;
        self.prepare_layout();
        let need = self.rows.iter().filter(|r| r.status.band() == Band::Need).count();
        let title = match self.bridge.probe_title() {
            Some(marker) => marker.to_string(),
            None if need > 0 => format!("({need}) nerve"),
            None => "nerve".to_string(),
        };
        if title != self.ui.title {
            crossterm::execute!(std::io::stdout(), crossterm::terminal::SetTitle(&title))?;
            if self.bridge.probe_title().is_some() {
                self.bridge.title_shown();
            }
            self.ui.title = title;
        }
        let body = self.body();
        let footer = self.footer(&body);
        let now = Instant::now();
        let flash = self
            .ui
            .flash
            .as_ref()
            .filter(|(_, at)| now.duration_since(*at) < FLASH)
            .map(|(k, at)| (k, now.duration_since(*at) > FLASH / 2));
        let screen =
            self.ui.screen.as_ref().filter(|(k, _)| Some(k) == self.ui.cur.as_ref()).map(|(_, l)| l.as_slice());
        let sending =
            self.ui.sending.as_ref().filter(|(k, ..)| Some(k) == self.ui.cur.as_ref()).map(|(_, s, _)| s.as_str());
        let view = View {
            theme: self.theme(),
            page: self.ui.page,
            me: &self.me,
            others_online: self.others_online(),
            rows: &self.rows,
            groups: &self.groups,
            grouping: self.prefs.grouping,
            filter: self.ui.filter,
            codex_online: (!self.observed.threads.is_empty()
                || (self.config.codex.enabled && self.config.codex.socket.is_some()))
            .then_some(self.observed.online)
            .or_else(|| self.rows.iter().any(|r| r.key.origin == model::Origin::Codex).then_some(true)),
            cur: self.ui.cur.as_ref(),
            open: self.ui.open,
            find: self.ui.find.as_deref(),
            flash,
            spin: (self.epoch.elapsed().as_millis() / FRAME.as_millis()) as usize,
            detail: DetailView {
                transcript: self.layout.as_ref().map(|l| l.lines.as_slice()),
                scroll: &self.ui.scroll,
                screen,
                compose: self.ui.compose.as_ref(),
                sending,
                can_compose: self.can_compose(),
                codex_hint: self.codex_hint(),
            },
            body,
            footer,
            dialog: self.ui.dialog.as_ref(),
            notice: self.notice(now),
        };
        let selection = self.ui.selection.as_ref();
        let mut hits = Vec::new();
        let frame = terminal.draw(|frame| {
            hits = crate::tui::draw(frame, &view);
            if let Some(s) = selection {
                s.highlight(frame.buffer_mut());
            }
        })?;
        self.ui.hits = hits;
        Ok(frame)
    }

    /// The page being shown, built from the app's state.
    pub(super) fn body(&self) -> Body<'_> {
        match self.ui.page {
            Page::Sessions => Body::Sessions,
            Page::Sync => Body::Sync(self.sync_page()),
            Page::Settings => Body::Settings(self.settings_view()),
        }
    }

    pub(super) fn footer(&self, body: &Body) -> Footer {
        if let Some(c) = &self.ui.confirm {
            return match c {
                Confirm::Stop { label, .. } => Footer::Confirm {
                    text: format!("Stop {label}?"),
                    hints: vec![("y", "Stop".into()), ("Any other key", "Cancel".into())],
                },
                Confirm::Capture { .. } => Footer::Confirm {
                    text: "Capturing switches to its tab for a moment.".into(),
                    hints: vec![
                        ("y", "Capture".into()),
                        ("d", "Don't ask again".into()),
                        ("Any other key", "Cancel".into()),
                    ],
                },
                Confirm::StopSync { path, .. } => Footer::Confirm {
                    text: format!("Stop syncing {path}?"),
                    hints: vec![("y", "Stop syncing".into()), ("Any other key", "Cancel".into())],
                },
                Confirm::Forget { device } => Footer::Confirm {
                    text: format!("Forget {device}? None of your devices will trust it."),
                    hints: vec![("y", "Forget".into()), ("Any other key", "Cancel".into())],
                },
            };
        }
        if let Some(f) = self.codex_confirm() {
            return f;
        }
        if self.ui.finding {
            return Footer::Find(self.ui.find.clone().unwrap_or_default());
        }
        if self.ui.selection.as_ref().is_some_and(selection::Selection::moved) {
            return Footer::Hints(vec![("c", "Copy selection".into()), ("Esc", "Clear".into())]);
        }
        if let Some((t, _)) = &self.ui.toast {
            return Footer::Toast(t.clone());
        }
        if self.ui.dialog.is_some() {
            return Footer::Hints(Vec::new());
        }

        Footer::Hints(match body {
            Body::Sync(page) => Self::sync_hints(page),
            Body::Settings(view) => self.settings_hints(view),
            Body::Sessions => self.sessions_hints(),
        })
    }
}

#[cfg(test)]
impl App {
    /// App with no worker thread, update check, or terminal detection,
    /// seeded through the registry as production is, without notifying.
    fn for_test(bridge: Bridge, snaps: Vec<DiscoverySnapshot>) -> Self {
        let dir = tempfile::tempdir().unwrap().keep();
        let (action_tx, action_rx) = std::sync::mpsc::channel();
        let mut app = Self {
            paths: Paths::at(dir),
            shutdown: ShutdownFlag::for_test(),
            config: Config::default(),
            layout: None,
            registry: SessionRegistry::new(),
            discovery: DiscoveryWorker::idle(),
            observed: Default::default(),
            ui: Ui::default(),
            focused: true,
            claude_installed: true,
            themes: Theme::catalog(None),
            theme_index: 0,
            bridge,
            prefs: Prefs::default(),
            notifier: Notifier::new(false),
            book: NotifyBook::default(),
            me: "laptop".into(),
            transcripts: HashMap::new(),
            transcript_path: None,
            rows: Vec::new(),
            groups: Vec::new(),
            epoch: Instant::now(),
            last_tick: Instant::now(),
            last_stale_sweep: Instant::now(),
            discovery_warned: false,
            action_tx,
            action_rx,
            should_quit: false,
            sync: None,
            agent: Default::default(),
            conn: None,
            remote: Default::default(),
        };
        app.scan(snaps);
        app
    }

    /// Apply a scan without notifying, then rebuild.
    fn scan(&mut self, snaps: Vec<DiscoverySnapshot>) {
        self.registry.apply(snaps, &self.config.session_names);
        self.rebuild();
    }

    fn toast_text(&self) -> &str {
        self.ui.toast.as_ref().map(|(t, _)| t.as_str()).unwrap_or("")
    }
}

#[cfg(test)]
mod app_tests {
    use super::*;
    use crate::state::session::SessionKind;
    use crossterm::event::{KeyCode, KeyModifiers};

    fn snap(id: &str, kind: SessionKind, state: SessionState) -> DiscoverySnapshot {
        let mut s = DiscoverySnapshot::for_test(id, state);
        s.kind = kind;
        s.state_authoritative = true;
        s
    }

    fn press(app: &mut App, code: KeyCode) {
        app.handle_key(code, KeyModifiers::NONE);
        app.rebuild();
    }

    #[test]
    fn tmux_mouse_notice_shows_briefly_only_over_the_plain_list() {
        let mut app = App::for_test(Bridge::NoOp, vec![]);
        let now = Instant::now();
        assert_eq!(app.notice(now), None);
        app.ui.tmux_mouse_until = Some(now + Duration::from_secs(6));
        assert_eq!(app.notice(now), Some(TMUX_MOUSE));
        assert_eq!(app.notice(now + Duration::from_secs(6)), None, "expired");
        app.focused = false;
        assert_eq!(app.notice(now), None, "unfocused");
        app.focused = true;
        app.ui.finding = true;
        assert_eq!(app.notice(now), None, "while finding");
        app.ui.finding = false;
        app.ui.page = Page::Sync;
        assert_eq!(app.notice(now), None, "other page");
    }

    // Calls codex_alert only: nothing reaches the OS notifier.
    #[test]
    fn codex_finished_needs_a_fresh_owner_completion() {
        use codex::Activity::{self, *};
        let mut app = App::for_test(Bridge::NoOp, vec![]);
        app.book.prefs.finished.insert(app.me.clone());
        let t = |activity: Activity, completed: bool| codex::Thread {
            id: Sanitised::new("t1"),
            name: Sanitised::new("Build"),
            cwd: Sanitised::default(),
            model: None,
            branch: None,
            activity,
            since: 0,
            completed,
            cli: false,
            named: true,
            direct: false,
        };
        let seen = |app: &mut App, epoch: u64, prev: codex::Thread| {
            app.observed.epoch = epoch;
            app.observed.threads = vec![prev].into();
        };
        // Epoch 0 is writers only: never a finish, even with a stray flag.
        seen(&mut app, 0, t(Working, false));
        assert_eq!(app.codex_alert(&t(Idle, true), 0), None, "standalone writer");
        assert_eq!(app.codex_alert(&t(Idle, false), 0), None);
        // A reconnect starts a new epoch: nothing is news.
        assert_eq!(app.codex_alert(&t(Idle, true), 1), None, "reconnect");
        // A genuine owner finish, once.
        seen(&mut app, 1, t(Working, false));
        assert_eq!(app.codex_alert(&t(Idle, true), 1), Some(Alert::Finished));
        assert_eq!(app.codex_alert(&t(Question, false), 1), Some(Alert::Question));
        assert_eq!(app.codex_alert(&t(Failed, false), 1), Some(Alert::Failed));
        seen(&mut app, 1, t(Idle, true));
        assert_eq!(app.codex_alert(&t(Idle, true), 1), None, "changed flag fires once");
        // An earlier lookup reported Idle without a result. Only the
        // confirmation that follows is news, and only in this epoch.
        seen(&mut app, 1, t(Idle, false));
        assert_eq!(app.codex_alert(&t(Idle, true), 2), None);
        assert_eq!(app.codex_alert(&t(Idle, true), 1), Some(Alert::Finished));
        // A flag carried from before is a replay, even as activity moves.
        seen(&mut app, 1, t(Working, true));
        assert_eq!(app.codex_alert(&t(Idle, true), 1), None, "replayed flag");
        // Historical idle, and a thread first seen idle, stay quiet.
        seen(&mut app, 1, t(Idle, false));
        assert_eq!(app.codex_alert(&t(Idle, false), 1), None, "historical idle");
        app.observed.threads = Vec::new().into();
        assert_eq!(app.codex_alert(&t(Idle, true), 1), None, "first seen");
    }

    #[test]
    fn codex_does_not_target_a_claude_session_with_the_same_id() {
        let mut app =
            App::for_test(Bridge::NoOp, vec![snap("shared", SessionKind::Terminal, SessionState::Processing)]);
        app.observed = codex::Snapshot {
            online: true,
            epoch: 1,
            threads: vec![codex::Thread {
                id: Sanitised::new("shared"),
                name: Sanitised::new("Build"),
                cwd: Sanitised::new("/tmp/x"),
                activity: codex::Activity::Permission,
                model: None,
                branch: None,
                since: 0,
                completed: false,
                cli: false,
                named: true,
                direct: false,
            }]
            .into(),
            chat: Some(("shared".into(), vec![Said::Assistant("hello".into())].into())),
            ..Default::default()
        };
        app.land("laptop/codex:shared");
        app.rebuild();
        let key = app.ui.cur.clone().unwrap();
        assert_eq!(key.origin, Origin::Codex);
        assert_eq!(app.current_transcript().unwrap(), [Said::Assistant("hello".into())]);
        assert!(!app.sessions_hints().iter().any(|(key, _)| *key == "t"));
        press(&mut app, KeyCode::Char('t'));
        assert!(app.toast_text().contains("No verified terminal"));
        for ch in "1inxprPH".chars() {
            press(&mut app, KeyCode::Char(ch));
            assert!(app.toast_text().contains("Read-only"));
            assert!(app.ui.compose.is_none() && app.ui.dialog.is_none() && app.ui.confirm.is_none());
        }
        app.share_viewing();
        assert!(app.ui.viewing.is_none());
        for _ in 0..3 {
            press(&mut app, KeyCode::Char('g'));
            assert_eq!(app.ui.cur.as_ref(), Some(&key));
            assert_eq!(app.groups[0].title, "Needs you");
        }
        press(&mut app, KeyCode::Char('f'));
        assert_eq!(app.cur_row().unwrap().key.origin, Origin::Claude);
        press(&mut app, KeyCode::Char('f'));
        assert_eq!(app.cur_row().unwrap().key, key);
        assert!(!app.animating(), "a filtered out spinner does not drive redraws");
        app.ui.width = 120;
        app.prepare_layout();
        let first = app.layout.as_ref().unwrap().fingerprint;
        app.ui.width = 80;
        app.prepare_layout();
        assert_ne!(first, app.layout.as_ref().unwrap().fingerprint);
        app.observed.online = false;
        press(&mut app, KeyCode::Char('!'));
        assert_eq!(app.cur_row().unwrap().status, Status::Offline);
        press(&mut app, KeyCode::Char('t'));
        assert!(app.toast_text().contains("Codex is offline"));
        assert_eq!(app.order().len(), 2);
    }

    #[test]
    fn a_peers_codex_preview_never_reads_or_waits_on_a_thread_here() {
        use crate::sync::protocol::{DeviceState, SessionPreview};
        let mut app =
            App::for_test(Bridge::NoOp, vec![snap("shared", SessionKind::Terminal, SessionState::Processing)]);
        let thread = codex::Thread {
            id: Sanitised::new("shared"),
            name: Sanitised::new("Local"),
            cwd: Sanitised::new("/tmp/x"),
            model: None,
            branch: None,
            activity: codex::Activity::Working,
            since: 0,
            completed: false,
            cli: false,
            named: true,
            direct: false,
        };
        app.observed = codex::Snapshot { online: true, epoch: 1, threads: vec![thread].into(), ..Default::default() };
        let now = crate::util::now_secs();
        let state = DeviceState {
            generated_at: now,
            codex_version: 1,
            codex: vec![SessionPreview {
                id: "shared".into(),
                name: "Remote".into(),
                project: "api".into(),
                activity: codex::Activity::Working,
                since: now,
                tail: vec!["› go".into(), "● on it".into()],
            }],
            ..Default::default()
        };
        app.agent.peers = vec![crate::sync::agent::PeerView {
            name: "studio".into(),
            state: Some(state),
            state_generated_at: Some(now),
            last_heard: Some(now),
        }];
        app.rebuild();
        assert_eq!(app.rows.iter().filter(|r| r.key.id == "shared").count(), 3, "Claude, Codex here, Codex there");
        let remote = RowKey { origin: Origin::Codex, device: Some("studio".into()), id: "shared".into() };
        app.select_row(remote.clone());
        app.ui.open = true;
        app.rebuild();
        assert_eq!(app.cur_row().unwrap().title, "Remote");
        assert_eq!(app.current_transcript().unwrap(), [Said::You("go".into()), Said::Assistant("on it".into())]);
        assert!(app.open_codex_here().is_none(), "never asks discovery for the thread here");
        app.ui.width = 1;
        assert!(!app.animating(), "no spinner waits on a transcript that can't come");
        app.agent.peers[0].state.as_mut().unwrap().codex[0].tail.clear();
        app.rebuild();
        assert_eq!(app.current_transcript(), Some(&[][..]), "titles only: an empty preview, not a wait");
    }

    #[test]
    fn downgrading_a_remote_claude_session_revokes_open_controls_and_history() {
        use crate::sync::protocol::{DeviceState, RemoteSession, SessionPreview, CLAUDE_VERSION};
        let mut app = App::for_test(Bridge::NoOp, vec![]);
        let now = crate::util::now_secs();
        let key = RowKey { origin: Origin::Claude, device: Some("studio".into()), id: "s1".into() };
        let state = DeviceState {
            generated_at: now,
            claude_version: CLAUDE_VERSION,
            sessions: vec![RemoteSession {
                id: key.id.clone(),
                injectable: true,
                tail: vec!["› earlier full transcript".into()],
                name: "Work".into(),
                ..Default::default()
            }],
            ..Default::default()
        };
        app.agent.peers = vec![crate::sync::agent::PeerView {
            name: "studio".into(),
            state: Some(state),
            state_generated_at: Some(now),
            last_heard: Some(now),
        }];
        app.rebuild();
        app.select_row(key.clone());
        app.ui.open = true;
        app.ui.compose = Some(crate::tui::editor::Editor::with_text("not sent", 100));
        app.ui.confirm = Some(Confirm::Stop { key: key.clone(), label: "Work".into() });
        assert!(!app.current_transcript().unwrap().is_empty());
        let state = app.agent.peers[0].state.as_mut().unwrap();
        state.sessions.clear();
        state.claude.push(SessionPreview {
            id: key.id,
            name: "Work".into(),
            project: "api".into(),
            activity: codex::Activity::Idle,
            since: now,
            tail: vec![],
        });
        app.rebuild();
        assert!(app.ui.compose.is_none() && app.ui.confirm.is_none());
        assert_eq!(app.current_transcript(), Some(&[][..]));
        for k in ['i', 'x', 't', 'n', 'e'] {
            press(&mut app, KeyCode::Char(k));
        }
        assert!(app.ui.compose.is_none() && app.ui.confirm.is_none() && app.ui.dialog.is_none());
        assert!(!app.ui.expanded);
    }

    // Killing the desktop app's embedded claude from outside leaves the
    // app showing a dead session; nerve must refuse before asking.
    #[test]
    fn stop_refuses_a_desktop_session() {
        let mut app = App::for_test(Bridge::NoOp, vec![snap("d1", SessionKind::Desktop, SessionState::Processing)]);
        press(&mut app, KeyCode::Char('x'));
        assert!(app.ui.confirm.is_none());
        assert!(app.toast_text().contains("Claude app"));
    }

    // `y` stops; Enter is never the confirming key.
    #[test]
    fn stop_asks_first_and_enter_cancels() {
        for kind in [SessionKind::Background, SessionKind::Terminal] {
            let mut app = App::for_test(Bridge::NoOp, vec![snap("s1", kind, SessionState::Processing)]);
            press(&mut app, KeyCode::Char('x'));
            assert!(matches!(app.ui.confirm, Some(Confirm::Stop { .. })), "no question for {kind:?}");
            press(&mut app, KeyCode::Enter);
            assert!(app.ui.confirm.is_none());
        }
    }

    // A session left for days shows as Dormant but is still alive: a
    // parked job in the daemon, or a claude at a prompt. `x` stops both.
    #[test]
    fn a_dormant_session_can_still_be_stopped() {
        for kind in [SessionKind::Background, SessionKind::Terminal] {
            let mut app = App::for_test(Bridge::NoOp, vec![snap("s1", kind, SessionState::Dormant)]);
            press(&mut app, KeyCode::Char('x'));
            assert!(app.ui.confirm.is_some(), "{kind:?}");
        }
    }

    // The cursor holds a session, not a line: when another session starts
    // waiting and moves above it, the cursor stays on its own.
    #[test]
    fn cursor_follows_its_session_across_reorders() {
        let mut app = App::for_test(
            Bridge::NoOp,
            vec![
                snap("s1", SessionKind::Terminal, SessionState::Idle),
                snap("s2", SessionKind::Terminal, SessionState::Idle),
            ],
        );
        press(&mut app, KeyCode::Char('j'));
        let held = app.ui.cur.clone().unwrap();
        press(&mut app, KeyCode::Enter);
        assert!(app.ui.open);
        let other = if held.id == "s1" { "s2" } else { "s1" };
        app.scan(vec![
            snap(other, SessionKind::Terminal, SessionState::WaitingForInput),
            snap(&held.id, SessionKind::Terminal, SessionState::Idle),
        ]);
        assert_eq!(app.ui.cur.as_ref(), Some(&held));
        assert_eq!(app.order()[0].id, other, "the waiting session sorts first");
        assert!(app.ui.flash.as_ref().is_some_and(|(k, _)| k.id == other), "and lights up as it arrives");
    }

    #[test]
    fn a_click_lands_on_its_session_with_the_panel_open() {
        let mut app = App::for_test(
            Bridge::NoOp,
            vec![
                snap("s1", SessionKind::Terminal, SessionState::Idle),
                snap("s2", SessionKind::Terminal, SessionState::Idle),
            ],
        );
        app.ui.page = Page::Settings;
        app.land("laptop/s2");
        app.rebuild();
        assert_eq!(
            (app.ui.page, app.ui.open, app.ui.cur.as_ref().map(|k| k.id.as_str())),
            (Page::Sessions, true, Some("s2"))
        );
    }

    #[test]
    fn the_wheel_scrolls_the_transcript_under_it_and_moves_the_list_beside_it() {
        use crossterm::event::{MouseEvent, MouseEventKind};
        let snaps = (0..30).map(|i| snap(&format!("s{i:02}"), SessionKind::Terminal, SessionState::Idle)).collect();
        let mut app = App::for_test(Bridge::NoOp, snaps);
        app.ui.width = 140;
        let wheel = |app: &mut App, kind, column| {
            app.handle_event(Event::Mouse(MouseEvent { kind, column, row: 10, modifiers: KeyModifiers::NONE }), None);
            app.rebuild();
        };
        press(&mut app, KeyCode::Enter);
        let first = app.ui.cur.clone();
        wheel(&mut app, MouseEventKind::ScrollUp, 90);
        wheel(&mut app, MouseEventKind::ScrollUp, 90);
        assert_eq!(
            (app.ui.scroll.get(), &app.ui.cur),
            (6, &first),
            "over the panel: the transcript scrolls, the cursor stays"
        );
        wheel(&mut app, MouseEventKind::ScrollDown, 10);
        assert_ne!(app.ui.cur, first, "over the list: the cursor moves");
        assert_eq!(app.ui.scroll.get(), 0, "another session starts at its newest lines");
        // Every session can be reached and left, both ways.
        for _ in 0..40 {
            press(&mut app, KeyCode::Down);
        }
        assert_eq!(app.ui.cur.as_ref().map(|k| k.id.as_str()), app.order().last().map(|k| k.id.as_str()));
        for _ in 0..40 {
            press(&mut app, KeyCode::Up);
        }
        assert_eq!(app.ui.cur, app.order().first().cloned());
    }

    #[test]
    fn a_click_moves_the_cursor_on_release_and_a_drag_selects() {
        use crossterm::event::{MouseButton, MouseEvent, MouseEventKind as K};
        use ratatui::layout::Rect;
        let mut app = App::for_test(
            Bridge::NoOp,
            vec![
                snap("s1", SessionKind::Terminal, SessionState::WaitingForInput),
                snap("s2", SessionKind::Terminal, SessionState::Idle),
            ],
        );
        app.ui.width = 100;
        let (first, other) = (app.order()[0].clone(), app.order()[1].clone());
        app.ui.hits = vec![Some(other.clone()); 40];
        let buf = Buffer::empty(Rect::new(0, 0, 100, 40));
        let mouse = |app: &mut App, kind, column, row| {
            app.handle_event(Event::Mouse(MouseEvent { kind, column, row, modifiers: KeyModifiers::NONE }), Some(&buf));
            app.rebuild();
        };
        let left = MouseButton::Left;
        mouse(&mut app, K::Down(left), 5, 10);
        assert_eq!(app.ui.cur.as_ref(), Some(&first), "nothing happens on press");
        // An intervening refresh put another session under the pointer.
        app.ui.hits[8] = Some(first.clone());
        mouse(&mut app, K::Up(left), 5, 10);
        assert_eq!(app.ui.cur.as_ref(), Some(&other), "a click puts the cursor there");
        assert!(app.ui.selection.is_none() && !app.ui.open && app.ui.sending.is_none() && app.ui.confirm.is_none());
        app.ui.cur = Some(first.clone());
        mouse(&mut app, K::Down(left), 2, 3);
        mouse(&mut app, K::Drag(left), 30, 5);
        mouse(&mut app, K::Up(left), 30, 5);
        assert_eq!(app.ui.cur.as_ref(), Some(&first), "a drag is not a click");
        assert!(app.ui.selection.is_some());
        assert_eq!(keys(&app), ["c", "Esc"]);
        press(&mut app, KeyCode::Esc);
        assert!(app.ui.selection.is_none() && app.ui.find.is_none());
        mouse(&mut app, K::Down(left), 2, 3);
        mouse(&mut app, K::Drag(left), 30, 5);
        mouse(&mut app, K::ScrollDown, 2, 3);
        assert!(app.ui.selection.is_none(), "the wheel clears it");
        app.ui.cur = Some(first.clone());
        app.ui.dialog = Some(Dialog::Keys);
        mouse(&mut app, K::Down(left), 5, 10);
        mouse(&mut app, K::Up(left), 5, 10);
        assert!(app.ui.selection.is_none() && app.ui.cur.as_ref() != Some(&other), "not behind a dialog");
        app.ui.dialog = None;
        mouse(&mut app, K::Down(left), 2, 3);
        app.handle_key(KeyCode::Char('c'), KeyModifiers::CONTROL);
        assert!(app.should_quit, "Ctrl+C still quits");
    }

    #[test]
    fn a_double_click_on_one_session_opens_it() {
        use crossterm::event::{MouseButton, MouseEvent, MouseEventKind as K};
        let mut app = App::for_test(
            Bridge::NoOp,
            vec![
                snap("s1", SessionKind::Terminal, SessionState::Idle),
                snap("s2", SessionKind::Terminal, SessionState::Idle),
            ],
        );
        app.ui.width = 100;
        let (a, b) = (app.order()[0].clone(), app.order()[1].clone());
        app.ui.hits = vec![Some(a.clone()); 20];
        app.ui.hits.extend(vec![Some(b.clone()); 20]);
        let buf = Buffer::empty(ratatui::layout::Rect::new(0, 0, 100, 40));
        let mouse = |app: &mut App, kind, row| {
            app.handle_event(
                Event::Mouse(MouseEvent { kind, column: 5, row, modifiers: KeyModifiers::NONE }),
                Some(&buf),
            );
            app.rebuild();
        };
        let click = |app: &mut App, row| {
            mouse(app, K::Down(MouseButton::Left), row);
            mouse(app, K::Up(MouseButton::Left), row);
        };
        click(&mut app, 5);
        assert!(!app.ui.open, "one click only selects");
        click(&mut app, 25);
        assert!(!app.ui.open && app.ui.cur.as_ref() == Some(&b), "different rows");
        click(&mut app, 25);
        assert!(app.ui.open && app.ui.cur.as_ref() == Some(&b), "a double click opens");
        app.ui.open = false;
        click(&mut app, 5);
        app.ui.last_click.as_mut().unwrap().1 -= DOUBLE_CLICK;
        click(&mut app, 5);
        assert!(!app.ui.open, "too slow");
        mouse(&mut app, K::Down(MouseButton::Left), 5);
        mouse(&mut app, K::Drag(MouseButton::Left), 30);
        mouse(&mut app, K::Drag(MouseButton::Left), 5);
        mouse(&mut app, K::Up(MouseButton::Left), 5);
        click(&mut app, 5);
        assert!(!app.ui.open, "a drag is not a click");
    }

    #[test]
    fn a_session_opens_on_its_cached_transcript() {
        let mut app = App::for_test(Bridge::NoOp, vec![snap("s1", SessionKind::Terminal, SessionState::Idle)]);
        let path = PathBuf::from("/t/s1.jsonl");
        app.transcript_path = Some(path.clone());
        assert!(app.animating(), "the panel waits for its transcript");
        app.transcripts.insert(path, vec![Said::You("hi".into())]);
        assert!(!app.animating());
    }

    #[test]
    fn find_filters_and_esc_clears() {
        let mut app = App::for_test(Bridge::NoOp, vec![snap("s1", SessionKind::Terminal, SessionState::Idle)]);
        press(&mut app, KeyCode::Char('/'));
        for c in "zz".chars() {
            press(&mut app, KeyCode::Char(c));
        }
        assert!(app.order().is_empty());
        press(&mut app, KeyCode::Esc);
        assert_eq!(app.order().len(), 1);
    }

    fn keys(app: &App) -> Vec<&'static str> {
        match app.footer(&app.body()) {
            crate::tui::Footer::Hints(h) => h.into_iter().map(|(k, _)| k).collect(),
            _ => Vec::new(),
        }
    }

    #[test]
    fn add_folder_steps_forward_and_esc_goes_back() {
        use crate::tui::dialog::{Dialog, FolderStep};
        let mut app = App::for_test(Bridge::NoOp, Vec::new());
        app.ui.dialog = Some(Dialog::AddFolder {
            step: FolderStep::Folder,
            cands: vec![(PathBuf::from("/w/site"), "~/w/site".into(), "site".into())],
            pick: 0,
            devices: vec![("laptop".into(), "This device"), ("studio".into(), "")],
            set: std::collections::BTreeSet::from(["laptop".to_string()]),
            when: 0,
            i: 0,
        });
        let at = |app: &App| match &app.ui.dialog {
            Some(Dialog::AddFolder { step, i, .. }) => Some((*step, *i)),
            _ => None,
        };
        press(&mut app, KeyCode::Enter);
        assert_eq!(at(&app), Some((FolderStep::Devices, 0)));
        press(&mut app, KeyCode::Enter);
        assert_eq!(at(&app), Some((FolderStep::Devices, 0)), "needs a second device");
        press(&mut app, KeyCode::Char('j'));
        press(&mut app, KeyCode::Char(' '));
        press(&mut app, KeyCode::Enter);
        assert_eq!(at(&app), Some((FolderStep::When, 0)));
        press(&mut app, KeyCode::Char('j'));
        press(&mut app, KeyCode::Enter);
        assert_eq!(at(&app), Some((FolderStep::Rules, 0)));
        press(&mut app, KeyCode::Esc);
        assert_eq!(at(&app), Some((FolderStep::When, 1)), "back to when, on the choice made");
        press(&mut app, KeyCode::Esc);
        press(&mut app, KeyCode::Esc);
        assert_eq!(at(&app), Some((FolderStep::Folder, 0)));
        press(&mut app, KeyCode::Esc);
        assert!(app.ui.dialog.is_none());
    }

    #[test]
    fn who_modes_pick_all_now_or_chosen_devices() {
        use crate::tui::dialog::{Dialog, WhoMode};
        let mut app = App::for_test(Bridge::NoOp, Vec::new());
        app.ui.dialog = Some(Dialog::Who {
            link: Some("phone".into()),
            devices: vec!["studio".into()],
            set: std::collections::BTreeSet::new(),
            mode: WhoMode::AllLater,
            i: 0,
        });
        let at = |app: &App| match &app.ui.dialog {
            Some(Dialog::Who { mode, i, set, .. }) => Some((*mode, *i, set.len())),
            _ => None,
        };
        press(&mut app, KeyCode::Char('j'));
        press(&mut app, KeyCode::Char(' '));
        assert_eq!(at(&app), Some((WhoMode::AllNow, 1, 0)));
        press(&mut app, KeyCode::Char('j'));
        press(&mut app, KeyCode::Char('j'));
        press(&mut app, KeyCode::Char(' '));
        assert_eq!(at(&app), Some((WhoMode::Picked, 2, 1)), "a device picks the third mode");
        press(&mut app, KeyCode::Char(' '));
        assert_eq!(at(&app), Some((WhoMode::Picked, 2, 0)), "and toggles off");
        press(&mut app, KeyCode::Char('k'));
        press(&mut app, KeyCode::Char('k'));
        press(&mut app, KeyCode::Char(' '));
        assert_eq!(at(&app), Some((WhoMode::AllLater, 0, 0)));
    }

    #[test]
    fn review_types_a_folder_but_jk_move_elsewhere() {
        use crate::tui::dialog::{Dialog, Landing};
        let mut app = App::for_test(Bridge::NoOp, Vec::new());
        app.ui.dialog = Some(Dialog::Review {
            key: RowKey { origin: Origin::Claude, device: None, id: "a1".into() },
            title: "t".into(),
            detail: String::new(),
            words: None,
            folder: Some(Landing { lands: "~/code/app".into(), other: String::new() }),
            step: crate::tui::dialog::ReviewStep::Where,
            i: 0,
        });
        let at = |app: &App| match &app.ui.dialog {
            Some(Dialog::Review { i, folder: Some(f), .. }) => Some((*i, f.other.clone())),
            _ => None,
        };
        press(&mut app, KeyCode::Char('j'));
        assert_eq!(at(&app), Some((1, String::new())), "j moves off the first choice");
        for c in "jkn".chars() {
            press(&mut app, KeyCode::Char(c));
        }
        assert_eq!(at(&app), Some((1, "jkn".into())), "on the typed choice they are letters");
        press(&mut app, KeyCode::Backspace);
        press(&mut app, KeyCode::Up);
        assert_eq!(at(&app), Some((0, "jk".into())));
    }

    #[test]
    fn the_footer_follows_the_page_and_state() {
        let mut app = App::for_test(Bridge::NoOp, Vec::new());
        assert_eq!(keys(&app), ["/", "Tab", "?", "q"]);
        app.claude_installed = false;
        assert_eq!(keys(&app), ["Tab", "?", "q"]);
        app.scan(vec![snap("s1", SessionKind::Terminal, SessionState::Idle)]);
        assert_eq!(keys(&app), ["↵", "n", "t", "c", "/", "f", "Tab", "?"]);
        app.ui.open = true;
        assert_eq!(keys(&app), ["n", "t", "c", "Esc", "f", "Tab", "?"]);
        app.ui.page = Page::Sync;
        assert_eq!(keys(&app), ["c", "Tab", "?"], "sync not running");
        app.ui.page = Page::Settings;
        assert_eq!(keys(&app), ["c", "Tab", "?"], "this device");
        app.ui.settings_cursor = 1;
        assert_eq!(keys(&app), ["↵", "Tab", "?"], "Connect a device");
        app.ui.settings_cursor = 99;
        assert_eq!(keys(&app), ["← →", "Tab", "?"], "clamped to the theme");
        app.ui.page = Page::Sessions;
        app.ui.dialog = Some(crate::tui::dialog::Dialog::Keys);
        assert!(keys(&app).is_empty());
        app.ui.dialog = None;
        app.ui.finding = true;
        assert!(matches!(app.footer(&app.body()), crate::tui::Footer::Find(_)));
        app.ui.finding = false;
        app.ui.confirm = Some(Confirm::Forget { device: "studio".into() });
        assert!(matches!(app.footer(&app.body()), crate::tui::Footer::Confirm { .. }));
        app.ui.confirm = None;
        app.say("Hello.");
        assert!(matches!(app.footer(&app.body()), crate::tui::Footer::Toast(t) if t == "Hello."));
    }

    #[test]
    fn the_settings_cursor_stays_on_an_item() {
        let mut app = App::for_test(Bridge::NoOp, Vec::new());
        app.ui.page = Page::Settings;
        let last = app.settings_view().items().len() - 1;
        for _ in 0..20 {
            press(&mut app, KeyCode::Char('j'));
        }
        assert_eq!(app.ui.settings_cursor, last);
        for _ in 0..20 {
            press(&mut app, KeyCode::Char('k'));
        }
        assert_eq!(app.ui.settings_cursor, 0);
        app.ui.settings_cursor = 99;
        assert_eq!(app.settings_view().cursor, last, "a stale cursor reads as the last item");
    }

    #[test]
    fn sync_move_stays_within_the_folders() {
        use crate::sync::protocol::{DeviceState, FolderStatus};
        let mut app = App::for_test(Bridge::NoOp, Vec::new());
        app.sync_move(1);
        app.sync_move(-1);
        assert_eq!(app.ui.sync_cursor, 0, "no folders");
        app.agent.local = Some(DeviceState { folders: vec![FolderStatus::default(); 3], ..Default::default() });
        for _ in 0..5 {
            app.sync_move(1);
        }
        assert_eq!(app.ui.sync_cursor, 2);
        app.sync_move(-1);
        assert_eq!(app.ui.sync_cursor, 1);
        app.ui.sync_cursor = 9;
        app.sync_move(-1);
        assert_eq!(app.ui.sync_cursor, 1, "a stale cursor counts from the last folder");
    }

    #[test]
    fn scrolled_up_reading_stays_put_as_the_conversation_grows() {
        let said =
            |r: std::ops::Range<usize>| -> Vec<Said> { r.map(|i| Said::Assistant(format!("message {i}"))).collect() };
        let chat = |app: &mut App, s: Vec<Said>| app.observed.chat = Some(("t1".into(), s.into()));
        let mut app = App::for_test(Bridge::NoOp, vec![]);
        app.observed.online = true;
        app.observed.threads = vec![codex::Thread {
            id: Sanitised::new("t1"),
            name: Sanitised::new("Build"),
            cwd: Sanitised::new("/tmp/x"),
            model: None,
            branch: None,
            activity: codex::Activity::Working,
            since: 0,
            completed: false,
            cli: false,
            named: true,
            direct: false,
        }]
        .into();
        chat(&mut app, said(0..20));
        app.land("laptop/codex:t1");
        app.rebuild();
        app.ui.width = 120;
        app.prepare_layout();
        assert!(app.ui.open);
        let at = |app: &App| {
            let l = &app.layout.as_ref().unwrap().lines;
            l[l.len() - app.ui.scroll.get() - 1].plain()
        };
        app.ui.scroll.set(6);
        let read = at(&app);
        assert!(read.contains("message 16"), "{read}");
        chat(&mut app, said(0..23));
        app.prepare_layout();
        assert_eq!((at(&app), app.ui.scroll.get()), (read.clone(), 12), "appended below");
        assert_eq!(app.notice(Instant::now()), Some(NEW_MESSAGES));
        press(&mut app, KeyCode::Tab);
        app.prepare_layout();
        assert_eq!(app.notice(Instant::now()), None, "not on Sync");
        press(&mut app, KeyCode::BackTab);
        app.observed.chat = None;
        app.prepare_layout();
        chat(&mut app, said(4..24));
        app.prepare_layout();
        assert_eq!(at(&app), read, "older turns left the window above");
        app.ui.dialog = Some(Dialog::Keys);
        assert_eq!(app.notice(Instant::now()), None, "not over a dialog");
        app.ui.dialog = None;
        press(&mut app, KeyCode::End);
        app.prepare_layout();
        assert_eq!((app.ui.unread, app.notice(Instant::now())), (false, None));
        chat(&mut app, said(4..26));
        app.prepare_layout();
        assert_eq!((app.ui.scroll.get(), app.notice(Instant::now())), (0, None), "at the bottom it follows");
    }

    #[test]
    fn growth_is_counted_from_the_start_of_a_folding_tool_run() {
        use std::hash::{DefaultHasher, Hash, Hasher};
        let ink = crate::tui::paint::Ink::new(&Theme::catalog(None)[0]);
        let lay = |s: &[Said]| {
            let ids = s.iter().map(|m| {
                let mut h = DefaultHasher::new();
                m.hash(&mut h);
                h.finish()
            });
            (ids.collect::<Vec<_>>(), crate::tui::detail::transcript_tails(s, &ink, 80, false).1)
        };
        let mut s: Vec<Said> = vec![Said::You("go".into())];
        s.extend((0..4).map(|i| Said::Tool(format!("Bash {i}"))));
        let (oi, ot) = lay(&s);
        s.push(Said::Tool("Bash 4".into()));
        let (ni, nt) = lay(&s);
        assert_eq!(grew(&oi, &ot, &ni, &nt, 2), Some((0, true)), "five tools fold into as many lines as four");
        s.push(Said::Assistant("done".into()));
        let (mi, mt) = lay(&s);
        assert_eq!(grew(&ni, &nt, &mi, &mt, 2), Some((2, true)));
        assert_eq!(grew(&mi, &mt, &mi, &mt, 2), Some((0, false)));
        s[2] = Said::Failure("Failed: Bash 1".into());
        let (fi, ft) = lay(&s);
        assert_eq!(grew(&mi, &mt, &fi, &ft, 1), Some((0, false)), "tool updated above the reader");
        assert!(!grew(&mi, &mt, &fi, &ft, 7).unwrap().1, "tool updated below the reader");
    }
}
