// Copyright 2026 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

use errors::FfxError;
use ffx_agent::AgentLockError;
use std::net::SocketAddr;
use target_errors::FfxTargetError;

#[derive(Debug, thiserror::Error, Clone, PartialEq)]
pub enum TargetResolutionError {
    #[error("Target {node_name:?} did not have a product address")]
    MissingProductAddress { node_name: Option<String> },

    #[error("Target does not connect via networking")]
    NonNetworkTarget,

    #[error("Network connections are disabled in configuration (connectivity.enable_network)")]
    NetworkDisabled,

    #[error("USB connections are disabled in configuration (connectivity.enable_usb)")]
    UsbDisabled,

    #[error("VSOCK connections are disabled in configuration (connectivity.enable_vsock)")]
    VsockDisabled,

    #[error("Timeout after {timeout:?} identifying manual target {addr}")]
    ManualTargetTimeout { addr: SocketAddr, timeout: std::time::Duration },

    #[error("Connection to target was terminated")]
    ConnectionTerminated,

    #[error(
        "Target identity mismatch for '{}' at {}: target reported nodename {}, serial {} (a cached or registered target address may be stale)",
        safe_string::TermSafe::from_str_escaped(.expected_query),
        safe_string::TermSafe::from_str_escaped(.target_spec),
        format_identity_field(.actual_nodename),
        format_identity_field(.actual_serial),
    )]
    IdentityMismatch {
        expected_query: String,
        target_spec: String,
        actual_nodename: Option<String>,
        actual_serial: Option<String>,
    },
}

fn format_identity_field(value: &Option<String>) -> String {
    match value {
        Some(s) => format!("{s:?}"),
        None => "none".to_string(),
    }
}

#[derive(Debug, thiserror::Error)]
pub enum FfxTargetCrateError {
    #[error("Cache error: {0}")]
    Cache(#[from] crate::cache::CacheError),

    #[error("Registry error: {0}")]
    Registry(#[from] crate::registry::RegistryError),

    #[error("Connection error: {0}")]
    Connection(#[from] crate::connection::ConnectionError),

    #[error("Knock error: {0}")]
    Knock(#[from] crate::KnockError),

    #[error("Ffx configuration error: {0}")]
    Config(#[from] ffx_config::api::ConfigError),

    #[error("Socket address translation failed: {0}")]
    SocketAddr(#[from] std::net::AddrParseError),

    #[error("Discovery error: {0}")]
    Discovery(#[from] discovery::error::Error),

    #[error("Target error: {0}")]
    Target(#[from] FfxError),

    #[error("Target parsing error: {0}")]
    JsonParse(#[from] serde_json::Error),

    #[error("Target resolution error: {0}")]
    Resolution(#[from] TargetResolutionError),

    #[error("{0}")]
    AgentLock(#[from] AgentLockError),

    #[error("Identify host failed with error: {0:?}")]
    IdentifyHost(fdomain_fuchsia_developer_remotecontrol::IdentifyHostError),

    #[error("Invalid network interface ID: {0}")]
    InvalidInterfaceId(#[from] netext::InvalidInterfaceIdError),

    #[error("FIDL error")]
    Fidl(#[from] fidl::Error),

    #[error(transparent)]
    Fallback(anyhow::Error),
}

impl From<FfxTargetError> for FfxTargetCrateError {
    fn from(err: FfxTargetError) -> Self {
        Self::Target(err.into())
    }
}

impl From<anyhow::Error> for FfxTargetCrateError {
    fn from(err: anyhow::Error) -> Self {
        match err.downcast::<FfxError>() {
            Ok(ffx_err) => Self::Target(ffx_err),
            Err(err) => match err.downcast::<FfxTargetError>() {
                Ok(target_err) => Self::Target(target_err.into()),
                Err(err) => Self::Fallback(err),
            },
        }
    }
}

impl FfxTargetCrateError {
    /// Converts this error into a user-facing command error (`Error::User`) if the underlying
    /// error represents a target resolution or connection failure that is actionable by the
    /// user (such as target not found or ambiguous target query). Otherwise, wraps it as an
    /// unexpected error (`Error::Unexpected`).
    pub fn into_command_error(self) -> ffx_command_error::Error {
        match self {
            Self::Target(err) => ffx_command_error::Error::User(anyhow::Error::new(err)),
            Self::AgentLock(err) => err.into_command_error(),
            Self::Resolution(
                err @ (TargetResolutionError::IdentityMismatch { .. }
                | TargetResolutionError::NonNetworkTarget
                | TargetResolutionError::NetworkDisabled
                | TargetResolutionError::UsbDisabled
                | TargetResolutionError::VsockDisabled),
            ) => ffx_command_error::Error::User(anyhow::Error::new(err)),
            Self::Knock(crate::KnockError::NoTargetRegistry(err)) => {
                Self::from(err).into_command_error()
            }
            Self::Knock(crate::KnockError::NonCritical(err)) => ffx_command_error::Error::User(
                ffx_command_error::NonFatalError(anyhow::Error::new(Self::Knock(
                    crate::KnockError::NonCritical(err),
                )))
                .into(),
            ),
            Self::Fallback(err) => ffx_command_error::Error::Unexpected(err),
            other => ffx_command_error::Error::Unexpected(anyhow::Error::new(other)),
        }
    }
}

impl Into<ffx_command_error::Error> for FfxTargetCrateError {
    fn into(self) -> ffx_command_error::Error {
        self.into_command_error()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use target_errors::OpenTargetError;

    #[test]
    fn test_into_command_error_from_ffx_target_error() {
        let target_err = FfxTargetError::OpenTargetError {
            err: OpenTargetError::TargetNotFound,
            target: Some("test-target".to_string()),
            targets: vec![],
            target_source: None,
        };
        let crate_err: FfxTargetCrateError = target_err.into();
        let cmd_err = crate_err.into_command_error();
        match cmd_err {
            ffx_command_error::Error::User(user_err) => {
                let ffx_err = user_err.downcast_ref::<FfxError>().expect("expected FfxError");
                assert!(matches!(ffx_err, FfxError::OpenTargetError { .. }));
                let inner = user_err
                    .source()
                    .and_then(|s| s.downcast_ref::<FfxTargetError>())
                    .expect("expected inner FfxTargetError");
                assert!(matches!(
                    inner,
                    FfxTargetError::OpenTargetError { err: OpenTargetError::TargetNotFound, .. }
                ));
            }
            other => panic!("expected Error::User, got {other:?}"),
        }
    }

    #[test]
    fn test_into_command_error_from_ffx_error() {
        let ffx_err = errors::ffx_error!("some ffx error");
        let crate_err: FfxTargetCrateError = ffx_err.into();
        let cmd_err = crate_err.into_command_error();
        match cmd_err {
            ffx_command_error::Error::User(user_err) => {
                let inner = user_err.downcast_ref::<FfxError>().expect("expected FfxError");
                assert_eq!(inner.to_string(), "some ffx error");
            }
            other => panic!("expected Error::User, got {other:?}"),
        }
    }

    #[test]
    fn test_into_command_error_from_anyhow_wrapping_ffx_target_error() {
        let target_err = FfxTargetError::OpenTargetError {
            err: OpenTargetError::QueryAmbiguous,
            target: Some("ambiguous".to_string()),
            targets: vec!["t1".to_string(), "t2".to_string()],
            target_source: None,
        };
        let anyhow_err = anyhow::Error::new(target_err);
        let crate_err: FfxTargetCrateError = anyhow_err.into();
        let cmd_err = crate_err.into_command_error();
        match cmd_err {
            ffx_command_error::Error::User(user_err) => {
                let ffx_err = user_err.downcast_ref::<FfxError>().expect("expected FfxError");
                assert!(matches!(ffx_err, FfxError::OpenTargetError { .. }));
            }
            other => panic!("expected Error::User, got {other:?}"),
        }
    }

    #[test]
    fn test_into_command_error_from_anyhow_wrapping_ffx_error() {
        let ffx_err = errors::ffx_error!("wrapped error");
        let anyhow_err = anyhow::Error::new(ffx_err);
        let crate_err: FfxTargetCrateError = anyhow_err.into();
        let cmd_err = crate_err.into_command_error();
        match cmd_err {
            ffx_command_error::Error::User(user_err) => {
                let inner = user_err.downcast_ref::<FfxError>().expect("expected FfxError");
                assert_eq!(inner.to_string(), "wrapped error");
            }
            other => panic!("expected Error::User, got {other:?}"),
        }
    }

    #[test]
    fn test_into_command_error_from_unexpected_anyhow() {
        let anyhow_err = anyhow::anyhow!("something unexpected broke");
        let crate_err: FfxTargetCrateError = anyhow_err.into();
        let cmd_err = crate_err.into_command_error();
        match cmd_err {
            ffx_command_error::Error::Unexpected(err) => {
                assert_eq!(err.to_string(), "something unexpected broke");
            }
            other => panic!("expected Error::Unexpected, got {other:?}"),
        }
    }

    #[fuchsia::test]
    fn test_into_command_error_from_non_network_target() {
        let crate_err = FfxTargetCrateError::Resolution(TargetResolutionError::NonNetworkTarget);
        let cmd_err = crate_err.into_command_error();
        assert!(matches!(cmd_err, ffx_command_error::Error::User(_)));
    }

    #[fuchsia::test]
    fn test_into_command_error_from_other_variants() {
        let crate_err =
            FfxTargetCrateError::Resolution(TargetResolutionError::ConnectionTerminated);
        let cmd_err = crate_err.into_command_error();
        assert!(matches!(cmd_err, ffx_command_error::Error::Unexpected(_)));
    }
    #[test]
    fn test_identity_mismatch_formatting() {
        let err = TargetResolutionError::IdentityMismatch {
            expected_query: "id:SER123".to_string(),
            target_spec: "127.0.0.1:22".to_string(),
            actual_nodename: Some("bad\x1b[31m-node".to_string()),
            actual_serial: None,
        };
        let msg = err.to_string();
        assert_eq!(
            msg,
            r#"Target identity mismatch for 'id:SER123' at 127.0.0.1:22: target reported nodename "bad\u{1b}[31m-node", serial none (a cached or registered target address may be stale)"#
        );
    }

    #[test]
    fn test_into_command_error_from_disabled_transport() {
        for disabled in [
            TargetResolutionError::NetworkDisabled,
            TargetResolutionError::UsbDisabled,
            TargetResolutionError::VsockDisabled,
        ] {
            let cmd_err = FfxTargetCrateError::Resolution(disabled).into_command_error();
            assert!(matches!(cmd_err, ffx_command_error::Error::User(_)), "{cmd_err:?}");
            assert!(cmd_err.to_string().contains("connectivity.enable_"), "{cmd_err}");
        }
    }

    #[fuchsia::test]
    fn test_agent_lock_into_command_error() {
        let lock_err = FfxTargetCrateError::AgentLock(AgentLockError::NotClaimed("SER1".into()))
            .into_command_error();
        assert!(matches!(lock_err, ffx_command_error::Error::User(_)), "{lock_err:?}");
        assert!(lock_err.to_string().contains("ffx agent claim id:SER1"), "{lock_err}");
    }

    #[fuchsia::test]
    fn test_into_command_error_from_knock_no_target_registry() {
        let target_err = FfxTargetError::OpenTargetError {
            err: OpenTargetError::NoTargetRegistry,
            target: Some("name:my-node".to_string()),
            targets: vec![],
            target_source: None,
        };
        let cmd_err = FfxTargetCrateError::Knock(crate::KnockError::NoTargetRegistry(target_err))
            .into_command_error();
        crate::resolve::test::assert_open_target_error(cmd_err, OpenTargetError::NoTargetRegistry);
    }
}
