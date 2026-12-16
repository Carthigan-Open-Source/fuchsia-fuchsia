// Copyright 2026 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

use anyhow::{Error, bail};
use argh::FromArgs;
use chrono::{DateTime, TimeZone, Utc};
use diagnostics_data::{Data, Logs, Severity};
use fidl_fuchsia_diagnostics::StreamMode;
use log_command::{
    BootTimeAccessor, LogData, LogEntry, LogError, LogFormatter, LogProcessingResult, Timestamp,
};
use std::borrow::Cow;
use std::collections::{HashMap, VecDeque};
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

    /// set default filter to silent (*:S)
    #[argh(switch, short = 's')]
    silent: bool,

    /// output format (supported: threadtime)
    #[argh(option, short = 'v', from_str_fn(parse_format))]
    format: Option<()>,

    /// ignored (Fuchsia exposes a single log stream)
    #[argh(option, short = 'b')]
    buffer: Vec<String>,

    /// filter specs (<tag>[:V|D|I|W|E|F|S|*|1-9]); overrides ANDROID_LOG_TAGS
    #[argh(positional)]
    filter_specs: Vec<String>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
struct FilterSpecs {
    default_min: Option<Severity>,
    tag_filters: HashMap<String, Option<Severity>>,
}

impl FilterSpecs {
    fn new(default_min: Option<Severity>) -> Self {
        Self { default_min, tag_filters: HashMap::new() }
    }

    fn apply_list(&mut self, exprs: &str) -> Result<(), Error> {
        for token in exprs.split([' ', '\t', ',']).filter(|s| !s.is_empty()) {
            self.apply_rule(token)?;
        }
        Ok(())
    }

    fn apply_rule(&mut self, spec: &str) -> Result<(), Error> {
        let (tag, prio) = match spec.split_once(':') {
            Some((tag, prio)) => (tag, Some(prio)),
            None => (spec, None),
        };
        if tag.is_empty() {
            bail!("logcat: invalid filter spec '{spec}'");
        }
        // Matches AOSP liblog: default is Debug for '*', Verbose (Trace) for named tags.
        let default = if tag == "*" { Severity::Debug } else { Severity::Trace };
        let min_severity = match prio {
            Some(prio) => parse_priority(prio, default)?,
            None => Some(default),
        };
        if tag == "*" {
            self.default_min = min_severity;
        } else {
            self.tag_filters.insert(tag.to_string(), min_severity);
        }
        Ok(())
    }

    fn matches(&self, data: &Data<Logs>) -> bool {
        let mut matched: Option<Option<Severity>> = None;
        let component_name = data.component_name();
        let candidates = data
            .tags()
            .into_iter()
            .flatten()
            .map(String::as_str)
            .chain(std::iter::once(component_name.as_ref()));
        for candidate in candidates {
            if let Some(&min) = self.tag_filters.get(candidate) {
                matched = Some(match (matched, min) {
                    (None, r) | (Some(None), r) => r,
                    (Some(Some(cur)), None) => Some(cur),
                    (Some(Some(cur)), Some(next)) => Some(cur.min(next)),
                });
            }
        }
        matched.unwrap_or(self.default_min).is_some_and(|min| data.severity() >= min)
    }
}

fn parse_priority(prio: &str, default: Severity) -> Result<Option<Severity>, Error> {
    // Matches AOSP liblog's filterCharToPri, which inspects only the first character after ':'.
    match prio.chars().next() {
        Some('V' | 'v' | '2' | '8' | '9') => Ok(Some(Severity::Trace)),
        Some('D' | 'd' | '3') => Ok(Some(Severity::Debug)),
        Some('I' | 'i' | '4') => Ok(Some(Severity::Info)),
        Some('W' | 'w' | '5') => Ok(Some(Severity::Warn)),
        Some('E' | 'e' | '6') => Ok(Some(Severity::Error)),
        Some('F' | 'f' | '7') => Ok(Some(Severity::Fatal)),
        Some('S' | 's') => Ok(None),
        Some('*' | '1') => Ok(Some(default)),
        _ => bail!("logcat: invalid priority '{prio}'"),
    }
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
    filters: FilterSpecs,
    tail: Option<usize>,
}

impl LogcatConfig {
    fn from_command(cmd: LogcatCommand, env_log_tags: Option<&str>) -> Result<Self, Error> {
        let LogcatCommand { dump, tail, silent, format: _, buffer: _, filter_specs } = cmd;
        let mut filters = FilterSpecs::new(if silent { None } else { Some(Severity::Trace) });
        if !filter_specs.is_empty() {
            for spec in &filter_specs {
                filters.apply_list(spec)?;
            }
        } else if let Some(env_tags) = env_log_tags {
            filters.apply_list(env_tags)?;
        }
        let stream_mode = if dump || tail.is_some() {
            StreamMode::Snapshot
        } else {
            StreamMode::SnapshotThenSubscribe
        };
        Ok(Self { stream_mode, filters, tail })
    }

    pub(crate) fn stream_mode(&self) -> StreamMode {
        self.stream_mode
    }

    /// Builds a formatter bound to an inspect-only handle of the Archivist log socket so streaming
    /// mode skips per-entry flushes while more input is already queued in the kernel socket buffer.
    pub(crate) fn into_formatter(
        self,
        input_socket: zx::Socket,
    ) -> LogcatFormatter<BufWriter<Stdout>> {
        self.into_formatter_with_writer(BufWriter::new(std::io::stdout()), input_socket)
    }

    fn into_formatter_with_writer<W: Write>(
        self,
        writer: W,
        input_socket: zx::Socket,
    ) -> LogcatFormatter<W> {
        let flush_mode = match self.stream_mode {
            StreamMode::SnapshotThenSubscribe => {
                FlushMode::WhenIdle { input_socket, has_unflushed: false }
            }
            _ => FlushMode::OnFinish,
        };
        LogcatFormatter {
            writer,
            boot_ts: Timestamp::from_nanos(0),
            filters: self.filters,
            flush_mode,
            tail: self.tail.map(|limit| (limit, VecDeque::new())),
        }
    }
}

enum FlushMode {
    OnFinish,
    WhenIdle { input_socket: zx::Socket, has_unflushed: bool },
}

pub(crate) struct LogcatFormatter<W> {
    writer: W,
    boot_ts: Timestamp,
    filters: FilterSpecs,
    flush_mode: FlushMode,
    tail: Option<(usize, VecDeque<String>)>,
}

impl<W: Write> LogcatFormatter<W> {
    fn flush_if_idle(&mut self) -> Result<(), std::io::Error> {
        if let FlushMode::WhenIdle { input_socket, has_unflushed } = &mut self.flush_mode
            && *has_unflushed
            && input_socket.outstanding_read_bytes().unwrap_or(0) == 0
        {
            self.writer.flush()?;
            *has_unflushed = false;
        }
        Ok(())
    }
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
        if !self.filters.matches(&data) {
            self.flush_if_idle()?;
            return Ok(LogProcessingResult::Continue);
        }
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
            if let FlushMode::WhenIdle { has_unflushed, .. } = &mut self.flush_mode {
                *has_unflushed = true;
            }
            self.flush_if_idle()?;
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
        if let FlushMode::WhenIdle { has_unflushed, .. } = &mut self.flush_mode {
            *has_unflushed = false;
        }
        Ok(())
    }
}

pub(crate) fn from_env() -> LogcatConfig {
    let cmd: LogcatCommand = argh::from_env();
    let env_log_tags = std::env::var("ANDROID_LOG_TAGS").ok();
    match LogcatConfig::from_command(cmd, env_log_tags.as_deref()) {
        Ok(config) => config,
        Err(e) => {
            eprintln!("{e}");
            std::process::exit(1);
        }
    }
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

    fn formatter_from_args<W: Write>(
        writer: W,
        args: &[&str],
        env_log_tags: Option<&str>,
    ) -> LogcatFormatter<W> {
        let cmd = LogcatCommand::from_args(&["logcat"], args).unwrap();
        let (_, rx) = zx::Socket::create_stream();
        LogcatConfig::from_command(cmd, env_log_tags)
            .unwrap()
            .into_formatter_with_writer(writer, rx)
    }

    #[fuchsia::test]
    fn parse_basic_flags() {
        let cmd = LogcatCommand::from_args(&["logcat"], &["-d", "-b", "crash", "-v", "threadtime"])
            .unwrap();
        let config = LogcatConfig::from_command(cmd, None).unwrap();
        assert_eq!(config.stream_mode(), StreamMode::Snapshot);

        let cmd = LogcatCommand::from_args(&["logcat"], &[]).unwrap();
        let config = LogcatConfig::from_command(cmd, None).unwrap();
        assert_eq!(config.stream_mode(), StreamMode::SnapshotThenSubscribe);

        assert!(LogcatCommand::from_args(&["logcat"], &["-v", "brief"]).is_err());
        assert!(LogcatCommand::from_args(&["logcat"], &["-t", "abc"]).is_err());
    }

    #[fuchsia::test]
    fn parse_filter_specs_and_env() {
        let fmt = formatter_from_args(Vec::new(), &["-d"], Some("adb:3,*:W,net:*,*"));
        assert_eq!(fmt.filters.default_min, Some(Severity::Debug));
        assert_eq!(fmt.filters.tag_filters.get("adb"), Some(&Some(Severity::Debug)));
        assert_eq!(fmt.filters.tag_filters.get("net"), Some(&Some(Severity::Trace)));

        // CLI filter specs override ANDROID_LOG_TAGS and support multiple specs per arg.
        let fmt = formatter_from_args(Vec::new(), &["-s", "adb:Info klog"], Some("*:E"));
        assert_eq!(fmt.filters.default_min, None);
        assert_eq!(fmt.filters.tag_filters.get("adb"), Some(&Some(Severity::Info)));
        assert_eq!(fmt.filters.tag_filters.get("klog"), Some(&Some(Severity::Trace)));

        for invalid in ["adb:Z", "adb:0", "adb:", "foo::bar", ":I"] {
            let cmd = LogcatCommand::from_args(&["logcat"], &[invalid]).unwrap();
            assert!(LogcatConfig::from_command(cmd, None).is_err(), "{invalid}");
        }
    }

    #[fuchsia::test]
    async fn formats_threadtime_multiline_and_structured_fields() {
        let mut output = Vec::new();
        let mut formatter = formatter_from_args(&mut output, &["-d"], None);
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
        let mut formatter = formatter_from_args(&mut output, &["-t", "2"], None);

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

    #[fuchsia::test]
    async fn filters_by_tag_and_severity() {
        let mut output = Vec::new();
        let mut formatter = formatter_from_args(
            &mut output,
            &["-d", "-s", "adb:Info,klog:E", "usb:*", "muted:S", "warn:W"],
            None,
        );

        for entry in [
            make_log("core/adb", &["adb"], Severity::Debug, 1_000_000, "ignored debug"),
            make_log("core/adb", &["adb"], Severity::Info, 2_000_000, "kept info"),
            make_log("core/usb", &["usb"], Severity::Trace, 3_000_000, "kept wildcard tag"),
            make_log("klog", &[], Severity::Error, 4_000_000, "kept klog"),
            make_log("core/multi", &["muted", "adb"], Severity::Info, 5_000_000, "silent then min"),
            make_log("core/multi", &["adb", "muted"], Severity::Info, 6_000_000, "min then silent"),
            make_log("core/multi", &["klog", "warn"], Severity::Warn, 7_000_000, "most permissive"),
            make_log("core/multi", &["muted", "muted"], Severity::Error, 8_000_000, "all silent"),
        ] {
            formatter.push_log(entry).await.unwrap();
        }
        formatter.flush().await.unwrap();

        assert_eq!(
            String::from_utf8(output).unwrap(),
            "01-01 00:00:00.002   123   456 I adb     : kept info\n\
             01-01 00:00:00.003   123   456 V usb     : kept wildcard tag\n\
             01-01 00:00:00.004   123   456 E klog    : kept klog\n\
             01-01 00:00:00.005   123   456 I muted,adb: silent then min\n\
             01-01 00:00:00.006   123   456 I adb,muted: min then silent\n\
             01-01 00:00:00.007   123   456 W klog,warn: most permissive\n"
        );
    }

    #[fuchsia::test]
    async fn streaming_batches_while_input_queued_then_flushes() {
        let (tx, rx) = zx::Socket::create_stream();
        let cmd = LogcatCommand::from_args(&["logcat"], &["-s", "adb:I"]).unwrap();
        let mut formatter =
            LogcatConfig::from_command(cmd, None).unwrap().into_formatter_with_writer(
                BufWriter::new(Vec::<u8>::new()),
                rx.duplicate_handle(zx::Rights::INSPECT).unwrap(),
            );
        let mut buf = [0u8; 16];

        // A filtered-out trailing entry must still flush buffered matches once the socket drains.
        tx.write(b"queued").unwrap();
        formatter
            .push_log(make_log("core/adb", &["adb"], Severity::Info, 1_000_000, "backlog"))
            .await
            .unwrap();
        assert!(formatter.writer.get_ref().is_empty());

        rx.read(&mut buf).unwrap();
        formatter
            .push_log(make_log("klog", &[], Severity::Info, 2_000_000, "filtered"))
            .await
            .unwrap();
        let flushed = String::from_utf8(formatter.writer.get_ref().clone()).unwrap();
        assert!(flushed.contains("backlog"));
        assert!(!flushed.contains("filtered"));

        // Matching entries also stay batched while more input is queued, then flush when idle.
        tx.write(b"queued").unwrap();
        formatter
            .push_log(make_log("core/adb", &["adb"], Severity::Info, 3_000_000, "queued"))
            .await
            .unwrap();
        let flushed = String::from_utf8(formatter.writer.get_ref().clone()).unwrap();
        assert!(!flushed.contains("queued"));

        rx.read(&mut buf).unwrap();
        formatter
            .push_log(make_log("core/adb", &["adb"], Severity::Info, 4_000_000, "live"))
            .await
            .unwrap();
        let flushed = String::from_utf8(formatter.writer.get_ref().clone()).unwrap();
        assert!(flushed.contains("queued"));
        assert!(flushed.contains("live"));
    }
}
