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
