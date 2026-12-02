// Copyright 2026 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

//! `#![no_std]` RFC-0120 FIDL v2 persistence wire-metadata framing primitives.
//!
//! Matches RFC-0120 (`docs/contribute/governance/rfcs/0120_standalone_use_of_fidl_wire_format.md`),
//! Fuchsia's `fidl::persistence::WireMetadata` (`src/lib/fidl/rust/fidl/src/persistence.rs`),
//! and the FIDL wire specifications in `//sdk/vx/specs/fidl/wire/`.
//!
//! Every exported `#[curry::verified]` primitive is heap-free, panic-free,
//! relocation-free, and uses `+strict-align` 8-byte accesses.
#![no_std]

pub use vx_zx::Status;

/// Size in bytes of the RFC-0120 `WireMetadata` header (`fidl_wire_format_metadata_t`).
pub const FIDL_PERSIST_HEADER_SIZE: usize = 8;

/// Canonical 64-bit little-endian RFC-0120 FIDL v2 persistence header (`WireMetadata`):
/// - byte 0: `0x00` (`disambiguator`)
/// - byte 1: `0x01` (`magic_number = kFidlWireFormatMagicNumberInitial`)
/// - byte 2: `0x02` (`at_rest_flags[0] = USE_V2_WIRE_FORMAT`)
/// - byte 3: `0x00` (`at_rest_flags[1]`)
/// - bytes 4..8: `0x00, 0x00, 0x00, 0x00` (`reserved`)
///
/// Matches `Fuchsia.Fidl.Wire.Persist.wireMetadataV2U64`.
pub const FIDL_PERSIST_HEADER_V2: u64 = 0x0000_0000_0002_0100;

/// Bitmask selecting the RFC-0120 FIDL v2 checked fields of a 64-bit little-endian
/// `WireMetadata` word:
/// - byte 0 (`disambiguator == 0x00`)
/// - byte 1 (`magic_number == 0x01`)
/// - bit 1 of byte 2 (`(at_rest_flags[0] & 0x02) != 0`; unrecognized at-rest flags ignored)
/// - bytes 4..8 (`reserved == 0`)
const FIDL_PERSIST_HEADER_V2_MASK: u64 = 0xffff_ffff_0002_ffff;

/// Write the canonical 8-byte RFC-0120 FIDL v2 persistence header
/// (`FIDL_PERSIST_HEADER_V2`, little-endian) into 8-byte-aligned `buf`.
///
/// Returns `Ok(FIDL_PERSIST_HEADER_SIZE)` on success, `Err(Status::INVALID_ARGS)`
/// if `buf` is not 8-byte aligned, or `Err(Status::BUFFER_TOO_SMALL)` if
/// `buf.len() < FIDL_PERSIST_HEADER_SIZE`. Pure leaf function (`0 B` frame).
#[curry::verified]
pub fn write_persist_header(buf: &mut [u8]) -> Result<usize, Status> {
    let ptr = buf.as_mut_ptr();
    if ((ptr as usize) & 7) != 0 {
        return Err(Status::INVALID_ARGS);
    }
    if buf.len() < FIDL_PERSIST_HEADER_SIZE {
        return Err(Status::BUFFER_TOO_SMALL);
    }
    // SAFETY: `ptr` is non-null (slice), 8-byte aligned, and `buf.len() >= 8`.
    unsafe {
        *(ptr as *mut u64) = FIDL_PERSIST_HEADER_V2.to_le();
    }
    Ok(FIDL_PERSIST_HEADER_SIZE)
}

/// Validate an 8-byte RFC-0120 FIDL v2 persistence header (`WireMetadata`) at
/// 8-byte-aligned `buf`:
/// - `buf` is 8-byte aligned and `buf.len() >= 8`
/// - byte 0 == `0x00` (`disambiguator`)
/// - byte 1 == `0x01` (`magic_number`)
/// - `(byte 2 & 0x02) != 0` (`USE_V2_WIRE_FORMAT` at-rest flag)
/// - bytes 4..8 == `0x00` (`reserved`)
///
/// Matches `Fuchsia.Fidl.Wire.Persist.validateWireMetadataV2`. Pure read-only leaf (`0 B` frame).
#[curry::verified]
pub fn validate_persist_header(buf: &[u8]) -> bool {
    let ptr = buf.as_ptr();
    if ((ptr as usize) & 7) != 0 || buf.len() < FIDL_PERSIST_HEADER_SIZE {
        return false;
    }
    // SAFETY: `ptr` is non-null (slice), 8-byte aligned, and `buf.len() >= 8`.
    let word = unsafe { u64::from_le(*(ptr as *const u64)) };
    (word & FIDL_PERSIST_HEADER_V2_MASK) == FIDL_PERSIST_HEADER_V2
}

/// Validate the 8-byte RFC-0120 persistence header at the start of `buf` and
/// return the remaining payload slice `&buf[FIDL_PERSIST_HEADER_SIZE..]`.
#[inline(always)]
pub fn strip_persist_header(buf: &[u8]) -> Option<&[u8]> {
    if !validate_persist_header(buf) {
        return None;
    }
    // SAFETY: `validate_persist_header` ensures `buf.len() >= FIDL_PERSIST_HEADER_SIZE`.
    Some(unsafe {
        core::slice::from_raw_parts(
            buf.as_ptr().add(FIDL_PERSIST_HEADER_SIZE),
            buf.len() - FIDL_PERSIST_HEADER_SIZE,
        )
    })
}
