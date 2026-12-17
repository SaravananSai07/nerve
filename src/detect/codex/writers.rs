//! Local Codex processes (including private stdio servers) keep the active
//! rollout open for writing. Read-only viewers and old files don't qualify.
use std::collections::BTreeMap;
use std::fs::File;
use std::io::{BufRead, BufReader, Read, Seek, SeekFrom};
use std::os::unix::fs::MetadataExt;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::UNIX_EPOCH;

use serde_json::Value;

use super::{field, id, item, text, Activity, Said, Sanitised, Snapshot, Thread, MAX_CHAT, MAX_TEXT, MAX_THREADS};
use crate::detect::process::{comm_name, ProcessInfo, ProcessTable};
use crate::util::fs::{open_nofollow, FileKey};

const WINDOW: u64 = 256 * 1024;

// Darwin exposes these via <sys/proc_info.h>. libc has the vnode and
// descriptor definitions but not the enclosing vnode_fdinfowithpath.
#[cfg(target_os = "macos")]
fn writable_files(pid: u32, mut visit: impl FnMut(&Path, u64)) -> bool {
    use nix::libc;
    use std::ffi::OsStr;
    use std::os::unix::ffi::OsStrExt;

    #[repr(C)]
    struct VnodeFdInfoWithPath {
        openflags: u32,
        status: u32,
        offset: libc::off_t,
        kind: i32,
        guard: u32,
        vnode: libc::vnode_info_path,
    }
    const PROC_PIDFDVNODEPATHINFO: i32 = 2;
    const FWRITE: u32 = 2;
    let mut fds = vec![libc::proc_fdinfo { proc_fd: 0, proc_fdtype: 0 }; 1024];
    // SAFETY: the kernel writes at most the supplied byte count into an
    // aligned, initialized array. Ignore partial records and dead PIDs.
    let n = unsafe {
        libc::proc_pidinfo(
            pid as i32,
            libc::PROC_PIDLISTFDS,
            0,
            fds.as_mut_ptr().cast(),
            std::mem::size_of_val(fds.as_slice()) as i32,
        )
    };
    let count = n.max(0) as usize / size_of::<libc::proc_fdinfo>();
    for fd in fds.iter().take(count) {
        if fd.proc_fdtype != libc::PROX_FDTYPE_VNODE as u32 {
            continue;
        }
        // SAFETY: the C structure contains only integer fields and arrays.
        // Zero is valid throughout; inspect only a complete returned record.
        let mut info: VnodeFdInfoWithPath = unsafe { std::mem::zeroed() };
        let size = size_of::<VnodeFdInfoWithPath>() as i32;
        let n = unsafe {
            libc::proc_pidfdinfo(
                pid as i32,
                fd.proc_fd,
                PROC_PIDFDVNODEPATHINFO,
                std::ptr::addr_of_mut!(info).cast(),
                size,
            )
        };
        if n != size || info.openflags & FWRITE == 0 {
            continue;
        }
        let raw = info.vnode.vip_path.as_flattened();
        let path = raw.split(|c| *c == 0).next().unwrap_or_default();
        // SAFETY: Darwin c_char is one byte, with the same alignment as u8.
        let bytes = unsafe { std::slice::from_raw_parts(path.as_ptr().cast::<u8>(), path.len()) };
        visit(Path::new(OsStr::from_bytes(bytes)), info.vnode.vip_vi.vi_stat.vst_ino);
    }
    count < fds.len()
}

#[cfg(target_os = "linux")]
fn writable_files(pid: u32, mut visit: impl FnMut(&Path, u64)) -> bool {
    use nix::libc;
    let root = PathBuf::from(format!("/proc/{pid}"));
    let Ok(mut fds) = std::fs::read_dir(root.join("fd")) else { return false };
    for fd in fds.by_ref().take(1024).flatten() {
        let Ok(path) = std::fs::read_link(fd.path()) else { continue };
        if path.extension().is_none_or(|ext| ext != "jsonl") {
            continue;
        }
        let Ok(info) = crate::util::fs::read_capped(&root.join("fdinfo").join(fd.file_name()), 1024) else { continue };
        let number =
            |key, radix| info.lines().find_map(|line| u64::from_str_radix(line.strip_prefix(key)?.trim(), radix).ok());
        let (Some(flags), Some(ino)) = (number("flags:", 8), number("ino:", 10)) else { continue };
        if matches!(flags as i32 & libc::O_ACCMODE, libc::O_RDWR | libc::O_WRONLY) {
            visit(&path, ino);
        }
    }
    fds.next().is_none()
}

#[cfg(not(any(target_os = "macos", target_os = "linux")))]
fn writable_files(_: u32, _: impl FnMut(&Path, u64)) -> bool {
    false
}

#[derive(Default)]
pub(super) struct Writers {
    files: BTreeMap<PathBuf, Writer>,
    chat: Option<(String, FileKey, Arc<[Said]>)>,
}

/// The terminal of a standalone interactive Codex writer, for focus only.
/// Invariant: comes only from the writer process holding this rollout open,
/// never from a shared RPC owner, daemon, headless process or a cwd, so an
/// owner never acquires a target by itself. Anything ambiguous has none.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct Terminal {
    pid: u32,
    tty: Sanitised,
    inode: u64,
}

impl Terminal {
    /// Fresh action-time check, failing closed: `pid` is still Codex in the
    /// foreground group of the same tty, and still the sole rollout writer
    /// of the same inode, whose bounded header names thread `id`.
    pub(crate) fn verify(&self, id: &str) -> Option<(&str, u32)> {
        // Re-run discovery on demand, not just the selected PID: a second
        // process may have resumed this thread since our last scan.
        let mut live = Writers::default();
        live.refresh(&ProcessTable::refreshed(), &super::home()?);
        let suffix = format!("-{id}.jsonl");
        let mut matches = live
            .files
            .iter()
            .filter(|(path, _)| path.file_name().and_then(|s| s.to_str()).is_some_and(|s| s.ends_with(&suffix)));
        let (path, writer) = matches.next()?;
        if matches.next().is_some() || writer.terminal.as_ref() != Some(self) {
            return None;
        }
        let key = FileKey::of(path).filter(|k| k.inode == self.inode)?;
        let t = header(&open(path, key)?, path, 0)?;
        if !t.cli || t.id.as_str() != id {
            return None;
        }
        let out = std::process::Command::new("ps")
            .args(["-p", &self.pid.to_string(), "-o", "ucomm=,tty=,pgid=,tpgid="])
            .stdin(std::process::Stdio::null())
            .stderr(std::process::Stdio::null())
            .output()
            .ok()?;
        if !out.status.success() || !foreground(std::str::from_utf8(&out.stdout).ok()?, self.tty.as_str()) {
            return None;
        }
        Some((self.tty.as_str(), self.pid))
    }
}

/// `ps -o ucomm=,tty=,pgid=,tpgid=`: Codex, same tty, foreground group.
fn foreground(out: &str, tty: &str) -> bool {
    let fields: Vec<&str> = out.split_whitespace().collect();
    let [comm, t, pgid, tpgid] = fields[..] else { return false };
    let (Ok(pgid), Ok(tpgid)) = (pgid.parse::<i64>(), tpgid.parse::<i64>()) else { return false };
    comm_name(comm) == "codex" && tty_path(t).as_deref() == Some(tty) && pgid > 0 && pgid == tpgid
}

/// `ps` tty column as a device path: bare (`ttys003`, `pts/3`, `tty1`) or
/// macOS short (`s003`). No tty (`?`, `??`) or anything else is None.
fn tty_path(raw: &str) -> Option<String> {
    let digits = |s: &str| !s.is_empty() && s.len() <= 6 && s.bytes().all(|b| b.is_ascii_digit());
    let name = raw.trim();
    let name = name.strip_prefix("/dev/").unwrap_or(name);
    let name = match name.strip_prefix('s') {
        Some(n) if digits(n) => format!("ttys{n}"),
        _ => name.to_owned(),
    };
    let ok = name.strip_prefix("ttys").or_else(|| name.strip_prefix("pts/")).or_else(|| name.strip_prefix("tty"));
    ok.is_some_and(digits).then(|| format!("/dev/{name}"))
}

/// The header must also say `cli`. A resumed CLI file can retain that
/// source even if it is now open in a server or `exec`, so veto those
/// launch modes too. A positional argument may simply be the prompt.
fn interactive(p: &ProcessInfo) -> Option<Sanitised> {
    let mut args = p.args.split_whitespace();
    if comm_name(&p.comm) != "codex"
        || args.next().map(comm_name) != Some("codex")
        || args.any(|a| {
            a.starts_with("--remote") || matches!(a, "app-server" | "exec" | "e" | "review" | "mcp-server" | "daemon")
        })
    {
        return None;
    }
    tty_path(&p.tty).map(Sanitised::new)
}

/// A rollout file directly named under the canonical sessions root.
fn rollout(path: &Path, root: &Path) -> bool {
    if !path.starts_with(root) || path.components().any(|c| c == std::path::Component::ParentDir) {
        return false;
    }
    let Some(name) = path.file_name().and_then(|n| n.to_str()) else { return false };
    name.starts_with("rollout-") && name.ends_with(".jsonl") && Sanitised::new(name) == name
}

struct Writer {
    terminal: Option<Terminal>,
    inode: u64,
    checked: Option<FileKey>,
    thread: Option<Thread>,
    title: Title,
}

/// A standalone thread is named by its earliest meaningful prompt, never the
/// latest one. The bounded prefix is read at most once per writer; failing
/// that, the earliest prompt in a tail is kept for good.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
enum Title {
    #[default]
    Pending,
    Tail,
    Found,
}

fn untitled(id: &str) -> String {
    format!("Codex · {}", id.get(..8).unwrap_or(id))
}

impl Writers {
    pub(super) fn is_empty(&self) -> bool {
        self.files.is_empty()
    }

    /// Only on a fresh process table. Never enumerate the history tree.
    pub(super) fn refresh(&mut self, table: &ProcessTable, home: &Path) -> Option<PathBuf> {
        use std::os::unix::fs::FileTypeExt;
        let mut next: BTreeMap<PathBuf, Writer> = BTreeMap::new();
        let mut pids = table.procs().iter().filter(|p| comm_name(&p.comm) == "codex").peekable();
        let mut socket = None;
        // Suppress focus when we hit a scan bound.
        let mut full = false;
        if pids.peek().is_some() {
            // Codex may point this at a shorter per-user path in /tmp.
            // Client::connect also authenticates the connected peer.
            let path = home.join(super::DEFAULT_SOCKET);
            if path.metadata().is_ok_and(|m| m.file_type().is_socket() && m.uid() == nix::unistd::geteuid().as_raw()) {
                socket = Some(path);
            }
            if let Ok(root) = home.join("sessions").canonicalize() {
                for (index, p) in pids.enumerate() {
                    if index == MAX_THREADS {
                        full = true;
                        break;
                    }
                    let mut first = None;
                    let mut several = false;
                    let complete = writable_files(p.pid, |path, inode| {
                        if !rollout(path, &root) {
                            return;
                        }
                        if next.len() >= MAX_THREADS && !next.contains_key(path) {
                            full = true;
                            return;
                        }
                        several |= first.get_or_insert_with(|| path.to_owned()) != path;
                        if let Some(w) = next.get_mut(path) {
                            if w.terminal.as_ref().is_some_and(|t| t.pid != p.pid) {
                                w.terminal = None;
                            }
                            return;
                        }
                        let mut writer = self.files.remove(path).filter(|old| old.inode == inode).unwrap_or(Writer {
                            terminal: None,
                            inode,
                            checked: None,
                            thread: None,
                            title: Title::Pending,
                        });
                        writer.terminal =
                            if several { None } else { interactive(p).map(|tty| Terminal { pid: p.pid, tty, inode }) };
                        next.insert(path.to_owned(), writer);
                    });
                    if let Some(w) = first.filter(|_| several || !complete).and_then(|path| next.get_mut(&path)) {
                        w.terminal = None;
                    }
                }
            }
        }
        if full {
            for writer in next.values_mut() {
                writer.terminal = None;
            }
        }
        self.files = next;
        socket
    }

    /// A stat per writer on normal ticks. Read a bounded tail only on
    /// change or opening the panel. The owner wins any duplicate ID.
    pub(super) fn add_to(&mut self, snapshot: &mut Snapshot, selected: Option<&str>) {
        let mut rows = Vec::new();
        let mut chat = None;
        for (path, writer) in &mut self.files {
            // A verified owner supplies both status and history. Do not
            // tail the same thread a second time while it is connected.
            let owned = |t: &Thread| snapshot.threads.iter().any(|r| r.id == t.id);
            let owner = writer.thread.as_ref().and_then(|t| snapshot.threads.iter().find(|r| r.id == t.id));
            if let Some(r) = owner {
                // Keep the owner's verified title (explicit name or preview)
                // for when it yields this thread back to the writer.
                if let Some(t) = writer.thread.as_mut() {
                    t.named = r.named;
                    if r.named || r.name.as_str() != untitled(r.id.as_str()) {
                        t.name = r.name.clone();
                        writer.title = Title::Found;
                    }
                }
                continue;
            }
            let Some(key) = FileKey::of(path).filter(|k| k.inode == writer.inode) else { continue };
            if writer.checked != Some(key) {
                // Cache rejected records too (e.g. a subagent or partial header).
                writer.thread = read_thread(path, key, writer.thread.as_ref(), &mut writer.title);
                writer.checked = Some(key);
            }
            let Some(t) = &writer.thread else { continue };
            if owned(t) || rows.iter().any(|r: &Thread| r.id == t.id) {
                continue;
            }
            if selected == Some(t.id.as_str()) {
                let lines = self
                    .chat
                    .take()
                    .filter(|(id, k, _)| *k == key && id == t.id.as_str())
                    .map(|(_, _, lines)| lines)
                    .unwrap_or_else(|| history(path, key).into());
                chat = Some((t.id.to_string(), key, lines.clone()));
                snapshot.chat = Some((t.id.to_string(), lines));
            }
            rows.push(t.clone());
        }
        self.chat = chat;
        // A duplicate ID invalidates the association, even with one CLI.
        let mut terminals: BTreeMap<String, Option<Terminal>> = BTreeMap::new();
        for w in self.files.values() {
            let Some(t) = w.thread.as_ref().filter(|_| w.checked.is_some_and(|k| k.inode == w.inode)) else { continue };
            let target = w.terminal.as_ref().filter(|_| t.cli).cloned();
            terminals.entry(t.id.to_string()).and_modify(|e| *e = None).or_insert(target);
        }
        snapshot.terminals = terminals.into_iter().filter_map(|(id, t)| Some((id, t?))).collect();
        if !rows.is_empty() {
            snapshot.threads = snapshot.threads.iter().cloned().chain(rows).collect();
            snapshot.online = true;
        }
    }
}

fn open(path: &Path, key: FileKey) -> Option<File> {
    let file = open_nofollow(path).ok()?;
    let meta = file.metadata().ok()?;
    (meta.is_file() && meta.ino() == key.inode && meta.uid() == nix::unistd::geteuid().as_raw()).then_some(file)
}

fn tail(file: &mut File, key: FileKey) -> Option<String> {
    let start = key.len.saturating_sub(WINDOW);
    file.seek(SeekFrom::Start(start)).ok()?;
    let mut buf = Vec::new();
    file.take(WINDOW).read_to_end(&mut buf).ok()?;
    let start = if start == 0 { 0 } else { buf.iter().position(|c| *c == b'\n')? + 1 };
    Some(String::from_utf8_lossy(&buf[start..]).into_owned())
}

fn prefix(file: &mut File) -> Option<String> {
    file.seek(SeekFrom::Start(0)).ok()?;
    let mut buf = Vec::new();
    file.take(WINDOW).read_to_end(&mut buf).ok()?;
    Some(String::from_utf8_lossy(&buf).into_owned())
}

/// The first non-blank line of a visible user prompt, in either event style.
fn prompt(e: &Value) -> Option<Sanitised> {
    let raw = match e["type"].as_str()? {
        "user_message" => e["message"].as_str(),
        "item_completed" if e["item"]["type"] == "UserMessage" => e["item"]["content"]
            .as_array()?
            .iter()
            .filter(|p| matches!(p["type"].as_str(), Some("text" | "Text")))
            .find_map(|p| p["text"].as_str()),
        _ => None,
    }?;
    raw.split(['\n', '\r']).map(|line| text(line.trim(), 240)).find(|s| !s.as_str().trim().is_empty())
}

fn earliest(buf: &str) -> Option<Sanitised> {
    events(buf).find_map(|e| prompt(&e))
}

fn header(file: &File, path: &Path, since: u64) -> Option<Thread> {
    let mut first = String::new();
    BufReader::new(file.take(WINDOW)).read_line(&mut first).ok()?;
    let row: Value = serde_json::from_str(&first).ok()?;
    let m = &row["payload"];
    let key = id(&m["id"])?;
    if row["type"] != "session_meta"
        || !path.file_name()?.to_str()?.ends_with(&format!("-{key}.jsonl"))
        || !m["source"]["subagent"].is_null()
        || !m["source"]["subAgent"].is_null()
        || !m["parent_thread_id"].is_null()
        || m["thread_source"] == "subagent"
        || m["thread_source"] == "thread_title"
        || m["threadSource"] == "thread_title"
    {
        return None;
    }
    Some(Thread {
        id: Sanitised::new(&key),
        name: Sanitised::new(untitled(&key)),
        cwd: field(&m["cwd"], 4096)?,
        model: field(&m["model"], 80),
        branch: field(&m["git"]["branch"], 160),
        activity: Activity::Idle,
        since,
        completed: false,
        cli: m["source"] == "cli",
        // A rollout writer has no app-server control path.
        named: false,
        direct: false,
    })
}

fn events(buf: &str) -> impl DoubleEndedIterator<Item = Value> + '_ {
    // Never display raw response_item messages: these include injected
    // instructions, tool results and environment context in the user role.
    buf.lines().filter(|line| line.contains("\"event_msg\"")).filter_map(|line| {
        let mut row: Value = serde_json::from_str(line).ok()?;
        (row["type"] == "event_msg").then(|| row["payload"].take())
    })
}

fn read_thread(path: &Path, key: FileKey, previous: Option<&Thread>, title: &mut Title) -> Option<Thread> {
    let mut file = open(path, key)?;
    let updated = file.metadata().ok()?.modified().ok()?.duration_since(UNIX_EPOCH).ok()?.as_secs();
    let mut t = match previous {
        Some(t) => t.clone(),
        None => header(&file, path, updated)?,
    };
    let buf = tail(&mut file, key).unwrap_or_default();
    if *title != Title::Found {
        // A tail from offset zero already is the prefix. Otherwise read the
        // prefix once, then settle for the earliest prompt in a tail.
        let mut name = None;
        if key.len > WINDOW && *title == Title::Pending {
            name = prefix(&mut file).as_deref().and_then(earliest);
            *title = Title::Tail;
        }
        if let Some(name) = name.or_else(|| earliest(&buf)) {
            t.name = name;
            *title = Title::Found;
        }
    }
    // The latest turn boundary decides. Items can land after a terminal
    // record, so they only count when the tail holds no boundary at all.
    // A partial trailing line fails to parse and is skipped.
    let mut activity = None;
    let mut items = false;
    for e in events(&buf).rev() {
        if activity.is_none() {
            activity = match e["type"].as_str() {
                Some("task_complete" | "turn_complete") => Some((Activity::Idle, e["completed_at"].as_u64())),
                Some("turn_aborted" | "task_aborted") => Some((Activity::Interrupted, None)),
                Some("task_started" | "turn_started" | "user_message") => {
                    Some((Activity::Working, e["started_at"].as_u64()))
                }
                Some("item_completed") if e["item"]["type"] == "UserMessage" => Some((Activity::Working, None)),
                Some("item_completed") => {
                    items = true;
                    None
                }
                _ => None,
            };
        }
        if t.model.is_none() && e["type"] == "thread_settings_applied" {
            t.model = field(&e["thread_settings"]["model"], 80);
        }
        if activity.is_some() && t.model.is_some() {
            break;
        }
    }
    if let Some((activity, at)) = activity.or(items.then_some((Activity::Working, None))) {
        if activity != t.activity || previous.is_none() {
            t.since = at.unwrap_or(updated);
        }
        t.activity = activity;
    }
    // Codex persists task_complete for failed turns too (e.g. HTTP 400).
    // Only a verified owner may report a successful completion.
    t.completed = false;
    Some(t)
}

fn history(path: &Path, key: FileKey) -> Vec<Said> {
    let Some(buf) = open(path, key).and_then(|mut f| tail(&mut f, key)) else { return vec![] };
    let mut budget = MAX_CHAT;
    let mut out = Vec::new();
    for e in events(&buf).rev() {
        let line = match e["type"].as_str() {
            Some("user_message" | "agent_message") => e["message"].as_str().map(|s| {
                let s = text(s, budget.min(MAX_TEXT)).into_string();
                budget -= s.len();
                if e["type"] == "user_message" {
                    Said::You(s)
                } else if e["phase"] == "commentary" {
                    Said::Progress(s)
                } else {
                    Said::Assistant(s)
                }
            }),
            Some("item_completed") => item(&e["item"], &mut budget),
            _ => None,
        };
        if let Some(line) = line {
            out.push(line);
        }
        if out.len() == 80 || budget < 16 {
            break;
        }
    }
    out.reverse();
    out
}

#[cfg(all(test, any(target_os = "macos", target_os = "linux")))]
mod tests {
    use super::*;
    use crate::detect::codex::{Monitor, Source};
    use crate::detect::process::ProcessInfo;
    use std::io::Write;

    // Use real kernel descriptors and an isolated process table: no Codex
    // installation required, no dependency on other sessions on the host.
    fn table() -> ProcessTable {
        ProcessTable::from_procs(vec![ProcessInfo {
            pid: std::process::id(),
            ppid: 0,
            tty: String::new(),
            comm: "/bin/codex".into(),
            args: String::new(),
            cpu: 0.0,
        }])
    }

    #[test]
    fn only_an_open_writer_is_live_and_closing_it_drops_chat() {
        let tmp = tempfile::tempdir().unwrap();
        let dir = tmp.path().join("sessions/2026/12/17");
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("rollout-time-example.jsonl");
        std::fs::write(&path, concat!(
            r#"{"type":"session_meta","payload":{"id":"example","cwd":"/work"}}"#, "\n",
            r#"{"type":"event_msg","payload":{"type":"task_started"}}"#, "\n",
            r#"{"type":"response_item","payload":{"role":"user","content":"injected context"}}"#, "\n",
            r#"{"type":"event_msg","payload":{"type":"item_completed","item":{"type":"UserMessage","content":[{"type":"text","text":"\u001b[2JHello"}]}}}"#, "\n",
        )).unwrap();
        let mut monitor = Monitor::new(Source::Auto(tmp.path().to_owned()));
        let _reader = File::open(&path).unwrap();
        assert!(monitor.update(&table(), None).is_none());
        assert!(monitor.observer.is_none());
        let mut writer = File::options().append(true).open(&path).unwrap();
        let live = table();
        let snapshot = monitor.update(&live, None).unwrap();
        assert_eq!(snapshot.threads.len(), 1);
        assert_eq!(snapshot.threads[0].name.as_str(), "Hello");
        assert_eq!(snapshot.threads[0].activity, Activity::Working);
        assert!(snapshot.chat.is_none());
        assert!(monitor.update(&live, None).is_none());
        writer.write_all(concat!(
            r#"{"type":"event_msg","payload":{"type":"item_completed","item":{"type":"AgentMessage","content":[{"type":"Text","text":"Hi"}]}}}"#, "\n",
            r#"{"type":"event_msg","payload":{"type":"task_complete"}}"#, "\n",
        ).as_bytes()).unwrap();
        let s = monitor.update(&live, Some("example")).unwrap();
        assert_eq!((s.threads[0].activity, s.threads[0].completed), (Activity::Idle, false));
        assert_eq!(s.transcript("example").unwrap(), [Said::You("Hello".into()), Said::Assistant("Hi".into())]);
        let mut owner = s.clone();
        owner.threads = snapshot.threads;
        monitor.writers.add_to(&mut owner, None);
        assert_eq!(owner.threads.len(), 1);
        assert_eq!(owner.threads[0].activity, Activity::Working);
        drop(writer);
        let empty = monitor.update(&table(), Some("example")).unwrap();
        assert!(empty.threads.is_empty() && empty.chat.is_none());
    }

    #[test]
    fn default_socket_follows_codex_link_only_when_codex_is_running() {
        let tmp = tempfile::tempdir().unwrap();
        let path = tmp.path().join(super::super::DEFAULT_SOCKET);
        std::fs::create_dir(path.parent().unwrap()).unwrap();
        let target = tmp.path().join("owner");
        std::os::unix::fs::symlink(&target, &path).unwrap();
        let mut writers = Writers::default();
        assert!(writers.refresh(&table(), tmp.path()).is_none());
        let _socket = std::os::unix::net::UnixListener::bind(target).unwrap();
        assert!(writers.refresh(&ProcessTable::from_procs(vec![]), tmp.path()).is_none());
        assert_eq!(writers.refresh(&table(), tmp.path()), Some(path));
    }

    #[test]
    fn reject_subagents_mismatched_files_and_disabled_discovery() {
        let tmp = tempfile::tempdir().unwrap();
        let dir = tmp.path().join("sessions");
        std::fs::create_dir(&dir).unwrap();
        let mut f = File::create(dir.join("rollout-time-other.jsonl")).unwrap();
        f.write_all(br#"{"type":"session_meta","payload":{"id":"example","cwd":"/work"}}"#).unwrap();
        let mut sub = File::create(dir.join("rollout-time-sub.jsonl")).unwrap();
        sub.write_all(
            br#"{"type":"session_meta","payload":{"id":"sub","cwd":"/work","source":{"subagent":"review"}}}"#,
        )
        .unwrap();
        assert!(Source::Auto(tmp.path().to_owned()).list(&table()).is_none());
        let disabled = toml::from_str("enabled = false\nsocket = 'default'").unwrap();
        assert!(matches!(Source::from_config(&disabled), Source::Off));
        assert!(matches!(Source::from_config(&Default::default()), Source::Auto(_)));
    }

    #[test]
    fn title_fills_after_a_bare_header_and_ignores_later_prompts() {
        use serde_json::json;
        let tmp = tempfile::tempdir().unwrap();
        let path = tmp.path().join("rollout-time-example.jsonl");
        let mut f = File::create(&path).unwrap();
        writeln!(f, "{}", json!({"type":"session_meta","payload":{"id":"example","cwd":"/work"}})).unwrap();
        let key = || FileKey::of(&path).unwrap();
        let mut title = Title::Pending;
        let t = read_thread(&path, key(), None, &mut title).unwrap();
        assert_eq!(t.name.as_str(), "Codex · example");
        let styled = |s: &str| json!({"type":"event_msg","payload":{"type":"item_completed","item":{"type":"UserMessage","content":[{"type":"text","text":s}]}}});
        let user = |s: &str| json!({"type":"event_msg","payload":{"type":"user_message","message":s}});
        writeln!(f, "{}\n{}\n{}", styled("Fix the build"), user("Later"), user("Fix the build")).unwrap();
        let t = read_thread(&path, key(), Some(&t), &mut title).unwrap();
        assert_eq!((t.name.as_str(), t.activity), ("Fix the build", Activity::Working));
        writeln!(f, "{}", user("Something else")).unwrap();
        assert_eq!(read_thread(&path, key(), Some(&t), &mut title).unwrap().name.as_str(), "Fix the build");
        let you = |s: &str| Said::You(s.into());
        assert_eq!(
            history(&path, key()),
            [you("Fix the build"), you("Later"), you("Fix the build"), you("Something else")]
        );
    }

    #[test]
    fn title_comes_from_the_bounded_prefix_or_stays_with_the_earliest_tail() {
        use serde_json::json;
        let tmp = tempfile::tempdir().unwrap();
        let event = |p: Value| format!("{}\n", json!({"type":"event_msg","payload":p}));
        let user = |s: &str| event(json!({"type":"user_message","message":s}));
        let pad = event(json!({"type":"agent_message","message":"x".repeat(1024)})).repeat(300);
        let meta = |id: &str| format!("{}\n", json!({"type":"session_meta","payload":{"id":id,"cwd":"/work"}}));
        let read = |path: &Path, title: &mut Title, prev: Option<&Thread>| {
            read_thread(path, FileKey::of(path).unwrap(), prev, title).unwrap()
        };
        // Cold discovery of a long session: the first prompt is only in the prefix.
        let early = tmp.path().join("rollout-time-early.jsonl");
        std::fs::write(&early, meta("early") + &user("  ") + &user("First") + &pad + &user("Latest")).unwrap();
        let t = read(&early, &mut Title::Pending, None);
        assert_eq!((t.name.as_str(), t.activity), ("First", Activity::Working));
        // No prompt in the prefix: keep the earliest tail prompt across rollover.
        let late = tmp.path().join("rollout-time-late.jsonl");
        std::fs::write(&late, meta("late") + &pad + &user("Second") + &user("Third")).unwrap();
        let mut title = Title::Pending;
        let t = read(&late, &mut title, None);
        assert_eq!(t.name.as_str(), "Second");
        let mut f = File::options().append(true).open(&late).unwrap();
        f.write_all((pad.clone() + &user("Fourth")).as_bytes()).unwrap();
        assert_eq!(read(&late, &mut title, Some(&t)).name.as_str(), "Second");
    }

    #[test]
    fn owner_title_survives_when_the_owner_yields() {
        use serde_json::json;
        let tmp = tempfile::tempdir().unwrap();
        let path = tmp.path().join("rollout-time-example.jsonl");
        let user = |s: &str| format!("{}\n", json!({"type":"event_msg","payload":{"type":"user_message","message":s}}));
        let meta = json!({"type":"session_meta","payload":{"id":"example","cwd":"/work"}});
        std::fs::write(&path, format!("{meta}\n{}", user("First"))).unwrap();
        let inode = FileKey::of(&path).unwrap().inode;
        let mut writers = Writers::default();
        writers
            .files
            .insert(path.clone(), Writer { terminal: None, inode, checked: None, thread: None, title: Title::Pending });
        let mut alone = Snapshot::default();
        writers.add_to(&mut alone, None);
        assert_eq!(alone.threads[0].name.as_str(), "First");
        let mut renamed = alone.threads[0].clone();
        renamed.name = Sanitised::new("Renamed");
        let mut owner = Snapshot { threads: Arc::from([renamed]), ..Default::default() };
        writers.add_to(&mut owner, None);
        assert_eq!(owner.threads.len(), 1);
        File::options().append(true).open(&path).unwrap().write_all(user("Later").as_bytes()).unwrap();
        let mut alone = Snapshot::default();
        writers.add_to(&mut alone, None);
        assert_eq!(alone.threads[0].name.as_str(), "Renamed");
    }

    #[test]
    fn header_rejects_only_exact_thread_title_helpers() {
        use serde_json::json;
        let tmp = tempfile::tempdir().unwrap();
        let path = tmp.path().join("rollout-time-example.jsonl");
        let read = |extra: Value| {
            let mut meta = json!({"id":"example","cwd":"/work","source":"vscode","originator":"codex-tui"});
            meta.as_object_mut().unwrap().extend(extra.as_object().unwrap().clone());
            std::fs::write(&path, format!("{}\n", json!({"type":"session_meta","payload":meta}))).unwrap();
            header(&File::open(&path).unwrap(), &path, 0)
        };
        assert!(read(json!({"thread_source":"thread_title"})).is_none());
        assert!(read(json!({"threadSource":"thread_title"})).is_none());
        assert!(read(json!({"thread_source":"subagent"})).is_none());
        for ok in [
            json!({}),
            json!({"thread_source":"user"}),
            json!({"threadSource":"user","ephemeral":true}),
            json!({"thread_source":"Thread_Title"}),
            json!({"forked_from_id":"other","thread_source":"user"}),
        ] {
            assert!(read(ok).is_some());
        }
    }

    #[test]
    fn terminal_records_survive_late_items_and_never_claim_success() {
        use serde_json::json;
        let tmp = tempfile::tempdir().unwrap();
        let path = tmp.path().join("rollout-time-example.jsonl");
        let mut f = File::create(&path).unwrap();
        writeln!(f, "{}", json!({"type":"session_meta","payload":{"id":"example","cwd":"/work"}})).unwrap();
        let ev = |p: Value| format!("{}\n", json!({"type":"event_msg","payload":p}));
        let item = |kind: &str| ev(json!({"type":"item_completed","item":{"type":kind,"content":[]}}));
        let mut t = None;
        let mut step = |f: &mut File, add: String| {
            f.write_all(add.as_bytes()).unwrap();
            let next = read_thread(&path, FileKey::of(&path).unwrap(), t.as_ref(), &mut Title::Found).unwrap();
            assert!(!next.completed);
            t = Some(next.clone());
            next.activity
        };
        // Only items in the tail: fall back to Working.
        assert_eq!(step(&mut f, item("CommandExecution")), Activity::Working);
        // A failed turn persists task_complete too: idle, not a success.
        let done = ev(json!({"type":"task_complete"})) + &item("AgentMessage") + &item("CommandExecution");
        assert_eq!(step(&mut f, done), Activity::Idle);
        assert_eq!(step(&mut f, r#"{"type":"event_msg","payload":{"type":"task_st"#.into()), Activity::Idle);
        assert_eq!(step(&mut f, "\n".to_owned() + &item("UserMessage")), Activity::Working);
        assert_eq!(step(&mut f, ev(json!({"type":"turn_aborted"})) + &item("AgentMessage")), Activity::Interrupted);
        assert_eq!(step(&mut f, ev(json!({"type":"user_message","message":"Again"}))), Activity::Working);
        assert_eq!(step(&mut f, ev(json!({"type":"task_complete"}))), Activity::Idle);
        assert_eq!(step(&mut f, ev(json!({"type":"task_started"})) + &item("AgentMessage")), Activity::Working);
    }

    #[test]
    fn only_a_sole_interactive_terminal_writer_gets_a_terminal() {
        let tmp = tempfile::tempdir().unwrap();
        let dir = tmp.path().join("sessions");
        std::fs::create_dir(&dir).unwrap();
        let open = |id: &str| {
            let path = dir.join(format!("rollout-time-{id}.jsonl"));
            std::fs::write(
                &path,
                format!(
                    "{{\"type\":\"session_meta\",\"payload\":{{\"id\":\"{id}\",\"cwd\":\"/w\",\"source\":\"cli\"}}}}\n"
                ),
            )
            .unwrap();
            (File::options().append(true).open(&path).unwrap(), FileKey::of(&path).unwrap().inode)
        };
        let proc = |tty: &str, args: &str| {
            let comm = "codex".into();
            let p =
                ProcessInfo { pid: std::process::id(), ppid: 0, tty: tty.into(), comm, args: args.into(), cpu: 0.0 };
            ProcessTable::from_procs(vec![p])
        };
        let scan = |table: &ProcessTable| {
            let mut writers = Writers::default();
            writers.refresh(table, tmp.path());
            let mut s = Snapshot::default();
            writers.add_to(&mut s, None);
            (s.threads.len(), s.terminals)
        };
        let (_a, inode) = open("a");
        let (n, terminals) = scan(&proc("s003", "/opt/bin/codex -m o3 resume --last"));
        let tty = Sanitised::new("/dev/ttys003");
        assert_eq!((n, terminals["a"].clone()), (1, Terminal { pid: std::process::id(), tty, inode }));
        assert_eq!(scan(&proc("s003", "codex --no-daemon fix it")).1.len(), 1);
        // Still monitored, never targeted: headless, servers, exec, remote.
        for (tty, args) in [
            ("??", "codex"),
            ("", "codex"),
            ("s003", ""),
            ("s003", "codex app-server"),
            ("pts/1", "codex exec hi"),
            ("s003", "codex --remote ws://h"),
            ("s003", "codex e resume --last"),
        ] {
            assert_eq!(scan(&proc(tty, args)).0, 1);
            assert!(scan(&proc(tty, args)).1.is_empty(), "{args}");
        }
        assert!(scan(&table()).1.is_empty());
        // A second rollout written by the same PID is ambiguous.
        let _b = open("b");
        assert_eq!(scan(&proc("s003", "codex")), (2, BTreeMap::new()));
    }

    #[test]
    fn tty_and_foreground_checks_fail_closed() {
        assert_eq!(tty_path("s003").as_deref(), Some("/dev/ttys003"));
        assert_eq!(tty_path("ttys003").as_deref(), Some("/dev/ttys003"));
        assert_eq!(tty_path("pts/7").as_deref(), Some("/dev/pts/7"));
        for bad in ["", "?", "??", "-", "s", "ttys0a", "pts/../1", "console"] {
            assert!(tty_path(bad).is_none(), "{bad}");
        }
        assert!(foreground("codex s003 42 42\n", "/dev/ttys003"));
        assert!(foreground("/x/codex ttys003 9 9", "/dev/ttys003"));
        for bad in ["codex s003 42 43", "node s003 42 42", "codex s004 42 42", "codex s003 -1 -1", "codex s003 42", ""]
        {
            assert!(!foreground(bad, "/dev/ttys003"), "{bad}");
        }
        let stale = Terminal { pid: std::process::id(), tty: Sanitised::new("/dev/ttys999"), inode: 0 };
        assert!(stale.verify("a").is_none());
    }
}
