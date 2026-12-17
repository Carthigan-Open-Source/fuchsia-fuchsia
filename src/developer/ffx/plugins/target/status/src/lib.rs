// Copyright 2025 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

use ffx_config::EnvironmentContext;
use ffx_diagnostics::{NotificationType, Notifier};
use ffx_diagnostics_checks::run_diagnostics;
use ffx_target_status_args as args;
use ffx_writer::VerifiedMachineWriter;
use fho::{FfxContext, FfxMain, FfxTool};
use schemars::JsonSchema;
use serde::{Deserialize, Serialize};
use std::io::Write;
use std::time::Duration;

#[derive(Serialize, Deserialize, JsonSchema, Debug, PartialEq, Eq)]
pub struct StatusUpdate {
    status: NotificationType,
    message: String,
}

#[derive(FfxTool)]
// Resolves the target inside `run_diagnostics` via `EnvironmentContext`.
#[target(Required)]
pub struct Status {
    #[command]
    cmd: args::TargetStatus,
    ctx: EnvironmentContext,
}

fho::embedded_plugin!(Status);

struct DefaultNotifier {
    writer: <Status as FfxMain>::Writer,
}

impl Notifier for DefaultNotifier {
    fn update_status(
        &mut self,
        status: NotificationType,
        message: impl Into<String>,
    ) -> anyhow::Result<()> {
        let update = StatusUpdate { message: message.into(), status };
        self.writer.machine_or_else(&update, || {
            let prefix = match update.status {
                NotificationType::Info => "[i] ",
                NotificationType::Success => "\t[✓] ",
                NotificationType::Warning => "\t[!] ",
                NotificationType::Error => "\t[✗] ",
            };
            format!("{}{}", prefix, update.message)
        })?;
        self.writer.flush().map_err(Into::into)
    }
}

impl FfxMain for Status {
    // This is a machine notifier, but there is (currently) no machine output in use yet.
    type Writer = VerifiedMachineWriter<StatusUpdate>;
    type Error = ::fho::Error;

    async fn main(self, writer: Self::Writer) -> fho::Result<()> {
        let mut notifier = DefaultNotifier { writer };
        run_diagnostics(
            &self.ctx,
            &mut notifier,
            Duration::from_secs_f64(self.cmd.proxy_connect_timeout),
        )
        .await
        .user_message("\nDiagnostics failed")
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use ffx_writer::{Format, TestBuffers};

    #[fuchsia::test]
    async fn test_default_notifier_human_formatting() {
        let buffers = TestBuffers::default();
        let writer = VerifiedMachineWriter::<StatusUpdate>::new_test(None, &buffers);
        let mut notifier = DefaultNotifier { writer };

        notifier.update_status(NotificationType::Info, "starting checks").unwrap();
        notifier.update_status(NotificationType::Success, "check ok").unwrap();
        notifier.update_status(NotificationType::Warning, "careful now").unwrap();
        notifier.update_status(NotificationType::Error, "check failed").unwrap();

        assert_eq!(
            buffers.into_stdout_str(),
            "[i] starting checks\n\t[✓] check ok\n\t[!] careful now\n\t[✗] check failed\n"
        );
    }

    #[fuchsia::test]
    async fn test_default_notifier_machine_json_and_schema() {
        let buffers = TestBuffers::default();
        let writer = VerifiedMachineWriter::<StatusUpdate>::new_test(Some(Format::Json), &buffers);
        let mut notifier = DefaultNotifier { writer };

        notifier.update_status(NotificationType::Info, "starting checks").unwrap();
        notifier.update_status(NotificationType::Success, "All checks passed.").unwrap();

        let stdout = buffers.into_stdout_str();
        let lines: Vec<_> = stdout.lines().collect();
        assert_eq!(lines.len(), 2, "expected 2 JSON lines, got: {stdout}");

        let first_val: serde_json::Value = serde_json::from_str(lines[0]).unwrap();
        VerifiedMachineWriter::<StatusUpdate>::verify_schema(&first_val).unwrap();
        let first_update: StatusUpdate = serde_json::from_value(first_val).unwrap();
        assert_eq!(
            first_update,
            StatusUpdate { status: NotificationType::Info, message: "starting checks".to_string() }
        );

        let second_val: serde_json::Value = serde_json::from_str(lines[1]).unwrap();
        VerifiedMachineWriter::<StatusUpdate>::verify_schema(&second_val).unwrap();
        let second_update: StatusUpdate = serde_json::from_value(second_val).unwrap();
        assert_eq!(
            second_update,
            StatusUpdate {
                status: NotificationType::Success,
                message: "All checks passed.".to_string(),
            }
        );
    }

    #[fuchsia::test]
    async fn test_status_strict_missing_target_emits_schema_valid_json_no_ansi() {
        let strict_ctx = EnvironmentContext::strict(
            ffx_config::environment::ExecutableKind::Test,
            ffx_config::ConfigMap::new(),
        )
        .unwrap();
        let buffers = TestBuffers::default();
        let writer = VerifiedMachineWriter::<StatusUpdate>::new_test(Some(Format::Json), &buffers);
        let tool =
            Status { cmd: args::TargetStatus { proxy_connect_timeout: 2.0 }, ctx: strict_ctx };

        let err = tool.main(writer).await.expect_err("strict mode without --target should fail");
        assert!(err.to_string().contains("Diagnostics failed"), "Got: {err}");

        let stdout = buffers.into_stdout_str();
        assert!(!stdout.contains('\x1b'), "strict JSON output must not contain ANSI escapes");
        let lines: Vec<_> = stdout.lines().collect();
        assert!(!lines.is_empty(), "expected at least one StatusUpdate JSON line");
        for line in lines {
            let val: serde_json::Value = serde_json::from_str(line).unwrap();
            VerifiedMachineWriter::<StatusUpdate>::verify_schema(&val).unwrap();
        }
    }
}
