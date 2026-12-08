// Copyright 2026 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

use crate::doctor_ledger::{LedgerMode, LedgerNode, LedgerNodeGuard, LedgerOutcome};
use crate::single_target_diagnostics::run_single_target_diagnostics;
use anyhow::Result;
use discovery::{TargetHandle, TargetState};
use ffx_config::EnvironmentContext;
use ffx_target::TargetInfoQuery;
use safe_string::TermSafe;
use std::fmt::Write as _;
use std::io::Write;
use std::time::Duration;
use timeout::timeout;

/// Runs `ffx target show` against a discovered target during doctor checks.
#[allow(async_fn_in_trait)]
#[mockall::automock]
pub trait ShowTargetRunner {
    /// Allocates proxies for the given raw (unescaped) target specifier.
    async fn allocate(&mut self, target_spec: Option<String>) -> fho::Result<()>;

    /// Executes `ffx target show` and returns `(stdout, stderr)`.
    ///
    /// Contract: `stdout` is produced by `ffx_target_show`, which escapes target-controlled values
    /// via `ShowValue`'s `Debug` formatting while emitting static green `termion` highlight codes
    /// (see `src/developer/ffx/plugins/target/show/src/show.rs`). `stderr` and returned errors are
    /// treated as untrusted and escaped by [`show_target`].
    async fn run(&mut self) -> fho::Result<(String, String)>;
}

/// Returns `target.node_name` escaped for display via [`TermSafe::from_str_escaped`] (or
/// [`ffx_target::UNKNOWN_TARGET_NAME`] when absent). Returns [`TermSafe`] so callers cannot
/// accidentally pass it to raw target matching or connection APIs.
fn target_name(target: &TargetHandle) -> TermSafe {
    TermSafe::from_str_escaped(
        target.node_name.as_deref().unwrap_or(ffx_target::UNKNOWN_TARGET_NAME),
    )
}

/// Escapes all terminal control characters other than `'\n'` in a single pass, replacing each
/// `'\n'` with `newline_sep` (e.g., `"\n\t"` so continuation lines remain indented inside ledger
/// output and cannot forge column-0 status markers).
fn escape_lines_with_sep(s: &str, newline_sep: &str) -> String {
    let mut out = String::with_capacity(s.len());
    for c in s.chars() {
        if c == '\n' {
            out.push_str(newline_sep);
        } else if safe_string::is_control_character(c) {
            let _ = write!(out, "{}", c.escape_default());
        } else {
            out.push(c);
        }
    }
    out
}

pub async fn check_single_target_locally<W: Write>(
    ledger: &mut LedgerNodeGuard<'_, W>,
    target: &TargetHandle,
    env_context: &EnvironmentContext,
    show_tool: &mut impl ShowTargetRunner,
    retry_delay: Duration,
) -> Result<()> {
    let done = check_product_state(ledger, target);
    if done {
        return Ok(());
    }

    let done = check_identify_host(ledger, target, env_context, retry_delay).await;
    if done {
        return Ok(());
    }

    {
        let mut node = ledger.add_node(
            &format!("Running diagnostics against {}", target_name(target)),
            LedgerMode::Verbose,
        );
        run_target_diagnostics(&mut node, target, env_context, retry_delay).await;
    }

    show_target(ledger, target, show_tool).await;
    Ok(())
}

pub async fn check_identify_host<W: Write>(
    ledger: &mut LedgerNodeGuard<'_, W>,
    target: &TargetHandle,
    env_context: &EnvironmentContext,
    retry_delay: Duration,
) -> bool {
    let resolution = match ffx_target::Resolution::from_target_handle(target.clone()) {
        Ok(r) => r,
        Err(e) => {
            ledger
                .add_node(
                    &format!(
                        "Error while communicating with RCS: {}",
                        TermSafe::from_str_escaped(e.to_string())
                    ),
                    LedgerMode::Verbose,
                )
                .set_outcome(LedgerOutcome::Failure);
            return true;
        }
    };

    match timeout(retry_delay, resolution.identify(env_context)).await {
        Ok(Ok(_)) => {
            ledger
                .add(LedgerNode::new("Communicating with RCS".to_string(), LedgerMode::Verbose))
                .set_outcome(LedgerOutcome::Success);
            false
        }
        Ok(Err(e)) => {
            ledger
                .add_node(
                    &format!(
                        "Error while communicating with RCS: {}",
                        TermSafe::from_str_escaped(e.to_string())
                    ),
                    LedgerMode::Verbose,
                )
                .set_outcome(LedgerOutcome::Failure);
            true
        }
        Err(_) => {
            ledger
                .add_node("Timeout while communicating with RCS", LedgerMode::Verbose)
                .set_outcome(LedgerOutcome::Failure);
            true
        }
    }
}

pub fn make_ssh_fix_suggestion(ssh_log: &str) -> Option<&'static str> {
    let lower = ssh_log.to_ascii_lowercase();
    if lower.contains("connection refused") {
        Some("SSH connection was refused. You may need to (re-)establish a tunnel connection.")
    } else if lower.contains("permission denied") {
        Some(
            "SSH connection could not authenticate. You may need to re-provision (pave or flash) your target to ensure SSH keys are appropriately setup.",
        )
    } else {
        None
    }
}

pub async fn run_target_diagnostics<W: Write>(
    ledger: &mut LedgerNodeGuard<'_, W>,
    target: &TargetHandle,
    env_context: &EnvironmentContext,
    retry_delay: Duration,
) {
    match run_single_target_diagnostics(env_context, target.clone(), ledger, retry_delay).await {
        Ok(()) => {}
        Err(e) => {
            let error_msg = format!("{e:#}");
            ledger
                .add_node(
                    &format!(
                        "Error encountered in diagnostics: {}",
                        escape_lines_with_sep(&error_msg, "\n\t")
                    ),
                    LedgerMode::Automatic,
                )
                .set_outcome(LedgerOutcome::Failure);
            if let Some(suggestion) = make_ssh_fix_suggestion(&error_msg) {
                ledger.add_node(suggestion, LedgerMode::Automatic).set_outcome(LedgerOutcome::Info);
            }
        }
    }
}

pub async fn show_target<W: Write>(
    ledger: &mut LedgerNodeGuard<'_, W>,
    target: &TargetHandle,
    show_tool: &mut impl ShowTargetRunner,
) {
    let mut node =
        ledger.add_node("Running `ffx target show` against device", LedgerMode::Automatic);
    match show_tool.allocate(target.node_name.clone()).await {
        Ok(_) => {
            node.add(LedgerNode::new(
                "Allocating proxies for `target show`".to_string(),
                LedgerMode::Verbose,
            ))
            .set_outcome(LedgerOutcome::Success);
            match show_tool.run().await {
                Ok((stdout, stderr)) => {
                    node.add(LedgerNode::new(
                        "Executing `ffx target show`".to_string(),
                        LedgerMode::Verbose,
                    ))
                    .set_outcome(LedgerOutcome::Success);
                    // `ffx target show` escapes target values via `ShowValue`'s Debug formatting
                    // and emits its own static green highlight ANSI codes, so preserve `stdout`
                    // escapes verbatim while sanitizing untrusted `stderr`.
                    node.add(LedgerNode::new(
                        format!("stdout:\n\t{}", stdout.replace("\n", "\n\t")),
                        LedgerMode::Verbose,
                    ))
                    .set_outcome(LedgerOutcome::Info);
                    if !stderr.is_empty() {
                        node.add(LedgerNode::new(
                            format!("stderr:\n\t{}", escape_lines_with_sep(&stderr, "\n\t")),
                            LedgerMode::Verbose,
                        ))
                        .set_outcome(LedgerOutcome::Info);
                    }
                }
                Err(e) => {
                    node.add_node(
                        &format!(
                            "Error executing `target show`: {}",
                            escape_lines_with_sep(&format!("{e:?}"), "\n\t")
                        ),
                        LedgerMode::Verbose,
                    )
                    .set_outcome(LedgerOutcome::Failure);
                }
            }
        }
        Err(e) => {
            node.add_node(
                &format!(
                    "Error while setting up `target show`: {}",
                    escape_lines_with_sep(&format!("{e:?}"), "\n\t")
                ),
                LedgerMode::Normal,
            )
            .set_outcome(LedgerOutcome::Failure);
        }
    };
    node.set_outcome(LedgerOutcome::Info);
}

pub fn check_product_state<W: Write>(
    ledger: &mut LedgerNodeGuard<'_, W>,
    target: &TargetHandle,
) -> bool {
    match &target.state {
        TargetState::Unknown | TargetState::Product { .. } => false,
        TargetState::Fastboot(fts) => {
            ledger
                .add_node(
                    &format!(
                        "Target found in fastboot mode: {}",
                        TermSafe::from_str_escaped(&fts.serial_number)
                    ),
                    LedgerMode::Automatic,
                )
                .set_outcome(LedgerOutcome::Success);
            true
        }
        TargetState::Zedboot => {
            ledger
                .add_node(
                    &format!("Skipping target in zedboot: {}", target_name(target)),
                    LedgerMode::Automatic,
                )
                .set_outcome(LedgerOutcome::SoftWarning);
            true
        }
    }
}

pub async fn check_targets_locally<W: Write>(
    ledger: &mut LedgerNodeGuard<'_, W>,
    target_str: &str,
    env_context: &EnvironmentContext,
    mut show_tool: impl ShowTargetRunner,
    retry_delay: Duration,
) -> Result<()> {
    let query = if !target_str.is_empty() {
        Some(
            TargetInfoQuery::try_from(target_str)
                .map_err(|e| anyhow::anyhow!("{}", TermSafe::from_str_escaped(e.to_string())))?,
        )
    } else {
        None
    };

    let targets = {
        let mut discovery_node = ledger.add_node("Searching for targets", LedgerMode::Automatic);
        let find_res = find_targets_locally(env_context, TargetInfoQuery::First).await;
        check_target_discovery(&mut discovery_node, find_res)
    };
    check_discovered_targets(
        ledger,
        targets,
        target_str,
        query.as_ref(),
        env_context,
        &mut show_tool,
        retry_delay,
    )
    .await
}

async fn check_discovered_targets<W: Write>(
    ledger: &mut LedgerNodeGuard<'_, W>,
    targets: Vec<TargetHandle>,
    target_str: &str,
    query: Option<&TargetInfoQuery>,
    env_context: &EnvironmentContext,
    show_tool: &mut impl ShowTargetRunner,
    retry_delay: Duration,
) -> Result<()> {
    if targets.is_empty() {
        return Ok(());
    }

    let (targets_to_check, prefix) = if let Some(query) = query {
        let matching: Vec<&TargetHandle> =
            targets.iter().filter(|t| query.match_handle(t)).collect();

        if matching.is_empty() {
            ledger
                .add_node(
                    &format!(
                        "Specified target '{}' was not found in discovered targets",
                        TermSafe::from_str_escaped(target_str)
                    ),
                    LedgerMode::Normal,
                )
                .set_outcome(LedgerOutcome::Failure);
            report_non_matching_targets(ledger, target_str, env_context, &targets);
            (targets.iter().collect(), "Discovered target (unmatched): ")
        } else {
            (matching, "Target: ")
        }
    } else {
        (targets.iter().collect(), "Target: ")
    };

    for target in targets_to_check {
        let mut target_node =
            ledger.add_node(&format!("{prefix}{}", target_name(target)), LedgerMode::Normal);
        check_single_target_locally(&mut target_node, target, env_context, show_tool, retry_delay)
            .await?;
    }
    Ok(())
}

pub fn check_target_discovery<W: Write>(
    ledger: &mut LedgerNodeGuard<'_, W>,
    targets_result: Result<Vec<TargetHandle>>,
) -> Vec<TargetHandle> {
    match targets_result {
        Ok(targets) => {
            if !targets.is_empty() {
                ledger
                    .add_node(&format!("{} targets found", targets.len()), LedgerMode::Automatic)
                    .set_outcome(LedgerOutcome::Success);
                targets
            } else {
                ledger
                    .add_node("No targets found!", LedgerMode::Automatic)
                    .set_outcome(LedgerOutcome::Failure);
                vec![]
            }
        }
        Err(e) => {
            ledger
                .add_node(
                    &format!(
                        "Error getting targets: {}",
                        TermSafe::from_str_escaped(e.to_string())
                    ),
                    LedgerMode::Normal,
                )
                .set_outcome(LedgerOutcome::Failure);
            vec![]
        }
    }
}

pub fn report_non_matching_targets<W: Write>(
    ledger: &mut LedgerNodeGuard<'_, W>,
    target_str: &str,
    env_context: &EnvironmentContext,
    other_targets: &[TargetHandle],
) {
    if other_targets.is_empty() {
        return;
    }
    let names = other_targets.iter().map(target_name).collect::<Vec<_>>().join(", ");
    let target_source = match ffx_target::get_target_specifier_with_source(env_context) {
        Ok((Some(spec), source)) if spec == target_str => source,
        _ => None,
    };
    let safe_target_str = TermSafe::from_str_escaped(target_str);
    let message = match target_source {
        Some(src) if !src.is_explicit() => format!(
            "Default target '{safe_target_str}' was not found ({}), but other targets were discovered: {names}. {}",
            src.source_description(),
            src.remediation_hint(),
        ),
        Some(src) => format!(
            "Target specification '{safe_target_str}' was not found ({}), but other targets were discovered: {names}. {}",
            src.source_description(),
            src.remediation_hint(),
        ),
        None => format!(
            "Target specification '{safe_target_str}' was not found, but other targets were discovered: {names}. \
             Use `ffx target list` to list known targets, and use a different target query."
        ),
    };
    ledger.add_node(&message, LedgerMode::Normal).set_outcome(LedgerOutcome::SoftWarning);
}

pub async fn find_targets_locally(
    env_context: &EnvironmentContext,
    query: TargetInfoQuery,
) -> Result<Vec<TargetHandle>> {
    ffx_target::get_discovered_targets(query, true, true, env_context).await.map_err(Into::into)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::doctor_ledger::{DoctorLedger, LedgerViewMode};
    use crate::ledger_view::{RecordLedgerView, VisualLedgerView};
    use discovery::{FastbootConnectionState, FastbootTargetState};
    use ffx_doctor_test_utils::MockWriter;

    #[test]
    fn test_make_ssh_fix_suggestion() {
        assert_eq!(
            make_ssh_fix_suggestion("ssh: Connection refused"),
            Some("SSH connection was refused. You may need to (re-)establish a tunnel connection.")
        );
        assert_eq!(
            make_ssh_fix_suggestion("connection refused"),
            Some("SSH connection was refused. You may need to (re-)establish a tunnel connection.")
        );
        assert_eq!(
            make_ssh_fix_suggestion("Permission denied (publickey)"),
            Some(
                "SSH connection could not authenticate. You may need to re-provision (pave or flash) your target to ensure SSH keys are appropriately setup."
            )
        );
        assert_eq!(
            make_ssh_fix_suggestion("permission denied"),
            Some(
                "SSH connection could not authenticate. You may need to re-provision (pave or flash) your target to ensure SSH keys are appropriately setup."
            )
        );
        assert_eq!(make_ssh_fix_suggestion("some other error"), None);
    }

    #[fuchsia::test]
    async fn test_report_non_matching_targets_env_nodename() {
        let env = ffx_config::test_env()
            .env_var("FUCHSIA_NODENAME", "fuchsia-3a40-6b66-017b")
            .build()
            .unwrap();
        let mut buf = Vec::new();
        {
            let mut ledger = DoctorLedger::new(
                &mut buf,
                Box::new(RecordLedgerView::new()),
                LedgerViewMode::Normal,
            );
            let mut node = ledger.add_node("Searching for targets", LedgerMode::Automatic);
            let other = vec![TargetHandle {
                node_name: Some("fuchsia-4407-0bbf-aed4".to_string()),
                state: TargetState::Unknown,
                manual: false,
            }];
            report_non_matching_targets(&mut node, "fuchsia-3a40-6b66-017b", &env.context, &other);
        }
        let output = String::from_utf8(buf).unwrap();
        assert!(output.contains(
            "Default target 'fuchsia-3a40-6b66-017b' was not found (target configured by $FUCHSIA_NODENAME)"
        ));
        assert!(output.contains("fuchsia-4407-0bbf-aed4"));
        assert!(output.contains("fx unset-device"));
    }

    #[fuchsia::test]
    async fn test_report_non_matching_targets_env_device_addr() {
        let env =
            ffx_config::test_env().env_var("FUCHSIA_DEVICE_ADDR", "192.168.1.1").build().unwrap();
        let mut buf = Vec::new();
        {
            let mut ledger = DoctorLedger::new(
                &mut buf,
                Box::new(RecordLedgerView::new()),
                LedgerViewMode::Normal,
            );
            let mut node = ledger.add_node("Searching for targets", LedgerMode::Automatic);
            let other = vec![TargetHandle {
                node_name: Some("fuchsia-4407-0bbf-aed4".to_string()),
                state: TargetState::Unknown,
                manual: false,
            }];
            report_non_matching_targets(&mut node, "192.168.1.1", &env.context, &other);
        }
        let output = String::from_utf8(buf).unwrap();
        assert!(output.contains(
            "Default target '192.168.1.1' was not found (target configured by $FUCHSIA_DEVICE_ADDR)"
        ));
        assert!(output.contains("fuchsia-4407-0bbf-aed4"));
        assert!(output.contains("setting/unsetting $FUCHSIA_DEVICE_ADDR"));
    }

    #[fuchsia::test]
    async fn test_report_non_matching_targets_command_line() {
        let env = ffx_config::test_env()
            .runtime_config(ffx_config::keys::TARGET_DEFAULT_KEY, "fuchsia-3a40-6b66-017b")
            .build()
            .unwrap();
        let mut buf = Vec::new();
        {
            let mut ledger = DoctorLedger::new(
                &mut buf,
                Box::new(RecordLedgerView::new()),
                LedgerViewMode::Normal,
            );
            let mut node = ledger.add_node("Searching for targets", LedgerMode::Automatic);
            let other = vec![TargetHandle {
                node_name: Some("fuchsia-4407-0bbf-aed4".to_string()),
                state: TargetState::Unknown,
                manual: false,
            }];
            report_non_matching_targets(&mut node, "fuchsia-3a40-6b66-017b", &env.context, &other);
        }
        let output = String::from_utf8(buf).unwrap();
        assert!(output.contains(
            "Target specification 'fuchsia-3a40-6b66-017b' was not found (specified on the command line)"
        ));
        assert!(output.contains("fuchsia-4407-0bbf-aed4"));
        assert!(output.contains("ffx target list"));
    }

    #[fuchsia::test]
    async fn test_report_non_matching_targets_unconfigured() {
        let env = ffx_config::test_env().build().unwrap();
        let mut buf = Vec::new();
        {
            let mut ledger = DoctorLedger::new(
                &mut buf,
                Box::new(RecordLedgerView::new()),
                LedgerViewMode::Normal,
            );
            let mut node = ledger.add_node("Searching for targets", LedgerMode::Automatic);
            let other = vec![TargetHandle {
                node_name: Some("fuchsia-4407-0bbf-aed4".to_string()),
                state: TargetState::Unknown,
                manual: false,
            }];
            report_non_matching_targets(&mut node, "fuchsia-3a40-6b66-017b", &env.context, &other);
        }
        let output = String::from_utf8(buf).unwrap();
        assert!(output.contains(
            "Target specification 'fuchsia-3a40-6b66-017b' was not found, but other targets were discovered: fuchsia-4407-0bbf-aed4."
        ));
        assert!(output.contains("ffx target list"));
    }

    fn make_fastboot_target(name: &str, serial: &str) -> TargetHandle {
        TargetHandle {
            node_name: Some(name.to_string()),
            state: TargetState::Fastboot(FastbootTargetState {
                serial_number: serial.to_string(),
                connection_state: FastbootConnectionState::Usb,
            }),
            manual: false,
        }
    }

    fn unused_mock_show_target_runner() -> MockShowTargetRunner {
        let mut mock = MockShowTargetRunner::new();
        mock.expect_allocate().never();
        mock.expect_run().never();
        mock
    }

    #[fuchsia::test]
    async fn test_check_discovered_targets_empty() {
        let test_env = ffx_config::test_env().build().unwrap();
        let mut writer = MockWriter::new();
        let mut ledger = DoctorLedger::new(
            &mut writer,
            Box::new(VisualLedgerView::new()),
            LedgerViewMode::Verbose,
        );

        let mut mock_show = unused_mock_show_target_runner();
        check_discovered_targets(
            &mut ledger.root_guard(),
            vec![],
            "some-target",
            None,
            &test_env.context,
            &mut mock_show,
            Duration::from_millis(100),
        )
        .await
        .unwrap();

        let output = writer.get_data();
        assert_eq!(output.trim(), "");
    }

    #[fuchsia::test]
    async fn test_check_discovered_targets_with_empty_target_str() {
        let test_env = ffx_config::test_env().build().unwrap();
        let mut writer = MockWriter::new();
        let mut ledger = DoctorLedger::new(
            &mut writer,
            Box::new(VisualLedgerView::new()),
            LedgerViewMode::Verbose,
        );

        let targets = vec![
            make_fastboot_target("target-a", "serial-a"),
            make_fastboot_target("target-b", "serial-b"),
        ];

        let mut mock_show = unused_mock_show_target_runner();
        check_discovered_targets(
            &mut ledger.root_guard(),
            targets,
            "",
            None,
            &test_env.context,
            &mut mock_show,
            Duration::from_millis(100),
        )
        .await
        .unwrap();

        let output = writer.get_data();
        assert!(output.contains("Target: target-a"), "output: {output}");
        assert!(output.contains("Target: target-b"), "output: {output}");
        assert!(!output.contains("Discovered target (unmatched)"), "output: {output}");
    }

    #[fuchsia::test]
    async fn test_check_discovered_targets_matching_specified_target() {
        let test_env = ffx_config::test_env().build().unwrap();
        let mut writer = MockWriter::new();
        let mut ledger = DoctorLedger::new(
            &mut writer,
            Box::new(VisualLedgerView::new()),
            LedgerViewMode::Verbose,
        );

        let targets = vec![
            make_fastboot_target("target-a", "serial-a"),
            make_fastboot_target("target-b", "serial-b"),
        ];
        let query = TargetInfoQuery::try_from("target-a").unwrap();

        let mut mock_show = unused_mock_show_target_runner();
        check_discovered_targets(
            &mut ledger.root_guard(),
            targets,
            "target-a",
            Some(&query),
            &test_env.context,
            &mut mock_show,
            Duration::from_millis(100),
        )
        .await
        .unwrap();

        let output = writer.get_data();
        assert!(output.contains("Target: target-a"), "output: {output}");
        assert!(!output.contains("Target: target-b"), "output: {output}");
        assert!(!output.contains("was not found in discovered targets"), "output: {output}");
    }

    #[fuchsia::test]
    async fn test_check_discovered_targets_unmatched_specified_target() {
        let test_env = ffx_config::test_env().build().unwrap();
        let mut writer = MockWriter::new();
        let mut ledger = DoctorLedger::new(
            &mut writer,
            Box::new(VisualLedgerView::new()),
            LedgerViewMode::Verbose,
        );

        let targets = vec![
            make_fastboot_target("target-a", "serial-a"),
            make_fastboot_target("target-b", "serial-b"),
        ];
        let query = TargetInfoQuery::try_from("non-existent-device").unwrap();

        let mut mock_show = unused_mock_show_target_runner();
        check_discovered_targets(
            &mut ledger.root_guard(),
            targets,
            "non-existent-device",
            Some(&query),
            &test_env.context,
            &mut mock_show,
            Duration::from_millis(100),
        )
        .await
        .unwrap();

        let output = writer.get_data();
        assert!(
            output.contains(
                "Specified target 'non-existent-device' was not found in discovered targets"
            ),
            "output: {output}"
        );
        assert!(output.contains("Discovered target (unmatched): target-a"), "output: {output}");
        assert!(output.contains("Discovered target (unmatched): target-b"), "output: {output}");
    }

    #[fuchsia::test]
    async fn test_check_targets_locally_invalid_target_str_fails_fast() {
        let test_env = ffx_config::test_env().build().unwrap();
        let mut writer = MockWriter::new();
        let mut ledger = DoctorLedger::new(
            &mut writer,
            Box::new(VisualLedgerView::new()),
            LedgerViewMode::Verbose,
        );

        // "uart:" without endpoint is invalid syntax and should fail fast before discovery.
        assert!(
            Box::pin(check_targets_locally(
                &mut ledger.root_guard(),
                "uart:",
                &test_env.context,
                unused_mock_show_target_runner(),
                Duration::from_millis(100),
            ))
            .await
            .is_err()
        );
    }

    #[fuchsia::test]
    async fn test_show_target_success() {
        let mut buf = Vec::new();
        let target = TargetHandle {
            node_name: Some("fuchsia-target-node".to_string()),
            state: TargetState::Unknown,
            manual: false,
        };
        let mut mock_show = MockShowTargetRunner::new();
        mock_show
            .expect_allocate()
            .with(mockall::predicate::eq(Some("fuchsia-target-node".to_string())))
            .times(1)
            .returning(|_| Ok(()));
        mock_show.expect_run().times(1).returning(|| {
            Ok(("Target: fuchsia-target-node\nBoard: x64".to_string(), String::new()))
        });

        {
            let mut ledger = DoctorLedger::new(
                &mut buf,
                Box::new(RecordLedgerView::new()),
                LedgerViewMode::Verbose,
            );
            show_target(&mut ledger.root_guard(), &target, &mut mock_show).await;
        }

        let output = String::from_utf8(buf).unwrap();
        assert!(
            output.contains("[i] Running `ffx target show` against device"),
            "output: {output}"
        );
        assert!(output.contains("[✓] Allocating proxies for `target show`"), "output: {output}");
        assert!(output.contains("[✓] Executing `ffx target show`"), "output: {output}");
        assert!(
            output.contains("[i] stdout:\n\tTarget: fuchsia-target-node\n\tBoard: x64"),
            "output: {output}"
        );
        assert!(!output.contains("stderr:"), "output: {output}");
    }

    #[fuchsia::test]
    async fn test_show_target_success_with_stderr() {
        let mut buf = Vec::new();
        let target = TargetHandle { node_name: None, state: TargetState::Unknown, manual: false };
        let mut mock_show = MockShowTargetRunner::new();
        mock_show
            .expect_allocate()
            .with(mockall::predicate::eq(None))
            .times(1)
            .returning(|_| Ok(()));
        mock_show.expect_run().times(1).returning(|| {
            Ok(("Target: unknown".to_string(), "warning line 1\nwarning line 2".to_string()))
        });

        {
            let mut ledger = DoctorLedger::new(
                &mut buf,
                Box::new(RecordLedgerView::new()),
                LedgerViewMode::Verbose,
            );
            show_target(&mut ledger.root_guard(), &target, &mut mock_show).await;
        }

        let output = String::from_utf8(buf).unwrap();
        assert!(
            output.contains("[i] Running `ffx target show` against device"),
            "output: {output}"
        );
        assert!(output.contains("[✓] Allocating proxies for `target show`"), "output: {output}");
        assert!(output.contains("[✓] Executing `ffx target show`"), "output: {output}");
        assert!(output.contains("[i] stdout:\n\tTarget: unknown"), "output: {output}");
        assert!(
            output.contains("[i] stderr:\n\twarning line 1\n\twarning line 2"),
            "output: {output}"
        );
    }

    #[fuchsia::test]
    async fn test_show_target_allocate_error() {
        let mut buf = Vec::new();
        let target = TargetHandle {
            node_name: Some("fuchsia-target-node".to_string()),
            state: TargetState::Unknown,
            manual: false,
        };
        let mut mock_show = MockShowTargetRunner::new();
        mock_show
            .expect_allocate()
            .with(mockall::predicate::eq(Some("fuchsia-target-node".to_string())))
            .times(1)
            .returning(|_| Err(fho::user_error!("failed to allocate proxies")));
        mock_show.expect_run().times(0);

        {
            let mut ledger = DoctorLedger::new(
                &mut buf,
                Box::new(RecordLedgerView::new()),
                LedgerViewMode::Verbose,
            );
            show_target(&mut ledger.root_guard(), &target, &mut mock_show).await;
        }

        let output = String::from_utf8(buf).unwrap();
        assert!(
            output.contains("[i] Running `ffx target show` against device"),
            "output: {output}"
        );
        assert!(output.contains("[✗] Error while setting up `target show`:"), "output: {output}");
        assert!(output.contains("failed to allocate proxies"), "output: {output}");
        assert!(!output.contains("[✓] Allocating proxies for `target show`"), "output: {output}");
        assert!(!output.contains("[✓] Executing `ffx target show`"), "output: {output}");
    }

    #[fuchsia::test]
    async fn test_show_target_run_error() {
        let mut buf = Vec::new();
        let target = TargetHandle {
            node_name: Some("fuchsia-target-node".to_string()),
            state: TargetState::Unknown,
            manual: false,
        };
        let mut mock_show = MockShowTargetRunner::new();
        mock_show
            .expect_allocate()
            .with(mockall::predicate::eq(Some("fuchsia-target-node".to_string())))
            .times(1)
            .returning(|_| Ok(()));
        mock_show
            .expect_run()
            .times(1)
            .returning(|| Err(fho::user_error!("failed to run target show")));

        {
            let mut ledger = DoctorLedger::new(
                &mut buf,
                Box::new(RecordLedgerView::new()),
                LedgerViewMode::Verbose,
            );
            show_target(&mut ledger.root_guard(), &target, &mut mock_show).await;
        }

        let output = String::from_utf8(buf).unwrap();
        assert!(
            output.contains("[i] Running `ffx target show` against device"),
            "output: {output}"
        );
        assert!(output.contains("[✓] Allocating proxies for `target show`"), "output: {output}");
        assert!(output.contains("[✗] Error executing `target show`:"), "output: {output}");
        assert!(output.contains("failed to run target show"), "output: {output}");
        assert!(!output.contains("[✓] Executing `ffx target show`"), "output: {output}");
    }

    #[fuchsia::test]
    fn test_doctor_escapes_untrusted_target_strings() {
        let fastboot_target = make_fastboot_target("node\x1b[31m\nfake", "ser\x1b[2J\u{009b}H");
        assert_eq!(target_name(&fastboot_target).as_str(), "node\\u{1b}[31m\\nfake");

        let zedboot_target = TargetHandle {
            node_name: Some("zed\x1b[31m\nfake".to_string()),
            state: TargetState::Zedboot,
            manual: false,
        };

        let mut buf = Vec::new();
        {
            let mut ledger = DoctorLedger::new(
                &mut buf,
                Box::new(RecordLedgerView::new()),
                LedgerViewMode::Verbose,
            );
            let mut root = ledger.root_guard();
            assert!(check_product_state(&mut root, &fastboot_target));
            assert!(check_product_state(&mut root, &zedboot_target));
            let empty =
                check_target_discovery(&mut root, Err(anyhow::anyhow!("disc err\x1b[31m\nforged")));
            assert!(empty.is_empty());
        }
        let output = String::from_utf8(buf).unwrap();
        assert!(
            !output.chars().any(|c| c.is_control() && c != '\n' && c != '\t'),
            "unexpected control character in output: {output:?}"
        );
        assert!(output.contains("Target found in fastboot mode: ser\\u{1b}[2J\\u{9b}H"));
        assert!(output.contains("Skipping target in zedboot: zed\\u{1b}[31m\\nfake"));
        assert!(output.contains("Error getting targets: disc err\\u{1b}[31m\\nforged"));

        assert_eq!(
            escape_lines_with_sep("line1\x1b[31m\nline2\r\x07", "\n\t"),
            "line1\\u{1b}[31m\n\tline2\\r\\u{7}"
        );
    }

    #[fuchsia::test]
    async fn test_show_target_escapes_stderr_and_errors() {
        let target = make_fastboot_target("node\x1b[31m", "ser");
        let mut mock_err = MockShowTargetRunner::new();
        mock_err
            .expect_allocate()
            .times(1)
            .returning(|_| Err(fho::user_error!("alloc\x1b[2J\u{009b}H")));

        let mut buf = Vec::new();
        {
            let mut ledger = DoctorLedger::new(
                &mut buf,
                Box::new(RecordLedgerView::new()),
                LedgerViewMode::Verbose,
            );
            show_target(&mut ledger.root_guard(), &target, &mut mock_err).await;
        }
        let alloc_out = String::from_utf8(buf).unwrap();
        assert!(!alloc_out.contains('\x1b'));
        assert!(!alloc_out.contains('\u{009b}'));
        assert!(alloc_out.contains("alloc\\u{1b}[2J\\u{9b}H"));

        let mut mock_run_err = MockShowTargetRunner::new();
        mock_run_err.expect_allocate().times(1).returning(|_| Ok(()));
        mock_run_err
            .expect_run()
            .times(1)
            .returning(|| Err(fho::user_error!("boom\x1b[31m\nstderr: raw\x07\n[✓] forged")));

        let mut run_buf = Vec::new();
        {
            let mut ledger = DoctorLedger::new(
                &mut run_buf,
                Box::new(RecordLedgerView::new()),
                LedgerViewMode::Verbose,
            );
            show_target(&mut ledger.root_guard(), &target, &mut mock_run_err).await;
        }
        let run_out = String::from_utf8(run_buf).unwrap();
        assert!(!run_out.contains('\x1b'));
        assert!(!run_out.contains('\x07'));
        assert!(
            run_out.contains("boom\\u{1b}[31m\n\tstderr: raw\\u{7}\n\t[✓] forged"),
            "unexpected run_out: {run_out:?}"
        );

        let mut mock_ok = MockShowTargetRunner::new();
        mock_ok.expect_allocate().times(1).returning(|_| Ok(()));
        mock_ok.expect_run().times(1).returning(|| {
            Ok(("\x1b[38;5;2m\"ok\"\x1b[m".to_string(), "warn\x1b[31m\r\nline2\x07".to_string()))
        });
        let mut ok_buf = Vec::new();
        {
            let mut ledger = DoctorLedger::new(
                &mut ok_buf,
                Box::new(RecordLedgerView::new()),
                LedgerViewMode::Verbose,
            );
            show_target(&mut ledger.root_guard(), &target, &mut mock_ok).await;
        }
        let ok_out = String::from_utf8(ok_buf).unwrap();
        // target show's own highlight ANSI sequences in stdout stay intact.
        assert!(ok_out.contains("\x1b[38;5;2m\"ok\"\x1b[m"));
        assert!(ok_out.contains("stderr:\n\twarn\\u{1b}[31m\\r\n\tline2\\u{7}"));
    }

    #[fuchsia::test]
    async fn test_check_discovered_targets_escapes_spec_and_names() {
        let env = ffx_config::test_init().expect("test env");
        let target = make_fastboot_target("other\x1b[31m\nfake", "ser\x07");
        let query = TargetInfoQuery::try_from("want\x1b[2J").expect("valid query");
        let mut mock_show = unused_mock_show_target_runner();
        let mut buf = Vec::new();
        {
            let mut ledger = DoctorLedger::new(
                &mut buf,
                Box::new(RecordLedgerView::new()),
                LedgerViewMode::Normal,
            );
            check_discovered_targets(
                &mut ledger.root_guard(),
                vec![target],
                "want\x1b[2J",
                Some(&query),
                &env.context,
                &mut mock_show,
                Duration::from_millis(10),
            )
            .await
            .unwrap();
        }
        let output = String::from_utf8(buf).unwrap();
        assert!(!output.contains('\x1b'));
        assert!(!output.contains('\x07'));
        assert!(output.contains("Specified target 'want\\u{1b}[2J' was not found"));
        assert!(output.contains("other\\u{1b}[31m\\nfake"));

        let mut scope_buf = Vec::new();
        let mut scope_ledger = DoctorLedger::new(
            &mut scope_buf,
            Box::new(RecordLedgerView::new()),
            LedgerViewMode::Normal,
        );
        let scope_err = Box::pin(check_targets_locally(
            &mut scope_ledger.root_guard(),
            "fe80::1%\x1b[31mFAKE",
            &env.context,
            unused_mock_show_target_runner(),
            Duration::from_millis(10),
        ))
        .await
        .unwrap_err();
        let scope_msg = scope_err.to_string();
        assert!(
            !scope_msg.chars().any(char::is_control),
            "unexpected control char in invalid scope error: {scope_msg:?}"
        );
    }
}
