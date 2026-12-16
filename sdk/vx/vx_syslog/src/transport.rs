// Copyright 2026 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

//! Safe `IOBuffer` transport and [`LogTransport`] sink abstraction.
//!
//! 100% `#![forbid(unsafe_code)]` with zero raw syscall declarations at Layer 4:
//! [`IobTransport`] wraps [`vx_zx::Iob`] directly and delegates mediated writes
//! to safe [`vx_zx::Iob::write`] (`zx_iob_writev`) with zero `unsafe`.
#![forbid(unsafe_code)]

use vx_zx::{Iob, Status};

/// Region index used by Archivist's `LogSink` mediated ring buffer (`0`).
pub(crate) const LOG_IOB_REGION_INDEX: u32 = 0;

/// Transport sink for complete, 8-byte-aligned FXT structured log records.
pub trait LogTransport {
    /// Emit one complete, 8-byte-aligned FXT structured log record.
    fn write_record(&mut self, record: &[u8]) -> Result<(), Status>;
}

/// Verified non-generic single-record mediated `zx_iob_writev` write into
/// Archivist's `LogSink` ring buffer (`region_index`).
#[curry::verified]
pub(crate) fn write_iob_region(iob: &Iob, region_index: u32, record: &[u8]) -> Result<(), Status> {
    if record.is_empty() {
        return Ok(());
    }
    iob.write(region_index, record)
}

/// RAII [`LogTransport`] wrapping an owned [`vx_zx::Iob`] and writing to
/// Archivist's mediated ring buffer region `0` (`zx_iob_writev`).
#[curry::stable(handle_leaf)]
#[repr(transparent)]
pub struct IobTransport {
    iob: Iob,
}

const _: () = assert!(core::mem::size_of::<IobTransport>() == 4);
const _: () = assert!(core::mem::align_of::<IobTransport>() == 4);

impl IobTransport {
    /// Wrap an owned [`vx_zx::Iob`] in a production [`IobTransport`].
    #[inline(always)]
    pub const fn from_iob(iob: Iob) -> Self {
        Self { iob }
    }

    /// Borrow the underlying [`vx_zx::Iob`].
    #[inline(always)]
    pub const fn iob(&self) -> &Iob {
        &self.iob
    }

    /// Consume the transport and return its owned [`vx_zx::Iob`].
    #[inline(always)]
    pub fn into_iob(self) -> Iob {
        self.iob
    }
}

impl LogTransport for IobTransport {
    #[inline(always)]
    fn write_record(&mut self, record: &[u8]) -> Result<(), Status> {
        write_iob_region(&self.iob, LOG_IOB_REGION_INDEX, record)
    }
}
