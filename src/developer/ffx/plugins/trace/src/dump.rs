// Copyright 2026 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

//! `ffx trace dump`: inspects a trace file on the host.

use crate::{TraceOutput, Writer};
use check::{CheckReport, Verdict};
use ffx_trace_args::{Dump, DumpCategoryStats, DumpCheck, DumpData, DumpFidl, DumpSubCommand};
use ffx_writer::ToolIO as _;
use fho::FfxContext as _;
use records::{DumpEvent, FidlMessageCount, Stats};
use serde::Serialize;
use std::io::{self, BufWriter, Read, Write};

mod check;
mod records;
mod report;
#[cfg(test)]
pub(crate) mod test_helpers;
pub(crate) mod trace_input;

/// Exit status of `ffx trace dump check` for a trace that is TRUNCATED or
/// UNUSABLE.
const EXIT_DATA_LOSS: i32 = 1;

/// How much `data` text to buffer before writing it to stdout.
const DATA_BUFFER_BYTES: usize = 64 * 1024;

/// What `ffx --machine json trace dump` writes.
#[derive(Debug, PartialEq, Serialize)]
#[serde(untagged)]
pub enum DumpOutput {
    /// One record, from `data`. `record` is the record's `Debug` text. It's
    /// for people to read and isn't a stable format: it changes whenever the
    /// `fxt` types do.
    Record {
        offset: usize,
        record: String,
    },
    /// From `category-stats`. `warnings` lists the records that couldn't be
    /// parsed, which the stats leave out.
    CategoryStats {
        categories: Vec<Stats>,
        #[serde(skip_serializing_if = "Vec::is_empty")]
        warnings: Vec<String>,
    },
    /// From `fidl`. `warnings` lists the records that couldn't be parsed,
    /// which the counts leave out.
    Fidl {
        messages: Vec<FidlMessageCount>,
        #[serde(skip_serializing_if = "Vec::is_empty")]
        warnings: Vec<String>,
    },
    Check(CheckReport),
}

pub(crate) fn run(cmd: &Dump, writer: Writer) -> fho::Result<()> {
    run_with_stdin(cmd, io::stdin().lock(), writer)
}

fn run_with_stdin(cmd: &Dump, stdin: impl Read, mut writer: Writer) -> fho::Result<()> {
    match &cmd.sub_cmd {
        DumpSubCommand::Data(opts) => data(opts, &mut writer),
        DumpSubCommand::CategoryStats(opts) => category_stats(opts, &mut writer),
        DumpSubCommand::Fidl(opts) => fidl(opts, &mut writer),
        DumpSubCommand::Check(opts) => check(opts, stdin, &mut writer),
    }
}

/// Writes each record, or one JSON object per record with `--machine`.
/// Parse warnings go to stderr.
fn data(opts: &DumpData, writer: &mut Writer) -> fho::Result<()> {
    if writer.is_machine() {
        // Each record is a separate write to stdout.
        return records::dump(&opts.input, opts.strict, |event| match event {
            DumpEvent::Record(record) => write_machine(
                writer,
                DumpOutput::Record { offset: record.offset, record: record.record.to_owned() },
            ),
            DumpEvent::Warning(warning) => write_warning(writer, warning),
        })
        .or_else(read_error);
    }
    // Stdout is line buffered, which would make one `write` per record. The
    // buffer is flushed before each warning, so a warning still follows the
    // records before it.
    let mut out = BufWriter::with_capacity(DATA_BUFFER_BYTES, &mut *writer);
    let result = records::dump(&opts.input, opts.strict, |event| match event {
        DumpEvent::Record(record) => writeln!(out, "{:#010x}: {}", record.offset, record.record),
        DumpEvent::Warning(warning) => {
            out.flush()?;
            write_warning(out.get_mut(), warning)
        }
    });
    // Write the records before a `--strict` error, too.
    let flushed = out.flush();
    result.or_else(read_error)?;
    write_result(flushed)
}

/// Writes the stats as tables, or with `--machine` as a JSON object that also
/// lists the parse warnings.
fn category_stats(opts: &DumpCategoryStats, writer: &mut Writer) -> fho::Result<()> {
    let machine = writer.is_machine();
    let mut warnings = Vec::new();
    let stats = match records::category_stats(&opts.input, opts.detailed, opts.limit, |warning| {
        if machine {
            warnings.push(warning.to_owned());
        }
        write_warning(writer, warning)
    }) {
        Ok(stats) => stats,
        Err(e) => return read_error(e),
    };
    if machine {
        let output = DumpOutput::CategoryStats { categories: stats, warnings };
        return write_result(write_machine(writer, output));
    }
    write_result(records::write_category_stats(&stats, opts.detailed, writer))
}

/// Writes one `<count> <name>` line per message, or with `--machine` a JSON
/// object that also lists the parse warnings.
fn fidl(opts: &DumpFidl, writer: &mut Writer) -> fho::Result<()> {
    let machine = writer.is_machine();
    let mut warnings = Vec::new();
    let counts = match records::fidl_messages(&opts.input, |warning| {
        if machine {
            warnings.push(warning.to_owned());
        }
        write_warning(writer, warning)
    }) {
        Ok(counts) => counts,
        Err(e) => return read_error(e),
    };
    if machine {
        let output = DumpOutput::Fidl { messages: counts, warnings };
        return write_result(write_machine(writer, output));
    }
    write_result(records::write_fidl_messages(&counts, writer))
}

/// Writes the report as Markdown, or as JSON with `--machine`, and exits with
/// `EXIT_DATA_LOSS` unless the trace is CLEAN.
fn check(opts: &DumpCheck, stdin: impl Read, writer: &mut Writer) -> fho::Result<()> {
    let report = report::check_trace(&opts.input, opts.expect_providers.as_deref(), stdin);
    let clean = report.verdict() == Verdict::Clean;
    if writer.is_machine() {
        write_result(write_machine(writer, DumpOutput::Check(report)))?;
    } else {
        write_result(write!(writer, "{}", report::format_text(&report)))?;
    }
    if !clean {
        fho::exit_with_code!(EXIT_DATA_LOSS);
    }
    Ok(())
}

/// Writes `output` in the `--machine` format, keeping the `io::Error` of a
/// failed write so that `write_result` can tell a closed stdout apart.
fn write_machine(writer: &mut Writer, output: DumpOutput) -> io::Result<()> {
    writer.machine(&TraceOutput::Dump(output)).map_err(|e| match e {
        ffx_writer::Error::Io(e) => e,
        e => io::Error::other(e),
    })
}

/// Converts an error that stopped reading a trace.
fn read_error(error: records::Error) -> fho::Result<()> {
    match error {
        records::Error::Output(e) => write_result(Err(e)),
        e => Err(e).user_message("Failed to read trace"),
    }
}

/// Converts the result of writing output.
fn write_result(result: io::Result<()>) -> fho::Result<()> {
    ignore_broken_pipe(result).user_message("Failed to write output")
}

/// Writes a parse warning to stderr. A closed stderr doesn't stop the
/// command, so stdout still gets all of its output.
fn write_warning(writer: &mut Writer, warning: &str) -> io::Result<()> {
    ignore_broken_pipe(writeln!(writer.stderr(), "WARNING {warning}"))
}

/// A closed pipe, as with `ffx trace dump data trace.fxt | head`, isn't an
/// error.
fn ignore_broken_pipe(result: io::Result<()>) -> io::Result<()> {
    match result {
        Err(e) if e.kind() == io::ErrorKind::BrokenPipe => Ok(()),
        result => result,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use ffx_writer::{Format, MachineWriter, TestBuffers};
    use test_helpers::{
        INSTANT, event, fixture_records, invalid_record, provider_trace, write_trace,
    };

    /// The smallest valid trace: the magic number record.
    const MAGIC: &[u8] = &fxt::FXT_MAGIC_BYTES;

    /// Runs `cmd` with `format`; returns its result, stdout and stderr.
    fn run_cmd(
        cmd: DumpSubCommand,
        format: Option<Format>,
        stdin: &[u8],
    ) -> (fho::Result<()>, String, String) {
        let buffers = TestBuffers::default();
        let writer = Writer::new_test(format, &buffers);
        let result = run_with_stdin(&Dump { sub_cmd: cmd }, stdin, writer);
        let (stdout, stderr) = buffers.into_strings();
        (result, stdout, stderr)
    }

    /// `fixture_records()` followed by a record that can't be parsed.
    fn records_with_warning() -> Vec<Vec<u8>> {
        let mut records = fixture_records();
        records.push(invalid_record());
        records
    }

    /// Enough `gfx` instants named `event0`, `event1`, ... for `data` to
    /// write more than `DATA_BUFFER_BYTES` of text.
    fn many_records() -> Vec<Vec<u8>> {
        (0..2000).map(|i| event(INSTANT, "gfx", &format!("event{i}"))).collect()
    }

    fn data_cmd(input: &str, strict: bool) -> DumpSubCommand {
        DumpSubCommand::Data(DumpData { input: input.to_owned(), strict })
    }

    fn category_stats_cmd(input: &str, detailed: bool) -> DumpSubCommand {
        DumpSubCommand::CategoryStats(DumpCategoryStats {
            input: input.to_owned(),
            detailed,
            limit: None,
        })
    }

    fn fidl_cmd(input: &str) -> DumpSubCommand {
        DumpSubCommand::Fidl(DumpFidl { input: input.to_owned() })
    }

    fn check_cmd(input: &str) -> DumpSubCommand {
        DumpSubCommand::Check(DumpCheck { input: input.to_owned(), expect_providers: None })
    }

    #[test]
    fn test_data_writes_each_record_at_its_offset() {
        let dir = tempfile::tempdir().unwrap();
        let input = write_trace(&dir, &fixture_records());
        let (result, stdout, stderr) = run_cmd(data_cmd(&input, true), None, b"");
        result.unwrap();
        assert_eq!(stderr, "");
        let lines: Vec<_> = stdout.lines().collect();
        assert_eq!(lines.len(), 6, "{stdout}");
        let first_offset = format!("{:#010x}: Event(", provider_trace(&[]).len());
        assert!(lines[0].starts_with(&first_offset), "{stdout}");
        assert!(lines[1].contains(r#"name: "Read""#), "{stdout}");
    }

    #[test]
    fn test_data_writes_output_larger_than_its_buffer_in_order() {
        let dir = tempfile::tempdir().unwrap();
        let input = write_trace(&dir, &many_records());
        let (result, stdout, _) = run_cmd(data_cmd(&input, true), None, b"");
        result.unwrap();
        assert!(stdout.len() > DATA_BUFFER_BYTES, "{}", stdout.len());
        let lines: Vec<_> = stdout.lines().collect();
        assert_eq!(lines.len(), 2000);
        for (i, line) in lines.iter().enumerate() {
            assert!(line.contains(&format!("name: \"event{i}\"")), "{line}");
        }
    }

    #[test]
    fn test_data_writes_records_to_stdout_and_warnings_to_stderr() {
        let dir = tempfile::tempdir().unwrap();
        let input = write_trace(&dir, &records_with_warning());
        let (result, stdout, stderr) = run_cmd(data_cmd(&input, false), None, b"");
        result.unwrap();
        assert_eq!(stdout.lines().count(), 6, "{stdout}");
        assert!(stderr.starts_with("WARNING "), "{stderr}");
    }

    #[test]
    fn test_strict_data_writes_records_then_returns_a_user_error() {
        let dir = tempfile::tempdir().unwrap();
        let records = records_with_warning();
        let input = write_trace(&dir, &records);
        let offset = provider_trace(&records).len() - invalid_record().len();
        for format in [None, Some(Format::Json)] {
            let (result, stdout, stderr) = run_cmd(data_cmd(&input, true), format, b"");
            match result {
                Err(fho::Error::User(e)) => {
                    let message = format!("{e:#}");
                    assert!(
                        message.contains(&format!("invalid record at offset {offset:#010x}")),
                        "{format:?}: {message}"
                    );
                }
                other => panic!("{format:?}: {other:?}"),
            }
            assert_eq!(stdout.lines().count(), 6, "{format:?}: {stdout}");
            assert_eq!(stderr, "", "{format:?}");
        }
    }

    #[test]
    fn test_category_stats_writes_tables() {
        let dir = tempfile::tempdir().unwrap();
        let input = write_trace(&dir, &fixture_records());
        let (result, stdout, _) = run_cmd(category_stats_cmd(&input, false), None, b"");
        result.unwrap();
        assert!(stdout.contains("| Category   | Size "), "{stdout}");
        assert!(stdout.contains("| kernel:ipc "), "{stdout}");

        let (result, stdout, _) = run_cmd(category_stats_cmd(&input, true), None, b"");
        result.unwrap();
        assert!(stdout.contains("Name (Category: kernel:ipc)"), "{stdout}");
        assert!(stdout.contains("Count (Total: 4)"), "{stdout}");
        assert!(stdout.contains("| Open "), "{stdout}");
    }

    #[test]
    fn test_fidl_writes_counts() {
        let dir = tempfile::tempdir().unwrap();
        let input = write_trace(&dir, &fixture_records());
        let (result, stdout, _) = run_cmd(fidl_cmd(&input), None, b"");
        result.unwrap();
        assert_eq!(stdout, "1 Read\n2 Open\n");
    }

    #[test]
    fn test_raw_machine_format_writes_text() {
        // `ffx --machine raw` asks for the normal output, so that
        // `ffx --strict` can run a command without structured output.
        let dir = tempfile::tempdir().unwrap();
        let input = write_trace(&dir, &fixture_records());
        let (result, stdout, _) = run_cmd(fidl_cmd(&input), Some(Format::Raw), b"");
        result.unwrap();
        assert_eq!(stdout, "1 Read\n2 Open\n");
    }

    #[test]
    fn test_missing_trace_is_a_user_error() {
        let dir = tempfile::tempdir().unwrap();
        let input = dir.path().join("missing.fxt").to_str().unwrap().to_owned();
        for format in [None, Some(Format::Json)] {
            for cmd in
                [data_cmd(&input, false), category_stats_cmd(&input, false), fidl_cmd(&input)]
            {
                let (result, stdout, _) = run_cmd(cmd.clone(), format, b"");
                match result {
                    Err(fho::Error::User(e)) => assert!(
                        format!("{e:#}").contains("missing.fxt"),
                        "{format:?} {cmd:?}: {e:#}"
                    ),
                    other => panic!("{format:?} {cmd:?}: {other:?}"),
                }
                assert_eq!(stdout, "", "{format:?} {cmd:?}");
            }
        }
    }

    #[test]
    fn test_check_clean_trace_from_stdin() {
        let (result, stdout, _) = run_cmd(check_cmd("-"), None, MAGIC);
        result.unwrap();
        assert!(stdout.starts_with("### FXT Check: CLEAN\n"), "{stdout}");
        assert!(stdout.contains("- File: `-`"), "{stdout}");
    }

    #[test]
    fn test_check_unusable_trace_exits_with_1() {
        let dir = tempfile::tempdir().unwrap();
        let missing = dir.path().join("missing.fxt");
        let missing = missing.to_str().unwrap();
        let (result, stdout, _) = run_cmd(check_cmd(missing), None, b"");
        assert!(matches!(result, Err(fho::Error::ExitWithCode(EXIT_DATA_LOSS))), "{result:?}");
        assert!(stdout.starts_with("### FXT Check: UNUSABLE\n"), "{stdout}");
        assert!(stdout.contains(missing), "{stdout}");
    }

    #[test]
    fn test_data_machine_output() {
        let dir = tempfile::tempdir().unwrap();
        let input = write_trace(&dir, &records_with_warning());
        let (result, stdout, stderr) = run_cmd(data_cmd(&input, false), Some(Format::Json), b"");
        result.unwrap();
        let records: Vec<serde_json::Value> =
            stdout.lines().map(|line| serde_json::from_str(line).unwrap()).collect();
        assert_eq!(records.len(), 6, "{stdout}");
        assert_eq!(records[0]["offset"], provider_trace(&[]).len());
        assert!(records[1]["record"].as_str().unwrap().contains(r#"name: "Read""#), "{stdout}");
        assert!(stderr.starts_with("WARNING "), "{stderr}");
    }

    #[test]
    fn test_category_stats_machine_output() {
        let dir = tempfile::tempdir().unwrap();
        let input = write_trace(&dir, &fixture_records());
        let (result, stdout, _) =
            run_cmd(category_stats_cmd(&input, false), Some(Format::Json), b"");
        result.unwrap();
        let output: serde_json::Value = serde_json::from_str(&stdout).unwrap();
        // `warnings` is left out when every record was parsed.
        assert!(output.get("warnings").is_none(), "{stdout}");
        let stats = output["categories"].as_array().unwrap();
        let summary: Vec<_> = stats
            .iter()
            .map(|s| (s["name"].as_str().unwrap(), s["count"].as_u64().unwrap()))
            .collect();
        assert_eq!(summary, [("kernel:ipc", 4), ("gfx", 1), ("metadata", 1)], "{stdout}");
        for s in stats {
            assert!(s["size_bytes"].as_u64().unwrap() > 0, "{stdout}");
            // `names` is left out unless `--detailed` asks for it.
            assert!(s.get("names").is_none(), "{stdout}");
        }

        let (result, stdout, _) =
            run_cmd(category_stats_cmd(&input, true), Some(Format::Json), b"");
        result.unwrap();
        let output: serde_json::Value = serde_json::from_str(&stdout).unwrap();
        let stats = output["categories"].as_array().unwrap();
        assert_eq!(stats[0]["name"], "kernel:ipc", "{stdout}");
        let names: Vec<_> = stats[0]["names"]
            .as_array()
            .unwrap()
            .iter()
            .map(|n| (n["name"].as_str().unwrap(), n["count"].as_u64().unwrap()))
            .collect();
        assert_eq!(names, [("Open", 2), ("ChannelMessage", 1), ("Read", 1)], "{stdout}");
    }

    #[test]
    fn test_fidl_machine_output() {
        let dir = tempfile::tempdir().unwrap();
        let input = write_trace(&dir, &fixture_records());
        let (result, stdout, _) = run_cmd(fidl_cmd(&input), Some(Format::Json), b"");
        result.unwrap();
        assert_eq!(
            serde_json::from_str::<serde_json::Value>(&stdout).unwrap(),
            serde_json::json!({
                "messages": [{ "name": "Read", "count": 1 }, { "name": "Open", "count": 2 }]
            })
        );
    }

    #[test]
    fn test_machine_output_lists_parse_warnings() {
        let dir = tempfile::tempdir().unwrap();
        let input = write_trace(&dir, &records_with_warning());
        for cmd in [category_stats_cmd(&input, false), fidl_cmd(&input)] {
            let (result, stdout, stderr) = run_cmd(cmd.clone(), Some(Format::Json), b"");
            result.unwrap();
            let output: serde_json::Value = serde_json::from_str(&stdout).unwrap();
            let warnings = output["warnings"].as_array().unwrap();
            assert_eq!(warnings.len(), 1, "{cmd:?}: {stdout}");
            // The warning still goes to stderr, too.
            assert_eq!(stderr, format!("WARNING {}\n", warnings[0].as_str().unwrap()), "{cmd:?}");
        }
    }

    #[test]
    fn test_check_machine_output() {
        let (result, stdout, _) = run_cmd(check_cmd("-"), Some(Format::Json), MAGIC);
        result.unwrap();
        let report: serde_json::Value = serde_json::from_str(&stdout).unwrap();
        assert_eq!(report["verdict"], "CLEAN");
        assert_eq!(report["path"], "-");

        let dir = tempfile::tempdir().unwrap();
        let missing = dir.path().join("missing.fxt");
        let (result, stdout, _) =
            run_cmd(check_cmd(missing.to_str().unwrap()), Some(Format::Json), b"");
        assert!(matches!(result, Err(fho::Error::ExitWithCode(EXIT_DATA_LOSS))), "{result:?}");
        let report: serde_json::Value = serde_json::from_str(&stdout).unwrap();
        assert_eq!(report["verdict"], "UNUSABLE");
    }

    /// A pipe whose reader has gone away.
    struct ClosedPipe;

    impl Write for ClosedPipe {
        fn write(&mut self, _: &[u8]) -> io::Result<usize> {
            Err(io::ErrorKind::BrokenPipe.into())
        }

        fn flush(&mut self) -> io::Result<()> {
            Ok(())
        }
    }

    #[test]
    fn test_closed_stdout_is_not_an_error() {
        // More output than `data` buffers, so that a write fails while it
        // reads the trace, not only in the final flush.
        let dir = tempfile::tempdir().unwrap();
        let input = write_trace(&dir, &many_records());
        let cases = [
            (data_cmd(&input, false), Ok(())),
            (category_stats_cmd(&input, false), Ok(())),
            (fidl_cmd(&input), Ok(())),
            // `check` still reports a trace that isn't CLEAN.
            (check_cmd(dir.path().join("missing.fxt").to_str().unwrap()), Err(EXIT_DATA_LOSS)),
        ];
        for format in [None, Some(Format::Json)] {
            for (cmd, expected) in &cases {
                let writer = MachineWriter::new_buffers(format, ClosedPipe, Vec::new());
                let result = run_with_stdin(&Dump { sub_cmd: cmd.clone() }, &b""[..], writer);
                match (result, expected) {
                    (Ok(()), Ok(())) => {}
                    (Err(fho::Error::ExitWithCode(code)), Err(expected)) if code == *expected => {}
                    (other, _) => panic!("{format:?} {cmd:?}: {other:?}"),
                }
            }
        }
    }

    #[test]
    fn test_closed_stderr_still_writes_all_of_stdout() {
        let dir = tempfile::tempdir().unwrap();
        let input = write_trace(&dir, &records_with_warning());
        for format in [None, Some(Format::Json)] {
            for cmd in
                [data_cmd(&input, false), category_stats_cmd(&input, false), fidl_cmd(&input)]
            {
                let (_, expected, _) = run_cmd(cmd.clone(), format, b"");
                let buffers = TestBuffers::default();
                let writer = MachineWriter::new_buffers(format, buffers.stdout.clone(), ClosedPipe);
                let result = run_with_stdin(&Dump { sub_cmd: cmd.clone() }, &b""[..], writer);
                assert!(result.is_ok(), "{format:?} {cmd:?}: {result:?}");
                assert_eq!(buffers.into_stdout_str(), expected, "{format:?} {cmd:?}");
            }
        }
    }
}
