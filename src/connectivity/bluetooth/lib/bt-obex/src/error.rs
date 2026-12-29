// Copyright 2023 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

use anyhow::format_err;

use objects::ObexObjectError;
use thiserror::Error;

use crate::header::HeaderIdentifier;
use crate::operation::{OpCode, ResponseCode};

/// Errors that occur during the use of the OBEX library.
#[derive(Error, Debug)]
pub enum Error {
    #[error("Error parsing packet: {:?}", .0)]
    Packet(#[from] PacketError),
    #[error("Header {:?} already exists in HeaderSet", .0)]
    AlreadyExists(HeaderIdentifier),
    #[error("{:?} cannot be added with {:?}", .0, .1)]
    IncompatibleHeaders(HeaderIdentifier, HeaderIdentifier),
    #[error("Encountered an IO Error: {}", .0)]
    IOError(#[source] Box<dyn std::error::Error + Send + Sync>),
    #[error("Invalid OBEX object: {:?}", .0)]
    Object(#[from] ObexObjectError),
    #[error("Internal error during {:?}: {:?}", .operation, .msg)]
    OperationError { operation: OpCode, msg: String },
    #[error("Single Response Mode is not supported")]
    SrmNotSupported,
    #[error("Peer disconnected")]
    PeerDisconnected,
    #[error("Peer rejected {:?} request with Error: {:?}", .operation, .response)]
    PeerRejected { operation: OpCode, response: ResponseCode },
    #[error("Invalid {:?} response from peer: {:?}", .operation, .msg)]
    PeerResponse { operation: OpCode, msg: String },
    #[error("{:?} is not implemented", .operation)]
    NotImplemented { operation: OpCode },
    #[error("Packet size ({}) exceeds the negotiated maximum ({})", .size, .max)]
    PacketTooLarge { size: usize, max: usize },
    #[error("Authentication failed: {0}")]
    AuthenticationFailed(String),
    #[error(transparent)]
    Other(#[from] anyhow::Error),
}

impl Error {
    pub fn io(e: impl std::error::Error + Send + Sync + 'static) -> Self {
        Self::IOError(Box::new(e))
    }

    pub fn peer_rejected(operation: OpCode, response: ResponseCode) -> Self {
        Self::PeerRejected { operation, response }
    }

    pub fn response(operation: OpCode, msg: impl Into<String>) -> Self {
        Self::PeerResponse { operation, msg: msg.into() }
    }

    pub fn operation(operation: OpCode, msg: impl Into<String>) -> Self {
        Self::OperationError { operation, msg: msg.into() }
    }

    pub fn not_implemented(operation: OpCode) -> Self {
        Self::NotImplemented { operation }
    }

    pub fn packet_too_large(size: usize, max: usize) -> Self {
        Self::PacketTooLarge { size, max }
    }

    pub fn authentication_failed(msg: impl Into<String>) -> Self {
        Self::AuthenticationFailed(msg.into())
    }

    pub fn other(msg: impl Into<String>) -> Self {
        Self::Other(format_err!(msg.into()).into())
    }

    /// Returns a description safe to send to an OBEX peer.
    pub fn description(&self) -> &'static str {
        match self {
            Self::Packet(e) => e.description(),
            Self::AlreadyExists(_) => "Conflicting values for the same header",
            Self::IncompatibleHeaders(..) => "Incompatible request headers",
            Self::Object(_) => "Invalid OBEX object",
            Self::OperationError { .. } => "Request is invalid for the current operation",
            Self::SrmNotSupported => "Single Response Mode is not supported",
            Self::NotImplemented { .. } => "Operation is not implemented",
            Self::PacketTooLarge { .. } => "Packet exceeds the maximum size",
            Self::AuthenticationFailed(_) => "Authentication failed",
            Self::IOError(_)
            | Self::PeerDisconnected
            | Self::PeerRejected { .. }
            | Self::PeerResponse { .. }
            | Self::Other(_) => "Could not process the request",
        }
    }
}

/// Errors that occur during the encoding & decoding of OBEX packets.
#[derive(Error, Debug)]
pub enum PacketError {
    #[error("Buffer is too small")]
    BufferTooSmall,
    #[error("Invalid data length")]
    DataLength,
    #[error("Invalid data: {}", .0)]
    Data(String),
    #[error("Invalid header identifier: {}", .0)]
    Identifier(u8),
    #[error("Invalid packet OpCode: {}", .0)]
    OpCode(u8),
    #[error("Invalid header encoding")]
    HeaderEncoding,
    #[error("Invalid response code: {}", .0)]
    ResponseCode(u8),
    #[error("Field is RFA.")]
    Reserved,
    /// An error from another source
    #[error(transparent)]
    Other(#[from] anyhow::Error),
}

impl PacketError {
    pub fn external(e: impl Into<anyhow::Error>) -> Self {
        Self::Other(e.into())
    }

    pub fn data(e: impl Into<String>) -> Self {
        Self::Data(e.into())
    }

    /// Returns a description safe to send to an OBEX peer.
    pub fn description(&self) -> &'static str {
        match self {
            Self::BufferTooSmall => "Packet buffer is too small",
            Self::DataLength => "Invalid packet data length",
            Self::Data(_) => "Invalid packet data",
            Self::Identifier(_) => "Invalid header identifier",
            Self::OpCode(_) => "Invalid operation code",
            Self::HeaderEncoding => "Invalid header encoding",
            Self::ResponseCode(_) => "Invalid response code",
            Self::Reserved => "Reserved packet field",
            Self::Other(_) => "Could not process the packet",
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[fuchsia::test]
    fn protocol_error_descriptions() {
        for (error, expected) in [
            (Error::SrmNotSupported, "Single Response Mode is not supported"),
            (Error::not_implemented(OpCode::Put), "Operation is not implemented"),
            (Error::packet_too_large(300, 255), "Packet exceeds the maximum size"),
        ] {
            assert_eq!(error.description(), expected);
        }
    }

    #[fuchsia::test]
    fn packet_error_descriptions_are_forwarded_without_payloads() {
        for (packet_error, expected) in [
            (PacketError::BufferTooSmall, "Packet buffer is too small"),
            (PacketError::DataLength, "Invalid packet data length"),
            (PacketError::data("internal packet error detail"), "Invalid packet data"),
            (PacketError::Identifier(0xff), "Invalid header identifier"),
            (PacketError::OpCode(0x01), "Invalid operation code"),
            (PacketError::HeaderEncoding, "Invalid header encoding"),
            (PacketError::ResponseCode(0x10), "Invalid response code"),
            (PacketError::Reserved, "Reserved packet field"),
            (PacketError::external(format_err!("internal cause")), "Could not process the packet"),
        ] {
            assert_eq!(packet_error.description(), expected);
            assert_eq!(Error::from(packet_error).description(), expected);
        }
    }

    #[fuchsia::test]
    fn descriptions_omit_internal_error_payloads() {
        const INTERNAL: &str = "internal error detail";
        assert_eq!(
            Error::operation(OpCode::Get, INTERNAL).description(),
            "Request is invalid for the current operation",
        );
        assert_eq!(
            Error::from(ObexObjectError::invalid_data(INTERNAL)).description(),
            "Invalid OBEX object",
        );
        assert_eq!(Error::authentication_failed(INTERNAL).description(), "Authentication failed",);
        for error in [
            Error::io(std::io::Error::other(INTERNAL)),
            Error::PeerDisconnected,
            Error::peer_rejected(OpCode::Get, ResponseCode::Forbidden),
            Error::response(OpCode::Get, INTERNAL),
            Error::other(INTERNAL),
        ] {
            assert_eq!(error.description(), "Could not process the request");
        }
    }
}
