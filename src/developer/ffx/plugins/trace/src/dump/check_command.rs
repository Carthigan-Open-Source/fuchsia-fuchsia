// Copyright 2026 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

//! The `check` subcommand: argument handling, output and exit status.

use crate::check::{CheckReport, Verdict, check_bytes};
use crate::trace_input::{STDIN_PATH, read_trace};
use argh::{ArgsInfo, FromArgs};
use std::io::{self, Read, Write};
use std::str::FromStr;

/// Exit status for a CLEAN verdict.
pub const EXIT_CLEAN: u8 = 0;
/// Exit status for a TRUNCATED or UNUSABLE verdict.
pub const EXIT_DATA_LOSS: u8 = 1;

#[derive(ArgsInfo, FromArgs, Debug, PartialEq)]
#[argh(
    subcommand,
    name = "check",
    description = "Report trace data that is lost or that trace_processor can't see",
    example = "fx fxtdump check trace.fxt.zst --format json --expect-providers starnix_kernel.cm",
    note = "TRACE may be a .fxt file, a zstd- or gzip-compressed one, or - for stdin.",
    error_code(0, "the trace is CLEAN"),
    error_code(1, "the trace is TRUNCATED or UNUSABLE (including when it can't be read)"),
    error_code(2, "usage error")
)]
pub struct Check {
    /// trace file to check, or - to read stdin
    #[argh(positional, arg_name = "trace")]
    pub input: String,
    /// output format: text (default) or json
    #[argh(option, default = "OutputFormat::Text")]
    pub format: OutputFormat,
    /// comma-separated provider names that must be present
    #[argh(option)]
    pub expect_providers: Option<String>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum OutputFormat {
    Text,
    Json,
}

impl FromStr for OutputFormat {
    type Err = String;

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        match s {
            "text" => Ok(OutputFormat::Text),
            "json" => Ok(OutputFormat::Json),
            _ => Err(format!("expected text or json, got '{s}'")),
        }
    }
}

/// Splits `--expect-providers` on commas, trimming whitespace and dropping
/// empty entries.
fn parse_expect_providers(value: Option<&str>) -> Vec<&str> {
    value
        .unwrap_or_default()
        .split(',')
        .map(|name| name.trim_matches(is_python_whitespace))
        .filter(|name| !name.is_empty())
        .collect()
}

/// Whether `c` is trimmed from `--expect-providers` entries (Unicode
/// whitespace plus ASCII information separators U+001C..U+001F).
fn is_python_whitespace(c: char) -> bool {
    c.is_whitespace() || ('\u{1c}'..='\u{1f}').contains(&c)
}

/// Moves a bare `-` (the stdin path) given as `check`'s positional argument
/// behind a `--`.
///
/// argh takes every argument that starts with `-` as an option, so it would
/// reject `fxtdump check -` as an unrecognized argument. `check` has a
/// single positional argument, so moving it to the end keeps its meaning.
/// Arguments outside `check`, values of `check`'s options, and arguments
/// after an explicit `--` are left alone.
pub fn quote_stdin_path<'a>(args: &[&'a str]) -> Vec<&'a str> {
    let mut args = args.to_vec();
    let Some(check_index) = args.iter().position(|arg| !arg.starts_with('-')) else {
        return args;
    };
    if args[check_index] != "check" {
        return args;
    }
    let mut i = check_index + 1;
    while i < args.len() {
        match args[i] {
            "--" => return args,
            "--format" | "--expect-providers" => i += 2,
            STDIN_PATH => {
                args.remove(i);
                args.extend(["--", STDIN_PATH]);
                return args;
            }
            _ => i += 1,
        }
    }
    args
}

/// Checks the trace named by `check`, writes the report to `out`, and
/// returns the exit status.
///
/// A trace that can't be read or decompressed gives an UNUSABLE report, not
/// an error; only a failure to write `out` is an error.
pub fn run(check: &Check, stdin: impl Read, mut out: impl Write) -> io::Result<u8> {
    let path = check.input.as_str();
    let expect_providers = parse_expect_providers(check.expect_providers.as_deref());
    let report = match read_trace(path, stdin) {
        Ok(data) => check_bytes(&data, Some(path), &expect_providers),
        Err(e) => CheckReport::unusable(path, e.to_string()),
    };
    match check.format {
        OutputFormat::Json => writeln!(out, "{}", report.to_json_string())?,
        OutputFormat::Text => write!(out, "{}", format_text(&report))?,
    }
    out.flush()?;
    Ok(if report.verdict() == Verdict::Clean { EXIT_CLEAN } else { EXIT_DATA_LOSS })
}

/// Renders the report as Markdown for people to read, including a summary,
/// Perfetto and provider tables, and a table of remaining diagnostic fields.
/// Tools should read `--format json` instead.
pub fn format_text(report: &CheckReport) -> String {
    let perfetto = report.perfetto();
    let mut lines = vec![
        format!("### FXT Check: {}", report.verdict()),
        String::new(),
        format!(
            "- File: `{}` ({} bytes, {} records)",
            report.path().unwrap_or("(in memory)"),
            report.file_bytes(),
            report.records()
        ),
    ];
    lines.extend(report.reasons().iter().map(|reason| format!("- {reason}")));
    lines.extend([
        String::new(),
        "| perfetto status | blobs | malformed | payload bytes | packets |".to_owned(),
        "| --- | --- | --- | --- | --- |".to_owned(),
        format!(
            "| {} | {} | {} | {} | {} |",
            perfetto.status(),
            perfetto.blobs(),
            perfetto.malformed_blobs(),
            perfetto.payload_bytes(),
            perfetto.packets()
        ),
        String::new(),
        "| provider | id | records | bytes | buffer full events |".to_owned(),
        "| --- | --- | --- | --- | --- |".to_owned(),
    ]);
    lines.extend(report.providers_by_bytes().into_iter().map(|p| {
        format!(
            "| {} | {} | {} | {} | {} |",
            p.name(),
            p.provider_id(),
            p.records(),
            p.bytes(),
            p.buffer_full_events()
        )
    }));

    let list = |items: &mut dyn Iterator<Item = String>| {
        let items: Vec<String> = items.collect();
        if items.is_empty() { "none".to_owned() } else { items.join(", ") }
    };
    let details = [
        ("parsed bytes", report.parsed_bytes().to_string()),
        ("magic number", if report.magic_ok() { "ok" } else { "missing" }.to_owned()),
        ("parse error", report.parse_error().unwrap_or("none").to_owned()),
        ("records without provider", report.records_without_provider().to_string()),
        ("oversized large records", report.oversized_large_records().to_string()),
        ("missing providers", list(&mut report.missing_providers().iter().cloned())),
        (
            "perfetto first malformed offset",
            perfetto.first_malformed_offset().map_or_else(|| "none".to_owned(), |o| o.to_string()),
        ),
        ("perfetto dropped blobs", perfetto.dropped_blobs().to_string()),
        ("perfetto corruptions", perfetto.corruptions().to_string()),
        (
            "perfetto corrupt offsets",
            list(&mut perfetto.corrupt_offsets().iter().map(u64::to_string)),
        ),
        (
            "perfetto bytes after first corruption",
            perfetto.bytes_after_first_corruption().to_string(),
        ),
        ("perfetto trailing missing bytes", perfetto.trailing_missing_bytes().to_string()),
    ];
    lines.extend([String::new(), "| detail | value |".to_owned(), "| --- | --- |".to_owned()]);
    lines.extend(details.into_iter().map(|(name, value)| format!("| {name} | {value} |")));

    let mut text = lines.join("\n");
    text.push('\n');
    text
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::test_helpers::{
        STARNIX_PROVIDER_ID, buffer_full, gzip, packet, perfetto_blob, provider_trace as trace,
        words_bytes, write_temp, zstd,
    };
    use serde_json::Value;
    use std::path::Path;

    fn check_command(input: &Path, format: OutputFormat, expect: Option<&str>) -> Check {
        Check {
            input: input.to_str().unwrap().to_owned(),
            format,
            expect_providers: expect.map(str::to_owned),
        }
    }

    /// Runs `check` and returns (exit status, stdout).
    fn run_check(check: &Check, stdin: &[u8]) -> (u8, String) {
        let mut out = Vec::new();
        let code = run(check, stdin, &mut out).unwrap();
        (code, String::from_utf8(out).unwrap())
    }

    fn run_json(check: &Check, stdin: &[u8]) -> (u8, Value) {
        let (code, out) = run_check(check, stdin);
        assert!(out.ends_with("}\n"), "{out}");
        (code, serde_json::from_str(&out).unwrap())
    }

    // MainTest.test_json_output_and_exit_code
    #[test]
    fn json_output_and_exit_code_for_gzip_trace() {
        let dir = tempfile::tempdir().unwrap();
        let path =
            write_temp(&dir, "trace.fxt.gz", &gzip(&trace(&[buffer_full(STARNIX_PROVIDER_ID)])));
        let (code, report) = run_json(&check_command(&path, OutputFormat::Json, None), b"");
        assert_eq!(code, EXIT_DATA_LOSS);
        assert_eq!(report["verdict"], "TRUNCATED");
        assert_eq!(report["providers"][0]["buffer_full_events"], 1);
        assert_eq!(report["perfetto"]["status"], "ABSENT");
        assert_eq!(report["path"], path.to_str().unwrap());
        assert_eq!(report["schema_version"], 1);
    }

    // MainTest.test_expect_providers_flag
    #[test]
    fn expect_providers_flag_is_trimmed_and_missing_ones_are_unusable() {
        let dir = tempfile::tempdir().unwrap();
        let path = write_temp(&dir, "trace.fxt", &trace(&[]));
        let check =
            check_command(&path, OutputFormat::Json, Some(" starnix_kernel.cm, scenic.cm ,"));
        let (code, report) = run_json(&check, b"");
        assert_eq!(code, EXIT_DATA_LOSS);
        assert_eq!(report["missing_providers"], serde_json::json!(["scenic.cm"]));
        assert_eq!(report["verdict"], "UNUSABLE");
    }

    #[test]
    fn present_expected_providers_keep_the_trace_clean() {
        let dir = tempfile::tempdir().unwrap();
        let path = write_temp(&dir, "trace.fxt", &trace(&[]));
        let check = check_command(&path, OutputFormat::Json, Some(" , starnix_kernel.cm ,, "));
        let (code, report) = run_json(&check, b"");
        assert_eq!(code, EXIT_CLEAN);
        assert_eq!(report["verdict"], "CLEAN");
        assert_eq!(report["missing_providers"], serde_json::json!([]));
    }

    #[test]
    fn parse_expect_providers_trims_and_drops_empty_entries() {
        assert!(parse_expect_providers(None).is_empty());
        assert!(parse_expect_providers(Some("")).is_empty());
        assert!(parse_expect_providers(Some(" , ,")).is_empty());
        assert_eq!(parse_expect_providers(Some(" a, b ,,a")), ["a", "b", "a"]);
    }

    #[test]
    fn parse_expect_providers_trims_python_whitespace() {
        // Python's `str.strip` removes the information separators U+001C..U+001F
        // as well as Unicode whitespace, but not U+200B (zero width space).
        assert_eq!(
            parse_expect_providers(Some("\u{1c}a\u{1f},\u{1d}\u{1e}, \u{a0}b\u{85}\t,\u{200b}c")),
            ["a", "b", "\u{200b}c"]
        );
    }

    // MainTest.test_zst_trace_is_decompressed, through the command.
    #[test]
    fn zst_trace_is_decompressed() {
        let dir = tempfile::tempdir().unwrap();
        let data = trace(&[perfetto_blob(&packet(5))]);
        let path = write_temp(&dir, "trace.fxt.zst", &zstd(&data));
        let (code, report) = run_json(&check_command(&path, OutputFormat::Json, None), b"");
        assert_eq!(code, EXIT_CLEAN);
        assert_eq!(report["verdict"], "CLEAN");
        assert_eq!(report["perfetto"]["packets"], 1);
        // Sizes are of the decompressed trace.
        assert_eq!(report["file_bytes"], data.len());
        assert_eq!(report["parsed_bytes"], data.len());
    }

    // MainTest.test_unreadable_trace_is_unusable
    #[test]
    fn unreadable_trace_is_unusable() {
        for (name, content) in [
            ("trace.fxt.gz", Some(&b"not gzip"[..])),
            ("trace.fxt.zst", Some(&b"not zstd"[..])),
            ("-missing.fxt", None),
        ] {
            let dir = tempfile::tempdir().unwrap();
            let path = dir.path().join(name);
            if let Some(content) = content {
                std::fs::write(&path, content).unwrap();
            }
            let (code, report) = run_json(&check_command(&path, OutputFormat::Json, None), b"");
            assert_eq!(code, EXIT_DATA_LOSS, "{name}");
            assert_eq!(report["verdict"], "UNUSABLE", "{name}");
            let reasons = report["reasons"].as_array().unwrap();
            assert_eq!(reasons.len(), 1, "{name}");
            assert!(reasons[0].as_str().unwrap().contains(name), "{name}: {reasons:?}");
            assert_eq!(report["path"], path.to_str().unwrap(), "{name}");
            assert_eq!(report["file_bytes"], 0, "{name}");
            assert_eq!(report["magic_ok"], false, "{name}");
        }
    }

    #[test]
    fn unreadable_trace_ignores_expected_providers() {
        // As in fxt_check.py, no check runs on an unreadable trace.
        let dir = tempfile::tempdir().unwrap();
        let check =
            check_command(&dir.path().join("missing.fxt"), OutputFormat::Json, Some("scenic.cm"));
        let (code, report) = run_json(&check, b"");
        assert_eq!(code, EXIT_DATA_LOSS);
        assert_eq!(report["missing_providers"], serde_json::json!([]));
    }

    #[test]
    fn empty_gzip_trace_gets_the_empty_input_report() {
        // fxt_check.py reads both an empty .gz and a gzip of no bytes as an
        // empty trace and reports its missing magic number, not a gzip error.
        // Expected report produced by fxt_check.py on both, plus
        // `schema_version`.
        for (name, content) in [("empty.fxt.gz", Vec::new()), ("no_bytes.fxt.gz", gzip(b""))] {
            let dir = tempfile::tempdir().unwrap();
            let path = write_temp(&dir, name, &content);
            let (code, report) = run_json(&check_command(&path, OutputFormat::Json, None), b"");
            assert_eq!(code, EXIT_DATA_LOSS, "{name}");
            let expected = serde_json::json!({
                "path": path.to_str().unwrap(),
                "schema_version": 1,
                "verdict": "UNUSABLE",
                "reasons": ["no FXT magic number at offset 0"],
                "file_bytes": 0,
                "parsed_bytes": 0,
                "records": 0,
                "magic_ok": false,
                "parse_error": null,
                "records_without_provider": 0,
                "oversized_large_records": 0,
                "first_oversized_large_record_offset": null,
                "missing_providers": [],
                "providers": [],
                "perfetto": {
                    "blobs": 0,
                    "malformed_blobs": 0,
                    "first_malformed_offset": null,
                    "dropped_blobs": 0,
                    "payload_bytes": 0,
                    "packets": 0,
                    "corrupt_offsets": [],
                    "corruptions": 0,
                    "bytes_after_first_corruption": 0,
                    "trailing_missing_bytes": 0,
                    "status": "ABSENT"
                }
            });
            assert_eq!(report, expected, "{name}");
        }
    }

    #[test]
    fn directory_is_unusable() {
        let dir = tempfile::tempdir().unwrap();
        let (code, report) = run_json(&check_command(dir.path(), OutputFormat::Json, None), b"");
        assert_eq!(code, EXIT_DATA_LOSS);
        assert_eq!(report["verdict"], "UNUSABLE");
    }

    // MainTest.test_markdown_clean
    #[test]
    fn text_output_for_clean_trace() {
        let dir = tempfile::tempdir().unwrap();
        let path = write_temp(&dir, "trace.fxt", &trace(&[perfetto_blob(&packet(5))]));
        let (code, out) = run_check(&check_command(&path, OutputFormat::Text, None), b"");
        assert_eq!(code, EXIT_CLEAN);
        assert!(out.contains("### FXT Check: CLEAN"), "{out}");
        assert!(out.contains("| starnix_kernel.cm | 7 |"), "{out}");
        assert!(serde_json::from_str::<Value>(&out).is_err());
        let expected = format!(
            "\
### FXT Check: CLEAN

- File: `{}` (64 bytes, 4 records)

| perfetto status | blobs | malformed | payload bytes | packets |
| --- | --- | --- | --- | --- |
| OK | 1 | 0 | 7 | 1 |

| provider | id | records | bytes | buffer full events |
| --- | --- | --- | --- | --- |
| starnix_kernel.cm | 7 | 1 | 16 | 0 |

| detail | value |
| --- | --- |
| parsed bytes | 64 |
| magic number | ok |
| parse error | none |
| records without provider | 0 |
| oversized large records | 0 |
| missing providers | none |
| perfetto first malformed offset | none |
| perfetto dropped blobs | 0 |
| perfetto corruptions | 0 |
| perfetto corrupt offsets | none |
| perfetto bytes after first corruption | 0 |
| perfetto trailing missing bytes | 0 |
",
            path.display()
        );
        assert_eq!(out, expected);
    }

    #[test]
    fn text_output_lists_problems() {
        // A buffer-full event and a packet whose last 3 bytes are missing.
        let data = trace(&[buffer_full(STARNIX_PROVIDER_ID), perfetto_blob(&packet(5)[..4])]);
        let report = check_bytes(&data, Some("t.fxt"), &["scenic.cm", "other.cm"]);
        let text = format_text(&report);
        assert!(text.starts_with("### FXT Check: UNUSABLE\n"), "{text}");
        assert!(text.contains("\n- providers missing: scenic.cm, other.cm\n"), "{text}");
        assert!(
            text.contains(
                "\n- provider 'starnix_kernel.cm' buffer filled 1 time(s); records dropped\n"
            ),
            "{text}"
        );
        assert!(text.contains("\n- last Perfetto packet cut off (3 bytes missing)\n"), "{text}");
        assert!(text.contains("\n| TRAILING | 1 | 0 | 4 | 0 |\n"), "{text}");
        assert!(text.contains("\n| starnix_kernel.cm | 7 | 1 | 16 | 1 |\n"), "{text}");
        assert!(text.contains("\n| missing providers | scenic.cm, other.cm |\n"), "{text}");
        assert!(text.contains("\n| perfetto trailing missing bytes | 3 |\n"), "{text}");
    }

    #[test]
    fn text_output_lists_corruptions() {
        // A bad tag in a short blob, then a good packet in the next one.
        let data = trace(&[perfetto_blob(&[0x12, 0x00]), perfetto_blob(&packet(2))]);
        let text = format_text(&check_bytes(&data, None, &[] as &[&str]));
        assert!(text.starts_with("### FXT Check: TRUNCATED\n"), "{text}");
        assert!(text.contains("\n| CORRUPT | 2 | 0 | 6 | 1 |\n"), "{text}");
        assert!(text.contains("\n| perfetto corruptions | 1 |\n"), "{text}");
        assert!(text.contains("\n| perfetto corrupt offsets | 0 |\n"), "{text}");
        assert!(text.contains("\n| perfetto bytes after first corruption | 6 |\n"), "{text}");
    }

    #[test]
    fn text_output_for_unreadable_trace() {
        let report = CheckReport::unusable("gone.fxt", "gone.fxt: No such file");
        let text = format_text(&report);
        assert!(text.starts_with("### FXT Check: UNUSABLE\n"), "{text}");
        assert!(text.contains("\n- File: `gone.fxt` (0 bytes, 0 records)\n"), "{text}");
        assert!(text.contains("\n- gone.fxt: No such file\n"), "{text}");
        assert!(text.contains("\n| ABSENT | 0 | 0 | 0 | 0 |\n"), "{text}");
        assert!(text.contains("\n| magic number | missing |\n"), "{text}");
    }

    #[test]
    fn text_output_reports_parse_errors_and_missing_magic() {
        let mut data = trace(&[]);
        // Still a one-word metadata record, so the walk goes on.
        data[2] = 0;
        // A zero-size record at the end.
        data.extend(words_bytes(&[0]));
        let parsed = data.len() - 8;
        let text = format_text(&check_bytes(&data, None, &[] as &[&str]));
        assert!(text.contains("\n- File: `(in memory)` ("), "{text}");
        assert!(text.contains("\n- no FXT magic number at offset 0\n"), "{text}");
        assert!(text.contains("\n| magic number | missing |\n"), "{text}");
        assert!(text.contains(&format!("\n| parsed bytes | {parsed} |\n")), "{text}");
        assert!(
            text.contains(&format!(
                "\n| parse error | bad record size 0 (type 0) at offset {parsed} |\n"
            )),
            "{text}"
        );
    }

    #[test]
    fn stdin_is_checked_and_reported_as_dash() {
        let data = trace(&[perfetto_blob(&packet(5))]);
        let check =
            Check { input: "-".to_owned(), format: OutputFormat::Json, expect_providers: None };
        for stdin in [data.clone(), zstd(&data), gzip(&data)] {
            let (code, report) = run_json(&check, &stdin);
            assert_eq!(code, EXIT_CLEAN);
            assert_eq!(report["path"], "-");
            assert_eq!(report["verdict"], "CLEAN");
            assert_eq!(report["file_bytes"], data.len());
            assert_eq!(report["perfetto"]["packets"], 1);
        }
    }

    #[test]
    fn empty_stdin_is_unusable() {
        let check =
            Check { input: "-".to_owned(), format: OutputFormat::Text, expect_providers: None };
        let (code, out) = run_check(&check, b"");
        assert_eq!(code, EXIT_DATA_LOSS);
        assert!(out.starts_with("### FXT Check: UNUSABLE\n"), "{out}");
        assert!(out.contains("- no FXT magic number at offset 0\n"), "{out}");
    }

    #[test]
    fn output_format_parses_text_and_json_only() {
        assert_eq!("text".parse::<OutputFormat>(), Ok(OutputFormat::Text));
        assert_eq!("json".parse::<OutputFormat>(), Ok(OutputFormat::Json));
        assert!("markdown".parse::<OutputFormat>().is_err());
        assert!("JSON".parse::<OutputFormat>().is_err());
    }

    #[test]
    fn quote_stdin_path_moves_a_bare_dash_behind_double_dash() {
        assert_eq!(quote_stdin_path(&["check", "-"]), ["check", "--", "-"]);
        assert_eq!(
            quote_stdin_path(&["check", "-", "--format", "json"]),
            ["check", "--format", "json", "--", "-"]
        );
        assert_eq!(
            quote_stdin_path(&["check", "--format", "text", "-", "--expect-providers", "a"]),
            ["check", "--format", "text", "--expect-providers", "a", "--", "-"]
        );
    }

    #[test]
    fn quote_stdin_path_leaves_other_arguments_alone() {
        // Option values, explicit `--`, file paths and other subcommands.
        for args in [
            &["check", "--expect-providers", "-", "t.fxt"][..],
            &["check", "--", "-"],
            &["check", "t.fxt"],
            &["check", "-missing.fxt"],
            &["dump", "-"],
            &["--help"],
            &[],
        ] {
            assert_eq!(quote_stdin_path(args), args);
        }
    }
}
