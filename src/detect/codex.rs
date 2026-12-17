//! Observe live local Codex writers and, when available, one app server.
//! Never start or resume threads or infer liveness from saved history.
mod actions;
mod rpc;
mod writers;

use super::process::ProcessTable;
#[cfg(test)]
pub(crate) use actions::{channel, Request};
pub(crate) use actions::{valid_name, Command, Controls, Outcome, Target};
pub(crate) use writers::Terminal;
use writers::Writers;

use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

use anyhow::{Context, Result};
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use tokio::sync::watch;
use tokio::time::{sleep, sleep_until, timeout, Instant};

use crate::state::session::Said;
use crate::util::{now_secs, sanitize::Sanitised};
use rpc::Client;

const MAX_THREADS: usize = 256;
const MAX_TEXT: usize = 16 * 1024;
const MAX_CHAT: usize = 128 * 1024;
const REFRESH: Duration = Duration::from_secs(60);

pub(crate) fn home() -> Option<PathBuf> {
    std::env::var_os("CODEX_HOME")
        .map(PathBuf::from)
        .filter(|p| p.is_absolute())
        .or_else(|| dirs::home_dir().map(|h| h.join(".codex")))
}

pub(crate) enum Source {
    Auto(PathBuf),
    Pinned(PathBuf),
    Off,
}

const DEFAULT_SOCKET: &str = "app-server-control/app-server-control.sock";

impl Source {
    pub(crate) fn from_config(config: &crate::config::CodexConfig) -> Self {
        if !config.enabled {
            return Self::Off;
        }
        match config.socket.as_deref() {
            Some("default") => home().map(|h| Self::Pinned(h.join(DEFAULT_SOCKET))).unwrap_or(Self::Off),
            Some(path) => Self::Pinned(crate::paths::untilde(Sanitised::new(path).as_str())),
            None => home().map(Self::Auto).unwrap_or(Self::Off),
        }
    }

    /// One-shot discovery reuses Claude's process table. A missing or stale
    /// socket in automatic mode is normal, not a CLI diagnostic.
    pub(crate) fn list(&self, table: &ProcessTable) -> Option<Vec<Thread>> {
        match self {
            Self::Off => None,
            Self::Pinned(path) => Some(discover(path).unwrap_or_else(|_| {
                eprintln!("nerve: Codex unavailable; check [codex].socket and the running app server");
                Vec::new()
            })),
            Self::Auto(root) => {
                let mut writers = Writers::default();
                let socket = writers.refresh(table, root);
                if socket.is_none() && writers.is_empty() {
                    return None;
                }
                let mut snapshot = Snapshot::default();
                if let Some(threads) = socket.and_then(|path| discover(&path).ok()) {
                    snapshot.threads = threads.into();
                }
                writers.add_to(&mut snapshot, None);
                (!snapshot.threads.is_empty()).then(|| snapshot.threads.to_vec())
            }
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub(crate) enum Activity {
    Working,
    Permission,
    Question,
    Idle,
    Failed,
    Interrupted,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub(crate) struct Thread {
    pub(crate) id: Sanitised,
    pub(crate) name: Sanitised,
    pub(crate) cwd: Sanitised,
    pub(crate) model: Option<Sanitised>,
    pub(crate) branch: Option<Sanitised>,
    pub(crate) activity: Activity,
    pub(crate) since: u64,
    #[serde(skip)]
    pub(crate) completed: bool,
    /// The rollout was created by the interactive CLI, not exec or a server.
    #[serde(skip)]
    pub(crate) cli: bool,
    /// Only a real owner title, never a prompt or rollout fallback, may travel.
    #[serde(skip)]
    pub(crate) named: bool,
    /// The owner's metadata allows direct actions on this thread.
    #[serde(skip)]
    pub(crate) direct: bool,
}

fn id(v: &Value) -> Option<String> {
    let raw = v.as_str()?;
    (crate::util::is_safe(raw) && raw.len() <= 128).then(|| Sanitised::new(raw).into_string())
}

// Cap by bytes without splitting UTF-8. Avoid retaining a large allocation
// when only a short prefix of an externally supplied value is wanted.
fn text(raw: &str, limit: usize) -> Sanitised {
    if raw.len() <= limit {
        return Sanitised::new(raw);
    }
    if limit < '…'.len_utf8() {
        return Sanitised::default();
    }
    let mut n = limit - '…'.len_utf8();
    while !raw.is_char_boundary(n) {
        n -= 1;
    }
    Sanitised::new(format!("{}…", &raw[..n]))
}

fn field(v: &Value, limit: usize) -> Option<Sanitised> {
    let line = v.as_str()?.split(['\n', '\r']).next()?.trim();
    (!line.is_empty()).then(|| text(line, limit))
}

/// An internal helper is not another conversation in the user's inbox.
/// Codex 0.178 runs its title generator as a top-level ephemeral thread
/// that looks like a CLI one; only its exact threadSource tells it apart.
fn helper(t: &Value) -> bool {
    let origin = &t["threadSource"];
    t["source"].get("subAgent").is_some()
        || t["source"].get("subagent").is_some()
        || !t["parentThreadId"].is_null()
        || origin == "subagent"
        || origin == "thread_title"
}

fn metadata(t: &Value, expected: &str) -> Option<Thread> {
    if t["id"] != expected || helper(t) {
        return None;
    }
    let status = &t["status"];
    let flags = status["activeFlags"].as_array();
    let has = |name: &str| flags.is_some_and(|f| f.iter().any(|s| s == name));
    let activity = match status["type"].as_str()? {
        "active" if has("waitingOnApproval") => Activity::Permission,
        "active" if has("waitingOnUserInput") => Activity::Question,
        "active" => Activity::Working,
        "idle" => Activity::Idle,
        "systemError" => Activity::Failed,
        _ => return None, // notLoaded, including a readable but closed history
    };
    let name = field(&t["name"], 240);
    let named = name.is_some();
    let name = name
        .or_else(|| field(&t["preview"], 240))
        .unwrap_or_else(|| Sanitised::new(format!("Codex · {}", &expected[..expected.len().min(8)])));
    Some(Thread {
        id: Sanitised::new(expected),
        name,
        cwd: field(&t["cwd"], 4096).unwrap_or_default(),
        model: field(&t["model"], 80),
        branch: field(&t["gitInfo"]["branch"], 160),
        activity,
        since: t["updatedAt"].as_u64().unwrap_or_else(now_secs),
        completed: false,
        cli: false,
        named,
        direct: actions::eligible(t),
    })
}

type Roster = BTreeMap<String, Thread>;

/// Runtime idle is not a result. Read only the latest turn's status, with no
/// item bodies. An unsupported method, no turns or an unknown status is
/// plain idle, never a completion. A server error or a turn still in
/// progress is retried once, then None: unknown for now. Transport errors
/// propagate.
async fn settle(c: &mut Client, key: &str) -> Result<Option<(Activity, bool)>> {
    let params = json!({"threadId":key,"limit":1,"sortDirection":"desc","itemsView":"notLoaded"});
    for _ in 0..2 {
        let Some(page) = c.call("thread/turns/list", params.clone()).await? else {
            if c.error == Some(-32601) {
                return Ok(Some((Activity::Idle, false)));
            }
            continue;
        };
        return Ok(Some(match page["data"][0]["status"].as_str() {
            Some("inProgress") => continue,
            Some("failed") => (Activity::Failed, false),
            Some("interrupted") => (Activity::Interrupted, false),
            Some("completed") => (Activity::Idle, true),
            _ => (Activity::Idle, false),
        }));
    }
    Ok(None)
}

/// Refresh membership on change, but re-read metadata only for new/dirty
/// IDs between full reconciliations. A closed thread can race thread/read.
async fn reconcile(c: &mut Client, old: &Roster, full: bool) -> Result<Roster> {
    let dirty = std::mem::take(&mut c.dirty);
    if full {
        c.hidden.clear();
    }
    let mut loaded = BTreeSet::new();
    let mut cursor = None;
    for _ in 0..16 {
        let page = c.call("thread/loaded/list", json!({"cursor":cursor,"limit":64})).await?.context("no live list")?;
        loaded.extend(
            page["data"].as_array().context("bad live list")?.iter().filter_map(id).take(MAX_THREADS - loaded.len()),
        );
        cursor = page["nextCursor"].as_str().map(Sanitised::new);
        if cursor.is_none() || loaded.len() == MAX_THREADS {
            break;
        }
    }
    let active = |a: Activity| matches!(a, Activity::Working | Activity::Question | Activity::Permission);
    let mut next = Roster::new();
    // A confirmed helper is not re-read until it leaves the live set, closes
    // or starts again, or the next full reconciliation rechecks it.
    c.hidden.retain(|k| loaded.contains(k));
    for key in loaded {
        if c.hidden.contains(&key) {
            continue;
        }
        let prev = old.get(&key);
        if let Some(t) = prev.filter(|_| !full && !dirty.contains(&key)) {
            next.insert(key, t.clone());
            continue;
        }
        let Some(data) = c.call("thread/read", json!({"threadId":key,"includeTurns":false})).await? else {
            // Still listed as loaded: keep what was known rather than drop it.
            if let Some(t) = prev {
                next.insert(key, t.clone());
            }
            continue;
        };
        let Some(mut t) = metadata(&data["thread"], &key) else {
            // Cache only a live helper with this exact ID, never notLoaded,
            // an unknown status or a mismatched reply: those are read again.
            let v = &data["thread"];
            let live = matches!(v["status"]["type"].as_str(), Some("active" | "idle" | "systemError"));
            // A close or restart can arrive while thread/read is in flight.
            // At capacity a restart might have been dropped, so recheck too.
            if v["id"] == key && live && helper(v) && c.dirty.len() < MAX_THREADS && !c.dirty.contains(&key) {
                c.hidden.insert(key);
            }
            continue;
        };
        let stamp = data["thread"]["updatedAt"].as_u64();
        let retry = c.unsettled.get(&key).copied();
        let was_active = prev.is_some_and(|p| active(p.activity)) || retry == Some(true);
        if t.activity == Activity::Failed {
            // systemError: not a turn outcome, so look up the next idle anyway.
            c.unsettled.insert(key.clone(), false);
        }
        if t.activity == Activity::Idle {
            // An idle-like outcome's `since` is the server's stamp, never a
            // time nerve chose, so an unchanged stamp means a settled outcome.
            // An unknown one is retried at the next full reconciliation; a
            // system error clearing with the same stamp is looked up at once.
            let pending = retry.is_some() && (full || prev.is_some_and(|p| p.activity != Activity::Idle));
            if let Some(p) = prev.filter(|p| !pending && !active(p.activity) && stamp.is_none_or(|s| s == p.since)) {
                (t.activity, t.completed, t.since) = (p.activity, p.completed, p.since);
            } else if let Some((activity, completed)) = settle(c, &key).await? {
                c.unsettled.remove(&key);
                t.activity = activity;
                // Only a turn seen running is news; an earlier one is history.
                t.completed = completed && was_active;
            } else {
                c.unsettled.insert(key.clone(), was_active);
            }
        } else if let Some(p) = prev.filter(|p| p.activity == t.activity) {
            if active(t.activity) || stamp.is_none() {
                t.since = p.since;
            }
        } else if prev.is_some() && active(t.activity) {
            t.since = now_secs();
        }
        next.insert(key, t);
    }
    c.unsettled.retain(|k, _| next.get(k).is_some_and(|t| !active(t.activity)));
    Ok(next)
}

fn first_line(v: &Value) -> &str {
    v.as_str().unwrap_or_default().lines().next().unwrap_or_default()
}

/// Only extract explicitly supported visible content. No reasoning, command
/// output, patches, images, tool arguments or raw protocol dumps.
fn item(v: &Value, budget: &mut usize) -> Option<Said> {
    let limit = MAX_TEXT.min(*budget);
    if limit < 16 {
        return None;
    }
    let tool = |label: &str, detail: &str| {
        let status = v["status"].as_str();
        let exit = v["exitCode"].as_i64().filter(|&n| n != 0);
        let (prefix, suffix) = match status {
            Some("declined") => ("Declined: ", String::new()),
            _ if status == Some("failed") || exit.is_some() => {
                ("Failed: ", exit.map(|n| format!(" (exit {n})")).unwrap_or_default())
            }
            Some("inProgress") => ("", " (running)".into()),
            _ => ("", String::new()),
        };
        // Keep status visible even when shortening a long command.
        let room = limit.min(512);
        let overhead = prefix.len() + label.len() + 1 + suffix.len();
        let detail = text(detail, room.saturating_sub(overhead));
        let summary = text(&format!("{prefix}{label} {detail}{suffix}"), room).into_string();
        if prefix.is_empty() {
            Said::Tool(summary)
        } else {
            Said::Failure(summary)
        }
    };
    let said = match v["type"].as_str()? {
        "userMessage" | "UserMessage" | "AgentMessage" => {
            let mut buf = String::new();
            for part in v["content"].as_array()? {
                if matches!(part["type"].as_str(), Some("text" | "Text")) {
                    if !buf.is_empty() {
                        buf.push('\n');
                    }
                    buf.push_str(text(part["text"].as_str()?, limit.saturating_sub(buf.len())).as_str());
                    if buf.len() >= limit {
                        break;
                    }
                }
            }
            if v["type"] != "AgentMessage" {
                Said::You(buf)
            } else if v["phase"] == "commentary" {
                Said::Progress(buf)
            } else {
                Said::Assistant(buf)
            }
        }
        "agentMessage" | "plan" => {
            let body = text(v["text"].as_str()?, limit).into_string();
            if v["phase"] == "commentary" || v["type"] == "plan" {
                Said::Progress(body)
            } else {
                Said::Assistant(body)
            }
        }
        "commandExecution" => {
            // A single clearly typed action reads better than its command;
            // several, unknown or incomplete ones fall back to the command.
            let f = |key: &str, a: &Value| field(&a[key], 256);
            let action = match v["commandActions"].as_array().map(Vec::as_slice) {
                Some([a]) => match a["type"].as_str() {
                    Some("read") => f("name", a).or_else(|| f("path", a)).map(|p| ("Read", p.into_string())),
                    Some("search") => f("query", a).map(|q| match f("path", a) {
                        Some(p) => ("Search", format!("{q} in {p}")),
                        None => ("Search", q.into_string()),
                    }),
                    Some("listFiles") => f("path", a).map(|p| ("List", p.into_string())),
                    _ => None,
                },
                _ => None,
            };
            match action {
                Some((label, detail)) => tool(label, &detail),
                None => tool("Run", first_line(&v["command"])),
            }
        }
        "fileChange" => {
            let paths: BTreeSet<_> = v["changes"].as_array()?.iter().filter_map(|c| c["path"].as_str()).collect();
            match paths.len() {
                0 => return None,
                1 => tool("Edit", paths.first()?.lines().next().unwrap_or_default()),
                n => tool("Edit", &format!("{n} files")),
            }
        }
        "mcpToolCall" => tool("MCP", first_line(&v["tool"])),
        "webSearch" => tool("Search", first_line(&v["query"])),
        _ => return None,
    };
    let (Said::You(s) | Said::Assistant(s) | Said::Progress(s) | Said::Tool(s) | Said::Failure(s)) = &said;
    if s.trim().is_empty() {
        return None;
    }
    *budget = budget.saturating_sub(s.len());
    Some(said)
}

/// (turnId, item id) when both are safe, and the visible line if any.
type Row = (Option<(String, String)>, Option<Said>);
const RECENT: usize = 4;

/// Recent entries of the open chat, oldest first: sanitised IDs and already
/// filtered lines only. Hidden items keep just their IDs, to find overlap.
#[derive(Default)]
struct Cache {
    key: Option<String>,
    rows: Vec<Row>,
}

impl Cache {
    fn lines(&self) -> Vec<Said> {
        self.rows.iter().filter_map(|(_, said)| said.clone()).collect()
    }
}

/// Same bounds as a full load: newest 80 entries and MAX_CHAT bytes.
fn trim(rows: &mut Vec<Row>) {
    let mut bytes = 0;
    let keep = rows
        .iter()
        .rev()
        .take(80)
        .take_while(|(_, said)| {
            if let Some(Said::You(s) | Said::Assistant(s) | Said::Progress(s) | Said::Tool(s) | Said::Failure(s)) = said
            {
                bytes += s.len();
            }
            bytes <= MAX_CHAT
        })
        .count();
    rows.drain(..rows.len() - keep);
}

/// One small newest page, merged in place: Some(changed). A whole history
/// (no cursor) replaces every row, so compaction leaves nothing stale.
/// Otherwise it replaces the cached tail from its oldest entry, so mutated
/// tools update in place. None (full reload) on a gap, e.g. a burst or new
/// turn longer than the page, missing IDs, or a missing reply.
async fn newest(c: &mut Client, key: &str, rows: &mut Vec<Row>) -> Result<Option<bool>> {
    let page = c.call("thread/items/list", json!({"threadId":key,"limit":RECENT,"sortDirection":"desc"})).await?;
    let Some(data) = page.as_ref().and_then(|p| p["data"].as_array()) else { return Ok(None) };
    let mut fresh: Vec<Row> = Vec::new();
    for entry in data.iter().take(RECENT) {
        let Some(k) = id(&entry["turnId"]).zip(id(&entry["item"]["id"])) else { return Ok(None) };
        if fresh.iter().all(|(seen, _)| seen.as_ref() != Some(&k)) {
            let mut budget = MAX_CHAT;
            fresh.push((Some(k), item(&entry["item"], &mut budget)));
        }
    }
    fresh.reverse();
    let whole = data.len() <= RECENT && page.as_ref().is_some_and(|p| p["nextCursor"].is_null());
    let at = if whole {
        0
    } else {
        match fresh.first().and_then(|(oldest, _)| rows.iter().rposition(|(k, _)| k == oldest)) {
            Some(at) => at,
            None => return Ok(None),
        }
    };
    if rows[at..] == fresh[..] {
        return Ok(Some(false));
    }
    rows.truncate(at);
    rows.extend(fresh);
    trim(rows);
    Ok(Some(true))
}

/// A working chat that is already cached polls only `RECENT` entries.
/// Otherwise, or when that cannot be merged, reload up to 5 x 16 entries.
/// None when nothing changed, or the selection moved before a reload.
async fn history(
    c: &mut Client,
    key: &str,
    want: &watch::Receiver<Option<String>>,
    cache: &mut Cache,
    active: bool,
    recent_only: bool,
) -> Result<Option<Vec<Said>>> {
    if active && cache.key.as_deref() == Some(key) {
        match newest(c, key, &mut cache.rows).await? {
            Some(changed) => return Ok(changed.then(|| cache.lines())),
            None if want.has_changed().unwrap_or(true) => {
                *cache = Cache::default();
                return Ok(None);
            }
            None => (),
        }
    }
    *cache = Cache::default();
    let mut rows: Vec<Row> = Vec::new();
    let mut budget = MAX_CHAT;
    let mut cursor = None;
    // Pages are newest first. Bound requests too, even for all-hidden items.
    let limit = if recent_only { RECENT } else { 16 };
    for _ in 0..5 {
        let params = json!({"threadId":key,"limit":limit,"sortDirection":"desc","cursor":cursor});
        let page = c.call("thread/items/list", params).await?;
        let Some(data) = page.as_ref().and_then(|p| p["data"].as_array()) else {
            if rows.iter().all(|(_, said)| said.is_none()) {
                return Ok(Some(vec![Said::Progress("History isn't available for this thread.".into())]));
            }
            break;
        };
        for entry in data.iter().take(limit) {
            let v = &entry["item"];
            let k = id(&entry["turnId"]).zip(id(&v["id"]));
            if k.is_some() && rows.iter().any(|(seen, _)| *seen == k) {
                continue;
            }
            rows.push((k, item(v, &mut budget)));
        }
        cursor = page.as_ref().and_then(|p| p["nextCursor"].as_str()).map(Sanitised::new);
        if recent_only || cursor.is_none() || budget < 16 || want.has_changed().unwrap_or(true) {
            break;
        }
    }
    rows.reverse();
    *cache = Cache { key: Some(key.to_owned()), rows };
    Ok(Some(cache.lines()))
}

/// Used only by --dump/--list. No history and no long-lived worker.
fn discover(path: &Path) -> Result<Vec<Thread>> {
    let rt = tokio::runtime::Builder::new_current_thread().enable_all().build()?;
    rt.block_on(async {
        timeout(Duration::from_secs(5), async {
            let mut client = Client::connect(path).await?;
            Ok(reconcile(&mut client, &Roster::new(), true).await?.into_values().collect())
        })
        .await?
    })
}

/// Latest value in each direction. No transcript/event queue can accumulate
/// if the terminal stops drawing. `epoch` prevents notifications on reconnect.
#[derive(Clone, Default, PartialEq)]
pub(crate) struct Snapshot {
    pub(crate) threads: Arc<[Thread]>,
    pub(crate) online: bool,
    pub(crate) epoch: u64,
    pub(crate) chat: Option<(String, Arc<[Said]>)>,
    /// Local focus candidates only. Never serialized or used to send input.
    pub(crate) terminals: BTreeMap<String, Terminal>,
    /// Actions for the one live automatic-socket connection that published
    /// this snapshot. A reconnect gets a new channel; pinned gets none.
    pub(crate) controls: Option<actions::Controls>,
}

impl Snapshot {
    /// Only while online, on the still-open connection, for a thread whose
    /// owner metadata allows direct actions.
    pub(crate) fn controls(&self, id: &str) -> Option<&actions::Controls> {
        let controls = self.controls.as_ref().filter(|c| self.online && c.open())?;
        self.threads.iter().any(|t| t.direct && t.id.as_str() == id).then_some(controls)
    }

    pub(crate) fn transcript(&self, key: &str) -> Option<&[Said]> {
        self.chat.as_ref().filter(|(id, _)| id == key).map(|(_, lines)| lines.as_ref())
    }
}

/// Runs on the existing discovery worker. No background runtime unless
/// there is an actual socket, or the user pinned a server explicitly.
pub(super) struct Monitor {
    source: Source,
    scanned: Option<std::time::Instant>,
    writers: Writers,
    observer: Option<Observer>,
    owner: Snapshot,
    sent: Snapshot,
}

impl Monitor {
    pub(super) fn new(source: Source) -> Self {
        let observer = match &source {
            Source::Pinned(path) => Some(Observer::spawn(path.clone(), false)),
            _ => None,
        };
        Self {
            source,
            observer,
            scanned: None,
            writers: Writers::default(),
            owner: Snapshot::default(),
            sent: Snapshot::default(),
        }
    }

    pub(super) fn update(&mut self, table: &ProcessTable, selected: Option<&str>) -> Option<Snapshot> {
        if let Source::Auto(home) = &self.source {
            if self.scanned != Some(table.snapshot_at) {
                self.scanned = Some(table.snapshot_at);
                match self.writers.refresh(table, home) {
                    Some(path) if self.observer.is_none() => self.observer = Some(Observer::spawn(path, true)),
                    None if self.observer.is_some() => {
                        self.observer = None;
                        self.owner = Snapshot::default();
                    }
                    _ => (),
                }
            }
        }
        if self.observer.is_none() && self.writers.is_empty() && self.sent.threads.is_empty() {
            return None;
        }
        if let Some(observer) = &mut self.observer {
            observer.select(selected);
            if let Some(snapshot) = observer.drain() {
                // Every failed attempt reports offline. Keep the last known
                // rows, visibly offline, through one reconnect only: a second
                // report in a row means a dead socket, not a brief outage.
                let failed = !snapshot.online && !self.owner.online;
                self.owner = snapshot;
                if failed && matches!(self.source, Source::Auto(_)) {
                    self.owner.threads = Arc::default();
                    self.owner.chat = None;
                }
            }
        }
        let mut latest = self.owner.clone();
        if matches!(self.source, Source::Auto(_)) {
            if !latest.online && !latest.threads.is_empty() {
                // Live writers mark the whole snapshot online. Never mix stale
                // owner rows into it: verified writers win while reconnecting.
                let mut local = Snapshot::default();
                self.writers.add_to(&mut local, selected);
                if local.online {
                    latest = local;
                }
            } else {
                self.writers.add_to(&mut latest, selected);
            }
        }
        // Connected epochs start at one. Reserve zero for writer-only
        // snapshots, so an owner → writer handover never reports a finish.
        if !self.owner.online {
            latest.epoch = 0;
        }
        // Writers can mark a snapshot online; that never enables actions.
        if !self.owner.online || !matches!(self.source, Source::Auto(_)) {
            latest.controls = None;
        }
        if latest == self.sent {
            return None;
        }
        self.sent = latest.clone();
        Some(latest)
    }
}

struct Observer {
    rx: watch::Receiver<Snapshot>,
    want: watch::Sender<Option<String>>,
}

impl Observer {
    fn spawn(path: PathBuf, act: bool) -> Self {
        let (tx, rx) = watch::channel(Snapshot::default());
        let (want, mut selection) = watch::channel(None);
        let result = crate::util::spawn_named("nerve-codex", move || {
            let Ok(rt) = tokio::runtime::Builder::new_current_thread().enable_all().build() else { return };
            rt.block_on(async {
                let mut backoff = 1;
                let mut blocked = None;
                loop {
                    let started = Instant::now();
                    tokio::select! {
                        _ = tx.closed() => break,
                        _ = observe(&path,&tx,&mut selection,&mut blocked,act) => (),
                    }
                    // Reset only after a connection published a snapshot and
                    // stayed up a while; a slow or flapping server keeps backing off.
                    let was_online = tx.borrow().online;
                    // That connection's actions die with it, never replayed.
                    tx.send_modify(|s| (s.online, s.controls) = (false, None));
                    if was_online && started.elapsed() >= Duration::from_secs(10) {
                        backoff = 1;
                    }
                    tokio::select! {
                        _ = tx.closed() => break,
                        _ = sleep(Duration::from_secs(backoff)) => (),
                    }
                    backoff = (backoff * 2).min(60);
                }
            });
        });
        if result.is_err() {
            crate::log_warn!("Codex observer could not start");
        }
        Self { rx, want }
    }

    fn select(&self, key: Option<&str>) {
        self.want.send_if_modified(|current| {
            if current.as_deref() == key {
                return false;
            }
            *current = key.map(str::to_owned);
            true
        });
    }

    fn drain(&mut self) -> Option<Snapshot> {
        self.rx.has_changed().ok()?.then(|| self.rx.borrow_and_update().clone())
    }
}

async fn observe(
    path: &Path,
    tx: &watch::Sender<Snapshot>,
    want: &mut watch::Receiver<Option<String>>,
    blocked: &mut Option<String>,
    act: bool,
) -> Result<()> {
    let mut c = Client::connect(path).await?;
    // Bound to this connection only: a reconnect never reuses the channel,
    // so no request outlives it or is replayed.
    let (controls, mut requests) = act.then(actions::channel).unzip();
    let mut roster = Roster::new();
    // Only the open chat; dropped on any switch, close or metadata change.
    let mut cache = Cache::default();
    let mut full_at = Instant::now();
    let mut fetch_at = None;
    let mut selected = None;
    let mut initial = true;
    // After an oversized turn, keep the reopened tail small until deselection.
    let mut recent = false;
    loop {
        let full = Instant::now() >= full_at;
        let mut fetch = fetch_at.is_some_and(|at| Instant::now() >= at);
        if full || !c.dirty.is_empty() {
            // No aggregate deadline: each request has its own, and the roster
            // is capped, so a large healthy roster still reaches its snapshot.
            let next = reconcile(&mut c, &roster, full).await?;
            if full {
                full_at = Instant::now() + REFRESH;
            }
            if initial || next != roster {
                if selected.as_ref().is_some_and(|id: &String| next.get(id) != roster.get(id)) {
                    fetch = true;
                    cache = Cache::default();
                }
                // A new turn changes the history: retry it once per turn, so
                // the size message clears when it fits, never in a loop.
                // Only a finished turn starting again is new: a permission or
                // question resuming within the same turn is not.
                if let Some(key) = blocked.as_ref() {
                    let ended = roster.get(key).is_some_and(|t| {
                        matches!(t.activity, Activity::Idle | Activity::Interrupted | Activity::Failed)
                    });
                    if ended && next.get(key).is_some_and(|t| t.activity == Activity::Working) {
                        *blocked = None;
                        recent = true;
                    }
                }
                roster = next;
                let threads = roster.values().cloned().collect();
                tx.send_modify(|s| {
                    s.threads = threads;
                    s.online = true;
                    if initial {
                        s.epoch += 1;
                        s.controls = controls.clone();
                    }
                });
            }
        }
        if initial || want.has_changed()? {
            selected = want.borrow_and_update().clone();
            if selected != *blocked {
                *blocked = None;
            }
            recent = false;
            fetch = true;
            initial = false;
            cache = Cache::default();
        }
        if fetch {
            fetch_at = None;
            if let Some(key) = selected.as_ref().filter(|k| roster.contains_key(*k)) {
                // An over-limit frame terminates the WebSocket. Reconnect for
                // metadata, but do not keep requesting the same oversized page.
                if selected != *blocked {
                    let active = roster[key].activity == Activity::Working;
                    let lines = match history(&mut c, key, want, &mut cache, active, recent).await {
                        Ok(Some(lines)) => lines,
                        // Unchanged, or the selection moved: still poll a working chat.
                        Ok(None) => {
                            if active {
                                fetch_at = Some(Instant::now() + Duration::from_secs(1));
                            }
                            continue;
                        }
                        Err(e) => {
                            if matches!(
                                e.downcast_ref::<tokio_tungstenite::tungstenite::Error>(),
                                Some(tokio_tungstenite::tungstenite::Error::Capacity(_))
                            ) {
                                *blocked = selected.clone();
                                tx.send_modify(|s| {
                                    s.chat = Some((
                                        key.clone(),
                                        Arc::from([Said::Progress("History exceeds the local size limit.".into())]),
                                    ))
                                });
                            }
                            return Err(e);
                        }
                    };
                    if !want.has_changed()? {
                        tx.send_if_modified(|s| {
                            if s.transcript(key) == Some(lines.as_slice()) {
                                return false;
                            }
                            s.chat = Some((key.clone(), lines.into()));
                            true
                        });
                    }
                    if roster[key].activity == Activity::Working {
                        fetch_at = Some(Instant::now() + Duration::from_secs(1));
                    }
                }
            } else {
                cache = Cache::default();
                tx.send_if_modified(|s| s.chat.take().is_some());
            }
        }
        // Coalesce invalidations during a burst, without postponing a full
        // reconciliation forever. On an idle owner only the safety timer runs.
        if !c.dirty.is_empty() {
            sleep(Duration::from_millis(80)).await;
            continue;
        }
        tokio::select! {
            result = c.receive() => { result?; }
            changed = want.changed() => { changed?; want.mark_changed(); }
            request = async {
                match requests.as_mut() {
                    Some(rx) => rx.recv().await,
                    None => std::future::pending().await,
                }
            } => match request {
                Some(req) => {
                    actions::execute(&mut c, &roster, req).await?;
                    // Refresh after a write, not when opening the editor. A
                    // continuing turn can still use the small overlap page.
                    if selected.as_ref().is_some_and(|key| c.dirty.contains(key)) {
                        fetch_at = Some(Instant::now());
                    }
                }
                None => requests = None,
            },
            _ = sleep_until(fetch_at.map_or(full_at, |at| at.min(full_at))) => (),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use futures_util::{SinkExt, StreamExt};
    use tokio_tungstenite::{accept_async, tungstenite::Message};

    #[test]
    fn only_live_top_level_threads_with_matching_ids() {
        let mut t = json!({"id":"a","name":"\u{1b}[31mBilling\nother","status":{"type":"active"}});
        assert_eq!(metadata(&t, "a").unwrap().name.as_str(), "Billing");
        assert!(metadata(&t, "b").is_none());
        for (flag, expected) in
            [("waitingOnApproval", Activity::Permission), ("waitingOnUserInput", Activity::Question)]
        {
            t["status"]["activeFlags"] = json!([flag]);
            assert_eq!(metadata(&t, "a").unwrap().activity, expected);
        }
        t["source"] = json!({"subAgent":"review"});
        assert!(metadata(&t, "a").is_none());
        t["source"] = json!("cli");
        t["status"] = json!({"type":"notLoaded"});
        assert!(metadata(&t, "a").is_none());
        assert_eq!(id(&json!("a\n")), None);
    }

    #[test]
    fn visible_items_only_and_bounded_utf8() {
        let mut budget = 128;
        for kind in ["reasoning", "imageView", "unknown"] {
            assert_eq!(item(&json!({"type":kind,"text":"hidden"}), &mut budget), None);
        }
        assert_eq!(budget, 128);
        assert_eq!(
            item(
                &json!({"type":"commandExecution","command":"cargo test\nmore","exitCode":101,
            "aggregatedOutput":"hidden"}),
                &mut budget
            ),
            Some(Said::Failure("Failed: Run cargo test (exit 101)".into()))
        );
        assert_eq!(
            item(&json!({"type":"agentMessage","phase":"commentary","text":"\u{1b}[2JTesting"}), &mut budget),
            Some(Said::Progress("Testing".into()))
        );
        let body = json!({"type":"agentMessage","text":"🦀".repeat(1024)});
        let Some(Said::Assistant(s)) = item(&body, &mut budget) else { panic!() };
        assert!(s.ends_with('…') && s.len() <= 128);
        assert!(item(&body, &mut budget).is_none());
    }

    // Exercise the actual Unix WebSocket, including interleaved messages. The
    // fake owner checks the complete allowlist and order of outbound methods.
    #[tokio::test]
    async fn observes_owner_and_pages_only_the_open_chat() {
        let temp = tempfile::tempdir().unwrap();
        let path = temp.path().join("owner.sock");
        let listener = tokio::net::UnixListener::bind(&path).unwrap();
        let (snap, mut updates) = watch::channel(Snapshot::default());
        let (select, mut want) = watch::channel(None);
        let observer = tokio::spawn(async move { observe(&path, &snap, &mut want, &mut None, false).await });
        let run = async {
            let mut ws = accept_async(listener.accept().await.unwrap().0).await.unwrap();
            macro_rules! send {
                ($msg:expr) => {
                    ws.send(Message::text($msg.to_string())).await.unwrap()
                };
            }
            macro_rules! request {
                ($method:literal) => {{
                    let frame = ws.next().await.unwrap().unwrap();
                    let msg: Value = serde_json::from_str(frame.to_text().unwrap()).unwrap();
                    assert_eq!(msg["method"], $method);
                    msg
                }};
            }
            macro_rules! answer {
                ($request:expr, $result:expr) => {{
                    let msg = $request;
                    send!(json!({"id":msg["id"],"result":$result}));
                }};
            }
            answer!(request!("initialize"), json!({}));
            request!("initialized");
            let list = request!("thread/loaded/list");
            // A server-initiated request is neither our answer nor our approval to give.
            send!(json!({"id":list["id"],"method":"item/commandExecution/requestApproval"}));
            answer!(list, json!({"data":["a"],"nextCursor":"more"}));
            let more = request!("thread/loaded/list");
            assert_eq!(more["params"]["cursor"], "more");
            answer!(more, json!({"data":["a"]}));
            let mut thread = json!({"id":"a","status":{"type":"active"}});
            let read = request!("thread/read");
            assert_eq!(read["params"]["includeTurns"], false);
            answer!(read, json!({"thread":thread}));
            updates.changed().await.unwrap();
            assert_eq!(updates.borrow().threads[0].activity, Activity::Working);
            assert!(updates.borrow().chat.is_none());
            select.send(Some("a".into())).unwrap();
            let line = |id: &str| json!({"turnId":"t","item":{"id":id,"type":"userMessage","content":[{"type":"text","text":"again"}]}});
            answer!(request!("thread/items/list"), json!({"data":[line("2")],"nextCursor":"previous"}));
            let older = request!("thread/items/list");
            assert_eq!(older["params"]["cursor"], "previous");
            send!(json!({"method":"thread/status/changed","params":{"threadId":"a"}}));
            answer!(older, json!({"data":[line("2"),line("1")]}));
            updates.changed().await.unwrap();
            assert_eq!(updates.borrow().transcript("a").unwrap(), vec![Said::You("again".into()); 2]);
            answer!(request!("thread/loaded/list"), json!({"data":["a"]}));
            thread["status"]["type"] = json!("idle");
            answer!(request!("thread/read"), json!({"thread":thread}));
            answer!(request!("thread/turns/list"), json!({"data":[{"status":"interrupted"}]}));
            let last = request!("thread/items/list");
            assert_eq!(updates.borrow_and_update().threads[0].activity, Activity::Interrupted);
            select.send(None).unwrap();
            answer!(last, json!({"data":[line("late")]}));
            updates.changed().await.unwrap();
            assert!(updates.borrow().chat.is_none(), "must discard a late response after closing");
            ws.close(None).await.unwrap();
            assert!(observer.await.unwrap().is_err());
        };
        timeout(Duration::from_secs(5), run).await.unwrap();
    }

    #[test]
    fn merged_history_keeps_full_load_bounds() {
        let mut rows: Vec<Row> = vec![(None, None); 100];
        trim(&mut rows);
        assert_eq!(rows.len(), 80);
        let mut rows: Vec<Row> = vec![(None, Some(Said::You("x".repeat(MAX_TEXT)))); 20];
        trim(&mut rows);
        assert_eq!(rows.len(), MAX_CHAT / MAX_TEXT);
    }

    // The fake owner asserts every request's page size, so an extra or
    // larger request fails: small pages while merging, full loads otherwise.
    #[tokio::test]
    async fn active_history_merges_small_pages_by_id() {
        let temp = tempfile::tempdir().unwrap();
        let path = temp.path().join("owner.sock");
        let listener = tokio::net::UnixListener::bind(&path).unwrap();
        let say = |turn: &str, id: &str, text: &str| json!({"turnId":turn,"item":{"id":id,"type":"agentMessage","text":text}});
        let you = |turn: &str| json!({"turnId":turn,"item":{"id":"u","type":"userMessage","content":[{"type":"text","text":"go"}]}});
        let run = |status: &str| json!({"turnId":"t1","item":{"id":"c","type":"commandExecution","command":"cargo test","status":status,"aggregatedOutput":"secret"}});
        let script = vec![
            (16, json!({"data":[run("inProgress"), say("t1","a","hi"), you("t1")]})),
            (4, json!({"data":[run("failed"), say("t1","a","hi"), you("t1")],"nextCursor":"x"})),
            (4, json!({"data":[you("t2"), run("failed"), say("t1","a","hi"), you("t1")],"nextCursor":"x"})),
            (
                4,
                json!({"data":[say("t2","d","4"), say("t2","c","3"), say("t2","b","2"), say("t2","a","1")],"nextCursor":"x"}),
            ),
            (
                16,
                json!({"data":[say("t2","d","4"), say("t2","c","3"), say("t2","b","2"), say("t2","a","1"), you("t2"), you("t1")]}),
            ),
            // Whole history after compaction: overlapping IDs, nothing stale.
            (4, json!({"data":[say("t2","d","4!"), say("t2","c","3")]})),
            (4, json!({"data":[say("t2","d","4!"), say("t2","c","3")]})),
            (4, json!({"data":[{"item":{"type":"agentMessage","text":"no ids"}}],"nextCursor":"x"})),
            (16, json!({"data":[]})),
            (4, json!({"data":[]})),
        ];
        let server = tokio::spawn(async move {
            let mut ws = accept_async(listener.accept().await.unwrap().0).await.unwrap();
            macro_rules! request {
                () => {{
                    let frame = ws.next().await.unwrap().unwrap();
                    serde_json::from_str::<Value>(frame.to_text().unwrap()).unwrap()
                }};
            }
            let init = request!();
            ws.send(Message::text(json!({"id":init["id"],"result":{}}).to_string())).await.unwrap();
            assert_eq!(request!()["method"], "initialized");
            for (limit, result) in script {
                let msg = request!();
                assert_eq!(msg["method"], "thread/items/list");
                assert_eq!(msg["params"]["limit"], limit);
                ws.send(Message::text(json!({"id":msg["id"],"result":result}).to_string())).await.unwrap();
            }
            assert!(!matches!(ws.next().await, Some(Ok(Message::Text(_)))), "no extra requests");
        });
        let mut c = Client::connect(&path).await.unwrap();
        let (_select, want) = watch::channel(None::<String>);
        let mut cache = Cache::default();
        let (go, hi) = (Said::You("go".into()), Said::Assistant("hi".into()));
        let failed = Said::Failure("Failed: Run cargo test".into());
        let mut poll = Vec::new();
        for _ in 0..8 {
            poll.push(history(&mut c, "a", &want, &mut cache, true, false).await.unwrap());
        }
        assert_eq!(poll[0], Some(vec![go.clone(), hi.clone(), Said::Tool("Run cargo test (running)".into())]));
        assert_eq!(poll[1], Some(vec![go.clone(), hi.clone(), failed.clone()]), "tool changed in place");
        assert_eq!(poll[2], Some(vec![go.clone(), hi, failed, go.clone()]), "equal prompts, no duplicates");
        let n = |s: &str| Said::Assistant(s.into());
        assert_eq!(poll[3], Some(vec![go.clone(), go, n("1"), n("2"), n("3"), n("4")]), "gap reloads in order");
        assert_eq!(poll[4], Some(vec![n("3"), n("4!")]), "whole page replaces stale rows");
        assert_eq!(poll[5], None, "unchanged");
        assert_eq!(poll[6], Some(Vec::new()));
        assert!(poll[7].is_none() && cache.rows.is_empty());
        drop(c);
        timeout(Duration::from_secs(5), server).await.unwrap().unwrap();
    }

    // Each idle outcome is looked up once per server stamp, including on a
    // cold start, and only a turn seen running counts as a completion.
    #[tokio::test]
    async fn idle_outcome_comes_from_the_latest_turn_once() {
        let temp = tempfile::tempdir().unwrap();
        let path = temp.path().join("owner.sock");
        let listener = tokio::net::UnixListener::bind(&path).unwrap();
        let server = async {
            let mut ws = accept_async(listener.accept().await.unwrap().0).await.unwrap();
            macro_rules! answer {
                ($method:literal, $kind:literal, $body:expr) => {{
                    let frame = ws.next().await.unwrap().unwrap();
                    let msg: Value = serde_json::from_str(frame.to_text().unwrap()).unwrap();
                    assert_eq!(msg["method"], $method);
                    let mut reply = json!({"id":msg["id"]});
                    reply[$kind] = $body;
                    ws.send(Message::text(reply.to_string())).await.unwrap();
                    msg
                }};
            }
            let read =
                |id: &str, kind: &str, at: u64| json!({"thread":{"id":id,"status":{"type":kind},"updatedAt":at}});
            let last = |status: &str| json!({"data":[{"id":"t","status":status}]});
            let both = json!({"data":["a","b"]});
            answer!("initialize", "result", json!({}));
            let frame = ws.next().await.unwrap().unwrap();
            assert!(frame.to_text().unwrap().contains("initialized"));
            answer!("thread/loaded/list", "result", both.clone());
            answer!("thread/read", "result", read("a", "idle", 100));
            let turns = answer!("thread/turns/list", "result", last("interrupted"));
            assert_eq!(
                turns["params"],
                json!({"threadId":"a","limit":1,"sortDirection":"desc","itemsView":"notLoaded"})
            );
            answer!("thread/read", "result", read("b", "idle", 50));
            answer!("thread/turns/list", "result", last("completed"));
            // Unchanged stamps: no turn lookups.
            answer!("thread/loaded/list", "result", both.clone());
            answer!("thread/read", "result", read("a", "idle", 100));
            answer!("thread/read", "result", read("b", "idle", 50));
            // Starting work needs no lookup; a failed lookup is plain idle.
            answer!("thread/loaded/list", "result", both.clone());
            answer!("thread/read", "result", read("a", "active", 150));
            answer!("thread/read", "result", read("b", "idle", 60));
            answer!("thread/turns/list", "error", json!({"code":-32601,"message":"unsupported"}));
            answer!("thread/loaded/list", "result", both);
            answer!("thread/read", "result", read("a", "idle", 200));
            answer!("thread/turns/list", "result", last("completed"));
            answer!("thread/read", "result", read("b", "idle", 60));
        };
        let client = async {
            let mut c = Client::connect(&path).await.unwrap();
            let outcome = |r: &Roster, k: &str| (r[k].activity, r[k].since, r[k].completed);
            let cold = reconcile(&mut c, &Roster::new(), true).await.unwrap();
            assert_eq!(outcome(&cold, "a"), (Activity::Interrupted, 100, false));
            assert_eq!(outcome(&cold, "b"), (Activity::Idle, 50, false), "a historical completion is not news");
            let same = reconcile(&mut c, &cold, true).await.unwrap();
            assert_eq!(same, cold);
            let busy = reconcile(&mut c, &same, true).await.unwrap();
            assert_eq!(busy["a"].activity, Activity::Working);
            assert_eq!(outcome(&busy, "b"), (Activity::Idle, 60, false));
            let done = reconcile(&mut c, &busy, true).await.unwrap();
            assert_eq!(outcome(&done, "a"), (Activity::Idle, 200, true));
            assert_eq!(done["b"], busy["b"]);
        };
        timeout(Duration::from_secs(5), async { tokio::join!(server, client) }).await.unwrap();
    }

    fn owned(home: &Path, table: &ProcessTable) -> (Monitor, watch::Sender<Snapshot>) {
        let (tx, rx) = watch::channel(Snapshot::default());
        let mut monitor = Monitor::new(Source::Auto(home.to_owned()));
        monitor.scanned = Some(table.snapshot_at);
        monitor.observer = Some(Observer { rx, want: watch::channel(None).0 });
        let row = metadata(&json!({"id":"a","status":{"type":"idle"}}), "a").unwrap();
        let note = Arc::from([Said::Progress("History exceeds the local size limit.".into())]);
        tx.send_modify(|s| {
            (s.threads, s.online, s.epoch, s.chat) = (Arc::from([row]), true, 1, Some(("a".into(), note)))
        });
        (monitor, tx)
    }

    #[test]
    fn brief_owner_outage_keeps_rows_offline_and_a_dead_socket_drops_them() {
        let tmp = tempfile::tempdir().unwrap();
        let table = ProcessTable::from_procs(Vec::new());
        let (mut monitor, tx) = owned(tmp.path(), &table);
        assert!(monitor.update(&table, Some("a")).unwrap().online);
        // An oversized frame closed the socket: same row and note, offline.
        tx.send_modify(|s| s.online = false);
        let s = monitor.update(&table, Some("a")).unwrap();
        assert!(!s.online && s.threads.len() == 1 && s.transcript("a").is_some() && s.transcript("b").is_none());
        tx.send_modify(|s| s.online = true);
        assert!(monitor.update(&table, Some("a")).unwrap().online);
        tx.send_modify(|s| s.online = false);
        assert_eq!(monitor.update(&table, None).unwrap().threads.len(), 1);
        // The reconnect failed as well: no stale rows on a dead socket.
        tx.send_modify(|s| s.online = false);
        let s = monitor.update(&table, None).unwrap();
        assert!(s.threads.is_empty() && s.chat.is_none());
    }

    #[cfg(any(target_os = "macos", target_os = "linux"))]
    #[test]
    fn live_writers_never_mark_offline_owner_rows_live() {
        let tmp = tempfile::tempdir().unwrap();
        std::fs::create_dir(tmp.path().join("sessions")).unwrap();
        let path = tmp.path().join("sessions/rollout-time-w.jsonl");
        std::fs::write(&path, "{\"type\":\"session_meta\",\"payload\":{\"id\":\"w\",\"cwd\":\"/work\"}}\n").unwrap();
        let _writer = std::fs::File::options().append(true).open(&path).unwrap();
        let table = ProcessTable::from_procs(vec![super::super::process::ProcessInfo {
            pid: std::process::id(),
            ppid: 0,
            tty: String::new(),
            comm: "codex".into(),
            args: String::new(),
            cpu: 0.0,
        }]);
        let (mut monitor, tx) = owned(tmp.path(), &table);
        monitor.writers.refresh(&table, tmp.path());
        let before = monitor.update(&table, None).unwrap();
        assert_eq!(before.threads.len(), 2);
        tx.send_modify(|s| s.online = false);
        let s = monitor.update(&table, None).unwrap();
        assert!(s.online);
        assert_eq!(s.threads.iter().map(|t| t.id.as_str()).collect::<Vec<_>>(), ["w"]);
        // Same owner epoch, different source: a new epoch, so no alerts.
        assert_ne!(s.epoch, before.epoch);
        // Dropping the observer is a source change too.
        (monitor.observer, monitor.owner) = (None, Snapshot::default());
        let dropped = monitor.update(&table, None);
        assert!(dropped.is_none_or(|d| d.epoch != s.epoch));
        // Repeated writer-only snapshots keep their non-notifying epoch.
        let epoch = monitor.sent.epoch;
        assert!(monitor.update(&table, None).is_none());
        assert_eq!(monitor.sent.epoch, epoch);
    }

    // An over-limit history page must not be requested again on reconnect,
    // keeps its note, and is retried once the thread starts a new turn.
    #[tokio::test]
    async fn oversized_history_blocks_until_a_new_turn() {
        type Ws = tokio_tungstenite::WebSocketStream<tokio::net::UnixStream>;
        async fn expect(ws: &mut Ws, method: &str) -> Value {
            let frame = ws.next().await.unwrap().unwrap();
            let msg: Value = serde_json::from_str(frame.to_text().unwrap()).unwrap();
            assert_eq!(msg["method"], method);
            msg
        }
        async fn reply(ws: &mut Ws, method: &str, result: Value) {
            let msg = expect(ws, method).await;
            let _ = ws.send(Message::text(json!({"id":msg["id"],"result":result}).to_string())).await;
        }
        async fn hello(listener: &tokio::net::UnixListener) -> Ws {
            let mut ws = accept_async(listener.accept().await.unwrap().0).await.unwrap();
            reply(&mut ws, "initialize", json!({})).await;
            expect(&mut ws, "initialized").await;
            reply(&mut ws, "thread/loaded/list", json!({"data":["a"]})).await;
            reply(&mut ws, "thread/read", json!({"thread":{"id":"a","status":{"type":"idle"}}})).await;
            reply(&mut ws, "thread/turns/list", json!({"data":[]})).await;
            ws
        }
        let temp = tempfile::tempdir().unwrap();
        let path = temp.path().join("owner.sock");
        let listener = tokio::net::UnixListener::bind(&path).unwrap();
        let (snap, updates) = watch::channel(Snapshot::default());
        let (_select, mut want) = watch::channel(Some("a".to_owned()));
        let observer = tokio::spawn(async move {
            let mut blocked = None;
            assert!(observe(&path, &snap, &mut want, &mut blocked, false).await.is_err());
            assert_eq!(blocked.as_deref(), Some("a"));
            observe(&path, &snap, &mut want, &mut blocked, false).await
        });
        let run = async {
            let mut ws = hello(&listener).await;
            let huge = json!({"data":[{"item":{"type":"agentMessage","text":"x".repeat(2 << 20)}}]});
            reply(&mut ws, "thread/items/list", huge).await;
            let mut ws = hello(&listener).await;
            // Not requested again: the next request is the invalidation.
            let note = updates.borrow().transcript("a").map(<[Said]>::to_vec);
            assert_eq!(note.unwrap(), [Said::Progress("History exceeds the local size limit.".into())]);
            let changed = json!({"method":"thread/status/changed","params":{"threadId":"a"}});
            // Approval granted within the same turn is not a new turn: the
            // next request must be the following invalidation, not history.
            let approval = json!({"type":"active","activeFlags":["waitingOnApproval"]});
            for status in [approval, json!({"type":"active"}), json!({"type":"idle"}), json!({"type":"active"})] {
                ws.send(Message::text(changed.to_string())).await.unwrap();
                reply(&mut ws, "thread/loaded/list", json!({"data":["a"]})).await;
                let idle = status["type"] == "idle";
                reply(&mut ws, "thread/read", json!({"thread":{"id":"a","status":status}})).await;
                if idle {
                    reply(&mut ws, "thread/turns/list", json!({"data":[{"status":"completed"}]})).await;
                }
            }
            let line = json!({"item":{"type":"agentMessage","text":"fits"}});
            let retry = expect(&mut ws, "thread/items/list").await;
            assert_eq!(retry["params"]["limit"], RECENT);
            let msg = json!({"id":retry["id"],"result":{"data":[line],"nextCursor":"oversized"}});
            ws.send(Message::text(msg.to_string())).await.unwrap();
            let mut updates = updates.clone();
            updates.wait_for(|s| s.transcript("a") == Some(&[Said::Assistant("fits".into())])).await.unwrap();
            ws.close(None).await.unwrap();
            assert!(observer.await.unwrap().is_err());
        };
        timeout(Duration::from_secs(10), run).await.unwrap();
    }

    // A transient lookup failure is retried once, then left unknown (plain
    // idle, uncached) until the next full reconciliation, keeping the news.
    #[tokio::test]
    async fn transient_outcome_retries_at_the_next_full_reconcile() {
        let temp = tempfile::tempdir().unwrap();
        let path = temp.path().join("owner.sock");
        let listener = tokio::net::UnixListener::bind(&path).unwrap();
        let server = async {
            let mut ws = accept_async(listener.accept().await.unwrap().0).await.unwrap();
            macro_rules! answer {
                ($method:literal, $kind:literal, $body:expr) => {{
                    let frame = ws.next().await.unwrap().unwrap();
                    let msg: Value = serde_json::from_str(frame.to_text().unwrap()).unwrap();
                    assert_eq!(msg["method"], $method);
                    let mut reply = json!({"id":msg["id"]});
                    reply[$kind] = $body;
                    ws.send(Message::text(reply.to_string())).await.unwrap();
                }};
            }
            let read = |id: &str, kind: &str| json!({"thread":{"id":id,"status":{"type":kind},"updatedAt":100}});
            let last = |status: &str| json!({"data":[{"id":"t","status":status}]});
            let busy = json!({"code":-32000,"message":"busy"});
            answer!("initialize", "result", json!({}));
            ws.next().await.unwrap().unwrap();
            answer!("thread/loaded/list", "result", json!({"data":["a","b"]}));
            answer!("thread/read", "result", read("a", "active"));
            answer!("thread/read", "result", read("b", "systemError"));
            answer!("thread/loaded/list", "result", json!({"data":["a","b"]}));
            answer!("thread/read", "result", read("a", "idle"));
            answer!("thread/turns/list", "error", busy.clone());
            answer!("thread/turns/list", "result", last("inProgress"));
            answer!("thread/read", "result", read("b", "idle"));
            answer!("thread/turns/list", "result", last("interrupted"));
            // Not full: no retry yet.
            answer!("thread/loaded/list", "result", json!({"data":["a","b"]}));
            answer!("thread/loaded/list", "result", json!({"data":["a","b"]}));
            answer!("thread/read", "result", read("a", "idle"));
            answer!("thread/turns/list", "error", busy);
            answer!("thread/turns/list", "result", last("completed"));
            answer!("thread/read", "result", read("b", "idle"));
            // Unchanged: no lookups.
            answer!("thread/loaded/list", "result", json!({"data":["a","b"]}));
            answer!("thread/read", "result", read("a", "idle"));
            answer!("thread/read", "result", read("b", "idle"));
            assert!(!matches!(ws.next().await, Some(Ok(Message::Text(_)))), "no extra requests");
        };
        let client = async {
            let mut c = Client::connect(&path).await.unwrap();
            let outcome = |r: &Roster, k: &str| (r[k].activity, r[k].since, r[k].completed);
            let r = reconcile(&mut c, &Roster::new(), true).await.unwrap();
            assert_eq!(outcome(&r, "b"), (Activity::Failed, 100, false));
            let r = reconcile(&mut c, &r, true).await.unwrap();
            assert_eq!(outcome(&r, "a"), (Activity::Idle, 100, false), "unknown is not news yet");
            assert_eq!(outcome(&r, "b"), (Activity::Interrupted, 100, false), "systemError cleared, same stamp");
            let r = reconcile(&mut c, &r, false).await.unwrap();
            let r = reconcile(&mut c, &r, true).await.unwrap();
            assert_eq!(outcome(&r, "a"), (Activity::Idle, 100, true));
            assert_eq!(reconcile(&mut c, &r, true).await.unwrap(), r);
            drop(c);
        };
        timeout(Duration::from_secs(5), async { tokio::join!(server, client) }).await.unwrap();
    }

    // Shape recorded from Codex 0.178 thread/read: a title helper and the
    // user's own thread differ only in threadSource.
    #[test]
    fn thread_title_helpers_are_hidden_but_user_threads_are_not() {
        let row = |origin: Value| {
            let mut t = json!({"id":"a","source":"vscode","originator":"codex-tui","parentThreadId":null,
                "ephemeral":true,"preview":"","name":null,"status":{"type":"idle"}});
            if !origin.is_null() {
                t["threadSource"] = origin;
            }
            metadata(&t, "a")
        };
        assert!(row(json!("thread_title")).is_none());
        assert!(row(json!("subagent")).is_none());
        let user = row(json!("user")).unwrap();
        assert_eq!((user.name.as_str(), user.activity), ("Codex · a", Activity::Idle));
        // Legacy (absent), unknown and look-alike values stay visible.
        for origin in [Value::Null, json!("Thread_Title"), json!("thread_title_v2"), json!(["thread_title"])] {
            assert!(row(origin).is_some());
        }
        let fork = json!({"id":"a","forkedFromId":"b","threadSource":"user","status":{"type":"active"}});
        assert!(metadata(&fork, "a").is_some());
        let sub = json!({"id":"a","source":{"subagent":"review"},"status":{"type":"active"}});
        assert!(metadata(&sub, "a").is_none());
    }

    // A confirmed helper is read once, even through its own noise, until it
    // leaves the live set, closes or a full refresh. Failed, notLoaded,
    // unknown-status and mismatched reads are retried every time.
    #[tokio::test]
    async fn confirmed_helpers_are_not_reread_until_revalidated() {
        let temp = tempfile::tempdir().unwrap();
        let path = temp.path().join("owner.sock");
        let listener = tokio::net::UnixListener::bind(&path).unwrap();
        let server = async {
            let mut ws = accept_async(listener.accept().await.unwrap().0).await.unwrap();
            macro_rules! send {
                ($msg:expr) => {
                    ws.send(Message::text($msg.to_string())).await.unwrap()
                };
            }
            macro_rules! answer {
                ($method:literal, $key:expr, $kind:literal, $body:expr) => {{
                    let frame = ws.next().await.unwrap().unwrap();
                    let msg: Value = serde_json::from_str(frame.to_text().unwrap()).unwrap();
                    assert_eq!((msg["method"].as_str(), msg["params"]["threadId"].as_str()), (Some($method), $key));
                    let mut reply = json!({"id":msg["id"]});
                    reply[$kind] = $body;
                    send!(reply);
                }};
            }
            let user = |id: &str| json!({"thread":{"id":id,"threadSource":"user","status":{"type":"active"}}});
            let title =
                |id: &str, kind: &str| json!({"thread":{"id":id,"threadSource":"thread_title","status":{"type":kind}}});
            let all = json!({"data":["a","e","h","n","u","w"]});
            let busy = json!({"code":-32000,"message":"busy"});
            let note =
                |method: &str, id: &str| json!({"method":method,"params":{"threadId":id,"status":{"type":"active"}}});
            answer!("initialize", None, "result", json!({}));
            ws.next().await.unwrap().unwrap();
            for first in [true, false] {
                answer!("thread/loaded/list", None, "result", all.clone());
                answer!("thread/read", Some("a"), "result", user("a"));
                answer!("thread/read", Some("e"), "error", busy.clone());
                if first {
                    answer!("thread/read", Some("h"), "result", title("h", "idle"));
                }
                answer!("thread/read", Some("n"), "result", title("n", "notLoaded"));
                answer!("thread/read", Some("u"), "result", title("u", "paused"));
                answer!("thread/read", Some("w"), "result", title("x", "idle"));
                if first {
                    for (method, id) in [
                        ("thread/status/changed", "h"),
                        ("thread/name/updated", "h"),
                        ("turn/completed", "h"),
                        ("thread/status/changed", "a"),
                    ] {
                        send!(note(method, id));
                    }
                }
            }
            // Unloaded, then the same ID reopened as a user thread.
            answer!("thread/loaded/list", None, "result", json!({"data":["a"]}));
            answer!("thread/loaded/list", None, "result", json!({"data":["a","h"]}));
            answer!("thread/read", Some("h"), "result", user("h"));
            // Full refresh rechecks every ID; a close invalidates the cache.
            answer!("thread/loaded/list", None, "result", json!({"data":["a","h"]}));
            answer!("thread/read", Some("a"), "result", user("a"));
            answer!("thread/read", Some("h"), "result", title("h", "idle"));
            send!(json!({"method":"thread/closed","params":{"threadId":"h"}}));
            answer!("thread/loaded/list", None, "result", json!({"data":["a","h"]}));
            // A restart interleaved with a reply for the old helper must win,
            // even if other notifications have filled the invalidation set.
            for i in 0..MAX_THREADS {
                send!(note("thread/status/changed", &format!("other-{i}")));
            }
            send!(json!({"method":"thread/started","params":{"thread":{"id":"h"}}}));
            answer!("thread/read", Some("h"), "result", title("h", "idle"));
            answer!("thread/loaded/list", None, "result", json!({"data":["a","h"]}));
            answer!("thread/read", Some("h"), "result", user("h"));
            assert!(!matches!(ws.next().await, Some(Ok(Message::Text(_)))), "no extra requests");
        };
        let client = async {
            let mut c = Client::connect(&path).await.unwrap();
            let ids = |r: &Roster| r.keys().cloned().collect::<Vec<_>>();
            let r = reconcile(&mut c, &Roster::new(), true).await.unwrap();
            assert_eq!(ids(&r), ["a"]);
            assert_eq!(c.hidden.iter().collect::<Vec<_>>(), ["h"]);
            for _ in 0..4 {
                assert!(c.receive().await.unwrap().is_none());
            }
            assert_eq!(c.dirty.iter().collect::<Vec<_>>(), ["a"], "a known helper's noise is ignored");
            let r = reconcile(&mut c, &r, false).await.unwrap();
            assert_eq!(c.hidden.iter().collect::<Vec<_>>(), ["h"]);
            let r = reconcile(&mut c, &r, false).await.unwrap();
            assert!(c.hidden.is_empty(), "pruned once unloaded");
            let r = reconcile(&mut c, &r, false).await.unwrap();
            assert_eq!(ids(&r), ["a", "h"], "a reused ID reappears");
            let r = reconcile(&mut c, &r, true).await.unwrap();
            assert_eq!((ids(&r), c.hidden.len()), (vec!["a".to_owned()], 1));
            assert!(c.receive().await.unwrap().is_none());
            assert!(c.hidden.is_empty() && c.dirty.contains("h"));
            let r = reconcile(&mut c, &r, false).await.unwrap();
            assert!(c.hidden.is_empty() && !c.dirty.contains("h"));
            assert_eq!(c.dirty.len(), MAX_THREADS);
            let r = reconcile(&mut c, &r, false).await.unwrap();
            assert_eq!(ids(&r), ["a", "h"]);
            drop(c);
        };
        timeout(Duration::from_secs(5), async { tokio::join!(server, client) }).await.unwrap();
    }

    // Shapes from the Codex app-server v2 protocol: status, exitCode,
    // commandActions and fileChange changes. Output and diffs never show.
    #[test]
    fn tool_summaries_use_status_single_actions_and_file_counts() {
        let mut budget = MAX_CHAT;
        let mut run = |extra: Value| {
            let mut v = json!({"type":"commandExecution","command":"cargo test","aggregatedOutput":"secret"});
            v.as_object_mut().unwrap().extend(extra.as_object().unwrap().clone());
            item(&v, &mut budget)
        };
        let tool = |s: &str| Some(Said::Tool(s.into()));
        let fail = |s: &str| Some(Said::Failure(s.into()));
        assert_eq!(run(json!({"status":"inProgress"})), tool("Run cargo test (running)"));
        assert_eq!(run(json!({"status":"completed","exitCode":0})), tool("Run cargo test"));
        assert_eq!(run(json!({"status":"failed","exitCode":101})), fail("Failed: Run cargo test (exit 101)"));
        assert_eq!(run(json!({"status":"declined"})), fail("Declined: Run cargo test"));
        let read = json!({"type":"read","command":"cat src/a.rs","name":"a.rs","path":"/w/src/a.rs"});
        assert_eq!(run(json!({"status":"completed","commandActions":[read]})), tool("Read a.rs"));
        let search = json!({"type":"search","command":"rg foo src","query":"foo\nbar","path":"src"});
        assert_eq!(run(json!({"commandActions":[search]})), tool("Search foo in src"));
        let list = json!({"type":"listFiles","command":"ls src","path":"src"});
        assert_eq!(
            run(json!({"status":"failed","exitCode":2,"commandActions":[list]})),
            fail("Failed: List src (exit 2)")
        );
        let unclear = [json!([read, list]), json!([{"type":"unknown","path":"x"}]), json!([{"type":"listFiles"}])];
        for actions in unclear {
            assert_eq!(run(json!({"commandActions":actions})), tool("Run cargo test"));
        }
        let mut edit = |changes: Value| item(&json!({"type":"fileChange","changes":changes}), &mut budget);
        let one = json!({"path":"src/a.rs","kind":{"type":"update"},"diff":"secret"});
        assert_eq!(edit(json!([one])), tool("Edit src/a.rs"));
        assert_eq!(edit(json!([one, one])), tool("Edit src/a.rs"));
        assert_eq!(edit(json!([one, {"path":"src/b.rs"}])), tool("Edit 2 files"));
    }

    // Controls need an online snapshot, the still-open connection and a
    // direct thread; a pinned source or an offline owner never exposes them.
    #[test]
    fn controls_only_for_a_live_direct_thread_on_the_automatic_socket() {
        let (controls, rx) = actions::channel();
        let mut row = metadata(&json!({"id":"a","status":{"type":"idle"}}), "a").unwrap();
        row.direct = true;
        let live = Snapshot { threads: Arc::from([row]), online: true, controls: Some(controls), ..Default::default() };
        assert!(live.controls("a").is_some() && live.controls("b").is_none());
        assert!(Snapshot { online: false, ..live.clone() }.controls("a").is_none());
        let table = ProcessTable::from_procs(Vec::new());
        let tmp = tempfile::tempdir().unwrap();
        for source in [Source::Pinned(tmp.path().join("x.sock")), Source::Auto(tmp.path().to_owned())] {
            let pinned = matches!(source, Source::Pinned(_));
            let (mut monitor, tx) = owned(tmp.path(), &table);
            monitor.source = source;
            tx.send_replace(live.clone());
            assert_eq!(monitor.update(&table, None).unwrap().controls("a").is_some(), !pinned);
            if !pinned {
                tx.send_modify(|s| s.online = false);
                assert!(monitor.update(&table, None).unwrap().controls.is_none());
            }
        }
        drop(rx);
        assert!(live.controls("a").is_none(), "closed connection");
    }
}
