// Copyright 2026 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

use argh::FromArgs;
use chrono::{DateTime, TimeZone, Utc};
use diagnostics_data::{Data, Logs, Severity};
use fidl_fuchsia_diagnostics::StreamMode;
use log_command::{
    BootTimeAccessor, LogData, LogEntry, LogError, LogFormatter, LogProcessingResult, Timestamp,
};
use std::borrow::Cow;
use std::collections::VecDeque;
use std::fmt::Write as _;
use std::io::{BufWriter, Stdout, Write};
use std::path::Path;

const NANOS_PER_SECOND: i64 = 1_000_000_000;

pub(crate) fn is_logcat_invocation() -> bool {
    std::env::args_os()
        .next()
        .and_then(|arg0| Path::new(&arg0).file_name().map(|name| name == "logcat"))
        .unwrap_or(false)
}

fn parse_format(value: &str) -> Result<(), String> {
    if value == "threadtime" {
        Ok(())
    } else {
        Err(format!("unsupported format '{value}' (only 'threadtime' is supported)"))
    }
}

#[derive(FromArgs, Debug, PartialEq)]
/// Display system logs in Android logcat format.
#[argh(help_triggers("-h", "--help"))]
struct LogcatCommand {
    /// dump logs and exit
    #[argh(switch, short = 'd')]
    dump: bool,

    /// print only the most recent <count> entries and exit
    #[argh(option, short = 't')]
    tail: Option<usize>,

    /// output format (supported: threadtime)
    #[argh(option, short = 'v', from_str_fn(parse_format))]
    format: Option<()>,

    /// ignored (Fuchsia exposes a single log stream)
    #[argh(option, short = 'b')]
    buffer: Vec<String>,
}

fn tag_for_entry(data: &Data<Logs>) -> Cow<'_, str> {
    match data.tags() {
        Some(tags) if tags.len() == 1 => Cow::Borrowed(tags[0].as_str()),
        Some(tags) if !tags.is_empty() => Cow::Owned(tags.join(",")),
        _ => data.component_name(),
    }
}

fn append_spaced(body: &mut String, text: &str) {
    if !body.is_empty() && !body.ends_with(' ') {
        body.push(' ');
    }
    body.push_str(text);
}

fn format_threadtime(boot_ts: Timestamp, data: &Data<Logs>, tag: &str) -> String {
    let total_nanos = boot_ts.into_nanos().saturating_add(data.metadata.timestamp.into_nanos());
    let secs = total_nanos.div_euclid(NANOS_PER_SECOND);
    let nanos = total_nanos.rem_euclid(NANOS_PER_SECOND) as u32;
    let timestamp = Utc
        .timestamp_opt(secs, nanos)
        .single()
        .unwrap_or(DateTime::UNIX_EPOCH)
        .format("%m-%d %H:%M:%S.%3f");
    let pid = data.pid().unwrap_or(0);
    let tid = data.tid().unwrap_or(0);
    let prio = match data.severity() {
        Severity::Trace => 'V',
        Severity::Debug => 'D',
        Severity::Info => 'I',
        Severity::Warn => 'W',
        Severity::Error => 'E',
        Severity::Fatal => 'F',
    };
    let prefix = format!("{timestamp} {pid:5} {tid:5} {prio} {tag:<8}: ");

    let mut body = String::new();
    match (&data.metadata.file, &data.metadata.line) {
        (Some(file), Some(line)) => {
            let _ = write!(body, "[{file}({line})] ");
        }
        (Some(file), None) => {
            let _ = write!(body, "[{file}] ");
        }
        _ => {}
    }
    if let Some(mut msg) = data.msg() {
        // Truncate at embedded NUL bytes present in some klog/driver records.
        if let Some(nul) = msg.find('\0') {
            msg = &msg[..nul];
        }
        body.push_str(msg.strip_suffix('\n').unwrap_or(msg));
    }
    for kvp in data.payload_keys_strings() {
        append_spaced(&mut body, &kvp);
    }
    if let Some(dropped) = data.dropped_logs().filter(|&n| n != 0) {
        append_spaced(&mut body, &format!("[dropped={dropped}]"));
    }
    if let Some(rolled) = data.rolled_out_logs().filter(|&n| n != 0) {
        append_spaced(&mut body, &format!("[rolled={rolled}]"));
    }

    let mut out = String::with_capacity(prefix.len() + body.len() + 1);
    for line in body.split('\n') {
        out.push_str(&prefix);
        out.push_str(line);
        out.push('\n');
    }
    out
}

pub(crate) struct LogcatConfig {
    stream_mode: StreamMode,
    tail: Option<usize>,
}

impl LogcatConfig {
    fn from_command(cmd: LogcatCommand) -> Self {
        let LogcatCommand { dump, tail, format: _, buffer: _ } = cmd;
        let stream_mode = if dump || tail.is_some() {
            StreamMode::Snapshot
        } else {
            StreamMode::SnapshotThenSubscribe
        };
        Self { stream_mode, tail }
    }

    pub(crate) fn stream_mode(&self) -> StreamMode {
        self.stream_mode
    }

    pub(crate) fn into_formatter(self) -> LogcatFormatter<BufWriter<Stdout>> {
        self.into_formatter_with_writer(BufWriter::new(std::io::stdout()))
    }

    fn into_formatter_with_writer<W: Write>(self, writer: W) -> LogcatFormatter<W> {
        LogcatFormatter {
            writer,
            boot_ts: Timestamp::from_nanos(0),
            flush_per_entry: self.stream_mode == StreamMode::SnapshotThenSubscribe,
            tail: self.tail.map(|limit| (limit, VecDeque::new())),
        }
    }
}

pub(crate) struct LogcatFormatter<W> {
    writer: W,
    boot_ts: Timestamp,
    flush_per_entry: bool,
    tail: Option<(usize, VecDeque<String>)>,
}

impl<W> BootTimeAccessor for LogcatFormatter<W> {
    fn set_boot_timestamp(&mut self, boot_ts_nanos: Timestamp) {
        self.boot_ts = boot_ts_nanos;
    }

    fn get_boot_timestamp(&self) -> Timestamp {
        self.boot_ts
    }
}

impl<W: Write> LogFormatter for LogcatFormatter<W> {
    async fn push_log(&mut self, log_entry: LogEntry) -> Result<LogProcessingResult, LogError> {
        let LogEntry { data: LogData::TargetLog(data) } = log_entry;
        let tag = tag_for_entry(&data);
        let formatted = format_threadtime(self.boot_ts, &data, &tag);
        if let Some((limit, ring)) = &mut self.tail {
            if *limit > 0 {
                if ring.len() == *limit {
                    ring.pop_front();
                }
                ring.push_back(formatted);
            }
        } else {
            self.writer.write_all(formatted.as_bytes())?;
            if self.flush_per_entry {
                self.writer.flush()?;
            }
        }
        Ok(LogProcessingResult::Continue)
    }

    // Reports UTC formatting and suppresses log_command's synthetic "Logging started" entry.
    fn is_utc_time_format(&self) -> bool {
        true
    }

    async fn flush(&mut self) -> Result<(), LogError> {
        if let Some((_, ring)) = &mut self.tail {
            for entry in ring.drain(..) {
                self.writer.write_all(entry.as_bytes())?;
            }
        }
        self.writer.flush()?;
        Ok(())
    }
}

pub(crate) fn from_env() -> LogcatConfig {
    let cmd: LogcatCommand = argh::from_env();
    LogcatConfig::from_command(cmd)
}

#[cfg(test)]
mod tests {
    use super::*;
    use diagnostics_data::{BuilderArgs, LogsDataBuilder, LogsField, LogsProperty};

    fn make_log(
        moniker: &str,
        tags: &[&str],
        severity: Severity,
        ts_nanos: i64,
        msg: &str,
    ) -> LogEntry {
        let mut builder = LogsDataBuilder::new(BuilderArgs {
            moniker: moniker.try_into().unwrap(),
            timestamp: Timestamp::from_nanos(ts_nanos),
            component_url: Some(format!("fuchsia-pkg://fuchsia.com/{moniker}").into()),
            severity,
        })
        .set_pid(123)
        .set_tid(456)
        .set_message(msg);
        for tag in tags {
            builder = builder.add_tag(*tag);
        }
        LogEntry { data: LogData::TargetLog(builder.build()) }
    }

    fn formatter_from_args<W: Write>(writer: W, args: &[&str]) -> LogcatFormatter<W> {
        let cmd = LogcatCommand::from_args(&["logcat"], args).unwrap();
        LogcatConfig::from_command(cmd).into_formatter_with_writer(writer)
    }

    #[fuchsia::test]
    fn parse_basic_flags() {
        let cmd = LogcatCommand::from_args(&["logcat"], &["-d", "-b", "crash", "-v", "threadtime"])
            .unwrap();
        let config = LogcatConfig::from_command(cmd);
        assert_eq!(config.stream_mode(), StreamMode::Snapshot);

        let cmd = LogcatCommand::from_args(&["logcat"], &[]).unwrap();
        let config = LogcatConfig::from_command(cmd);
        assert_eq!(config.stream_mode(), StreamMode::SnapshotThenSubscribe);

        assert!(LogcatCommand::from_args(&["logcat"], &["-v", "brief"]).is_err());
        assert!(LogcatCommand::from_args(&["logcat"], &["-t", "abc"]).is_err());
    }

    #[fuchsia::test]
    async fn formats_threadtime_multiline_and_structured_fields() {
        let mut output = Vec::new();
        let mut formatter = formatter_from_args(&mut output, &["-d"]);
        // 2026-06-15 12:34:56.000 UTC
        formatter.set_boot_timestamp(Timestamp::from_nanos(1_781_526_896_000_000_000));

        let data = LogsDataBuilder::new(BuilderArgs {
            moniker: "core/adb".try_into().unwrap(),
            timestamp: Timestamp::from_nanos(789_000_000),
            component_url: Some("fuchsia-pkg://fuchsia.com/adb".into()),
            severity: Severity::Warn,
        })
        .set_pid(42)
        .set_tid(99)
        .add_tag("adb")
        .set_file("adb.cc")
        .set_line(10)
        .set_message("line one\nline two\n")
        .add_key(LogsProperty::Int(LogsField::Other("rc".into()), -1))
        .build();

        formatter.push_log(LogEntry { data: LogData::TargetLog(data) }).await.unwrap();
        formatter.flush().await.unwrap();

        assert_eq!(
            String::from_utf8(output).unwrap(),
            "06-15 12:34:56.789    42    99 W adb     : [adb.cc(10)] line one\n\
             06-15 12:34:56.789    42    99 W adb     : line two rc=-1\n"
        );
    }

    #[fuchsia::test]
    async fn tails_entries() {
        let mut output = Vec::new();
        let mut formatter = formatter_from_args(&mut output, &["-t", "2"]);

        for entry in [
            make_log("core/adb", &["adb"], Severity::Info, 1_000_000, "first"),
            make_log("klog", &[], Severity::Error, 2_000_000, "second"),
            make_log("core/adb", &["adb"], Severity::Warn, 3_000_000, "third"),
        ] {
            formatter.push_log(entry).await.unwrap();
        }
        formatter.flush().await.unwrap();

        assert_eq!(
            String::from_utf8(output).unwrap(),
            "01-01 00:00:00.002   123   456 E klog    : second\n\
             01-01 00:00:00.003   123   456 W adb     : third\n"
        );
    }
}
