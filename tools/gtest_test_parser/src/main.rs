// Copyright 2026 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

use std::io::{self, BufRead, BufReader, Read, Write};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::{env, fs};

use anyhow::{Context, Result};
use argh::FromArgs;
use gtest_test_parser::{
    ChildExit, DEFAULT_SIGNAL_GRACE_PERIOD, SupervisedChild, TerminationSignals, TestResult,
    WaitOutcome, parse, parse_str_detailed,
};

const TEST_OUTPUT_SUMMARY_PATH_ENV_KEY: &str = "TEST_OUTPUT_SUMMARY_PATH";

#[derive(FromArgs, Debug)]
/// Reads stdout from the test command (or from --file/stdin if no command given),
/// and writes a JSON formatted summary of parsed GTest cases.
struct Args {
    /// path to a log file to parse instead of running a subprocess command.
    #[argh(option)]
    file: Option<PathBuf>,

    /// path to write the output JSON summary to. Overrides TEST_OUTPUT_SUMMARY_PATH.
    #[argh(option)]
    output_summary: Option<PathBuf>,

    /// test command and arguments to execute.
    #[argh(positional, greedy)]
    command: Vec<String>,
}

fn write_summary(summary_path: &Path, result: &TestResult) -> Result<()> {
    if let Some(parent_dir) = summary_path.parent() {
        if !parent_dir.as_os_str().is_empty() {
            fs::create_dir_all(parent_dir)
                .with_context(|| format!("error creating directory {}", parent_dir.display()))?;
        }
    }
    let file = fs::File::create(summary_path)
        .with_context(|| format!("error creating summary file {}", summary_path.display()))?;
    let mut writer = io::BufWriter::new(file);
    serde_json::to_writer_pretty(&mut writer, result)
        .context("error writing test summary JSON to file")?;
    writer.flush().context("error flushing test summary file")?;
    Ok(())
}

struct CommandOutput {
    child_exit: ChildExit,
    captured_text: String,
    outcome: Result<WaitOutcome>,
}

fn run_command(binary: &str, command_arguments: &[String]) -> CommandOutput {
    let start = (|| -> Result<_> {
        let signals = TerminationSignals::register()
            .context("error registering termination signal handlers")?;
        let child = Command::new(binary)
            .args(command_arguments)
            .stdout(Stdio::piped())
            .stderr(Stdio::inherit())
            .spawn()
            .with_context(|| format!("error running test binary {binary}"))?;
        Ok((signals, child))
    })();
    let (signals, mut child) = match start {
        Ok(started) => started,
        Err(err) => {
            return CommandOutput {
                child_exit: ChildExit::StartFailed,
                captured_text: String::new(),
                outcome: Err(err),
            };
        }
    };

    let mut captured_lines = Vec::new();
    let run = (|| -> Result<_> {
        let child_stdout = child.stdout.take().expect("child stdout was piped");
        let supervised_child = SupervisedChild::new(child, signals, DEFAULT_SIGNAL_GRACE_PERIOD)
            .context("error starting signal forwarder for test binary process")?;

        let mut reader = BufReader::new(child_stdout);
        let stdout = io::stdout();
        let mut out = stdout.lock();
        let mut line_buf = Vec::new();

        while reader.read_until(b'\n', &mut line_buf)? > 0 {
            out.write_all(&line_buf)?;
            out.flush()?;
            let line_str = String::from_utf8_lossy(&line_buf);
            captured_lines.push(line_str.trim_end_matches(&['\r', '\n'][..]).to_string());
            line_buf.clear();
        }

        supervised_child.wait().context("error waiting for test binary process")
    })();
    let captured_text = captured_lines.join("\n");
    let outcome = match run {
        Ok(outcome) => outcome,
        Err(err) => {
            return CommandOutput {
                child_exit: ChildExit::Abnormal,
                captured_text,
                outcome: Err(err),
            };
        }
    };

    let child_exit = match outcome.status.code() {
        _ if outcome.signaled => ChildExit::Abnormal,
        Some(0) => ChildExit::Success,
        Some(1) => ChildExit::TestFailure,
        _ => ChildExit::Abnormal,
    };
    CommandOutput { child_exit, captured_text, outcome: Ok(outcome) }
}

fn main() -> Result<()> {
    let args: Args = argh::from_env();

    if args.file.is_some() && !args.command.is_empty() {
        anyhow::bail!("Cannot specify both --file and a command to run");
    }

    let output_summary_path = args
        .output_summary
        .or_else(|| env::var_os(TEST_OUTPUT_SUMMARY_PATH_ENV_KEY).map(PathBuf::from));

    if args.command.is_empty() {
        let bytes = if let Some(file_path) = args.file {
            fs::read(&file_path)
                .with_context(|| format!("error reading input file {}", file_path.display()))?
        } else {
            let mut buffer = Vec::new();
            io::stdin().read_to_end(&mut buffer).context("error reading stdin")?;
            buffer
        };
        let result = TestResult {
            cases: parse(&bytes),
            setup_succeeded: None,
            teardown_succeeded: None,
            exit_code: None,
        };
        if let Some(summary_path) = output_summary_path {
            write_summary(&summary_path, &result)?;
        } else {
            // In --file or stdin mode, logs were not mirrored to stdout, so outputting
            // JSON summary to stdout is clean and expected.
            let stdout = io::stdout();
            let mut handle = stdout.lock();
            serde_json::to_writer_pretty(&mut handle, &result)
                .context("error writing test summary JSON to stdout")?;
            writeln!(handle)?;
        }
        return Ok(());
    }

    let output = run_command(&args.command[0], &args.command[1..]);
    let parsed = parse_str_detailed(&output.captured_text);
    let (setup_succeeded, teardown_succeeded) = output.child_exit.lifecycle(&parsed).to_flags();
    let result = TestResult {
        cases: parsed.cases,
        setup_succeeded,
        teardown_succeeded,
        exit_code: output.outcome.as_ref().ok().and_then(|outcome| outcome.status.code()),
    };

    let write_result =
        output_summary_path.as_deref().map(|summary_path| write_summary(summary_path, &result));
    let outcome = output.outcome?;
    if let Some(write_result) = write_result {
        write_result?;
    }

    let process_exit_code = if !outcome.status.success() {
        outcome.status.code().unwrap_or(1)
    } else if outcome.signaled {
        1
    } else {
        0
    };
    if process_exit_code != 0 {
        std::process::exit(process_exit_code);
    }

    Ok(())
}
