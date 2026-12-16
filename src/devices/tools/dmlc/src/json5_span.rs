// Copyright 2026 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

use std::collections::HashMap;

/// A 1-based source location span where columns are 1-based byte offsets within
/// their line and `end_col` is exclusive.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Span {
    pub line: usize,
    pub col: usize,
    pub end_line: usize,
    pub end_col: usize,
}

impl Span {
    pub const FILE_START: Self = Self { line: 1, col: 1, end_line: 1, end_col: 1 };

    fn from_positions(start: (usize, usize), end: (usize, usize)) -> Self {
        Self { line: start.0, col: start.1, end_line: end.0, end_col: end.1 }
    }
}

/// A single segment in a JSON path.
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub enum PathSeg {
    Key(String),
    Index(usize),
}

/// Maps JSON paths in a JSON5 document to their 1-based key, value, and entry
/// source spans.
#[derive(Debug, Default)]
pub struct Json5SpanIndex {
    key_spans: HashMap<Vec<PathSeg>, Span>,
    value_spans: HashMap<Vec<PathSeg>, Span>,
    entry_spans: HashMap<Vec<PathSeg>, Span>,
    file_span: Option<Span>,
}

impl Json5SpanIndex {
    /// Parses `source` on a best-effort basis and indexes key/value/entry spans
    /// by JSON path. Never panics, even on malformed or truncated input.
    pub fn parse(source: &str) -> Self {
        let mut scanner = Scanner::new(source);
        let mut index = Self::default();
        let mut path = Vec::new();
        scanner.skip_ws_and_comments();
        if let Some(root_span) = scanner.parse_value(&mut path, &mut index) {
            index.value_spans.insert(Vec::new(), root_span);
            index.entry_spans.insert(Vec::new(), root_span);
            index.file_span = Some(root_span);
        }
        index
    }

    /// Returns the span of the object key at `path`, falling back to its value
    /// span, nearest ancestor span, or the file start span.
    pub fn key_span(&self, path: &[PathSeg]) -> Span {
        if let Some(&span) = self.key_spans.get(path) {
            return span;
        }
        if let Some(&span) = self.value_spans.get(path) {
            return span;
        }
        self.parent_fallback(path)
    }

    /// Returns the span of the value at `path`, falling back to the nearest
    /// ancestor span or the file start span.
    pub fn value_span(&self, path: &[PathSeg]) -> Span {
        if let Some(&span) = self.value_spans.get(path) {
            return span;
        }
        for prefix_len in (1..path.len()).rev() {
            if let Some(&span) = self.value_spans.get(&path[..prefix_len]) {
                return span;
            }
        }
        self.file_span.unwrap_or(Span::FILE_START)
    }

    /// Returns the span from key start through value end for object members, or
    /// the value span for array elements, falling back to the nearest ancestor
    /// span or the file start span.
    pub fn entry_span(&self, path: &[PathSeg]) -> Span {
        if let Some(&span) = self.entry_spans.get(path) {
            return span;
        }
        if let Some(&span) = self.value_spans.get(path) {
            return span;
        }
        self.parent_fallback(path)
    }

    fn parent_fallback(&self, path: &[PathSeg]) -> Span {
        for prefix_len in (1..path.len()).rev() {
            let prefix = &path[..prefix_len];
            if let Some(&span) =
                self.entry_spans.get(prefix).or_else(|| self.value_spans.get(prefix))
            {
                return span;
            }
        }
        self.file_span.unwrap_or(Span::FILE_START)
    }
}

struct Scanner<'a> {
    source: &'a str,
    pos: usize,
    line: usize,
    col: usize,
}

impl<'a> Scanner<'a> {
    fn new(source: &'a str) -> Self {
        Self { source, pos: 0, line: 1, col: 1 }
    }

    fn position(&self) -> (usize, usize) {
        (self.line, self.col)
    }

    fn peek_byte(&self) -> Option<u8> {
        self.source.as_bytes().get(self.pos).copied()
    }

    fn peek_char(&self) -> Option<char> {
        self.source[self.pos..].chars().next()
    }

    fn remaining(&self) -> &'a str {
        &self.source[self.pos..]
    }

    fn advance_char(&mut self) -> Option<char> {
        let ch = self.peek_char()?;
        self.pos += ch.len_utf8();
        if ch == '\n' {
            self.line += 1;
            self.col = 1;
        } else if ch == '\r' {
            if self.peek_byte() == Some(b'\n') {
                self.pos += 1;
            }
            self.line += 1;
            self.col = 1;
        } else {
            self.col += ch.len_utf8();
        }
        Some(ch)
    }

    fn skip_ws_and_comments(&mut self) {
        loop {
            while let Some(ch) = self.peek_char() {
                if ch.is_whitespace() || ch == '\u{FEFF}' {
                    self.advance_char();
                } else {
                    break;
                }
            }
            if self.remaining().starts_with("//") {
                self.advance_char();
                self.advance_char();
                while let Some(ch) = self.peek_char() {
                    if ch == '\n' || ch == '\r' {
                        break;
                    }
                    self.advance_char();
                }
                continue;
            }
            if self.remaining().starts_with("/*") {
                self.advance_char();
                self.advance_char();
                while self.pos < self.source.len() {
                    if self.remaining().starts_with("*/") {
                        self.advance_char();
                        self.advance_char();
                        break;
                    }
                    self.advance_char();
                }
                continue;
            }
            break;
        }
    }

    fn parse_value(&mut self, path: &mut Vec<PathSeg>, index: &mut Json5SpanIndex) -> Option<Span> {
        self.skip_ws_and_comments();
        let start = self.position();
        match self.peek_byte()? {
            b'{' => {
                self.parse_object(path, index);
                Some(Span::from_positions(start, self.position()))
            }
            b'[' => {
                self.parse_array(path, index);
                Some(Span::from_positions(start, self.position()))
            }
            b'"' | b'\'' => {
                let quote = self.peek_byte()?;
                self.parse_string(quote)?;
                Some(Span::from_positions(start, self.position()))
            }
            _ => {
                let start_pos = self.pos;
                while let Some(ch) = self.peek_char() {
                    if ch.is_whitespace() || matches!(ch, ',' | '}' | ']' | ':' | '/' | '"' | '\'')
                    {
                        break;
                    }
                    self.advance_char();
                }
                if self.pos == start_pos {
                    None
                } else {
                    Some(Span::from_positions(start, self.position()))
                }
            }
        }
    }

    fn parse_object(&mut self, path: &mut Vec<PathSeg>, index: &mut Json5SpanIndex) {
        // Consume '{'.
        self.advance_char();
        loop {
            self.skip_ws_and_comments();
            match self.peek_byte() {
                None => break,
                Some(b'}') => {
                    self.advance_char();
                    break;
                }
                _ => {}
            }

            let key_start = self.position();
            let key = match self.peek_byte() {
                Some(b'"') => self.parse_string(b'"'),
                Some(b'\'') => self.parse_string(b'\''),
                Some(_) => self.parse_identifier(),
                None => None,
            };
            let Some(key) = key else {
                break;
            };
            let key_end = self.position();
            let key_span = Span::from_positions(key_start, key_end);

            self.skip_ws_and_comments();
            if self.peek_byte() != Some(b':') {
                break;
            }
            self.advance_char();

            path.push(PathSeg::Key(key));
            index.key_spans.insert(path.clone(), key_span);
            if let Some(val_span) = self.parse_value(path, index) {
                index.value_spans.insert(path.clone(), val_span);
                index.entry_spans.insert(
                    path.clone(),
                    Span {
                        line: key_span.line,
                        col: key_span.col,
                        end_line: val_span.end_line,
                        end_col: val_span.end_col,
                    },
                );
            }
            path.pop();

            self.skip_ws_and_comments();
            match self.peek_byte() {
                Some(b',') => {
                    self.advance_char();
                }
                Some(b'}') => {
                    self.advance_char();
                    break;
                }
                _ => break,
            }
        }
    }

    fn parse_array(&mut self, path: &mut Vec<PathSeg>, index: &mut Json5SpanIndex) {
        // Consume '['.
        self.advance_char();
        let mut element_index = 0usize;
        loop {
            self.skip_ws_and_comments();
            match self.peek_byte() {
                None => break,
                Some(b']') => {
                    self.advance_char();
                    break;
                }
                _ => {}
            }

            path.push(PathSeg::Index(element_index));
            let parsed = self.parse_value(path, index);
            if let Some(val_span) = parsed {
                index.value_spans.insert(path.clone(), val_span);
                index.entry_spans.insert(path.clone(), val_span);
            }
            path.pop();

            if parsed.is_none() {
                break;
            }
            element_index += 1;

            self.skip_ws_and_comments();
            match self.peek_byte() {
                Some(b',') => {
                    self.advance_char();
                }
                Some(b']') => {
                    self.advance_char();
                    break;
                }
                _ => break,
            }
        }
    }

    fn parse_string(&mut self, quote: u8) -> Option<String> {
        let quote_char = quote as char;
        if self.peek_char() != Some(quote_char) {
            return None;
        }
        self.advance_char();

        let mut out = String::new();
        while let Some(ch) = self.advance_char() {
            if ch == quote_char {
                return Some(out);
            }
            if ch == '\\' {
                let Some(esc) = self.advance_char() else {
                    break;
                };
                match esc {
                    // Line continuation: backslash followed by line terminator.
                    '\n' | '\r' => {}
                    'n' => out.push('\n'),
                    'r' => out.push('\r'),
                    't' => out.push('\t'),
                    'b' => out.push('\u{0008}'),
                    'f' => out.push('\u{000C}'),
                    'v' => out.push('\u{000B}'),
                    '0' => out.push('\0'),
                    'x' => {
                        if let Some(decoded) = self.parse_hex_escape(2) {
                            out.push(decoded);
                        }
                    }
                    'u' => {
                        if let Some(decoded) = self.parse_hex_escape(4) {
                            out.push(decoded);
                        }
                    }
                    other => out.push(other),
                }
            } else {
                out.push(ch);
            }
        }
        Some(out)
    }

    fn parse_identifier(&mut self) -> Option<String> {
        let mut out = String::new();
        while let Some(ch) = self.peek_char() {
            if ch == '\\' {
                self.advance_char();
                if self.peek_char() == Some('u') {
                    self.advance_char();
                    if let Some(decoded) = self.parse_hex_escape(4) {
                        out.push(decoded);
                    }
                }
                continue;
            }
            let valid = if out.is_empty() {
                ch.is_alphabetic() || ch == '_' || ch == '$'
            } else {
                ch.is_alphanumeric() || ch == '_' || ch == '$'
            };
            if !valid {
                break;
            }
            self.advance_char();
            out.push(ch);
        }
        if out.is_empty() { None } else { Some(out) }
    }

    fn parse_hex_escape(&mut self, digits: usize) -> Option<char> {
        let mut value = 0u32;
        for _ in 0..digits {
            let ch = self.peek_char()?;
            let digit = ch.to_digit(16)?;
            self.advance_char();
            value = (value << 4) | digit;
        }
        char::from_u32(value)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_comments_unquoted_keys_and_nested_spans() {
        let src = "\
// Header comment
{
    /* Block comment
       spanning lines */
    name: 'my_driver',
    program: {
        runner: \"driver\",
        bind: {
            rules: {
                \"fuchsia.BIND_PCI_VID\": \"0x8086\",
            },
        },
    },
    use: [
        { service: \"fuchsia.a.Service\" },
        {
            name: \"pdev\",
            service: \"fuchsia.hardware.platform.device.Service\",
        },
    ],
}
";
        let index = Json5SpanIndex::parse(src);

        // Line 5: `    name: 'my_driver',`
        //          1234567890123456789012
        assert_eq!(
            index.key_span(&[PathSeg::Key("name".into())]),
            Span { line: 5, col: 5, end_line: 5, end_col: 9 }
        );
        assert_eq!(
            index.value_span(&[PathSeg::Key("name".into())]),
            Span { line: 5, col: 11, end_line: 5, end_col: 22 }
        );
        assert_eq!(
            index.entry_span(&[PathSeg::Key("name".into())]),
            Span { line: 5, col: 5, end_line: 5, end_col: 22 }
        );

        // Line 7: `        runner: "driver",`
        assert_eq!(
            index.entry_span(&[PathSeg::Key("program".into()), PathSeg::Key("runner".into())]),
            Span { line: 7, col: 9, end_line: 7, end_col: 25 }
        );

        // Line 10: `                "fuchsia.BIND_PCI_VID": "0x8086",`
        let rule_path = vec![
            PathSeg::Key("program".into()),
            PathSeg::Key("bind".into()),
            PathSeg::Key("rules".into()),
            PathSeg::Key("fuchsia.BIND_PCI_VID".into()),
        ];
        assert_eq!(
            index.key_span(&rule_path),
            Span { line: 10, col: 17, end_line: 10, end_col: 39 }
        );
        assert_eq!(
            index.value_span(&rule_path),
            Span { line: 10, col: 41, end_line: 10, end_col: 49 }
        );
        assert_eq!(
            index.entry_span(&rule_path),
            Span { line: 10, col: 17, end_line: 10, end_col: 49 }
        );

        // Line 15: `        { service: "fuchsia.a.Service" },`
        assert_eq!(
            index.entry_span(&[PathSeg::Key("use".into()), PathSeg::Index(0)]),
            Span { line: 15, col: 9, end_line: 15, end_col: 41 }
        );

        // Line 17: `            name: "pdev",`
        assert_eq!(
            index.entry_span(&[
                PathSeg::Key("use".into()),
                PathSeg::Index(1),
                PathSeg::Key("name".into()),
            ]),
            Span { line: 17, col: 13, end_line: 17, end_col: 25 }
        );
    }

    #[test]
    fn test_multiline_string_line_continuation() {
        let src = "{\n  msg: \"hello \\\nworld\",\n  after: 1,\n}\n";
        let index = Json5SpanIndex::parse(src);

        assert_eq!(
            index.value_span(&[PathSeg::Key("msg".into())]),
            Span { line: 2, col: 8, end_line: 3, end_col: 7 }
        );
        assert_eq!(
            index.entry_span(&[PathSeg::Key("after".into())]),
            Span { line: 4, col: 3, end_line: 4, end_col: 11 }
        );
    }

    #[test]
    fn test_fallback_to_parent_and_file_span() {
        let src = "{\n  program: { colocate: true },\n}\n";
        let index = Json5SpanIndex::parse(src);

        // Missing child under `program` falls back to `program` entry span.
        assert_eq!(
            index.entry_span(&[PathSeg::Key("program".into()), PathSeg::Key("missing".into())]),
            Span { line: 2, col: 3, end_line: 2, end_col: 30 }
        );

        // Missing top-level key falls back to root span.
        assert_eq!(
            index.key_span(&[PathSeg::Key("missing".into())]),
            Span { line: 1, col: 1, end_line: 3, end_col: 2 }
        );

        // Empty input falls back to FILE_START without panicking.
        let empty = Json5SpanIndex::parse("");
        assert_eq!(empty.entry_span(&[PathSeg::Key("a".into())]), Span::FILE_START);
    }
}
