//! One session's panel: what it is and where, what it is asking (with
//! numbered answers), its recent transcript, and a prompt line at the
//! bottom.

use ratatui::buffer::Buffer;
use ratatui::layout::Rect;
use ratatui::style::Modifier;

use std::cell::Cell;

use super::model::{short_age, Band, Origin, Row, Said, Status};
use super::paint::{paint, para, wrap, Ink, Ln, SPIN, STARTING};
use super::sessions::{marks, START_FAILED};
use super::DetailView;

pub(crate) fn render(buf: &mut Buffer, area: Rect, r: &Row, d: &DetailView, spin: usize, ink: &Ink) {
    let x = 2;
    let tw = area.width.saturating_sub(4);
    let mut top: Vec<Ln> = para(&r.title, x, tw, ink.bold);

    let mut meta = Ln::new();
    let mut mx = meta.put(x, r.key.origin.label(), ink.dim);
    mx = meta.fit(mx + 2, &r.project, 16, ink.dim);
    let m = marks(r);
    if !m.is_empty() {
        mx = meta.put(mx + 1, m, ink.dim);
    }
    let place = match &r.key.device {
        Some(dev) => format!("On {dev}"),
        None => "This device".into(),
    };
    mx = meta.put(mx + 2, place, ink.dim);
    let status = match r.status {
        Status::Offline | Status::Gone => r.status.word().to_string(),
        Status::Idle if (r.preview || r.key.origin == Origin::Codex) && r.why.is_some() => "Interrupted".into(),
        s => format!("{}, {}", s.word(), short_age(r.since)),
    };
    let status_x =
        meta.rput(area.width - 2, status, if r.status.band() == Band::Need { ink.attention } else { ink.dim });
    let mut where_ = match &r.model {
        Some(model) => format!("{model}  {}", r.path),
        None => r.path.clone(),
    };
    if let Some(b) = &r.branch {
        where_.push_str(&format!("  {b}"));
    }
    if r.cost >= 0.01 {
        where_.push_str(&format!("  ${:.2}", r.cost));
    }
    meta.fit(mx + 2, &where_, status_x.saturating_sub(mx + 4), ink.dim);
    top.push(meta);
    if r.private {
        top.push(Ln::text(x, "Private. Your other devices can't see this session.", ink.dim));
    }
    top.push(Ln::new());

    if r.status.band() == Band::Need {
        top.extend(ask_card(r, d, ink, x, tw));
        top.push(Ln::new());
    }

    let dynamic;
    let body = match d.screen {
        Some(lines) => {
            let mut b = vec![
                Ln::text(x, "Its screen, captured just now. Esc goes back to the transcript.", ink.dim),
                Ln::new(),
            ];
            b.extend(lines.iter().map(|l| {
                let mut ln = Ln::new();
                ln.fit(x, l, tw, ink.text);
                ln
            }));
            dynamic = b;
            &dynamic[..]
        }
        None if r.status == Status::Starting => {
            let mut l = Ln::text(x, STARTING[spin / 2 % STARTING.len()], ink.dim);
            l.fit(x + 2, r.why.as_deref().unwrap_or("Starting"), tw.saturating_sub(2), ink.dim);
            let mut lines = d.transcript.unwrap_or_default().to_vec();
            lines.extend([Ln::new(), l]);
            dynamic = lines;
            &dynamic
        }
        None => match d.transcript {
            Some(lines) => lines,
            None => {
                let mut l = Ln::text(x, SPIN[spin % SPIN.len()], ink.accent);
                l.put(x + 2, "Reading the transcript", ink.dim);
                dynamic = vec![l];
                &dynamic
            }
        },
    };

    let mut composer = vec![Ln::text(x, "─".repeat(usize::from(tw)), ink.dim)];
    match d.compose {
        // A peer's preview is never replied to from here, whatever this
        // device offers for the same id.
        _ if r.preview => {
            let dev = r.key.device.as_deref().unwrap_or("Its device");
            let text = if r.status == Status::Offline {
                format!("{dev} is offline · Last preview it shared")
            } else {
                format!("Read-only preview from {dev} · Continue in {} there", r.key.origin.app())
            };
            composer.extend(wrap(&text, tw).into_iter().map(|t| Ln::text(x, t, ink.dim)));
        }
        // A supported local Codex session gets the coordinator's hint,
        // wrapped so a narrow panel keeps it whole, above the same editor.
        compose if r.key.origin == Origin::Codex => {
            let hint = d.codex_hint.filter(|_| r.is_local());
            let text = match hint {
                Some(hint) => hint.to_string(),
                None if r.status == Status::Offline => "Disconnected · Last known conversation".into(),
                None => "Read-only · Continue in Codex".into(),
            };
            composer.extend(wrap(&text, tw).into_iter().map(|t| Ln::text(x, t, ink.dim)));
            if let (Some(_), Some(editor)) = (hint, compose) {
                composer.extend(editor.lines(x, tw, 1, (usize::from(area.height) / 3).max(3), ink));
            }
        }
        // Grows with the prompt up to a third of the panel, then scrolls.
        Some(editor) => composer.extend(editor.lines(x, tw, 1, (usize::from(area.height) / 3).max(3), ink)),
        None => {
            let mut c = Ln::new();
            let hint = match (r.status, d.can_compose, r.can_send) {
                (Status::Offline, ..) => format!("{} is offline", r.key.device.as_deref().unwrap_or("Its device")),
                (Status::Starting | Status::NotStarted, ..) => "It takes prompts once it has started".into(),
                (_, false, _) => "Connect a device (c in Settings) to send prompts from here".into(),
                (_, true, false) => "This session has no terminal or mod to send a prompt through".into(),
                _ => "Send a prompt to this session".into(),
            };
            c.put(x, format!("› {hint}"), ink.dim);
            composer.push(c);
        }
    }

    let height = usize::from(area.height);
    let room = height.saturating_sub(top.len() + composer.len());
    let mut lines = top;
    lines.truncate(height.saturating_sub(composer.len()));
    lines.extend(scrolled(body, room, d.scroll, ink, x));
    while lines.len() + composer.len() < height {
        lines.push(Ln::new());
    }
    lines.extend(composer);
    paint(buf, area, &lines);
}

/// The `room` lines of `body` that end `scroll` lines above its newest,
/// with a note where more lies above or below. Clamps `scroll`, so
/// scrolling back down never has slack to take up first.
fn scrolled(body: &[Ln], room: usize, scroll: &Cell<usize>, ink: &Ink, x: u16) -> Vec<Ln> {
    let n = body.len();
    if n <= room || room < 3 {
        scroll.set(0);
        return body[n.saturating_sub(room)..].to_vec();
    }
    let s = scroll.get().min(n - room + 1);
    scroll.set(s);
    let end = n - s;
    let mut start = end - (room - usize::from(s > 0));
    let mut out = Vec::with_capacity(room);
    if start > 0 {
        start += 1;
        out.push(Ln::text(x, "↑ Earlier messages", ink.dim));
    }
    out.extend_from_slice(&body[start..end]);
    if s > 0 {
        let unit = if s == 1 { "line" } else { "lines" };
        out.push(Ln::text(x, format!("↓ {s} {unit} below"), ink.dim));
    }
    out
}

fn ask_card(r: &Row, d: &DetailView, ink: &Ink, x: u16, tw: u16) -> Vec<Ln> {
    let bar = |mut l: Ln| {
        l.put(x, "┃", ink.attention);
        l
    };
    let inner = tw.saturating_sub(3);
    let mut out = Vec::new();
    let question = match (&r.ask, r.status) {
        (Some(a), _) => a.text.clone(),
        (None, Status::NotStarted) => r.why.clone().unwrap_or_else(|| "It didn't start.".into()),
        (None, Status::Failed) => {
            format!("It stopped with an error. {}", r.why.clone().unwrap_or_default()).trim().to_string()
        }
        (None, _) => r.why.clone().unwrap_or_else(|| "It is waiting for you.".into()),
    };
    out.extend(wrap(&question, inner).into_iter().map(|t| bar(Ln::text(x + 2, t, ink.text))));
    if let Some(cmd) = r.ask.as_ref().and_then(|a| a.command.as_ref()) {
        out.extend(wrap(&format!("$ {cmd}"), inner).into_iter().map(|t| bar(Ln::text(x + 2, t, ink.dim))));
    }
    if r.preview || r.key.origin == Origin::Codex {
        return out;
    }
    out.push(bar(Ln::new()));
    match (&r.ask, d.sending) {
        (_, Some(s)) => out.push(bar(Ln::text(x + 2, s, ink.dim))),
        (Some(a), None) => {
            for (i, o) in a.options.iter().enumerate() {
                let mut l = Ln::new();
                l.put(x + 2, (i + 1).to_string(), ink.attention.add_modifier(Modifier::BOLD));
                l.fit(x + 5, o, inner.saturating_sub(3), ink.text);
                out.push(bar(l));
            }
        }
        (None, None) => {
            let how = match (r.status, r.is_local()) {
                (Status::NotStarted, _) => {
                    let mut l = Ln::new();
                    super::hints(&mut l, x + 2, &START_FAILED.map(|(k, v)| (k, v.to_string())), ink);
                    out.push(bar(l));
                    return out;
                }
                (Status::Failed, _) => "Press i to tell it what to do next.".to_string(),
                (_, true) => "Answer it in its terminal: press t.".to_string(),
                (_, false) => {
                    format!("Answer it in its terminal on {}.", r.key.device.as_deref().unwrap_or("its device"))
                }
            };
            out.push(bar(Ln::text(x + 2, how, ink.dim)));
        }
    }
    out
}

/// Runs of tool calls longer than this fold their start into one line.
const TOOL_RUN: usize = 4;

/// The conversation: › what you typed, ● the reply, · progress, ▸ tool
/// calls, with a blank line wherever the speaker changes.
/// The transcript, and for each message the lines from its start (a run
/// of tools shares its run's) to the end, before older lines are omitted.
pub(crate) fn transcript_tails(said: &[Said], ink: &Ink, width: u16, expanded: bool) -> (Vec<Ln>, Vec<usize>) {
    let x = 2;
    let tw = width.saturating_sub(4);
    if said.is_empty() {
        return (vec![Ln::text(x, "No transcript yet.", ink.dim)], Vec::new());
    }
    let cols = tw.saturating_sub(2);
    let mut out: Vec<Ln> = Vec::new();
    let mut starts = Vec::with_capacity(said.len());
    let mut i = 0;
    while i < said.len() {
        let start = out.len();
        if i > 0 {
            out.push(Ln::new());
        }
        match &said[i] {
            Said::You(t) => {
                let mut body = super::markdown::render(t, x + 2, cols, ink.bold, ink);
                if let Some(first) = body.first_mut() {
                    first.put(x, "›", ink.accent);
                }
                out.extend(body);
                i += 1;
            }
            Said::Failure(t) => {
                let mut l = Ln::new();
                l.fit(x, &format!("▲ {t}"), tw, ink.attention);
                out.push(l);
                i += 1;
            }
            Said::Assistant(t) | Said::Progress(t) => {
                let (mark, style, bullet) = if matches!(said[i], Said::Progress(_)) {
                    ("·", ink.dim, ink.dim)
                } else {
                    ("●", ink.text, ink.accent)
                };
                let mut body = super::markdown::render(t, x + 2, cols, style, ink);
                if let Some(first) = body.first_mut() {
                    first.put(x, mark, bullet);
                }
                out.extend(body);
                i += 1;
            }
            Said::Tool(_) => {
                let run: Vec<&str> = said[i..]
                    .iter()
                    .map_while(|s| if let Said::Tool(t) = s { Some(t.as_str()) } else { None })
                    .collect();
                i += run.len();
                let shown = if !expanded && run.len() > TOOL_RUN { TOOL_RUN - 1 } else { run.len() };
                let (folded, kept) = run.split_at(run.len() - shown);
                if !folded.is_empty() {
                    let mut l = Ln::new();
                    l.fit(x + 2, &format!("⋯ {} earlier: {}", folded.len(), tally(folded)), cols, ink.dim);
                    out.push(l);
                }
                out.extend(kept.iter().map(|t| tool(t, ink, x + 2, cols)));
            }
        }
        starts.resize(i, start);
    }
    for start in &mut starts {
        *start = out.len() - *start;
    }
    // Bound the retained layout even for text with thousands of short lines.
    const MAX_LINES: usize = 2048;
    if out.len() > MAX_LINES {
        out.drain(..out.len() - MAX_LINES);
        out[0] = Ln::text(x, "Earlier lines omitted", ink.dim);
        out.shrink_to_fit();
    }
    (out, starts)
}

/// `▸ Bash  cargo test`: the tool's name in text, what it ran dim. A
/// failure reads in amber.
fn tool(t: &str, ink: &Ink, x: u16, cols: u16) -> Ln {
    let mut l = Ln::new();
    if t.starts_with("Failed") || t == "Turn failed" {
        l.fit(x, &format!("▲ {t}"), cols, ink.attention);
        return l;
    }
    let (name, rest) = t.split_once(' ').unwrap_or((t, ""));
    let e = l.put(x, "▸", ink.dim);
    let e = l.fit(e + 1, name, cols.saturating_sub(2), ink.text);
    l.fit(e + 2, rest, cols.saturating_sub(e + 2 - x), ink.dim);
    l
}

/// `Bash ×5, Read ×2`, most used first.
fn tally(tools: &[&str]) -> String {
    let mut counts: Vec<(&str, usize)> = Vec::new();
    for t in tools {
        let name = t.split(' ').next().unwrap_or(t);
        match counts.iter_mut().find(|(n, _)| *n == name) {
            Some((_, c)) => *c += 1,
            None => counts.push((name, 1)),
        }
    }
    counts.sort_by_key(|c| std::cmp::Reverse(c.1));
    counts.iter().map(|(n, c)| if *c > 1 { format!("{n} ×{c}") } else { n.to_string() }).collect::<Vec<_>>().join(", ")
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::tui::theme::Theme;

    fn panel(r: &Row) -> String {
        panel_with(r, 70, None, None)
    }

    fn panel_with(
        r: &Row,
        width: u16,
        codex_hint: Option<&'static str>,
        compose: Option<&crate::tui::editor::Editor>,
    ) -> String {
        let theme = &Theme::catalog(None)[0];
        let area = Rect::new(0, 0, width, 16);
        let mut buf = Buffer::empty(area);
        let scroll = Cell::new(0);
        let (lines, _) = transcript_tails(&r.tail, &Ink::new(theme), area.width, false);
        let d = DetailView {
            transcript: Some(&lines),
            scroll: &scroll,
            screen: None,
            compose,
            sending: None,
            can_compose: true,
            codex_hint,
        };
        render(&mut buf, area, r, &d, 0, &Ink::new(theme));
        (0..area.height)
            .map(|y| (0..area.width).map(|x| buf[(x, y)].symbol()).collect::<String>().trim_end().to_string())
            .collect::<Vec<_>>()
            .join("\n")
    }

    #[test]
    fn a_start_shows_its_prompt_and_how_far_it_got_then_what_to_do_if_it_failed() {
        use crate::tui::model::{start_row, RowKey};
        let spec = crate::sync::protocol::StartSpec {
            session: "s1".into(),
            dir: "~/code/app".into(),
            prompt: "fix the flaky test".into(),
        };
        let key = RowKey { origin: crate::tui::model::Origin::Claude, device: Some("pi".into()), id: "s1".into() };
        let s =
            panel(&start_row(key.clone(), &spec, Status::Starting, "Sent to pi, waiting for it to answer.".into(), 3));
        assert!(
            s.contains("Starting, now")
                && s.contains("› fix the flaky test")
                && s.contains("Sent to pi, waiting for it to answer.")
                && s.contains("It takes prompts once it has started"),
            "{s}"
        );
        let s = panel(&start_row(key, &spec, Status::NotStarted, "pi didn't start it: no such folder".into(), 3));
        assert!(s.contains("Didn't start") && s.contains("no such folder") && s.contains("r Retry"), "{s}");
    }

    #[test]
    fn scrolling_shows_where_more_lies_and_stops_at_the_ends() {
        let ink = Ink::new(&Theme::catalog(None)[0]);
        let body = || (0..20).map(|i| Ln::text(0, i.to_string(), ink.text)).collect::<Vec<_>>();
        let shown = |s: usize| {
            let scroll = Cell::new(s);
            let lines: Vec<String> = scrolled(&body(), 6, &scroll, &ink, 0).iter().map(Ln::plain).collect();
            (lines, scroll.get())
        };
        assert_eq!(
            shown(0),
            (vec!["↑ Earlier messages".into(), "15".into(), "16".into(), "17".into(), "18".into(), "19".into()], 0)
        );
        assert_eq!(shown(1).0.last().unwrap(), "↓ 1 line below");
        let (mid, _) = shown(4);
        assert_eq!(
            (mid.first().unwrap().as_str(), mid[4].as_str(), mid.last().unwrap().as_str()),
            ("↑ Earlier messages", "15", "↓ 4 lines below")
        );
        let (top, s) = shown(usize::MAX);
        assert_eq!(
            (top[0].as_str(), top.len(), s),
            ("0", 6, 15),
            "the top shows the first line, and the scroll is clamped"
        );
    }

    #[test]
    fn a_codex_composer_shows_its_hint_over_the_editor_and_stays_read_only_without_one() {
        use crate::tui::model::{start_row, RowKey};
        let spec = crate::sync::protocol::StartSpec { session: "c1".into(), dir: "~/app".into(), prompt: "hi".into() };
        let key = RowKey { origin: Origin::Codex, device: None, id: "c1".into() };
        let mut r = start_row(key, &spec, Status::Idle, String::new(), 3);
        r.why = None;
        let editor = crate::tui::editor::Editor::with_text("keep going", 1000);
        let hint = "Steering the running turn · x Interrupt";
        let s = panel_with(&r, 70, Some(hint), Some(&editor));
        assert!(s.contains(hint) && s.contains("keep going") && !s.contains("Read-only"), "{s}");
        let s = panel_with(&r, 70, None, Some(&editor));
        assert!(s.contains("Read-only · Continue in Codex") && !s.contains("keep going"), "{s}");
        let s = panel_with(&r, 24, Some(hint), None);
        assert!(s.contains("Steering") && s.contains("x Interrupt"), "a narrow panel wraps the hint: {s}");
    }

    #[test]
    fn a_peers_preview_reads_only_even_with_a_hint_for_its_id_here() {
        use crate::tui::model::{start_row, RowKey};
        let spec = crate::sync::protocol::StartSpec { session: "c1".into(), dir: String::new(), prompt: "hi".into() };
        for (origin, app) in [(Origin::Codex, "Codex"), (Origin::Claude, "Claude Code")] {
            let key = RowKey { origin, device: Some("studio".into()), id: "c1".into() };
            let mut r = start_row(key, &spec, Status::Idle, String::new(), 3);
            (r.why, r.preview) = (None, true);
            let editor = crate::tui::editor::Editor::with_text("keep going", 1000);
            let s = panel_with(&r, 80, Some("Steering the running turn"), Some(&editor));
            assert!(s.contains("On studio") && s.contains("› hi"), "{s}");
            assert!(s.contains(&format!("Read-only preview from studio · Continue in {app} there")), "{s}");
            assert!(!s.contains("Steering") && !s.contains("keep going") && !s.contains("Send a prompt"), "{s}");
            assert_eq!(s.matches("Read-only").count(), 1, "said once: {s}");
            (r.status, r.why) = (Status::Asking, Some(format!("Waiting for input in {app}.")));
            let s = panel_with(&r, 80, None, None);
            assert!(s.contains("Waiting for input") && !s.contains("Answer it") && !s.contains("press t"), "{s}");
            r.status = Status::Offline;
            let s = panel_with(&r, 80, None, None);
            assert!(s.contains("studio is offline · Last preview it shared"), "{s}");
        }
    }
}
