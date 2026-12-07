// Copyright 2026 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

//! Layer-4 `#![no_std]` Fuchsia Structured Configuration SDK crate
//! (`//sdk/vx/vx_config`).
//!
//! 100% `#![forbid(unsafe_code)]`, zero heap allocation, matching upstream
//! Fuchsia's `fuchsia_component_config` (`tools/lib/config_client/src/rust.rs`
//! and `src/lib/fuchsia-component/config/src/lib.rs`):
//! 1. Takes `HandleType::ComponentConfigVmo` (`PA_VMO_COMPONENT_CONFIG`) from
//!    `vx_runtime` as an owned RAII [`Vmo`].
//! 2. Reads `ZX_PROP_VMO_CONTENT_SIZE`, validates the leading
//!    `[checksum_len: u16 LE][checksum: [u8; checksum_len]]` ABI checksum
//!    prefix, and reads the trailing RFC-0120 persisted FIDL payload **directly
//!    into an 8-byte-aligned buffer** (`+strict-align`, zero redundant copy).
//! 3. Validates the 8-byte RFC-0120 `WireMetadata` header via
//!    `vx_fidl_persist::validate_persist_header` and passes the 8-byte-aligned
//!    FIDL v2 struct body to a typed `fidlgen_curry` decoder.
#![no_std]
#![forbid(unsafe_code)]

mod error;

use vx_core::slice::read_u16_le;
use vx_fidl_persist::{
    FIDL_PERSIST_HEADER_SIZE, strip_persist_header, validate_persist_header, write_persist_header,
};
use vx_runtime::{HandleInfo, take_startup_handle};
use vx_zx::{Handle, Vmo};

pub use error::ConfigError;

/// Byte length of the leading little-endian `u16` checksum length field (`2`).
pub(crate) const CHECKSUM_LEN_FIELD_BYTES: usize = 2;

/// Canonical SHA-256 structured config schema checksum length (`32` bytes).
pub const SHA256_CHECKSUM_LEN: usize = 32;

/// Maximum supported schema checksum byte length (`64` bytes, bounded stack).
pub(crate) const MAX_CHECKSUM_LEN: usize = 64;

/// 8-byte-aligned stack scratch buffer for [`write_persist_header`].
#[repr(C, align(8))]
struct AlignedPersistHdr([u8; FIDL_PERSIST_HEADER_SIZE]);

const _: () = assert!(core::mem::size_of::<AlignedPersistHdr>() == FIDL_PERSIST_HEADER_SIZE);
const _: () = assert!(core::mem::align_of::<AlignedPersistHdr>() == 8);

/// Take ownership of the component's `PA_VMO_COMPONENT_CONFIG` startup [`Vmo`]
/// from the active runtime context (one-shot move semantics).
#[curry::verified]
pub fn take_config_vmo() -> Result<Vmo, ConfigError> {
    let Some(raw) = take_startup_handle(HandleInfo::COMPONENT_CONFIG) else {
        return Err(ConfigError::MissingHandle);
    };
    let Ok(handle) = Handle::try_from(raw) else {
        return Err(ConfigError::MissingHandle);
    };
    Ok(Vmo::from(handle))
}

/// Verified core: validate `[checksum_len: u16 LE][checksum]` in `raw` against
/// `expected_checksum`, returning the byte offset of the trailing persisted
/// payload (`2 + expected_checksum.len()`).
#[curry::verified]
pub(crate) fn strip_checksum_offset(
    raw: &[u8],
    expected_checksum: &[u8],
) -> Result<u32, ConfigError> {
    let Some(clen_u16) = read_u16_le(raw, 0) else {
        return Err(ConfigError::TooShort);
    };
    let clen = clen_u16 as usize;
    let Some(payload_off) = CHECKSUM_LEN_FIELD_BYTES.checked_add(clen) else {
        return Err(ConfigError::TooShort);
    };
    let Some(observed) = raw.get(CHECKSUM_LEN_FIELD_BYTES..payload_off) else {
        return Err(ConfigError::TooShort);
    };
    if observed != expected_checksum {
        return Err(ConfigError::ChecksumMismatch);
    }
    u32::try_from(payload_off).map_err(|_| ConfigError::TooShort)
}

/// Validate the leading `[checksum_len: u16 LE][checksum]` prefix in `raw`
/// against `expected_checksum`, returning the trailing unaligned RFC-0120
/// persisted byte slice.
#[inline(always)]
#[allow(dead_code)]
pub(crate) fn strip_checksum_prefix<'a>(
    raw: &'a [u8],
    expected_checksum: &[u8],
) -> Result<&'a [u8], ConfigError> {
    let off = strip_checksum_offset(raw, expected_checksum)? as usize;
    raw.get(off..).ok_or(ConfigError::TooShort)
}

/// Verified core of [`load_persisted_from_bytes`]: validates the leading
/// `[checksum_len: u16 LE][checksum]` prefix in `raw` against
/// `expected_checksum` via [`strip_checksum_offset`], copies the trailing
/// RFC-0120 persisted payload into 8-byte-aligned `aligned_out`, validates the
/// RFC-0120 header, and writes the byte length into `out_len`.
#[curry::verified]
pub(crate) fn load_persisted_from_bytes_into(
    raw: &[u8],
    expected_checksum: &[u8],
    aligned_out: &mut [u8],
    out_len: &mut usize,
) -> Result<(), ConfigError> {
    if ((aligned_out.as_ptr() as usize) & 7) != 0 {
        return Err(ConfigError::UnalignedBuffer);
    }
    let off = strip_checksum_offset(raw, expected_checksum)? as usize;
    let Some(persisted) = raw.get(off..) else {
        return Err(ConfigError::TooShort);
    };
    if persisted.len() < FIDL_PERSIST_HEADER_SIZE {
        return Err(ConfigError::TooShort);
    }
    let Some(dst) = aligned_out.get_mut(..persisted.len()) else {
        return Err(ConfigError::BufferTooSmall);
    };
    dst.copy_from_slice(persisted);
    if !validate_persist_header(dst) {
        return Err(ConfigError::InvalidPersistHeader);
    }
    *out_len = persisted.len();
    Ok(())
}

/// Validate the checksum prefix in `raw`, copy the RFC-0120 persisted payload
/// into 8-byte-aligned `aligned_out`, validate the RFC-0120 v2 `WireMetadata`
/// header, and return the persisted byte length (including the 8-byte header).
#[inline(always)]
pub(crate) fn load_persisted_from_bytes(
    raw: &[u8],
    expected_checksum: &[u8],
    aligned_out: &mut [u8],
) -> Result<usize, ConfigError> {
    let mut len: usize = 0;
    load_persisted_from_bytes_into(raw, expected_checksum, aligned_out, &mut len)?;
    Ok(len)
}

/// Read the leading `[checksum_len: u16 LE][checksum]` prefix directly from
/// `vmo` and verify it against `expected_checksum`, then confirm `content_size`
/// includes the 8-byte RFC-0120 persist header, returning the byte offset
/// where the RFC-0120 persisted payload begins (`2 + expected_checksum.len()`).
///
/// Error precedence matches upstream Fuchsia's `config_client` and
/// [`load_persisted_from_bytes_into`]: `content_size < 2` (`TooShort`),
/// `content_size < 2 + clen` (`TooShort`), `clen != expected_checksum.len()`
/// (`ChecksumMismatch`), checksum byte comparison (`ChecksumMismatch`), and
/// only then `content_size < 2 + clen + 8` (`TooShort`).
#[curry::verified]
fn verify_vmo_checksum(
    vmo: &Vmo,
    content_size: usize,
    expected_checksum: &[u8],
) -> Result<u32, ConfigError> {
    if expected_checksum.len() > MAX_CHECKSUM_LEN {
        return Err(ConfigError::BufferTooSmall);
    }
    if content_size < CHECKSUM_LEN_FIELD_BYTES {
        return Err(ConfigError::TooShort);
    }
    let prefix_len = CHECKSUM_LEN_FIELD_BYTES + expected_checksum.len();
    let read_len = content_size.min(prefix_len);
    let mut hdr_buf = [0u8; CHECKSUM_LEN_FIELD_BYTES + MAX_CHECKSUM_LEN];
    let Some(prefix_slice) = hdr_buf.get_mut(..read_len) else {
        return Err(ConfigError::BufferTooSmall);
    };
    vmo.read(prefix_slice, 0).map_err(|_| ConfigError::VmoReadFailed)?;
    let Some(clen_u16) = read_u16_le(prefix_slice, 0) else {
        return Err(ConfigError::TooShort);
    };
    let clen = clen_u16 as usize;
    let payload_off = CHECKSUM_LEN_FIELD_BYTES + clen;
    if content_size < payload_off {
        return Err(ConfigError::TooShort);
    }
    if clen != expected_checksum.len() {
        return Err(ConfigError::ChecksumMismatch);
    }
    let off = strip_checksum_offset(prefix_slice, expected_checksum)?;
    if content_size < (off as usize) + FIDL_PERSIST_HEADER_SIZE {
        return Err(ConfigError::TooShort);
    }
    Ok(off)
}

/// Verified core of [`read_config_vmo_into`]: reads and verifies `vmo` into
/// 8-byte-aligned `aligned_out`, writing the persisted byte length into `out_len`.
#[curry::verified]
pub(crate) fn read_config_vmo_core(
    vmo: &Vmo,
    expected_checksum: &[u8],
    aligned_out: &mut [u8],
    out_len: &mut usize,
) -> Result<(), ConfigError> {
    if ((aligned_out.as_ptr() as usize) & 7) != 0 {
        return Err(ConfigError::UnalignedBuffer);
    }
    let raw_size = vmo.get_content_size().map_err(|_| ConfigError::VmoSizeFailed)?;
    let content_size = usize::try_from(raw_size).map_err(|_| ConfigError::BufferTooSmall)?;
    let payload_off = verify_vmo_checksum(vmo, content_size, expected_checksum)? as usize;
    let payload_len = content_size - payload_off;
    let Some(dst) = aligned_out.get_mut(..payload_len) else {
        return Err(ConfigError::BufferTooSmall);
    };
    vmo.read(dst, payload_off as u64).map_err(|_| ConfigError::VmoReadFailed)?;
    if !validate_persist_header(dst) {
        return Err(ConfigError::InvalidPersistHeader);
    }
    *out_len = payload_len;
    Ok(())
}

/// Read and verify a structured configuration [`Vmo`] (`ZX_PROP_VMO_CONTENT_SIZE`,
/// schema checksum, and RFC-0120 v2 `WireMetadata` header) directly into
/// 8-byte-aligned `aligned_out`, returning the persisted payload byte count
/// (including the 8-byte RFC-0120 header).
#[inline(always)]
pub fn read_config_vmo_into(
    vmo: &Vmo,
    expected_checksum: &[u8],
    aligned_out: &mut [u8],
) -> Result<usize, ConfigError> {
    let mut len: usize = 0;
    read_config_vmo_core(vmo, expected_checksum, aligned_out, &mut len)?;
    Ok(len)
}

/// Verified core of [`encode_config_frame`]: writes
/// `[checksum_len: u16 LE][checksum][RFC-0120 V2 header][fidl_body]` into `out`
/// and stores the total byte length in `out_len`.
#[curry::verified]
pub(crate) fn encode_config_frame_into(
    checksum: &[u8],
    fidl_body: &[u8],
    out: &mut [u8],
    out_len: &mut usize,
) -> Result<(), ConfigError> {
    let Ok(clen_u16) = u16::try_from(checksum.len()) else {
        return Err(ConfigError::BufferTooSmall);
    };
    let Some(hdr_off) = CHECKSUM_LEN_FIELD_BYTES.checked_add(checksum.len()) else {
        return Err(ConfigError::BufferTooSmall);
    };
    let Some(body_off) = hdr_off.checked_add(FIDL_PERSIST_HEADER_SIZE) else {
        return Err(ConfigError::BufferTooSmall);
    };
    let Some(total) = body_off.checked_add(fidl_body.len()) else {
        return Err(ConfigError::BufferTooSmall);
    };
    if out.len() < total {
        return Err(ConfigError::BufferTooSmall);
    }
    let mut persist_hdr = AlignedPersistHdr([0u8; FIDL_PERSIST_HEADER_SIZE]);
    if write_persist_header(&mut persist_hdr.0).is_err() {
        return Err(ConfigError::InvalidPersistHeader);
    }
    if let Some(len_dst) = out.get_mut(..CHECKSUM_LEN_FIELD_BYTES) {
        len_dst.copy_from_slice(&clen_u16.to_le_bytes());
    }
    if let Some(cs_dst) = out.get_mut(CHECKSUM_LEN_FIELD_BYTES..hdr_off) {
        cs_dst.copy_from_slice(checksum);
    }
    if let Some(ph_dst) = out.get_mut(hdr_off..body_off) {
        ph_dst.copy_from_slice(&persist_hdr.0);
    }
    if let Some(b_dst) = out.get_mut(body_off..total) {
        b_dst.copy_from_slice(fidl_body);
    }
    *out_len = total;
    Ok(())
}

/// Encode `[checksum_len: u16 LE][checksum][RFC-0120 V2 header][fidl_body]`
/// into `out` (useful for testing and VMO construction).
#[inline(always)]
pub fn encode_config_frame(
    checksum: &[u8],
    fidl_body: &[u8],
    out: &mut [u8],
) -> Result<usize, ConfigError> {
    let mut len: usize = 0;
    encode_config_frame_into(checksum, fidl_body, out, &mut len)?;
    Ok(len)
}

/// Decode a typed structured configuration struct from `vmo` using caller-supplied
/// 8-byte-aligned buffer `aligned_buf` and RFC-0120 FIDL v2 body decoder `decode_body`.
///
/// The slice passed to `decode_body` is guaranteed 8-byte aligned with the
/// 8-byte RFC-0120 `WireMetadata` header already validated and stripped.
#[inline(always)]
pub fn decode_from_vmo<'a, T, F>(
    vmo: &Vmo,
    expected_checksum: &[u8],
    aligned_buf: &'a mut [u8],
    decode_body: F,
) -> Result<T, ConfigError>
where
    F: FnOnce(&'a [u8]) -> Option<T>,
{
    let len = read_config_vmo_into(vmo, expected_checksum, aligned_buf)?;
    let persisted = aligned_buf.get(..len).ok_or(ConfigError::BufferTooSmall)?;
    let body = strip_persist_header(persisted).ok_or(ConfigError::InvalidPersistHeader)?;
    decode_body(body).ok_or(ConfigError::DecodeFailed)
}

/// Take `PA_VMO_COMPONENT_CONFIG` from `vx_runtime`, read and validate its checksum and
/// RFC-0120 header into 8-byte-aligned `aligned_buf`, decode the typed config
/// via `decode_body`, and immediately drop the VMO handle via RAII.
#[inline(always)]
pub fn take_and_decode<'a, T, F>(
    expected_checksum: &[u8],
    aligned_buf: &'a mut [u8],
    decode_body: F,
) -> Result<T, ConfigError>
where
    F: FnOnce(&'a [u8]) -> Option<T>,
{
    let vmo = take_config_vmo()?;
    decode_from_vmo(&vmo, expected_checksum, aligned_buf, decode_body)
}

/// Decode a typed structured configuration struct from raw in-memory `raw` bytes
/// using caller-supplied 8-byte-aligned buffer `aligned_buf`.
#[inline(always)]
pub fn decode_from_bytes<'a, T, F>(
    raw: &[u8],
    expected_checksum: &[u8],
    aligned_buf: &'a mut [u8],
    decode_body: F,
) -> Result<T, ConfigError>
where
    F: FnOnce(&'a [u8]) -> Option<T>,
{
    let len = load_persisted_from_bytes(raw, expected_checksum, aligned_buf)?;
    let persisted = aligned_buf.get(..len).ok_or(ConfigError::BufferTooSmall)?;
    let body = strip_persist_header(persisted).ok_or(ConfigError::InvalidPersistHeader)?;
    decode_body(body).ok_or(ConfigError::DecodeFailed)
}
