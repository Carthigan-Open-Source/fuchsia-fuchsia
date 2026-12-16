// Copyright 2025 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

use crate::env::EnvLike;
use crate::errors::TestRunError;
use crate::std_writer::StdWriter;
use crate::test_config::{OutputProcessor, TestConfig};
use std::borrow::Cow;
use std::path::{Path, PathBuf};
use std::process::{ExitStatus, Stdio};
use std::{fs, io};
use test_pilot_lib::invocation_log::CommandInvocationLog;
use test_pilot_lib::test_output::{
    OutputDirectory, TestResult, failure_reason_from_exit_status, is_fail_exit_status,
};
use tokio::io::AsyncReadExt;
use tokio::process::{self, Command};

const STDIO_BUFFER_SIZE: usize = 2 * 1024;
const ENV_PATH: &str = "PATH";
const ENV_LLVM_PROFILE_FILE: &str = "LLVM_PROFILE_FILE";
const ENV_TEST_OUTPUT_SUMMARY_PATH: &str = "TEST_OUTPUT_SUMMARY_PATH";

pub async fn run_test<E: EnvLike>(
    test_config: &TestConfig,
    outdir: &OutputDirectory<'_>,
    env_like: &E,
) -> Result<ExitStatus, TestRunError> {
    let mut log = CommandInvocationLog::new();
    let path_env_var_value = env_like.var(ENV_PATH).unwrap_or_default();
    let llvm_profile_file = env_like.var(ENV_LLVM_PROFILE_FILE).ok();

    let exit_status = run_test_inner(
        test_config,
        outdir,
        path_env_var_value.as_str(),
        llvm_profile_file.as_deref(),
        &mut log,
    )
    .await?;

    let _ = fs::write(outdir.execution_log(), serde_json::to_string_pretty(&log).unwrap());

    if let Ok(summary_path) = env_like.var(ENV_TEST_OUTPUT_SUMMARY_PATH) {
        copy_output_summary(&outdir.main_summary(), Path::new(&summary_path))?;
    }

    Ok(exit_status)
}

fn copy_output_summary(from: &Path, to: &Path) -> Result<(), TestRunError> {
    if let Some(parent) = to.parent() {
        if !parent.as_os_str().is_empty() {
            fs::create_dir_all(parent).map_err(|source| TestRunError::FailedToCopySummary {
                from: from.to_path_buf(),
                to: to.to_path_buf(),
                source,
            })?;
        }
    }

    if let (Ok(canonical_from), Ok(canonical_to)) = (fs::canonicalize(from), fs::canonicalize(to))
        && canonical_from == canonical_to
    {
        return Ok(());
    }

    fs::copy(from, to).map_err(|source| TestRunError::FailedToCopySummary {
        from: from.to_path_buf(),
        to: to.to_path_buf(),
        source,
    })?;

    Ok(())
}

async fn run_test_inner(
    test_config: &TestConfig,
    outdir: &OutputDirectory<'_>,
    path_env_var_value: &str,
    llvm_profile_file: Option<&str>,
    log: &mut CommandInvocationLog,
) -> Result<ExitStatus, TestRunError> {
    let mut main_summary = TestResult {
        output_dir: test_config.output_directory.to_string_lossy().to_string(),
        ..Default::default()
    };
    let mut cmd = create_test_launch_command(
        test_config,
        &outdir.test_config(),
        path_env_var_value,
        llvm_profile_file,
    );

    let exit_status = {
        let mut stdout_writer =
            StdWriter::new(outdir.test_invocation_stdout(), Box::new(io::stdout()))?;
        let mut stderr_writer =
            StdWriter::new(outdir.test_invocation_stderr(), Box::new(io::stderr()))?;
        let exit_status = run_command(&mut cmd, &mut stdout_writer, &mut stderr_writer).await?;
        log.record_test(
            &cmd,
            exit_status,
            stdout_writer.path_if_wrote().and_then(|p| outdir.make_relative(&p)),
            stderr_writer.path_if_wrote().and_then(|p| outdir.make_relative(&p)),
        );

        // Populate the main summary based on test run results.
        if let Some(stdout) = stdout_writer.path_if_wrote() {
            main_summary.output_files.push(
                outdir
                    .make_relative(&stdout)
                    .expect("stdout file is in output directory")
                    .to_string_lossy()
                    .to_string(),
            );
        }
        if let Some(stderr) = stderr_writer.path_if_wrote() {
            main_summary.output_files.push(
                outdir
                    .make_relative(&stderr)
                    .expect("stderr file is in output directory")
                    .to_string_lossy()
                    .to_string(),
            );
        }

        main_summary.exit_code = Some(exit_status.code().unwrap_or(-1));

        if !exit_status.success() && !is_fail_exit_status(exit_status) {
            eprintln!(
                "host test binary {0} returned bad exit status {1}",
                test_config.host_test_binary.display(),
                exit_status
            );
            eprintln!("see {0} for execution details", outdir.execution_log().display());
        }

        // stdout_writer and stderr_writer are dropped here, closing and maybe deleting their
        // respective output files.
        exit_status
    };

    let _merged = main_summary.maybe_merge_file(&outdir.test_summary())?;
    let test_reported_setup = main_summary.setup_succeeded.is_some();
    if !test_reported_setup {
        main_summary.setup_succeeded =
            Some(exit_status.success() || is_fail_exit_status(exit_status));
    }

    if main_summary.setup_succeeded == Some(false) && main_summary.failure_reason.is_none() {
        main_summary.failure_reason = failure_reason_from_exit_status(exit_status);
    }

    // We write the summary here, because post-processors may want to read it.
    main_summary.write(&outdir.main_summary())?;

    for output_processor in &test_config.output_processors {
        if (exit_status.success() && !output_processor.use_on_success)
            || (!exit_status.success() && !output_processor.use_on_failure)
        {
            continue;
        }

        if !output_processor
            .use_if_defined
            .iter()
            .all(|p| test_config.parameter_is_defined(p.as_str()))
        {
            continue;
        }

        let mut cmd = create_output_processor_command(
            test_config,
            &output_processor,
            &outdir.test_config(),
            path_env_var_value,
            llvm_profile_file.map(|_| "/dev/null"),
        );

        {
            let mut stdout_writer = StdWriter::new(
                outdir.postprocessor_invocation_stdout(&output_processor.binary),
                Box::new(io::stdout()),
            )?;
            let mut stderr_writer = StdWriter::new(
                outdir.postprocessor_invocation_stderr(&output_processor.binary),
                Box::new(io::stderr()),
            )?;
            let exit_status = run_command(&mut cmd, &mut stdout_writer, &mut stderr_writer).await?;
            log.record_postprocessor(
                &cmd,
                exit_status,
                stdout_writer.path_if_wrote().and_then(|p| outdir.make_relative(&p)),
                stderr_writer.path_if_wrote().and_then(|p| outdir.make_relative(&p)),
            );

            if !exit_status.success() && !is_fail_exit_status(exit_status) {
                eprintln!(
                    "output processor {0:?} returned bad exit status {1}",
                    output_processor.binary.display(),
                    exit_status
                );
                eprintln!("see {0:?} for execution details", outdir.execution_log());

                if main_summary.teardown_succeeded != Some(false) {
                    main_summary.teardown_succeeded = Some(false);
                    main_summary.write(&outdir.main_summary())?;
                }

                return Ok(exit_status);
            }

            if main_summary
                .maybe_merge_file(&outdir.postprocessor_summary(&output_processor.binary))?
            {
                // We write the summary here, because subsequent post-processors may want to read
                // it with all the changes made so far.
                main_summary.write(&outdir.main_summary())?;
            }

            // stdout_writer and stderr_writer are dropped here, closing and maybe deleting their
            // respective output files.
        }
    }

    // If the test did not report its own setup outcome, setup succeeded, and no
    // post-processor set teardown, assume teardown succeeded. Preserve
    // `teardown_succeeded == None` when the test explicitly reported
    // `setup_succeeded` without `teardown_succeeded` (for example, an
    // interrupted mid-case timeout).
    if !test_reported_setup
        && main_summary.setup_succeeded == Some(true)
        && main_summary.teardown_succeeded.is_none()
    {
        main_summary.teardown_succeeded = Some(true);
        main_summary.write(&outdir.main_summary())?;
    }

    Ok(exit_status)
}

/// Creates a `Command` that runs the test as specified in `test_config`.
fn create_test_launch_command(
    test_config: &TestConfig,
    test_config_path: &PathBuf,
    path_env_var_value: &str,
    llvm_profile_file: Option<&str>,
) -> Command {
    create_command(
        &test_config.resolved_host_test_binary(),
        test_config.resolved_host_test_args(test_config_path),
        path_env_var_value,
        llvm_profile_file,
    )
}

/// Creates a `Command` that runs an output processor as specified in `output_processor`.
fn create_output_processor_command(
    test_config: &TestConfig,
    output_processor: &OutputProcessor,
    test_config_path: &PathBuf,
    path_env_var_value: &str,
    llvm_profile_file: Option<&str>,
) -> Command {
    create_command(
        &output_processor.resolved_binary(test_config),
        output_processor.resolved_args(test_config, test_config_path),
        path_env_var_value,
        llvm_profile_file,
    )
}

fn create_command<'a>(
    binary: &PathBuf,
    args: Box<dyn Iterator<Item = Cow<'a, str>> + 'a>,
    path_env_var_value: &str,
    llvm_profile_file: Option<&str>,
) -> Command {
    let mut cmd = Command::new(binary);

    for arg in args {
        cmd.arg(arg.into_owned());
    }

    cmd.env_clear();
    cmd.env(ENV_PATH, path_env_var_value);
    if let Some(profile_file) = llvm_profile_file {
        cmd.env(ENV_LLVM_PROFILE_FILE, profile_file);
    }

    if let Ok(current_dir) = std::env::current_dir() {
        cmd.current_dir(current_dir);
    }

    cmd
}

/// Makes sure that the child process is killed and waited to remove zombie process on drop.
struct ChildProcess {
    inner: process::Child,
}

impl Drop for ChildProcess {
    fn drop(&mut self) {
        let _ = self.inner.kill();
        let _ = self.inner.wait();
    }
}

impl From<process::Child> for ChildProcess {
    fn from(inner: process::Child) -> Self {
        ChildProcess { inner }
    }
}

async fn run_command<W1: io::Write + Send, W2: io::Write + Send>(
    command: &mut Command,
    mut stdout_writer: W1,
    mut stderr_writer: W2,
) -> Result<ExitStatus, TestRunError> {
    let mut child: ChildProcess = command
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .map_err(|e| TestRunError::Spawn {
            path: command.as_std().get_program().into(),
            source: e,
        })?
        .into();

    let mut stdout = child.inner.stdout.take().unwrap();
    let mut stderr = child.inner.stderr.take().unwrap();

    let stdout_writer_handle = async move {
        let mut buf = [0; STDIO_BUFFER_SIZE];
        loop {
            let n = stdout.read(&mut buf).await.map_err(TestRunError::StdoutRead)?;
            if n > 0 {
                stdout_writer.write_all(&buf[..n]).map_err(TestRunError::StdoutWrite)?;
            } else {
                break;
            }
        }
        Ok::<(), TestRunError>(())
    };

    let stderr_writer_handle = async move {
        let mut buf = [0; STDIO_BUFFER_SIZE];
        loop {
            let n: usize = stderr.read(&mut buf).await.map_err(TestRunError::StderrRead)?;
            if n > 0 {
                stderr_writer.write_all(&buf[..n]).map_err(TestRunError::StderrWrite)?;
            } else {
                break;
            }
        }
        Ok::<(), TestRunError>(())
    };

    // TODO(b/294567408) : Support timeout.
    // The futures might block depending on underlying primitives, so we need to run this with more
    // than 1 thread to stream stdout and stderr in parallel. We will replace it with tokio when
    // available,
    let (stdout_status, stderr_status) = futures::join!(stdout_writer_handle, stderr_writer_handle);

    stdout_status?;
    stderr_status?;
    Ok(child.inner.wait().await.expect("Command wasn't running"))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::env::testutils::FakeEnv;
    use assert_matches::assert_matches;
    use rand::RngExt as _;
    use rand::distr::Alphanumeric;
    use serde_json::{Value, from_reader, json};
    use std::collections::HashMap;
    use std::io::Cursor;
    use std::os::unix::process::ExitStatusExt;
    use tempfile::tempdir;
    use test_pilot_lib::test_output::{FailureReason, TestCaseResult, TestStatus};

    const CURRENT_DIR: &str = "current_dir";

    #[fuchsia::test]
    async fn test_run_command_exit_code() {
        let mut stdout_buf = Cursor::new(Vec::new());
        let mut stderr_buf = Cursor::new(Vec::new());
        let mut cmd = Command::new("false");

        let status = run_command(&mut cmd, &mut stdout_buf, &mut stderr_buf).await.unwrap();

        let stdout_output = String::from_utf8(stdout_buf.into_inner()).unwrap();
        let stderr_output = String::from_utf8(stderr_buf.into_inner()).unwrap();

        assert_eq!(stdout_output, format!(""));
        assert_eq!(stderr_output, "");
        assert_eq!(status.code(), Some(1));
    }

    #[fuchsia::test]
    async fn test_run_command_stderr() {
        let mut stdout_buf = Cursor::new(Vec::new());
        let mut stderr_buf = Cursor::new(Vec::new());
        let mut cmd = Command::new("ls");
        cmd.arg("non-existent-file");

        let status = run_command(&mut cmd, &mut stdout_buf, &mut stderr_buf).await.unwrap();

        let stdout_output = String::from_utf8(stdout_buf.into_inner()).unwrap();
        let stderr_output = String::from_utf8(stderr_buf.into_inner()).unwrap();

        assert_eq!(stdout_output, format!(""));
        assert!(stderr_output.contains("non-existent-file"), "{}", stderr_output);
        assert!(!status.success(), "status: {}", status);
    }

    #[fuchsia::test]
    async fn test_run_command_large_stdout() {
        let mut stdout_buf = Cursor::new(Vec::new());
        let mut stderr_buf = Cursor::new(Vec::new());
        let mut cmd = Command::new("echo");
        let s: String = rand::rng()
            .sample_iter(&Alphanumeric)
            .take(STDIO_BUFFER_SIZE * 10 - 10)
            .map(char::from)
            .collect();
        cmd.arg(s.clone());

        let status = run_command(&mut cmd, &mut stdout_buf, &mut stderr_buf).await.unwrap();

        let stdout_output = String::from_utf8(stdout_buf.into_inner()).unwrap();
        let stderr_output = String::from_utf8(stderr_buf.into_inner()).unwrap();

        let len = stdout_output.len();
        // echo writes a new line at the end
        assert_eq!(stdout_output.as_bytes()[len - 1], 10);
        assert_eq!(stdout_output[..len - 1], s);
        assert_eq!(stderr_output, "");
        assert!(status.success(), "status: {}", status);
    }

    #[fuchsia::test]
    async fn test_run_command_large_stderr() {
        let mut stdout_buf = Cursor::new(Vec::new());
        let mut stderr_buf = Cursor::new(Vec::new());
        let s: String = rand::rng()
            .sample_iter(&Alphanumeric)
            .take(STDIO_BUFFER_SIZE * 10 - 10)
            .map(char::from)
            .collect();
        let mut cmd = Command::new("sh");
        cmd.arg("-c").arg(format!("echo '{}' >&2", s));

        let status = run_command(&mut cmd, &mut stdout_buf, &mut stderr_buf).await.unwrap();

        let stdout_output = String::from_utf8(stdout_buf.into_inner()).unwrap();
        let stderr_output = String::from_utf8(stderr_buf.into_inner()).unwrap();

        let len = stderr_output.len();
        // echo writes a new line at the end
        assert_eq!(stderr_output.as_bytes()[len - 1], 10);
        assert_eq!(stderr_output[..len - 1], s);
        assert_eq!(stdout_output, "");
        assert!(status.success(), "status: {}", status);
    }

    #[fuchsia::test]
    async fn test_run_command_invalid_command() {
        let mut stdout_buf = Cursor::new(Vec::new());
        let mut stderr_buf = Cursor::new(Vec::new());
        let mut cmd = Command::new("invalid-cmd");

        let err = run_command(&mut cmd, &mut stdout_buf, &mut stderr_buf)
            .await
            .expect_err("should have failed");

        assert_matches!(err, TestRunError::Spawn { path: _, source: _ });
    }

    #[fuchsia::test]
    async fn test_run_test() {
        let temp_dir = tempdir().expect("to create temporary directory");

        let config = TestConfig {
            host_test_binary: PathBuf::from("echo"),
            host_test_args: vec![String::from("should_end_up_in_test_stdout")],
            output_directory: temp_dir.path().to_path_buf(),
            output_processors: vec![OutputProcessor {
                binary: PathBuf::from("echo"),
                args: vec![String::from("should_end_up_in_proc_stdout")],
                use_on_success: true,
                use_on_failure: false,
                use_if_defined: vec![String::from("host_test_binary")],
            }],
            unknown: HashMap::new(),
        };

        let output_directory = OutputDirectory::new(&config.output_directory);
        let fake_env = FakeEnv::from_parts(&[], &[("PATH", "/usr/bin")]);
        let exit_status =
            run_test(&config, &output_directory, &fake_env).await.expect("run_test should succeed");

        assert_eq!(ExitStatus::from_raw(0), exit_status);
        assert_eq!(
            b"should_end_up_in_test_stdout\n".to_vec(),
            fs::read(output_directory.test_invocation_stdout())
                .expect("read from test stdout succeeds")
        );
        assert_eq!(
            b"should_end_up_in_proc_stdout\n".to_vec(),
            fs::read(output_directory.postprocessor_invocation_stdout(&PathBuf::from("echo")))
                .expect("read from post-processor stdout succeeds")
        );

        let mut summary_reader = std::io::BufReader::new(
            fs::File::open(output_directory.main_summary()).expect("can open main summary"),
        );
        let summary: TestResult =
            serde_json::from_reader(&mut summary_reader).expect("can parse main summary");
        assert_eq!(summary.output_dir, temp_dir.path().to_string_lossy().to_string());
        assert_eq!(summary.output_files, vec![String::from("test/invocation_stdout.txt")]);
        assert_eq!(summary.failure_reason, None);
        assert_eq!(summary.setup_succeeded, Some(true));
        assert_eq!(summary.teardown_succeeded, Some(true));
        assert_eq!(summary.exit_code, Some(0));

        let mut log_reader = std::io::BufReader::new(
            fs::File::open(&output_directory.execution_log()).expect("can open invocation log"),
        );
        let mut log: Value = from_reader(&mut log_reader).expect("can parse invocation log");
        normalize_current_dir(&mut log);

        assert_eq!(
            json!({
                "postprocessors": {
                    "echo": {
                        "args": ["should_end_up_in_proc_stdout"],
                        "current_dir": "current_dir",
                        "envs": {"PATH": "/usr/bin"},
                        "exit_status": 0,
                        "program_path": "echo",
                        "stdout_artifact": "echo/invocation_stdout.txt"
                    }
                },
                "test": {
                    "args": ["should_end_up_in_test_stdout"],
                    "current_dir": "current_dir",
                    "envs": {"PATH": "/usr/bin"},
                    "exit_status": 0,
                    "program_path": "echo",
                    "stdout_artifact": "test/invocation_stdout.txt"
                }
            }),
            log
        );

        temp_dir.close().expect("temp directory successfully closed");
    }

    #[fuchsia::test]
    async fn test_run_test_copies_output_summary_when_env_defined() {
        let temp_dir = tempdir().expect("to create temporary directory");
        let summary_dir = tempdir().expect("to create summary directory");
        let copied_summary_path = summary_dir.path().join("nested").join("copied_summary.json");
        let postprocessor_summary_source = summary_dir.path().join("postprocessor_summary.json");
        fs::write(
            &postprocessor_summary_source,
            serde_json::to_string_pretty(&json!({
                "output_files": ["cp/extra.txt"],
                "cases": [
                    {
                        "display_name": "postprocessor_case",
                        "case_name": "postprocessor_case",
                        "status": "PASS",
                        "format": "FTF"
                    }
                ]
            }))
            .unwrap(),
        )
        .expect("write postprocessor source summary");

        let output_directory = OutputDirectory::new(temp_dir.path());
        let postprocessor_summary_destination =
            output_directory.postprocessor_summary(&PathBuf::from("cp"));

        let config = TestConfig {
            host_test_binary: PathBuf::from("echo"),
            host_test_args: vec![String::from("should_end_up_in_test_stdout")],
            output_directory: temp_dir.path().to_path_buf(),
            output_processors: vec![OutputProcessor {
                binary: PathBuf::from("cp"),
                args: vec![
                    postprocessor_summary_source.to_string_lossy().to_string(),
                    postprocessor_summary_destination.to_string_lossy().to_string(),
                ],
                use_on_success: true,
                use_on_failure: false,
                use_if_defined: vec![],
            }],
            unknown: HashMap::new(),
        };

        let path_env = std::env::var(ENV_PATH).unwrap_or_else(|_| String::from("/bin:/usr/bin"));
        let fake_env = FakeEnv::from_parts(
            &[],
            &[
                (ENV_PATH, path_env.as_str()),
                (
                    ENV_TEST_OUTPUT_SUMMARY_PATH,
                    copied_summary_path.to_str().expect("summary path is valid UTF-8"),
                ),
            ],
        );

        let exit_status =
            run_test(&config, &output_directory, &fake_env).await.expect("run_test should succeed");
        assert_eq!(exit_status.code(), Some(0));

        let main_summary_bytes =
            fs::read(output_directory.main_summary()).expect("can read main summary");
        let copied_summary_bytes = fs::read(&copied_summary_path).expect("can read copied summary");
        assert_eq!(copied_summary_bytes, main_summary_bytes);

        let copied_summary: TestResult =
            serde_json::from_slice(&copied_summary_bytes).expect("can parse copied summary");
        assert_eq!(
            copied_summary.output_files,
            vec![String::from("test/invocation_stdout.txt"), String::from("cp/extra.txt")]
        );
        assert_eq!(
            copied_summary.cases,
            vec![TestCaseResult {
                display_name: String::from("postprocessor_case"),
                case_name: String::from("postprocessor_case"),
                status: TestStatus::Pass,
                format: String::from("FTF"),
                ..Default::default()
            }]
        );
        assert_eq!(copied_summary.setup_succeeded, Some(true));
        assert_eq!(copied_summary.teardown_succeeded, Some(true));
        assert_eq!(copied_summary.exit_code, Some(0));

        // Verify TEST_OUTPUT_SUMMARY_PATH is not leaked into child command environments.
        let mut log_reader = std::io::BufReader::new(
            fs::File::open(output_directory.execution_log()).expect("can open invocation log"),
        );
        let log: Value = from_reader(&mut log_reader).expect("can parse invocation log");
        assert_eq!(log["test"]["envs"], json!({ "PATH": path_env }));
        assert_eq!(log["postprocessors"]["cp"]["envs"], json!({ "PATH": path_env }));

        // Verify copying fails with FailedToCopySummary if TEST_OUTPUT_SUMMARY_PATH is a directory.
        let invalid_env = FakeEnv::from_parts(
            &[],
            &[
                (ENV_PATH, path_env.as_str()),
                (
                    ENV_TEST_OUTPUT_SUMMARY_PATH,
                    summary_dir.path().to_str().expect("summary dir is valid UTF-8"),
                ),
            ],
        );
        let error = run_test(&config, &output_directory, &invalid_env)
            .await
            .expect_err("copying to a directory should fail");
        assert_matches!(error, TestRunError::FailedToCopySummary { .. });

        temp_dir.close().expect("temp directory successfully closed");
        summary_dir.close().expect("summary directory successfully closed");
    }

    #[fuchsia::test]
    async fn test_run_test_output_processor_missing_def() {
        let temp_dir = tempdir().expect("to create temporary directory");

        let config = TestConfig {
            host_test_binary: PathBuf::from("echo"),
            host_test_args: vec![String::from("should_end_up_in_test_stdout")],
            output_directory: temp_dir.path().to_path_buf(),
            output_processors: vec![OutputProcessor {
                binary: PathBuf::from("echo"),
                args: vec![String::from("should_end_up_in_proc_stdout")],
                use_on_success: true,
                use_on_failure: false,
                use_if_defined: vec![String::from("this_is_not_defined")],
            }],
            unknown: HashMap::new(),
        };

        let output_directory = OutputDirectory::new(&config.output_directory);
        let fake_env = FakeEnv::from_parts(&[], &[("PATH", "/usr/bin")]);
        let exit_status =
            run_test(&config, &output_directory, &fake_env).await.expect("run_test should succeed");

        assert_eq!(ExitStatus::from_raw(0), exit_status);
        assert_eq!(
            b"should_end_up_in_test_stdout\n".to_vec(),
            fs::read(output_directory.test_invocation_stdout())
                .expect("read from test stdout succeeds")
        );
        assert!(
            !fs::exists(output_directory.postprocessor_invocation_stdout(&PathBuf::from("echo")))
                .unwrap()
        );

        let mut log_reader = std::io::BufReader::new(
            fs::File::open(&output_directory.execution_log()).expect("can open invocation log"),
        );
        let mut log: Value = from_reader(&mut log_reader).expect("can parse invocation log");
        normalize_current_dir(&mut log);

        assert_eq!(
            json!({
                "test": {
                    "args": ["should_end_up_in_test_stdout"],
                    "current_dir": "current_dir",
                    "envs": {"PATH": "/usr/bin"},
                    "exit_status": 0,
                    "program_path": "echo",
                    "stdout_artifact": "test/invocation_stdout.txt"
                }
            }),
            log
        );

        temp_dir.close().expect("temp directory successfully closed");
    }

    #[fuchsia::test]
    async fn test_run_test_failure_exit_status() {
        let temp_dir = tempdir().expect("to create temporary directory");

        let config = TestConfig {
            host_test_binary: PathBuf::from("sh"),
            host_test_args: vec![String::from("-c"), String::from("exit 86")],
            output_directory: temp_dir.path().to_path_buf(),
            output_processors: vec![OutputProcessor {
                binary: PathBuf::from("echo"),
                args: vec![String::from("runs_on_failure")],
                use_on_success: false,
                use_on_failure: true,
                use_if_defined: vec![],
            }],
            unknown: HashMap::new(),
        };

        let output_directory = OutputDirectory::new(&config.output_directory);
        let path_env = std::env::var(ENV_PATH).unwrap_or_else(|_| String::from("/bin:/usr/bin"));
        let fake_env = FakeEnv::from_parts(&[], &[(ENV_PATH, path_env.as_str())]);
        let exit_status =
            run_test(&config, &output_directory, &fake_env).await.expect("run_test should succeed");

        assert_eq!(exit_status.code(), Some(86));

        let mut summary_reader = std::io::BufReader::new(
            fs::File::open(output_directory.main_summary()).expect("can open main summary"),
        );
        let summary: TestResult =
            serde_json::from_reader(&mut summary_reader).expect("can parse main summary");
        assert_eq!(summary.failure_reason, None);
        assert_eq!(summary.setup_succeeded, Some(true));
        assert_eq!(summary.teardown_succeeded, Some(true));
        assert_eq!(summary.exit_code, Some(86));

        assert_eq!(
            b"runs_on_failure\n".to_vec(),
            fs::read(output_directory.postprocessor_invocation_stdout(&PathBuf::from("echo")))
                .expect("read from post-processor stdout succeeds")
        );

        temp_dir.close().expect("temp directory successfully closed");
    }

    #[fuchsia::test]
    async fn test_run_test_bad_exit_status() {
        let temp_dir = tempdir().expect("to create temporary directory");

        let config = TestConfig {
            host_test_binary: PathBuf::from("sh"),
            host_test_args: vec![String::from("-c"), String::from("exit 1")],
            output_directory: temp_dir.path().to_path_buf(),
            output_processors: vec![OutputProcessor {
                binary: PathBuf::from("echo"),
                args: vec![String::from("runs_on_failure")],
                use_on_success: false,
                use_on_failure: true,
                use_if_defined: vec![],
            }],
            unknown: HashMap::new(),
        };

        let output_directory = OutputDirectory::new(&config.output_directory);
        let path_env = std::env::var(ENV_PATH).unwrap_or_else(|_| String::from("/bin:/usr/bin"));
        let fake_env = FakeEnv::from_parts(&[], &[(ENV_PATH, path_env.as_str())]);
        let exit_status =
            run_test(&config, &output_directory, &fake_env).await.expect("run_test should succeed");

        assert_eq!(exit_status.code(), Some(1));

        let mut summary_reader = std::io::BufReader::new(
            fs::File::open(output_directory.main_summary()).expect("can open main summary"),
        );
        let summary: TestResult =
            serde_json::from_reader(&mut summary_reader).expect("can parse main summary");
        assert_eq!(
            summary.failure_reason,
            FailureReason::from_message("test binary failed with exit status 1")
        );
        assert_eq!(summary.setup_succeeded, Some(false));
        assert_eq!(summary.teardown_succeeded, None);
        assert_eq!(summary.exit_code, Some(1));

        assert_eq!(
            b"runs_on_failure\n".to_vec(),
            fs::read(output_directory.postprocessor_invocation_stdout(&PathBuf::from("echo")))
                .expect("read from post-processor stdout succeeds")
        );

        temp_dir.close().expect("temp directory successfully closed");
    }

    #[fuchsia::test]
    async fn test_run_test_preserves_unknown_teardown_from_test_summary() {
        let temp_dir = tempdir().expect("to create temporary directory");
        let output_directory = OutputDirectory::new(temp_dir.path());
        fs::create_dir_all(output_directory.test_subdir()).expect("create test subdir");
        let summary_source = temp_dir.path().join("reported_summary.json");
        fs::write(
            &summary_source,
            serde_json::to_string_pretty(&json!({
                "setup_succeeded": true
            }))
            .unwrap(),
        )
        .expect("write reported summary");

        let config = TestConfig {
            host_test_binary: PathBuf::from("sh"),
            host_test_args: vec![
                String::from("-c"),
                format!(
                    "cp '{}' '{}' && exit 1",
                    summary_source.display(),
                    output_directory.test_summary().display()
                ),
            ],
            output_directory: temp_dir.path().to_path_buf(),
            output_processors: vec![],
            unknown: HashMap::new(),
        };

        let path_env = std::env::var(ENV_PATH).unwrap_or_else(|_| String::from("/bin:/usr/bin"));
        let fake_env = FakeEnv::from_parts(&[], &[(ENV_PATH, path_env.as_str())]);
        let exit_status =
            run_test(&config, &output_directory, &fake_env).await.expect("run_test should succeed");

        assert_eq!(exit_status.code(), Some(1));

        let mut summary_reader = std::io::BufReader::new(
            fs::File::open(output_directory.main_summary()).expect("can open main summary"),
        );
        let summary: TestResult =
            serde_json::from_reader(&mut summary_reader).expect("can parse main summary");
        assert_eq!(summary.setup_succeeded, Some(true));
        assert_eq!(summary.teardown_succeeded, None);
        assert_eq!(summary.exit_code, Some(1));

        temp_dir.close().expect("temp directory successfully closed");
    }

    #[fuchsia::test]
    async fn test_run_test_preserves_explicit_teardown_from_test_summary() {
        let temp_dir = tempdir().expect("to create temporary directory");
        let output_directory = OutputDirectory::new(temp_dir.path());
        fs::create_dir_all(output_directory.test_subdir()).expect("create test subdir");
        let summary_source = temp_dir.path().join("reported_summary.json");
        fs::write(
            &summary_source,
            serde_json::to_string_pretty(&json!({
                "setup_succeeded": true,
                "teardown_succeeded": true
            }))
            .unwrap(),
        )
        .expect("write reported summary");

        let config = TestConfig {
            host_test_binary: PathBuf::from("sh"),
            host_test_args: vec![
                String::from("-c"),
                format!(
                    "cp '{}' '{}' && exit 1",
                    summary_source.display(),
                    output_directory.test_summary().display()
                ),
            ],
            output_directory: temp_dir.path().to_path_buf(),
            output_processors: vec![],
            unknown: HashMap::new(),
        };

        let path_env = std::env::var(ENV_PATH).unwrap_or_else(|_| String::from("/bin:/usr/bin"));
        let fake_env = FakeEnv::from_parts(&[], &[(ENV_PATH, path_env.as_str())]);
        let exit_status =
            run_test(&config, &output_directory, &fake_env).await.expect("run_test should succeed");

        assert_eq!(exit_status.code(), Some(1));

        let mut summary_reader = std::io::BufReader::new(
            fs::File::open(output_directory.main_summary()).expect("can open main summary"),
        );
        let summary: TestResult =
            serde_json::from_reader(&mut summary_reader).expect("can parse main summary");
        assert_eq!(summary.setup_succeeded, Some(true));
        assert_eq!(summary.teardown_succeeded, Some(true));
        assert_eq!(summary.exit_code, Some(1));

        temp_dir.close().expect("temp directory successfully closed");
    }

    #[fuchsia::test]
    async fn test_run_test_forwards_llvm_profile_file() {
        let temp_dir = tempdir().expect("to create temporary directory");

        let config = TestConfig {
            host_test_binary: PathBuf::from("echo"),
            host_test_args: vec![String::from("test_out")],
            output_directory: temp_dir.path().to_path_buf(),
            output_processors: vec![OutputProcessor {
                binary: PathBuf::from("echo"),
                args: vec![String::from("proc_out")],
                use_on_success: true,
                use_on_failure: false,
                use_if_defined: vec![],
            }],
            unknown: HashMap::new(),
        };

        let output_directory = OutputDirectory::new(&config.output_directory);
        let fake_env = FakeEnv::from_parts(
            &[],
            &[("PATH", "/usr/bin"), (ENV_LLVM_PROFILE_FILE, "/tmp/profiles/%m.profraw")],
        );
        let exit_status =
            run_test(&config, &output_directory, &fake_env).await.expect("run_test should succeed");

        assert_eq!(ExitStatus::from_raw(0), exit_status);

        let mut log_reader = std::io::BufReader::new(
            fs::File::open(output_directory.execution_log()).expect("can open invocation log"),
        );
        let log: Value = from_reader(&mut log_reader).expect("can parse invocation log");
        assert_eq!(
            log["test"]["envs"],
            json!({
                "PATH": "/usr/bin",
                "LLVM_PROFILE_FILE": "/tmp/profiles/%m.profraw"
            })
        );
        assert_eq!(
            log["postprocessors"]["echo"]["envs"],
            json!({
                "PATH": "/usr/bin",
                "LLVM_PROFILE_FILE": "/dev/null"
            })
        );

        temp_dir.close().expect("temp directory successfully closed");
    }

    /// Replaces all "current_dir" property values with "current_dir" to normalize a log that
    /// would otherwise contain absolute paths.
    fn normalize_current_dir(value: &mut Value) {
        if !value.is_object() {
            return;
        }

        let map = value.as_object_mut().unwrap();

        if map.contains_key(CURRENT_DIR) {
            map.insert(String::from(CURRENT_DIR), Value::from(CURRENT_DIR));
            return;
        }

        for (_, value) in map {
            normalize_current_dir(value);
        }
    }
}
