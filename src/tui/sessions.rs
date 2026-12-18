//! The Sessions page: the headline, then sessions grouped by what needs
//! you. With a session open it splits: a narrow list on the left (j/k
//! still move) and the session's panel on the right, or the panel alone
//! on narrow terminals.

use ratatui::buffer::Buffer;
use ratatui::layout::Rect;

use super::model::{headline, short_age, Band, Origin, Row, RowKey, Status};
use super::paint::{paint, window, Ink, Ln, SPIN, STARTING};
use super::{detail, hints, View, SPLIT_AT};

/// What a start that failed takes.
pub(crate) const START_FAILED: [(&str, &str); 3] = [("r", "Retry"), ("e", "Edit prompt"), ("x", "Dismiss")];

/// Width of the narrow list beside an open session.
const COMPACT: u16 = 34;

pub(crate) fn panel_start() -> u16 {
    COMPACT + 3
}

pub(crate) fn panel_width(width: u16) -> u16 {
    if width >= SPLIT_AT {
        width - COMPACT - 4
    } else {
        width
    }
}

/// Paints the page; returns the session key of each list line on screen,
/// from the body's top (empty when the panel fills the screen).
pub(crate) fn render(buf: &mut Buffer, area: Rect, v: &View, ink: &Ink) -> Vec<Option<RowKey>> {
    let open = v.open && v.cur.is_some_and(|k| v.rows.iter().any(|r| r.key == *k));
    let row = v.cur.and_then(|k| v.rows.iter().find(|r| r.key == *k));
    let lines = match (open, row) {
        (true, Some(row)) if area.width >= SPLIT_AT => {
            let list = Rect { x: area.x + 1, width: COMPACT, ..area };
            let lines = window(compact(v, ink), usize::from(area.height));
            paint(buf, list, &lines);
            let divider: Vec<Ln> = (0..area.height).map(|_| Ln::text(0, "│", ink.dim)).collect();
            paint(buf, Rect { x: area.x + COMPACT + 2, width: 1, ..area }, &divider);
            let panel = Rect { x: area.x + panel_start(), width: panel_width(area.width), ..area };
            detail::render(buf, panel, row, &v.detail, v.spin, ink);
            lines
        }
        (true, Some(row)) => {
            detail::render(buf, area, row, &v.detail, v.spin, ink);
            return Vec::new();
        }
        _ => {
            let lines = window(full(v, ink, area.width), usize::from(area.height));
            paint(buf, area, &lines);
            lines
        }
    };
    lines.into_iter().take(usize::from(area.height)).map(|l| l.key).collect()
}

/// The session under terminal cell (`x`, `y`), given the keys `draw`
/// returned. The list starts under the two header lines; beside an open
/// session only the narrow list's columns count, never its gutter, the
/// divider or the panel.
pub(crate) fn hit(keys: &[Option<RowKey>], open: bool, width: u16, x: u16, y: u16) -> Option<&RowKey> {
    if x >= width || (open && (width < SPLIT_AT || x == 0 || x > COMPACT)) {
        return None;
    }
    keys.get(usize::from(y.checked_sub(2)?))?.as_ref()
}

/// Is column `x` over the open session's panel (not the list beside it)?
pub(crate) fn over_panel(width: u16, x: u16) -> bool {
    width < SPLIT_AT || x >= panel_start()
}

fn glyph(r: &Row, spin: usize, ink: &Ink) -> (&'static str, ratatui::style::Style) {
    match r.status {
        Status::Asking => ("●", ink.attention),
        Status::Permission | Status::Request => ("◆", ink.attention),
        Status::Failed | Status::NotStarted => ("▲", ink.attention),
        Status::Working => (SPIN[spin % SPIN.len()], ink.text),
        Status::Starting => (STARTING[spin / 2 % STARTING.len()], ink.dim),
        Status::Gone | Status::Offline => ("◌", ink.dim),
        Status::Idle | Status::Dormant => ("○", ink.dim),
    }
}

/// Needs-you rows in bold, finished ones dim.
fn title_style(r: &Row, ink: &Ink) -> ratatui::style::Style {
    match r.status {
        Status::Offline | Status::Gone | Status::Starting => ink.dim,
        s if s.band() == Band::Need => ink.bold,
        _ => ink.text,
    }
}

/// ⇄ synced, ⊡ private, ⚑ notify when it finishes.
pub(crate) fn marks(r: &Row) -> String {
    let m: Vec<&str> =
        [r.synced.then_some("⇄"), r.private.then_some("⊡"), r.notify.then_some("⚑")].into_iter().flatten().collect();
    m.join(" ")
}

fn time(r: &Row, short: bool) -> String {
    match r.status {
        Status::Offline if short => "Off".into(),
        Status::Offline | Status::Gone => r.status.word().into(),
        _ => short_age(r.since),
    }
}

fn full(v: &View, ink: &Ink, w: u16) -> Vec<Ln> {
    let mut lines = vec![Ln::new()];
    if v.find.is_none() && v.filter.is_none() {
        let (head, sub) = headline(v.rows);
        lines.push(Ln::text(3, head, ink.bold));
        let sub = match v.codex_online {
            Some(false) if v.rows.is_empty() => "Codex offline. Check the app server and [codex].socket.".into(),
            Some(true) if v.rows.is_empty() => "Waiting for a Claude session or loaded Codex thread.".into(),
            Some(_) => {
                let claude = v.rows.iter().filter(|r| r.key.origin == Origin::Claude).count();
                let codex = v.rows.iter().filter(|r| r.key.origin == Origin::Codex).count();
                format!("{sub}   {claude} Claude · {codex} Codex")
            }
            None => sub,
        };
        lines.push(Ln::text(3, sub, ink.dim));
        lines.push(Ln::new());
    }
    if v.find.is_some() || v.filter.is_some() {
        let shown: usize = v.groups.iter().map(|g| g.rows.len()).sum();
        let agent = v.filter.map_or("All agents", Origin::label);
        let query = v.find.map_or(String::new(), |q| format!(" · “{q}”"));
        lines.push(Ln::text(3, format!("{agent}{query} · {shown} of {} shown · ! Clear", v.rows.len()), ink.dim));
        lines.push(Ln::new());
    }
    let proj_x = w.saturating_sub(if w < 100 { 34 } else { 42 });
    let dev_x = w.saturating_sub(if w < 100 { 16 } else { 18 });
    for (i, group) in v.groups.iter().enumerate() {
        if i > 0 {
            lines.push(Ln::new());
        }
        lines.push(Ln::text(3, &group.title, ink.dim));
        for &index in &group.rows {
            let r = &v.rows[index];
            let sel = v.cur == Some(&r.key);
            let mut l = Ln::new().with_key(&r.key);
            let (g, gs) = glyph(r, v.spin, ink);
            l.put(3, g, gs);
            let title_style = title_style(r, ink);
            let start = agent_label(&mut l, 6, r, v, ink);
            l.fit(start, &r.title, proj_x.saturating_sub(start + 2), title_style);
            let x = l.fit(proj_x, &r.project, 16, ink.dim);
            let m = marks(r);
            if !m.is_empty() {
                l.put(x + 1, m, ink.dim);
            }
            if let Some(d) = &r.key.device {
                l.fit(dev_x, d, 10, ink.dim);
            }
            l.rput(w - 1, time(r, false), ink.dim);
            let mut group = vec![l];
            if sel && r.status.band() == Band::Need {
                group.extend(answer_lines(r, v, ink, w).into_iter().map(|l| l.with_key(&r.key)));
            }
            style_group(&mut group, v, r, ink);
            lines.extend(group);
        }
    }
    lines
}

/// Under the cursor, a session that needs you shows how to answer it:
/// the options (1–9 pick), or what to do when there are none.
fn answer_lines(r: &Row, v: &View, ink: &Ink, w: u16) -> Vec<Ln> {
    if let Some(sending) = v.detail.sending {
        return vec![Ln::text(6, sending, ink.dim)];
    }
    if r.preview || r.key.origin == Origin::Codex {
        let line = if v.detail.codex_hint.is_some() && !r.preview {
            r.status.word().to_string()
        } else {
            format!("{} · Review in {} (read-only here)", r.status.word(), r.key.origin.app())
        };
        return vec![Ln::text(6, line, ink.dim)];
    }
    match &r.ask {
        Some(ask) => {
            let mut out = Vec::new();
            if let Some(cmd) = &ask.command {
                let mut l = Ln::new();
                l.fit(6, &format!("$ {cmd}"), w.saturating_sub(8), ink.dim);
                out.push(l);
            }
            let mut l = Ln::new();
            let mut x = 6;
            for (i, o) in ask.options.iter().enumerate() {
                x = l.put(x, (i + 1).to_string(), ink.attention.add_modifier(ratatui::style::Modifier::BOLD));
                x = l.put(x + 1, o.as_str(), ink.text) + 3;
            }
            out.push(l);
            out
        }
        None => {
            let what = match (r.status, &r.why) {
                (Status::Failed, Some(why)) => why.clone(),
                (Status::Failed, None) => "It stopped with an error.".into(),
                (_, Some(why)) => why.clone(),
                (_, None) => "Waiting for you.".into(),
            };
            let mut text = Ln::new();
            text.fit(6, &what, w.saturating_sub(8), ink.dim);
            let mut keys = Ln::new();
            let h: Vec<(&str, String)> = match (r.status, r.is_local()) {
                (Status::Request, _) => vec![("y", "Allow".into()), ("↵", "Review".into()), ("n", "Refuse".into())],
                (Status::NotStarted, _) => START_FAILED.iter().map(|(k, v)| (*k, v.to_string())).collect(),
                (Status::Failed, _) => vec![("i", "Reply".into()), ("↵", "Open".into())],
                (_, true) => vec![("t", "Answer in its terminal".into())],
                (_, false) => vec![("↵", "Open".into())],
            };
            hints(&mut keys, 6, &h, ink);
            vec![text, keys]
        }
    }
}

/// The cursor bar and selection or flash background over a row's lines.
fn style_group(group: &mut [Ln], v: &View, r: &Row, ink: &Ink) {
    let sel = v.cur == Some(&r.key);
    let flash = v.flash.filter(|(k, _)| **k == r.key).map(|(_, faint)| faint);
    if sel {
        group[0].select(ink, None);
    }
    let bg = match flash {
        Some(_) if v.theme.flash.is_some() => v.theme.flash,
        _ if sel => v.theme.selection,
        _ => None,
    };
    for l in group.iter_mut() {
        l.bg = bg;
    }
    // Without a flash colour, the arriving row's title lights up instead.
    if flash == Some(false) && v.theme.flash.is_none() {
        group[0].put(1, "▌", ink.attention);
    }
}

fn agent_label(line: &mut Ln, x: u16, row: &Row, v: &View, ink: &Ink) -> u16 {
    if v.codex_online.is_none() || row.key.origin == Origin::Request {
        return x;
    }
    line.put(x, row.key.origin.label(), ink.dim);
    x + 8
}

fn compact(v: &View, ink: &Ink) -> Vec<Ln> {
    let w = COMPACT;
    let mut lines = Vec::new();
    for (i, group) in v.groups.iter().enumerate() {
        if i > 0 {
            lines.push(Ln::new());
        }
        lines.push(Ln::text(2, &group.title, ink.dim));
        for &index in &group.rows {
            let r = &v.rows[index];
            let mut l = Ln::new().with_key(&r.key);
            let (g, gs) = glyph(r, v.spin, ink);
            l.put(2, g, gs);
            let dev_w = r.key.device.as_ref().map_or(0, |d| super::paint::width(d).min(7) + 1);
            let style = title_style(r, ink);
            let start = agent_label(&mut l, 5, r, v, ink);
            let m = marks(r);
            let title = if v.grouping == crate::config::Grouping::Project && r.status.band() != Band::Need {
                &r.title
            } else {
                &r.project
            };
            let room = w.saturating_sub(start + 6 + dev_w);
            let x = l.fit(start, title, room.saturating_sub(super::paint::width(&m) + 1).max(2), style);
            if !m.is_empty() {
                l.fit(x + 1, &m, (start + room).saturating_sub(x + 1), ink.dim);
            }
            if let Some(d) = &r.key.device {
                l.fit(w - 5 - dev_w, d, dev_w - 1, ink.dim);
            }
            l.rput(w, time(r, true), ink.dim);
            let mut group = [l];
            style_group(&mut group, v, r, ink);
            let [l] = group;
            lines.push(l);
        }
    }
    lines
}

#[cfg(test)]
mod tests {
    use super::super::model::{arrange, Group};
    use super::super::{draw, Body, DetailView, Footer, Page};
    use super::*;
    use ratatui::backend::TestBackend;
    use ratatui::Terminal;
    use std::cell::Cell;

    fn key(id: &str) -> RowKey {
        RowKey { origin: Origin::Claude, device: None, id: id.into() }
    }

    fn row(id: &str, since: u64) -> Row {
        Row {
            key: key(id),
            title: format!("t-{id}"),
            project: id.into(),
            path: format!("/w/{id}"),
            model: None,
            branch: None,
            cost: 0.0,
            status: Status::Idle,
            since,
            why: None,
            ask: None,
            private: false,
            notify: false,
            synced: false,
            can_send: true,
            tail: Vec::new(),
            preview: false,
        }
    }

    /// Draws the page at `w`×`h`; returns the keys and each screen line.
    fn shot(
        rows: &[Row],
        groups: &[Group],
        cur: Option<&RowKey>,
        open: bool,
        w: u16,
        h: u16,
    ) -> (Vec<Option<RowKey>>, Vec<String>) {
        shot_with(rows, groups, cur, open, w, h, None)
    }

    fn shot_with(
        rows: &[Row],
        groups: &[Group],
        cur: Option<&RowKey>,
        open: bool,
        w: u16,
        h: u16,
        notice: Option<&str>,
    ) -> (Vec<Option<RowKey>>, Vec<String>) {
        let theme = super::super::theme::Theme::catalog(None).remove(0);
        let scroll = Cell::new(0);
        let v = View {
            theme: &theme,
            page: Page::Sessions,
            me: "mac",
            others_online: None,
            rows,
            groups,
            grouping: crate::config::Grouping::Priority,
            filter: None,
            codex_online: None,
            cur,
            open,
            find: None,
            flash: None,
            spin: 0,
            detail: DetailView {
                transcript: None,
                scroll: &scroll,
                screen: None,
                compose: None,
                sending: None,
                can_compose: false,
                codex_hint: None,
            },
            body: Body::Sessions,
            footer: Footer::Hints(vec![("q", "Quit".into())]),
            dialog: None,
            notice,
        };
        let mut term = Terminal::new(TestBackend::new(w, h)).unwrap();
        let mut keys = Vec::new();
        term.draw(|f| keys = draw(f, &v)).unwrap();
        let buf = term.backend().buffer();
        let lines = (0..h).map(|y| (0..w).map(|x| buf[(x, y)].symbol()).collect()).collect();
        (keys, lines)
    }

    #[test]
    fn hit_maps_cells_to_list_lines_and_skips_header_gutter_and_panel() {
        let keys = vec![None, Some(key("a")), Some(key("b"))];
        assert_eq!(hit(&keys, false, 80, 5, 3), Some(&key("a")));
        assert_eq!(hit(&keys, false, 80, 0, 4), Some(&key("b")));
        assert_eq!(hit(&keys, false, 80, 5, 2), None, "a group title");
        assert_eq!(hit(&keys, false, 80, 5, 1), None, "the header");
        assert_eq!(hit(&keys, false, 80, 5, 5), None, "below the list");
        assert_eq!(hit(&keys, false, 80, 80, 3), None, "off the screen");
        assert_eq!(hit(&keys, true, 120, 1, 3), Some(&key("a")));
        assert_eq!(hit(&keys, true, 120, COMPACT, 4), Some(&key("b")));
        for x in [0, COMPACT + 1, COMPACT + 2, COMPACT + 3, 100] {
            assert_eq!(hit(&keys, true, 120, x, 3), None, "column {x} is not the list");
        }
        assert_eq!(hit(&keys, true, 80, 5, 3), None, "the panel fills a narrow screen");
    }

    #[test]
    fn draw_returns_the_keys_of_the_lines_on_screen() {
        let rows: Vec<Row> = (0..30).map(|i| row(&format!("s{i:02}"), i)).collect();
        let groups = arrange(&rows, crate::config::Grouping::Priority, None, None);
        let cur = key("s27");
        for (open, w) in [(false, 80), (true, 120)] {
            let (keys, lines) = shot(&rows, &groups, Some(&cur), open, w, 14);
            assert_eq!(keys.len(), 10, "the whole body, scrolled to the cursor");
            assert!(keys.contains(&Some(cur.clone())));
            for (i, k) in keys.iter().enumerate() {
                if let Some(k) = k {
                    let at = &lines[i + 2];
                    assert!(at.contains(&k.id), "line {i} shows {} (open: {open}): {at}", k.id);
                    let x = if open { 2 } else { 6 };
                    assert_eq!(hit(&keys, open, w, x, i as u16 + 2), Some(k));
                }
            }
        }
        assert!(shot(&rows, &groups, Some(&cur), true, 80, 14).0.is_empty(), "panel alone");
        assert!(shot(&rows, &groups, Some(&cur), false, 80, 3).0.is_empty(), "too small");
    }

    #[test]
    fn a_claude_preview_that_asks_offers_no_controls() {
        let mut r = row("p1", 5);
        r.key.device = Some("studio".into());
        (r.status, r.why, r.preview, r.can_send) = (Status::Asking, Some("Waiting".into()), true, false);
        let rows = [r.clone()];
        let groups = arrange(&rows, crate::config::Grouping::Priority, None, None);
        let text = shot(&rows, &groups, Some(&r.key), false, 100, 12).1.join("\n");
        assert!(text.contains("Asking · Review in Claude Code (read-only here)"), "{text}");
        assert!(!text.contains("Open") && !text.contains("terminal") && !text.contains("Reply"), "{text}");
    }

    #[test]
    fn notice_sits_right_aligned_above_the_footer_without_overlap() {
        let rows: Vec<Row> = (0..30).map(|i| row(&format!("s{i:02}"), i)).collect();
        let groups = arrange(&rows, crate::config::Grouping::Priority, None, None);
        let text = "tmux mouse off · Enable: tmux set mouse on";
        let plain = shot(&rows, &groups, None, false, 80, 14).1;
        let (keys, lines) = shot_with(&rows, &groups, None, false, 80, 14, Some(text));
        assert_eq!(keys.len(), 10, "the body keeps its room");
        assert_eq!(lines[..12], plain[..12], "header and body untouched");
        assert_eq!(lines[13], plain[13], "footer hints untouched");
        assert!(plain[12].trim().is_empty());
        assert!(lines[12].ends_with(&format!("{text} ")), "{}", lines[12]);
        let narrow = shot_with(&rows, &groups, None, false, 40, 14, Some(text)).1;
        assert!(narrow[12].trim().is_empty(), "too narrow: omitted");
    }
}
