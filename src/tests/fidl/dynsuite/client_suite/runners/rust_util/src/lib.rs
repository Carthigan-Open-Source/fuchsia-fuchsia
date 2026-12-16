// Copyright 2022 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

use fidl_fidl_clientsuite::{
    AjarTargetEventReport, ByteAndHandleCountResultClassification, ClosedTargetEventReport,
    CountResultClassification, EmptyResultClassification, EmptyResultWithErrorClassification,
    FidlErrorKind, NonEmptyResultClassification, NonEmptyResultWithErrorClassification,
    OpenTargetEventReport, RightsResultClassification, TableResultClassification,
    UnionResultClassification,
};

/// Result of classifying a [`fidl::Error`] as either a [`FidlErrorKind`] or an
/// explicit non-`PEER_CLOSED` epitaph status code.
#[derive(Debug, Copy, Clone, Eq, PartialEq)]
pub enum ErrorOrEpitaph {
    FidlError(FidlErrorKind),
    Epitaph(i32),
}

/// Classify a [`fidl::Error`] as either a [`FidlErrorKind`] or an explicit
/// epitaph status code (for epitaphs other than `ZX_ERR_PEER_CLOSED`).
pub fn classify_error_or_epitaph(error: fidl::Error) -> ErrorOrEpitaph {
    match error {
        fidl::Error::InvalidBoolean
        | fidl::Error::InvalidHeader
        | fidl::Error::IncompatibleMagicNumber(_)
        | fidl::Error::UnsupportedWireFormatVersion
        | fidl::Error::InvalidResponseOrdinal { .. }
        | fidl::Error::Invalid
        | fidl::Error::OutOfRange { .. }
        | fidl::Error::OutOfHandles
        | fidl::Error::ExtraBytes
        | fidl::Error::ExtraHandles
        | fidl::Error::NonZeroPadding { .. }
        | fidl::Error::MaxRecursionDepth
        | fidl::Error::NotNullable
        | fidl::Error::UnexpectedNullRef
        | fidl::Error::Utf8Error
        | fidl::Error::InvalidBitsValue
        | fidl::Error::InvalidEnumValue
        | fidl::Error::UnknownUnionTag
        | fidl::Error::InvalidPresenceIndicator
        | fidl::Error::InvalidInlineBitInEnvelope
        | fidl::Error::InvalidInlineMarkerInEnvelope
        | fidl::Error::InvalidNumBytesInEnvelope
        | fidl::Error::InvalidNumHandlesInEnvelope
        | fidl::Error::InvalidHostHandle
        | fidl::Error::IncorrectHandleSubtype { .. }
        | fidl::Error::MissingExpectedHandleRights { .. } => {
            ErrorOrEpitaph::FidlError(FidlErrorKind::DecodingError)
        }

        fidl::Error::UnknownOrdinal { .. }
        | fidl::Error::InvalidResponseTxid { .. }
        | fidl::Error::UnexpectedSyncResponse => {
            ErrorOrEpitaph::FidlError(FidlErrorKind::UnexpectedMessage)
        }

        fidl::Error::UnsupportedMethod { .. } => {
            ErrorOrEpitaph::FidlError(FidlErrorKind::UnknownMethod)
        }

        fidl::Error::ClientChannelClosed { epitaph, .. } => match epitaph {
            fidl::Epitaph::PeerClosed => {
                ErrorOrEpitaph::FidlError(FidlErrorKind::ChannelPeerClosed)
            }
            fidl::Epitaph::Explicit(Err(status)) if status == fidl::Status::PEER_CLOSED => {
                ErrorOrEpitaph::FidlError(FidlErrorKind::ChannelPeerClosed)
            }
            fidl::Epitaph::Explicit(res) => {
                ErrorOrEpitaph::Epitaph(fidl::Status::result_into_raw(res))
            }
        },

        _ => ErrorOrEpitaph::FidlError(FidlErrorKind::OtherError),
    }
}

/// Classify a [`fidl::Error`] as a [`FidlErrorKind`] that can be returned in a
/// dynsuite client test.
pub fn classify_error(error: fidl::Error) -> FidlErrorKind {
    match classify_error_or_epitaph(error) {
        ErrorOrEpitaph::FidlError(kind) => kind,
        ErrorOrEpitaph::Epitaph(_) => FidlErrorKind::ChannelPeerClosed,
    }
}

/// Converts an [`ErrorOrEpitaph`] into a FIDL result classification or event report union.
pub trait FromErrorOrEpitaph {
    fn from_error_or_epitaph(err: ErrorOrEpitaph) -> Self;
}

macro_rules! impl_from_error_or_epitaph {
    ($($ty:ty),* $(,)?) => {
        $(
            impl FromErrorOrEpitaph for $ty {
                fn from_error_or_epitaph(err: ErrorOrEpitaph) -> Self {
                    match err {
                        ErrorOrEpitaph::FidlError(kind) => Self::FidlError(kind),
                        ErrorOrEpitaph::Epitaph(status) => Self::Epitaph(status),
                    }
                }
            }
        )*
    };
}

impl_from_error_or_epitaph!(
    EmptyResultClassification,
    EmptyResultWithErrorClassification,
    NonEmptyResultClassification,
    NonEmptyResultWithErrorClassification,
    TableResultClassification,
    UnionResultClassification,
    RightsResultClassification,
    CountResultClassification,
    ByteAndHandleCountResultClassification,
    ClosedTargetEventReport,
    AjarTargetEventReport,
    OpenTargetEventReport,
);

/// Classify a [`fidl::Error`] directly into any FIDL result classification or
/// event report union that supports both `FidlError` and `Epitaph`.
pub fn classify_error_as<T: FromErrorOrEpitaph>(error: fidl::Error) -> T {
    T::from_error_or_epitaph(classify_error_or_epitaph(error))
}

/// Returns the FIDL method name for a request/event enum value.
// TODO(https://fxbug.dev/42078541): Provide this in FIDL bindings.
pub fn method_name(request_or_event: &impl std::fmt::Debug) -> String {
    let mut string = format!("{:?}", request_or_event);
    let len = string.find('{').unwrap_or(string.len());
    let len = string[..len].trim_end().len();
    string.truncate(len);
    assert!(
        string.chars().all(|c| c.is_ascii_alphanumeric() || c == '_'),
        "failed to parse the method name from {:?}",
        request_or_event
    );
    string
}
