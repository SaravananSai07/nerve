//! A drag stays in its starting pane. Keep coordinates, never a copy of
//! the screen. A refresh updates both the highlight and what `c` copies.

use ratatui::{buffer::Buffer, layout::Rect, style::Modifier};
use unicode_width::UnicodeWidthStr;

use crate::tui::{model::RowKey, sessions::over_panel};

pub(super) struct Selection {
    pub(super) pressed: Option<RowKey>,
    pane: Rect,
    // (row, column) pairs sort in reading order even for backwards drags.
    from: (u16, u16),
    to: (u16, u16),
}

impl Selection {
    pub(super) fn new(area: Rect, column: u16, row: u16, open: bool, pressed: Option<RowKey>) -> Option<Self> {
        if !area.contains((column, row).into()) {
            return None;
        }
        let mut pane = area;
        if open && !over_panel(area.width, 0) {
            let left = area.x + crate::tui::sessions::panel_start();
            if column >= left {
                pane.width = area.right() - left;
                pane.x = left;
            } else if column == left - 1 {
                return None;
            } else {
                pane.width = left - 1 - area.x;
            }
        }
        let from = (row, column);
        Some(Self { pressed, pane, from, to: from })
    }

    pub(super) fn to(&mut self, column: u16, row: u16) {
        self.to = (row.clamp(self.pane.y, self.pane.bottom() - 1), column.clamp(self.pane.x, self.pane.right() - 1));
    }

    pub(super) fn moved(&self) -> bool {
        self.from != self.to
    }

    /// Include the leading cell of a wide glyph even when the drag
    /// begins at its continuation cell. A continuation is a blank cell.
    fn rows(&self) -> impl Iterator<Item = (u16, u16, u16)> + '_ {
        let (r0, c0) = self.from.min(self.to);
        let (r1, c1) = self.from.max(self.to);
        (r0..=r1)
            .map(move |y| (y, if y == r0 { c0 } else { self.pane.x }, if y == r1 { c1 } else { self.pane.right() - 1 }))
    }

    fn start(&self, buf: &Buffer, y: u16, x: u16) -> u16 {
        if x > self.pane.x && buf[(x - 1, y)].symbol().width() > 1 {
            x - 1
        } else {
            x
        }
    }

    pub(super) fn highlight(&self, buf: &mut Buffer) {
        if !self.moved() || self.pane.intersection(buf.area) != self.pane {
            return;
        }
        for (y, left, right) in self.rows() {
            for x in self.start(buf, y, left)..=right {
                buf[(x, y)].modifier.toggle(Modifier::REVERSED);
            }
        }
    }

    pub(super) fn text(&self, buf: &Buffer) -> String {
        let mut text = String::new();
        if self.pane.intersection(buf.area) != self.pane {
            return text;
        }
        for (i, (y, left, right)) in self.rows().enumerate() {
            if i > 0 {
                text.push('\n');
            }
            let mut x = self.start(buf, y, left);
            while x <= right {
                let sym = buf[(x, y)].symbol();
                let before = text.len();
                text.extend(sym.chars().filter(|c| !c.is_control()));
                if text.len() == before {
                    text.push(' ');
                }
                x = x.saturating_add(u16::try_from(sym.width()).unwrap_or(1).max(1));
            }
            text.truncate(text.trim_end_matches(' ').len());
        }
        text
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use ratatui::style::Style;

    fn screen(w: u16, rows: &[(u16, u16, &str)]) -> Buffer {
        let mut buf = Buffer::empty(Rect::new(0, 0, w, 4));
        for &(x, y, s) in rows {
            buf.set_string(x, y, s, Style::default());
        }
        buf
    }

    fn drag(buf: &Buffer, from: (u16, u16), to: (u16, u16), open: bool) -> String {
        let mut s = Selection::new(buf.area, from.0, from.1, open, None).unwrap();
        s.to(to.0, to.1);
        s.text(buf)
    }

    #[test]
    fn same_row_and_reverse() {
        let buf = screen(20, &[(0, 0, "hello  world")]);
        assert_eq!(drag(&buf, (2, 0), (9, 0), false), "llo  wor");
        assert_eq!(drag(&buf, (9, 0), (2, 0), false), "llo  wor");
        assert_eq!(drag(&buf, (6, 0), (19, 0), false), " world");
    }

    #[test]
    fn multirow_reverse_and_clamped() {
        let buf = screen(10, &[(0, 0, "ab  cd"), (0, 1, "ef")]);
        assert_eq!(drag(&buf, (1, 1), (3, 0), false), " cd\nef");
        assert_eq!(drag(&buf, (4, 0), (500, 500), false), "cd\nef\n\n");
    }

    #[test]
    fn wide_combining_and_controls() {
        let mut buf = screen(10, &[(0, 0, "a中b"), (0, 1, "e\u{301}x")]);
        assert_eq!(drag(&buf, (0, 0), (3, 0), false), "a中b");
        assert_eq!(drag(&buf, (2, 0), (3, 0), false), "中b");
        assert_eq!(drag(&buf, (0, 1), (1, 1), false), "e\u{301}x");
        buf[(4, 2)].set_symbol("a");
        buf[(5, 2)].set_symbol("\x1b");
        buf[(6, 2)].set_symbol("z");
        assert_eq!(drag(&buf, (4, 2), (6, 2), false), "a z");
    }

    #[test]
    fn split_keeps_to_the_origin_pane() {
        let w = crate::tui::SPLIT_AT + 10;
        let sep = (0..w).find(|&x| over_panel(w, x)).unwrap() - 1;
        let buf =
            screen(w, &[(1, 0, "list"), (sep, 0, "│"), (sep + 1, 0, "chat"), (1, 1, "more"), (sep + 1, 1, "next")]);
        assert_eq!(drag(&buf, (sep + 1, 0), (5, 1), true), "chat\nn");
        assert_eq!(drag(&buf, (1, 0), (w - 1, 0), true), "list");
        assert_eq!(
            drag(&buf, (1, 0), (w - 1, 0), false),
            "list".to_owned() + &" ".repeat(usize::from(sep - 5)) + "│chat"
        );
    }

    #[test]
    fn offscreen_press_selects_nothing() {
        let buf = screen(10, &[(0, 0, "abc")]);
        assert!(Selection::new(buf.area, 50, 50, true, None).is_none());
    }

    #[test]
    fn highlight_and_copy_follow_the_displayed_text() {
        let mut buf = screen(10, &[(0, 0, "old")]);
        let mut s = Selection::new(buf.area, 0, 0, false, None).unwrap();
        s.to(2, 0);
        buf.set_string(0, 0, "new", Style::default());
        buf[(0, 0)].modifier.insert(Modifier::REVERSED);
        s.highlight(&mut buf);
        assert!(!buf[(0, 0)].modifier.contains(Modifier::REVERSED));
        assert!(buf[(1, 0)].modifier.contains(Modifier::REVERSED));
        assert!(!buf[(3, 0)].modifier.contains(Modifier::REVERSED));
        assert_eq!(s.text(&buf), "new");
    }
}
