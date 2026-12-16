// Copyright 2026 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

/// Wraps a binary string that may contain non-UTF-8 bytes for formatting.
/// Invalid bytes are formatted as `\u{FFFFD}`.
pub fn from_utf8_lossy(bytes: &[u8]) -> LossyUtf8<'_> {
    LossyUtf8(bytes)
}

pub struct LossyUtf8<'a>(&'a [u8]);

impl core::fmt::Display for LossyUtf8<'_> {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        let mut bytes = self.0;
        while !bytes.is_empty() {
            match core::str::from_utf8(bytes) {
                Ok(s) => {
                    f.write_str(s)?;
                    break;
                }
                Err(err) => {
                    let (valid, rest) = bytes.split_at(err.valid_up_to());
                    if !valid.is_empty() {
                        // SAFETY: `valid` was verified by `from_utf8`.
                        let s = unsafe { core::str::from_utf8_unchecked(valid) };
                        f.write_str(s)?;
                    }
                    f.write_str("\u{FFFD}")?;
                    match err.error_len() {
                        Some(len) => bytes = &rest[len..],
                        None => break,
                    }
                }
            }
        }
        Ok(())
    }
}

impl core::fmt::Debug for LossyUtf8<'_> {
    /// Prints the string quoted and escaped as `str`'s `Debug` does, with each invalid sequence
    /// printed as `\u{FFFD}`.
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        use core::fmt::Write;
        f.write_char('"')?;
        for chunk in self.0.utf8_chunks() {
            for c in chunk.valid().chars() {
                if c == '\'' {
                    f.write_char('\'')?;
                } else {
                    write!(f, "{}", c.escape_debug())?;
                }
            }
            if !chunk.invalid().is_empty() {
                f.write_char('\u{FFFD}')?;
            }
        }
        f.write_char('"')
    }
}

#[cfg(test)]
mod tests {
    use std::format;

    use super::*;

    #[test]
    fn debug_formatting() {
        assert_eq!(format!("{:?}", from_utf8_lossy(b"")), r#""""#);
        assert_eq!(format!("{:?}", from_utf8_lossy(b"abc")), r#""abc""#);
        assert_eq!(format!("{:?}", from_utf8_lossy(b"it's")), r#""it's""#);
        assert_eq!(
            format!("{:?}", from_utf8_lossy(b"a\nb\tc\rd\\e\"f\0g")),
            r#""a\nb\tc\rd\\e\"f\0g""#
        );
        assert_eq!(format!("{:?}", from_utf8_lossy(b"\x1b\x7f")), r#""\u{1b}\u{7f}""#);
        assert_eq!(format!("{:?}", from_utf8_lossy(b"a\xffb")), "\"a\u{FFFD}b\"");
        assert_eq!(format!("{:?}", from_utf8_lossy(b"\xff\xfe")), "\"\u{FFFD}\u{FFFD}\"");
        assert_eq!(format!("{:?}", from_utf8_lossy(b"a\xf0\x9f\x92b")), "\"a\u{FFFD}b\"");
    }
}
