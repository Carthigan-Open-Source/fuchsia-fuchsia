// Copyright 2025 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

use anyhow::Result;
use argh::{ArgsInfo, EarlyExit, FromArgs};
use fxt::profiler::ProfilerRecord;
use fxt::session::SessionParser;
use prettytable::{Table, row};
use std::collections::HashMap;
use std::fs::File;
use std::io::BufReader;
use std::process::ExitCode;

mod check;
mod check_command;
#[cfg(test)]
mod test_helpers;
mod trace_input;

/// Exit status for command-line usage errors.
const EXIT_USAGE: u8 = 2;

#[derive(FromArgs)]
/// Print information about an FXT file.
struct Args {
    #[argh(subcommand)]
    command: FxtDump,
}

#[derive(ArgsInfo, FromArgs, PartialEq, Debug)]
#[argh(subcommand)]
pub enum FxtDump {
    Dump(Dump),
    CategoryStats(CategoryStats),
    Fidl(FidlMessages),
    Check(check_command::Check),
}

#[derive(ArgsInfo, FromArgs, Debug, PartialEq)]
#[argh(
    subcommand,
    name = "dump",
    description = "Dump a human readable view of the trace",
    example = "fx fxtdump dump trace.fxt"
)]
pub struct Dump {
    #[argh(positional)]
    pub input: String,
    /// if set, immediately abort when encountering an invalid trace event.
    #[argh(switch)]
    /// if set, immediately abort when encountering an invalid trace event.
    pub strict: bool,
}

#[derive(ArgsInfo, FromArgs, Debug, PartialEq)]
#[argh(
    subcommand,
    name = "category_stats",
    description = "Print information about the count and total size of each category",
    example = "fx fxtdump category_stats trace.fxt"
)]
pub struct CategoryStats {
    #[argh(positional)]
    pub input: String,
    #[argh(switch)]
    /// if set, include a breakdown of the stats by name as well
    pub detailed: bool,

    /// if set, only include the top `limit` entries
    #[argh(option)]
    pub limit: Option<usize>,
}

#[derive(ArgsInfo, FromArgs, Debug, PartialEq)]
#[argh(
    subcommand,
    name = "fidl",
    description = "Print information about the FIDL messages in the trace",
    example = "fx fxtdump fidl trace.fxt"
)]
pub struct FidlMessages {
    #[argh(positional)]
    pub input: String,
}

fn format_size(size: usize) -> String {
    if size > 1024 { format!("{} KiB", size / 1024) } else { format!("{} bytes", size) }
}

fn dump<R: std::io::Read>(fxt: &mut SessionParser<R>, strict: bool) {
    let mut offset = 0;
    while let Some(record) = fxt.next() {
        match record {
            Ok(trace_record) => {
                println!("{:#010x}: {:?}", offset, trace_record);
            }
            Err(parse_err) => {
                if strict {
                    eprintln!("ERROR {:#}", parse_err);
                    return;
                } else {
                    eprintln!("WARNING {:#}", parse_err);
                }
            }
        }
        offset += fxt.parsed_bytes().len();
    }
}

#[derive(Default)]
struct Stats {
    count: usize,
    size_bytes: usize,
}

/// Returns the (category, name) that `category_stats` counts a record under.
fn record_category(trace_record: fxt::TraceRecord) -> (String, String) {
    match trace_record {
        fxt::TraceRecord::Event(event_record) => {
            (event_record.category.as_str().into(), event_record.name.as_str().into())
        }
        fxt::TraceRecord::Scheduling(_scheduling_record) => {
            ("kernel_sched".into(), "kernel:sched".into())
        }
        fxt::TraceRecord::Blob(blob_record) => {
            (blob_record.name.as_str().into(), blob_record.name.as_str().into())
        }
        fxt::TraceRecord::LargeBlob(large_blob_record) => {
            (large_blob_record.category.as_str().into(), large_blob_record.name.as_str().into())
        }
        fxt::TraceRecord::KernelObj(_kernel_obj_record) => {
            ("kernel:meta".into(), "kernel:meta".into())
        }
        fxt::TraceRecord::UserspaceObj(_user_obj_record) => {
            ("user:meta".into(), "user:meta".into())
        }
        fxt::TraceRecord::Log(_log_record) => ("log".into(), "log".into()),
        fxt::TraceRecord::ProviderEvent { .. } => ("metadata".into(), "metadata".into()),
        fxt::TraceRecord::Profiler(profiler_record) => {
            let name = match profiler_record {
                ProfilerRecord::Module(_) => "profiler:module",
                ProfilerRecord::Mapping(_) => "profiler:mmap",
                ProfilerRecord::Backtrace(_) => "profiler:backtrace",
            };
            ("profiler".into(), name.into())
        }
    }
}

fn category_stats<R: std::io::Read>(
    fxt: &mut SessionParser<R>,
    detailed: bool,
    limit: Option<usize>,
) {
    let mut category_name_counts = HashMap::<String, HashMap<String, Stats>>::new();

    while let Some(record) = fxt.next() {
        match record {
            Ok(trace_record) => {
                let (category, name) = record_category(trace_record);
                let name_map = category_name_counts.entry(category).or_insert(HashMap::new());
                let stats = name_map.entry(name).or_insert(Stats::default());
                stats.count += 1;
                stats.size_bytes += fxt.parsed_bytes().len();
            }
            Err(parse_err) => eprintln!("WARNING {:#}", parse_err),
        }
    }
    if detailed {
        let mut category_stats: Vec<_> = category_name_counts
            .into_iter()
            .map(|(category, name_map)| {
                let total_stats = name_map.values().fold(Stats::default(), |s1, s2| Stats {
                    count: s1.count + s2.count,
                    size_bytes: s1.size_bytes + s2.size_bytes,
                });
                let mut name_stats: Vec<_> = name_map.into_iter().collect();
                name_stats.sort_by(|a, b| b.1.size_bytes.cmp(&a.1.size_bytes));
                (category, total_stats, name_stats)
            })
            .collect();

        category_stats.sort_by(|a, b| b.1.size_bytes.cmp(&a.1.size_bytes));

        let num_categories = limit.unwrap_or(category_stats.len());
        for (category, total_stats, name_stats) in category_stats.into_iter().take(num_categories) {
            let mut table = Table::new();
            table.add_row(row![
                format!("Name (Category: {})", category),
                format!("Size  (Total: {})", format_size(total_stats.size_bytes)),
                format!("Count (Total: {})", total_stats.count)
            ]);
            let mut sorted_name_stats: Vec<_> = name_stats.into_iter().collect();
            sorted_name_stats.sort_by(|a, b| b.1.size_bytes.cmp(&a.1.size_bytes));
            let num_names = limit.unwrap_or(sorted_name_stats.len());
            for (name, stats) in sorted_name_stats.into_iter().take(num_names) {
                table.add_row(row![name, format_size(stats.size_bytes), stats.count]);
            }
            table.printstd();
        }
    } else {
        let mut flattened_counts: Vec<_> = category_name_counts
            .into_iter()
            .map(|(name, stats)| {
                (
                    name,
                    stats.into_iter().fold(Stats::default(), |s1, (_, s2)| Stats {
                        count: s1.count + s2.count,
                        size_bytes: s1.size_bytes + s2.size_bytes,
                    }),
                )
            })
            .collect();
        flattened_counts.sort_by(|a, b| b.1.size_bytes.cmp(&a.1.size_bytes));

        let mut table = Table::new();
        table.add_row(row!["Category", "Size", "Count"]);

        let num_categories = limit.unwrap_or(flattened_counts.len());
        for (category, Stats { count, size_bytes }) in
            flattened_counts.into_iter().take(num_categories)
        {
            table.add_row(row![category, format_size(size_bytes), count]);
        }
        table.printstd();
    }
}

fn fidl_messages<R: std::io::Read>(fxt: &mut SessionParser<R>) {
    let mut name_counts = std::collections::HashMap::new();
    for record in fxt {
        match record {
            Ok(fxt::TraceRecord::Event(fxt::EventRecord {
                payload: fxt::EventPayload::DurationBegin,
                category,
                name,
                ..
            })) => {
                if category == "kernel:ipc" && name != "ChannelMessage" {
                    *name_counts.entry(name.as_str().to_string()).or_insert(0) += 1;
                }
            }
            Ok(_) => {}
            Err(parse_err) => eprintln!("WARNING {:#}", parse_err),
        }
    }

    let mut counts: Vec<_> = name_counts.into_iter().collect();
    counts.sort_by(|a, b| a.1.cmp(&b.1).then_with(|| a.0.cmp(&b.0)));

    for (name, count) in counts {
        println!("{} {}", count, name);
    }
}

/// Parses the command-line arguments that follow the program name.
fn parse_args(command_name: &str, args: &[&str]) -> Result<Args, EarlyExit> {
    Args::from_args(&[command_name], &check_command::quote_stdin_path(args))
}

/// The exit status for an early exit from argument parsing: 0 after
/// `--help`, otherwise 2 for a usage error (`argh::from_env` would use 1,
/// which `check` uses for data loss).
fn early_exit_status(early_exit: &EarlyExit) -> u8 {
    match early_exit.status {
        Ok(()) => 0,
        Err(()) => EXIT_USAGE,
    }
}

fn main() -> Result<ExitCode> {
    let mut argv = Vec::new();
    for arg in std::env::args_os() {
        match arg.into_string() {
            Ok(arg) => argv.push(arg),
            Err(arg) => {
                eprintln!("Invalid utf8: {}", arg.to_string_lossy());
                return Ok(ExitCode::from(EXIT_USAGE));
            }
        }
    }
    let command_name = argv
        .first()
        .and_then(|arg0| std::path::Path::new(arg0).file_name())
        .map_or_else(|| "fxtdump".to_owned(), |name| name.to_string_lossy().into_owned());
    let args: Vec<&str> = argv.iter().skip(1).map(String::as_str).collect();
    let args = match parse_args(&command_name, &args) {
        Ok(args) => args,
        Err(early_exit) => {
            if early_exit.status.is_ok() {
                println!("{}", early_exit.output);
            } else {
                eprintln!("{}\nRun {command_name} --help for more information.", early_exit.output);
            }
            return Ok(ExitCode::from(early_exit_status(&early_exit)));
        }
    };

    match args.command {
        FxtDump::CategoryStats(CategoryStats { input, detailed, limit }) => {
            let file = File::open(input)?;
            let mut reader = BufReader::new(file);
            let mut session = SessionParser::new(&mut reader);
            category_stats(&mut session, detailed, limit)
        }
        FxtDump::Dump(Dump { input, strict }) => {
            let file = File::open(input)?;
            let mut reader = BufReader::new(file);
            let mut session = SessionParser::new(&mut reader);
            dump(&mut session, strict)
        }
        FxtDump::Fidl(FidlMessages { input }) => {
            let file = File::open(input)?;
            let mut reader = BufReader::new(file);
            let mut session = SessionParser::new(&mut reader);
            fidl_messages(&mut session)
        }
        FxtDump::Check(check) => {
            let status =
                check_command::run(&check, std::io::stdin().lock(), std::io::stdout().lock())?;
            return Ok(ExitCode::from(status));
        }
    }

    Ok(ExitCode::SUCCESS)
}

#[cfg(test)]
mod tests {
    use super::*;
    use check_command::{Check, OutputFormat};
    use fxt::profiler::{BacktraceRecord, MappingRecord, ModuleRecord};
    use fxt::{ProcessKoid, ThreadKoid};
    use test_helpers::provider_trace;

    fn parse(args: &[&str]) -> Result<Args, EarlyExit> {
        parse_args("fxtdump", args)
    }

    fn parse_check(args: &[&str]) -> Check {
        match parse(args) {
            Ok(Args { command: FxtDump::Check(check) }) => check,
            Ok(Args { command }) => panic!("{args:?} parsed as {command:?}"),
            Err(early_exit) => panic!("{args:?}: {}", early_exit.output),
        }
    }

    /// Returns the exit status for `args`, which must not parse.
    fn usage_status(args: &[&str]) -> u8 {
        match parse(args) {
            Ok(Args { command }) => panic!("{args:?} parsed as {command:?}"),
            Err(early_exit) => early_exit_status(&early_exit),
        }
    }

    /// Parses and runs a `check` command line with `stdin`; returns the exit
    /// status and stdout.
    fn run_check_args(args: &[&str], stdin: &[u8]) -> (u8, String) {
        let check = parse_check(args);
        let mut out = Vec::new();
        let status = check_command::run(&check, stdin, &mut out).unwrap();
        (status, String::from_utf8(out).unwrap())
    }

    #[test]
    fn check_arguments_are_parsed() {
        assert_eq!(
            parse_check(&["check", "t.fxt"]),
            Check { input: "t.fxt".to_owned(), format: OutputFormat::Text, expect_providers: None }
        );
        assert_eq!(
            parse_check(&["check", "--format", "json", "t.fxt", "--expect-providers", " a, b"]),
            Check {
                input: "t.fxt".to_owned(),
                format: OutputFormat::Json,
                expect_providers: Some(" a, b".to_owned()),
            }
        );
    }

    #[test]
    fn check_accepts_dash_for_stdin_anywhere() {
        for args in [
            &["check", "-"][..],
            &["check", "-", "--format", "json"],
            &["check", "--format", "json", "-"],
            &["check", "--expect-providers", "a", "-", "--format", "text"],
            &["check", "--", "-"],
        ] {
            assert_eq!(parse_check(args).input, "-", "{args:?}");
        }
    }

    #[test]
    fn usage_errors_exit_with_2() {
        for args in [
            &[][..],
            &["check"],
            &["check", "--format", "xml", "t.fxt"],
            &["check", "--format", "markdown", "t.fxt"],
            &["check", "--bogus-flag", "t.fxt"],
            &["check", "t.fxt", "--format"],
            &["check", "t.fxt", "t.fxt"],
            &["check", "t.fxt", "--expect-providers"],
            &["check", "-", "-"],
            &["bogus"],
        ] {
            assert_eq!(usage_status(args), EXIT_USAGE, "{args:?}");
        }
    }

    #[test]
    fn help_exits_with_0() {
        for args in [&["--help"][..], &["check", "--help"], &["help", "check"]] {
            match parse(args) {
                Ok(_) => panic!("{args:?} parsed"),
                Err(early_exit) => {
                    assert_eq!(early_exit_status(&early_exit), 0, "{args:?}");
                    assert!(early_exit.output.contains("check"), "{}", early_exit.output);
                }
            }
        }
    }

    #[test]
    fn clean_trace_on_stdin_exits_with_0() {
        let (status, out) =
            run_check_args(&["check", "-", "--format", "json"], &provider_trace(&[]));
        assert_eq!(status, 0);
        let report: serde_json::Value = serde_json::from_str(&out).unwrap();
        assert_eq!(report["verdict"], "CLEAN");
        assert_eq!(report["path"], "-");
        assert_eq!(report["schema_version"], 1);
    }

    #[test]
    fn buffer_full_trace_exits_with_1() {
        let data = provider_trace(&[test_helpers::buffer_full(test_helpers::STARNIX_PROVIDER_ID)]);
        let (status, out) = run_check_args(&["check", "-"], &data);
        assert_eq!(status, 1);
        assert!(out.starts_with("### FXT Check: TRUNCATED\n"), "{out}");
    }

    #[test]
    fn missing_provider_exits_with_1() {
        let (status, out) = run_check_args(
            &[
                "check",
                "--format",
                "json",
                "-",
                "--expect-providers",
                "starnix_kernel.cm,scenic.cm",
            ],
            &provider_trace(&[]),
        );
        assert_eq!(status, 1);
        let report: serde_json::Value = serde_json::from_str(&out).unwrap();
        assert_eq!(report["verdict"], "UNUSABLE");
        assert_eq!(report["missing_providers"], serde_json::json!(["scenic.cm"]));
    }

    #[test]
    fn missing_file_exits_with_1() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("missing.fxt");
        let (status, out) = run_check_args(&["check", path.to_str().unwrap()], b"");
        assert_eq!(status, 1);
        assert!(out.starts_with("### FXT Check: UNUSABLE\n"), "{out}");
    }

    #[test]
    fn profiler_records_have_a_category() {
        let process = ProcessKoid(1);
        let thread = ThreadKoid(2);
        let module = ProfilerRecord::Module(ModuleRecord {
            timestamp: 0,
            process,
            thread,
            module_id: 3,
            name: "libc.so".into(),
            build_id: vec![0xAB],
        });
        let mapping = ProfilerRecord::Mapping(MappingRecord {
            timestamp: 0,
            process,
            thread,
            module_id: 3,
            start_addr: 0x1000,
            range: 0x2000,
            vaddr: 0,
            flags: 0b101,
        });
        let backtrace = ProfilerRecord::Backtrace(BacktraceRecord {
            timestamp: 0,
            process,
            thread,
            num_records: 1,
            data: vec![0x1234],
        });
        for (record, name) in [
            (module, "profiler:module"),
            (mapping, "profiler:mmap"),
            (backtrace, "profiler:backtrace"),
        ] {
            assert_eq!(
                record_category(fxt::TraceRecord::Profiler(record)),
                ("profiler".to_owned(), name.to_owned())
            );
        }
    }
}
