// Copyright 2026 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

use carnelian::drawing::{FontFace, linebreak_text};

#[derive(Clone, Copy)]
pub enum ScrollDirection {
    /// Scroll toward older log lines.
    Up,
    /// Scroll toward newer log lines.
    Down,
}

/// Identifies a single wrapped line inside [`LogView::entries`].
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
struct LinePos {
    entry: usize,
    line: usize,
}

/// Scrollable buffer of log entries with on-demand line wrapping and auto-tailing.
///
/// Wraps only the entries around the visible viewport so large buffers open without wrapping the
/// entire history. Tracks the newest wrapped lines by default; scrolling up pins the viewport at a
/// fixed entry/line position until the user scrolls back to the bottom or calls
/// [`Self::scroll_to_bottom`].
#[derive(Default)]
pub struct LogView {
    entries: Vec<String>,
    /// Start position when scrolled up from the tail; `None` auto-tails the newest lines.
    scroll_offset: Option<LinePos>,
}

/// Wrapped lines currently visible in a [`LogView`] viewport.
pub struct VisibleLogWindow {
    /// Position indicator (for example, `"Entries 1-19/120"`) when the logs overflow the viewport.
    pub status: Option<String>,
    /// Pre-wrapped lines to render for the current scroll position.
    pub lines: Vec<String>,
}

impl LogView {
    /// Returns `true` if no log entries have been added.
    pub fn is_empty(&self) -> bool {
        self.entries.is_empty()
    }

    /// Appends a log entry.
    pub fn push(&mut self, entry: String) {
        self.entries.push(entry);
    }

    /// Replaces the most recent log entry (or pushes if empty).
    pub fn replace_last(&mut self, entry: String) {
        if let Some(last) = self.entries.last_mut() {
            *last = entry;
        } else {
            self.entries.push(entry);
        }
    }

    /// Resumes auto-tailing at the newest wrapped lines.
    pub fn scroll_to_bottom(&mut self) {
        self.scroll_offset = None;
    }

    /// Returns up to `max_lines` of the newest wrapped lines without changing scroll position.
    pub fn tail_lines(
        &self,
        face: &FontFace,
        font_size: f32,
        max_width: f32,
        max_lines: usize,
    ) -> Vec<String> {
        let mut lines: Vec<String> = lines_before(&self.entries, face, font_size, max_width, None)
            .take(max_lines)
            .map(|(_, line)| line)
            .collect();
        lines.reverse();
        lines
    }

    /// Returns `(show_status, content_lines, max_offset, tail_reversed)` for the viewport,
    /// reserving one row for the status line on overflow, or `None` if there are no wrapped lines.
    fn layout_tail(
        &self,
        face: &FontFace,
        font_size: f32,
        max_width: f32,
        available_lines: usize,
    ) -> Option<(bool, usize, LinePos, Vec<(LinePos, String)>)> {
        let available_lines = available_lines.max(1);
        let mut tail: Vec<_> = lines_before(&self.entries, face, font_size, max_width, None)
            .take(available_lines + 1)
            .collect();
        let show_status = available_lines > 1 && tail.len() > available_lines;
        // Reserve one line for the position indicator (e.g. "Entries 1-19/120").
        let content_lines = if show_status { available_lines - 1 } else { available_lines };
        tail.truncate(content_lines);
        let max_offset = tail.last()?.0;
        Some((show_status, content_lines, max_offset, tail))
    }

    /// Returns the wrapped lines and optional status indicator for the current viewport.
    ///
    /// Wraps only the entries needed to fill the viewport, falling back to the tail if the current
    /// scroll offset is at or past the bottom.
    pub fn visible_window(
        &self,
        face: &FontFace,
        font_size: f32,
        max_width: f32,
        available_lines: usize,
    ) -> VisibleLogWindow {
        let Some((show_status, content_lines, max_offset, mut tail)) =
            self.layout_tail(face, font_size, max_width, available_lines)
        else {
            return VisibleLogWindow { status: None, lines: Vec::new() };
        };
        let window: Vec<_> = match self.scroll_offset {
            Some(offset) if offset < max_offset => {
                lines_from(&self.entries, face, font_size, max_width, offset)
                    .take(content_lines)
                    .collect()
            }
            _ => {
                tail.reverse();
                tail
            }
        };
        let status = window.first().zip(window.last()).filter(|_| show_status).map(
            |((first, _), (last, _))| {
                format!("Entries {}-{}/{}", first.entry + 1, last.entry + 1, self.entries.len())
            },
        );
        VisibleLogWindow { status, lines: window.into_iter().map(|(_, line)| line).collect() }
    }

    /// Scrolls by half a page (at least one line) in `direction`, returning `true` if the offset
    /// changed.
    ///
    /// Scrolling down to the bottom re-enables auto-tailing.
    pub fn scroll(
        &mut self,
        face: &FontFace,
        font_size: f32,
        max_width: f32,
        available_lines: usize,
        direction: ScrollDirection,
    ) -> bool {
        let Some((_, content_lines, max_offset, _)) =
            self.layout_tail(face, font_size, max_width, available_lines)
        else {
            return false;
        };
        let step = (content_lines / 2).max(1);
        let current = self.scroll_offset.map_or(max_offset, |offset| offset.min(max_offset));
        let next = match direction {
            ScrollDirection::Up => {
                lines_before(&self.entries, face, font_size, max_width, Some(current))
                    .take(step)
                    .last()
                    .map_or(current, |(pos, _)| pos)
            }
            ScrollDirection::Down => lines_from(&self.entries, face, font_size, max_width, current)
                .nth(step)
                .map_or(max_offset, |(pos, _)| pos.min(max_offset)),
        };
        let next_offset = (next < max_offset).then_some(next);
        if next_offset == self.scroll_offset {
            return false;
        }
        self.scroll_offset = next_offset;
        true
    }
}

fn wrap_entry(face: &FontFace, font_size: f32, max_width: f32, entry: &str) -> Vec<String> {
    entry
        .lines()
        .flat_map(|raw_line| linebreak_text(face, font_size, raw_line, max_width))
        .collect()
}

fn lines_from<'a>(
    entries: &'a [String],
    face: &'a FontFace,
    font_size: f32,
    max_width: f32,
    start: LinePos,
) -> impl Iterator<Item = (LinePos, String)> + 'a {
    entries
        .iter()
        .enumerate()
        .skip(start.entry)
        .flat_map(move |(entry, text)| {
            wrap_entry(face, font_size, max_width, text)
                .into_iter()
                .enumerate()
                .map(move |(line, text)| (LinePos { entry, line }, text))
        })
        .skip_while(move |(pos, _)| *pos < start)
}

fn lines_before<'a>(
    entries: &'a [String],
    face: &'a FontFace,
    font_size: f32,
    max_width: f32,
    end: Option<LinePos>,
) -> impl Iterator<Item = (LinePos, String)> + 'a {
    let take_entries =
        end.map_or(entries.len(), |pos| pos.entry.saturating_add(1).min(entries.len()));
    entries[..take_entries]
        .iter()
        .enumerate()
        .rev()
        .flat_map(move |(entry, text)| {
            wrap_entry(face, font_size, max_width, text)
                .into_iter()
                .enumerate()
                .rev()
                .map(move |(line, text)| (LinePos { entry, line }, text))
        })
        .skip_while(move |(pos, _)| end.is_some_and(|end| *pos >= end))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[fuchsia::test]
    fn test_log_view_fits_without_scrolling() {
        let font = recovery_ui::font::get_default_font_face();
        let mut view = LogView::default();
        assert!(view.is_empty());
        view.push("line 1".to_string());
        view.push("line 2".to_string());
        let window = view.visible_window(font, 25.0, 1000.0, 5);
        assert_eq!(window.status, None);
        assert_eq!(window.lines, &["line 1", "line 2"]);
        assert!(!view.scroll(font, 25.0, 1000.0, 5, ScrollDirection::Down));
        assert!(!view.scroll(font, 25.0, 1000.0, 5, ScrollDirection::Up));
    }

    #[fuchsia::test]
    fn test_log_view_auto_tails_and_scrolls() {
        let font = recovery_ui::font::get_default_font_face();
        let mut view = LogView::default();
        for i in 1..=10 {
            view.push(format!("line {i}"));
        }

        // Scrolling before the first `visible_window` call still computes layout and updates offset.
        assert!(view.scroll(font, 25.0, 1000.0, 5, ScrollDirection::Up));
        let window = view.visible_window(font, 25.0, 1000.0, 5);
        assert_eq!(window.status.as_deref(), Some("Entries 5-8/10"));
        assert_eq!(window.lines, &["line 5", "line 6", "line 7", "line 8"]);
        view.scroll_to_bottom();

        // 5 available lines with 10 total reserves 1 line for the status indicator -> 4 content
        // lines. Opens auto-tailing at the newest lines.
        let window = view.visible_window(font, 25.0, 1000.0, 5);
        assert_eq!(window.status.as_deref(), Some("Entries 7-10/10"));
        assert_eq!(window.lines, &["line 7", "line 8", "line 9", "line 10"]);
        assert!(!view.scroll(font, 25.0, 1000.0, 5, ScrollDirection::Down));

        // Appending while at the bottom keeps tracking the tail.
        view.push("line 11".to_string());
        let window = view.visible_window(font, 25.0, 1000.0, 5);
        assert_eq!(window.status.as_deref(), Some("Entries 8-11/11"));
        assert_eq!(window.lines, &["line 8", "line 9", "line 10", "line 11"]);

        // Scroll step is content_lines / 2 = 2.
        assert!(view.scroll(font, 25.0, 1000.0, 5, ScrollDirection::Up));
        let window = view.visible_window(font, 25.0, 1000.0, 5);
        assert_eq!(window.status.as_deref(), Some("Entries 6-9/11"));
        assert_eq!(window.lines, &["line 6", "line 7", "line 8", "line 9"]);

        // Appending while scrolled up holds the current offset instead of jumping to the tail.
        view.push("line 12".to_string());
        let window = view.visible_window(font, 25.0, 1000.0, 5);
        assert_eq!(window.status.as_deref(), Some("Entries 6-9/12"));
        assert_eq!(window.lines, &["line 6", "line 7", "line 8", "line 9"]);

        // Scroll to top and verify clamping.
        assert!(view.scroll(font, 25.0, 1000.0, 5, ScrollDirection::Up));
        assert!(view.scroll(font, 25.0, 1000.0, 5, ScrollDirection::Up));
        assert!(view.scroll(font, 25.0, 1000.0, 5, ScrollDirection::Up));
        let window = view.visible_window(font, 25.0, 1000.0, 5);
        assert_eq!(window.status.as_deref(), Some("Entries 1-4/12"));
        assert!(!view.scroll(font, 25.0, 1000.0, 5, ScrollDirection::Up));

        // Scrolling back down to the bottom resumes auto-tailing.
        for _ in 0..4 {
            assert!(view.scroll(font, 25.0, 1000.0, 5, ScrollDirection::Down));
        }
        assert!(!view.scroll(font, 25.0, 1000.0, 5, ScrollDirection::Down));
        view.push("line 13".to_string());
        let window = view.visible_window(font, 25.0, 1000.0, 5);
        assert_eq!(window.status.as_deref(), Some("Entries 10-13/13"));

        // `scroll_to_bottom` re-pins after scrolling up.
        assert!(view.scroll(font, 25.0, 1000.0, 5, ScrollDirection::Up));
        view.scroll_to_bottom();
        let window = view.visible_window(font, 25.0, 1000.0, 5);
        assert_eq!(window.status.as_deref(), Some("Entries 10-13/13"));

        // Scrolling immediately after a live log push/replace (before the next render) wraps the
        // updated entry and steps back from the live tail.
        view.push("line 14".to_string());
        view.replace_last("line 14 updated".to_string());
        assert!(view.scroll(font, 25.0, 1000.0, 5, ScrollDirection::Up));
        let window = view.visible_window(font, 25.0, 1000.0, 5);
        assert_eq!(window.status.as_deref(), Some("Entries 9-12/14"));
        assert_eq!(window.lines, &["line 9", "line 10", "line 11", "line 12"]);

        assert_eq!(view.tail_lines(font, 25.0, 1000.0, 2), &["line 13", "line 14 updated"]);
        assert!(view.tail_lines(font, 25.0, 1000.0, 0).is_empty());
    }

    #[fuchsia::test]
    fn test_log_view_wraps_and_replaces_last() {
        let font = recovery_ui::font::get_default_font_face();
        let mut view = LogView::default();
        view.push("first line\nsecond line\n".to_string());
        view.push("word1 word2 word3 word4 word5 word6 word7 word8".to_string());
        let window = view.visible_window(font, 25.0, 180.0, 20);
        assert!(window.lines.len() > 3, "expected long line to wrap, got: {:?}", window.lines);
        assert_eq!(window.lines[0], "first line");
        assert_eq!(window.lines[1], "second line");

        // Scrolling steps by wrapped lines within a multi-line entry and reports the entry range.
        let mut multi = LogView::default();
        multi.push("a\nb\nc".to_string());
        multi.push("d\ne".to_string());
        assert!(multi.scroll(font, 25.0, 1000.0, 4, ScrollDirection::Up));
        let window = multi.visible_window(font, 25.0, 1000.0, 4);
        assert_eq!(window.status.as_deref(), Some("Entries 1-2/2"));
        assert_eq!(window.lines, &["b", "c", "d"]);
        assert_eq!(multi.tail_lines(font, 25.0, 1000.0, 3), &["c", "d", "e"]);

        view.replace_last("short".to_string());
        let window = view.visible_window(font, 25.0, 180.0, 10);
        assert_eq!(window.lines, &["first line", "second line", "short"]);
    }
}
