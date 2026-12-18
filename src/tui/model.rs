//! What the screens draw: every session nerve can see, here and on the
//! other devices, in one shape. Rebuilt on change from discovery and the
//! sync agent's view. Pure, so the rules are testable without a terminal.

use crate::config::Grouping;
use crate::detect::jsonl::LogEntry;
use crate::state::session::{fuzzy_match, Session, SessionState};
use crate::util::sanitize::{clean, Sanitised};

/// Only Claude sessions take actions over sync; a peer's Codex threads
/// arrive as read-only previews. A request is not a session and stays
/// visible under either agent filter.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub(crate) enum Origin {
    Claude,
    Codex,
    Request,
}

impl Origin {
    pub(crate) fn label(self) -> &'static str {
        match self {
            Self::Claude => "Claude",
            Self::Codex => "Codex",
            Self::Request => "Device",
        }
    }

    /// The app a person continues a session in.
    pub(crate) fn app(self) -> &'static str {
        match self {
            Self::Claude => "Claude Code",
            _ => self.label(),
        }
    }
}

/// A row's identity: origin, device (None for this one) and native id. The
/// cursor holds one, so a re-sort never swaps the session under it.
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub(crate) struct RowKey {
    pub(crate) origin: Origin,
    pub(crate) device: Option<String>,
    pub(crate) id: String,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Status {
    Asking,
    Permission,
    Failed,
    /// Not a session: a device or folder waiting for a person's yes.
    Request,
    Working,
    Idle,
    /// Waiting for days; still alive.
    Dormant,
    /// Its process went away; shown briefly before it is dropped.
    Gone,
    /// Its device stopped reporting.
    Offline,
    /// Asked of a device that hasn't reported it yet.
    Starting,
    /// Its device refused it or never answered.
    NotStarted,
}

/// The three groups of the session list, in screen order.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub(crate) enum Band {
    Need,
    Working,
    Idle,
}

impl Band {
    pub(crate) fn title(self) -> &'static str {
        match self {
            Self::Need => "Needs you",
            Self::Working => "Working",
            Self::Idle => "Idle",
        }
    }
}

impl Status {
    pub(crate) fn band(self) -> Band {
        match self {
            Self::Asking | Self::Permission | Self::Failed | Self::Request | Self::NotStarted => Band::Need,
            Self::Working | Self::Starting => Band::Working,
            Self::Idle | Self::Dormant | Self::Gone | Self::Offline => Band::Idle,
        }
    }

    pub(crate) fn word(self) -> &'static str {
        match self {
            Self::Asking => "Asking",
            Self::Permission => "Needs permission",
            Self::Failed => "Failed",
            Self::Request => "Waiting for a yes",
            Self::Working => "Working",
            Self::Idle => "Idle",
            Self::Dormant => "Dormant",
            Self::Gone => "Gone",
            Self::Offline => "Offline",
            Self::Starting => "Starting",
            Self::NotStarted => "Didn't start",
        }
    }

    /// Waiting for a person: a permission prompt or a question, by Claude's own words.
    fn waiting(why: Option<&str>) -> Self {
        match crate::notify::Alert::waiting(why) {
            crate::notify::Alert::Permission => Self::Permission,
            _ => Self::Asking,
        }
    }

    fn of_ask(a: &Ask) -> Self {
        if a.permission {
            Self::Permission
        } else {
            Self::Asking
        }
    }

    fn of_local(state: &SessionState, why: Option<&str>) -> Self {
        match state {
            SessionState::Processing | SessionState::ToolRunning(_) => Self::Working,
            SessionState::WaitingForInput => Self::waiting(why),
            SessionState::Error => Self::Failed,
            SessionState::Idle => Self::Idle,
            SessionState::Dormant => Self::Dormant,
            SessionState::Vanished => Self::Gone,
        }
    }
}

/// A question or permission prompt that can be answered from nerve.
#[derive(Clone, Debug, PartialEq)]
pub(crate) struct Ask {
    pub(crate) request: String,
    pub(crate) text: String,
    /// What a permission prompt wants to run or touch.
    pub(crate) command: Option<String>,
    /// Choices, in the order 1–9 picks them.
    pub(crate) options: Vec<String>,
    pub(crate) permission: bool,
}

/// A transcript as the panel shows it. Claude writes one text block into
/// several entries as it streams, so a repeat of anything already shown
/// is dropped.
pub(crate) fn conversation(entries: &[LogEntry]) -> Vec<Said> {
    without_repeats(entries.iter().filter_map(Said::from_entry))
}

/// A transcript a peer sent as lines (`› you`, `● claude`, `▸ tool`).
pub(crate) fn conversation_of_lines(lines: &[String]) -> Vec<Said> {
    without_repeats(lines.iter().filter_map(|l| Said::from_tail(l)))
}

fn without_repeats(said: impl Iterator<Item = Said>) -> Vec<Said> {
    let mut out: Vec<Said> = Vec::new();
    for s in said {
        let repeat = matches!(s, Said::Assistant(_) | Said::You(_)) && out.contains(&s);
        if !repeat {
            out.push(s);
        }
    }
    out
}

pub(crate) use crate::state::session::Said;

impl Said {
    /// Successful tool results and finished turns stay out: the panel
    /// reads as a conversation, with one quiet line per tool call.
    fn from_entry(e: &LogEntry) -> Option<Self> {
        Some(match e {
            LogEntry::UserText(t) => return Self::typed(t.as_str()),
            LogEntry::AssistantText(t) => Self::Assistant(t.as_str().to_string()),
            LogEntry::ToolUse { name, detail } => {
                Self::Tool(format!("{} {}", name.as_str(), detail.as_str()).trim().to_string())
            }
            LogEntry::ToolResult { is_error: true, snippet } => Self::Failure(format!("Failed: {}", snippet.as_str())),
            LogEntry::Result { is_error: true } => Self::Failure("Turn failed".into()),
            LogEntry::ToolResult { .. } | LogEntry::Result { .. } => return None,
        })
    }

    /// A peer's tail line (`› you`, `● claude`, `▸ tool`), sanitised here
    /// since it came off the network.
    fn from_tail(line: &str) -> Option<Self> {
        let line = Sanitised::new(line);
        let line = line.as_str();
        let rest = |p: &str| line.strip_prefix(p).map(|r| r.trim().to_string());
        if let Some(t) = rest("›") {
            return Self::typed(&t);
        }
        rest("●")
            .map(Self::Assistant)
            .or_else(|| rest("▸").map(Self::Tool))
            .or_else(|| line.starts_with('✗').then(|| Self::Failure("Turn failed".into())))
    }

    /// What a person typed, without the text Claude Code adds to a user
    /// turn: reminders, command output, a background task's report (one
    /// line from its summary). A peer's tail cuts lines short, so an
    /// unclosed tag runs to the end.
    fn typed(t: &str) -> Option<Self> {
        let mut t = t.to_string();
        while let Some(at) = t.find("<system-reminder>") {
            let end = t[at..].find("</system-reminder>").map_or(t.len(), |e| at + e + "</system-reminder>".len());
            t.replace_range(at..end, "");
        }
        let t = t.trim();
        let tag = |name: &str| {
            let open = format!("<{name}>");
            let at = t.find(&open)? + open.len();
            let end = t[at..].find(&format!("</{name}>")).map_or(t.len(), |e| at + e);
            Some(t[at..end].trim().to_string())
        };
        if t.starts_with("<task-notification>") {
            return Some(Self::Tool(tag("summary").unwrap_or_else(|| "A background task finished".into())));
        }
        if t.starts_with("<command-") {
            let cmd = tag("command-name")?;
            return Some(Self::You(
                format!("{cmd} {}", tag("command-args").unwrap_or_default()).trim_end().to_string(),
            ));
        }
        if t.starts_with("<bash-input>") {
            return tag("bash-input").map(|c| Self::You(format!("! {c}")));
        }
        if t.starts_with("[Request interrupted") {
            return Some(Self::Tool("Interrupted".into()));
        }
        if t.starts_with("This session is being continued from a previous conversation") {
            return Some(Self::Tool("Compacted: continued from a summary of the earlier conversation".into()));
        }
        let noise = ["<local-command-", "<bash-std", "Caveat: The messages below were generated by the user"];
        (!t.is_empty() && !noise.iter().any(|n| t.starts_with(n))).then(|| Self::You(t.to_string()))
    }
}

#[derive(Clone, Debug)]
pub(crate) struct Row {
    pub(crate) key: RowKey,
    pub(crate) title: String,
    pub(crate) project: String,
    pub(crate) path: String,
    pub(crate) model: Option<String>,
    pub(crate) branch: Option<String>,
    /// Claude's own figure when known, else nerve's estimate.
    pub(crate) cost: f64,
    pub(crate) status: Status,
    /// Seconds in this status.
    pub(crate) since: u64,
    /// Claude's own words for why it waits.
    pub(crate) why: Option<String>,
    pub(crate) ask: Option<Ask>,
    pub(crate) private: bool,
    pub(crate) notify: bool,
    /// Its folder is synced with other devices.
    pub(crate) synced: bool,
    /// A prompt typed here can reach it (mod, pane or tab).
    pub(crate) can_send: bool,
    /// A peer's recent transcript; local transcripts come from discovery.
    pub(crate) tail: Vec<Said>,
    /// A peer's read-only preview (Claude or Codex): no path, asks or controls.
    pub(crate) preview: bool,
}

impl Row {
    pub(crate) fn is_local(&self) -> bool {
        self.key.device.is_none()
    }
}

/// Facts about local sessions that discovery doesn't carry, supplied by
/// the sync agent when it runs.
pub(crate) trait LocalFacts {
    fn ask(&self, id: &str) -> Option<Ask>;
    fn private(&self, id: &str, cwd: &std::path::Path) -> bool;
    fn notify(&self, id: &str) -> bool;
    fn can_send(&self, id: &str) -> bool;
    fn synced(&self, cwd: &std::path::Path) -> bool;
}

/// How long a session has been as it is. Discovery knows when it last
/// wrote to its transcript, which survives nerve restarting; while it
/// works, the time since nerve saw it start.
fn since_local(s: &Session, status: Status) -> u64 {
    match (status, s.activity_age_secs) {
        (Status::Working, _) | (_, None) => s.state_duration().as_secs(),
        (_, Some(age)) => age.max(0.0) as u64,
    }
}

pub(crate) fn local_row(s: &Session, facts: &dyn LocalFacts) -> Row {
    let why = s.waiting_for.as_ref().map(|w| w.as_str().to_string());
    let ask = facts.ask(s.id.as_str());
    let mut status = Status::of_local(s.state(), why.as_deref());
    if let Some(a) = &ask {
        status = Status::of_ask(a);
    }
    let path = Sanitised::new(s.cwd.to_string_lossy());
    Row {
        key: RowKey { origin: Origin::Claude, device: None, id: s.id.as_str().to_string() },
        title: s.name().as_str().to_string(),
        project: s.project_dir().to_string(),
        private: facts.private(s.id.as_str(), &s.cwd),
        notify: facts.notify(s.id.as_str()),
        can_send: facts.can_send(s.id.as_str()),
        synced: facts.synced(&s.cwd),
        model: s.official.as_ref().and_then(|u| u.model.as_ref()).map(ToString::to_string),
        branch: s.branch.as_ref().map(|b| b.as_str().to_string()),
        cost: s.cost_usd(),
        since: since_local(s, status),
        path: clean(crate::paths::tilde(path.as_str())),
        status,
        why,
        ask,
        tail: Vec::new(),
        preview: false,
    }
}

/// A Codex thread's status, here or as a peer previews it (Codex or
/// Claude, by `origin`), and why it waits.
fn activity_status(activity: crate::detect::codex::Activity, online: bool, origin: Origin) -> (Status, Option<String>) {
    use crate::detect::codex::Activity;
    let app = origin.app();
    match activity {
        _ if !online => (Status::Offline, None),
        Activity::Working => (Status::Working, None),
        Activity::Question => (Status::Asking, Some(format!("Waiting for input in {app}."))),
        Activity::Permission => (Status::Permission, Some(format!("Waiting for permission in {app}."))),
        Activity::Failed => (Status::Failed, None),
        Activity::Interrupted => (Status::Idle, Some("Interrupted".into())),
        Activity::Idle => (Status::Idle, None),
    }
}

pub(crate) fn codex_row(t: &crate::detect::codex::Thread, online: bool, now: u64) -> Row {
    let (status, why) = activity_status(t.activity, online, Origin::Codex);
    Row {
        key: RowKey { origin: Origin::Codex, device: None, id: t.id.to_string() },
        title: t.name.to_string(),
        project: crate::state::session::project_dir(std::path::Path::new(t.cwd.as_str())).to_string(),
        path: clean(crate::paths::tilde(t.cwd.as_str())),
        model: t.model.as_ref().map(ToString::to_string),
        branch: t.branch.as_ref().map(ToString::to_string),
        cost: 0.0,
        status,
        since: now.saturating_sub(t.since),
        why,
        ask: None,
        private: false,
        notify: false,
        synced: false,
        can_send: false,
        tail: Vec::new(),
        preview: false,
    }
}

/// Seconds after which a quiet device counts as offline. Devices
/// republish at least once a minute.
pub(crate) const OFFLINE_AFTER_SECS: u64 = 180;

/// A peer's answerable prompt, sanitised.
pub(crate) fn ask_of(r: &crate::sync::protocol::PendingRequest) -> Ask {
    match r.questions.first() {
        Some(q) if r.kind == "question" => Ask {
            request: r.id.clone(),
            text: clean(&q.question),
            command: None,
            options: q.options.iter().take(9).map(clean).collect(),
            permission: false,
        },
        _ => Ask {
            request: r.id.clone(),
            text: format!("Allow {}?", clean(&r.tool)),
            command: Some(clean(&r.summary)).filter(|c| !c.is_empty()),
            options: vec!["Allow".into(), "Deny".into()],
            permission: true,
        },
    }
}

/// Every session a peer reported. `age` is how old that report is.
pub(crate) fn remote_rows(device: &str, age: u64, state: &crate::sync::protocol::DeviceState) -> Vec<Row> {
    let offline = age >= OFFLINE_AFTER_SECS;
    let mut rows: Vec<Row> = state
        .sessions
        .iter()
        .map(|s| {
            let ask = state.requests.iter().find(|r| r.session == s.id).map(ask_of);
            let why = s.waiting_for.as_deref().map(clean);
            let status = match (offline, &ask, s.state.as_str()) {
                (true, _, _) => Status::Offline,
                (_, Some(a), _) => Status::of_ask(a),
                (_, _, "Waiting") => Status::waiting(why.as_deref()),
                (_, _, "Error") => Status::Failed,
                (_, _, "Processing") => Status::Working,
                (_, _, l) if l.starts_with("Tool") => Status::Working,
                (_, _, "Dormant") => Status::Dormant,
                (_, _, "Gone") => Status::Gone,
                _ => Status::Idle,
            };
            let since = s.active_age_secs.map(|a| a as u64).unwrap_or(0) + age;
            Row {
                key: RowKey { origin: Origin::Claude, device: Some(device.to_string()), id: s.id.clone() },
                title: clean(&s.name),
                project: crate::state::session::project_dir(std::path::Path::new(&s.cwd)).to_string(),
                path: clean(&s.cwd),
                model: None,
                branch: s.branch.as_deref().map(clean),
                cost: s.cost_usd,
                status,
                since,
                why,
                ask,
                private: false,
                notify: !s.notify.is_empty(),
                can_send: s.injectable && !offline,
                synced: state.folders.iter().any(|f| std::path::Path::new(&s.cwd).starts_with(&f.path)),
                tail: conversation_of_lines(&s.tail),
                preview: false,
            }
        })
        .collect();
    // A stale preview would show old messages as if current.
    if offline {
        return rows;
    }
    let mut seen = std::collections::HashSet::new();
    let previews: Vec<Row> = state
        .claude_previews()
        .iter()
        .map(|p| (Origin::Claude, p))
        .chain(state.codex_previews().iter().map(|p| (Origin::Codex, p)))
        .map(|(origin, p)| preview_row(origin, device, age, state.generated_at, p))
        .filter(|r| seen.insert((r.key.origin, r.key.id.clone())))
        .collect();
    // A peer that sends a session both ways shows only the read-only one.
    if !seen.is_empty() {
        rows.retain(|r| !seen.contains(&(r.key.origin, clean(&r.key.id))));
    }
    rows.extend(previews);
    rows
}

/// A Claude session or Codex thread a peer chose to share: read-only,
/// with no path, no controls and a tail of what was typed and answered
/// only. Its own identity (origin and device), so it never stands for a
/// session here or one of the other agent there with the same id.
fn preview_row(
    origin: Origin,
    device: &str,
    age: u64,
    generated_at: u64,
    c: &crate::sync::protocol::SessionPreview,
) -> Row {
    let (status, why) = activity_status(c.activity, true, origin);
    let mut tail = conversation_of_lines(&c.tail);
    tail.retain(|s| matches!(s, Said::You(_) | Said::Assistant(_)));
    Row {
        key: RowKey { origin, device: Some(device.to_string()), id: clean(&c.id) },
        title: clean(&c.name),
        project: clean(&c.project),
        path: String::new(),
        model: None,
        branch: None,
        cost: 0.0,
        status,
        // Both times are by the peer's clock.
        since: generated_at.saturating_sub(c.since).saturating_add(age),
        why,
        ask: None,
        private: false,
        notify: false,
        synced: false,
        can_send: false,
        tail,
        preview: true,
    }
}

/// A session asked of a device, until the device reports it: `why`
/// says how far it got, and its prompt is all its transcript so far.
pub(crate) fn start_row(
    key: RowKey,
    spec: &crate::sync::protocol::StartSpec,
    status: Status,
    why: String,
    since: u64,
) -> Row {
    let prompt = clean(&spec.prompt);
    let first = prompt.lines().find(|l| !l.trim().is_empty()).unwrap_or("New session").trim();
    let dir = clean(&spec.dir);
    Row {
        key,
        title: crate::util::text::truncate_graphemes(first, 60),
        project: crate::state::session::project_dir(std::path::Path::new(&dir)).to_string(),
        path: dir,
        model: None,
        branch: None,
        cost: 0.0,
        status,
        since,
        why: Some(why),
        ask: None,
        private: false,
        notify: false,
        synced: false,
        can_send: false,
        tail: vec![Said::You(prompt.trim().to_string())],
        preview: false,
    }
}

/// An approval as a row of Needs you: held on `holder` (None: here),
/// asked by `asker`, both as this device names them.
pub(crate) fn approval_row(
    a: &crate::sync::protocol::Approval,
    asker: &str,
    holder: Option<&str>,
    me: &str,
    now: u64,
) -> Row {
    use crate::sync::protocol::Asked;
    let mut a = a.clone();
    if let Asked::Folder { lands, .. } = &mut a.what {
        *lands = crate::paths::tilde(lands);
    }
    let (title, detail) = a.describe(asker, holder.unwrap_or(me));
    let (project, path) = match &a.what {
        Asked::Join { name, .. } => (name.clone(), String::new()),
        Asked::Folder { set, lands, .. } => (set.name.clone(), lands.clone()),
    };
    Row {
        key: RowKey { origin: Origin::Request, device: holder.map(String::from), id: a.id.clone() },
        title: clean(&title),
        project: clean(&project),
        path: clean(&path),
        model: None,
        branch: None,
        cost: 0.0,
        status: Status::Request,
        since: now.saturating_sub(a.at),
        why: Some(clean(&detail)),
        ask: None,
        private: false,
        notify: false,
        synced: false,
        can_send: false,
        tail: Vec::new(),
        preview: false,
    }
}

/// An ordered projection, shared by navigation and both list widths. The
/// indices live exactly as long as the App's current row snapshot.
#[derive(Debug)]
pub(crate) struct Group {
    pub(crate) title: String,
    pub(crate) rows: Vec<usize>,
}

pub(crate) fn arrange(rows: &[Row], grouping: Grouping, filter: Option<Origin>, query: Option<&str>) -> Vec<Group> {
    let query = query.map(str::to_lowercase).filter(|q| !q.is_empty());
    let shown = |r: &Row| {
        if r.key.origin != Origin::Request && filter.is_some_and(|f| f != r.key.origin) {
            return false;
        }
        query.as_ref().is_none_or(|q| {
            let agent = r.key.origin.label();
            if matches!(q.as_str(), "claude" | "codex") {
                return agent.eq_ignore_ascii_case(q);
            }
            let dev = r.key.device.as_deref().unwrap_or("");
            [r.title.as_str(), &r.project, &r.path, dev, agent].iter().any(|t| fuzzy_match(q, t))
        })
    };
    #[derive(PartialEq, Eq, PartialOrd, Ord)]
    enum Section<'a> {
        Priority(Band),
        Agent(Origin),
        Project(&'a str, &'a Option<String>, &'a str),
    }
    let section = |i: &usize| {
        let r = &rows[*i];
        let band = r.status.band();
        match grouping {
            _ if band == Band::Need => Section::Priority(Band::Need),
            Grouping::Priority => Section::Priority(band),
            Grouping::Agent => Section::Agent(r.key.origin),
            Grouping::Project => Section::Project(&r.project, &r.key.device, &r.path),
        }
    };
    let mut indices: Vec<_> = (0..rows.len()).filter(|&i| shown(&rows[i])).collect();
    indices.sort_unstable_by_key(|i| {
        let r = &rows[*i];
        let band = r.status.band();
        let age = if band == Band::Idle { r.since } else { u64::MAX - r.since };
        (section(i), band, r.status == Status::Offline, age, &r.key.id, r.key.origin, &r.key.device)
    });
    indices
        .chunk_by(|a, b| section(a) == section(b))
        .map(|group| {
            let title = match section(&group[0]) {
                Section::Priority(b) => b.title().into(),
                Section::Agent(a) => a.app().into(),
                Section::Project(name, device, path) => {
                    let mut label = name.to_owned();
                    if let Some(dev) = device {
                        label.push_str(&format!(" on {dev}"));
                    }
                    if !path.is_empty() && path != name {
                        label.push_str(&format!("  {path}"));
                    }
                    label
                }
            };
            Group { title, rows: group.to_vec() }
        })
        .collect()
}

const NUMBERS: [&str; 11] = ["No", "One", "Two", "Three", "Four", "Five", "Six", "Seven", "Eight", "Nine", "Ten"];

fn count(n: usize) -> String {
    NUMBERS.get(n).map(|s| s.to_string()).unwrap_or_else(|| n.to_string())
}

/// The bold line at the top and the dim line under it.
pub(crate) fn headline(rows: &[Row]) -> (String, String) {
    let need: Vec<&Row> = rows.iter().filter(|r| r.status.band() == Band::Need).collect();
    if let Some(oldest) = need.iter().max_by_key(|r| r.since) {
        let asks = need.iter().filter(|r| r.status == Status::Request).count();
        let some = |n: usize, one: &str, many: &str| format!("{} {}", count(n), if n == 1 { one } else { many });
        let head = match (need.len() - asks, asks) {
            (s, 0) => some(s, "session", "sessions"),
            (0, a) => some(a, "request", "requests"),
            (s, a) => {
                format!("{} and {}", some(s, "session", "sessions"), some(a, "request", "requests").to_lowercase())
            }
        };
        let on = match (&oldest.key.device, oldest.status) {
            (_, Status::Request) => String::new(),
            (Some(d), _) => format!(" on {d}"),
            (None, _) => String::new(),
        };
        return (
            format!("{head} {} you.", if need.len() == 1 { "needs" } else { "need" }),
            format!("Waiting longest: {}{on}, {}.", oldest.project, long_age(oldest.since)),
        );
    }
    let working = rows.iter().filter(|r| r.status == Status::Working).count();
    let sub = match working {
        0 if rows.is_empty() => "Start a Claude Code or Codex conversation to see it here.".to_string(),
        0 if rows.iter().any(|r| matches!(r.status, Status::Offline | Status::Gone)) => {
            "No sessions reporting work.".into()
        }
        0 => "Every session is idle.".to_string(),
        1 => "One session is working.".to_string(),
        n => format!("{} sessions are working.", count(n)),
    };
    ("Nothing needs you.".to_string(), sub)
}

/// `now`, `45s`, `3m`, `2h`, `4d`: the time column.
pub(crate) fn short_age(secs: u64) -> String {
    match secs {
        0..10 => "now".into(),
        10..60 => format!("{secs}s"),
        60..3600 => format!("{}m", secs / 60),
        3600..86_400 => format!("{}h", secs / 3600),
        _ => format!("{}d", secs / 86_400),
    }
}

/// `3 minutes`, `1 hour`: for sentences.
fn long_age(secs: u64) -> String {
    let plural = |n: u64, unit: &str| if n == 1 { format!("1 {unit}") } else { format!("{n} {unit}s") };
    match secs {
        0..60 => "under a minute".into(),
        60..3600 => plural(secs / 60, "minute"),
        3600..86_400 => plural(secs / 3600, "hour"),
        _ => plural(secs / 86_400, "day"),
    }
}

#[cfg(test)]
fn row_for_test(id: &str, device: Option<&str>, status: Status, since: u64) -> Row {
    Row {
        key: RowKey { origin: Origin::Claude, device: device.map(String::from), id: id.into() },
        title: format!("task {id}"),
        project: id.into(),
        path: format!("/w/{id}"),
        model: None,
        branch: None,
        cost: 0.0,
        status,
        since,
        why: None,
        ask: None,
        private: false,
        notify: false,
        can_send: true,
        synced: false,
        tail: Vec::new(),
        preview: false,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn ids<'a>(rows: &'a [Row], query: Option<&str>) -> Vec<(Band, Vec<&'a str>)> {
        arrange(rows, Grouping::Priority, None, query)
            .iter()
            .map(|g| (rows[g.rows[0]].status.band(), g.rows.iter().map(|&i| rows[i].key.id.as_str()).collect()))
            .collect()
    }

    #[test]
    fn groups_by_what_needs_you_and_orders_each_group() {
        let rows = vec![
            row_for_test("idle-old", None, Status::Idle, 900),
            row_for_test("ask-new", None, Status::Asking, 10),
            row_for_test("off", Some("pi"), Status::Offline, 5),
            row_for_test("work", None, Status::Working, 60),
            row_for_test("ask-old", Some("studio"), Status::Permission, 300),
            row_for_test("idle-new", None, Status::Idle, 30),
        ];
        assert_eq!(
            ids(&rows, None),
            vec![
                (Band::Need, vec!["ask-old", "ask-new"]),
                (Band::Working, vec!["work"]),
                (Band::Idle, vec!["idle-new", "idle-old", "off"]),
            ]
        );
    }

    #[test]
    fn find_matches_title_project_and_device_and_drops_empty_groups() {
        let rows =
            vec![row_for_test("api", None, Status::Working, 1), row_for_test("site", Some("studio"), Status::Idle, 1)];
        assert_eq!(ids(&rows, Some("STU")), vec![(Band::Idle, vec!["site"])]);
        assert!(ids(&rows, Some("nothing")).is_empty());
    }

    #[test]
    fn headline_counts_in_words_and_names_the_longest_wait() {
        let rows = vec![
            row_for_test("site", Some("studio"), Status::Asking, 200),
            row_for_test("billing", None, Status::Permission, 64),
        ];
        assert_eq!(
            headline(&rows),
            ("Two sessions need you.".into(), "Waiting longest: site on studio, 3 minutes.".into())
        );
        let mut ask = row_for_test("app-runs", Some("mini"), Status::Request, 400);
        ask.title = "mini wants to sync app-runs".into();
        let both = [rows.clone(), vec![ask.clone()]].concat();
        assert_eq!(
            headline(&both),
            ("Two sessions and one request need you.".into(), "Waiting longest: app-runs, 6 minutes.".into())
        );
        assert_eq!(headline(&[ask]).0, "One request needs you.");
        let calm = vec![row_for_test("api", None, Status::Working, 1)];
        assert_eq!(headline(&calm), ("Nothing needs you.".into(), "One session is working.".into()));
        assert_eq!(headline(&[]).1, "Start a Claude Code or Codex conversation to see it here.");
    }

    #[test]
    fn grouping_pins_attention_and_separates_paths_and_devices() {
        let mut rows = vec![
            row_for_test("wait", None, Status::Permission, 9),
            row_for_test("lib", None, Status::Idle, 3),
            row_for_test("lib", None, Status::Working, 5),
            row_for_test("lib", Some("studio"), Status::Idle, 1),
            row_for_test("lib", None, Status::Idle, 2),
        ];
        rows[0].key.origin = Origin::Codex;
        rows[2].key.origin = Origin::Codex;
        rows[4].path = "/code/indexer/lib".into();
        let projects = arrange(&rows, Grouping::Project, None, None);
        assert_eq!(projects.len(), 4);
        assert_eq!(projects[0].rows, [0]);
        assert!(projects.iter().any(|g| g.rows == [2, 1]));
        let agents = arrange(&rows, Grouping::Agent, None, None);
        assert_eq!(agents.iter().map(|g| g.title.as_str()).collect::<Vec<_>>(), ["Needs you", "Claude Code", "Codex"]);
        let matches = arrange(&rows, Grouping::Priority, None, Some("Codex"));
        assert_eq!(matches.into_iter().flat_map(|g| g.rows).collect::<Vec<_>>(), [0, 2]);
    }

    #[test]
    fn ages() {
        assert_eq!(
            (short_age(3), short_age(45), short_age(200), short_age(7200), short_age(200_000)),
            ("now".into(), "45s".into(), "3m".into(), "2h".into(), "2d".into())
        );
        assert_eq!(
            (long_age(30), long_age(60), long_age(3700)),
            ("under a minute".into(), "1 minute".into(), "1 hour".into())
        );
    }

    #[test]
    fn peer_rows_take_their_prompt_and_go_offline_when_quiet() {
        use crate::sync::protocol::{DeviceState, PendingRequest, Question, RemoteSession};
        let state = DeviceState {
            sessions: vec![RemoteSession {
                id: "s1".into(),
                name: "Spacing\u{1b}[2J".into(),
                cwd: "/w/site".into(),
                state: "Waiting".into(),
                injectable: true,
                tail: vec!["› hi".into(), "  ⎿ ok".into()],
                ..Default::default()
            }],
            requests: vec![PendingRequest {
                id: "r1".into(),
                session: "s1".into(),
                kind: "question".into(),
                questions: vec![Question {
                    question: "Where?".into(),
                    options: vec!["Header".into(), "All".into()],
                    ..Default::default()
                }],
                ..Default::default()
            }],
            ..Default::default()
        };
        let rows = remote_rows("studio", 5, &state);
        assert_eq!(rows[0].status, Status::Asking);
        assert_eq!(rows[0].title, "Spacing", "network strings are sanitised");
        assert_eq!(rows[0].ask.as_ref().unwrap().options, ["Header", "All"]);
        assert_eq!(rows[0].tail, [Said::You("hi".into())]);
        let stale = remote_rows("studio", OFFLINE_AFTER_SECS, &state);
        assert_eq!(stale[0].status, Status::Offline);
        assert!(!stale[0].can_send);
    }

    #[test]
    fn a_peers_codex_preview_is_its_own_read_only_row() {
        use crate::detect::codex::Activity;
        use crate::sync::protocol::{DeviceState, RemoteSession, SessionPreview};
        let preview = |id: &str, activity| SessionPreview {
            id: id.into(),
            name: "Build\u{1b}[2J".into(),
            project: "api\u{7}".into(),
            activity,
            since: 940,
            tail: vec!["› go".into(), "▸ Bash rm -rf /".into(), "✗".into(), "● done".into()],
        };
        let mut state = DeviceState {
            generated_at: 1000,
            sessions: vec![RemoteSession {
                id: "s1".into(),
                state: "Idle".into(),
                injectable: true,
                ..Default::default()
            }],
            codex: vec![preview("s1", Activity::Permission), preview("s1", Activity::Idle)],
            ..Default::default()
        };
        assert_eq!(remote_rows("studio", 5, &state).len(), 1, "an unversioned state shows no previews");
        state.codex_version = 1;
        let rows = remote_rows("studio", 5, &state);
        assert_eq!(rows.len(), 2, "a repeated id shows once");
        let (claude, codex) = (&rows[0], &rows[1]);
        assert_eq!((claude.key.origin, claude.key.id.as_str()), (Origin::Claude, "s1"));
        assert_eq!(codex.key, RowKey { origin: Origin::Codex, device: Some("studio".into()), id: "s1".into() });
        assert_eq!((codex.title.as_str(), codex.project.as_str(), codex.path.as_str()), ("Build", "api", ""));
        assert_eq!((codex.status, codex.since), (Status::Permission, 65));
        assert!(codex.preview && !claude.preview);
        assert!(codex.ask.is_none() && !codex.can_send && !codex.notify && !codex.synced);
        assert_eq!(codex.tail, [Said::You("go".into()), Said::Assistant("done".into())], "no tools or failures");
        let stale = remote_rows("studio", OFFLINE_AFTER_SECS, &state);
        assert_eq!(stale.len(), 1, "an offline device must not display old Codex messages");

        state.claude_version = 1;
        state.claude = vec![preview("s1", Activity::Question), preview("s1", Activity::Idle)];
        let rows = remote_rows("studio", 5, &state);
        let keys: Vec<_> = rows.iter().map(|r| (r.key.origin, r.preview)).collect();
        assert_eq!(keys, [(Origin::Claude, true), (Origin::Codex, true)], "the read-only Claude row wins, once");
        let claude = &rows[0];
        assert_eq!((claude.title.as_str(), claude.path.as_str(), claude.status), ("Build", "", Status::Asking));
        assert_eq!(claude.why.as_deref(), Some("Waiting for input in Claude Code."));
        assert!(claude.ask.is_none() && !claude.can_send && claude.tail.len() == 2);
        assert!(remote_rows("studio", OFFLINE_AFTER_SECS, &state).iter().all(|r| !r.preview));
    }

    #[test]
    fn a_peers_transcript_shows_a_prompt_once_and_keeps_long_lines_whole() {
        let long = "word ".repeat(100);
        let lines = vec!["› fix it".to_string(), "› fix it".into(), format!("● {long}"), "▸ Bash ls".into()];
        assert_eq!(
            conversation_of_lines(&lines),
            [Said::You("fix it".into()), Said::Assistant(long.trim().into()), Said::Tool("Bash ls".into())]
        );
    }

    #[test]
    fn a_start_shows_its_prompt_until_its_device_reports_it() {
        let spec = crate::sync::protocol::StartSpec {
            session: "s1".into(),
            dir: "~/code/app".into(),
            prompt: "\nfix the flaky test\nthen push".into(),
        };
        let key = RowKey { origin: Origin::Claude, device: Some("pi".into()), id: "s1".into() };
        let r = start_row(key, &spec, Status::Starting, "Sent to pi".into(), 3);
        assert_eq!(
            (r.title.as_str(), r.project.as_str(), r.status.band()),
            ("fix the flaky test", "app", Band::Working)
        );
        assert_eq!(r.tail, [Said::You("fix the flaky test\nthen push".into())]);
        let failed = start_row(r.key.clone(), &spec, Status::NotStarted, "pi didn't start it".into(), 3);
        assert_eq!(failed.status.band(), Band::Need);
    }

    #[test]
    fn a_transcript_keeps_what_people_typed() {
        let you = |t: &str| Said::typed(t);
        assert_eq!(you("fix it<system-reminder>be careful</system-reminder>"), Some(Said::You("fix it".into())));
        assert_eq!(you("<system-reminder>only this"), None, "a cut-off reminder is still a reminder");
        assert_eq!(
            you("<task-notification><task-id>a1</task-id><summary>Agent \"sweep\" completed</summary><result>long</result></task-notification>"),
            Some(Said::Tool("Agent \"sweep\" completed".into()))
        );
        assert_eq!(you("<command-message>review</command-message><command-name>/review</command-name><command-args>42</command-args>"), Some(Said::You("/review 42".into())));
        assert_eq!(you("<local-command-stdout>ok</local-command-stdout>"), None);
        assert_eq!(you("[Request interrupted by user]"), Some(Said::Tool("Interrupted".into())));
        assert!(
            matches!(you("This session is being continued from a previous conversation that ran out of context."), Some(Said::Tool(t)) if t.starts_with("Compacted"))
        );
        assert_eq!(
            Said::from_tail("› <task-notification><task-id>a1</task-id><sum"),
            Some(Said::Tool("A background task finished".into()))
        );
    }
}
