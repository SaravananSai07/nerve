//! Read-only Codex previews for peers, opt-in (`share_codex`). The
//! sync worker encodes its live snapshot for local IPC; the agent
//! treats those bytes as untrusted, keeps them briefly and rechecks the
//! current policy each time it publishes. Peers get names, a project
//! basename, activity and, with `Messages`, a short tail. Never a path.

use std::path::Path;
use std::time::{Duration, Instant};

use serde::{Deserialize, Serialize};

use crate::detect::codex::Snapshot;
use crate::state::session::Said;
use crate::sync::fleet::{self, CodexShare, Fleet};
use crate::sync::protocol::{CodexPreview, MAX_PREVIEWS as MAX_SESSIONS, TAIL_LINES};
use crate::util::sanitize::Sanitised;

const MAX_BYTES: usize = 16 * 1024;
const MAX_ID: usize = 128;
const MAX_NAME: usize = 240;
const MAX_PROJECT: usize = 128;
const MAX_CWD: usize = 4096;
const MAX_LINE: usize = 240;
const TTL: Duration = Duration::from_secs(25);
const YOU: &str = "› ";
const ASSISTANT: &str = "● ";

/// One shared immutable snapshot, refreshed only while the TUI is live.
/// Consume it at scan cadence. A paused or closed viewer cannot keep an
/// old snapshot alive on the agent, even if the thread id gets recycled.
#[derive(Clone, Default)]
pub(super) struct Input(std::sync::Arc<std::sync::Mutex<Option<(Instant, Snapshot)>>>);

impl Input {
    pub(super) fn observe(&self, snapshot: &Snapshot, open: Option<&str>) {
        if let Ok(mut slot) = self.0.lock() {
            *slot = Some((
                Instant::now(),
                Snapshot {
                    threads: snapshot.threads.clone(),
                    online: snapshot.online,
                    chat: snapshot.chat.as_ref().filter(|(id, _)| Some(id.as_str()) == open).cloned(),
                    ..Default::default()
                },
            ));
        }
    }

    pub(super) async fn forward(&self, fleet: &Fleet, dir: &Path, hub: Option<&crate::sync::modhub::ModHub>) {
        let Some((at, snapshot)) = self.0.lock().ok().and_then(|mut slot| slot.take()) else { return };
        if at.elapsed() > TTL {
            return;
        }
        let policy = Fleet {
            share_codex: fleet.share_codex,
            private: fleet.private.clone(),
            private_sessions: fleet.private_sessions.clone(),
            ..Default::default()
        };
        let Ok(bytes) = tokio::task::spawn_blocking(move || encode(&snapshot, &policy)).await else { return };
        if let Some(hub) = hub {
            hub.codex.lock().unwrap_or_else(|e| e.into_inner()).receive(&bytes);
        } else {
            // A separate service has the device lock. Use the existing
            // owner-only socket, never a spool file or a relay command.
            let _ = tokio::time::timeout(Duration::from_millis(250), send(dir, &bytes)).await;
        }
    }
}

async fn send(dir: &Path, bytes: &[u8]) -> std::io::Result<()> {
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    let mut s = tokio::net::UnixStream::connect(crate::sync::modhub::socket_path(dir)).await?;
    if s.peer_cred()?.uid() != nix::unistd::geteuid().as_raw() {
        return Ok(());
    }
    s.write_all(format!("POST /v1/codex HTTP/1.1\r\nContent-Length: {}\r\n\r\n", bytes.len()).as_bytes()).await?;
    s.write_all(bytes).await?;
    // On macOS the service cannot verify the peer after a disconnect.
    // Keep our side open through its credential check, but never retry.
    s.read_exact(&mut [0; 12]).await.map(|_| ())
}

/// Local IPC only: the cwd lets the agent recheck privacy, and never
/// leaves this device.
#[derive(Serialize, Deserialize)]
struct Record {
    cwd: String,
    preview: CodexPreview,
}

// The service and viewer reload independently. Never reuse a batch
// whose symlink checks ran under a different privacy policy. This is a
// change detector, not authentication (the socket checks credentials).
fn policy(fleet: &Fleet) -> u64 {
    use std::hash::{DefaultHasher, Hash, Hasher};
    let mut h = DefaultHasher::new();
    (&fleet.private, &fleet.private_sessions, fleet.share_codex as u8).hash(&mut h);
    h.finish()
}

/// The worker's latest previews and when they arrived.
#[derive(Default)]
pub(in crate::sync) struct Previews {
    latest: Option<(Instant, u64, Vec<Record>)>,
}

impl Previews {
    /// Replace what the worker last sent. Oversized or malformed input
    /// clears it; a row that fails validation is dropped.
    pub(in crate::sync) fn receive(&mut self, bytes: &[u8]) {
        self.latest = None;
        if bytes.len() > MAX_BYTES {
            return;
        }
        let Ok((stamp, records)) = serde_json::from_slice::<(u64, Vec<Record>)>(bytes) else { return };
        if records.len() > MAX_SESSIONS {
            return;
        }
        let rows = records.into_iter().filter_map(|r| clean(r.cwd, r.preview)).collect();
        self.latest = Some((Instant::now(), stamp, rows));
    }

    /// What peers may see under the current policy: nothing when off,
    /// stale or private; no tail unless messages are shared.
    pub(in crate::sync) fn visible(&self, fleet: &Fleet) -> Vec<CodexPreview> {
        let Some((at, stamp, rows)) = &self.latest else { return Vec::new() };
        if matches!(fleet.share_codex, CodexShare::Off) || at.elapsed() > TTL || *stamp != policy(fleet) {
            return Vec::new();
        }
        rows.iter()
            .filter(|r| !private(fleet, &r.preview.id, Path::new(&r.cwd)))
            .map(|r| {
                let mut p = r.preview.clone();
                if !matches!(fleet.share_codex, CodexShare::Messages) {
                    p.tail.clear();
                }
                p
            })
            .collect()
    }
}

/// This device's opted-in previews, for the agent over local IPC. Runs on
/// the sync worker: resolves symlinks of the cwd and private folders
/// when there are private folders, and skips a session it cannot resolve.
fn encode(snapshot: &Snapshot, fleet: &Fleet) -> Vec<u8> {
    let mut out: Vec<Record> = Vec::new();
    if !matches!(fleet.share_codex, CodexShare::Off) && snapshot.online {
        // Relative entries match nothing; never resolve them against our cwd.
        let roots: Option<Vec<String>> = (!fleet.private.is_empty()).then(|| {
            fleet
                .private
                .iter()
                .map(|s| crate::paths::untilde(s))
                .filter(|p| p.is_absolute())
                .filter_map(|p| std::fs::canonicalize(p).ok())
                .map(|p| p.to_string_lossy().into_owned())
                .collect()
        });
        let mut used = 26;
        for t in snapshot.threads.iter() {
            if out.len() == MAX_SESSIONS {
                break;
            }
            let (id, cwd) = (t.id.as_str(), t.cwd.as_str());
            if !valid_id(id) || !valid_cwd(cwd) || private(fleet, id, Path::new(cwd)) {
                continue;
            }
            if let Some(roots) = &roots {
                let Ok(real) = std::fs::canonicalize(cwd) else { continue };
                if private(fleet, id, &real) || fleet::inside(roots, &real) || fleet::inside(roots, Path::new(cwd)) {
                    continue;
                }
            }
            let tail = match snapshot.transcript(id) {
                Some(lines) if matches!(fleet.share_codex, CodexShare::Messages) => tail(lines),
                _ => Vec::new(),
            };
            let preview = CodexPreview {
                id: id.to_owned(),
                name: if t.named {
                    t.name.as_str().to_owned()
                } else {
                    format!("Codex · {}", id.chars().take(8).collect::<String>())
                },
                project: String::new(),
                activity: t.activity,
                since: t.since,
                tail,
            };
            let Some(rec) = clean(cwd.to_owned(), preview) else { continue };
            let Ok(n) = serde_json::to_vec(&rec).map(|v| v.len()) else { continue };
            if used + n + 1 > MAX_BYTES {
                continue;
            }
            used += n + 1;
            out.push(rec);
        }
    }
    if out.is_empty() {
        return Vec::new();
    }
    serde_json::to_vec(&(policy(fleet), out)).unwrap_or_default()
}

/// The last user and final assistant lines, marked, one line each.
fn tail(lines: &[Said]) -> Vec<String> {
    let mut tail: Vec<String> = lines
        .iter()
        .filter_map(|s| match s {
            Said::You(t) => Some((YOU, t)),
            Said::Assistant(t) => Some((ASSISTANT, t)),
            _ => None,
        })
        .filter_map(|(mark, t)| {
            let t = one_line(t, MAX_LINE - mark.len());
            (!t.is_empty()).then(|| format!("{mark}{t}"))
        })
        .collect();
    tail.drain(..tail.len().saturating_sub(TAIL_LINES));
    tail
}

/// Bound and sanitise one row, deriving the project from the cwd. Both
/// sides run it, so only these fields, in these shapes, survive.
fn clean(cwd: String, p: CodexPreview) -> Option<Record> {
    if !valid_id(&p.id) || !valid_cwd(&cwd) {
        return None;
    }
    let project = Path::new(&cwd).file_name().map(|n| one_line(&n.to_string_lossy(), MAX_PROJECT));
    let mut tail: Vec<String> = p
        .tail
        .iter()
        .filter(|l| l.starts_with(YOU) || l.starts_with(ASSISTANT))
        .map(|l| one_line(l, MAX_LINE))
        .filter(|l| l.len() > YOU.len())
        .collect();
    tail.drain(..tail.len().saturating_sub(TAIL_LINES));
    let preview = CodexPreview { name: one_line(&p.name, MAX_NAME), project: project.unwrap_or_default(), tail, ..p };
    Some(Record { cwd, preview })
}

fn private(fleet: &Fleet, id: &str, cwd: &Path) -> bool {
    fleet.is_private(id, cwd) || fleet.is_private(&format!("codex:{id}"), cwd)
}

fn valid_id(id: &str) -> bool {
    id.len() <= MAX_ID && crate::util::is_safe(id)
}

/// Absolute, no `.` or `..` segments, no control characters.
fn valid_cwd(cwd: &str) -> bool {
    cwd.len() <= MAX_CWD
        && cwd.starts_with('/')
        && !cwd.chars().any(char::is_control)
        && !cwd.split('/').any(|s| s == "." || s == "..")
}

/// Sanitised, on one line, at most `max` bytes without splitting UTF-8.
fn one_line(raw: &str, max: usize) -> String {
    let s = Sanitised::new(raw).into_string().replace(['\n', '\r', '\t'], " ");
    let s = s.trim();
    let mut n = s.len().min(max);
    while !s.is_char_boundary(n) {
        n -= 1;
    }
    s[..n].trim_end().to_owned()
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;

    use super::*;
    use crate::detect::codex::{Activity, Thread};

    fn thread(id: &str, cwd: &str) -> Thread {
        Thread {
            id: Sanitised::new(id),
            name: Sanitised::new("Fix billing"),
            cwd: Sanitised::new(cwd),
            model: None,
            branch: None,
            activity: Activity::Working,
            since: 7,
            completed: false,
            cli: true,
            named: true,
            direct: false,
        }
    }

    fn snap(threads: Vec<Thread>) -> Snapshot {
        Snapshot { threads: threads.into(), online: true, ..Default::default() }
    }

    fn fleet(share: CodexShare) -> Fleet {
        Fleet { share_codex: share, ..Default::default() }
    }

    fn roundtrip(s: &Snapshot, f: &Fleet) -> Vec<CodexPreview> {
        let mut p = Previews::default();
        p.receive(&encode(s, f));
        p.visible(f)
    }

    #[test]
    fn opt_in_only_and_no_paths_on_the_wire() {
        let mut s = snap(vec![thread("a", "/srv/code/billing"), thread("b", "relative/x"), thread("c", "/srv/../etc")]);
        let lines = vec![
            Said::You("go\nnow".into()),
            Said::Progress("thinking".into()),
            Said::Tool("Run ls".into()),
            Said::Failure("Failed: x".into()),
            Said::Assistant("done".into()),
        ];
        s.chat = Some(("a".into(), Arc::from(lines)));
        assert!(encode(&s, &fleet(CodexShare::Off)).is_empty());
        assert!(roundtrip(&s, &fleet(CodexShare::Off)).is_empty());
        let titles = roundtrip(&s, &fleet(CodexShare::Titles));
        assert_eq!(titles.len(), 1, "relative and traversing cwds are rejected");
        assert_eq!((titles[0].project.as_str(), titles[0].tail.len()), ("billing", 0));
        let msgs = roundtrip(&s, &fleet(CodexShare::Messages));
        assert_eq!(msgs[0].tail, ["› go now", "● done"]);
        let wire = serde_json::to_string(&msgs).unwrap();
        assert!(!wire.contains("/srv"), "{wire}");
        let mut unnamed = thread("xyz", "/srv/code");
        unnamed.named = false;
        unnamed.name = Sanitised::new("private first prompt");
        assert_eq!(roundtrip(&snap(vec![unnamed]), &fleet(CodexShare::Titles))[0].name, "Codex · xyz");
        s.online = false;
        assert!(roundtrip(&s, &fleet(CodexShare::Messages)).is_empty());
    }

    #[test]
    fn private_sessions_and_folders_stay_here_even_after_a_policy_change() {
        let s = snap(vec![thread("a", "/srv/a"), thread("b", "/srv/b"), thread("c", "/srv/c")]);
        let mut f = fleet(CodexShare::Titles);
        f.private_sessions = vec!["a".into(), "codex:b".into()];
        let ids: Vec<_> = roundtrip(&s, &f).into_iter().map(|p| p.id).collect();
        assert_eq!(ids, ["c"]);
        let mut p = Previews::default();
        p.receive(&encode(&s, &fleet(CodexShare::Titles)));
        assert!(p.visible(&f).is_empty(), "discard old-policy batches");
        f.private_sessions.clear();
        f.private = vec!["/srv/c".into()];
        assert!(p.visible(&f).is_empty());
        f.share_codex = CodexShare::Off;
        assert!(p.visible(&f).is_empty());
    }

    #[test]
    fn symlinked_cwd_or_private_folder_is_resolved_at_encode() {
        let tmp = tempfile::tempdir().unwrap();
        let real = tmp.path().join("real");
        std::fs::create_dir_all(real.join("sub")).unwrap();
        let link = tmp.path().join("link");
        std::os::unix::fs::symlink(&real, &link).unwrap();
        let s = |cwd: &Path| snap(vec![thread("a", cwd.to_str().unwrap())]);
        let mut f = fleet(CodexShare::Messages);
        f.private = vec![real.to_string_lossy().into_owned()];
        assert!(encode(&s(&link.join("sub")), &f).is_empty(), "cwd through a link into a private folder");
        f.private = vec![link.to_string_lossy().into_owned()];
        assert!(encode(&s(&real.join("sub")), &f).is_empty(), "private folder named through a link");
        assert!(encode(&s(&tmp.path().join("gone")), &f).is_empty(), "unresolvable cwd is skipped");
        f.private = vec![tmp.path().join("elsewhere").to_string_lossy().into_owned()];
        assert_eq!(roundtrip(&s(&link.join("sub")), &f).len(), 1);
    }

    #[test]
    fn untrusted_input_is_bounded_sanitised_and_expires() {
        let mut p = Previews::default();
        let f = fleet(CodexShare::Messages);
        let row = |id: &str, cwd: &str| {
            serde_json::json!({"cwd":cwd,"preview":{"id":id,"name":"\u{1b}[31mx\ny","project":"/etc/passwd",
                "activity":"idle","since":1,"tail":["$ rm -rf /","● ok","› ".to_owned() + &"é".repeat(300)]}})
        };
        let rows = serde_json::json!([row("a", "/srv/p"), row("b;rm", "/srv/q"), row("c", "")]);
        p.receive(&serde_json::to_vec(&(policy(&f), rows)).unwrap());
        let v = p.visible(&f);
        assert_eq!(v.len(), 1);
        assert_eq!((v[0].name.as_str(), v[0].project.as_str()), ("x y", "p"));
        assert_eq!(v[0].tail.len(), 2);
        assert!(v[0].tail[1].len() <= MAX_LINE && v[0].tail[1].starts_with(YOU));
        p.latest.as_mut().unwrap().0 = Instant::now().checked_sub(TTL + Duration::from_secs(1)).unwrap();
        assert!(p.visible(&f).is_empty(), "expired");
        let many = serde_json::Value::Array((0..25).map(|i| row(&format!("s{i}"), "/srv/p")).collect());
        p.receive(&serde_json::to_vec(&(policy(&f), many)).unwrap());
        assert!(p.visible(&f).is_empty(), "too many rows");
        p.receive(&vec![b' '; MAX_BYTES + 1]);
        assert!(p.visible(&f).is_empty());
        p.receive(b"not json");
        assert!(p.visible(&f).is_empty());
    }

    // 0.11: a viewer without the device lock reaches the separate service
    // over the real owner socket; the service only shows a batch encoded
    // under its own policy.
    #[test]
    fn viewer_reaches_a_separate_service_over_the_owner_socket() {
        let tmp = tempfile::tempdir().unwrap();
        let real = tmp.path().join("real");
        std::fs::create_dir_all(real.join("sub")).unwrap();
        std::fs::create_dir_all(tmp.path().join("open")).unwrap();
        let link = tmp.path().join("link");
        std::os::unix::fs::symlink(&real, &link).unwrap();
        let dir = tmp.path().join("sync");
        std::fs::create_dir_all(&dir).unwrap();
        let (a, b) = (link.join("sub"), tmp.path().join("open"));
        let mut s = snap(vec![thread("a", a.to_str().unwrap()), thread("b", b.to_str().unwrap())]);
        s.chat =
            Some(("a".into(), Arc::from(vec![Said::You("ship secret".into()), Said::Assistant("shipped".into())])));
        let titles = fleet(CodexShare::Titles);
        let open = fleet(CodexShare::Messages);
        let mut guarded = fleet(CodexShare::Messages);
        guarded.private = vec![real.to_string_lossy().into_owned()];
        let has = |bytes: &[u8], needle: &[u8]| bytes.windows(needle.len()).any(|w| w == needle);

        let rt = tokio::runtime::Builder::new_current_thread().enable_all().build().unwrap();
        rt.block_on(async {
            let hub = Arc::new(crate::sync::modhub::ModHub::default());
            let path = crate::sync::modhub::socket_path(&dir);
            let server = tokio::spawn(crate::sync::modhub::serve(path.clone(), hub.clone()));
            tokio::time::timeout(Duration::from_secs(2), async {
                while tokio::net::UnixStream::connect(&path).await.is_err() {
                    tokio::task::yield_now().await;
                }
            })
            .await
            .expect("service listening");
            let post = |bytes: Vec<u8>| {
                let dir = dir.clone();
                async move {
                    tokio::time::timeout(Duration::from_secs(2), send(&dir, &bytes))
                        .await
                        .expect("bounded")
                        .expect("delivered");
                }
            };
            let seen = |f: &Fleet| hub.codex.lock().unwrap().visible(f);

            // Titles: names only, no messages anywhere on the wire.
            let bytes = encode(&s, &titles);
            assert!(!bytes.is_empty() && !has(&bytes, b"secret"));
            post(bytes).await;
            let v = seen(&titles);
            assert_eq!(v.len(), 2);
            assert!(v.iter().all(|p| p.tail.is_empty() && p.name == "Fix billing"));
            assert!(!serde_json::to_string(&v).unwrap().contains("secret"));

            // Messages under an identical policy.
            post(encode(&s, &open)).await;
            let v = seen(&open);
            let a_row = v.iter().find(|p| p.id == "a").expect("a shared");
            assert_eq!(a_row.tail, ["› ship secret", "● shipped"]);
            assert!(seen(&titles).is_empty(), "other share level");
            // Service now has a private folder that `a` reaches through a
            // symlink; the old batch never checked it, so nothing shows.
            assert!(seen(&guarded).is_empty(), "stale policy batch must not leak");

            // Refreshed under the new policy: the linked cwd is resolved.
            post(encode(&s, &guarded)).await;
            let ids: Vec<_> = seen(&guarded).into_iter().map(|p| p.id).collect();
            assert_eq!(ids, ["b"]);

            // Sharing off: an empty batch clears what the service holds.
            let bytes = encode(&s, &fleet(CodexShare::Off));
            assert!(bytes.is_empty());
            post(bytes).await;
            assert!(seen(&guarded).is_empty() && seen(&open).is_empty());
            assert!(hub.codex.lock().unwrap().latest.is_none(), "cleared");
            server.abort();
        });
    }

    #[test]
    fn input_keeps_only_the_open_chat() {
        let mut s = snap(vec![thread("a", "/srv/a")]);
        s.chat = Some(("a".into(), Arc::from(vec![Said::You("hi".into())])));
        let input = Input::default();
        let kept = |open: Option<&str>| {
            input.observe(&s, open);
            let slot = input.0.lock().unwrap();
            let (_, held) = slot.as_ref().expect("observed");
            assert_eq!(held.threads.len(), 1);
            held.chat.as_ref().map(|(id, _)| id.as_str().to_owned())
        };
        assert_eq!(kept(Some("a")).as_deref(), Some("a"));
        assert_eq!(kept(Some("b")), None, "another open thread");
        assert_eq!(kept(None), None, "nothing open");
    }

    #[test]
    fn encode_stays_within_its_bounds() {
        let threads = (0..40).map(|i| thread(&format!("s{i}"), &format!("/srv/{}", "p".repeat(200)))).collect();
        let mut s = snap(threads);
        s.chat = Some(("s0".into(), Arc::from(vec![Said::You("x".repeat(1000)); 20])));
        let bytes = encode(&s, &fleet(CodexShare::Messages));
        assert!(bytes.len() <= MAX_BYTES);
        let mut p = Previews::default();
        p.receive(&bytes);
        let v = p.visible(&fleet(CodexShare::Messages));
        assert_eq!(v.len(), MAX_SESSIONS);
        assert_eq!(v[0].tail.len(), TAIL_LINES);
        assert!(v[0].project.len() <= MAX_PROJECT && v[0].tail.iter().all(|l| l.len() <= MAX_LINE));
    }
}
