// Copyright 2026 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

//! Compact, register-friendly error type for `//sdk/vx/vx_config`.
#![forbid(unsafe_code)]

use core::mem::{align_of, size_of};

use vx_zx::{Status, Vmo};

/// Structured configuration loading, framing, checksum, and RFC-0120 decode
/// error codes (`1` byte, zero `SRET(x8)`).
///
/// # Layout & Niche Stability (`docs/sdk_binary_fragility.md` §1.2)
///
/// Discriminants are pinned to `#[repr(u8)]` values starting at `1` (`1..=9`),
/// permanently reserving `0` as the sentinel/niche below `1..=N` so appending
/// future error variants (`>= 10`) never shifts `0` in `Option<ConfigError>` or
/// `Result<(), ConfigError>`. Callers that require a completely niche-free ABI
/// representation across crate boundaries can project via the non-inlined
/// `#[curry::verified]` [`ConfigError::as_u8`], [`ConfigError::from_u8`], or
/// [`ConfigError::into_status`] methods.
#[curry::stable]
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
const _: () = assert!(size_of::<Option<ConfigError>>() == 1);
const _: () = assert!(size_of::<Result<(), ConfigError>>() == 1);
const _: () = assert!(size_of::<Result<u32, ConfigError>>() == 8);
const _: () = assert!(size_of::<Result<Vmo, ConfigError>>() == 8);
const _: () = assert!(size_of::<Result<usize, ConfigError>>() <= 16);

impl ConfigError {
    /// Return the stable `#[repr(u8)]` error code (`1..=9`).
    #[curry::verified]
    pub const fn as_u8(self) -> u8 {
        self as u8
    }

    /// Decode a raw `u8` error code (`1..=9`) into [`ConfigError`], returning
    /// `None` for `0` or unknown values.
    #[curry::verified]
    pub const fn from_u8(raw: u8) -> Option<Self> {
        match raw {
            1 => Some(Self::MissingHandle),
            2 => Some(Self::VmoSizeFailed),
            3 => Some(Self::VmoReadFailed),
            4 => Some(Self::TooShort),
            5 => Some(Self::ChecksumMismatch),
            6 => Some(Self::BufferTooSmall),
            7 => Some(Self::UnalignedBuffer),
            8 => Some(Self::InvalidPersistHeader),
            9 => Some(Self::DecodeFailed),
            _ => None,
        }
    }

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
