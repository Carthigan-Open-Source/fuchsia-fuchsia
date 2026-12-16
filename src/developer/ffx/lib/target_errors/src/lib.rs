// Copyright 2024 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

use errors::{FfxError, IntoExitCode};
use ffx_config::{ConfigLevel, ConfigSource};
use fidl_fuchsia_developer_ffx_common::{OpenTargetError, TargetConnectionError};
use safe_string::TermSafe;
use traceable_error::TraceableError;

/// Describes the source of a target specifier.
///
/// Note: The variants here do not directly map 1:1 to `ffx_config::ConfigLevel`
/// because default target resolution is intentionally stateless (see https://fxbug.dev/394619603).
/// Persistent stateful configuration levels (`User`, `Build`, `Global`) for `target.default`
/// are ignored by `ffx` to prevent configuration drift and cross-build/cross-device conflicts.
/// Instead, targets can only originate from:
/// - Command line flags (`-t` / `--target`, corresponding to `ConfigLevel::Runtime`)
/// - Programmatic overrides set directly in the tool (`context.override_target_specifier()`)
/// - Environment variables (e.g. `$FUCHSIA_NODENAME` set by `fx set-device`, or `$FUCHSIA_DEVICE_ADDR`,
///   evaluated via `ConfigLevel::Default`)
/// - Default configuration fallbacks from `config.json`
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum TargetSource {
    /// The target was specified on the command line via `-t` or `--target`.
    CommandLine,
    /// The target was overridden programmatically in the tool.
    Overridden,
    /// The target was configured via an environment variable (e.g. `$FUCHSIA_NODENAME` or `$FUCHSIA_DEVICE_ADDR`).
    Environment(String),
    /// The target was configured via default configuration.
    Default,
}

impl TargetSource {
    pub fn is_explicit(&self) -> bool {
        matches!(self, Self::CommandLine | Self::Overridden)
    }

    /// Returns a human-readable phrase describing where the target query came from.
    ///
    /// For [`Self::Environment`], control characters in the variable name are escaped via
    /// [`TermSafe::from_str_escaped`].
    pub fn source_description(&self) -> String {
        match self {
            Self::CommandLine => "specified on the command line".to_string(),
            Self::Overridden => "specified in the tool".to_string(),
            Self::Environment(var) => {
                format!("target configured by ${}", TermSafe::from_str_escaped(var))
            }
            Self::Default => "target configured in default config".to_string(),
        }
    }

    /// Returns a user-facing hint explaining how to change or clear the target query source.
    ///
    /// For non-standard [`Self::Environment`] variable names, control characters are escaped via
    /// [`TermSafe::from_str_escaped`].
    pub fn remediation_hint(&self) -> String {
        match self {
            Self::CommandLine | Self::Overridden => {
                "Use `ffx target list` to list known targets, and use a different target query."
                    .to_string()
            }
            Self::Environment(var) => {
                if var == "FUCHSIA_NODENAME" {
                    "This is set by `fx set-device <name>`. Change it with `fx set-device <name>`, or remove it with `fx unset-device` (or by unsetting $FUCHSIA_NODENAME).".to_string()
                } else if var == "FUCHSIA_DEVICE_ADDR" {
                    "Change or remove it by setting/unsetting $FUCHSIA_DEVICE_ADDR.".to_string()
                } else {
                    format!(
                        "Change or remove it by setting/unsetting ${}.",
                        TermSafe::from_str_escaped(var)
                    )
                }
            }
            Self::Default => {
                "Set a default target with `ffx config set target.default <name>` or specify one with `-t`.".to_string()
            }
        }
    }
}

impl From<ConfigSource> for TargetSource {
    fn from(src: ConfigSource) -> Self {
        if let Some(var) = src.expanded_var {
            TargetSource::Environment(var)
        } else {
            match src.level {
                ConfigLevel::Runtime => TargetSource::CommandLine,
                _ => TargetSource::Default,
            }
        }
    }
}

fn format_open_target_error(
    err: &OpenTargetError,
    target: &Option<String>,
    targets: &[String],
    target_source: &Option<TargetSource>,
) -> String {
    let target_str = target_string(target);
    match err {
        OpenTargetError::FailedDiscovery => match target_source {
            Some(src) if !src.is_explicit() && target_str != UNSPECIFIED_TARGET_NAME => {
                format!(
                    "Could not resolve default target {target_str} ({}) due to discovery failure",
                    src.source_description()
                )
            }
            _ => format!("Could not resolve specification {target_str} due to discovery failure"),
        },
        OpenTargetError::QueryAmbiguous => {
            let safe_targets: Vec<TermSafe> =
                targets.iter().map(TermSafe::from_str_escaped).collect();
            let joined = safe_targets.join("\n\t");
            if target_str == UNSPECIFIED_TARGET_NAME {
                format!(
                    "More than one device/emulator found. Use `ffx target list` to list known targets and specify one with the `-t` or `--target` flag.\nCurrently found: \n\t{joined}",
                )
            } else {
                match target_source {
                    Some(src) if !src.is_explicit() => {
                        format!(
                            "Default target {target_str} matched multiple targets ({}). {}\nCurrently found: \n\t{joined}",
                            src.source_description(),
                            src.remediation_hint(),
                        )
                    }
                    _ => {
                        format!(
                            "Target specification {target_str} matched multiple targets. Use `ffx target list` to list known targets, and use a more specific target query.\nCurrently found: \n\t{joined}",
                        )
                    }
                }
            }
        }
        OpenTargetError::TargetNotFound => {
            if target_str == UNSPECIFIED_TARGET_NAME {
                "No devices/emulators found. Please ensure the device you want to use is connected and reachable, or an emulator is started.".to_string()
            } else {
                match target_source {
                    Some(src) if !src.is_explicit() => {
                        format!(
                            "Default target {target_str} was not found ({}). {}",
                            src.source_description(),
                            src.remediation_hint()
                        )
                    }
                    _ => {
                        format!(
                            "Target specification {target_str} was not found. Use `ffx target list` to list known targets, and use a different target query."
                        )
                    }
                }
            }
        }
    }
}

/// The default target name if no target spec is given (for debugging, reporting to the user, etc).
pub const UNSPECIFIED_TARGET_NAME: &str = "[unspecified]";
/// The default target name if we fail to query the target's name.
pub const UNKNOWN_TARGET_NAME: &str = "<unknown>";
pub const BUG_REPORT_URL: &str =
    "https://issues.fuchsia.dev/issues/new?component=1378294&template=1838957";

/// FfxTargetError is an error type that maps FIDL errors onto to an error type
/// that can derive |thiserror::Error| for better error messages. These errors should
/// be used for target-based libraries.
/// To expose these errors at a higher level with ffx subtools that are not interested
/// in accessing the FIDL error, FfxTargetError should be transformed into FfxError using the
/// Into trait.
///
/// String fields (including [`TargetSource::Environment`] inside `target_source` and the cloned
/// `target`/`logs` fields produced by `Into<FfxError>`) retain raw, unescaped values; terminal
/// control characters are escaped during [`std::fmt::Display`].
#[derive(thiserror::Error, Clone, Debug)]
pub enum FfxTargetError {
    #[cfg(not(target_os = "fuchsia"))]
    #[error("{}", format_open_target_error(.err, .target, .targets, .target_source))]
    OpenTargetError {
        err: OpenTargetError,
        target: Option<String>,
        targets: Vec<String>,
        target_source: Option<TargetSource>,
    },

    #[cfg(not(target_os = "fuchsia"))]
    #[error("{}", format_target_connection_error(.err, .target, .logs))]
    TargetConnectionError {
        err: TargetConnectionError,
        target: Option<String>,
        logs: Option<String>,
    },
}

fn format_target_connection_error(
    err: &TargetConnectionError,
    target: &Option<String>,
    logs: &Option<String>,
) -> String {
    if matches!(err, TargetConnectionError::TargetIncompatible) {
        return match logs.as_deref() {
            Some(logs) => format!("{}.", TermSafe::from_str_escaped(logs)),
            None => format!(
                "ffx revision {:#X} is not compatible with the target. Unable to determine target ABI revision.",
                version_history_data::HISTORY
                    .get_misleading_version_for_ffx()
                    .abi_revision
                    .as_u64(),
            ),
        };
    }

    let target_str = target_string(target);
    match err {
        TargetConnectionError::PermissionDenied
        | TargetConnectionError::ConnectionRefused
        | TargetConnectionError::ConnectionClosedByRemoteHost
        | TargetConnectionError::UnknownNameOrService
        | TargetConnectionError::Timeout
        | TargetConnectionError::KeyVerificationFailure
        | TargetConnectionError::NoRouteToHost
        | TargetConnectionError::NetworkUnreachable
        | TargetConnectionError::InvalidArgument => {
            let reason = match err {
                TargetConnectionError::PermissionDenied => "Permission denied",
                TargetConnectionError::ConnectionRefused => "Connection refused",
                TargetConnectionError::ConnectionClosedByRemoteHost => {
                    "Connection closed by remote host"
                }
                TargetConnectionError::UnknownNameOrService => "Unknown name or service",
                TargetConnectionError::Timeout => "Timed out awaiting connection",
                TargetConnectionError::KeyVerificationFailure => "Key verification failed",
                TargetConnectionError::NoRouteToHost => "No route to host",
                TargetConnectionError::NetworkUnreachable => "Network unreachable",
                TargetConnectionError::InvalidArgument => {
                    "Invalid argument. Please check the address of the target you are attempting to add"
                }
                _ => unreachable!(),
            };
            format!("Could not establish SSH connection to the target {target_str}: {reason}.")
        }
        TargetConnectionError::UnknownError => {
            let escaped_logs = logs.as_deref().map(TermSafe::from_str_escaped);
            let detail = escaped_logs.as_deref().unwrap_or(
                "As-yet unknown error. Please refer to the logs at `ffx config get log.dir` and look for 'Unknown host-pipe error received'",
            );
            format!(
                "Could not establish SSH connection to the target {target_str}. {detail}. Report the error to the FFX team at {BUG_REPORT_URL}"
            )
        }
        TargetConnectionError::FidlCommunicationError
        | TargetConnectionError::RcsConnectionError
        | TargetConnectionError::FailedToKnockService => {
            let detail = match err {
                TargetConnectionError::FidlCommunicationError => {
                    "FIDL communication to the Remote Control Service failed"
                }
                TargetConnectionError::RcsConnectionError => {
                    "the Remote Control Service failed initiating a test connection"
                }
                TargetConnectionError::FailedToKnockService => {
                    "the Remote Control Service test connection was dropped prematurely"
                }
                _ => unreachable!(),
            };
            format!(
                "Connection was established to {target_str}, but {detail}. It may help to try running the command again. If this problem persists, please open a bug at {BUG_REPORT_URL}"
            )
        }
        TargetConnectionError::TargetIncompatible => unreachable!(),
    }
}

/// Formats an optional target specifier for human-readable error messages.
///
/// Returns [`UNSPECIFIED_TARGET_NAME`] for `None` or `Some("")`, and otherwise wraps the specifier
/// in double quotes with terminal control characters escaped via [`TermSafe::from_str_escaped`].
pub fn target_string(matcher: &Option<String>) -> String {
    match matcher.as_deref() {
        None | Some("") => UNSPECIFIED_TARGET_NAME.to_string(),
        Some(spec) => format!("\"{}\"", TermSafe::from_str_escaped(spec)),
    }
}

impl IntoExitCode for FfxTargetError {
    fn exit_code(&self) -> i32 {
        match self {
            FfxTargetError::OpenTargetError { err, .. } => {
                i32::try_from(err.into_primitive()).unwrap_or(1)
            }
            FfxTargetError::TargetConnectionError { err, .. } => {
                i32::try_from(err.into_primitive()).unwrap_or(1)
            }
        }
    }
}
impl Into<FfxError> for FfxTargetError {
    fn into(self) -> FfxError {
        match self {
            FfxTargetError::OpenTargetError { ref target, .. } => FfxError::OpenTargetError {
                err: Box::new(self.clone()),
                target: target.clone(),
                exit_code: self.exit_code(),
            },
            FfxTargetError::TargetConnectionError { ref logs, ref target, .. } => {
                FfxError::TargetConnectionError {
                    err: Box::new(self.clone()),
                    target: target.clone(),
                    logs: logs.clone(),
                }
            }
        }
    }
}

impl TraceableError for FfxTargetError {
    fn as_any(&self) -> &dyn ::std::any::Any {
        self
    }

    fn layer_code(&self) -> String {
        let variant_str = match self {
            Self::OpenTargetError { err, .. } => format!("OpenTargetError({:?})", err),
            Self::TargetConnectionError { err, .. } => format!("TargetConnectionError({:?})", err),
        };
        format!("target_errors::FfxTargetError::{}", variant_str)
    }

    fn chain_codes(&self) -> Vec<String> {
        vec![self.layer_code()]
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use regex::Regex;

    #[fuchsia::test]
    fn test_open_target_error_string_display() {
        fn error_message(
            err: OpenTargetError,
            target: Option<&str>,
            source: Option<TargetSource>,
        ) -> String {
            format!(
                "{}",
                FfxTargetError::OpenTargetError {
                    err,
                    target: target.map(|s| s.to_owned()),
                    targets: vec!["foo".to_string(), "bar".to_string()],
                    target_source: source,
                }
            )
        }

        // Test without source (legacy/unspecified source behavior)
        assert!(
            error_message(OpenTargetError::QueryAmbiguous, Some("ambigious-query"), None)
                .contains("Target specification \"ambigious-query\" matched multiple targets")
        );
        assert!(
            !Regex::new(r"Target specification .* matched multiple targets")
                .unwrap()
                .is_match(error_message(OpenTargetError::QueryAmbiguous, None, None).as_str())
        );

        assert!(
            error_message(OpenTargetError::TargetNotFound, Some("nonexistent-target"), None)
                .contains("Target specification \"nonexistent-target\" was not found")
        );
        assert!(
            !Regex::new(r"Target specification .* was not found")
                .unwrap()
                .is_match(error_message(OpenTargetError::TargetNotFound, None, None).as_str())
        );

        // Test with CommandLine source
        assert_eq!(
            error_message(
                OpenTargetError::TargetNotFound,
                Some("nonexistent-target"),
                Some(TargetSource::CommandLine),
            ),
            "Target specification \"nonexistent-target\" was not found. Use `ffx target list` to list known targets, and use a different target query."
        );

        // Test with Overridden source
        let overridden_err = error_message(
            OpenTargetError::TargetNotFound,
            Some("foo"),
            Some(TargetSource::Overridden),
        );
        assert_eq!(
            overridden_err,
            "Target specification \"foo\" was not found. Use `ffx target list` to list known targets, and use a different target query."
        );

        // Test with FUCHSIA_NODENAME environment source
        let nodename_err = error_message(
            OpenTargetError::TargetNotFound,
            Some("foo"),
            Some(TargetSource::Environment("FUCHSIA_NODENAME".to_string())),
        );
        assert!(nodename_err.contains(
            "Default target \"foo\" was not found (target configured by $FUCHSIA_NODENAME)."
        ));
        assert!(nodename_err.contains("fx set-device"));
        assert!(nodename_err.contains("fx unset-device"));

        // Test with FUCHSIA_DEVICE_ADDR environment source
        let addr_err = error_message(
            OpenTargetError::TargetNotFound,
            Some("192.168.1.1"),
            Some(TargetSource::Environment("FUCHSIA_DEVICE_ADDR".to_string())),
        );
        assert!(addr_err.contains("Default target \"192.168.1.1\" was not found (target configured by $FUCHSIA_DEVICE_ADDR)."));
        assert!(addr_err.contains("setting/unsetting $FUCHSIA_DEVICE_ADDR"));

        // Test with Default config source
        let default_config_err = error_message(
            OpenTargetError::TargetNotFound,
            Some("foo"),
            Some(TargetSource::Default),
        );
        assert!(default_config_err.contains(
            "Default target \"foo\" was not found (target configured in default config)."
        ));

        // Test QueryAmbiguous with source
        let ambig_err = error_message(
            OpenTargetError::QueryAmbiguous,
            Some("foo"),
            Some(TargetSource::Environment("FUCHSIA_NODENAME".to_string())),
        );
        assert!(ambig_err.contains("Default target \"foo\" matched multiple targets (target configured by $FUCHSIA_NODENAME)."));

        // Test FailedDiscovery with source
        let failed_disc_err = error_message(
            OpenTargetError::FailedDiscovery,
            Some("foo"),
            Some(TargetSource::Environment("FUCHSIA_NODENAME".to_string())),
        );
        assert_eq!(
            failed_disc_err,
            "Could not resolve default target \"foo\" (target configured by $FUCHSIA_NODENAME) due to discovery failure"
        );
    }

    #[fuchsia::test]
    fn test_target_string() {
        assert_eq!(target_string(&None), UNSPECIFIED_TARGET_NAME);
        assert_eq!(target_string(&Some("".to_string())), UNSPECIFIED_TARGET_NAME);
        assert_eq!(target_string(&Some("kittens".to_string())), "\"kittens\"");
        assert_eq!(
            target_string(&Some("bad\x1b[31m\n\u{009b}H".to_string())),
            "\"bad\\u{1b}[31m\\n\\u{9b}H\""
        );
    }

    #[fuchsia::test]
    fn test_traceable_error() {
        let err = FfxTargetError::TargetConnectionError {
            err: TargetConnectionError::Timeout,
            target: Some("test".to_string()),
            logs: None,
        };
        assert_eq!(err.chain_codes().len(), 1);
        assert_eq!(
            err.layer_code(),
            "target_errors::FfxTargetError::TargetConnectionError(Timeout)"
        );

        let open_err = FfxTargetError::OpenTargetError {
            err: OpenTargetError::TargetNotFound,
            target: None,
            targets: vec![],
            target_source: None,
        };
        assert_eq!(
            open_err.layer_code(),
            "target_errors::FfxTargetError::OpenTargetError(TargetNotFound)"
        );
    }

    #[fuchsia::test]
    fn test_target_connection_error_escapes_control_characters() {
        let ssh_variants = [
            (TargetConnectionError::PermissionDenied, "Permission denied."),
            (TargetConnectionError::ConnectionRefused, "Connection refused."),
            (
                TargetConnectionError::ConnectionClosedByRemoteHost,
                "Connection closed by remote host.",
            ),
            (TargetConnectionError::UnknownNameOrService, "Unknown name or service."),
            (TargetConnectionError::Timeout, "Timed out awaiting connection."),
            (TargetConnectionError::KeyVerificationFailure, "Key verification failed."),
            (TargetConnectionError::NoRouteToHost, "No route to host."),
            (TargetConnectionError::NetworkUnreachable, "Network unreachable."),
            (
                TargetConnectionError::InvalidArgument,
                "Invalid argument. Please check the address of the target you are attempting to add.",
            ),
        ];
        for (variant, expected_suffix) in ssh_variants {
            let rendered = FfxTargetError::TargetConnectionError {
                err: variant,
                target: Some("tgt\x1b[31m".to_string()),
                logs: None,
            }
            .to_string();
            assert_eq!(
                rendered,
                format!(
                    "Could not establish SSH connection to the target \"tgt\\u{{1b}}[31m\": {expected_suffix}"
                )
            );
        }

        let rcs_variants = [
            (
                TargetConnectionError::FidlCommunicationError,
                "FIDL communication to the Remote Control Service failed",
            ),
            (
                TargetConnectionError::RcsConnectionError,
                "the Remote Control Service failed initiating a test connection",
            ),
            (
                TargetConnectionError::FailedToKnockService,
                "the Remote Control Service test connection was dropped prematurely",
            ),
        ];
        for (variant, expected_detail) in rcs_variants {
            let rendered = FfxTargetError::TargetConnectionError {
                err: variant,
                target: Some("tgt\nfake".to_string()),
                logs: None,
            }
            .to_string();
            assert!(
                rendered.starts_with(&format!(
                    "Connection was established to \"tgt\\nfake\", but {expected_detail}."
                )),
                "unexpected rendering: {rendered:?}"
            );
            assert!(!rendered.chars().any(char::is_control));
        }

        let conn_err = FfxTargetError::TargetConnectionError {
            err: TargetConnectionError::UnknownError,
            target: Some("tgt\x1b[31m".to_string()),
            logs: Some("ssh err\x1b[2J\nforged\u{009b}H".to_string()),
        };
        let rendered = conn_err.to_string();
        assert!(!rendered.chars().any(char::is_control));
        assert!(rendered.contains("\"tgt\\u{1b}[31m\""));
        assert!(rendered.contains("ssh err\\u{1b}[2J\\nforged\\u{9b}H"));

        let unknown_no_logs = FfxTargetError::TargetConnectionError {
            err: TargetConnectionError::UnknownError,
            target: Some("tgt".to_string()),
            logs: None,
        }
        .to_string();
        assert!(unknown_no_logs.contains("As-yet unknown error."));

        let incompat_some = FfxTargetError::TargetConnectionError {
            err: TargetConnectionError::TargetIncompatible,
            target: None,
            logs: Some("abi\x1b[31m\nmismatch".to_string()),
        }
        .to_string();
        assert_eq!(incompat_some, "abi\\u{1b}[31m\\nmismatch.");

        let incompat_none = FfxTargetError::TargetConnectionError {
            err: TargetConnectionError::TargetIncompatible,
            target: Some("ignored\x1b[31m".to_string()),
            logs: None,
        }
        .to_string();
        assert!(incompat_none.contains("is not compatible with the target."));
        assert!(!incompat_none.chars().any(char::is_control));
    }

    #[fuchsia::test]
    fn test_open_target_error_and_source_escape_control_characters() {
        let src = TargetSource::Environment("MY_VAR\x1b[2J".to_string());
        assert_eq!(src.source_description(), "target configured by $MY_VAR\\u{1b}[2J");
        assert_eq!(
            src.remediation_hint(),
            "Change or remove it by setting/unsetting $MY_VAR\\u{1b}[2J."
        );

        let ambig_err = FfxTargetError::OpenTargetError {
            err: OpenTargetError::QueryAmbiguous,
            target: None,
            targets: vec!["node1\x1b[31m".to_string(), "node2\nfake".to_string()],
            target_source: None,
        }
        .to_string();
        assert!(!ambig_err.contains('\x1b'));
        assert!(ambig_err.contains("\tnode1\\u{1b}[31m\n\tnode2\\nfake"));

        let ambig_env = FfxTargetError::OpenTargetError {
            err: OpenTargetError::QueryAmbiguous,
            target: Some("q\x1b[31m".to_string()),
            targets: vec!["a\nb".to_string()],
            target_source: Some(src.clone()),
        }
        .to_string();
        assert!(!ambig_env.contains('\x1b'));
        assert!(ambig_env.contains("\"q\\u{1b}[31m\""));
        assert!(ambig_env.contains("target configured by $MY_VAR\\u{1b}[2J"));
        assert!(ambig_env.contains("setting/unsetting $MY_VAR\\u{1b}[2J."));
        assert!(ambig_env.contains("\ta\\nb"));

        let ambig_explicit = FfxTargetError::OpenTargetError {
            err: OpenTargetError::QueryAmbiguous,
            target: Some("q\r".to_string()),
            targets: vec!["x\x7f".to_string()],
            target_source: Some(TargetSource::CommandLine),
        }
        .to_string();
        assert!(ambig_explicit.contains("\"q\\r\""));
        assert!(ambig_explicit.contains("\tx\\u{7f}"));

        for variant in [OpenTargetError::FailedDiscovery, OpenTargetError::TargetNotFound] {
            let rendered = FfxTargetError::OpenTargetError {
                err: variant,
                target: Some("t\x1b[31m".to_string()),
                targets: vec![],
                target_source: Some(src.clone()),
            }
            .to_string();
            assert!(!rendered.contains('\x1b'));
            assert!(rendered.contains("\"t\\u{1b}[31m\""));
            assert!(rendered.contains("target configured by $MY_VAR\\u{1b}[2J"));
        }
    }

    #[fuchsia::test]
    fn test_into_ffx_error_preserves_raw_fields_and_escapes_display() {
        let raw_target = "tgt\x1b[31m".to_string();
        let raw_logs = "log\x1b[2J\nforged".to_string();
        let ffx_err: FfxError = FfxTargetError::TargetConnectionError {
            err: TargetConnectionError::UnknownError,
            target: Some(raw_target.clone()),
            logs: Some(raw_logs.clone()),
        }
        .into();
        let displayed = ffx_err.to_string();
        assert!(!displayed.chars().any(char::is_control));
        assert!(displayed.contains("\"tgt\\u{1b}[31m\""));
        assert!(displayed.contains("log\\u{1b}[2J\\nforged"));
        match ffx_err {
            FfxError::TargetConnectionError { target, logs, .. } => {
                assert_eq!(target.as_deref(), Some(raw_target.as_str()));
                assert_eq!(logs.as_deref(), Some(raw_logs.as_str()));
            }
            other => panic!("unexpected FfxError variant: {other:?}"),
        }
    }
}
