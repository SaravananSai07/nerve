use std::panic::AssertUnwindSafe;
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{sync_channel, Receiver, RecvTimeoutError, SyncSender};
use std::sync::{Arc, Mutex};
use std::thread::Builder;
use std::time::Duration;

use notify::{Event, EventKind, RecommendedWatcher, RecursiveMode, Watcher};

use crate::detect::claude::{discover_sessions_with, ScanCaches};
use crate::detect::codex;
use crate::detect::jsonl::LogEntry;
use crate::detect::process::ProcessTable;
use crate::state::session::DiscoverySnapshot;
use crate::terminal::ShutdownFlag;
use crate::{log_err, log_warn};

/// What the worker sends the UI.
pub(crate) enum Update {
    Sessions(Vec<DiscoverySnapshot>),
    Codex(codex::Snapshot),
    /// The tail of the transcript the UI asked for.
    Transcript(PathBuf, Vec<LogEntry>),
    /// A notification click: `<device>/<session>` to land on.
    Land(String),
    /// nerve's tmux pane has `mouse off`.
    TmuxMouseOff,
}

/// First tmux mouse check after start, then the gap between checks.
const MOUSE_FIRST: Duration = Duration::from_secs(15);
const MOUSE_EVERY: Duration = Duration::from_secs(6 * 60 * 60);

/// Whether the mouse check is due; if so, moves `next` on.
fn mouse_check_due(now: std::time::Instant, next: &mut std::time::Instant) -> bool {
    if now < *next {
        return false;
    }
    *next = now + MOUSE_EVERY;
    true
}

/// Everything queued since the last drain. Session snapshots coalesce to
/// the newest; transcripts and clicks coalesce too, to the latest.
#[derive(Default)]
pub(crate) struct Drained {
    pub(crate) sessions: Option<Vec<DiscoverySnapshot>>,
    pub(crate) codex: Option<codex::Snapshot>,
    pub(crate) transcript: Option<(PathBuf, Vec<LogEntry>)>,
    pub(crate) land: Option<String>,
    pub(crate) tmux_mouse_off: bool,
}

/// Lines of transcript the detail panel keeps.
const TRANSCRIPT_ENTRIES: usize = 80;

/// Handle to a background discovery worker. Drop the handle to ask the
/// worker to exit (the dropped receiver makes the worker's next `send`
/// fail, which it interprets as "consumer is gone, exit").
pub(crate) struct DiscoveryWorker {
    rx: Receiver<Update>,
    /// The transcript the UI shows, if any.
    want: Arc<Mutex<Option<PathBuf>>>,
    codex: Arc<Mutex<Option<String>>>,
    /// Sender for the wake-channel. Kept alive so the worker's
    /// `recv_timeout(refresh_interval)` keeps timing out instead of
    /// hitting `Disconnected` and exiting. The FS watcher clones this
    /// sender and pushes to it on every event under a sessions dir, and
    /// the UI when it wants another transcript.
    wake: SyncSender<()>,
    /// Held so the watcher's background thread stays alive for
    /// the worker's lifetime. `None` when the directory didn't
    /// exist at spawn time or the platform watcher couldn't
    /// initialise — the worker then falls back to its timer.
    _watcher: Option<RecommendedWatcher>,
    /// Set to `false` if the worker thread caught a panic on its way
    /// down. The UI says so in the footer, so a silently-frozen
    /// dashboard isn't mistaken for a working one.
    alive: Arc<AtomicBool>,
}

/// Spawn a discovery worker.
///   1. Refresh the `ProcessTable` if older than `process_scan_interval`.
///   2. Run `discover_sessions_with` to build a `Vec<Session>`.
///   3. Send the snapshot through the channel.
///   4. Sleep until either `refresh_interval` elapses or the FS
///      watcher kicks the wake-channel.
///
/// Discovery off the UI thread keeps a slow disk from freezing the
/// TUI. The FS watcher means an idle nerve sleeps indefinitely —
/// the FS event drives wakes rather than a poll.
pub(crate) fn spawn(
    refresh_interval: Duration,
    process_scan_interval: Duration,
    watch_dirs: Vec<PathBuf>,
    statusline_dir: PathBuf,
    land_file: PathBuf,
    shutdown: ShutdownFlag,
    source: codex::Source,
) -> std::io::Result<DiscoveryWorker> {
    let (tx, rx) = sync_channel(4);
    let want: Arc<Mutex<Option<PathBuf>>> = Arc::default();
    let want_for_thread = want.clone();
    let codex: Arc<Mutex<Option<String>>> = Arc::default();
    let codex_selection = codex.clone();
    let (wake_tx, wake_rx) = sync_channel(1);

    // Best-effort FS watcher. If the directory doesn't exist yet
    // (first-time setup) or the platform watcher refuses to start, we
    // fall back to pure-polling at `refresh_interval`.
    let watcher = install_fs_watcher(&watch_dirs, wake_tx.clone());

    let alive = Arc::new(AtomicBool::new(true));
    let alive_for_thread = alive.clone();

    Builder::new().name("nerve-discovery".into()).spawn(move || {
        // Catch any panic that escapes the scan/parse/I/O — a
        // hostile JSONL or a future regression shouldn't be
        // allowed to silently freeze the UI behind a closed
        // channel.
        let outcome = std::panic::catch_unwind(AssertUnwindSafe(move || {
            let mut table = ProcessTable::refreshed();
            let mut monitor = codex::Monitor::new(source);
            let mut caches = ScanCaches::new(Some(statusline_dir));
            let mut dead_pids = std::collections::HashSet::new();
            // (path, len, mtime) of the transcript last sent.
            let mut sent: Option<(PathBuf, u64, Option<std::time::SystemTime>)> = None;
            let mut next_mouse_check = std::env::var_os("TMUX").map(|_| std::time::Instant::now() + MOUSE_FIRST);
            loop {
                if shutdown.requested() {
                    return;
                }

                table.refresh_if_stale(process_scan_interval);
                let scan_start = std::time::Instant::now();
                let mut scan = discover_sessions_with(&table, &mut caches);
                // A session that started after the table was cached is
                // invisible until the next process scan (up to
                // `process_scan_interval`). Re-scan once when a pid shows
                // up that wasn't already known-missing; stale files of
                // dead processes stay in `dead_pids` so they can't make
                // every scan fork `ps`.
                if !scan.unseen_pids.is_subset(&dead_pids) {
                    table = ProcessTable::refreshed();
                    scan = discover_sessions_with(&table, &mut caches);
                    dead_pids = scan.unseen_pids.clone();
                }
                let sessions = scan.sessions;
                let scan_elapsed = scan_start.elapsed();
                // A full scan should take ~10-50 ms on local disk;
                // persistent overruns indicate disk or network-
                // mount slowness and warrant a trace.
                if scan_elapsed > Duration::from_millis(750) {
                    log_warn!("discovery: scan took {} ms ({} sessions)", scan_elapsed.as_millis(), sessions.len());
                }
                if tx.send(Update::Sessions(sessions)).is_err() {
                    // UI dropped the receiver — exit quietly.
                    return;
                }
                if next_mouse_check.as_mut().is_some_and(|next| mouse_check_due(scan_start, next))
                    && crate::platform::tmux::mouse_off()
                    && tx.send(Update::TmuxMouseOff).is_err()
                {
                    return;
                }
                let selected = codex_selection.lock().ok().and_then(|w| w.clone());
                if let Some(snapshot) = monitor.update(&table, selected.as_deref()) {
                    if tx.send(Update::Codex(snapshot)).is_err() {
                        return;
                    }
                }
                let wanted = want_for_thread.lock().ok().and_then(|w| w.clone());
                if let Some(path) = wanted {
                    let meta = std::fs::metadata(&path).ok();
                    let stamp =
                        (path.clone(), meta.as_ref().map_or(0, |m| m.len()), meta.and_then(|m| m.modified().ok()));
                    if sent.as_ref() != Some(&stamp) {
                        let entries = crate::detect::jsonl::read_tail_entries(&path, TRANSCRIPT_ENTRIES);
                        if tx.send(Update::Transcript(path, entries)).is_err() {
                            return;
                        }
                        sent = Some(stamp);
                    }
                } else {
                    sent = None;
                }
                if let Ok(land) = std::fs::read_to_string(&land_file) {
                    let _ = std::fs::remove_file(&land_file);
                    if tx.send(Update::Land(land.trim().to_string())).is_err() {
                        return;
                    }
                }

                // Wait either for the next refresh tick or for an FS
                // event wake. Disconnected → graceful exit (the wake
                // sender lives on the handle that's about to drop).
                match wake_rx.recv_timeout(refresh_interval) {
                    Ok(_) => {
                        // Coalesce a burst: notify fires multiple
                        // events for one logical change (write →
                        // close → flush → rename), so drain every
                        // pending wake before scanning again.
                        while wake_rx.try_recv().is_ok() {}
                        continue;
                    }
                    Err(RecvTimeoutError::Timeout) => continue,
                    Err(RecvTimeoutError::Disconnected) => {
                        // Shouldn't happen — the `_wake` sender is
                        // held by the handle for the worker's
                        // lifetime — but log so a regression isn't
                        // silent.
                        log_warn!("discovery: wake channel disconnected unexpectedly");
                        return;
                    }
                }
            }
        }));
        if let Err(payload) = outcome {
            let msg = panic_payload_str(&*payload);
            log_err!("discovery worker panicked, exiting: {msg}");
            alive_for_thread.store(false, Ordering::Release);
        }
    })?;

    Ok(DiscoveryWorker { rx, want, codex, wake: wake_tx, _watcher: watcher, alive })
}

/// Extract a printable message from whatever a `panic!` payload turned
/// out to be. The two stdlib forms (`&'static str` from a string-literal
/// panic, `String` from a formatted panic) cover ~all internal panics;
/// the additional arms handle common third-party shapes (`Cow<str>`,
/// nested `Box<str>`) so a panic from `notify` or another crate still
/// produces a useful log line instead of `<non-string ...>`.
fn panic_payload_str(payload: &(dyn std::any::Any + Send)) -> &str {
    if let Some(s) = payload.downcast_ref::<&'static str>() {
        s
    } else if let Some(s) = payload.downcast_ref::<String>() {
        s.as_str()
    } else if let Some(s) = payload.downcast_ref::<Box<str>>() {
        s
    } else if let Some(s) = payload.downcast_ref::<std::borrow::Cow<'static, str>>() {
        s
    } else {
        "<non-string panic payload>"
    }
}

/// Watch every Claude sessions dir for changes and forward each relevant
/// event to `wake`. Dirs that don't exist yet are skipped. Returns `None`
/// if none could be watched — the worker then falls back to its
/// timer-driven poll.
fn install_fs_watcher(dirs: &[PathBuf], wake: SyncSender<()>) -> Option<RecommendedWatcher> {
    let present: Vec<&PathBuf> = dirs.iter().filter(|d| d.exists()).collect();
    if present.is_empty() {
        return None;
    }
    let mut watcher = match notify::recommended_watcher(move |res: notify::Result<Event>| {
        if let Ok(event) = res {
            // Coalesce: any create/remove/modify under a sessions dir
            // is interesting. Access-only events are ignored.
            let interesting = matches!(event.kind, EventKind::Create(_) | EventKind::Remove(_) | EventKind::Modify(_));
            if interesting {
                let _ = wake.try_send(());
            }
        }
    }) {
        Ok(w) => w,
        Err(e) => {
            log_warn!("discovery: FS watcher init failed ({e}); falling back to poll");
            return None;
        }
    };

    let mut watching = 0;
    for dir in present {
        match watcher.watch(dir, RecursiveMode::NonRecursive) {
            Ok(()) => watching += 1,
            Err(e) => log_warn!("discovery: cannot watch {}: {e}; relying on poll for it", dir.display()),
        }
    }
    (watching > 0).then_some(watcher)
}

impl DiscoveryWorker {
    /// Worker with no thread behind it, for UI tests that feed snapshots
    /// through the registry directly.
    #[cfg(test)]
    pub(crate) fn idle() -> Self {
        let (_tx, rx) = sync_channel(4);
        let (wake, _) = sync_channel(4);
        Self {
            rx,
            want: Arc::default(),
            codex: Arc::default(),
            wake,
            _watcher: None,
            alive: Arc::new(AtomicBool::new(true)),
        }
    }

    /// Everything queued since the last call, without blocking.
    pub(crate) fn drain(&self) -> Drained {
        let mut out = Drained::default();
        while let Ok(u) = self.rx.try_recv() {
            match u {
                Update::Sessions(s) => out.sessions = Some(s),
                Update::Codex(s) => out.codex = Some(s),
                Update::Transcript(p, e) => out.transcript = Some((p, e)),
                Update::Land(l) => out.land = Some(l),
                Update::TmuxMouseOff => out.tmux_mouse_off = true,
            }
        }
        out
    }

    /// Block (up to `timeout`) for the first session snapshot, so the
    /// first frame isn't empty.
    pub(crate) fn first_sessions(&self, timeout: Duration) -> Option<Vec<DiscoverySnapshot>> {
        let deadline = std::time::Instant::now() + timeout;
        while let Some(left) = deadline.checked_duration_since(std::time::Instant::now()) {
            match self.rx.recv_timeout(left) {
                Ok(Update::Sessions(s)) => return Some(s),
                Ok(_) => continue,
                Err(_) => return None,
            }
        }
        None
    }

    pub(crate) fn want_codex(&self, key: Option<&str>) {
        if let Ok(mut want) = self.codex.lock() {
            if want.as_deref() != key {
                *want = key.map(str::to_owned);
                let _ = self.wake.try_send(());
            }
        }
    }

    /// Follow this transcript (or none) from the next scan on.
    pub(crate) fn want_transcript(&self, path: Option<PathBuf>) {
        let changed = self.want.lock().map(|mut w| std::mem::replace(&mut *w, path.clone()) != path).unwrap_or(false);
        if changed {
            let _ = self.wake.try_send(());
        }
    }

    /// False once the worker thread caught a panic on its way down.
    /// The UI uses this to warn in the footer — without it, a
    /// dead worker just looks like an idle one.
    pub(crate) fn is_alive(&self) -> bool {
        self.alive.load(Ordering::Acquire)
    }
}

// Drop is implicit: the receiver's drop causes the worker's next
// `tx.send` to fail, which it interprets as "exit". We don't `join`
// the thread because the worker may still be inside a discovery scan;
// the OS will reap it when the process exits.

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn mouse_check_waits_then_repeats_every_six_hours() {
        let start = std::time::Instant::now();
        let mut next = start + MOUSE_FIRST;
        assert!(!mouse_check_due(start, &mut next));
        assert!(mouse_check_due(start + MOUSE_FIRST, &mut next));
        assert!(!mouse_check_due(start + MOUSE_FIRST + Duration::from_secs(60), &mut next));
        assert!(mouse_check_due(start + MOUSE_FIRST + MOUSE_EVERY, &mut next));
    }
}
