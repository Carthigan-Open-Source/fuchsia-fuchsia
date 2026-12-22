// Copyright 2018 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

use std::fmt;

/// Returns `true` if `c` can inject line breaks, alter terminal state, or reorder rendered text.
///
/// Matches Unicode `Cc` control characters (C0 `U+0000..=U+001F`, DEL `U+007F`, and C1
/// `U+0080..=U+009F`), Unicode line and paragraph separators (`U+2028`, `U+2029`), and invisible
/// Unicode `Bidi_Control` formatting characters (`U+061C`, `U+200E`, `U+200F`, `U+202A..=U+202E`,
/// `U+2066..=U+2069`). Ordinary right-to-left script characters (such as Arabic and Hebrew) are
/// not matched and are preserved verbatim.
pub(crate) const fn is_unsafe_display_char(c: char) -> bool {
    c.is_control()
        || matches!(
            c,
            // Unicode line and paragraph separators (General Category Zl / Zp).
            '\u{2028}'
                | '\u{2029}'
                // Unicode Bidi_Control characters (UAX #9).
                | '\u{061C}'
                | '\u{200E}'
                | '\u{200F}'
                | '\u{202A}'..='\u{202E}'
                | '\u{2066}'..='\u{2069}'
        )
}

/// A zero-allocation [`fmt::Display`] wrapper that escapes control, line/paragraph separator, and
/// invisible Unicode bidirectional control characters using [`char::escape_default`].
///
/// Printable ASCII (including quotes and backslashes) and other visible UTF-8 text (including
/// accented letters, right-to-left scripts such as Arabic and Hebrew, CJK text, and emoji
/// sequences) are written verbatim; only unsafe control and invisible `Bidi_Control` formatting
/// characters are rendered visibly as `\u{...}` escapes rather than stripped. Formatting
/// parameters such as width, alignment, and precision are ignored, matching
/// [`std::char::EscapeDefault`].
///
/// Because literal backslashes are preserved, escaping is idempotent rather than injective; keep
/// the underlying raw `&str` for equality checks, serialization, and protocol comparisons.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct SanitizedStr<'a>(pub &'a str);

impl fmt::Display for SanitizedStr<'_> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let mut unescaped_start = 0;
        for (idx, c) in self.0.char_indices() {
            if is_unsafe_display_char(c) {
                if unescaped_start < idx {
                    f.write_str(&self.0[unescaped_start..idx])?;
                }
                write!(f, "{}", c.escape_default())?;
                unescaped_start = idx + c.len_utf8();
            }
        }
        if unescaped_start < self.0.len() {
            f.write_str(&self.0[unescaped_start..])?;
        }
        Ok(())
    }
}

/// Macro to help build bluetooth fidl statuses.
/// No Args is a success
/// One Arg is the error type
/// Two Args is the error type & a description
#[macro_export]
macro_rules! bt_fidl_status {
    () => {
        fidl_fuchsia_bluetooth::Status { error: None }
    };

    ($error_code:ident) => {
        fidl_fuchsia_bluetooth::Status {
            error: Some(Box::new(fidl_fuchsia_bluetooth::Error {
                description: None,
                protocol_error_code: 0,
                error_code: fidl_fuchsia_bluetooth::ErrorCode::$error_code,
            })),
        }
    };

    ($error_code:ident, $description:expr) => {
        fidl_fuchsia_bluetooth::Status {
            error: Some(Box::new(fidl_fuchsia_bluetooth::Error {
                description: Some($description.to_string()),
                protocol_error_code: 0,
                error_code: fidl_fuchsia_bluetooth::ErrorCode::$error_code,
            })),
        }
    };
}

#[cfg(test)]
mod tests {
    use proptest::prelude::*;
    use std::fmt::Write as _;

    use super::*;

    struct FailingWriter {
        remaining_ok_writes: usize,
        buf: String,
    }

    impl fmt::Write for FailingWriter {
        fn write_str(&mut self, s: &str) -> fmt::Result {
            if self.remaining_ok_writes == 0 {
                return Err(fmt::Error);
            }
            self.remaining_ok_writes -= 1;
            self.buf.push_str(s);
            Ok(())
        }
    }

    #[test]
    fn sanitized_str_preserves_benign_text() {
        let cases = [
            "",
            "plain-device_123",
            "spaces and punctuation: !@#$%^&*()[]{},.;:/?+-=",
            r#"Jürgen's "Pixel" Buds \ Pro"#,
            "Café résumé naïve",
            "Cafe\u{0301}",
            "日本語ヘッドホン",
            "سماعة رأس",
            "אוזניות",
            "👨‍👩‍👧‍👦 🏴‍☠️ 🚀",
        ];
        for input in cases {
            assert_eq!(SanitizedStr(input).to_string(), input);
        }
    }

    #[test]
    fn sanitized_str_escapes_all_c0_del_and_c1_controls() {
        for byte in 0u8..=u8::MAX {
            let c = char::from(byte);
            let input = c.to_string();
            let actual = SanitizedStr(&input).to_string();
            let expected = match byte {
                b'\t' => r"\t".to_string(),
                b'\r' => r"\r".to_string(),
                b'\n' => r"\n".to_string(),
                0x00..=0x1F | 0x7F | 0x80..=0x9F => format!(r"\u{{{:x}}}", byte),
                _ => input.clone(),
            };
            assert_eq!(actual, expected, "unexpected output for U+{byte:04X}");
        }
    }

    #[test]
    fn sanitized_str_escapes_unicode_separators_and_bidi_controls() {
        let escaped = [
            '\u{061C}', '\u{200E}', '\u{200F}', '\u{2028}', '\u{2029}', '\u{202A}', '\u{202B}',
            '\u{202C}', '\u{202D}', '\u{202E}', '\u{2066}', '\u{2067}', '\u{2068}', '\u{2069}',
        ];
        for c in escaped {
            let input = c.to_string();
            let expected = format!(r"\u{{{:x}}}", c as u32);
            assert_eq!(
                SanitizedStr(&input).to_string(),
                expected,
                "expected U+{:04X} escaped",
                c as u32
            );
        }

        // Immediate neighboring scalar values remain unescaped.
        let preserved = [
            '\u{00A0}', '\u{061B}', '\u{061D}', '\u{200D}', '\u{2010}', '\u{2027}', '\u{202F}',
            '\u{2065}', '\u{206A}',
        ];
        for c in preserved {
            let input = c.to_string();
            assert_eq!(
                SanitizedStr(&input).to_string(),
                input,
                "expected U+{:04X} preserved",
                c as u32
            );
        }
    }

    #[test]
    fn sanitized_str_neutralizes_ansi_log_and_bidi_payloads() {
        let cases = [
            ("ok\r\n[INFO] forged", r"ok\r\n[INFO] forged"),
            ("a\nb\rc\td\0e", r"a\nb\rc\td\u{0}e"),
            ("v\x07w\x08x\x0by\x0cz\x7f", r"v\u{7}w\u{8}x\u{b}y\u{c}z\u{7f}"),
            ("\x1b[31mred\x1b[0m", r"\u{1b}[31mred\u{1b}[0m"),
            ("\x1b]0;title\x07", r"\u{1b}]0;title\u{7}"),
            ("\x1b]52;c;YWJj\x1b\\", r"\u{1b}]52;c;YWJj\u{1b}\"),
            (
                "line1\u{0085}line2\u{009b}2J\u{009d}0;x\u{009c}",
                r"line1\u{85}line2\u{9b}2J\u{9d}0;x\u{9c}",
            ),
            ("a\u{2028}b\u{2029}c", r"a\u{2028}b\u{2029}c"),
            ("safe\u{202e}gnp.exe\u{202c}", r"safe\u{202e}gnp.exe\u{202c}"),
            ("\u{2066}rtl\u{2069}", r"\u{2066}rtl\u{2069}"),
        ];
        for (input, expected) in cases {
            assert_eq!(SanitizedStr(input).to_string(), expected);
        }
    }

    #[test]
    fn sanitized_str_handles_boundaries_and_multibyte_utf8() {
        assert_eq!(SanitizedStr("\n").to_string(), r"\n");
        assert_eq!(SanitizedStr("\n\r\x1b").to_string(), r"\n\r\u{1b}");
        assert_eq!(SanitizedStr("\u{061c}abc").to_string(), r"\u{61c}abc");
        assert_eq!(SanitizedStr("abc\x1b").to_string(), r"abc\u{1b}");
        assert_eq!(SanitizedStr("🚀\u{2029}").to_string(), r"🚀\u{2029}");
        assert_eq!(SanitizedStr("🚀\u{2029}🎧").to_string(), r"🚀\u{2029}🎧");
        assert_eq!(SanitizedStr("café\u{009b}日\u{202e}本").to_string(), r"café\u{9b}日\u{202e}本");
    }

    #[test]
    fn sanitized_str_is_idempotent_and_preserves_literal_escapes() {
        let literal = r"foo\nbar\u{1b}[31m";
        assert_eq!(SanitizedStr(literal).to_string(), literal);

        let dirty = "foo\nbar\x1b[31m\u{009b}2J\u{202e}baz";
        let once = SanitizedStr(dirty).to_string();
        let twice = SanitizedStr(&once).to_string();
        assert_eq!(once, twice);
    }

    #[test]
    fn sanitized_str_propagates_formatter_errors() {
        let input = "ab\ncd\x1bef";
        let expected = r"ab\ncd\u{1b}ef";
        let mut succeeded_at = None;
        for limit in 0..32 {
            let mut writer = FailingWriter { remaining_ok_writes: limit, buf: String::new() };
            match write!(writer, "{}", SanitizedStr(input)) {
                Ok(()) => {
                    assert_eq!(writer.buf, expected);
                    succeeded_at = Some(limit);
                    break;
                }
                Err(fmt::Error) => {}
            }
        }
        assert!(
            succeeded_at.is_some_and(|n| n >= 5),
            "expected multiple writes before success: {succeeded_at:?}"
        );
    }

    proptest! {
        #[test]
        fn sanitized_str_invariants(input in "(?s:.*)") {
            let out = SanitizedStr(&input).to_string();
            prop_assert!(!out.chars().any(is_unsafe_display_char));
            prop_assert_eq!(SanitizedStr(&out).to_string(), out.clone());
            if !input.chars().any(is_unsafe_display_char) {
                prop_assert_eq!(out, input);
            }
        }
    }
}
