// Copyright 2026 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

//! AOSP `logcatd` (`-v threadtime -v usec -v printable -v uid -D`) record formatting and UTC clock
//! timestamp mapping.

use crate::logs::debuglog::KERNEL_IDENTITY;
use diagnostics_data::{Data, Logs, Severity};
use diagnostics_log_encoding::Header;
use std::io::Write;
use std::sync::OnceLock;
use std::time::{SystemTime, UNIX_EPOCH};
use zerocopy::little_endian::{U16, U32};
use zerocopy::{FromBytes, Immutable, KnownLayout, Unaligned};
use zx::BootInstant;

/// Byte length of the leading FXT header (8 bytes) plus boot timestamp (8 bytes) preceding
/// [`AndroidRawHeader`] in raw Android datagrams wrapped in Fuchsia FXT records.
const FXT_HEADER_AND_TIMESTAMP_LEN: usize = 16;

/// Fixed 20-byte payload header of a raw Android datagram wrapped in a Fuchsia FXT log record
/// (`Header::is_android_raw()`): `(pid, uid)` followed by the 11-byte Android `/dev/socket/logdw`
/// header and 1-byte priority.
#[repr(C)]
#[derive(FromBytes, Immutable, KnownLayout, Unaligned)]
struct AndroidRawHeader {
    pid: U32,
    uid: U32,
    lid: u8,
    tid: U16,
    sec: U32,
    nsec: U32,
    priority: u8,
}

// Android `log_id_t` names (matching AOSP `liblog/logger_name.cpp`).
const LOG_ID_NAMES: [&str; 8] =
    ["main", "radio", "events", "system", "crash", "stats", "security", "kernel"];
pub(super) const LOG_ID_MAIN: u8 = 0;
const LOG_ID_SYSTEM: u8 = 3;
const LOG_ID_KERNEL: u8 = 7;

/// Minimum tag column width in `logcat -v threadtime` (`%-8s`).
const MIN_TAG_WIDTH: usize = 8;

pub(super) const NANOS_PER_SECOND: i64 = 1_000_000_000;
const NANOS_PER_MICRO: i64 = 1_000;
const MAX_MICROS: u32 = 999_999;
pub(super) const SECONDS_PER_DAY: i64 = 86_400;

/// Tracks emitted Android log buffer dividers, matching AOSP `Logcat::PrintDividers(..., true)`
/// (`logcat -D`).
#[derive(Default)]
pub(super) struct DividerTracker {
    last_lid: Option<usize>,
    seen: [bool; LOG_ID_NAMES.len()],
}

impl DividerTracker {
    fn write_if_needed(&mut self, buf: &mut Vec<u8>, lid: u8) {
        let idx = if (lid as usize) < LOG_ID_NAMES.len() {
            lid as usize
        } else {
            // Matches `android_log_id_to_name`, which falls back to `LOG_ID_MAIN`.
            LOG_ID_MAIN as usize
        };
        if self.last_lid == Some(idx) {
            return;
        }
        let verb = if self.seen[idx] { "switch to" } else { "beginning of" };
        let name = LOG_ID_NAMES[idx];
        let _ = writeln!(buf, "--------- {verb} {name}");
        self.last_lid = Some(idx);
        self.seen[idx] = true;
    }
}

/// Converts epoch seconds (already shifted by any local timezone offset) to
/// `(month, day, hour, minute, second)` using Howard Hinnant's proleptic Gregorian
/// `civil_from_days` algorithm (avoids adding a calendar crate dependency).
fn epoch_secs_to_month_day_hms(epoch_secs: i64) -> (u32, u32, u32, u32, u32) {
    let days = epoch_secs.div_euclid(SECONDS_PER_DAY);
    let secs_of_day = epoch_secs.rem_euclid(SECONDS_PER_DAY) as u32;
    let hour = secs_of_day / 3600;
    let minute = (secs_of_day % 3600) / 60;
    let second = secs_of_day % 60;

    let z = days + 719_468;
    let doe = z.rem_euclid(146_097) as u64;
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let day = (doy - (153 * mp + 2) / 5 + 1) as u32;
    let month = if mp < 10 { mp + 3 } else { mp - 9 } as u32;
    (month, day, hour, minute, second)
}

fn split_timestamp_micros(ts_nanos: i64) -> (i64, u32) {
    let secs = ts_nanos.div_euclid(NANOS_PER_SECOND);
    let usec = (ts_nanos.rem_euclid(NANOS_PER_SECOND) / NANOS_PER_MICRO) as u32;
    (secs, usec)
}

fn utc_offset_nanos_from_clock(
    clock: &fuchsia_runtime::UtcClock,
    boot_now: BootInstant,
) -> Option<i64> {
    let details = clock.get_details().ok()?;
    if details.reference_to_synthetic.rate.synthetic_ticks == 0 {
        // Before Timekeeper starts the UTC clock, `SystemTime::now()` stays frozen at backstop
        // while `BootInstant::get()` advances. Advance from backstop with boot time so early-boot
        // Fuchsia timestamps progress monotonically and match Starnix's synthetic UTC clock.
        return Some(details.backstop.into_nanos());
    }
    let utc_now = details.reference_to_synthetic.apply(boot_now);
    Some(utc_now.into_nanos().saturating_sub(boot_now.into_nanos()))
}

/// Returns the current `CLOCK_REALTIME - CLOCK_BOOTTIME` offset in nanoseconds for mapping Fuchsia
/// boot timestamps to UTC wall-clock time.
pub(super) fn current_utc_offset_nanos() -> i64 {
    static UTC_CLOCK: OnceLock<Option<fuchsia_runtime::UtcClock>> = OnceLock::new();
    let boot_now = BootInstant::get();
    if let Some(clock) =
        UTC_CLOCK.get_or_init(|| fuchsia_runtime::duplicate_utc_clock_handle(zx::Rights::READ).ok())
        && let Some(offset) = utc_offset_nanos_from_clock(clock, boot_now)
    {
        return offset;
    }
    let utc_nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| i64::try_from(d.as_nanos()).unwrap_or(i64::MAX));
    utc_nanos.saturating_sub(boot_now.into_nanos())
}

/// Maps an AOSP `android_LogPriority` byte to its single-character code (matching
/// `filterPriToChar` in `liblog/logprint.cpp`).
fn android_priority_to_char(priority: u8) -> char {
    match priority {
        2 => 'V', // ANDROID_LOG_VERBOSE
        3 => 'D', // ANDROID_LOG_DEBUG
        4 => 'I', // ANDROID_LOG_INFO
        5 => 'W', // ANDROID_LOG_WARN
        6 => 'E', // ANDROID_LOG_ERROR
        7 => 'F', // ANDROID_LOG_FATAL
        8 => 'S', // ANDROID_LOG_SILENT
        _ => '?',
    }
}

fn severity_to_priority_char(severity: Severity) -> char {
    match severity {
        Severity::Trace => 'V',
        Severity::Debug => 'D',
        Severity::Info => 'I',
        Severity::Warn => 'W',
        Severity::Error => 'E',
        Severity::Fatal => 'F',
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum ColonHandling {
    Preserve,
    ReplaceWithUnderscore,
}

fn is_printable_passthrough(byte: u8, colons: ColonHandling) -> bool {
    ((byte >= 0x20 && byte != 0x7f && byte != b'\\') || byte == b'\t')
        && (colons != ColonHandling::ReplaceWithUnderscore || byte != b':')
}

/// Appends `bytes` to `buf` following AOSP `liblog`'s `convertPrintable` (`logcat -v printable`):
/// printable ASCII, `\t`, and valid UTF-8 sequences are copied verbatim; `\` and C control escapes
/// (`\a`, `\b`, `\n`, `\v`, `\f`, `\r`) use two-character backslash sequences; remaining control
/// characters (`< 0x20`, `0x7f`) and invalid UTF-8 bytes are formatted as `\xHH`.
///
/// With [`ColonHandling::ReplaceWithUnderscore`], `:` is replaced with `_` so Fuchsia
/// component/tag names do not confuse `logcat` parsers that split tags on `:`.
fn extend_printable(buf: &mut Vec<u8>, bytes: &[u8], colons: ColonHandling) {
    const C_ESCAPES: &[u8; 7] = b"abtnvfr";
    for chunk in bytes.utf8_chunks() {
        let valid = chunk.valid().as_bytes();
        let mut run_start = 0;
        for (i, &b) in valid.iter().enumerate() {
            if is_printable_passthrough(b, colons) {
                continue;
            }
            if i > run_start {
                buf.extend_from_slice(&valid[run_start..i]);
            }
            if colons == ColonHandling::ReplaceWithUnderscore && b == b':' {
                buf.push(b'_');
            } else if b == b'\\' {
                buf.extend_from_slice(b"\\\\");
            } else if (0x07..=0x0d).contains(&b) {
                buf.push(b'\\');
                buf.push(C_ESCAPES[(b - 0x07) as usize]);
            } else {
                let _ = write!(buf, "\\x{b:02X}");
            }
            run_start = i + 1;
        }
        if run_start < valid.len() {
            buf.extend_from_slice(&valid[run_start..]);
        }
        for &b in chunk.invalid() {
            let _ = write!(buf, "\\x{b:02X}");
        }
    }
}

/// Precomputed `logcat -v threadtime -v usec -v uid` prefix fields for a single log record.
struct LogLineHeader {
    month: u32,
    day: u32,
    hour: u32,
    minute: u32,
    second: u32,
    usec: u32,
    uid: u64,
    pid: u64,
    tid: u64,
    priority: char,
}

impl LogLineHeader {
    fn new(epoch_secs: i64, usec: u32, uid: u64, pid: u64, tid: u64, priority: char) -> Self {
        let (month, day, hour, minute, second) = epoch_secs_to_month_day_hms(epoch_secs);
        Self { month, day, hour, minute, second, usec, uid, pid, tid, priority }
    }

    /// Writes `MM-DD HH:MM:SS.uuuuuu %5d %5d %5d %c %-8s: ` matching `FORMAT_THREADTIME` with
    /// `usec_time_output` and `uid_output` in AOSP `liblog/logprint.cpp`.
    fn write_prefix(&self, buf: &mut Vec<u8>, write_tag: impl FnOnce(&mut Vec<u8>)) {
        let Self { month, day, hour, minute, second, usec, uid, pid, tid, priority } = *self;
        let _ = write!(
            buf,
            "{month:02}-{day:02} {hour:02}:{minute:02}:{second:02}.{usec:06} \
             {uid:5} {pid:5} {tid:5} {priority} "
        );
        let tag_start = buf.len();
        write_tag(buf);
        let tag_len = buf.len() - tag_start;
        if tag_len < MIN_TAG_WIDTH {
            buf.resize(buf.len() + (MIN_TAG_WIDTH - tag_len), b' ');
        }
        buf.extend_from_slice(b": ");
    }
}

fn write_fuchsia_tags(out: &mut Vec<u8>, log: &Data<Logs>) {
    let component = log.component_name();
    let tags = log.tags().map_or(&[][..], Vec::as_slice);
    let mut first = true;
    if !tags.iter().any(|t| t == component.as_ref()) {
        extend_printable(out, component.as_bytes(), ColonHandling::ReplaceWithUnderscore);
        first = false;
    }
    for tag in tags {
        if !first {
            out.push(b',');
        }
        extend_printable(out, tag.as_bytes(), ColonHandling::ReplaceWithUnderscore);
        first = false;
    }
}

fn write_source_location(buf: &mut Vec<u8>, log: &Data<Logs>) -> bool {
    let Some(file) = &log.metadata.file else {
        return false;
    };
    buf.push(b'[');
    extend_printable(buf, file.as_bytes(), ColonHandling::Preserve);
    if let Some(line) = log.metadata.line {
        let _ = write!(buf, ":{line}");
    }
    buf.push(b']');
    true
}

fn push_field_separator(buf: &mut Vec<u8>, wrote_any: bool) {
    if wrote_any && !buf.ends_with(b" ") {
        buf.push(b' ');
    }
}

/// Formats a structured Fuchsia `Data<Logs>` record into `buf` in AOSP `logcatd` format, emitting
/// a buffer divider when the buffer changes and repeating the full prefix on each line of a
/// multi-line message.
pub(super) fn format_log_into(
    buf: &mut Vec<u8>,
    log: &Data<Logs>,
    utc_offset_nanos: i64,
    tz_offset_secs: i64,
    dividers: &mut DividerTracker,
) {
    let lid = if log.moniker == KERNEL_IDENTITY.moniker { LOG_ID_KERNEL } else { LOG_ID_SYSTEM };
    dividers.write_if_needed(buf, lid);

    let (epoch_secs, usec) = split_timestamp_micros(
        log.metadata.timestamp.into_nanos().saturating_add(utc_offset_nanos),
    );
    let header = LogLineHeader::new(
        epoch_secs.saturating_add(tz_offset_secs),
        usec,
        0,
        log.pid().unwrap_or(0),
        log.tid().unwrap_or(0),
        severity_to_priority_char(log.severity()),
    );

    let mut msg = log.msg().unwrap_or("");
    // Truncate at embedded NUL bytes present in some klog/driver records.
    if let Some(nul) = msg.find('\0') {
        msg = &msg[..nul];
    }
    let msg = msg.strip_suffix('\n').unwrap_or(msg);

    let mut is_first = true;
    let mut lines = msg.split('\n').peekable();
    while let Some(line) = lines.next() {
        let is_last = lines.peek().is_none();
        header.write_prefix(buf, |out| write_fuchsia_tags(out, log));

        let mut wrote_any = false;
        if is_first && write_source_location(buf, log) {
            wrote_any = true;
        }
        if !line.is_empty() {
            push_field_separator(buf, wrote_any);
            extend_printable(buf, line.as_bytes(), ColonHandling::Preserve);
            wrote_any = true;
        }
        if is_last {
            for key_str in log.payload_keys_strings() {
                push_field_separator(buf, wrote_any);
                extend_printable(buf, key_str.as_bytes(), ColonHandling::Preserve);
                wrote_any = true;
            }
            if let Some(dropped) = log.dropped_logs().filter(|&n| n != 0) {
                push_field_separator(buf, wrote_any);
                let _ = write!(buf, "[dropped={dropped}]");
                wrote_any = true;
            }
            if let Some(rolled) = log.rolled_out_logs().filter(|&n| n != 0) {
                push_field_separator(buf, wrote_any);
                let _ = write!(buf, "[rolled={rolled}]");
            }
        }
        buf.push(b'\n');
        is_first = false;
    }
}

/// Fast path that formats a raw Android datagram wrapped in a Fuchsia FXT wire record
/// (`Header::is_android_raw() == true`) directly into AOSP `logcatd` format without allocating an
/// intermediate `Data<Logs>`.
///
/// Silently skips malformed or truncated records.
pub(super) fn format_android_raw_into(
    buf: &mut Vec<u8>,
    header: Header,
    data: &[u8],
    rolled: u64,
    tz_offset_secs: i64,
    dividers: &mut DividerTracker,
) {
    let pad_len = header.android_pad_len() as usize;
    let Some(payload) =
        data.len().checked_sub(pad_len).and_then(|end| data.get(FXT_HEADER_AND_TIMESTAMP_LEN..end))
    else {
        return;
    };
    let Ok((raw_header, text)) = AndroidRawHeader::read_from_prefix(payload) else {
        return;
    };

    let usec = (raw_header.nsec.get() / NANOS_PER_MICRO as u32).min(MAX_MICROS);
    let priority = android_priority_to_char(raw_header.priority);

    let tag_end = text.iter().position(|&b| b == 0).unwrap_or(text.len());
    let tag_bytes = &text[..tag_end];
    let msg_bytes = if tag_end < text.len() {
        let after_tag = &text[tag_end + 1..];
        let msg_end = after_tag.iter().position(|&b| b == 0).unwrap_or(after_tag.len());
        &after_tag[..msg_end]
    } else {
        &[]
    };
    let msg_bytes = msg_bytes.strip_suffix(b"\n").unwrap_or(msg_bytes);

    dividers.write_if_needed(buf, raw_header.lid);
    let line_header = LogLineHeader::new(
        i64::from(raw_header.sec.get()).saturating_add(tz_offset_secs),
        usec,
        u64::from(raw_header.uid.get()),
        u64::from(raw_header.pid.get()),
        u64::from(raw_header.tid.get()),
        priority,
    );
    let mut lines = msg_bytes.split(|&b| b == b'\n').peekable();
    while let Some(line) = lines.next() {
        let is_last = lines.peek().is_none();
        line_header
            .write_prefix(buf, |out| extend_printable(out, tag_bytes, ColonHandling::Preserve));
        extend_printable(buf, line, ColonHandling::Preserve);
        if is_last && rolled != 0 {
            push_field_separator(buf, !line.is_empty());
            let _ = write!(buf, "[rolled={rolled}]");
        }
        buf.push(b'\n');
    }
}

#[cfg(test)]
/// `2026-09-24T04:34:52Z` in Unix epoch seconds.
pub(super) const SAMPLE_EPOCH_SEC: u32 = 1_790_224_492;

#[cfg(test)]
pub(super) struct TestAndroidRecord<'a> {
    pub(super) boot_ts_nanos: i64,
    pub(super) lid: u8,
    pub(super) uid: u32,
    pub(super) pid: u32,
    pub(super) tid: u16,
    pub(super) sec: u32,
    pub(super) nsec: u32,
    pub(super) priority: u8,
    pub(super) text: &'a [u8],
}

#[cfg(test)]
impl TestAndroidRecord<'_> {
    pub(super) fn build(self) -> (Header, Vec<u8>) {
        let severity = match self.priority {
            2 => Severity::Trace,
            3 => Severity::Debug,
            4 => Severity::Info,
            5 => Severity::Warn,
            6 => Severity::Error,
            _ => Severity::Fatal,
        };
        let mut datagram = Vec::with_capacity(12 + self.text.len());
        datagram.push(self.lid);
        datagram.extend_from_slice(&self.tid.to_le_bytes());
        datagram.extend_from_slice(&self.sec.to_le_bytes());
        datagram.extend_from_slice(&self.nsec.to_le_bytes());
        datagram.push(self.priority);
        datagram.extend_from_slice(self.text);

        let unpadded_len = FXT_HEADER_AND_TIMESTAMP_LEN + 8 + datagram.len();
        let total_len = (unpadded_len + 7) & !7;
        let pad_len = total_len - unpadded_len;

        let mut header = Header(0);
        header.set_type(diagnostics_log_encoding::TRACING_FORMAT_LOG_RECORD_TYPE);
        header.set_size_words((total_len / 8) as u16);
        header.set_android_raw(true);
        header.set_android_pad_len(pad_len as u8);
        header.set_severity(severity as u8);

        let mut data = Vec::with_capacity(total_len);
        data.extend_from_slice(&header.0.to_le_bytes());
        data.extend_from_slice(&self.boot_ts_nanos.to_le_bytes());
        data.extend_from_slice(&self.pid.to_le_bytes());
        data.extend_from_slice(&self.uid.to_le_bytes());
        data.extend_from_slice(&datagram);
        data.resize(total_len, 0);
        (header, data)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use diagnostics_data::{BuilderArgs, LogError, LogsDataBuilder, LogsField, LogsProperty};

    #[fuchsia::test]
    fn test_utc_offset_nanos_from_clock_unstarted_and_started() {
        let backstop = fuchsia_runtime::UtcInstant::from_nanos(1_700_000_000_000_000_000);
        let clock =
            fuchsia_runtime::UtcClock::create(zx::ClockOpts::empty(), Some(backstop)).unwrap();

        // While unstarted, offset stays anchored at backstop so `boot_now + offset` advances
        // monotonically rather than moving backwards.
        let boot1 = BootInstant::from_nanos(10_000_000_000);
        let boot2 = BootInstant::from_nanos(25_000_000_000);
        assert_eq!(utc_offset_nanos_from_clock(&clock, boot1), Some(backstop.into_nanos()));
        assert_eq!(utc_offset_nanos_from_clock(&clock, boot2), Some(backstop.into_nanos()));

        // Once started, offset reflects `utc - boot`.
        let started_utc = fuchsia_runtime::UtcInstant::from_nanos(1_750_000_000_000_000_000);
        clock
            .update(fuchsia_runtime::UtcClockUpdate::builder().absolute_value(boot2, started_utc))
            .unwrap();
        assert_eq!(
            utc_offset_nanos_from_clock(&clock, boot2),
            Some(started_utc.into_nanos() - boot2.into_nanos())
        );
    }

    #[fuchsia::test]
    fn test_epoch_secs_to_month_day_hms() {
        assert_eq!(epoch_secs_to_month_day_hms(0), (1, 1, 0, 0, 0));
        assert_eq!(epoch_secs_to_month_day_hms(-1), (12, 31, 23, 59, 59));
        assert_eq!(epoch_secs_to_month_day_hms(951_825_600), (2, 29, 12, 0, 0)); // 2000-02-29
        assert_eq!(epoch_secs_to_month_day_hms(1_709_251_199), (2, 29, 23, 59, 59)); // 2024-02-29
        assert_eq!(epoch_secs_to_month_day_hms(1_709_251_200), (3, 1, 0, 0, 0)); // 2024-03-01
        assert_eq!(epoch_secs_to_month_day_hms(1_740_787_200), (3, 1, 0, 0, 0)); // 2025-03-01
        assert_eq!(epoch_secs_to_month_day_hms(i64::from(SAMPLE_EPOCH_SEC)), (9, 24, 4, 34, 52));
        assert_eq!(epoch_secs_to_month_day_hms(4_107_542_400), (3, 1, 0, 0, 0)); // 2100-03-01
        assert_eq!(split_timestamp_micros(-1_000), (-1, 999_999));
    }

    #[fuchsia::test]
    fn test_extend_printable() {
        let mut out = Vec::new();
        extend_printable(
            &mut out,
            b"ok\t\\a:b\x07\x08\x0a\x0b\x0c\x0d\x00\x1b\x7f\xff\x80caf\xc3\xa9",
            ColonHandling::Preserve,
        );
        assert_eq!(
            String::from_utf8(out).unwrap(),
            "ok\t\\\\a:b\\a\\b\\n\\v\\f\\r\\x00\\x1B\\x7F\\xFF\\x80café"
        );

        let mut tag_out = Vec::new();
        extend_printable(&mut tag_out, b"ns:comp:tag", ColonHandling::ReplaceWithUnderscore);
        assert_eq!(String::from_utf8(tag_out).unwrap(), "ns_comp_tag");
    }

    #[fuchsia::test]
    fn test_format_log_into_fuchsia() {
        // Fuchsia record: boot_ts + utc_offset, moniker leaf prepended once, `:` -> `_`,
        // [file:line] on first line, keys + dropped/rolled on last line, system divider.
        let utc_offset_nanos = (i64::from(SAMPLE_EPOCH_SEC) - 5) * NANOS_PER_SECOND;
        let log = LogsDataBuilder::new(BuilderArgs {
            timestamp: BootInstant::from_nanos(5_042_789_123),
            component_url: Some("fuchsia-pkg://test".into()),
            moniker: "core/netstack".try_into().unwrap(),
            severity: Severity::Warn,
        })
        .set_pid(12)
        .set_tid(34)
        .add_tag("tag:a")
        .add_tag("tag_b")
        .set_file("src/bindings.rs")
        .set_line(142)
        .set_message("first line\nsecond line\n")
        .add_key(LogsProperty::String(LogsField::Other("iface".into()), "wlan0".into()))
        .add_error(LogError::DroppedLogs { count: 2 })
        .add_error(LogError::RolledOutLogs { count: 3 })
        .build();

        let mut out = Vec::new();
        let mut dividers = DividerTracker::default();
        format_log_into(&mut out, &log, utc_offset_nanos, 0, &mut dividers);
        assert_eq!(
            String::from_utf8(out).unwrap(),
            "--------- beginning of system\n\
             09-24 04:34:52.042789     0    12    34 W netstack,tag_a,tag_b: [src/bindings.rs:142] first line\n\
             09-24 04:34:52.042789     0    12    34 W netstack,tag_a,tag_b: second line iface=wlan0 [dropped=2] [rolled=3]\n"
        );

        // Component leaf is not duplicated when already present in tags; short tags pad to 8,
        // and negative timezone offset rolls the date back cleanly.
        let dup_tag = LogsDataBuilder::new(BuilderArgs {
            timestamp: BootInstant::from_nanos(5_000_000_000),
            component_url: Some("fuchsia-pkg://test".into()),
            moniker: "core/net".try_into().unwrap(),
            severity: Severity::Trace,
        })
        .add_tag("net")
        .set_message("ping\0ignored")
        .build();
        let mut out = Vec::new();
        format_log_into(&mut out, &dup_tag, utc_offset_nanos, -8 * 3600, &mut dividers);
        assert_eq!(
            String::from_utf8(out).unwrap(),
            "09-23 20:34:52.000000     0     0     0 V net     : ping\n"
        );

        // Zircon debuglog (`./klog`) maps to `kernel`; switching back to `system` uses `switch to`.
        let klog = LogsDataBuilder::new(BuilderArgs {
            timestamp: BootInstant::from_nanos(0),
            component_url: Some(KERNEL_IDENTITY.url.clone()),
            moniker: KERNEL_IDENTITY.moniker.clone(),
            severity: Severity::Info,
        })
        .set_message("boot")
        .build();
        let mut out = Vec::new();
        format_log_into(&mut out, &klog, 0, 0, &mut dividers);
        assert_eq!(
            String::from_utf8(out).unwrap(),
            "--------- beginning of kernel\n\
             01-01 00:00:00.000000     0     0     0 I klog    : boot\n"
        );

        // Embedded CR/LF/control chars in tags, message, and fields are printable-escaped so
        // untrusted bytes cannot inject forged log lines.
        let injected = LogsDataBuilder::new(BuilderArgs {
            timestamp: BootInstant::from_nanos(0),
            component_url: Some("fuchsia-pkg://test".into()),
            moniker: "core/app".try_into().unwrap(),
            severity: Severity::Info,
        })
        .add_tag("bad\ntag\r")
        .set_message("body\r")
        .add_key(LogsProperty::String(LogsField::Other("k".into()), "a\nb".into()))
        .build();
        let mut out = Vec::new();
        format_log_into(&mut out, &injected, 0, 0, &mut dividers);
        assert_eq!(
            String::from_utf8(out).unwrap(),
            "--------- switch to system\n\
             01-01 00:00:00.000000     0     0     0 I app,bad\\ntag\\r: body\\r k=a\\nb\n"
        );
    }

    #[fuchsia::test]
    fn test_format_android_raw_into() {
        let mut dividers = DividerTracker::default();
        let (header, data) = TestAndroidRecord {
            boot_ts_nanos: 99_000_000_000, // ignored in favor of datagram realtime sec/nsec
            lid: LOG_ID_SYSTEM,
            uid: 1000,
            pid: 1000,
            tid: 1542,
            sec: SAMPLE_EPOCH_SEC,
            nsec: 123_456_789,
            priority: 4, // ANDROID_LOG_INFO
            text: b"ActivityManager\0Start proc 1234 for service\0",
        }
        .build();
        let mut out = Vec::new();
        format_android_raw_into(&mut out, Header(header.0), &data, 0, 0, &mut dividers);
        assert_eq!(
            String::from_utf8(out).unwrap(),
            "--------- beginning of system\n\
             09-24 04:34:52.123456  1000  1000  1542 I ActivityManager: Start proc 1234 for service\n"
        );

        // Negative timezone offset rolls the date back cleanly on the raw fast path.
        let mut out = Vec::new();
        format_android_raw_into(&mut out, header, &data, 0, -8 * 3600, &mut dividers);
        assert_eq!(
            String::from_utf8(out).unwrap(),
            "09-23 20:34:52.123456  1000  1000  1542 I ActivityManager: Start proc 1234 for service\n"
        );

        // Multi-line message with trailing newline and NUL repeats prefix on every line, appends
        // `[rolled=N]` on the last line when ring-buffer eviction occurred, pads short tags to 8
        // bytes, and clamps out-of-range nsec to 999999.
        let (header, data) = TestAndroidRecord {
            boot_ts_nanos: 0,
            lid: LOG_ID_MAIN,
            uid: 10123,
            pid: 55,
            tid: 66,
            sec: 1,
            nsec: 2_000_000_000,
            priority: 6, // ANDROID_LOG_ERROR
            text: b"Crash\0line one\nline two\n\0ignored",
        }
        .build();
        let mut out = Vec::new();
        format_android_raw_into(&mut out, Header(header.0), &data, 7, 0, &mut dividers);
        assert_eq!(
            String::from_utf8(out).unwrap(),
            "--------- beginning of main\n\
             01-01 00:00:01.999999 10123    55    66 E Crash   : line one\n\
             01-01 00:00:01.999999 10123    55    66 E Crash   : line two [rolled=7]\n"
        );

        // Tag-only record without NUL emits an empty message; unknown priority maps to '?' and
        // unknown lid falls back to `main` (no duplicate divider).
        let (header, data) = TestAndroidRecord {
            boot_ts_nanos: 0,
            lid: 99,
            uid: 0,
            pid: 1,
            tid: 2,
            sec: 0,
            nsec: 0,
            priority: 99,
            text: b"TagOnly",
        }
        .build();
        let mut out = Vec::new();
        format_android_raw_into(&mut out, Header(header.0), &data, 0, 0, &mut dividers);
        assert_eq!(
            String::from_utf8(out).unwrap(),
            "01-01 00:00:00.000000     0     1     2 ? TagOnly : \n"
        );

        // Embedded CR/LF/invalid UTF-8 are printable-escaped; switching back to system emits
        // `switch to system`.
        let (header, data) = TestAndroidRecord {
            boot_ts_nanos: 0,
            lid: LOG_ID_SYSTEM,
            uid: 0,
            pid: 1,
            tid: 2,
            sec: 0,
            nsec: 7_000,
            priority: 5, // ANDROID_LOG_WARN
            text: b"bad\nforged\r\0a\\b\t\xff\0",
        }
        .build();
        let mut out = Vec::new();
        format_android_raw_into(&mut out, Header(header.0), &data, 0, 0, &mut dividers);
        assert_eq!(
            String::from_utf8(out).unwrap(),
            "--------- switch to system\n\
             01-01 00:00:00.000007     0     1     2 W bad\\nforged\\r: a\\\\b\t\\xFF\n"
        );

        // Truncated data and oversized padding are ignored safely without emitting dividers.
        let min_len = FXT_HEADER_AND_TIMESTAMP_LEN + std::mem::size_of::<AndroidRawHeader>();
        let mut fresh_dividers = DividerTracker::default();
        let mut bad_header = Header(0);
        bad_header.set_android_raw(true);
        bad_header.set_android_pad_len(7);
        let mut out = Vec::new();
        format_android_raw_into(
            &mut out,
            Header(bad_header.0),
            &[0u8; 4],
            0,
            0,
            &mut fresh_dividers,
        );
        format_android_raw_into(
            &mut out,
            bad_header,
            &vec![0u8; min_len + 6],
            0,
            0,
            &mut fresh_dividers,
        );
        assert!(out.is_empty());
        assert_eq!(fresh_dividers.last_lid, None);
    }
}
