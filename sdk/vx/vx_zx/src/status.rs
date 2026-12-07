// Copyright 2026 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

//! Zircon error status wrapper mirroring upstream `sdk/vx/zx-status`.
//!
//! [`Status`] wraps `NonZero<ZxStatus>` so `Result<(), Status>` has the exact
//! 4-byte niche ABI of raw `zx_status_t` (`Ok(()) == ZX_OK == 0`,
//! `Err(s) == s.into_raw()`), making [`Status::ok`] and
//! [`Status::result_into_raw`] compile to zero-overhead NOPs.

use core::num::NonZero;
use vx_sys::{
    ZX_ERR_ACCESS_DENIED, ZX_ERR_ADDRESS_IN_USE, ZX_ERR_ADDRESS_UNREACHABLE, ZX_ERR_ALREADY_BOUND,
    ZX_ERR_ALREADY_EXISTS, ZX_ERR_ASYNC, ZX_ERR_BAD_HANDLE, ZX_ERR_BAD_PATH, ZX_ERR_BAD_STATE,
    ZX_ERR_BAD_SYSCALL, ZX_ERR_BUFFER_TOO_SMALL, ZX_ERR_CANCELED, ZX_ERR_CONNECTION_ABORTED,
    ZX_ERR_CONNECTION_REFUSED, ZX_ERR_CONNECTION_RESET, ZX_ERR_FILE_BIG, ZX_ERR_INTERNAL,
    ZX_ERR_INTERNAL_INTR_KILLED, ZX_ERR_INTERNAL_INTR_RETRY, ZX_ERR_INVALID_ARGS, ZX_ERR_IO,
    ZX_ERR_IO_DATA_INTEGRITY, ZX_ERR_IO_DATA_LOSS, ZX_ERR_IO_INVALID, ZX_ERR_IO_MISSED_DEADLINE,
    ZX_ERR_IO_NOT_PRESENT, ZX_ERR_IO_OVERRUN, ZX_ERR_IO_REFUSED, ZX_ERR_NEXT, ZX_ERR_NO_MEMORY,
    ZX_ERR_NO_RESOURCES, ZX_ERR_NO_SPACE, ZX_ERR_NOT_CONNECTED, ZX_ERR_NOT_DIR, ZX_ERR_NOT_EMPTY,
    ZX_ERR_NOT_FILE, ZX_ERR_NOT_FOUND, ZX_ERR_NOT_SUPPORTED, ZX_ERR_OUT_OF_RANGE,
    ZX_ERR_PEER_CLOSED, ZX_ERR_PROTOCOL_NOT_SUPPORTED, ZX_ERR_SHOULD_WAIT, ZX_ERR_STOP,
    ZX_ERR_TIMED_OUT, ZX_ERR_UNAVAILABLE, ZX_ERR_WRONG_TYPE, ZX_OK, ZxStatus,
};

/// Non-zero Zircon error status (`zx_status_t != ZX_OK`), mirroring `zx::Status`.
///
/// Use `Result<(), Status>` (or `Result<T, Status>`) to represent fallible
/// Zircon operations; `Result<(), Status>` is layout-identical to `ZxStatus`.
#[curry::stable]
#[derive(Copy, Clone, Ord, PartialOrd, Eq, PartialEq, Hash)]
#[repr(transparent)]
pub struct Status(NonZero<ZxStatus>);

const _: () = assert!(ZX_OK == 0);
const _: () = assert!(core::mem::size_of::<Status>() == 4);
const _: () = assert!(core::mem::align_of::<Status>() == 4);
const _: () = assert!(core::mem::size_of::<Result<(), Status>>() == 4);
const _: () = assert!(core::mem::align_of::<Result<(), Status>>() == 4);
const _: () = assert!(
    // SAFETY: `Result<(), Status>` and `ZxStatus` are both 4-byte integers with matching niche layout.
    unsafe { core::mem::transmute::<Result<(), Status>, ZxStatus>(Ok(())) } == ZX_OK
);
const _: () = assert!(
    // SAFETY: `Result<(), Status>` and `ZxStatus` are both 4-byte integers with matching niche layout.
    unsafe { core::mem::transmute::<Result<(), Status>, ZxStatus>(Err(Status::INTERNAL)) }
        == ZX_ERR_INTERNAL
);

macro_rules! status_consts {
    ($($name:ident = $raw:ident;)*) => {
        impl Status {
            $(
                pub const $name: Self = {
                    assert!($raw != 0);
                    // SAFETY: Verified `$raw != 0` immediately above.
                    Self(unsafe { NonZero::new_unchecked($raw) })
                };
            )*
        }
    };
}

status_consts! {
    INTERNAL = ZX_ERR_INTERNAL;
    NOT_SUPPORTED = ZX_ERR_NOT_SUPPORTED;
    NO_RESOURCES = ZX_ERR_NO_RESOURCES;
    NO_MEMORY = ZX_ERR_NO_MEMORY;
    INTERNAL_INTR_RETRY = ZX_ERR_INTERNAL_INTR_RETRY;
    INVALID_ARGS = ZX_ERR_INVALID_ARGS;
    BAD_HANDLE = ZX_ERR_BAD_HANDLE;
    WRONG_TYPE = ZX_ERR_WRONG_TYPE;
    BAD_SYSCALL = ZX_ERR_BAD_SYSCALL;
    OUT_OF_RANGE = ZX_ERR_OUT_OF_RANGE;
    BUFFER_TOO_SMALL = ZX_ERR_BUFFER_TOO_SMALL;
    BAD_STATE = ZX_ERR_BAD_STATE;
    TIMED_OUT = ZX_ERR_TIMED_OUT;
    SHOULD_WAIT = ZX_ERR_SHOULD_WAIT;
    CANCELED = ZX_ERR_CANCELED;
    PEER_CLOSED = ZX_ERR_PEER_CLOSED;
    NOT_FOUND = ZX_ERR_NOT_FOUND;
    ALREADY_EXISTS = ZX_ERR_ALREADY_EXISTS;
    ALREADY_BOUND = ZX_ERR_ALREADY_BOUND;
    UNAVAILABLE = ZX_ERR_UNAVAILABLE;
    ACCESS_DENIED = ZX_ERR_ACCESS_DENIED;
    IO = ZX_ERR_IO;
    IO_REFUSED = ZX_ERR_IO_REFUSED;
    IO_DATA_INTEGRITY = ZX_ERR_IO_DATA_INTEGRITY;
    IO_DATA_LOSS = ZX_ERR_IO_DATA_LOSS;
    IO_NOT_PRESENT = ZX_ERR_IO_NOT_PRESENT;
    IO_OVERRUN = ZX_ERR_IO_OVERRUN;
    IO_MISSED_DEADLINE = ZX_ERR_IO_MISSED_DEADLINE;
    IO_INVALID = ZX_ERR_IO_INVALID;
    BAD_PATH = ZX_ERR_BAD_PATH;
    NOT_DIR = ZX_ERR_NOT_DIR;
    NOT_FILE = ZX_ERR_NOT_FILE;
    FILE_BIG = ZX_ERR_FILE_BIG;
    NO_SPACE = ZX_ERR_NO_SPACE;
    NOT_EMPTY = ZX_ERR_NOT_EMPTY;
    STOP = ZX_ERR_STOP;
    NEXT = ZX_ERR_NEXT;
    ASYNC = ZX_ERR_ASYNC;
    PROTOCOL_NOT_SUPPORTED = ZX_ERR_PROTOCOL_NOT_SUPPORTED;
    ADDRESS_UNREACHABLE = ZX_ERR_ADDRESS_UNREACHABLE;
    ADDRESS_IN_USE = ZX_ERR_ADDRESS_IN_USE;
    NOT_CONNECTED = ZX_ERR_NOT_CONNECTED;
    CONNECTION_REFUSED = ZX_ERR_CONNECTION_REFUSED;
    CONNECTION_RESET = ZX_ERR_CONNECTION_RESET;
    CONNECTION_ABORTED = ZX_ERR_CONNECTION_ABORTED;
    INTERNAL_INTR_KILLED = ZX_ERR_INTERNAL_INTR_KILLED;
}

impl Status {
    /// Convert a raw Zircon status code into `Result<(), Status>`.
    ///
    /// Compiles to a zero-instruction NOP (`ret` in isolation) via `NonZero`
    /// niche optimization.
    #[inline(always)]
    pub const fn ok(raw: ZxStatus) -> Result<(), Self> {
        match NonZero::new(raw) {
            None => Ok(()),
            Some(nz) => Err(Self(nz)),
        }
    }

    /// Convert `Result<(), Status>` back into a raw `ZxStatus`
    /// (`Ok(()) => ZX_OK`, `Err(s) => s.into_raw()`).
    ///
    /// Compiles to a zero-instruction NOP (`ret` in isolation) via `NonZero`
    /// niche optimization.
    #[inline(always)]
    pub const fn result_into_raw(res: Result<(), Self>) -> ZxStatus {
        match res {
            Ok(()) => ZX_OK,
            Err(s) => s.0.get(),
        }
    }

    /// Convert a raw `ZxStatus` into `Some(Status)` if non-zero, or `None` for `ZX_OK`.
    #[inline(always)]
    pub const fn try_from_raw(raw: ZxStatus) -> Option<Self> {
        match NonZero::new(raw) {
            Some(nz) => Some(Self(nz)),
            None => None,
        }
    }

    /// Convert a raw error `ZxStatus` into [`Status`], mapping `0` (`ZX_OK`)
    /// to [`Status::INTERNAL`].
    #[inline(always)]
    pub const fn err_from_raw(raw: ZxStatus) -> Self {
        match NonZero::new(raw) {
            Some(nz) => Self(nz),
            None => Self::INTERNAL,
        }
    }

    /// Return the underlying non-zero `zx_status_t` error code.
    #[inline(always)]
    pub const fn into_raw(self) -> ZxStatus {
        self.0.get()
    }
}

impl From<Status> for ZxStatus {
    #[inline(always)]
    fn from(status: Status) -> ZxStatus {
        status.into_raw()
    }
}

/// Convenience helper converting a raw `ZxStatus` into `Result<(), Status>`.
#[inline(always)]
pub const fn ok(raw: ZxStatus) -> Result<(), Status> {
    Status::ok(raw)
}
