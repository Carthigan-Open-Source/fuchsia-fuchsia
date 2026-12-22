// Copyright 2026 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

use safe_string::TermSafe;
use std::borrow::Cow;
use thiserror::Error;

fn max_backtick_run(s: &str) -> usize {
    let mut max_run = 0;
    let mut current = 0;
    for b in s.bytes() {
        if b == b'`' {
            current += 1;
            max_run = max_run.max(current);
        } else {
            current = 0;
        }
    }
    max_run
}

fn format_cli_command(subcommand: &str, serial: &str) -> Option<String> {
    if !crate::lock::is_valid_serial(serial) {
        return None;
    }
    if serial.chars().all(|c| c.is_ascii_alphanumeric() || matches!(c, '.' | '_' | ':' | '+' | '-'))
    {
        return Some(format!("`ffx agent {subcommand} id:{serial}`"));
    }
    let quoted = format!("'id:{}'", serial.replace('\'', "'\\''"));
    let cmd = format!("ffx agent {subcommand} {quoted}");
    let backticks = max_backtick_run(serial);
    if backticks == 0 {
        Some(format!("`{cmd}`"))
    } else {
        let fence = "`".repeat(backticks + 1);
        Some(format!("{fence} {cmd} {fence}"))
    }
}

fn display_serial(serial: &str, valid: bool) -> Cow<'_, str> {
    if valid {
        Cow::Borrowed(serial)
    } else {
        Cow::Owned(TermSafe::from_str_escaped(serial).to_string())
    }
}

fn format_not_claimed(serial: &str) -> String {
    let cmd = format_cli_command("claim", serial);
    let shown = display_serial(serial, cmd.is_some());
    let prefix = format!("Target 'id:{shown}' is not claimed.");
    match cmd {
        Some(cmd) => format!("{prefix} Claim it first via {cmd}."),
        None => format!("{prefix} Serial is invalid and cannot be claimed via the CLI."),
    }
}

fn format_claimed_by_other(serial: &str, owner: &str) -> String {
    let cmd = format_cli_command("release", serial);
    let shown_serial = display_serial(serial, cmd.is_some());
    let escaped_owner = TermSafe::from_str_escaped(owner);
    let prefix = format!(
        "Target 'id:{shown_serial}' is currently claimed by agent session '{escaped_owner}'.\n\
         Please try communicating with the owning agent, or ask the user to "
    );
    match cmd {
        Some(cmd) => format!("{prefix}run {cmd}."),
        None => format!(
            "{prefix}remove the lockfile manually \
             (serial is invalid and cannot be released via the CLI)."
        ),
    }
}

fn format_serial_required(target: &Option<String>) -> String {
    let subject = match target {
        Some(spec) if !spec.is_empty() => format!("target {spec:?}"),
        _ => "the target".to_string(),
    };
    format!(
        "Agent target ownership is enabled, but {subject} has no verifiable serial number. \
         Run `ffx target list` to find a target with a serial, claim it via \
         `ffx agent claim id:<serial>`, and target it by `-t id:<serial>` or nodename."
    )
}

/// Errors returned by agent session identity resolution and target lockfile operations.
///
/// Variant `String` fields retain the raw, unescaped values so programmatic callers can inspect
/// them verbatim; `Display` escapes terminal control characters (C0, DEL, and C1). Callers
/// printing extracted fields directly to a terminal should escape them first.
#[derive(Debug, Error)]
pub enum AgentLockError {
    /// Agent environment was detected, but no valid session identifier could be resolved.
    #[error(
        "Agent environment detected, but no agent session ID was found. \
         Please set $FFX_AGENT_SESSION_ID to a unique session identifier."
    )]
    MissingSessionId,

    /// Target serial number is empty or contains `/` or control characters.
    #[error("Invalid target serial number '{}'.", TermSafe::from_str_escaped(.0))]
    InvalidTarget(String),

    /// Target is not currently claimed.
    #[error("{}", format_not_claimed(.0))]
    NotClaimed(String),

    /// Target is claimed by another agent session.
    #[error("{}", format_claimed_by_other(.serial, .owner))]
    ClaimedByOther {
        /// Serial number of the target.
        serial: String,
        /// Session ID of the conflicting owning agent.
        owner: String,
    },

    /// Agent target ownership requires a target serial number to verify against `<serial>.lock`,
    /// but either a direct address/transport specifier bypassed discovery or the resolved target
    /// reported no serial number.
    #[error("{}", format_serial_required(.target))]
    TargetSerialRequired {
        /// Display name or specifier of the target, or `None` if unavailable.
        target: Option<String>,
    },

    /// I/O error occurred during lockfile operations.
    #[error("I/O error accessing agent lockfile: {0}")]
    Io(#[from] std::io::Error),
}

impl AgentLockError {
    /// Converts this error into `Error::User` for actionable ownership and specifier failures, or
    /// `Error::Unexpected` for lockfile I/O errors.
    pub fn into_command_error(self) -> ffx_command_error::Error {
        match self {
            Self::MissingSessionId
            | Self::InvalidTarget(_)
            | Self::NotClaimed(_)
            | Self::ClaimedByOther { .. }
            | Self::TargetSerialRequired { .. } => ffx_command_error::user_error!(self),
            Self::Io(_) => ffx_command_error::bug!(self),
        }
    }
}

impl From<AgentLockError> for ffx_command_error::Error {
    fn from(err: AgentLockError) -> Self {
        err.into_command_error()
    }
}
