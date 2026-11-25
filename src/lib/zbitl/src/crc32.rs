// Copyright 2026 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

//! CRC32 (as used by [`zbi::Flags::CRC32`]), bound to
//! `//zircon/third_party/ulib/cksum`, which is available in every environment
//! the crate targets.

use zerocopy::IntoBytes;

use crate::sanitize_item_header;

/// Continues the running CRC32 `crc` over `bytes`. Start from `0`.
fn crc32(crc: u32, bytes: &[u8]) -> u32 {
    // SAFETY: `bytes` is valid for reads of `bytes.len()` bytes for the
    // duration of the call.
    unsafe { ffi::crc32(crc, bytes.as_ptr(), bytes.len()) }
}

/// An incremental computation of an item's CRC32, which covers its header as
/// written (i.e., sanitized), with the `crc32` field zeroed, followed by its
/// payload.
#[derive(Clone, Copy, Debug)]
pub struct ItemCrc32(u32);

impl ItemCrc32 {
    /// Begins the computation with the item header.
    pub fn new(header: &zbi::Header) -> Self {
        let header = zbi::Header { crc32: 0, ..sanitize_item_header(*header) };
        Self(crc32(0, header.as_bytes()))
    }

    /// Continues the computation over the next `bytes` of payload.
    pub fn update(&mut self, bytes: &[u8]) {
        self.0 = crc32(self.0, bytes);
    }

    /// Returns the CRC32.
    pub const fn finish(self) -> u32 {
        self.0
    }
}

mod ffi {
    // See <lib/cksum.h>.
    unsafe extern "C" {
        pub(super) fn crc32(crc: u32, buf: *const u8, len: usize) -> u32;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn check_value() {
        // The standard CRC32 check value.
        assert_eq!(crc32(0, b"123456789"), 0xcbf4_3926);
    }

    #[test]
    fn incremental() {
        assert_eq!(crc32(crc32(0, b"1234"), b"56789"), crc32(0, b"123456789"));
    }
}
