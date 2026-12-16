// Copyright 2022 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

use crate::apply_selectors::terminal::Terminal;
use safe_string::TermSafe;
use std::borrow::Cow;
use std::cmp::{max, min};

pub struct Line {
    pub value: String,
    pub removed: bool,
}

impl Line {
    pub fn new(s: impl ToString) -> Self {
        Self { value: s.to_string(), removed: false }
    }

    pub fn removed(s: impl ToString) -> Self {
        Self { value: s.to_string(), removed: true }
    }

    pub fn len(&self) -> usize {
        self.value.chars().count()
    }
}

fn sanitize_lines(lines: Vec<Line>) -> Vec<Line> {
    lines
        .into_iter()
        .map(|line| Line {
            value: TermSafe::from_str_escaped(&line.value).into_inner(),
            removed: line.removed,
        })
        .collect()
}

pub struct Screen<T: Terminal> {
    pub terminal: T,
    pub lines: Vec<Line>,
    pub offset_top: usize,
    pub offset_left: usize,
    pub max_line_len: usize,
    pub filter_removed: bool,
}

impl<T: Terminal> Screen<T> {
    pub fn new(terminal: T, lines: Vec<Line>) -> Self {
        let lines = sanitize_lines(lines);
        let max_line_len = lines.iter().map(|l| l.len()).max().unwrap_or(0);
        Screen {
            terminal,
            lines,
            offset_top: 0,
            offset_left: 0,
            max_line_len,
            filter_removed: false,
        }
    }

    pub fn set_lines(&mut self, lines: Vec<Line>) {
        let lines = sanitize_lines(lines);
        self.max_line_len = lines.iter().map(|l| l.len()).max().unwrap_or(0);
        self.lines = lines;
        self.scroll(-(self.offset_top as i64), -(self.offset_left as i64));
    }

    pub fn max_lines(&self) -> i64 {
        let (_, h) = self.terminal.terminal_size();
        h as i64 - 2 // Leave 2 lines for info.
    }

    pub fn visible_line_count(&self) -> usize {
        self.lines.iter().filter(|l| !self.filter_removed || !l.removed).count()
    }

    pub fn set_filter_removed(&mut self, val: bool) {
        if self.filter_removed == val {
            return;
        }
        self.filter_removed = val;

        if self.filter_removed {
            // Starting to filter, tweak offset_top to remove offsets from newly filtered lines.
            self.offset_top -= self.lines.iter().take(self.offset_top).filter(|l| l.removed).count()
        }
    }

    // Scroll the visible layout, returns if the screen needs to be repainted.
    pub fn scroll(&mut self, down: i64, right: i64) -> bool {
        let (w, h) = self.terminal.terminal_size();

        let old_top = self.offset_top;
        let old_left = self.offset_left;

        self.offset_top = max(0, self.offset_top as i64 + down) as usize;
        self.offset_left = max(0, self.offset_left as i64 + right) as usize;

        // We should be careful not to scroll past the total number of lines,
        // hence we check that atleast the last h lines are visible on screen.
        self.offset_top =
            min(self.offset_top as i64, max(0, self.visible_line_count() as i64 - h as i64 + 2))
                as usize;

        // We should be careful not to scroll too much to the right,
        // hence we check that atleast the last w cols of the longest line
        // are visible on screen.
        self.offset_left =
            min(self.offset_left as i64, max(0, self.max_line_len as i64 - w as i64)) as usize;

        // If either offset_top or offset_left has changed, need to repaint screen.
        (old_top != self.offset_top) || (old_left != self.offset_left)
    }

    fn help_footer(&mut self) {
        let (_, h) = self.terminal.terminal_size();

        self.terminal.goto(1, h - 1);
        write!(
            self.terminal,
            "------------------- T: {}/{}, L: {}/{}",
            self.offset_top,
            self.visible_line_count(),
            self.offset_left,
            self.max_line_len,
        )
        .expect("Unable to write help footer to screen.");

        self.terminal.goto(1, h);
        write!(
            self.terminal,
            "Controls: [Q]uit. [R]efresh. {} filtered data. Arrow keys scroll.",
            if self.filter_removed { "S[h]ow" } else { "[H]ide" }
        )
        .expect("Unable to write last help line to screen.");
    }

    fn refresh(&mut self) {
        let (w, _) = self.terminal.terminal_size();
        let max_lines = self.max_lines() as usize;

        let filter_removed = self.filter_removed;

        let lines_to_output = self
            .lines
            .iter()
            .filter(|l| !filter_removed || !l.removed)
            .skip(self.offset_top)
            .take(max_lines);

        for (i, line) in lines_to_output.enumerate() {
            let safe_value = if safe_string::contains_control_characters(&line.value) {
                Cow::Owned(TermSafe::from_str_escaped(&line.value).into_inner())
            } else {
                Cow::Borrowed(line.value.as_str())
            };
            let line_len = safe_value.chars().count();
            if self.offset_left < line_len {
                let visible: String =
                    safe_value.chars().skip(self.offset_left).take(w as usize).collect();
                if line.removed {
                    self.terminal.set_red_color();
                }

                self.terminal.goto(1, (i + 1) as u16);
                write!(self.terminal, "{:width$}", visible, width = w as usize)
                    .expect("Unable to write to terminal.");
                self.terminal.reset_color();
            } else {
                // Empty line
                self.terminal.goto(1, (i + 1) as u16);
                write!(self.terminal, "{:width$}", ' ', width = w as usize)
                    .expect("Unable to write empty line to terminal.");
            }
        }
        self.help_footer();
    }

    pub fn refresh_screen_and_flush(&mut self) {
        self.terminal.goto(1, 1);
        self.refresh();
        self.terminal.flush().expect("Unable to flush to terminal.")
    }

    pub fn clear_screen(&mut self) {
        self.terminal.clear();
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::apply_selectors::test_utils::{FakeTerminal, get_test_lines};

    #[fuchsia::test]
    fn small_screen_overflow() {
        let fake_terminal = FakeTerminal::new(9, 6);
        let mut screen = Screen::new(fake_terminal.clone(), get_test_lines());

        screen.refresh_screen_and_flush();

        // Only the first 4 lines will be visible, with 9 characters each.
        pretty_assertions::assert_eq!(
            fake_terminal.screen_without_help_footer(),
            "{        \nA long li\nShort lin\n         \n"
        );
    }

    #[fuchsia::test]
    fn screen_scroll() {
        let fake_terminal = FakeTerminal::new(9, 6);
        let mut screen = Screen::new(fake_terminal.clone(), get_test_lines());

        // Scroll down 4 times.
        screen.scroll(4, 0);

        // Scroll right 3 times.
        screen.scroll(0, 3);

        screen.refresh_screen_and_flush();

        pretty_assertions::assert_eq!(
            fake_terminal.screen_without_help_footer(),
            "ther long\nond Last \n last lin\n         \n",
        );

        // Scroll down 100 times.
        screen.scroll(100, 0);

        screen.refresh_screen_and_flush();

        // Output shouldn't change as we are already at max down scroll.
        pretty_assertions::assert_eq!(
            fake_terminal.screen_without_help_footer(),
            "ther long\nond Last \n last lin\n         \n",
        );

        // Scroll up 2 times.
        screen.scroll(-2, 0);

        // Scroll left 1 time.
        screen.scroll(0, -1);

        screen.refresh_screen_and_flush();

        pretty_assertions::assert_eq!(
            fake_terminal.screen_without_help_footer(),
            "ort line2\n         \nother lon\ncond Last\n",
        );
    }

    fn assert_screen_has_no_control_chars(output: &str) {
        for c in output.chars() {
            if c == '\n' {
                continue;
            }
            assert!(
                !c.is_control(),
                "found raw control character {c:?} (U+{:04X}) in screen output:\n{output}",
                c as u32
            );
        }
    }

    #[fuchsia::test]
    fn sanitizes_control_sequences_in_lines() {
        let lines = vec![
            Line::new("csi:\x1b[2J\x1b[H\x1b[31mred"),
            Line::new("osc:\x1b]52;c;YWJj\x07\x1b]0;t\x1b\\"),
            Line::new("c1:\u{009b}2J\u{009d}0;pwn\u{009c}"),
            Line::new("ctl:\r\n\t\x08\0\x7f"),
        ];
        let fake_terminal = FakeTerminal::new(40, 6);
        let mut screen = Screen::new(fake_terminal.clone(), lines);

        // max_line_len should reflect the escaped character count of the longest line.
        assert_eq!(screen.max_line_len, "osc:\\u{1b}]52;c;YWJj\\u{7}\\u{1b}]0;t\\u{1b}\\".len());

        screen.refresh_screen_and_flush();
        let output = fake_terminal.screen_without_help_footer();
        assert_screen_has_no_control_chars(&output);
        pretty_assertions::assert_eq!(
            output,
            concat!(
                "csi:\\u{1b}[2J\\u{1b}[H\\u{1b}[31mred      \n",
                "osc:\\u{1b}]52;c;YWJj\\u{7}\\u{1b}]0;t\\u{1b\n",
                "c1:\\u{9b}2J\\u{9d}0;pwn\\u{9c}            \n",
                "ctl:\\r\\n\\t\\u{8}\\u{0}\\u{7f}              \n",
            )
        );

        // Scroll right to verify the tail of the escaped OSC line is reachable.
        assert!(screen.scroll(0, 3));
        screen.refresh_screen_and_flush();
        let scrolled = fake_terminal.screen_without_help_footer();
        assert_screen_has_no_control_chars(&scrolled);
        assert!(scrolled.contains("\\u{1b}]0;t\\u{1b}\\"));
    }

    #[fuchsia::test]
    fn sanitizes_on_set_lines_and_direct_mutation() {
        let fake_terminal = FakeTerminal::new(30, 4);
        let mut screen = Screen::new(fake_terminal.clone(), vec![Line::new("clean")]);

        screen.set_lines(vec![Line::removed("del:\x1b[31m\u{009b}2J")]);
        screen.refresh_screen_and_flush();
        let output = fake_terminal.screen_without_help_footer();
        assert_screen_has_no_control_chars(&output);
        assert!(output.starts_with("del:\\u{1b}[31m\\u{9b}2J"));

        // Direct mutation of screen.lines must still be sanitized during refresh.
        screen.lines[0].value = "mut:\x1b]52;c;YWJj\x07".to_string();
        screen.refresh_screen_and_flush();
        let output = fake_terminal.screen_without_help_footer();
        assert_screen_has_no_control_chars(&output);
        assert!(output.starts_with("mut:\\u{1b}]52;c;YWJj\\u{7}"));
    }

    #[fuchsia::test]
    fn handles_multibyte_utf8_without_panicking() {
        let text = "café 🦀 こんにちは";
        let char_count = text.chars().count();
        let fake_terminal = FakeTerminal::new(8, 4);
        let mut screen = Screen::new(fake_terminal.clone(), vec![Line::new(text)]);

        assert_eq!(screen.max_line_len, char_count);
        for _ in 0..=char_count {
            screen.refresh_screen_and_flush();
            screen.scroll(0, 1);
        }
    }

    #[fuchsia::test]
    fn preserves_benign_printable_strings() {
        let fake_terminal = FakeTerminal::new(24, 4);
        let mut screen = Screen::new(
            fake_terminal.clone(),
            vec![Line::new("normal_key: \"value-123\""), Line::new("punctuation !@#$%^&*()")],
        );

        screen.refresh_screen_and_flush();
        pretty_assertions::assert_eq!(
            fake_terminal.screen_without_help_footer(),
            "normal_key: \"value-123\" \npunctuation !@#$%^&*()  \n"
        );
    }
}
