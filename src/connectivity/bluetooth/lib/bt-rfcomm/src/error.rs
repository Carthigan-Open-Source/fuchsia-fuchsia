// Copyright 2021 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

use thiserror::Error;

use crate::frame::FrameParseError;
use crate::{DLCI, Role};

/// Errors that occur during the usage of the RFCOMM library.
#[derive(Error, Debug)]
pub enum Error {
    #[error("Error parsing frame: {:?}", .0)]
    Frame(FrameParseError),
    #[error("Invalid DLCI: {:?}", .0)]
    InvalidDLCI(DLCI),
    #[error("Invalid role: {:?}", .0)]
    InvalidRole(Role),
    #[error("Server channel out of range: {0}")]
    ServerChannelOutOfRange(u8),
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
    #[error(transparent)]
    Other(#[from] anyhow::Error),
}

impl From<FrameParseError> for Error {
    fn from(src: FrameParseError) -> Self {
        Self::Frame(src)
    }
}
