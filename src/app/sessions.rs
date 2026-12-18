//! The Sessions page, end to end: its keys, search and prompt box, the
//! actions on the session under the cursor (here or on another device),
//! and its footer hints. Sync-only parts live in `fleet.rs`.

use std::time::Instant;

use crossterm::event::{KeyCode, KeyModifiers};
use tokio::sync::oneshot;

use super::{App, Confirm};
use crate::detect::claude;
use crate::detect::codex::{self, Command, Outcome, Target};
use crate::platform::SessionTarget;
use crate::state::session::{SessionKind, SessionState};
use crate::tui::dialog::Dialog;
use crate::tui::editor::{Edit, Editor};
use crate::tui::model::{Band, Origin, RowKey, Status};
use crate::tui::Footer;

/// What a Codex box does once its turn is known.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Act {
    Reply,
    /// Renames the thread, from a one-line name.
    Rename,
    /// Interrupts the turn, confirmed with y.
    Interrupt,
}

/// A reply, rename or interrupt bound to one Codex session and one
/// connection. `target` without `wait` is ready; with it, a write is on its way.
pub(super) struct Codex {
    key: RowKey,
    controls: codex::Controls,
    act: Act,
    target: Option<Target>,
    wait: Option<oneshot::Receiver<Outcome>>,
    queued: Instant,
    /// Why the last attempt didn't go through; the draft stays.
    note: Option<&'static str>,
}

impl Codex {
    pub(super) fn key(&self) -> &RowKey {
        &self.key
    }

    fn available(&self, snapshot: &codex::Snapshot) -> bool {
        snapshot.controls(&self.key.id) == Some(&self.controls)
    }

    pub(super) fn waiting(&self) -> bool {
        self.wait.is_some()
    }
}

const IDLE_HINT: &str = "Reply · Can run in the background or join new work";
const STEER_HINT: &str = "Steer · Adds to the current turn";
const RENAME_HINT: &str = "Rename · One line, up to 240 bytes";

/// The name to give a Codex thread: one clean, trimmed, nonempty line
/// accepted by the same validator as the worker.
fn codex_name(text: &str) -> Option<String> {
    let name = crate::util::sanitize::clean(text);
    let name = name.trim();
    codex::valid_name(name).then(|| name.to_owned())
}

/// Lines one wheel notch scrolls the transcript.
pub(super) const WHEEL: usize = 3;
/// Lines PgUp and PgDn scroll it.
const PAGE: usize = 12;

/// `site` here, `site on studio` elsewhere: how messages name a session.
fn label(project: &str, key: &RowKey) -> String {
    match &key.device {
        Some(d) => format!("{project} on {d}"),
        None => project.to_string(),
    }
}

/// Bytes a prompt typed into the panel can run to.
const COMPOSE_MAX: usize = 16 * 1024;

impl App {
    pub(super) fn sessions_key(&mut self, code: KeyCode) {
        // A request under the cursor takes y, n and ↵.
        if let Some(key) = self.cur_row().filter(|r| r.status == Status::Request).map(|r| r.key.clone()) {
            match code {
                KeyCode::Char('y') => return self.decide(&key, true, None, None),
                KeyCode::Char('n') => return self.decide(&key, false, None, None),
                KeyCode::Enter | KeyCode::Char('l') | KeyCode::Right => return self.review(key),
                _ => {}
            }
        }
        // A session still starting takes nothing a running one does; one
        // that didn't start takes r, e and x.
        if let Some(row) = self.cur_row().filter(|r| matches!(r.status, Status::Starting | Status::NotStarted)) {
            let (key, failed) = (row.key.clone(), row.status == Status::NotStarted);
            match code {
                KeyCode::Char('r') if failed => return self.retry_start(&key),
                KeyCode::Char('e') if failed => return self.edit_start(&key),
                KeyCode::Char('x') if failed => return self.dismiss_start(&key),
                KeyCode::Char('1'..='9' | 'i' | 'n' | 'p' | 't' | 'x' | 'r' | 'R' | 'P' | 'H') => {
                    return self.say(if failed {
                        "It didn't start: r retries it, e edits the prompt, x dismisses it."
                    } else {
                        "It hasn't started yet."
                    });
                }
                _ => {}
            }
        }
        if let Some(row) = self.cur_row().filter(|r| r.key.origin == Origin::Codex && r.is_local()) {
            if self.observed.controls(&row.key.id).is_some() {
                match code {
                    KeyCode::Char('r' | 'i') => return self.codex_start(Act::Reply),
                    KeyCode::Char('R') => return self.codex_start(Act::Rename),
                    KeyCode::Char('x') => return self.codex_start(Act::Interrupt),
                    _ => {}
                }
            }
        }
        if matches!(code, KeyCode::Char('t' | 'e')) && self.cur_row().is_some_and(|r| r.preview) {
            return self.say("Read-only preview. Continue on its device.");
        }
        if self.cur_row().is_some_and(|r| r.preview || r.key.origin != Origin::Claude)
            && matches!(code, KeyCode::Char('1'..='9' | 'i' | 'n' | 'p' | 'x' | 'r' | 'R' | 'P' | 'H'))
        {
            return self.say("Read-only here. Continue in the original session.");
        }
        match code {
            KeyCode::Char('g') => {
                self.prefs.grouping = self.prefs.grouping.next();
                self.prefs.save(&self.paths);
            }
            KeyCode::Char('f') => {
                self.ui.filter = match self.ui.filter {
                    None => Some(Origin::Claude),
                    Some(Origin::Claude) => Some(Origin::Codex),
                    _ => None,
                };
            }
            KeyCode::Char('!') => {
                self.ui.filter = None;
                self.ui.find = None;
            }
            KeyCode::Char('e') if self.ui.open => self.ui.expanded = !self.ui.expanded,
            KeyCode::Char('j') | KeyCode::Down => self.move_cursor(1),
            KeyCode::Char('k') | KeyCode::Up => self.move_cursor(-1),
            KeyCode::Enter | KeyCode::Char('l') | KeyCode::Right if self.ui.cur.is_some() => self.ui.open = true,
            KeyCode::Char('h') | KeyCode::Left => self.ui.open = false,
            KeyCode::PageUp if self.ui.open => self.scroll_by(PAGE as isize),
            KeyCode::PageDown if self.ui.open => self.scroll_by(-(PAGE as isize)),
            KeyCode::Home if self.ui.open => self.ui.scroll.set(usize::MAX),
            KeyCode::End if self.ui.open => self.ui.scroll.set(0),
            KeyCode::Esc => {
                if self.ui.screen.take().is_none() {
                    if self.ui.open {
                        self.ui.open = false;
                    } else if self.ui.find.take().is_none() {
                        self.ui.filter = None;
                    }
                }
            }
            KeyCode::Char('/') => {
                self.ui.find.get_or_insert_with(String::new);
                self.ui.finding = true;
                self.ui.open = false;
            }
            KeyCode::Char(c @ '1'..='9') => self.answer(c as usize - '1' as usize),
            KeyCode::Char('i') => self.start_compose(),
            KeyCode::Char('n') => self.open_notify(),
            KeyCode::Char('p') => self.private_key(),
            KeyCode::Char('t') => self.jump(),
            KeyCode::Char('x') => self.ask_stop(),
            KeyCode::Char('r') => self.start_rename(),
            KeyCode::Char('P') => self.ask_capture(),
            KeyCode::Char('H') => self.start_handoff(),
            KeyCode::Char('s') => self.start_session_dialog(),
            KeyCode::Char('c') => self.copy_title(),
            _ => {}
        }
    }

    /// The whole title of the session under the cursor, however much of
    /// it the list shows. A request is not a session: nothing to copy.
    fn copyable_title(&self) -> Option<String> {
        self.cur_row()
            .filter(|r| r.key.origin != Origin::Request && r.status != Status::Request)
            .map(|r| r.title.replace(char::is_control, " "))
            .filter(|t| !t.trim().is_empty())
    }

    fn copy_title(&mut self) {
        match self.copyable_title() {
            Some(title) => self.copy_text(title, "Title"),
            None if self.cur_row().is_some() => self.say("No title to copy."),
            None => {}
        }
    }

    /// Put text on the clipboard off the UI thread (it spawns a helper).
    /// The message names only `what` ("Title", "Selection"), never the text.
    pub(super) fn copy_text(&mut self, text: String, what: &'static str) {
        if text.trim().is_empty() {
            return self.say(format!("No {} to copy.", what.to_lowercase()));
        }
        self.run_action("Copying…".into(), move || {
            if crate::platform::copy_to_clipboard(&text) {
                format!("{what} copied.")
            } else {
                format!("Couldn't copy the {}.", what.to_lowercase())
            }
        });
    }

    fn move_cursor(&mut self, by: isize) {
        let order = self.order();
        if order.is_empty() {
            return;
        }
        let i = self.ui.cur.as_ref().and_then(|k| order.iter().position(|o| o == k)).unwrap_or(0);
        let next = (i as isize + by).clamp(0, order.len() as isize - 1) as usize;
        self.select_row(order[next].clone());
    }

    pub(super) fn select_row(&mut self, key: RowKey) {
        if self.ui.cur.as_ref() != Some(&key) {
            self.ui.cur = Some(key);
            self.ui.screen = None;
        }
    }

    pub(super) fn find_key(&mut self, code: KeyCode) {
        match code {
            KeyCode::Esc => {
                self.ui.find = None;
                self.ui.finding = false;
            }
            KeyCode::Enter => {
                self.ui.finding = false;
                if self.ui.find.as_deref() == Some("") {
                    self.ui.find = None;
                }
            }
            KeyCode::Backspace => {
                if let Some(q) = self.ui.find.as_mut() {
                    q.pop();
                }
            }
            KeyCode::Char(c) => self.ui.find.get_or_insert_with(String::new).push(c),
            _ => {}
        }
    }

    pub(super) fn compose_key(&mut self, code: KeyCode, mods: KeyModifiers) {
        if self.ui.codex.is_some() {
            return self.codex_key(code, mods);
        }
        let Some(editor) = self.ui.compose.as_mut() else { return };
        match code {
            KeyCode::Esc => self.ui.compose = None,
            _ => {
                if editor.key(code, mods) == Edit::Submit {
                    let text = editor.take();
                    self.ui.compose = None;
                    if !text.trim().is_empty() {
                        self.send_prompt(text);
                    }
                }
            }
        }
    }

    /// r, i, x or R on a Codex session this connection may act on: check
    /// its turn first, holding this connection for everything that follows.
    fn codex_start(&mut self, act: Act) {
        let Some(row) = self.cur_row() else { return };
        let (key, working) = (row.key.clone(), row.status == Status::Working);
        if act == Act::Interrupt && !working {
            return self.say("Not working now. Nothing to interrupt.");
        }
        let Some(controls) = self.observed.controls(&key.id).cloned() else { return };
        let Some(rx) = controls.request(Command::Prepare { id: key.id.clone(), working }) else {
            return self.say("Codex is busy. Try again.");
        };
        self.ui.codex =
            Some(Codex { key, controls, act, target: None, wait: Some(rx), queued: Instant::now(), note: None });
        self.ui.toast = None;
        self.ui.codex_notice = None;
        self.ui.open = true;
        if act != Act::Interrupt {
            self.ui.compose = Some(Editor::new(COMPOSE_MAX));
        }
    }

    fn codex_ask(&mut self, cmd: Command) {
        let Some(c) = self.ui.codex.as_mut() else { return };
        if self.ui.cur.as_ref() != Some(&c.key) || !c.available(&self.observed) {
            return self.say("Codex connection or input changed. Nothing sent.");
        }
        match c.controls.request(cmd) {
            Some(rx) => (c.wait, c.queued, c.note) = (Some(rx), Instant::now(), None),
            None => self.say("Codex is busy. Nothing sent. Try again."),
        }
    }

    /// A send or interrupt is on its way: nothing changes until it answers.
    pub(super) fn codex_writing(&self) -> bool {
        self.ui.codex.as_ref().is_some_and(|c| c.wait.is_some() && c.target.is_some())
    }

    /// The session or connection went away under the box.
    pub(super) fn drop_codex(&mut self) {
        let writing = self.codex_writing();
        if self.ui.codex.take().is_some() && writing {
            self.say("Left before Codex answered. Check the session.");
        }
    }

    fn codex_key(&mut self, code: KeyCode, mods: KeyModifiers) {
        let Some(c) = &self.ui.codex else { return };
        let waiting = c.waiting();
        if waiting && c.target.is_some() {
            return;
        }
        if c.act == Act::Interrupt {
            if !c.available(&self.observed) {
                self.ui.codex = None;
                return self.say("Codex changed. Interrupt cancelled.");
            }
            match (c.target.clone(), code) {
                (Some(t), KeyCode::Char('y' | 'Y')) => self.codex_ask(Command::Interrupt(t)),
                // Still checking: only Esc leaves.
                (None, k) if k != KeyCode::Esc => {}
                _ => self.ui.codex = None,
            }
            return;
        }
        if code == KeyCode::Esc {
            self.ui.codex = None;
            self.ui.compose = None;
            return;
        }
        let Some(editor) = self.ui.compose.as_mut() else { return };
        if code == KeyCode::Char('y') && mods.contains(KeyModifiers::CONTROL) {
            let draft = editor.text().to_owned();
            return self.copy_text(draft, "Draft");
        }
        if editor.key(code, mods) != Edit::Submit || editor.text().trim().is_empty() {
            return;
        }
        match &c.target {
            _ if waiting => self.say("Still checking Codex. Send once it's ready."),
            Some(t) if c.act == Act::Rename => match codex_name(editor.text()) {
                Some(name) => {
                    let cmd = Command::Rename(t.clone(), name);
                    self.codex_ask(cmd);
                }
                None => self.say("A name is one line, up to 240 bytes. Nothing sent."),
            },
            Some(t) => {
                let cmd = Command::Send(t.clone(), editor.text().to_owned());
                self.codex_ask(cmd);
            }
            // After a failure, ↵ only checks again; sending takes another ↵.
            None => {
                let working = self.row(&c.key).is_some_and(|r| r.status == Status::Working);
                self.codex_ask(Command::Prepare { id: c.key.id.clone(), working });
            }
        }
    }

    /// Take Codex's answer, if it came. Runs every pass.
    pub(super) fn poll_codex(&mut self) -> bool {
        use tokio::sync::oneshot::error::TryRecvError;
        let Some(c) = self.ui.codex.as_mut() else { return false };
        let Some(rx) = c.wait.as_mut() else { return false };
        let outcome = match rx.try_recv() {
            // A long roster refresh can delay a queued request. Drop the
            // receiver rather than freezing the editor indefinitely.
            Err(TryRecvError::Empty) if c.queued.elapsed().as_secs() < 15 => return false,
            Err(TryRecvError::Empty) => Outcome::Unknown,
            Ok(o) => o,
            Err(TryRecvError::Closed) => Outcome::Unknown,
        };
        let Some(mut c) = self.ui.codex.take() else { return false };
        c.wait = None;
        let stop = c.act == Act::Interrupt;
        let (done, msg) = match (outcome, c.target.take()) {
            (Outcome::Ready(t), None) if t.id == c.key.id && (t.working || !stop) => {
                c.target = Some(t);
                self.ui.codex = Some(c);
                return true;
            }
            (Outcome::Sent, Some(t)) if c.act == Act::Reply => {
                (true, if t.working { "Steer accepted · May appear when the turn ends" } else { "Sent." })
            }
            (Outcome::Renamed, Some(_)) if c.act == Act::Rename => (true, "Renamed."),
            (Outcome::Interrupted, Some(_)) if stop => (true, "Interrupted."),
            (_, None) if stop => (true, "Couldn't verify the turn. No interrupt sent."),
            (_, None) => {
                c.note = Some("Not ready · Draft kept · ↵ checks again");
                (false, "Couldn't verify the turn. Nothing sent.")
            }
            (Outcome::Refused, _) if stop => (true, "Turn changed or interrupt refused."),
            (Outcome::Refused, _) if c.act == Act::Rename => {
                c.note = Some("Not renamed · Name kept · ↵ checks again");
                (false, "Not renamed. Check the session before trying again.")
            }
            (Outcome::Refused, _) => {
                c.note = Some("Not sent · Draft kept · ↵ checks again");
                (false, "Not sent. Check the turn before trying again.")
            }
            _ if stop => (true, "No clear answer from Codex. Check whether it stopped."),
            _ if c.act == Act::Rename => {
                c.note = Some("No clear answer · Check the name before renaming · ↵ checks again");
                (false, "No clear answer from Codex. Name kept.")
            }
            _ => {
                c.note = Some("No clear answer · Check before resending · ↵ checks again");
                (false, "No clear answer from Codex. Draft kept.")
            }
        };
        if done {
            self.ui.compose = None;
        } else {
            self.ui.codex = Some(c);
        }
        self.ui.toast = None;
        self.ui.codex_notice = Some((msg, Instant::now() + super::TOAST));
        true
    }

    /// The Codex panel's line about replying, or None where it is read-only.
    pub(super) fn codex_hint(&self) -> Option<&'static str> {
        let row = self.cur_row().filter(|r| r.is_local() && r.key.origin == Origin::Codex)?;
        let Some(c) = self.ui.codex.as_ref().filter(|c| c.key == row.key) else {
            self.observed.controls(&row.key.id)?;
            return Some(if row.status == Status::Working { STEER_HINT } else { IDLE_HINT });
        };
        let (stop, rename) = (c.act == Act::Interrupt, c.act == Act::Rename);
        Some(match (&c.target, c.wait.is_some()) {
            (Some(_), true) if stop => "Interrupting…",
            (Some(_), true) if rename => "Renaming…",
            (Some(_), true) => "Sending…",
            _ if !c.available(&self.observed) && stop => "Turn unavailable · Esc cancels",
            _ if !c.available(&self.observed) => "Input unavailable · Ctrl+Y copies draft · Esc closes",
            (None, true) if stop => "Checking the current turn…",
            (None, true) if rename => "Checking Codex · Rename: one line, up to 240 bytes",
            (None, true) => "Checking Codex · Type now, send once ready",
            (Some(_), false) if stop => "Interrupt the current turn? y confirms",
            (Some(_), false) if rename => RENAME_HINT,
            (Some(t), false) => {
                if t.working {
                    STEER_HINT
                } else {
                    IDLE_HINT
                }
            }
            (None, false) => c.note.unwrap_or("Not ready · ↵ checks again"),
        })
    }

    /// The y question once an interrupt's turn is known.
    pub(super) fn codex_confirm(&self) -> Option<Footer> {
        let c = self.ui.codex.as_ref().filter(|c| {
            c.act == Act::Interrupt && c.target.is_some() && c.wait.is_none() && c.available(&self.observed)
        })?;
        let name = self.row(&c.key).map_or("this session", |r| r.title.as_str());
        Some(Footer::Confirm {
            text: format!("Interrupt {name}?"),
            hints: vec![("y", "Interrupt".into()), ("Any other key", "Cancel".into())],
        })
    }

    /// Scroll the open panel up (positive) or down; the panel clamps it.
    pub(super) fn scroll_by(&mut self, by: isize) {
        self.ui.scroll.set(self.ui.scroll.get().saturating_add_signed(by));
    }

    pub(super) fn answer(&mut self, i: usize) {
        let Some(row) = self.cur_row().filter(|r| r.status.band() == Band::Need) else { return };
        let Some(ask) = &row.ask else {
            let msg = if row.is_local() {
                "Answer it in its terminal: press t."
            } else {
                "Answer it in its terminal on its device."
            };
            return self.say(msg);
        };
        let Some(choice) = ask.options.get(i).cloned() else { return };
        if self.ui.sending.as_ref().is_some_and(|(k, ..)| *k == row.key) {
            return;
        }
        let (key, request, permission, project) =
            (row.key.clone(), ask.request.clone(), ask.permission, row.project.clone());
        let to = key.device.clone().unwrap_or_else(|| "this device".into());
        if self.send_answer(&key, request, permission, &choice) {
            self.ui.sending = Some((key.clone(), format!("Sending to {to}…"), Instant::now()));
            self.say(format!("Answered {}: {choice}", label(&project, &key)));
        }
    }

    pub(super) fn start_compose(&mut self) {
        let Some(row) = self.cur_row() else { return };
        let msg = match (row.status, self.can_compose(), row.can_send) {
            (Status::Offline, ..) => {
                Some(format!("Can't reach {}. It's offline.", row.key.device.as_deref().unwrap_or("it")))
            }
            (_, false, _) => Some("Sending prompts needs sync: press c in Settings to connect a device.".to_string()),
            (_, true, false) => Some("This session has no terminal or mod to send a prompt through.".to_string()),
            _ => None,
        };
        match msg {
            Some(m) => self.say(m),
            None => {
                self.ui.open = true;
                self.ui.compose = Some(Editor::new(COMPOSE_MAX));
            }
        }
    }

    pub(super) fn send_prompt(&mut self, text: String) {
        let Some(row) = self.cur_row() else { return };
        let (key, project, working) = (row.key.clone(), row.project.clone(), row.status == Status::Working);
        if self.send_text(&key, text) {
            self.say(if working {
                "Queued. It sends when this turn ends.".to_string()
            } else {
                format!("Sent to {}", label(&project, &key))
            });
        }
    }

    pub(super) fn open_notify(&mut self) {
        let Some(row) = self.cur_row() else { return };
        let (key, project) = (row.key.clone(), row.project.clone());
        let set = self.notify_set(&key);
        let settings = self.notify_prefs().finished;
        let devices = self.devices();
        self.ui.dialog = Some(Dialog::Notify { key, project, devices, set, settings, i: 0 });
    }

    pub(super) fn save_notify(&mut self, d: Dialog) {
        let Dialog::Notify { key, project, set, .. } = d else { return };
        let on = !set.is_empty();
        let who: Vec<String> =
            set.iter().map(|d| if *d == self.me { "this device".to_string() } else { d.clone() }).collect();
        if self.set_notify(&key, set) {
            self.say(if on {
                format!("You'll hear when {project} finishes, on {}.", crate::util::text::list_join(&who))
            } else {
                format!("No notification when {project} finishes.")
            });
        }
    }

    fn jump(&mut self) {
        let Some(row) = self.cur_row() else { return };
        if let Some(dev) = &row.key.device {
            return self.say(format!("Runs on {dev}, so its terminal is there."));
        }
        // Dispatch by origin *before* looking up the ID: Claude and Codex
        // sessions can have the same ID and must never share a target.
        match row.key.origin {
            Origin::Request => return,
            Origin::Codex => {
                if !self.observed.online {
                    return self.say("Codex is offline. Reconnect before jumping.");
                }
                let id = row.key.id.clone();
                let Some(target) = self.observed.terminals.get(&id).cloned() else {
                    return self.say("No verified terminal for this session. Continue in Codex.");
                };
                let Some(focus) = self.bridge.codex_focus() else {
                    return self.say("Start nerve inside tmux or Ghostty to jump to Codex.");
                };
                return self.run_action("Checking the Codex terminal…".into(), move || {
                    let Some((tty, pid)) = target.verify(&id) else {
                        return "Can't verify the foreground Codex session. No terminal selected.".into();
                    };
                    match focus(tty, pid) {
                        Ok(()) => "Switched to Codex.".into(),
                        Err(_) => "No matching Codex terminal in this tmux session or Ghostty.".into(),
                    }
                });
            }
            Origin::Claude => {}
        }
        let Some(session) = self.registry.get(&row.key.id) else { return };
        match session.kind {
            SessionKind::Terminal => {
                let target = SessionTarget::from(session);
                if let Err(e) = self.bridge.go_to_session(&target) {
                    self.say(e.to_string());
                }
            }
            SessionKind::Desktop => {
                if let Err(e) = crate::platform::focus_desktop_app() {
                    self.say(e.to_string());
                }
            }
            SessionKind::Background => {
                // No tab to jump to: open `claude attach` in a split where
                // the terminal allows it, else hand over the command.
                let cmd = claude::attach_command(session.id.as_str(), &session.claude_root);
                let job = claude::job_id(session.id.as_str()).to_string();
                match self.bridge.open_command(&[&cmd]) {
                    Ok(true) => self.say(format!("Attached to background job {job}.")),
                    Ok(false) if crate::platform::copy_to_clipboard(&cmd) => {
                        self.say(format!("Copied {cmd}. Paste it in any terminal."))
                    }
                    Ok(false) => self.say(format!("Run {cmd} in any terminal.")),
                    Err(e) => self.say(e.to_string()),
                }
            }
        }
    }

    pub(super) fn ask_stop(&mut self) {
        let Some(row) = self.cur_row() else { return };
        let key = row.key.clone();
        let text = label(&row.project, &key);
        if key.device.is_none() {
            let Some(s) = self.registry.get(&key.id) else { return };
            // A Dormant session is still alive (a job parked for days, a
            // prompt left for days), so it can be stopped; the kill
            // re-checks that its pid is still claude.
            if *s.state() == SessionState::Vanished {
                return self.say("That session has already ended.");
            }
            if s.kind == SessionKind::Desktop {
                return self.say("A desktop session: close it in the Claude app.");
            }
        } else if row.status == Status::Offline {
            return self.say(format!("Can't reach {}. It's offline.", key.device.as_deref().unwrap_or("it")));
        }
        self.ui.confirm = Some(Confirm::Stop { key, label: text });
    }

    pub(super) fn stop(&mut self, key: &RowKey) {
        if key.origin != Origin::Claude {
            return;
        }
        let Some(name) = self.row(key).filter(|r| !r.preview).map(|r| label(&r.project, key)) else { return };
        if key.device.is_some() {
            self.stop_remote(key);
            return self.say(format!("Asked {name} to stop."));
        }
        let Some(s) = self.registry.get(&key.id) else { return };
        let (id, root, kind) = (s.id.as_str().to_string(), s.claude_root.clone(), s.kind);
        // Both paths shell out (`claude stop`, or a fresh `ps` to
        // re-validate the pid), so they run off the UI thread.
        let done = move |r: Result<String, String>| match r {
            Ok(_) => format!("Stopped {name}."),
            Err(e) => format!("Couldn't stop {name}: {e}"),
        };
        match kind {
            SessionKind::Background => {
                self.run_action("Stopping…".into(), move || done(claude::stop_background_job(&id, &root)))
            }
            SessionKind::Terminal => self.run_action("Stopping…".into(), move || {
                done(claude::kill_by_session_id(&id).map(|pid| pid.to_string()))
            }),
            SessionKind::Desktop => {}
        }
    }

    pub(super) fn start_rename(&mut self) {
        let Some(row) = self.cur_row() else { return };
        if let Some(dev) = &row.key.device {
            return self.say(format!("Rename it on {dev}."));
        }
        let key = row.key.clone();
        let buf = row.title.clone();
        self.ui.dialog = Some(Dialog::Rename { key, buf });
    }

    pub(super) fn commit_rename(&mut self, d: Dialog) {
        let Dialog::Rename { key, buf } = d else { return };
        let name = buf.trim().to_string();
        if name.is_empty() {
            return;
        }
        if self.registry.name_taken(&name, &key.id) {
            return self.say(format!("Another session is already called {name}."));
        }
        if let Some(s) = self.registry.get_mut(&key.id) {
            s.rename_to(name);
        }
    }

    pub(super) fn ask_capture(&mut self) {
        let Some(row) = self.cur_row() else { return };
        let key = row.key.clone();
        let terminal =
            key.device.is_none() && self.registry.get(&key.id).is_some_and(|s| s.kind == SessionKind::Terminal);
        if !terminal || !self.bridge.is_active() {
            return self.say("Only a terminal tab on this device has a screen to capture.");
        }
        if self.prefs.preview_flicker_accepted {
            self.capture(&key);
        } else {
            self.ui.confirm = Some(Confirm::Capture { key });
        }
    }

    pub(super) fn capture(&mut self, key: &RowKey) {
        if key.origin != Origin::Claude {
            return;
        }
        let Some(s) = self.registry.get(&key.id) else { return };
        match self.bridge.capture_screen(&SessionTarget::from(s)) {
            // Captured text crosses into this terminal: strip anything that
            // isn't plain text first.
            Some(text) => {
                let lines = text.lines().map(crate::util::sanitize::clean).collect();
                self.ui.screen = Some((key.clone(), lines));
                self.ui.open = true;
            }
            None => self.say("Couldn't capture that screen."),
        }
    }

    /// The footer's hints on the Sessions page.
    pub(super) fn sessions_hints(&self) -> Vec<(&'static str, String)> {
        let h = |k: &'static str, v: &str| (k, v.to_string());
        if let Some(c) = &self.ui.codex {
            return match (&c.target, c.wait.is_some()) {
                (Some(_), true) => Vec::new(),
                _ if c.act == Act::Interrupt => vec![h("Esc", "Cancel")],
                _ if !c.available(&self.observed) => vec![h("Ctrl+Y", "Copy draft"), h("Esc", "Close")],
                (Some(_), false) if c.act == Act::Rename => vec![h("↵", "Rename"), h("Esc", "Cancel")],
                (None, true) if c.act == Act::Rename => vec![h("Esc", "Cancel")],
                (Some(t), false) => {
                    vec![h("↵", if t.working { "Steer" } else { "Send" }), h("⌥↵", "New line"), h("Esc", "Cancel")]
                }
                (None, true) => vec![h("⌥↵", "New line"), h("Esc", "Cancel")],
                (None, false) => vec![h("↵", "Check again"), h("Esc", "Cancel")],
            };
        }
        if self.ui.compose.is_some() {
            let working = self.cur_row().is_some_and(|r| r.status == Status::Working);
            return vec![h("↵", if working { "Queue" } else { "Send" }), h("⌥↵", "New line"), h("Esc", "Cancel")];
        }
        let Some(row) = self.cur_row() else {
            if self.ui.filter.is_some() || self.ui.find.is_some() {
                return vec![h("!", "Show all"), h("f", "Agent"), h("/", "Find"), h("?", "Keys")];
            }
            let mut v = if self.claude_installed { vec![h("/", "Find")] } else { Vec::new() };
            if self.can_compose() {
                v.push(h("s", "Start a session"));
            }
            v.extend([h("Tab", "Next page"), h("?", "Keys"), h("q", "Quit")]);
            return v;
        };
        if matches!(row.status, Status::Starting | Status::NotStarted) {
            let mut v: Vec<(&str, String)> = Vec::new();
            if row.status == Status::NotStarted {
                v.extend(crate::tui::sessions::START_FAILED.map(|(k, l)| h(k, l)));
            }
            v.push(if self.ui.open { h("Esc", "Back") } else { h("↵", "Open") });
            v.extend([h("/", "Find"), h("?", "Keys")]);
            return v;
        }
        if row.status == Status::Request {
            return vec![h("y", "Allow"), h("↵", "Review"), h("n", "Refuse"), h("/", "Find"), h("?", "Keys")];
        }
        if row.preview || row.key.origin == Origin::Codex {
            let panel = if self.ui.open { h("Esc", "Back") } else { h("↵", "Open") };
            let mut v = vec![panel];
            if row.key.device.is_none()
                && self.observed.online
                && self.observed.terminals.contains_key(&row.key.id)
                && self.bridge.is_active()
            {
                v.push(h("t", "Terminal"));
            }
            if row.is_local() && self.observed.controls(&row.key.id).is_some() {
                let working = row.status == Status::Working;
                v.push(h("r", if working { "Steer" } else { "Reply" }));
                if working {
                    v.push(h("x", "Interrupt"));
                }
                v.push(h("R", "Rename"));
            }
            v.extend([h("f", "Agent"), h("/", "Find")]);
            if self.ui.open && !row.preview {
                v.push(h("e", "Tools"));
            }
            v.extend([h("c", "Copy title"), h("?", "Keys")]);
            return v;
        }
        let mut v = Vec::new();
        if let Some(ask) = row.ask.as_ref().filter(|_| row.status.band() == Band::Need) {
            let n = ask.options.len();
            v.push((if n > 1 { "1–9" } else { "1" }, "Answer".to_string()));
        }
        if !self.ui.open {
            v.push(h("↵", "Open"));
        } else if self.can_compose() && row.can_send {
            v.push(h("i", "Reply"));
        }
        v.push(h("n", if row.notify { "Notifying" } else { "Notify" }));
        if row.is_local() && self.can_private() {
            v.push(h("p", if row.private { "Share" } else { "Private" }));
        }
        if row.is_local() {
            v.push(h("t", "Terminal"));
        }
        if self.ui.open && row.status == Status::Working {
            v.push(h("x", "Stop"));
        }
        v.push(h("c", "Copy title"));
        v.push(if self.ui.open || self.ui.screen.is_some() {
            h("Esc", "Back")
        } else if self.ui.find.is_some() {
            h("Esc", "Clear")
        } else {
            h("/", "Find")
        });
        v.extend([h("f", "Agent"), h("Tab", "Next page"), h("?", "Keys")]);
        v
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::platform::Bridge;
    use crate::state::session::DiscoverySnapshot;

    // Never touches the clipboard: only the title chosen, and an empty one.
    #[test]
    fn c_copies_the_whole_title_and_never_an_empty_one() {
        let mut s = DiscoverySnapshot::for_test("s1", SessionState::Idle);
        s.kind = SessionKind::Terminal;
        let mut app = App::for_test(Bridge::NoOp, vec![s]);
        let long = "a title far longer than any list column could ever show in full".to_string();
        app.rows[0].title = long.clone();
        assert_eq!(app.copyable_title(), Some(long));
        app.rows[0].title = "  ".into();
        assert_eq!(app.copyable_title(), None);
        app.sessions_key(KeyCode::Char('c'));
        assert_eq!(app.toast_text(), "No title to copy.");
        app.copy_text(String::new(), "Selection");
        assert_eq!(app.toast_text(), "No selection to copy.");
    }

    type Requests = tokio::sync::mpsc::Receiver<codex::Request>;

    fn codex_app(working: bool) -> (App, Requests) {
        use crate::util::sanitize::Sanitised;
        let mut app = App::for_test(Bridge::NoOp, vec![]);
        let (controls, rx) = codex::channel();
        app.observed.controls = Some(controls);
        app.observed.online = true;
        app.observed.threads = vec![codex::Thread {
            id: Sanitised::new("t1"),
            name: Sanitised::new("Build"),
            cwd: Sanitised::new("/tmp/x"),
            model: None,
            branch: None,
            activity: if working { codex::Activity::Working } else { codex::Activity::Idle },
            since: 0,
            completed: false,
            cli: false,
            named: true,
            direct: true,
        }]
        .into();
        app.land("laptop/codex:t1");
        app.rebuild();
        (app, rx)
    }

    fn answer(app: &mut App, rx: &mut Requests, o: Outcome) -> Command {
        let cmd = rx.try_recv().unwrap().answer(o);
        assert!(app.poll_codex());
        cmd
    }

    fn turn(working: bool) -> Target {
        Target { id: "t1".into(), turn: "u1".into(), working }
    }

    fn key(app: &mut App, code: KeyCode) {
        app.handle_key(code, KeyModifiers::NONE);
        app.rebuild();
    }

    #[test]
    fn a_codex_reply_waits_for_its_turn_and_keeps_the_draft_on_failure() {
        let (mut app, mut rx) = codex_app(false);
        key(&mut app, KeyCode::Char('r'));
        assert!(app.ui.open && app.ui.compose.is_some());
        for c in "hi".chars() {
            key(&mut app, KeyCode::Char(c));
        }
        key(&mut app, KeyCode::Enter);
        assert!(app.toast_text().contains("Still checking"));
        assert_eq!(rx.len(), 1, "no send before Ready");
        answer(&mut app, &mut rx, Outcome::Ready(turn(false)));
        assert_eq!(app.codex_hint(), Some(IDLE_HINT));
        key(&mut app, KeyCode::Enter);
        // Frozen on its way: keys, paste, Esc, and no second send.
        key(&mut app, KeyCode::Char('x'));
        app.paste("zz");
        key(&mut app, KeyCode::Esc);
        key(&mut app, KeyCode::Enter);
        assert_eq!(rx.len(), 1);
        assert_eq!(app.ui.compose.as_ref().map(Editor::text), Some("hi"));
        assert_eq!(answer(&mut app, &mut rx, Outcome::Unknown), Command::Send(turn(false), "hi".into()));
        assert_eq!(app.ui.compose.as_ref().map(Editor::text), Some("hi"), "draft kept");
        key(&mut app, KeyCode::Enter);
        assert!(
            matches!(answer(&mut app, &mut rx, Outcome::Ready(turn(false))), Command::Prepare { .. }),
            "↵ only checks again"
        );
        assert_eq!(app.codex_hint(), Some(IDLE_HINT));
        key(&mut app, KeyCode::Enter);
        answer(&mut app, &mut rx, Outcome::Sent);
        assert!(app.ui.compose.is_none() && app.ui.codex.is_none());
    }

    #[test]
    fn a_lost_preparation_is_not_an_uncertain_write() {
        let (mut app, mut rx) = codex_app(false);
        key(&mut app, KeyCode::Char('r'));
        app.paste("draft");
        drop(rx.try_recv().unwrap());
        assert!(app.poll_codex());
        assert!(app.notice(Instant::now()).unwrap().contains("Nothing sent"));
        assert_eq!(app.ui.compose.as_ref().map(Editor::text), Some("draft"));
    }

    #[test]
    fn a_codex_interrupt_needs_y_once_its_turn_is_known() {
        let (mut app, mut rx) = codex_app(true);
        key(&mut app, KeyCode::Char('x'));
        assert!(app.ui.compose.is_none());
        key(&mut app, KeyCode::Char('y'));
        key(&mut app, KeyCode::Tab);
        assert_eq!((rx.len(), app.ui.page), (1, crate::tui::Page::Sessions), "blocked while checking");
        answer(&mut app, &mut rx, Outcome::Ready(turn(true)));
        assert!(matches!(app.footer(&app.body()), Footer::Confirm { .. }));
        key(&mut app, KeyCode::Char('y'));
        assert_eq!(answer(&mut app, &mut rx, Outcome::Interrupted), Command::Interrupt(turn(true)));
        assert!(app.ui.codex.is_none());
        assert_eq!(app.notice(Instant::now()), Some("Interrupted."));
        // A notification click never carries a draft to another session.
        key(&mut app, KeyCode::Char('i'));
        app.land("laptop/s1");
        app.rebuild();
        assert!(app.ui.codex.is_none() && app.ui.compose.is_none());
    }

    #[test]
    fn a_codex_name_is_one_clean_line_of_240_bytes() {
        assert_eq!(codex_name("  Fix \x1b[31mtests  ").as_deref(), Some("Fix tests"));
        assert_eq!(codex_name(&"é".repeat(120)).map(|n| n.len()), Some(240));
        assert!(codex_name(&"a".repeat(241)).is_none());
        assert!(codex_name("a\nb").is_none() && codex_name(" \t ").is_none());
    }

    #[test]
    fn a_codex_rename_checks_its_turn_and_keeps_the_name_on_failure() {
        let (mut app, mut rx) = codex_app(false);
        assert!(app.sessions_hints().iter().any(|(k, _)| *k == "R"));
        key(&mut app, KeyCode::Char('R'));
        assert!(app.codex_hint().unwrap().contains("240 bytes"));
        app.paste("a\nb");
        answer(&mut app, &mut rx, Outcome::Ready(turn(false)));
        assert_eq!(app.codex_hint(), Some(RENAME_HINT));
        key(&mut app, KeyCode::Enter);
        assert!(rx.is_empty() && app.toast_text().contains("240 bytes"), "an invalid name is never sent");
        let editor = app.ui.compose.as_mut().unwrap();
        editor.take();
        editor.insert(" Ship it ");
        key(&mut app, KeyCode::Enter);
        assert_eq!(answer(&mut app, &mut rx, Outcome::Refused), Command::Rename(turn(false), "Ship it".into()));
        assert!(rx.is_empty(), "no retry");
        assert_eq!(app.ui.compose.as_ref().map(Editor::text), Some(" Ship it "), "name kept");
        key(&mut app, KeyCode::Enter);
        assert!(matches!(answer(&mut app, &mut rx, Outcome::Ready(turn(false))), Command::Prepare { .. }));
        key(&mut app, KeyCode::Enter);
        answer(&mut app, &mut rx, Outcome::Renamed);
        assert!(app.ui.codex.is_none() && app.ui.compose.is_none());
        assert_eq!(app.notice(Instant::now()), Some("Renamed."));
    }

    #[test]
    fn remote_codex_cannot_act_on_a_local_thread_with_the_same_id() {
        let (mut app, rx) = codex_app(false);
        app.rows[0].key.device = Some("studio".into());
        app.ui.cur = Some(app.rows[0].key.clone());
        for k in ['R', 'r', 'i', 'x', 't'] {
            app.sessions_key(KeyCode::Char(k));
            assert!(rx.is_empty() && app.ui.codex.is_none());
        }
        assert!(app.codex_hint().is_none());
        assert!(!app.sessions_hints().iter().any(|(k, _)| matches!(*k, "R" | "r" | "x" | "i" | "t")));
    }

    #[test]
    fn a_codex_draft_cannot_switch_connections() {
        let (mut app, mut rx) = codex_app(true);
        key(&mut app, KeyCode::Char('r'));
        answer(&mut app, &mut rx, Outcome::Ready(turn(true)));
        app.paste("check docs");
        let (next, other) = codex::channel();
        app.observed.controls = Some(next);
        key(&mut app, KeyCode::Enter);
        assert!(rx.is_empty() && other.is_empty());
        assert!(app.sessions_hints().iter().any(|(k, _)| *k == "Ctrl+Y"));
        app.observed = codex::Snapshot::default();
        app.rebuild();
        assert_eq!(app.cur_row().unwrap().status, Status::Offline);
        assert_eq!(app.ui.compose.as_ref().map(Editor::text), Some("check docs"));
        key(&mut app, KeyCode::Esc);
        assert!(app.cur_row().is_none());
    }
}
