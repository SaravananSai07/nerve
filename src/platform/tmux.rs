use std::process::Command;

use super::SessionTarget;

struct Pane {
    id: String,
    tty: String,
    cwd: String,
}

pub(crate) struct TmuxBridge;

impl TmuxBridge {
    pub(crate) fn capture_screen(&self, target: &SessionTarget) -> Option<String> {
        let pane = self.find_pane(target)?;

        let output = Command::new("tmux").args(["capture-pane", "-t", &pane.id, "-p", "-S", "-100"]).output().ok()?;

        if !output.status.success() {
            return None;
        }

        let text = String::from_utf8_lossy(&output.stdout).to_string();
        if text.trim().is_empty() {
            return None;
        }
        Some(text)
    }

    fn enumerate_panes(&self) -> anyhow::Result<Vec<Pane>> {
        let output = Command::new("tmux")
            .args(["list-panes", "-a", "-F", "#{pane_id} #{pane_tty} #{pane_current_path}"])
            .output()?;

        let stdout = String::from_utf8_lossy(&output.stdout);
        let panes: Vec<Pane> = stdout
            .lines()
            .filter_map(|line| {
                let mut parts = line.splitn(3, ' ');
                let id = parts.next()?.to_string();
                let tty = parts.next()?.to_string();
                let cwd = parts.next()?.to_string();
                Some(Pane { id, tty, cwd })
            })
            .collect();

        Ok(panes)
    }

    fn find_pane(&self, target: &SessionTarget) -> Option<Pane> {
        let panes = self.enumerate_panes().ok()?;
        let cwd_path = std::path::Path::new(&target.cwd);

        if let Some(tty) = target.tty.as_deref() {
            if let Some(p) = panes.iter().find(|p| p.tty == tty) {
                return Some(Pane { id: p.id.clone(), tty: p.tty.clone(), cwd: p.cwd.clone() });
            }
        }

        panes.into_iter().find(|p| p.cwd == target.cwd || std::path::Path::new(&p.cwd) == cwd_path)
    }

    pub(crate) fn go_to_session(&self, target: &SessionTarget) -> anyhow::Result<()> {
        let pane = self.find_pane(target).ok_or_else(|| anyhow::anyhow!("no pane found for cwd {}", target.cwd))?;
        focus_pane(&pane.id)
    }
}

/// nerve's own pane.
pub(super) fn own_pane() -> Option<String> {
    std::env::var("TMUX_PANE").ok().filter(|p| crate::util::is_safe(p))
}

/// True only when nerve runs inside tmux and its pane's effective `mouse`
/// option reads exactly `off`. Read-only; any failure is `false`.
pub(crate) fn mouse_off() -> bool {
    let Some(pane) = own_pane() else { return false };
    Command::new("tmux")
        .args(["show-options", "-Av", "-t", &pane, "mouse"])
        .stdin(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .output()
        .is_ok_and(|o| o.status.success() && is_off(&o.stdout))
}

fn is_off(stdout: &[u8]) -> bool {
    stdout.trim_ascii() == b"off"
}

pub(super) fn focus_pane(pane_id: &str) -> anyhow::Result<()> {
    let status = Command::new("tmux").args(["select-pane", "-t", pane_id]).status()?;
    if !status.success() {
        anyhow::bail!("tmux select-pane failed for {pane_id}");
    }
    Ok(())
}

/// True for an exact `/dev/ttysN` or `/dev/pts/N` path.
pub(super) fn exact_tty(tty: &str) -> bool {
    let n = tty.strip_prefix("/dev/ttys").or_else(|| tty.strip_prefix("/dev/pts/")).unwrap_or("");
    !n.is_empty() && n.bytes().all(|b| b.is_ascii_digit())
}

/// A tmux id: `sigil` then digits (`$3`, `@7`, `%12`).
fn is_id(s: &str, sigil: char) -> bool {
    s.strip_prefix(sigil).is_some_and(|n| !n.is_empty() && n.bytes().all(|b| b.is_ascii_digit()))
}

/// Runs tmux with nothing reaching nerve's terminal; non-zero exit is an error.
fn tmux_quiet(args: &[&str]) -> anyhow::Result<Vec<u8>> {
    let out = Command::new("tmux")
        .args(args)
        .stdin(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .output()
        .map_err(|_| anyhow::anyhow!("tmux unavailable"))?;
    if !out.status.success() {
        anyhow::bail!("tmux command failed");
    }
    Ok(out.stdout)
}

const CODEX_FMT: &str = "#{session_id} #{window_id} #{pane_id} #{pane_tty}";

/// From `CODEX_FMT` rows, the `(session, window, pane)` whose tty is exactly
/// `tty`: one pane only, never `own`, and in `own`'s single session.
fn resolve_codex(listing: &str, own: &str, tty: &str) -> anyhow::Result<(String, String, String)> {
    let rows: Vec<[&str; 4]> = listing
        .lines()
        .filter_map(|l| {
            let mut p = l.splitn(4, ' ');
            Some([p.next()?, p.next()?, p.next()?, p.next()?])
        })
        .collect();
    let mut own_sessions: Vec<&str> = rows.iter().filter(|r| r[2] == own).map(|r| r[0]).collect();
    own_sessions.sort_unstable();
    own_sessions.dedup();
    let [session] = own_sessions[..] else { anyhow::bail!("nerve's tmux session is unknown") };
    let hits: Vec<&[&str; 4]> = rows.iter().filter(|r| r[3] == tty).collect();
    let Some(first) = hits.first() else { anyhow::bail!("no tmux pane has that tty") };
    if hits.iter().any(|r| !(is_id(r[0], '$') && is_id(r[1], '@') && is_id(r[2], '%'))) {
        anyhow::bail!("invalid tmux pane id");
    }
    if hits.iter().any(|r| r[2] != first[2]) {
        anyhow::bail!("several tmux panes share that tty");
    }
    if first[2] == own {
        anyhow::bail!("that tty is nerve's own pane");
    }
    let r = hits.iter().find(|r| r[0] == session).ok_or_else(|| anyhow::anyhow!("pane is in another tmux session"))?;
    Ok((r[0].to_string(), r[1].to_string(), r[2].to_string()))
}

/// Focus the pane whose tty is exactly `tty`, within nerve's own tmux
/// session only. `pid` is the caller-verified foreground Codex process;
/// tmux only knows the pane's shell PID, so it is not matched here.
pub(crate) fn focus_codex(tty: &str, pid: u32) -> anyhow::Result<()> {
    if !exact_tty(tty) || pid == 0 {
        anyhow::bail!("invalid focus target");
    }
    let own = own_pane().filter(|p| is_id(p, '%')).ok_or_else(|| anyhow::anyhow!("nerve is not in tmux"))?;
    let listing = tmux_quiet(&["list-panes", "-a", "-F", CODEX_FMT])?;
    let (session, window, pane) = resolve_codex(&String::from_utf8_lossy(&listing), &own, tty)?;
    // Pane ids are never reused, so re-reading this one guards a stale target.
    let now = tmux_quiet(&["display-message", "-p", "-t", &pane, "#{pane_tty}"])?;
    if now.trim_ascii() != tty.as_bytes() {
        anyhow::bail!("tmux pane changed");
    }
    let win = format!("{session}:{window}");
    tmux_quiet(&["select-window", "-t", &win, ";", "select-pane", "-t", &pane])?;
    Ok(())
}

/// Run `argv` in a new pane split beside the current one. A single
/// element is a shell command line, which tmux hands to the shell.
pub(super) fn open_split(argv: &[&str]) -> anyhow::Result<()> {
    let status = Command::new("tmux").args(["split-window", "-h"]).args(argv).status()?;
    if !status.success() {
        anyhow::bail!("tmux split-window failed");
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    #[test]
    fn only_off_counts() {
        assert!(super::is_off(b"off\n"));
        for s in [&b"on\n"[..], b"", b"offx", b"of"] {
            assert!(!super::is_off(s));
        }
    }

    const PANES: &str = "$1 @1 %1 /dev/ttys001\n$1 @1 %2 /dev/ttys013\n$1 @2 %3 /dev/ttys014\n$2 @3 %4 /dev/pts/9\n";

    fn ids(r: anyhow::Result<(String, String, String)>) -> Option<String> {
        r.ok().map(|(s, w, p)| format!("{s}{w}{p}"))
    }

    #[test]
    fn codex_pane_resolves_exactly_in_own_session() {
        // Same window as nerve and another window of the same session.
        assert_eq!(ids(super::resolve_codex(PANES, "%1", "/dev/ttys013")).as_deref(), Some("$1@1%2"));
        assert_eq!(ids(super::resolve_codex(PANES, "%1", "/dev/ttys014")).as_deref(), Some("$1@2%3"));
        // Wrong, partial, or nerve's own tty.
        for tty in ["/dev/ttys015", "/dev/ttys01", "ttys013", "/dev/ttys001"] {
            assert!(super::resolve_codex(PANES, "%1", tty).is_err(), "{tty}");
        }
        // Other session, and unknown own pane.
        assert!(super::resolve_codex(PANES, "%1", "/dev/pts/9").is_err());
        assert!(super::resolve_codex(PANES, "%9", "/dev/ttys013").is_err());
        assert!(super::exact_tty("/dev/pts/9") && !super::exact_tty("/dev/ttys13x") && !super::exact_tty("/dev/ttys"));
    }

    #[test]
    fn codex_pane_rejects_invalid_and_ambiguous() {
        let bad = "$1 @1 %1 /dev/ttys001\n$1 @1 %x;kill /dev/ttys013\n";
        assert!(super::resolve_codex(bad, "%1", "/dev/ttys013").is_err());
        let twice = "$1 @1 %1 /dev/ttys001\n$1 @1 %2 /dev/ttys013\n$1 @2 %3 /dev/ttys013\n";
        assert!(super::resolve_codex(twice, "%1", "/dev/ttys013").is_err());
        // One pane in a window linked into nerve's session and another is fine.
        let linked = "$2 @2 %2 /dev/ttys013\n$1 @1 %1 /dev/ttys001\n$1 @2 %2 /dev/ttys013\n";
        assert_eq!(ids(super::resolve_codex(linked, "%1", "/dev/ttys013")).as_deref(), Some("$1@2%2"));
        // Nerve's pane in two sessions: its session is ambiguous.
        let own_twice = "$1 @1 %1 /dev/ttys001\n$2 @1 %1 /dev/ttys001\n$1 @2 %2 /dev/ttys013\n";
        assert!(super::resolve_codex(own_twice, "%1", "/dev/ttys013").is_err());
    }
}
