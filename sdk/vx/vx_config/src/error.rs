// Copyright 2026 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

//! Compact, register-friendly error type for `//sdk/vx/vx_config`.
#![forbid(unsafe_code)]

use core::mem::{align_of, size_of};

use vx_zx::Status;

/// Structured configuration loading, framing, checksum, and RFC-0120 decode
/// error codes (`1` byte, zero `SRET(x8)`).
#[repr(u8)]
#[derive(Copy, Clone, Eq, PartialEq, Hash)]
pub enum ConfigError {
    /// `PA_VMO_COMPONENT_CONFIG` startup handle was absent or already taken.
    MissingHandle = 1,
    /// Querying `ZX_PROP_VMO_CONTENT_SIZE` on the config VMO failed.
    VmoSizeFailed = 2,
    /// Reading bytes from the config VMO via `zx_vmo_read` failed.
    VmoReadFailed = 3,
    /// Config VMO or raw slice has fewer bytes than required for the checksum
    /// prefix and 8-byte RFC-0120 persistence header.
    TooShort = 4,
    /// Observed schema checksum does not match the component's expected checksum.
    ChecksumMismatch = 5,
    /// Caller's aligned output buffer is too small for the persisted payload.
    BufferTooSmall = 6,
    /// Caller's output buffer is not 8-byte aligned (`+strict-align` RFC-0120).
    UnalignedBuffer = 7,
    /// Persisted FIDL payload failed RFC-0120 v2 `WireMetadata` validation.
    InvalidPersistHeader = 8,
    /// Caller-supplied typed FIDL struct decoder rejected the payload body.
    DecodeFailed = 9,
}

const _: () = assert!(size_of::<ConfigError>() == 1);
const _: () = assert!(align_of::<ConfigError>() == 1);
const _: () = assert!(size_of::<Result<usize, ConfigError>>() <= 16);

impl ConfigError {
    /// Map [`ConfigError`] to the closest canonical Zircon [`Status`].
    #[curry::verified]
    pub fn into_status(self) -> Status {
        match self {
            Self::MissingHandle => Status::NOT_FOUND,
            Self::VmoSizeFailed | Self::VmoReadFailed => Status::IO,
            Self::TooShort | Self::ChecksumMismatch | Self::InvalidPersistHeader => {
                Status::INVALID_ARGS
            }
            Self::BufferTooSmall => Status::BUFFER_TOO_SMALL,
            Self::UnalignedBuffer => Status::INVALID_ARGS,
            Self::DecodeFailed => Status::INVALID_ARGS,
        }
    }
}

impl From<ConfigError> for Status {
    #[inline(always)]
    fn from(err: ConfigError) -> Self {
        err.into_status()
    }
}
