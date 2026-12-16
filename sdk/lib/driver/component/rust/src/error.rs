// Copyright 2026 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

use zx::Status;

/// Error type returned by drivers on startup, suspend, and resume.
///
/// Driver authors should not usually need to construct or convert errors to this type
/// manually. Instead, they can use the `?` operator to automatically propagate and convert
/// higher-level error types (like [`zx::Status`], [`anyhow::Error`], [`fidl::Error`], and
/// [`fidl_next::Error`]) into `DriverError`.
#[derive(Debug)]
pub enum DriverError {
    /// A zx status error.
    Status(Status),
    /// Any other error. Logged and converted to [`Status::INTERNAL`] by
    /// [`Self::log_to_status`].
    Other(Box<dyn std::error::Error + Send + Sync>),
}

impl DriverError {
    /// Logs the error if it is [`DriverError::Other`] and returns the corresponding [`Status`]
    /// ([`Status::INTERNAL`] for [`DriverError::Other`]).
    pub fn log_to_status(self) -> Status {
        match self {
            DriverError::Status(status) => status,
            DriverError::Other(err) => {
                log::error!("Driver failed with internal error: {err:?}");
                Status::INTERNAL
            }
        }
    }
}

impl From<Status> for DriverError {
    fn from(status: Status) -> Self {
        DriverError::Status(status)
    }
}

impl From<anyhow::Error> for DriverError {
    fn from(err: anyhow::Error) -> Self {
        if let Some(status) = err.root_cause().downcast_ref::<Status>() {
            DriverError::Status(*status)
        } else {
            DriverError::Other(err.into())
        }
    }
}

impl From<fidl::Error> for DriverError {
    fn from(err: fidl::Error) -> Self {
        DriverError::Other(Box::new(err))
    }
}

impl std::fmt::Display for DriverError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            DriverError::Status(status) => write!(f, "Status: {status}"),
            DriverError::Other(err) => write!(f, "{err}"),
        }
    }
}

impl std::error::Error for DriverError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            DriverError::Status(status) => Some(status),
            DriverError::Other(err) => err.source(),
        }
    }
}

impl From<fidl_next::Error<Status>> for DriverError {
    fn from(err: fidl_next::Error<Status>) -> Self {
        match err {
            fidl_next::Error::Protocol(fidl_next::ProtocolError::TransportError(status)) => {
                DriverError::Status(status)
            }
            fidl_next::Error::Protocol(fidl_next::ProtocolError::PeerClosed) => {
                DriverError::Status(Status::PEER_CLOSED)
            }
            err => DriverError::Other(Box::new(err)),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::error::Error as _;

    #[test]
    fn from_status_and_traits() {
        let err = DriverError::from(Status::NO_RESOURCES);
        assert!(matches!(err, DriverError::Status(Status::NO_RESOURCES)));
        assert_eq!(err.to_string(), format!("Status: {}", Status::NO_RESOURCES));
        assert_eq!(
            err.source().and_then(|s| s.downcast_ref::<Status>()),
            Some(&Status::NO_RESOURCES)
        );
        assert_eq!(err.log_to_status(), Status::NO_RESOURCES);
    }

    #[test]
    fn from_anyhow_status_root_cause() {
        let err = DriverError::from(anyhow::Error::from(Status::NOT_FOUND).context("outer"));
        assert!(matches!(err, DriverError::Status(Status::NOT_FOUND)));
        assert_eq!(err.log_to_status(), Status::NOT_FOUND);
    }

    #[test]
    fn from_anyhow_non_status_preserves_error_and_maps_to_internal() {
        let err = DriverError::from(anyhow::anyhow!("unexpected failure"));
        assert!(matches!(err, DriverError::Other(_)));
        assert_eq!(err.to_string(), "unexpected failure");
        assert!(err.source().is_none());
        assert_eq!(err.log_to_status(), Status::INTERNAL);
    }

    #[test]
    fn from_anyhow_chained_context_preserves_error_chain() {
        let err = DriverError::from(anyhow::anyhow!("inner").context("outer"));
        assert!(matches!(err, DriverError::Other(_)));
        assert_eq!(err.to_string(), "outer");
        let debug = format!("{err:?}");
        assert!(debug.contains("outer"), "debug output missing outer context: {debug}");
        assert!(debug.contains("inner"), "debug output missing inner cause: {debug}");
        let source = err.source().expect("chained anyhow error should expose inner source");
        assert!(source.to_string().contains("inner"), "unexpected source: {source}");
        assert_eq!(err.log_to_status(), Status::INTERNAL);
    }

    #[test]
    fn from_fidl_error_preserves_error_and_maps_to_internal() {
        let err = DriverError::from(fidl::Error::InvalidHeader);
        assert!(matches!(err, DriverError::Other(_)));
        assert_eq!(err.to_string(), fidl::Error::InvalidHeader.to_string());
        assert!(err.source().is_none());
        assert_eq!(err.log_to_status(), Status::INTERNAL);
    }

    #[test]
    fn from_fidl_next_error_conversions() {
        let transport_err = DriverError::from(fidl_next::Error::Protocol(
            fidl_next::ProtocolError::TransportError(Status::ACCESS_DENIED),
        ));
        assert!(matches!(transport_err, DriverError::Status(Status::ACCESS_DENIED)));
        assert_eq!(transport_err.log_to_status(), Status::ACCESS_DENIED);

        let peer_closed =
            DriverError::from(fidl_next::Error::Protocol(fidl_next::ProtocolError::PeerClosed));
        assert!(matches!(peer_closed, DriverError::Status(Status::PEER_CLOSED)));
        assert_eq!(peer_closed.log_to_status(), Status::PEER_CLOSED);

        let raw_other =
            fidl_next::Error::<Status>::Protocol(fidl_next::ProtocolError::UnknownOrdinal(42));
        let expected_display = raw_other.to_string();
        let expected_source = raw_other.source().expect("protocol error source").to_string();
        let other = DriverError::from(raw_other);
        assert!(matches!(other, DriverError::Other(_)));
        assert_eq!(other.to_string(), expected_display);
        assert_eq!(other.source().map(ToString::to_string), Some(expected_source));
        assert_eq!(other.log_to_status(), Status::INTERNAL);
    }
}
