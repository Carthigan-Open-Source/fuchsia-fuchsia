// Copyright 2020 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

use bt_rfcomm::{DLCI, RfcommError};
use thiserror::Error;

/// Errors that occur during the usage of the RFCOMM component.
#[derive(Error, Debug)]
pub enum Error {
    #[error("DLCI {:?} is not established", .0)]
    ChannelNotEstablished(DLCI),
    #[error("DLCI {:?} is already established", .0)]
    ChannelAlreadyEstablished(DLCI),
    #[error("DLCI {:?} parameters not negotiated", .0)]
    ChannelParametersNotNegotiated(DLCI),
    #[error("Multiplexer has already started")]
    MultiplexerAlreadyStarted,
    #[error("Multiplexer has not started")]
    MultiplexerNotStarted,
    #[error("No active RFCOMM session")]
    NoActiveSession,
    #[error("RFCOMM channel request canceled")]
    Canceled,
    #[error("RFCOMM channel request failed")]
    Failed,
    #[error("Rfcomm library error: {:?}", .0)]
    Rfcomm(RfcommError),
    #[error(transparent)]
    Other(#[from] anyhow::Error),
}

impl From<RfcommError> for Error {
    fn from(src: RfcommError) -> Self {
        Self::Rfcomm(src)
    }
}

/// Security requirements for an RFCOMM session or server channel.
// TODO(https://fxbug.dev/593081565): Move to `bt-common` when the API is ready.
#[derive(Copy, Clone, Debug, Default, PartialEq, Eq)]
pub struct SecurityRequirements {
    /// Authentication (MITM protection) is required.
    pub authentication_required: bool,
    /// Secure Connections is required.
    pub secure_connections_required: bool,
}

impl SecurityRequirements {
    /// Returns true if `self` satisfies all requirements specified by `required`.
    pub fn satisfies(&self, required: &SecurityRequirements) -> bool {
        (!required.authentication_required || self.authentication_required)
            && (!required.secure_connections_required || self.secure_connections_required)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn security_requirements_satisfies() {
        let none = SecurityRequirements::default();
        let auth = SecurityRequirements {
            authentication_required: true,
            secure_connections_required: false,
        };
        let sc = SecurityRequirements {
            authentication_required: false,
            secure_connections_required: true,
        };
        let both = SecurityRequirements {
            authentication_required: true,
            secure_connections_required: true,
        };

        assert!(none.satisfies(&none));
        assert!(!none.satisfies(&auth));
        assert!(!none.satisfies(&sc));
        assert!(!none.satisfies(&both));

        assert!(auth.satisfies(&none));
        assert!(auth.satisfies(&auth));
        assert!(!auth.satisfies(&sc));
        assert!(!auth.satisfies(&both));

        assert!(sc.satisfies(&none));
        assert!(!sc.satisfies(&auth));
        assert!(sc.satisfies(&sc));
        assert!(!sc.satisfies(&both));

        assert!(both.satisfies(&none));
        assert!(both.satisfies(&auth));
        assert!(both.satisfies(&sc));
        assert!(both.satisfies(&both));
    }
}
