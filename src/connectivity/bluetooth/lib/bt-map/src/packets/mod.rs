// Copyright 2023 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

use chrono::{DateTime, FixedOffset, NaiveDateTime};
use log::debug;
use objects::ObexObjectError as Error;
use std::fmt;
use std::str::FromStr;

pub mod bmessage;
pub mod event_report;
pub mod messages_listing;

/// ISO 8601 basic local time format (`YYYYMMDDTHHMMSS`) used in MAP XML `datetime` attributes.
const ISO_8601_TIME_FORMAT: &str = "%Y%m%dT%H%M%S";
const ISO_8601_OFFSET_TIME_FORMAT: &str = "%Y%m%dT%H%M%S%z";

/// MAP timestamp per MAP v1.4.2 Section 3.1.10.
///
/// `PartialEq` and `Hash` follow `chrono::DateTime<FixedOffset>` semantics: two `Offset`
/// timestamps compare equal if they represent the same UTC instant, even if their timezone
/// offsets (and thus serialized XML strings) differ. `Local` only equals `Local` with the same
/// wall-clock date and time.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum MapTimestamp {
    /// Local time without a timezone offset (`YYYYMMDDTHHMMSS`).
    Local(NaiveDateTime),
    /// Local time with a UTC offset (`YYYYMMDDTHHMMSS±HHMM`).
    Offset(DateTime<FixedOffset>),
}

impl MapTimestamp {
    const DATE_LEN: usize = "YYYYMMDD".len();
    const TIME_LEN: usize = "HHMMSS".len();
    const LOCAL_LEN: usize = "YYYYMMDDTHHMMSS".len();
    const OFFSET_LEN: usize = "YYYYMMDDTHHMMSS+HHMM".len();
}

impl FromStr for MapTimestamp {
    type Err = Error;

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        // Chrono accepts lenient ISO 8601 variants (whitespace, colon-separated offsets),
        // so validate the exact MAP v1.4.2 Section 3.1.10 ASCII layout before parsing.
        if !s.is_ascii() {
            return Err(Error::invalid_data(s));
        }
        let Some((date, time_and_offset)) = s.split_once('T') else {
            return Err(Error::invalid_data(s));
        };
        let is_digits = |part: &str| part.bytes().all(|b| b.is_ascii_digit());
        if date.len() != Self::DATE_LEN || !is_digits(date) {
            return Err(Error::invalid_data(s));
        }
        match s.len() {
            Self::LOCAL_LEN if is_digits(time_and_offset) => {
                NaiveDateTime::parse_from_str(s, ISO_8601_TIME_FORMAT)
                    .map(Self::Local)
                    .map_err(|_| Error::invalid_data(s))
            }
            Self::OFFSET_LEN => {
                let (time, offset) = time_and_offset.split_at(Self::TIME_LEN);
                let valid_offset = offset.strip_prefix(['+', '-']).is_some_and(is_digits);
                if !is_digits(time) || !valid_offset {
                    return Err(Error::invalid_data(s));
                }
                DateTime::parse_from_str(s, ISO_8601_OFFSET_TIME_FORMAT)
                    .map(Self::Offset)
                    .map_err(|_| Error::invalid_data(s))
            }
            _ => Err(Error::invalid_data(s)),
        }
    }
}

impl fmt::Display for MapTimestamp {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Local(dt) => write!(f, "{}", dt.format(ISO_8601_TIME_FORMAT)),
            Self::Offset(dt) => write!(f, "{}", dt.format(ISO_8601_OFFSET_TIME_FORMAT)),
        }
    }
}

/// Some string values have byte data length limit.
/// We truncate the strings to fit that limit if necessary.
pub(crate) fn truncate_string(value: &String, max_len: usize) -> String {
    let mut v = value.clone();
    if v.len() <= max_len {
        return v;
    }

    let l = v.floor_char_boundary(max_len);
    v.truncate(l);

    debug!("truncated string value from length {} to {}", value.len(), v.len());
    v
}

// Converts the "yes" / "no" values to corresponding boolean.
pub(crate) fn str_to_bool(val: &str) -> Result<bool, Error> {
    match val {
        "yes" => Ok(true),
        "no" => Ok(false),
        val => Err(Error::invalid_data(val)),
    }
}

pub(crate) fn bool_to_string(val: bool) -> String {
    if val { "yes".to_string() } else { "no".to_string() }
}

/// Maximum number of hexadecimal digits in a MAP message handle (MAP v1.4.2 Sections 3.1.1 and
/// 3.1.6.1).
const MAX_HANDLE_LEN: usize = 16;

/// Parses a MAP hexadecimal message handle (1 to 16 hex digits; leading zeros permitted per
/// MAP v1.4.2 Sections 3.1.1 and 3.1.6.1).
pub(crate) fn parse_handle(val: &str) -> Result<u64, Error> {
    if val.is_empty() || val.len() > MAX_HANDLE_LEN || !val.bytes().all(|b| b.is_ascii_hexdigit()) {
        return Err(Error::invalid_data(val));
    }
    u64::from_str_radix(val, 16).map_err(Error::invalid_data)
}

#[cfg(test)]
mod tests {
    use super::*;
    use chrono::NaiveDate;

    #[fuchsia::test]
    fn map_timestamp_parses_and_formats_local_and_offset() {
        let local_naive =
            NaiveDate::from_ymd_opt(2026, 1, 2).unwrap().and_hms_opt(3, 4, 5).unwrap();
        let local = MapTimestamp::from_str("20260102T030405").expect("valid local");
        assert_eq!(local, MapTimestamp::Local(local_naive));
        assert_eq!(local.to_string(), "20260102T030405");

        let pos = MapTimestamp::from_str("20260102T030405+0530").expect("valid +0530");
        assert_eq!(pos.to_string(), "20260102T030405+0530");
        assert_eq!(
            pos,
            MapTimestamp::Offset(
                local_naive
                    .and_local_timezone(FixedOffset::east_opt(5 * 3600 + 30 * 60).unwrap())
                    .unwrap()
            )
        );

        let neg = MapTimestamp::from_str("20110221T130510-0800").expect("valid -0800");
        assert_eq!(neg.to_string(), "20110221T130510-0800");
        assert!(
            matches!(neg, MapTimestamp::Offset(dt) if dt.offset().local_minus_utc() == -8 * 3600)
        );

        let neg_zero = MapTimestamp::from_str("20260102T030405-0000").expect("valid -0000");
        assert!(matches!(neg_zero, MapTimestamp::Offset(dt) if dt.offset().local_minus_utc() == 0));
        assert_eq!(neg_zero.to_string(), "20260102T030405+0000");

        let max_offset = MapTimestamp::from_str("20260102T030405+2359").expect("valid +2359");
        assert_eq!(max_offset.to_string(), "20260102T030405+2359");

        assert_ne!(local, MapTimestamp::from_str("20260102T030405+0000").expect("valid +0000"));
    }

    #[fuchsia::test]
    fn map_timestamp_rejects_invalid_formats() {
        for invalid in [
            "",
            "20260102T030405Z",
            "20260102t030405",
            "2026012T030405",
            "20261302T030405",
            "2026010aT030405",
            "20260102T03040a",
            "20260102 030405",
            "20260102T030405 ",
            "20260102T03040a+0000",
            "20260102T030405+05:30",
            "20260102T030405+05:3",
            "20260102T030405+053",
            "20260102T030405+2400",
            "20260102T030405-2400",
            "20260102T030405+2500",
            "20260102T030405+0560",
            "20260102T030405*0000",
            "20260102T030405+0000extra",
            "20260102T030405\u{00e9}",
        ] {
            assert!(
                matches!(MapTimestamp::from_str(invalid), Err(Error::InvalidData(_))),
                "expected error for {invalid:?}"
            );
        }
    }

    #[fuchsia::test]
    fn parse_handle_valid_and_invalid() {
        for (input, expected) in [
            ("0", 0),
            ("1", 1),
            ("0000000000000001", 1),
            ("20000100001", 0x20000100001),
            ("aBcDeF0123456789", 0xabcdef0123456789),
            ("ffffffffffffffff", u64::MAX),
        ] {
            assert_eq!(parse_handle(input).expect("valid handle"), expected);
        }

        for bad in [
            "",
            "+1234",
            "-1234",
            " 1234",
            "0x1234",
            "not-hex",
            "00000000000000001",
            "1234567890abcdef0",
        ] {
            assert!(
                matches!(parse_handle(bad), Err(Error::InvalidData(_))),
                "expected error for handle {bad:?}"
            );
        }
    }
}
