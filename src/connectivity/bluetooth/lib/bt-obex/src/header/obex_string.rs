// Copyright 2023 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

use std::fmt;

use crate::error::PacketError;

/// Represents the String type that is sent/received in an OBEX packet.
/// Encoded as null-terminated UTF-16 text.
/// Defined in OBEX 1.5. Section 2.1.
#[derive(Clone, Debug, Default, Eq, Hash, Ord, PartialEq, PartialOrd)]
pub struct ObexString(pub String);

impl ObexString {
    pub fn as_str(&self) -> &str {
        self.0.as_str()
    }

    pub(crate) fn len(&self) -> usize {
        // UTF-16BE code units plus the 2-byte null terminator.
        (self.0.encode_utf16().count() + 1) * 2
    }

    pub(crate) fn to_be_bytes(&self) -> Vec<u8> {
        self.0
            .encode_utf16()
            .chain([0]) // Add the null terminator
            .map(|v| v.to_be_bytes())
            .flatten()
            .collect()
    }
}

impl From<String> for ObexString {
    fn from(src: String) -> ObexString {
        ObexString(src)
    }
}

impl From<&str> for ObexString {
    fn from(src: &str) -> ObexString {
        ObexString(src.to_string())
    }
}

impl TryFrom<&[u8]> for ObexString {
    type Error = PacketError;

    fn try_from(src: &[u8]) -> Result<Self, Self::Error> {
        if src.len() == 0 {
            return Ok(Self(String::new()));
        }
        // OBEX 1.5 Section 2.1: Unicode text is encoded as 2-byte UTF-16BE code units.
        if src.len() % 2 != 0 {
            return Err(PacketError::DataLength);
        }

        let unicode_array = src
            .chunks_exact(2)
            .into_iter()
            .map(|a| u16::from_be_bytes([a[0], a[1]]))
            .collect::<Vec<u16>>();
        let mut text = String::from_utf16(&unicode_array).map_err(PacketError::external)?;
        // OBEX Strings are represented as null terminated Unicode text. See OBEX 1.5 Section 2.1.
        if !text.ends_with('\0') {
            return Err(PacketError::data("text missing null terminator"));
        }

        let _ = text.pop();
        Ok(Self(text))
    }
}

impl AsRef<str> for ObexString {
    fn as_ref(&self) -> &str {
        self.as_str()
    }
}

impl fmt::Display for ObexString {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    use assert_matches::assert_matches;

    fn expect_strings_equal(s1: ObexString, s2: String) {
        assert_eq!(s1.0, s2);
    }

    #[fuchsia::test]
    fn obex_string_len_matches_encoded_bytes() {
        for s in ["", "hello", "😀"] {
            let obex_str = ObexString::from(s);
            assert_eq!(obex_str.len(), obex_str.to_be_bytes().len());
        }
    }

    #[fuchsia::test]
    fn obex_string_from_bytes() {
        // Empty buf
        let converted = ObexString::try_from(&[][..]).expect("can convert to String");
        expect_strings_equal(converted, "".to_string());

        // Just a null terminator.
        let buf = [0x00, 0x00];
        let converted = ObexString::try_from(&buf[..]).expect("can convert to String");
        expect_strings_equal(converted, "".to_string());

        // "hello"
        let buf = [0x00, 0x68, 0x00, 0x65, 0x00, 0x6c, 0x00, 0x6c, 0x00, 0x6f, 0x00, 0x00];
        let converted = ObexString::try_from(&buf[..]).expect("can convert to String");
        expect_strings_equal(converted, "hello".to_string());

        // "bob" with two null terminators - only last is removed.
        let buf = [0x00, 0x62, 0x00, 0x6f, 0x00, 0x62, 0x00, 0x00, 0x00, 0x00];
        let converted = ObexString::try_from(&buf[..]).expect("can convert to String");
        expect_strings_equal(converted, "bob\0".to_string());
    }

    #[fuchsia::test]
    fn obex_string_missing_terminator_is_error() {
        // `foo.txt` with no null terminator.
        let buf =
            [0x00, 0x66, 0x00, 0x6f, 0x00, 0x6f, 0x00, 0x2e, 0x00, 0x74, 0x00, 0x78, 0x00, 0x74];
        let converted = ObexString::try_from(&buf[..]);
        assert_matches!(converted, Err(PacketError::Data(_)));
    }

    #[fuchsia::test]
    fn obex_string_invalid_utf16_is_error() {
        // Invalid utf-16 bytes.
        let buf =
            [0xd8, 0x34, 0xdd, 0x1e, 0x00, 0x6d, 0x00, 0x75, 0xd8, 0x00, 0x00, 0x69, 0x00, 0x63];
        let converted = ObexString::try_from(&buf[..]);
        assert_matches!(converted, Err(PacketError::Other(_)));
    }

    #[fuchsia::test]
    fn obex_string_str_accessors_and_display() {
        let s = ObexString::from("hello");
        assert_eq!(s.as_str(), "hello");
        assert_eq!(s.as_ref(), "hello");
        assert_eq!(format!("{s}"), "hello");
        assert_eq!(s.to_string(), "hello");
    }

    #[fuchsia::test]
    fn obex_string_odd_byte_length_is_error() {
        let buf = [0x00, 0x61, 0x00];
        let converted = ObexString::try_from(&buf[..]);
        assert_matches!(converted, Err(PacketError::DataLength));

        // Null-terminated `"a\0"` followed by a trailing odd byte must fail rather than truncate.
        let trailing_odd = [0x00, 0x61, 0x00, 0x00, 0xff];
        assert_matches!(ObexString::try_from(&trailing_odd[..]), Err(PacketError::DataLength));
    }
}
