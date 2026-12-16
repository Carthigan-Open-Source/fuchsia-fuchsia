// Copyright 2026 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

use diagnostics_log_encoding::RawSeverity;
use diagnostics_log_types::Severity;
use starnix_uapi::errors::Errno;
use starnix_uapi::{errno, error};
use std::borrow::Cow;
use std::{mem, str};
use zerocopy::{FromBytes, Immutable, IntoBytes, KnownLayout};

/// Header for Android log messages sent to `/dev/socket/logdw`.
#[repr(C, packed)]
#[derive(FromBytes, Immutable, KnownLayout, Debug, Clone, Copy, PartialEq, Eq)]
pub struct AndroidLogHeader {
    pub id: u8,
    pub tid: u16,
    pub time_secs: u32,
    pub time_nsecs: u32,
}

// Android log buffer IDs (`log_id_t` in AOSP `android/log.h`).
pub const LOG_ID_MAIN: u8 = 0;
pub const LOG_ID_RADIO: u8 = 1;
pub const LOG_ID_EVENTS: u8 = 2;
pub const LOG_ID_SYSTEM: u8 = 3;
pub const LOG_ID_CRASH: u8 = 4;
pub const LOG_ID_STATS: u8 = 5;
pub const LOG_ID_SECURITY: u8 = 6;
pub const LOG_ID_KERNEL: u8 = 7;

// Android log priorities (`android_LogPriority` in AOSP `android/log.h`).
pub const ANDROID_LOG_UNKNOWN: u8 = 0;
pub const ANDROID_LOG_DEFAULT: u8 = 1;
pub const ANDROID_LOG_VERBOSE: u8 = 2;
pub const ANDROID_LOG_DEBUG: u8 = 3;
pub const ANDROID_LOG_INFO: u8 = 4;
pub const ANDROID_LOG_WARN: u8 = 5;
pub const ANDROID_LOG_ERROR: u8 = 6;
pub const ANDROID_LOG_FATAL: u8 = 7;

/// Header for Android log messages read from `/dev/socket/logdr` (`logger_entry` v4).
#[repr(C, packed)]
#[derive(FromBytes, IntoBytes, Immutable, KnownLayout, Debug, Clone, Copy, PartialEq, Eq)]
pub struct AndroidLoggerEntry {
    pub len: u16,
    pub hdr_size: u16,
    pub pid: i32,
    pub tid: u32,
    pub sec: u32,
    pub nsec: u32,
    pub lid: u32,
    pub uid: u32,
}

/// Splits a `/dev/socket/logd` framework command line, respecting double quotes and backslash
/// escapes.
pub fn parse_framework_args(cmd: &str) -> Vec<String> {
    let mut args = Vec::new();
    let mut current = String::new();
    let mut in_quote = false;
    let mut chars = cmd.chars();
    let mut has_token = false;

    while let Some(c) = chars.next() {
        if c == '\\' {
            if let Some(next_c) = chars.next() {
                current.push(next_c);
                has_token = true;
            }
        } else if c == '"' {
            in_quote = !in_quote;
            has_token = true;
        } else if c.is_ascii_whitespace() && !in_quote {
            if has_token {
                args.push(mem::take(&mut current));
                has_token = false;
            }
        } else {
            current.push(c);
            has_token = true;
        }
    }
    if has_token {
        args.push(current);
    }
    args
}

/// Mode requested by an Android log reader client.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum LogdrMode {
    DumpAndClose,
    Stream,
}

/// A parsed request sent from an Android log reader to `/dev/socket/logdr`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LogdrRequest {
    pub mode: LogdrMode,
    pub lids: Vec<u8>,
    pub tail: Option<u32>,
    pub pid: Option<u32>,
    /// Inclusive start timestamp `(seconds, nanoseconds)` parsed from `start=<sec>.<frac>`.
    pub start: Option<(u32, u32)>,
}

/// Parses an AOSP `logd` `<sec>.<frac>` timestamp where `<frac>` is 1 to 9 decimal digits of
/// fractional seconds (e.g. `123.456` -> `(123, 456_000_000)` and `123.000000456` -> `(123, 456)`).
fn parse_start_timestamp(raw: &str) -> Result<(u32, u32), Errno> {
    let (sec_str, frac_str) = raw.split_once('.').ok_or_else(|| errno!(EINVAL))?;
    if sec_str.is_empty()
        || !sec_str.bytes().all(|b| b.is_ascii_digit())
        || frac_str.is_empty()
        || frac_str.len() > 9
        || !frac_str.bytes().all(|b| b.is_ascii_digit())
    {
        return error!(EINVAL);
    }
    let sec = sec_str.parse::<u32>().map_err(|_| errno!(EINVAL))?;
    let frac = frac_str.parse::<u32>().map_err(|_| errno!(EINVAL))?;
    let scale = 10u32.pow(9 - frac_str.len() as u32);
    Ok((sec, frac * scale))
}

/// Returns the prefix of `bytes` up to (and excluding) the first NUL terminator.
fn truncate_at_nul(bytes: &[u8]) -> &[u8] {
    match bytes.iter().position(|&b| b == 0) {
        Some(pos) => &bytes[..pos],
        None => bytes,
    }
}

impl LogdrRequest {
    pub fn parse(cmd: &[u8]) -> Result<Self, Errno> {
        let cmd_str = str::from_utf8(truncate_at_nul(cmd)).map_err(|_| errno!(EINVAL))?;
        let mut tokens = cmd_str.trim().split_whitespace();
        let mode_str = tokens.next().ok_or_else(|| errno!(EINVAL))?;
        let mode = match mode_str {
            "dumpAndClose" => LogdrMode::DumpAndClose,
            "stream" => LogdrMode::Stream,
            _ => return error!(EINVAL),
        };

        let mut lids = Vec::new();
        let mut tail = None;
        let mut pid = None;
        let mut start = None;

        for token in tokens {
            if let Some(lids_str) = token.strip_prefix("lids=") {
                if lids_str.is_empty() {
                    return error!(EINVAL);
                }
                for id_str in lids_str.split(',') {
                    let id = id_str.parse::<u8>().map_err(|_| errno!(EINVAL))?;
                    if id > LOG_ID_KERNEL {
                        return error!(EINVAL);
                    }
                    lids.push(id);
                }
            } else if let Some(tail_str) = token.strip_prefix("tail=") {
                tail = Some(tail_str.parse::<u32>().map_err(|_| errno!(EINVAL))?);
            } else if let Some(pid_str) = token.strip_prefix("pid=") {
                pid = Some(pid_str.parse::<u32>().map_err(|_| errno!(EINVAL))?);
            } else if let Some(start_str) = token.strip_prefix("start=") {
                start = Some(parse_start_timestamp(start_str)?);
            }
        }

        Ok(Self { mode, lids, tail, pid, start })
    }
}

/// Maps an Android log priority (`ANDROID_LOG_*`) to a Fuchsia [`RawSeverity`].
pub fn android_priority_to_severity(priority: u8) -> RawSeverity {
    match priority {
        ANDROID_LOG_UNKNOWN | ANDROID_LOG_DEFAULT | ANDROID_LOG_INFO => {
            Severity::Info as RawSeverity
        }
        ANDROID_LOG_VERBOSE => Severity::Trace as RawSeverity,
        ANDROID_LOG_DEBUG => Severity::Debug as RawSeverity,
        ANDROID_LOG_WARN => Severity::Warn as RawSeverity,
        ANDROID_LOG_ERROR => Severity::Error as RawSeverity,
        ANDROID_LOG_FATAL => Severity::Fatal as RawSeverity,
        _ => Severity::Info as RawSeverity,
    }
}

/// Parses an Android text log datagram into its header, severity, tag, and message.
pub fn parse_android_log<'a>(
    bytes: &'a [u8],
) -> Result<(AndroidLogHeader, RawSeverity, Cow<'a, str>, Cow<'a, str>), Errno> {
    let (header, msg) = AndroidLogHeader::ref_from_prefix(bytes).map_err(|_| errno!(EINVAL))?;
    if msg.is_empty() {
        return error!(EINVAL);
    }
    let priority = msg[0];
    let rest = &msg[1..];
    let tag_bytes = truncate_at_nul(rest);
    let tag = String::from_utf8_lossy(tag_bytes);
    let message_bytes = if tag_bytes.len() < rest.len() {
        truncate_at_nul(&rest[tag_bytes.len() + 1..])
    } else {
        &[]
    };
    let message = String::from_utf8_lossy(message_bytes);

    Ok((*header, android_priority_to_severity(priority), tag, message))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[::fuchsia::test]
    fn test_parse_android_log() {
        let mut payload = Vec::new();
        payload.push(LOG_ID_MAIN);
        payload.extend_from_slice(&1234u16.to_le_bytes());
        payload.extend_from_slice(&100u32.to_le_bytes());
        payload.extend_from_slice(&200u32.to_le_bytes());
        payload.push(ANDROID_LOG_INFO);
        payload.extend_from_slice(b"TestTag\0");
        payload.extend_from_slice(b"Hello Android\0trailing\0");

        let (header, severity, tag, message) = parse_android_log(&payload).expect("parsed");
        assert_eq!(header.id, LOG_ID_MAIN);
        assert_eq!({ header.tid }, 1234);
        assert_eq!({ header.time_secs }, 100);
        assert_eq!({ header.time_nsecs }, 200);
        assert_eq!(severity, Severity::Info as RawSeverity);
        assert_eq!(tag, "TestTag");
        assert_eq!(message, "Hello Android");
    }

    #[::fuchsia::test]
    fn test_parse_android_log_severities() {
        for (prio, expected_sev) in [
            (ANDROID_LOG_VERBOSE, Severity::Trace as RawSeverity),
            (ANDROID_LOG_DEBUG, Severity::Debug as RawSeverity),
            (ANDROID_LOG_INFO, Severity::Info as RawSeverity),
            (ANDROID_LOG_WARN, Severity::Warn as RawSeverity),
            (ANDROID_LOG_ERROR, Severity::Error as RawSeverity),
            (ANDROID_LOG_FATAL, Severity::Fatal as RawSeverity),
        ] {
            let mut payload = Vec::new();
            payload.push(LOG_ID_MAIN);
            payload.extend_from_slice(&1u16.to_le_bytes());
            payload.extend_from_slice(&0u32.to_le_bytes());
            payload.extend_from_slice(&0u32.to_le_bytes());
            payload.push(prio);
            payload.extend_from_slice(b"Tag\0Msg\0");

            let (_, severity, _, _) = parse_android_log(&payload).expect("parsed");
            assert_eq!(severity, expected_sev);
        }
    }

    #[::fuchsia::test]
    fn test_parse_framework_args() {
        assert_eq!(
            parse_framework_args(r#"getEventTag name=foo format="(a|1),(b|3)" escaped=\"x\""#),
            vec!["getEventTag", "name=foo", "format=(a|1),(b|3)", "escaped=\"x\""]
        );
    }

    #[::fuchsia::test]
    fn test_parse_logdr_request() {
        let req = LogdrRequest::parse(b"dumpAndClose lids=0,1,2,3 tail=1000 pid=42\0\xffignored")
            .expect("parse dumpAndClose");
        assert_eq!(req.mode, LogdrMode::DumpAndClose);
        assert_eq!(req.lids, vec![0, 1, 2, 3]);
        assert_eq!(req.tail, Some(1000));
        assert_eq!(req.pid, Some(42));
        assert_eq!(req.start, None);

        // Fractional seconds scale by 10^(9 - len), matching AOSP `log_time::strptime` `%s.%q`.
        let req2 = LogdrRequest::parse(b"stream lids=0 start=123.456\0").expect("parse stream");
        assert_eq!(req2.mode, LogdrMode::Stream);
        assert_eq!(req2.lids, vec![0]);
        assert_eq!(req2.start, Some((123, 456_000_000)));
        assert_eq!(req2.tail, None);
        assert_eq!(req2.pid, None);

        let req3 = LogdrRequest::parse(b"stream start=123.000000456\0 ").expect("parse 9-digit");
        assert_eq!(req3.start, Some((123, 456)));

        // Interior NUL terminates the command before `pid=42`.
        let req4 = LogdrRequest::parse(b"dumpAndClose lids=0\0pid=42").expect("parse interior nul");
        assert_eq!(req4.lids, vec![0]);
        assert_eq!(req4.pid, None);

        // Malformed commands and filter arguments return EINVAL instead of failing open.
        for bad in [
            b"".as_slice(),
            b"\0dumpAndClose",
            b"invalid",
            b"stream lids=",
            b"stream lids=bad",
            b"stream lids=8",
            b"stream tail=bad",
            b"stream pid=bad",
            b"stream start=123",
            b"stream start=123.",
            b"stream start=.456",
            b"stream start=123.1234567890",
            b"stream start=123.abc",
            b"stream start=123.+1",
        ] {
            assert_eq!(LogdrRequest::parse(bad).unwrap_err(), errno!(EINVAL), "input={bad:?}");
        }
    }
}
