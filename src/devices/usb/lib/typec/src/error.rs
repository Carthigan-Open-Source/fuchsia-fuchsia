// Copyright 2026 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

//! Error and result types for [`crate::TypecPort`].

/// Error returned by [`crate::TypecPort`] turns and [`crate::TimerOutcome::EnableCompleted`].
#[non_exhaustive]
#[derive(Debug, thiserror::Error)]
pub enum Error {
    /// A prior mutating [`crate::TypecPort`] turn future was dropped mid-await; call
    /// [`crate::TypecPort::recover_from_reset`] before issuing further turns.
    #[error("TypecPort turn was dropped mid-execution; call recover_from_reset")]
    TurnAborted,
    /// VBUS or VCONN sourcing could not be stopped, leaving the port `Disabled`.
    ///
    /// When a turn's primary failure is a [`crate::PortController`] or [`crate::Typec`] callback
    /// error (such as a failed attach or boot-source cut), the turn returns [`Self::Driver`] while
    /// still reporting any stuck rails through [`crate::Typec::on_port_disabled`] and
    /// [`crate::TypecStatus`].
    #[error("VBUS or VCONN sourcing could not be stopped; the port is disabled")]
    SourceStuck,
    /// Port actor task stopped before completing the command (including mid-turn or during an enable
    /// hold).
    #[error("Type-C port actor closed")]
    ActorClosed,
    /// A pending `tErrorRecovery` enable hold was cancelled by disabling the port.
    #[error("port disabled before tErrorRecovery elapsed")]
    EnableCancelled,
    /// Hardware controller ([`crate::PortController`]) or policy callback ([`crate::Typec`])
    /// failure, or an unexpected internal driver state.
    #[error(transparent)]
    Driver(anyhow::Error),
}

impl Error {
    /// Returns a best-effort clone of this error, preserving structured variants and formatting
    /// [`Self::Driver`] messages.
    pub fn clone_error(&self) -> Self {
        match self {
            Self::TurnAborted => Self::TurnAborted,
            Self::SourceStuck => Self::SourceStuck,
            Self::ActorClosed => Self::ActorClosed,
            Self::EnableCancelled => Self::EnableCancelled,
            Self::Driver(source) => Self::Driver(anyhow::anyhow!("{source:#}")),
        }
    }
}

/// Convenience [`std::result::Result`] alias using [`Error`].
pub type Result<T> = std::result::Result<T, Error>;

#[cfg(test)]
mod tests {
    use super::Error;

    /// Verifies that `Error::clone_error` preserves structured variants and formats `Error::Driver`
    /// messages.
    #[fuchsia::test]
    fn test_clone_error_preserves_variants() {
        const DRIVER_ERR_MSG: &str = "bus timeout";
        const OUTER_ERR_MSG: &str = "writing ROLE_CONTROL";

        assert!(matches!(Error::TurnAborted.clone_error(), Error::TurnAborted));
        assert!(matches!(Error::SourceStuck.clone_error(), Error::SourceStuck));
        assert!(matches!(Error::ActorClosed.clone_error(), Error::ActorClosed));
        assert!(matches!(Error::EnableCancelled.clone_error(), Error::EnableCancelled));
        let cloned_driver = Error::Driver(anyhow::anyhow!(DRIVER_ERR_MSG)).clone_error();
        assert!(
            matches!(&cloned_driver, Error::Driver(msg) if msg.to_string().contains(DRIVER_ERR_MSG)),
            "unexpected clone_error result for driver error: {cloned_driver:?}"
        );
        let layered = anyhow::anyhow!(DRIVER_ERR_MSG).context(OUTER_ERR_MSG);
        let cloned_layered = Error::Driver(layered).clone_error();
        assert!(
            matches!(
                &cloned_layered,
                Error::Driver(msg)
                    if format!("{msg:#}").contains(OUTER_ERR_MSG)
                        && format!("{msg:#}").contains(DRIVER_ERR_MSG)
            ),
            "expected clone_error to preserve full context chain: {cloned_layered:?}"
        );
    }
}
