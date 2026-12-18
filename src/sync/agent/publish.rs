//! What this device tells others: its full state, the part peers may
//! see, local.json for a viewing TUI, the notify book, and the
//! notifications a new state calls for. Below `Share::Full` peers get no
//! Claude sessions or prompts, only read-only previews.

use std::collections::{BTreeSet, HashMap, HashSet};
use std::path::Path;
use std::time::{Duration, Instant};

use nostr_sdk::prelude::PublicKey;

use super::previews::{one_line, valid_id, ASSISTANT, MAX_LINE, MAX_NAME, MAX_PROJECT, YOU};
use super::{away_flag, local_file, Agent, PeerView};
use crate::detect::codex::Activity;
use crate::notify::{self, Alert, Click};
use crate::notify::{NotifyBook, NotifyPrefs};
use crate::state::session::DiscoverySnapshot;
use crate::sync::fleet::Share;
use crate::sync::inject;
use crate::sync::protocol::{self, Body, DeviceState, Envelope, RemoteSession, SessionPreview};

const HEARTBEAT: Duration = Duration::from_secs(60);

const MIN_GAP: Duration = Duration::from_secs(2);

/// Which notifications a new state calls for. A device's first state only
/// primes: nothing that was already waiting notifies again on restart.
#[derive(Default)]
pub(super) struct Alerts {
    /// Last state label per (device, session).
    last: HashMap<(String, String), String>,
    /// Prompts already notified about, per (device, request).
    told: HashSet<(String, String)>,
    primed: HashSet<String>,
    /// (device, session) a focused nerve on this device has open: its
    /// finished turns don't notify here. From `Request::Viewing`.
    pub(super) viewing: Option<(String, String)>,
}

impl Alerts {
    /// `asks`: each approval in `state` and what it asks, in words.
    fn update(
        &mut self,
        device: &str,
        state: &DeviceState,
        asks: &[(String, String)],
        me: &str,
        prefs: &NotifyPrefs,
    ) -> Vec<(Alert, String, String)> {
        let first = self.primed.insert(device.to_string());
        let attention = prefs.attention_on(me) && !first;
        let mut due = Vec::new();
        let project = |sid: &str| {
            state
                .sessions
                .iter()
                .find(|s| s.id == sid)
                .map(|s| Path::new(&s.cwd).file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_default())
                .unwrap_or_default()
        };
        for r in &state.requests {
            if self.told.insert((device.to_string(), r.id.clone())) && attention {
                let (alert, what) = match r.questions.first() {
                    Some(q) if r.kind == "question" => (Alert::Question, q.question.clone()),
                    _ => (Alert::Permission, format!("{} {}", r.tool, r.summary)),
                };
                due.push((alert, r.session.clone(), format!("{}: {what}", project(&r.session))));
            }
        }
        for (id, what) in asks {
            if self.told.insert((device.to_string(), id.clone())) && attention {
                due.push((Alert::Request, id.clone(), what.clone()));
            }
        }
        self.told.retain(|(d, id)| {
            d != device || state.requests.iter().any(|r| r.id == *id) || asks.iter().any(|(a, _)| a == id)
        });
        let busy = |label: &str| label == "Processing" || label.starts_with("Tool");
        for s in &state.sessions {
            let prev = self.last.insert((device.to_string(), s.id.clone()), s.state.clone());
            let Some(prev) = prev.filter(|p| *p != s.state) else { continue };
            let asking = state.requests.iter().any(|r| r.session == s.id);
            let name = project(&s.id);
            let why = s.waiting_for.clone();
            match s.state.as_str() {
                "Waiting" if attention && !asking => {
                    due.push((
                        Alert::waiting(why.as_deref()),
                        s.id.clone(),
                        format!("{name}: {}", why.unwrap_or_else(|| "Needs input".into())),
                    ));
                }
                "Error" if attention => {
                    due.push((
                        Alert::Failed,
                        s.id.clone(),
                        format!("{name}: {}", why.unwrap_or_else(|| "Stopped with an error".into())),
                    ));
                }
                "Idle"
                    if busy(&prev)
                        && notify::tell_finished(
                            &s.notify,
                            me,
                            self.viewing.as_ref().is_some_and(|(d, sid)| d == device && *sid == s.id),
                        ) =>
                {
                    due.push((Alert::Finished, s.id.clone(), format!("{name}: {}", s.name)));
                }
                _ => {}
            }
        }
        self.last.retain(|(d, sid), _| d != device || state.sessions.iter().any(|s| s.id == *sid));
        due
    }
}

/// A state as JSON without what ticks on every scan: the clock and the
/// ages. Counting those as a change would republish every 3 s while any
/// session is open.
fn fingerprint(state: &DeviceState) -> String {
    let mut fp = state.clone();
    fp.generated_at = 0;
    for s in &mut fp.sessions {
        s.active_age_secs = None;
    }
    serde_json::to_string(&fp).unwrap_or_default()
}

/// A peer's state older than this no longer vouches for which previews it
/// reads.
const FRESH_SECS: u64 = 180;

/// All Claude previews together, so they leave room in a state.
const CLAUDE_BYTES: usize = 32 * 1024;
/// A tool call's line in a tail (`LogEntry::ToolUse`).
const TOOL: &str = "▸ ";

/// Peers whose latest state, at most `FRESH_SECS` old, `reads` a preview
/// version. Silent, stale, older or newer peers get none.
fn readers(peers: &[PeerView], now: u64, reads: impl Fn(&DeviceState) -> bool) -> BTreeSet<String> {
    peers
        .iter()
        .filter(|p| p.state.as_ref().is_some_and(|s| reads(s) && now.abs_diff(s.generated_at) <= FRESH_SECS))
        .map(|p| p.name.clone())
        .collect()
}

/// A preview part of the publish fingerprint: who gets which previews, so
/// a new reader or a changed preview republishes. Empty when nobody
/// would get any.
fn preview_fingerprint<T: serde::Serialize>(tag: &str, readers: &BTreeSet<String>, previews: &[T]) -> String {
    if readers.is_empty() || previews.is_empty() {
        return String::new();
    }
    format!("\n{tag}:{}", serde_json::to_string(&(readers, previews)).unwrap_or_default())
}

/// Claude's `since` follows the scan clock, like the ages `fingerprint`
/// skips, so it alone never republishes.
fn claude_fingerprint(readers: &BTreeSet<String>, previews: &[SessionPreview]) -> String {
    if readers.is_empty() || previews.is_empty() {
        return String::new();
    }
    let steady: Vec<SessionPreview> = previews.iter().map(|p| SessionPreview { since: 0, ..p.clone() }).collect();
    preview_fingerprint("claude", readers, &steady)
}

/// Below `Full`, take the Claude sessions and prompts out of an already
/// private-filtered `state`, returning what `level` shares of them.
fn share_claude(state: &mut DeviceState, level: Share) -> Vec<SessionPreview> {
    if matches!(level, Share::Full) {
        return Vec::new();
    }
    let previews = claude_previews(&state.sessions, level, state.generated_at);
    state.sessions.clear();
    state.requests.clear();
    previews
}

/// Read-only previews: a bounded name, the project's basename, activity
/// and, with `Messages`, user and final answer lines. No path, tool,
/// question, cost or anything to act on.
fn claude_previews(sessions: &[RemoteSession], level: Share, now: u64) -> Vec<SessionPreview> {
    if !matches!(level, Share::Titles | Share::Messages) {
        return Vec::new();
    }
    let mut out = Vec::new();
    let mut used = 0;
    for s in sessions {
        if out.len() == protocol::MAX_PREVIEWS {
            break;
        }
        let Some(activity) = claude_activity(s) else { continue };
        if !valid_id(&s.id) {
            continue;
        }
        let p = SessionPreview {
            id: s.id.clone(),
            name: one_line(&s.name, MAX_NAME),
            project: Path::new(&s.cwd)
                .file_name()
                .map(|n| one_line(&n.to_string_lossy(), MAX_PROJECT))
                .unwrap_or_default(),
            activity,
            // NaN or negative ages count as 0 (`as` saturates).
            since: now.saturating_sub(s.active_age_secs.map_or(0, |a| a as u64)),
            tail: if matches!(level, Share::Messages) { claude_said(s) } else { Vec::new() },
        };
        let n = serde_json::to_vec(&p).map_or(usize::MAX, |v| v.len());
        if n > CLAUDE_BYTES - used {
            continue;
        }
        used += n;
        out.push(p);
    }
    out
}

/// A state label as Codex's activity; an ended session shows none.
fn claude_activity(s: &RemoteSession) -> Option<Activity> {
    Some(match s.state.as_str() {
        "Gone" => return None,
        "Processing" => Activity::Working,
        l if l.starts_with("Tool") => Activity::Working,
        "Waiting" if s.waiting_for.as_deref().is_some_and(|w| w.to_lowercase().contains("permission")) => {
            Activity::Permission
        }
        "Waiting" => Activity::Question,
        "Error" => Activity::Failed,
        _ => Activity::Idle,
    })
}

/// The tail's user lines and final answers (`tail_lines` marks them):
/// an answer a tool call follows, or still being written, is progress.
fn claude_said(s: &RemoteSession) -> Vec<String> {
    let busy = matches!(claude_activity(s), Some(Activity::Working));
    let mut out: Vec<String> = s
        .tail
        .iter()
        .enumerate()
        .filter(|(i, l)| {
            l.starts_with(YOU)
                || (l.starts_with(ASSISTANT) && s.tail.get(i + 1).map_or(!busy, |next| !next.starts_with(TOOL)))
        })
        .map(|(_, l)| one_line(l, MAX_LINE))
        .filter(|l| l.len() > YOU.len())
        .collect();
    out.drain(..out.len().saturating_sub(protocol::TAIL_LINES));
    out
}

/// The state for one group of peers, with the previews they read. One
/// past NIP-44's 64 KiB plaintext limit drops previews, Codex first, so
/// the state itself still arrives.
fn envelope(
    device: &str,
    state: &DeviceState,
    codex: Option<&[SessionPreview]>,
    claude: Option<&[SessionPreview]>,
) -> Envelope {
    let tries = [(codex, claude), (None, claude), (codex, None)];
    let count = if codex.is_some() && claude.is_some() { 3 } else { 1 };
    for (cx, cl) in tries.into_iter().take(count) {
        if cx.is_none() && cl.is_none() {
            break;
        }
        let mut s = state.clone();
        s.codex = cx.map(<[_]>::to_vec).unwrap_or_default();
        s.claude = cl.map(<[_]>::to_vec).unwrap_or_default();
        let env = Envelope::new(device, Body::State(Box::new(s)));
        if env.encode().len() <= u16::MAX as usize {
            return env;
        }
    }
    Envelope::new(device, Body::State(Box::new(state.clone())))
}

/// Transcript tail as display lines (the same parser the preview uses).
pub(super) fn tail_lines(transcript: &Path, n: usize) -> Vec<String> {
    crate::detect::jsonl::read_tail_entries(transcript, n)
        .iter()
        .map(|e| e.to_string().chars().take(240).collect())
        .collect()
}

impl Agent {
    /// Everything about this device, private sessions included; peers get
    /// `for_peers` of it.
    /// `panes`: tmux's panes, to tell which sessions take typed input.
    fn build_state(&self, panes: &[(String, String)]) -> DeviceState {
        let mods = self.hub.as_ref().map(|h| h.sessions()).unwrap_or_default();
        let mut ordered: Vec<&DiscoverySnapshot> = self.snapshots.iter().collect();
        // Stable order across publishes, so remote views don't reshuffle.
        ordered.sort_by(|a, b| a.cwd.cmp(&b.cwd).then_with(|| a.id.as_str().cmp(b.id.as_str())));
        let sessions = ordered
            .into_iter()
            .map(|s| RemoteSession {
                id: s.id.as_str().to_string(),
                name: s.name.as_str().to_string(),
                cwd: s.cwd.to_string_lossy().into_owned(),
                branch: s.branch.as_ref().map(|b| b.as_str().to_string()),
                state: s.detected_state.label(),
                waiting_for: s.waiting_for.as_ref().map(|w| w.as_str().to_string()),
                kind: format!("{:?}", s.kind).to_lowercase(),
                tool: s.current_tool.as_ref().map(|t| t.as_str().to_string()),
                cost_usd: crate::state::session::effective_cost(s.official.as_ref(), &s.usage),
                active_age_secs: s.activity_age_secs,
                injectable: mods.contains_key(s.id.as_str())
                    || (s.kind == crate::state::session::SessionKind::Terminal
                        && (s.tty.as_ref().is_some_and(|t| inject::pane_for_tty(panes, t.as_str()).is_some())
                            || cfg!(target_os = "macos"))),
                via_mod: mods.contains_key(s.id.as_str()),
                last_turn: mods.get(s.id.as_str()).and_then(|(_, t)| t.clone()),
                subagents: s
                    .jsonl_path
                    .as_deref()
                    .map(|p| crate::detect::jsonl::subagent_transcripts(p).len() as u32)
                    .unwrap_or(0),
                tail: s.jsonl_path.as_deref().map(|p| tail_lines(p, protocol::TAIL_LINES)).unwrap_or_default(),
                notify: self.book.finished_to(s.id.as_str()).iter().cloned().collect(),
            })
            .collect();
        DeviceState {
            device: self.ctx.fleet.device.clone(),
            host: crate::util::hostname(),
            os: std::env::consts::OS.into(),
            arch: std::env::consts::ARCH.into(),
            caps: self.caps.clone(),
            nerve_version: env!("CARGO_PKG_VERSION").into(),
            generated_at: crate::util::now_secs(),
            away: away_flag(&self.ctx.sync_dir).exists(),
            sessions,
            requests: {
                let mut r = self.mailbox.pending();
                if let Some(h) = &self.hub {
                    r.extend(h.pending());
                }
                r
            },
            runs: self.runs.values().map(|(r, _)| r.clone()).collect(),
            notify: self.book.prefs.clone(),
            folders: self.folder_statuses(),
            approvals: self.approvals.clone(),
            linked: self.peers.iter().map(|(_, k)| k.to_hex()).collect(),
            invite: self.invite.as_ref().filter(|(_, until)| crate::util::now_secs() < *until).map(|(c, _)| c.clone()),
            codex_version: protocol::CODEX_VERSION,
            claude_version: protocol::CLAUDE_VERSION,
            // Added per peer in `maybe_publish`, only for peers that read them.
            codex: Vec::new(),
            claude: Vec::new(),
        }
    }

    /// What peers may see: private sessions, and their prompts, stay here.
    /// A prompt from a session discovery hasn't seen yet counts as private.
    /// Below `Share::Full`, no Claude session or prompt either: the
    /// previews returned instead, for peers that read them.
    fn for_peers(&self, mut state: DeviceState) -> (DeviceState, Vec<SessionPreview>) {
        let visible: HashSet<&str> =
            self.snapshots.iter().filter(|s| !self.private(s)).map(|s| s.id.as_str()).collect();
        state.sessions.retain(|s| visible.contains(s.id.as_str()));
        state.requests.retain(|q| visible.contains(q.session.as_str()));
        let claude = share_claude(&mut state, self.ctx.fleet.share_claude);
        // A folder no member has said yes to yet syncs with nobody.
        state.folders.retain(|f| f.mine.as_ref().is_none_or(|v| v.held.len() < v.with.len()));
        for f in &mut state.folders {
            f.mine = None;
        }
        state.invite = None;
        (state, claude)
    }

    /// Long-lived: hand this device's full state to the view (and, through
    /// local.json, to a viewing TUI), and notify about what changed here.
    /// Viewer: read what the long-lived agent wrote.
    fn show_local(&mut self, state: &DeviceState) {
        let fp = fingerprint(state);
        if fp != self.local_fp {
            if let Err(e) =
                std::fs::write(local_file(&self.ctx.sync_dir), serde_json::to_string(state).unwrap_or_default())
            {
                self.note(format!("could not write local.json: {e}"));
            }
            self.local_fp = fp;
        }
        let me = self.ctx.fleet.device.clone();
        self.alert(&me, state);
        if let Ok(mut v) = self.view.lock() {
            v.local = Some(state.clone());
        }
    }

    fn read_local(&mut self) {
        let path = local_file(&self.ctx.sync_dir);
        let m = std::fs::metadata(&path).and_then(|m| m.modified()).ok();
        if m.is_none() || m == self.local_mtime {
            return;
        }
        self.local_mtime = m;
        let state = std::fs::read_to_string(&path).ok().and_then(|s| serde_json::from_str::<DeviceState>(&s).ok());
        if let Ok(mut v) = self.view.lock() {
            v.local = state;
        }
    }

    /// Pick up notify.toml when the long-lived agent (or a hand) changed it.
    pub(super) fn reload_book(&mut self) {
        let dir = self.ctx.paths.config_dir();
        let m = std::fs::metadata(NotifyBook::file(dir)).and_then(|m| m.modified()).ok();
        if m == self.book_mtime {
            return;
        }
        self.book_mtime = m;
        self.book = NotifyBook::load(dir);
        if let Ok(mut v) = self.view.lock() {
            v.notify = self.book.clone();
        }
    }

    pub(super) fn save_book(&mut self) {
        let dir = self.ctx.paths.config_dir();
        if let Err(e) = self.book.save(dir) {
            self.note(format!("could not save notify.toml: {e}"));
        }
        self.book_mtime = std::fs::metadata(NotifyBook::file(dir)).and_then(|m| m.modified()).ok();
        if let Ok(mut v) = self.view.lock() {
            v.notify = self.book.clone();
        }
    }

    /// Show the notifications `device`'s new state calls for here.
    pub(super) fn alert(&mut self, device: &str, state: &DeviceState) {
        let Some(notifier) = &self.ctx.notifier else { return };
        let me = &self.ctx.fleet.device;
        let asks: Vec<(String, String)> = state
            .approvals
            .iter()
            .map(|a| {
                let asker = PublicKey::parse(&a.from)
                    .ok()
                    .and_then(|k| self.peer_name(&k))
                    .unwrap_or_else(|| "A device".into());
                (a.id.clone(), crate::util::sanitize::clean(a.describe(&asker, device).0))
            })
            .collect();
        let due = self.alerts.update(device, state, &asks, me, &self.book.prefs);
        if due.is_empty() {
            return;
        }
        let focus = std::fs::read_to_string(self.ctx.paths.focus_file()).ok().and_then(|s| s.trim().parse().ok());
        for (alert, session, body) in due {
            let click = Click { device: device.to_string(), session, focus: focus.clone() };
            notifier.send(&alert.title(device), &body, &click);
        }
    }

    /// Long-lived only: a viewer reads local.json, so one device never has
    /// two publishers.
    pub(super) async fn maybe_publish(&mut self) {
        if !self.ctx.long_lived() {
            self.read_local();
            return;
        }
        if self.last_build.is_some_and(|t| t.elapsed() < MIN_GAP) && !self.publish_now {
            return;
        }
        self.last_build = Some(Instant::now());
        // tmux is a process to spawn: not on the loop the mod socket shares.
        let panes = tokio::task::spawn_blocking(inject::tmux_panes).await.unwrap_or_default();
        let full = self.build_state(&panes);
        self.show_local(&full);
        if self.peers.is_empty() {
            self.publish_now = false;
            return;
        }
        let (state, claude) = self.for_peers(full);
        // Previews ride only to peers that said they read them, and never
        // into local.json or alerts (`full` stays without them).
        let codex = if matches!(self.ctx.fleet.share_codex, Share::Off) {
            Vec::new()
        } else {
            self.hub.as_ref().and_then(|h| h.codex.lock().ok()).map(|p| p.visible(&self.ctx.fleet)).unwrap_or_default()
        };
        let (codex_readers, claude_readers) = if codex.is_empty() && claude.is_empty() {
            Default::default()
        } else {
            let now = crate::util::now_secs();
            self.view
                .lock()
                .map(|v| {
                    let pick = |on: bool, reads: fn(&DeviceState) -> bool| {
                        if on {
                            readers(&v.peers, now, reads)
                        } else {
                            BTreeSet::new()
                        }
                    };
                    (
                        pick(!codex.is_empty(), |s| s.codex_version == protocol::CODEX_VERSION),
                        pick(!claude.is_empty(), |s| s.claude_version == protocol::CLAUDE_VERSION),
                    )
                })
                .unwrap_or_default()
        };
        let fp = fingerprint(&state)
            + &preview_fingerprint("codex", &codex_readers, &codex)
            + &claude_fingerprint(&claude_readers, &claude);
        let changed = self.last_state.as_deref() != Some(fp.as_str());
        let due = self.last_publish.is_none_or(|t| t.elapsed() >= HEARTBEAT);
        if !(changed || due || self.publish_now) {
            return;
        }
        self.publish_now = false;
        self.last_publish = Some(Instant::now());
        let device = self.ctx.fleet.device.clone();
        // One envelope per kind of reader, built when first needed.
        let mut envelopes: HashMap<(bool, bool), Envelope> = HashMap::new();
        for (name, pk) in self.peers.clone() {
            let reads = (codex_readers.contains(&name), claude_readers.contains(&name));
            let env = envelopes.entry(reads).or_insert_with(|| {
                envelope(&device, &state, reads.0.then_some(codex.as_slice()), reads.1.then_some(claude.as_slice()))
            });
            if let Err(e) = self.t.put_state(&pk, env).await {
                self.note(format!("publish to {name} failed: {e}"));
            }
        }
        self.last_state = Some(fp);
    }
}

#[cfg(test)]
mod tests {
    use super::super::previews::MAX_ID;
    use super::*;

    fn peer(name: &str, state: Option<(u8, u64)>) -> PeerView {
        PeerView {
            name: name.into(),
            state: state.map(|(codex_version, generated_at)| DeviceState {
                codex_version,
                generated_at,
                ..Default::default()
            }),
            ..Default::default()
        }
    }

    fn codex_v1(s: &DeviceState) -> bool {
        s.codex_version == protocol::CODEX_VERSION
    }

    fn claude_v1(s: &DeviceState) -> bool {
        s.claude_version == protocol::CLAUDE_VERSION
    }

    #[test]
    fn only_fresh_v1_peers_read_codex_previews() {
        let now = 10_000;
        let peers = [
            peer("v1", Some((1, now - 30))),
            peer("edge", Some((1, now - FRESH_SECS))),
            peer("ahead", Some((1, now + 5))),
            peer("stale", Some((1, now - FRESH_SECS - 1))),
            peer("old", Some((0, now))),
            peer("future", Some((2, now))),
            peer("silent", None),
        ];
        let got: Vec<String> = readers(&peers, now, codex_v1).into_iter().collect();
        assert_eq!(got, ["ahead", "edge", "v1"]);
    }

    #[test]
    fn claude_readers_are_independent_of_codex() {
        let now = 10_000;
        let with = |name: &str, codex: u8, claude: u8, at: u64| PeerView {
            name: name.into(),
            state: Some(DeviceState {
                codex_version: codex,
                claude_version: claude,
                generated_at: at,
                ..Default::default()
            }),
            ..Default::default()
        };
        let peers = [
            with("claude", 0, 1, now),
            with("codex", 1, 0, now),
            with("both", 1, 1, now - FRESH_SECS),
            with("stale", 1, 1, now - FRESH_SECS - 1),
            with("future", 0, 2, now),
        ];
        let got: Vec<String> = readers(&peers, now, claude_v1).into_iter().collect();
        assert_eq!(got, ["both", "claude"]);
        let got: Vec<String> = readers(&peers, now, codex_v1).into_iter().collect();
        assert_eq!(got, ["both", "codex"]);
    }

    #[test]
    fn preview_fingerprint_follows_readers_and_previews() {
        let none = BTreeSet::new();
        let one: BTreeSet<String> = ["pi".to_string()].into();
        let two: BTreeSet<String> = ["mac".to_string(), "pi".to_string()].into();
        assert!(preview_fingerprint("codex", &none, &["a"]).is_empty(), "no reader: nothing to send");
        assert!(preview_fingerprint::<&str>("codex", &one, &[]).is_empty(), "sharing off sends nothing");
        let base = preview_fingerprint("codex", &one, &["a"]);
        assert!(!base.is_empty());
        assert_ne!(base, preview_fingerprint("codex", &two, &["a"]), "a new reader must get them");
        assert_ne!(base, preview_fingerprint("codex", &one, &["b"]), "a changed preview republishes");
        assert_ne!(base, preview_fingerprint("claude", &one, &["a"]), "kinds don't alias");
        assert_eq!(base, preview_fingerprint("codex", &one, &["a"]));
    }

    fn session(id: &str, state: &str, tail: &[&str]) -> RemoteSession {
        RemoteSession {
            id: id.into(),
            name: "Fix\nbilling".into(),
            cwd: "/home/u/secret-root/billing".into(),
            branch: Some("main".into()),
            state: state.into(),
            waiting_for: Some("Which plan?".into()),
            kind: "terminal".into(),
            tool: Some("Bash".into()),
            cost_usd: 1.5,
            active_age_secs: Some(10.0),
            injectable: true,
            tail: tail.iter().map(|l| l.to_string()).collect(),
            notify: vec!["mac".into()],
            ..Default::default()
        }
    }

    fn shared(level: Share) -> (DeviceState, Vec<SessionPreview>) {
        let mut state = DeviceState {
            generated_at: 1_000,
            sessions: vec![session(
                "s1",
                "Idle",
                &["› ship it", "● Running tests", "▸ Bash cargo test", "  ⎿ ok passed", "● Shipped", "✓ turn done"],
            )],
            requests: vec![protocol::PendingRequest { id: "r".into(), session: "s1".into(), ..Default::default() }],
            ..Default::default()
        };
        let previews = share_claude(&mut state, level);
        (state, previews)
    }

    #[test]
    fn full_claude_sharing_is_unchanged() {
        let (state, previews) = shared(Share::Full);
        assert!(previews.is_empty());
        assert_eq!((state.sessions.len(), state.requests.len()), (1, 1));
    }

    #[test]
    fn below_full_peers_get_no_claude_sessions_or_prompts() {
        for level in [Share::Off, Share::Titles, Share::Messages] {
            let (state, previews) = shared(level);
            assert!(state.sessions.is_empty() && state.requests.is_empty(), "{level:?}");
            assert_eq!(previews.len(), usize::from(!matches!(level, Share::Off)), "{level:?}");
        }
        let (_, titles) = shared(Share::Titles);
        assert_eq!(
            (titles[0].id.as_str(), titles[0].name.as_str(), titles[0].project.as_str()),
            ("s1", "Fix billing", "billing")
        );
        assert_eq!((titles[0].activity, titles[0].since), (Activity::Idle, 990));
        assert!(titles[0].tail.is_empty(), "titles carry no text");
        let (_, msgs) = shared(Share::Messages);
        assert_eq!(msgs[0].tail, ["› ship it", "● Shipped"], "only prompts and final answers");
        let wire = serde_json::to_string(&msgs).unwrap();
        for leak in ["secret-root", "cargo", "Bash", "Which plan", "1.5", "main", "mac"] {
            assert!(!wire.contains(leak), "{leak} in {wire}");
        }
    }

    #[test]
    fn claude_previews_are_bounded() {
        let long = format!("› {}", "é".repeat(400));
        let mut sessions: Vec<RemoteSession> =
            (0..30).map(|i| session(&format!("s{i}"), "Processing", &[&long, "● partial"])).collect();
        sessions[0].id = "bad id;rm".into();
        sessions[1].id = "x".repeat(MAX_ID + 1);
        sessions[2].state = "Gone".into();
        sessions[3].name = "n".repeat(1000);
        let v = claude_previews(&sessions, Share::Messages, 100);
        assert_eq!(v.len(), protocol::MAX_PREVIEWS);
        assert!(v.iter().all(|p| p.id.starts_with('s') && p.id.len() <= MAX_ID));
        assert_eq!(v[0].id, "s3", "unsafe, oversized and ended sessions are skipped");
        assert!(v[0].name.len() <= MAX_NAME);
        assert!(v.iter().all(|p| p.activity == Activity::Working));
        assert!(v.iter().all(|p| p.tail.len() == 1 && p.tail[0].len() <= MAX_LINE), "answer still being written");
        assert!(serde_json::to_vec(&v).unwrap().len() <= CLAUDE_BYTES + v.len() + 2);
        let many: Vec<String> = (0..20).map(|i| format!("› {i}")).collect();
        let lines: Vec<&str> = many.iter().map(String::as_str).collect();
        let v = claude_previews(&[session("s", "Idle", &lines)], Share::Messages, 0);
        assert_eq!(v[0].tail.len(), protocol::TAIL_LINES);
        assert_eq!(v[0].tail.last().map(String::as_str), Some("› 19"));
        assert!(claude_previews(&sessions, Share::Off, 0).is_empty());
        assert!(claude_previews(&sessions, Share::Full, 0).is_empty());
    }

    #[test]
    fn claude_activity_maps_every_label() {
        let mut s = session("s", "Waiting", &[]);
        s.waiting_for = Some("Permission prompt".into());
        assert_eq!(claude_activity(&s), Some(Activity::Permission));
        s.waiting_for = None;
        assert_eq!(claude_activity(&s), Some(Activity::Question));
        for (label, want) in [
            ("Processing", Some(Activity::Working)),
            ("Tool: Bash", Some(Activity::Working)),
            ("Error", Some(Activity::Failed)),
            ("Idle", Some(Activity::Idle)),
            ("Dormant", Some(Activity::Idle)),
            ("Gone", None),
        ] {
            s.state = label.into();
            assert_eq!(claude_activity(&s), want, "{label}");
        }
    }

    #[test]
    fn claude_fingerprint_ignores_the_ticking_since() {
        let one: BTreeSet<String> = ["pi".to_string()].into();
        let (_, mut v) = shared(Share::Messages);
        let base = claude_fingerprint(&one, &v);
        assert!(!base.is_empty());
        assert!(claude_fingerprint(&BTreeSet::new(), &v).is_empty());
        v[0].since += 3;
        assert_eq!(base, claude_fingerprint(&one, &v));
        v[0].activity = Activity::Working;
        assert_ne!(base, claude_fingerprint(&one, &v));
    }

    fn preview(id: &str, bytes: usize) -> SessionPreview {
        SessionPreview {
            id: id.into(),
            name: String::new(),
            project: String::new(),
            activity: Activity::Idle,
            since: 0,
            tail: vec!["x".repeat(bytes)],
        }
    }

    #[test]
    fn previews_never_crowd_a_state_out_of_the_plaintext_limit() {
        let state = DeviceState { device: "mac".into(), ..Default::default() };
        let read = |env: &Envelope| match &env.body {
            Body::State(s) => (s.codex.len(), s.claude.len()),
            _ => panic!(),
        };
        let small = [preview("a", 10)];
        let big = [preview("b", 40_000)];
        assert_eq!(read(&envelope("mac", &state, None, None)), (0, 0));
        assert_eq!(read(&envelope("mac", &state, Some(&small), Some(&small))), (1, 1));
        assert_eq!(read(&envelope("mac", &state, Some(&big), Some(&big))), (0, 1), "Codex goes first");
        assert_eq!(read(&envelope("mac", &state, Some(&small), Some(&[preview("c", 70_000)]))), (1, 0));
        assert_eq!(read(&envelope("mac", &state, None, Some(&[preview("c", 70_000)]))), (0, 0));
    }

    #[test]
    fn another_devices_state_does_not_renotify_a_question_here() {
        let prefs = NotifyPrefs::default();
        let mut mac = DeviceState::default();
        mac.requests.push(protocol::PendingRequest {
            id: "ad71".into(),
            session: "s1".into(),
            kind: "question".into(),
            ..Default::default()
        });
        let pi = DeviceState::default();
        let mut alerts = Alerts::default();
        alerts.update("pi", &pi, &[], "mac", &prefs);
        alerts.update("mac", &DeviceState::default(), &[], "mac", &prefs);
        assert_eq!(alerts.update("mac", &mac, &[], "mac", &prefs).len(), 1, "a new question notifies");
        alerts.update("pi", &pi, &[], "mac", &prefs);
        assert!(alerts.update("mac", &mac, &[], "mac", &prefs).is_empty(), "pi's state must not reset it");
        assert!(alerts.update("mac", &mac, &[("ap1".into(), "join".into())], "mac", &prefs).len() == 1);
        alerts.update("pi", &pi, &[], "mac", &prefs);
        assert!(alerts.update("mac", &mac, &[("ap1".into(), "join".into())], "mac", &prefs).is_empty());
    }
}
