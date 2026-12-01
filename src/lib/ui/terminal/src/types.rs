// Copyright 2026 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

use vt100::Screen;

#[derive(Debug, Clone, Copy, PartialEq)]
pub struct SizeInfo {
    pub width: f32,
    pub height: f32,
    pub cell_width: f32,
    pub cell_height: f32,
    pub padding_x: f32,
    pub padding_y: f32,
    pub dpr: f32,
}

pub enum Scroll {
    Lines(isize),
    PageUp,
    PageDown,
    Bottom,
    Top,
}

impl Scroll {
    pub fn scroll_screen(&self, screen: &mut Screen) {
        let current_offset = screen.scrollback();
        let max_scrollback = screen.scrollback_len();
        let (visible_lines, _) = screen.size();
        let visible_lines: usize = visible_lines.get().into();

        let new_scroll = match self {
            Scroll::Lines(lines) => current_offset.saturating_add_signed(*lines),
            Scroll::PageUp => current_offset.saturating_add(visible_lines),
            Scroll::PageDown => current_offset.saturating_sub(visible_lines),
            Scroll::Top => max_scrollback,
            Scroll::Bottom => 0,
        };

        screen.set_scrollback(new_scroll.min(max_scrollback));
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::num::NonZeroU16;

    #[test]
    fn scroll_screen_tracks_relative_offset() {
        let rows = NonZeroU16::new(4).unwrap();
        let cols = NonZeroU16::new(20).unwrap();
        let mut parser = vt100::Parser::new(rows, cols, 100);
        for i in 0..14 {
            parser.process(format!("line {i}\r\n").as_bytes());
        }
        let screen = parser.screen_mut();
        let max_scrollback = screen.scrollback_len();
        assert!(max_scrollback >= 10, "expected >= 10 scrollback lines, got {max_scrollback}");
        assert_eq!(screen.scrollback(), 0);

        Scroll::Lines(1).scroll_screen(screen);
        assert_eq!(screen.scrollback(), 1);

        Scroll::Lines(2).scroll_screen(screen);
        assert_eq!(screen.scrollback(), 3);

        Scroll::Lines(-1).scroll_screen(screen);
        assert_eq!(screen.scrollback(), 2);

        Scroll::PageUp.scroll_screen(screen);
        assert_eq!(screen.scrollback(), 6);

        Scroll::Top.scroll_screen(screen);
        assert_eq!(screen.scrollback(), max_scrollback);

        // Repeated PageDown must walk all the way back to 0 rather than
        // stalling at max_scrollback - visible_lines.
        let mut steps = 0;
        while screen.scrollback() > 0 {
            let before = screen.scrollback();
            Scroll::PageDown.scroll_screen(screen);
            assert!(screen.scrollback() < before);
            steps += 1;
            assert!(steps <= max_scrollback);
        }
        assert_eq!(screen.scrollback(), 0);

        Scroll::Top.scroll_screen(screen);
        assert_eq!(screen.scrollback(), max_scrollback);
        Scroll::Bottom.scroll_screen(screen);
        assert_eq!(screen.scrollback(), 0);
    }
}
