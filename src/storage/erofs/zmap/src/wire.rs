// Copyright 2026 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

//! Wire formats and window decompression shared between the block driver (`mapping` /
//! `block_server`) and the external verifier (`blob_pager_and_verifier`).

use crate::{MAX_COMPRESSED_EXTENT_LOGICAL_LEN, ZmapError};
use static_assertions::assert_eq_size;
use std::ops::Range;
use zerocopy::byteorder::little_endian::{U16 as LEU16, U32 as LEU32, U64 as LEU64};
use zerocopy::{FromBytes, Immutable, IntoBytes, KnownLayout, Unaligned};

/// Flag bit indicating `EROFS_FEATURE_INCOMPAT_ZERO_PADDING` is set in the EROFS superblock.
pub const COMPRESSED_WINDOW_FLAG_ZERO_PADDING: u32 = 1 << 0;

/// [`RawWindowExtent::kind`] value for an unbacked zero-filled sparse extent.
pub const EXTENT_KIND_SPARSE: u8 = 0;

/// [`RawWindowExtent::kind`] value for an uncompressed (plain) extent in the parent buffer.
pub const EXTENT_KIND_PLAIN: u8 = 1;

/// [`RawWindowExtent::kind`] value for an LZ4-compressed physical cluster in the parent buffer.
pub const EXTENT_KIND_COMPRESSED_LZ4: u8 = 2;

/// Wire header written at the start of the trailing 4 KiB metadata page in `delivery_vmo` for
/// `DeliveryCommand::ChildCompressedData`.
///
/// The trailing metadata page layout is:
/// `[ CompressedWindowHeader (16 B) | RawParentRun[run_count] | RawWindowExtent[extent_count] ]`.
#[derive(
    FromBytes, IntoBytes, KnownLayout, Immutable, Unaligned, Copy, Clone, Debug, PartialEq, Eq,
)]
#[repr(C)]
pub struct CompressedWindowHeader {
    pub run_count: LEU16,
    pub extent_count: LEU16,
    /// Bit 0: [`COMPRESSED_WINDOW_FLAG_ZERO_PADDING`].
    pub flags: LEU32,
    /// Logical byte offset of the start of `extents[0]` (may be `< logical_window.start` when
    /// `extents[0]` is a compressed extent beginning before the faulting window).
    pub first_extent_logical_start: LEU64,
}
assert_eq_size!(CompressedWindowHeader, [u8; 16]);

impl CompressedWindowHeader {
    pub fn new(
        run_count: u16,
        extent_count: u16,
        zero_padding: bool,
        first_extent_logical_start: u64,
    ) -> Self {
        Self {
            run_count: LEU16::new(run_count),
            extent_count: LEU16::new(extent_count),
            flags: LEU32::new(if zero_padding { COMPRESSED_WINDOW_FLAG_ZERO_PADDING } else { 0 }),
            first_extent_logical_start: LEU64::new(first_extent_logical_start),
        }
    }

    pub fn run_count(&self) -> usize {
        usize::from(self.run_count.get())
    }

    pub fn extent_count(&self) -> usize {
        usize::from(self.extent_count.get())
    }

    pub fn flags(&self) -> u32 {
        self.flags.get()
    }

    pub fn zero_padding(&self) -> bool {
        (self.flags.get() & COMPRESSED_WINDOW_FLAG_ZERO_PADDING) != 0
    }

    pub fn first_extent_logical_start(&self) -> u64 {
        self.first_extent_logical_start.get()
    }
}

/// Describes one verification-aligned byte run read from the parent file into the front of the
/// `delivery_vmo` payload reservation.
#[derive(
    FromBytes, IntoBytes, KnownLayout, Immutable, Unaligned, Copy, Clone, Debug, PartialEq, Eq,
)]
#[repr(C)]
pub struct RawParentRun {
    /// Byte offset of this run in the parent file.
    pub parent_offset: LEU64,
    /// Byte length of this run in the `delivery_vmo` payload (always non-zero).
    pub length: LEU32,
    pub _reserved: LEU32,
}
assert_eq_size!(RawParentRun, [u8; 16]);

impl RawParentRun {
    pub fn new(parent_offset: u64, length: u32) -> Self {
        Self {
            parent_offset: LEU64::new(parent_offset),
            length: LEU32::new(length),
            _reserved: LEU32::new(0),
        }
    }

    pub fn parent_offset(&self) -> u64 {
        self.parent_offset.get()
    }

    pub fn length(&self) -> u32 {
        self.length.get()
    }
}

/// Describes one EROFS logical extent covering part of a faulting compressed child window.
#[derive(
    FromBytes, IntoBytes, KnownLayout, Immutable, Unaligned, Copy, Clone, Debug, PartialEq, Eq,
)]
#[repr(C)]
pub struct RawWindowExtent {
    /// Uncompressed logical byte length of this extent.
    pub logical_len: LEU32,
    /// Byte offset into the concatenated verified parent runs buffer (`0` for Sparse).
    pub data_offset: LEU32,
    /// Stored byte length in the parent runs buffer (`0` for Sparse, `logical_len` for Plain,
    /// `block_size` for standard CompressedLz4 physical clusters).
    pub stored_len: LEU32,
    /// One of [`EXTENT_KIND_SPARSE`], [`EXTENT_KIND_PLAIN`], [`EXTENT_KIND_COMPRESSED_LZ4`].
    pub kind: u8,
    pub _reserved: [u8; 3],
}
assert_eq_size!(RawWindowExtent, [u8; 16]);

impl RawWindowExtent {
    pub fn sparse(logical_len: u32) -> Self {
        Self {
            logical_len: LEU32::new(logical_len),
            data_offset: LEU32::new(0),
            stored_len: LEU32::new(0),
            kind: EXTENT_KIND_SPARSE,
            _reserved: [0; 3],
        }
    }

    pub fn plain(logical_len: u32, data_offset: u32) -> Self {
        Self {
            logical_len: LEU32::new(logical_len),
            data_offset: LEU32::new(data_offset),
            stored_len: LEU32::new(logical_len),
            kind: EXTENT_KIND_PLAIN,
            _reserved: [0; 3],
        }
    }

    pub fn compressed_lz4(logical_len: u32, data_offset: u32, stored_len: u32) -> Self {
        Self {
            logical_len: LEU32::new(logical_len),
            data_offset: LEU32::new(data_offset),
            stored_len: LEU32::new(stored_len),
            kind: EXTENT_KIND_COMPRESSED_LZ4,
            _reserved: [0; 3],
        }
    }

    pub fn logical_len(&self) -> u32 {
        self.logical_len.get()
    }

    pub fn data_offset(&self) -> u32 {
        self.data_offset.get()
    }

    pub fn stored_len(&self) -> u32 {
        self.stored_len.get()
    }

    fn validate_runs_range(&self, runs_len: usize) -> Result<Option<Range<usize>>, ZmapError> {
        if self._reserved != [0; 3] {
            return Err(ZmapError::InvalidWireFormat("non-zero reserved field in RawWindowExtent"));
        }
        let logical_len = self.logical_len();
        if logical_len == 0 {
            return Err(ZmapError::InvalidWireFormat("zero logical_len in RawWindowExtent"));
        }
        let data_offset = self.data_offset();
        let stored_len = self.stored_len();
        match self.kind {
            EXTENT_KIND_SPARSE => {
                if data_offset != 0 || stored_len != 0 {
                    return Err(ZmapError::InvalidWireFormat(
                        "sparse extent has non-zero data_offset or stored_len",
                    ));
                }
                Ok(None)
            }
            EXTENT_KIND_PLAIN => {
                if stored_len != logical_len {
                    return Err(ZmapError::InvalidWireFormat(
                        "plain extent stored_len does not match logical_len",
                    ));
                }
                let start = data_offset as usize;
                let end = start.checked_add(stored_len as usize).ok_or(ZmapError::Overflow)?;
                if end > runs_len {
                    return Err(ZmapError::ExtentOutOfBounds);
                }
                Ok(Some(start..end))
            }
            EXTENT_KIND_COMPRESSED_LZ4 => {
                if stored_len == 0 || logical_len > MAX_COMPRESSED_EXTENT_LOGICAL_LEN {
                    return Err(ZmapError::InvalidWireFormat(
                        "compressed extent has invalid stored_len or logical_len",
                    ));
                }
                let start = data_offset as usize;
                let end = start.checked_add(stored_len as usize).ok_or(ZmapError::Overflow)?;
                if end > runs_len {
                    return Err(ZmapError::ExtentOutOfBounds);
                }
                Ok(Some(start..end))
            }
            _ => Err(ZmapError::InvalidWireFormat("unknown RawWindowExtent kind")),
        }
    }
}

/// Returns the serialized byte size of a compressed window metadata descriptor.
pub const fn serialized_metadata_len(run_count: usize, extent_count: usize) -> Option<usize> {
    let header_len = std::mem::size_of::<CompressedWindowHeader>();
    let Some(runs_len) = run_count.checked_mul(std::mem::size_of::<RawParentRun>()) else {
        return None;
    };
    let Some(extents_len) = extent_count.checked_mul(std::mem::size_of::<RawWindowExtent>()) else {
        return None;
    };
    let Some(total) = header_len.checked_add(runs_len) else {
        return None;
    };
    total.checked_add(extents_len)
}

/// Validated byte slices representing a serialized compressed window metadata descriptor, ready to
/// be copied contiguously into a buffer (such as a mapped `delivery_vmo` slice) without staging.
#[derive(Clone, Copy, Debug)]
pub struct EncodedWindowMetadata<'a> {
    pub header: &'a [u8],
    pub runs: &'a [u8],
    pub extents: &'a [u8],
}

impl<'a> EncodedWindowMetadata<'a> {
    /// Total number of serialized descriptor bytes across `header`, `runs`, and `extents`.
    pub fn total_len(&self) -> usize {
        self.header.len() + self.runs.len() + self.extents.len()
    }
}

/// Validates `(header, runs, extents)` against a destination buffer of `out_len` bytes and returns
/// their raw wire byte slices for direct writing.
pub fn prepare_window_metadata<'a>(
    header: &'a CompressedWindowHeader,
    runs: &'a [RawParentRun],
    extents: &'a [RawWindowExtent],
    out_len: usize,
) -> Result<EncodedWindowMetadata<'a>, ZmapError> {
    if header.run_count() != runs.len() || header.extent_count() != extents.len() {
        return Err(ZmapError::InvalidWireFormat("header counts do not match slice lengths"));
    }
    if runs.is_empty() || extents.is_empty() {
        return Err(ZmapError::InvalidWireFormat("empty runs or extents in compressed window"));
    }
    if header.flags() & !COMPRESSED_WINDOW_FLAG_ZERO_PADDING != 0 {
        return Err(ZmapError::InvalidWireFormat("unknown compressed window flags"));
    }
    let total_len =
        serialized_metadata_len(runs.len(), extents.len()).ok_or(ZmapError::Overflow)?;
    if total_len > out_len {
        return Err(ZmapError::InvalidWireFormat("window metadata exceeds buffer size"));
    }
    Ok(EncodedWindowMetadata {
        header: header.as_bytes(),
        runs: runs.as_bytes(),
        extents: extents.as_bytes(),
    })
}

/// Serializes `(header, runs, extents)` into `out`, zeroing any unused trailing bytes of `out`.
///
/// Returns the number of descriptor bytes written (before zero padding).
pub fn encode_window_metadata(
    header: &CompressedWindowHeader,
    runs: &[RawParentRun],
    extents: &[RawWindowExtent],
    out: &mut [u8],
) -> Result<usize, ZmapError> {
    let encoded = prepare_window_metadata(header, runs, extents, out.len())?;
    let mut pos = 0usize;
    for chunk in [encoded.header, encoded.runs, encoded.extents] {
        out[pos..pos + chunk.len()].copy_from_slice(chunk);
        pos += chunk.len();
    }
    out[pos..].fill(0);
    Ok(pos)
}

/// Decodes a serialized compressed window metadata descriptor from a private buffer.
///
/// Validates header flags, reserved fields, run lengths, and extent kinds. Because the wire
/// structs derive `Unaligned`, `meta_bytes` needs no special alignment.
pub fn decode_window_metadata(
    meta_bytes: &[u8],
) -> Result<(CompressedWindowHeader, &[RawParentRun], &[RawWindowExtent]), ZmapError> {
    let (header, rest) = CompressedWindowHeader::read_from_prefix(meta_bytes)
        .map_err(|_| ZmapError::InvalidWireFormat("metadata buffer shorter than header"))?;
    if header.flags() & !COMPRESSED_WINDOW_FLAG_ZERO_PADDING != 0 {
        return Err(ZmapError::InvalidWireFormat("unknown compressed window flags"));
    }

    let run_count = header.run_count();
    let extent_count = header.extent_count();
    if run_count == 0 || extent_count == 0 {
        return Err(ZmapError::InvalidWireFormat("empty runs or extents in compressed window"));
    }

    let (runs, rest) = <[RawParentRun]>::ref_from_prefix_with_elems(rest, run_count)
        .map_err(|_| ZmapError::InvalidWireFormat("metadata buffer shorter than runs"))?;
    let (extents, _) = <[RawWindowExtent]>::ref_from_prefix_with_elems(rest, extent_count)
        .map_err(|_| ZmapError::InvalidWireFormat("metadata buffer shorter than extents"))?;

    let mut total_runs_bytes = 0usize;
    for run in runs {
        if run._reserved.get() != 0 {
            return Err(ZmapError::InvalidWireFormat("non-zero reserved field in RawParentRun"));
        }
        let len = run.length();
        if len == 0 {
            return Err(ZmapError::InvalidWireFormat("zero-length RawParentRun"));
        }
        run.parent_offset().checked_add(u64::from(len)).ok_or(ZmapError::Overflow)?;
        total_runs_bytes = total_runs_bytes.checked_add(len as usize).ok_or(ZmapError::Overflow)?;
    }

    for ext in extents {
        ext.validate_runs_range(total_runs_bytes)?;
    }

    Ok((header, runs, extents))
}

/// Scratch buffer provider for [`decompress_window`] when decompressing a compressed extent that
/// only partially overlaps the requested logical window (boundary head/tail pclusters).
///
/// Implemented for [`Vec<u8>`] (growing on demand) and usable with custom zero-heap-allocation
/// backing stores such as a private VMO slice.
pub trait DecompressScratch {
    /// Returns a mutable slice of at least `len` bytes for decompressing a single partial extent.
    ///
    /// Callers overwrite the entire returned slice during decompression, so implementations do not
    /// need to zero-clear bytes from prior extents.
    fn as_mut_slice(&mut self, len: usize) -> Result<&mut [u8], ZmapError>;
}

impl DecompressScratch for Vec<u8> {
    fn as_mut_slice(&mut self, len: usize) -> Result<&mut [u8], ZmapError> {
        if self.len() < len {
            self.resize(len, 0);
        }
        Ok(&mut self[..len])
    }
}

fn decompress_lz4_pcluster(
    raw_compressed: &[u8],
    out: &mut [u8],
    zero_padding: bool,
) -> Result<(), ZmapError> {
    let stream = if zero_padding {
        let margin = raw_compressed
            .iter()
            .position(|&b| b != 0)
            .ok_or(ZmapError::DecompressionFailed(lz4::Error::DecompressionFailed))?;
        &raw_compressed[margin..]
    } else {
        raw_compressed
    };
    // Every valid non-empty LZ4 block must start with at least one literal byte
    // (`token >> 4 > 0`); otherwise there is no prior output for a match offset. Rejecting
    // `token >> 4 == 0` upfront also prevents `LZ4_decompress_safe_partial` from silently
    // accepting an all-zero pcluster via `offset == 0` self-copies.
    if stream.first().is_none_or(|&token| (token >> 4) == 0) {
        return Err(ZmapError::DecompressionFailed(lz4::Error::DecompressionFailed));
    }
    let written = if zero_padding {
        lz4::decompress_into(stream, out)?
    } else {
        // Without `ZERO_PADDING`, the LZ4 stream starts at byte 0 of the physical cluster and may
        // be followed by trailing bytes up to `block_size`. Zero `out` first because
        // `LZ4_decompress_safe_partial`'s `MATCH_SAFEGUARD_DISTANCE` branch copies
        // `*op++ = *match++` without zeroing when `offset == 0`, which would otherwise preserve
        // stale bytes from a reused scratch or destination buffer.
        out.fill(0);
        lz4::decompress_partial_into(stream, out)?
    };
    if written != out.len() {
        return Err(ZmapError::DecompressionFailed(lz4::Error::DecompressionFailed));
    }
    Ok(())
}

/// Decompresses the logical range `logical_window` of a compressed EROFS file of `file_size` bytes
/// into `dest`, using the verified concatenated parent runs buffer `runs_bytes` and decoded window
/// descriptors `(header, extents)`.
///
/// `dest.len()` must equal `logical_window.end - logical_window.start`. Any bytes in
/// `logical_window` at or past `file_size` are zero-filled.
///
/// `scratch` is consulted only for compressed extents that partially overlap `logical_window`
/// (boundary head/tail pclusters).
pub fn decompress_window(
    header: &CompressedWindowHeader,
    extents: &[RawWindowExtent],
    runs_bytes: &[u8],
    logical_window: Range<u64>,
    file_size: u64,
    dest: &mut [u8],
    scratch: &mut dyn DecompressScratch,
) -> Result<(), ZmapError> {
    if header.flags() & !COMPRESSED_WINDOW_FLAG_ZERO_PADDING != 0 {
        return Err(ZmapError::InvalidWireFormat("unknown compressed window flags"));
    }
    let window_len_u64 = logical_window
        .end
        .checked_sub(logical_window.start)
        .ok_or(ZmapError::InvalidWireFormat("inverted logical_window"))?;
    let window_len = usize::try_from(window_len_u64).map_err(|_| ZmapError::Overflow)?;
    if dest.len() != window_len {
        return Err(ZmapError::InvalidWireFormat("dest length does not match logical_window"));
    }

    let clamped_end = std::cmp::min(logical_window.end, file_size);
    if logical_window.start >= clamped_end {
        dest.fill(0);
        return Ok(());
    }

    let zero_padding = header.zero_padding();
    let mut cursor = logical_window.start;
    let mut ext_start = header.first_extent_logical_start();
    if ext_start > cursor {
        return Err(ZmapError::InvalidWireFormat(
            "first_extent_logical_start is after logical_window.start",
        ));
    }

    for ext in extents {
        if cursor >= clamped_end {
            break;
        }
        let logical_len = ext.logical_len();
        if logical_len == 0 {
            return Err(ZmapError::InvalidWireFormat("zero logical_len in RawWindowExtent"));
        }
        let ext_len = u64::from(logical_len);
        let ext_end = ext_start.checked_add(ext_len).ok_or(ZmapError::Overflow)?;
        if ext_end <= cursor {
            ext_start = ext_end;
            continue;
        }

        let offset_in_extent = (cursor - ext_start) as usize;
        let copy_end = std::cmp::min(ext_end, clamped_end);
        let copy_len = (copy_end - cursor) as usize;
        let dest_off = (cursor - logical_window.start) as usize;
        let dest_slice = &mut dest[dest_off..dest_off + copy_len];
        let runs_range = ext.validate_runs_range(runs_bytes.len())?;

        match ext.kind {
            EXTENT_KIND_SPARSE => {
                dest_slice.fill(0);
            }
            EXTENT_KIND_PLAIN => {
                let data_range = runs_range.ok_or(ZmapError::ExtentOutOfBounds)?;
                let plain = &runs_bytes[data_range];
                dest_slice.copy_from_slice(&plain[offset_in_extent..offset_in_extent + copy_len]);
            }
            EXTENT_KIND_COMPRESSED_LZ4 => {
                let data_range = runs_range.ok_or(ZmapError::ExtentOutOfBounds)?;
                let raw_compressed = &runs_bytes[data_range];
                let logical_len_usize = logical_len as usize;
                if offset_in_extent == 0 && copy_len == logical_len_usize {
                    decompress_lz4_pcluster(raw_compressed, dest_slice, zero_padding)?;
                } else {
                    let scratch_buf = scratch.as_mut_slice(logical_len_usize)?;
                    if scratch_buf.len() < logical_len_usize {
                        return Err(ZmapError::InvalidWireFormat(
                            "scratch buffer shorter than compressed extent logical_len",
                        ));
                    }
                    decompress_lz4_pcluster(
                        raw_compressed,
                        &mut scratch_buf[..logical_len_usize],
                        zero_padding,
                    )?;
                    dest_slice.copy_from_slice(
                        &scratch_buf[offset_in_extent..offset_in_extent + copy_len],
                    );
                }
            }
            _ => return Err(ZmapError::InvalidWireFormat("unknown RawWindowExtent kind")),
        }

        cursor = copy_end;
        ext_start = ext_end;
    }

    if cursor < clamped_end {
        return Err(ZmapError::InvalidWireFormat("extents did not cover requested logical window"));
    }

    let valid_bytes = (clamped_end - logical_window.start) as usize;
    if valid_bytes < dest.len() {
        dest[valid_bytes..].fill(0);
    }

    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{ErofsZmapSpec, LClusterIndex, METADATA_PAGE_SIZE, ResolvedExtentKind, ZmapLayout};

    fn pattern_bytes(seed: u8, len: usize) -> Vec<u8> {
        // Compressible yet position-sensitive pattern (64-byte repeating motif with a slow tag
        // every 256 bytes so LZ4 compresses 8 KiB well below 4 KiB while catching any offset bug).
        (0..len)
            .map(|i| {
                if i % 256 == 0 {
                    seed.wrapping_add((i / 256) as u8)
                } else {
                    seed.wrapping_add((i % 64) as u8)
                }
            })
            .collect()
    }

    fn make_lz4_pcluster(plain: &[u8], block_size: usize, zero_padding: bool) -> Vec<u8> {
        let compressed = lz4::compress(plain);
        assert!(compressed.len() <= block_size);
        let mut pcluster =
            if zero_padding { vec![0u8; block_size] } else { vec![0xEEu8; block_size] };
        if zero_padding {
            // Leading zero-padding before the LZ4 stream at the end of the pcluster.
            let margin = block_size - compressed.len();
            pcluster[margin..].copy_from_slice(&compressed);
        } else {
            // Stream at byte 0 followed by non-zero trailing garbage bytes.
            pcluster[..compressed.len()].copy_from_slice(&compressed);
        }
        pcluster
    }

    #[test]
    fn test_serialized_metadata_len_normal_and_overflow() {
        assert_eq!(serialized_metadata_len(0, 0), Some(16));
        assert_eq!(serialized_metadata_len(1, 1), Some(48));
        assert_eq!(serialized_metadata_len(2, 3), Some(96));
        assert_eq!(serialized_metadata_len(usize::MAX, 0), None);
        assert_eq!(serialized_metadata_len(0, usize::MAX), None);
        // Overflows header_len + runs_len.
        assert_eq!(serialized_metadata_len(usize::MAX / 16, 1), None);
        // Overflows (header_len + runs_len) + extents_len.
        assert_eq!(serialized_metadata_len(usize::MAX / 16 - 1, 1), None);
    }

    #[test]
    fn test_encode_and_decode_window_metadata_roundtrip_and_unaligned() {
        let header = CompressedWindowHeader::new(2, 3, true, 12288);
        let runs = [RawParentRun::new(4096, 4096), RawParentRun::new(16384, 8192)];
        // Last extent reaches the exact upper boundary `end == total_runs_bytes` (12288) across
        // both runs and exercises `logical_len == MAX_COMPRESSED_EXTENT_LOGICAL_LEN`.
        let extents = [
            RawWindowExtent::sparse(4096),
            RawWindowExtent::plain(4096, 0),
            RawWindowExtent::compressed_lz4(MAX_COMPRESSED_EXTENT_LOGICAL_LEN, 8192, 4096),
        ];

        // Pre-fill with non-zero bytes to verify unused trailing bytes are explicitly zeroed.
        let mut buf = vec![0xAAu8; METADATA_PAGE_SIZE + 1];
        let written = encode_window_metadata(&header, &runs, &extents, &mut buf[1..]).unwrap();
        assert_eq!(written, serialized_metadata_len(2, 3).unwrap());
        assert!(buf[1 + written..].iter().all(|&b| b == 0));

        // Decode from an unaligned slice (&buf[1..]).
        let (dec_header, dec_runs, dec_extents) = decode_window_metadata(&buf[1..]).unwrap();
        assert_eq!(dec_header, header);
        assert_eq!(dec_runs, runs);
        assert_eq!(dec_extents, extents);

        // Exact-size buffer (0 trailing bytes) succeeds.
        let mut exact = vec![0x55u8; written];
        assert_eq!(encode_window_metadata(&header, &runs, &extents, &mut exact).unwrap(), written);
        let (dec_h2, dec_r2, dec_e2) = decode_window_metadata(&exact).unwrap();
        assert_eq!((dec_h2, dec_r2, dec_e2), (header, runs.as_slice(), extents.as_slice()));

        // METADATA_PAGE_SIZE boundary: 16 + 255 * 16 == 4096 fits; 256 entries overflows.
        let max_runs = [RawParentRun::new(0, 4096)];
        let max_extents = vec![RawWindowExtent::sparse(4096); 254];
        let max_header = CompressedWindowHeader::new(1, 254, false, 0);
        let mut page = [0u8; METADATA_PAGE_SIZE];
        assert_eq!(
            encode_window_metadata(&max_header, &max_runs, &max_extents, &mut page).unwrap(),
            METADATA_PAGE_SIZE
        );
        let (h_max, r_max, e_max) = decode_window_metadata(&page).unwrap();
        assert_eq!(
            (h_max.run_count(), h_max.extent_count(), r_max.len(), e_max.len()),
            (1, 254, 1, 254)
        );

        let too_many_extents = vec![RawWindowExtent::sparse(4096); 255];
        let over_header = CompressedWindowHeader::new(1, 255, false, 0);
        assert_eq!(
            encode_window_metadata(&over_header, &max_runs, &too_many_extents, &mut page),
            Err(ZmapError::InvalidWireFormat("window metadata exceeds buffer size"))
        );
    }

    #[test]
    fn test_encode_window_metadata_error_branches() {
        let runs = [RawParentRun::new(0, 4096)];
        let extents = [RawWindowExtent::plain(4096, 0)];
        let mut out = [0u8; 64];

        // Mismatched run_count / extent_count.
        let bad_run_count = CompressedWindowHeader::new(2, 1, false, 0);
        assert_eq!(
            encode_window_metadata(&bad_run_count, &runs, &extents, &mut out),
            Err(ZmapError::InvalidWireFormat("header counts do not match slice lengths"))
        );
        let bad_ext_count = CompressedWindowHeader::new(1, 2, false, 0);
        assert_eq!(
            encode_window_metadata(&bad_ext_count, &runs, &extents, &mut out),
            Err(ZmapError::InvalidWireFormat("header counts do not match slice lengths"))
        );

        // Empty runs or extents rejected so encoder cannot emit undecodable descriptors.
        let empty_runs_header = CompressedWindowHeader::new(0, 1, false, 0);
        assert_eq!(
            encode_window_metadata(&empty_runs_header, &[], &extents, &mut out),
            Err(ZmapError::InvalidWireFormat("empty runs or extents in compressed window"))
        );
        let empty_extents_header = CompressedWindowHeader::new(1, 0, false, 0);
        assert_eq!(
            encode_window_metadata(&empty_extents_header, &runs, &[], &mut out),
            Err(ZmapError::InvalidWireFormat("empty runs or extents in compressed window"))
        );

        // Unknown header flags.
        let mut bad_flags = CompressedWindowHeader::new(1, 1, false, 0);
        bad_flags.flags = LEU32::new(0x8000_0000);
        assert_eq!(
            encode_window_metadata(&bad_flags, &runs, &extents, &mut out),
            Err(ZmapError::InvalidWireFormat("unknown compressed window flags"))
        );

        // Buffer too small.
        let valid_header = CompressedWindowHeader::new(1, 1, true, 0);
        let mut too_small = [0u8; 47];
        assert_eq!(
            encode_window_metadata(&valid_header, &runs, &extents, &mut too_small),
            Err(ZmapError::InvalidWireFormat("window metadata exceeds buffer size"))
        );
    }

    #[test]
    fn test_decode_window_metadata_error_branches() {
        // Too short for header.
        assert_eq!(
            decode_window_metadata(&[0u8; 15]),
            Err(ZmapError::InvalidWireFormat("metadata buffer shorter than header"))
        );

        // Unknown header flags.
        let mut raw_header = CompressedWindowHeader::new(1, 1, false, 0);
        raw_header.flags = LEU32::new(2);
        let mut meta = [0u8; 64];
        meta[..16].copy_from_slice(raw_header.as_bytes());
        assert_eq!(
            decode_window_metadata(&meta),
            Err(ZmapError::InvalidWireFormat("unknown compressed window flags"))
        );

        // Empty runs or empty extents.
        let zero_runs = CompressedWindowHeader::new(0, 1, false, 0);
        meta[..16].copy_from_slice(zero_runs.as_bytes());
        assert_eq!(
            decode_window_metadata(&meta),
            Err(ZmapError::InvalidWireFormat("empty runs or extents in compressed window"))
        );
        let zero_extents = CompressedWindowHeader::new(1, 0, false, 0);
        meta[..16].copy_from_slice(zero_extents.as_bytes());
        assert_eq!(
            decode_window_metadata(&meta),
            Err(ZmapError::InvalidWireFormat("empty runs or extents in compressed window"))
        );

        // Truncated runs / truncated extents.
        let h11 = CompressedWindowHeader::new(1, 1, false, 0);
        meta[..16].copy_from_slice(h11.as_bytes());
        assert_eq!(
            decode_window_metadata(&meta[..24]),
            Err(ZmapError::InvalidWireFormat("metadata buffer shorter than runs"))
        );
        assert_eq!(
            decode_window_metadata(&meta[..40]),
            Err(ZmapError::InvalidWireFormat("metadata buffer shorter than extents"))
        );

        let encode_one = |run: RawParentRun, ext: RawWindowExtent| -> [u8; 64] {
            let mut buf = [0u8; 64];
            encode_window_metadata(&h11, &[run], &[ext], &mut buf).unwrap();
            buf
        };

        // RawParentRun validation errors.
        let mut bad_run_res = RawParentRun::new(0, 4096);
        bad_run_res._reserved = LEU32::new(1);
        assert_eq!(
            decode_window_metadata(&encode_one(bad_run_res, RawWindowExtent::sparse(4096))),
            Err(ZmapError::InvalidWireFormat("non-zero reserved field in RawParentRun"))
        );
        assert_eq!(
            decode_window_metadata(&encode_one(
                RawParentRun::new(0, 0),
                RawWindowExtent::sparse(4096)
            )),
            Err(ZmapError::InvalidWireFormat("zero-length RawParentRun"))
        );
        assert_eq!(
            decode_window_metadata(&encode_one(
                RawParentRun::new(u64::MAX - 10, 4096),
                RawWindowExtent::sparse(4096)
            )),
            Err(ZmapError::Overflow)
        );

        let good_run = RawParentRun::new(0, 4096);

        // RawWindowExtent validation errors.
        let mut bad_ext_res = RawWindowExtent::sparse(4096);
        bad_ext_res._reserved[2] = 1;
        assert_eq!(
            decode_window_metadata(&encode_one(good_run, bad_ext_res)),
            Err(ZmapError::InvalidWireFormat("non-zero reserved field in RawWindowExtent"))
        );
        assert_eq!(
            decode_window_metadata(&encode_one(good_run, RawWindowExtent::sparse(0))),
            Err(ZmapError::InvalidWireFormat("zero logical_len in RawWindowExtent"))
        );
        let mut bad_sparse = RawWindowExtent::sparse(4096);
        bad_sparse.data_offset = LEU32::new(1);
        assert_eq!(
            decode_window_metadata(&encode_one(good_run, bad_sparse)),
            Err(ZmapError::InvalidWireFormat(
                "sparse extent has non-zero data_offset or stored_len"
            ))
        );
        let mut bad_sparse_len = RawWindowExtent::sparse(4096);
        bad_sparse_len.stored_len = LEU32::new(4);
        assert_eq!(
            decode_window_metadata(&encode_one(good_run, bad_sparse_len)),
            Err(ZmapError::InvalidWireFormat(
                "sparse extent has non-zero data_offset or stored_len"
            ))
        );
        let mut bad_plain_len = RawWindowExtent::plain(4096, 0);
        bad_plain_len.stored_len = LEU32::new(2048);
        assert_eq!(
            decode_window_metadata(&encode_one(good_run, bad_plain_len)),
            Err(ZmapError::InvalidWireFormat("plain extent stored_len does not match logical_len"))
        );
        assert_eq!(
            decode_window_metadata(&encode_one(good_run, RawWindowExtent::plain(4096, 1))),
            Err(ZmapError::ExtentOutOfBounds)
        );
        // u32 wraparound guard: `u32::MAX - 10 + 4096` would wrap to 4085 <= 4096 in u32 math.
        assert!(matches!(
            decode_window_metadata(&encode_one(
                good_run,
                RawWindowExtent::plain(4096, u32::MAX - 10)
            )),
            Err(ZmapError::ExtentOutOfBounds | ZmapError::Overflow)
        ));
        assert_eq!(
            decode_window_metadata(&encode_one(
                good_run,
                RawWindowExtent::compressed_lz4(4096, 0, 0)
            )),
            Err(ZmapError::InvalidWireFormat(
                "compressed extent has invalid stored_len or logical_len"
            ))
        );
        assert_eq!(
            decode_window_metadata(&encode_one(
                good_run,
                RawWindowExtent::compressed_lz4(MAX_COMPRESSED_EXTENT_LOGICAL_LEN + 1, 0, 4096)
            )),
            Err(ZmapError::InvalidWireFormat(
                "compressed extent has invalid stored_len or logical_len"
            ))
        );
        assert_eq!(
            decode_window_metadata(&encode_one(
                good_run,
                RawWindowExtent::compressed_lz4(4096, 100, 4096)
            )),
            Err(ZmapError::ExtentOutOfBounds)
        );
        assert!(matches!(
            decode_window_metadata(&encode_one(
                good_run,
                RawWindowExtent::compressed_lz4(4096, u32::MAX - 10, 4096)
            )),
            Err(ZmapError::ExtentOutOfBounds | ZmapError::Overflow)
        ));
        let mut unknown_kind = RawWindowExtent::sparse(4096);
        unknown_kind.kind = 99;
        assert_eq!(
            decode_window_metadata(&encode_one(good_run, unknown_kind)),
            Err(ZmapError::InvalidWireFormat("unknown RawWindowExtent kind"))
        );

        // Non-first run / non-first extent validation failures.
        let h22 = CompressedWindowHeader::new(2, 2, false, 0);
        let mut multi_buf = [0u8; 96];
        encode_window_metadata(
            &h22,
            &[good_run, RawParentRun::new(4096, 0)],
            &[RawWindowExtent::sparse(4096), RawWindowExtent::sparse(4096)],
            &mut multi_buf,
        )
        .unwrap();
        assert_eq!(
            decode_window_metadata(&multi_buf),
            Err(ZmapError::InvalidWireFormat("zero-length RawParentRun"))
        );
        encode_window_metadata(
            &h22,
            &[good_run, RawParentRun::new(4096, 4096)],
            &[RawWindowExtent::sparse(4096), RawWindowExtent::plain(4096, 4097)],
            &mut multi_buf,
        )
        .unwrap();
        assert_eq!(decode_window_metadata(&multi_buf), Err(ZmapError::ExtentOutOfBounds));
    }

    #[test]
    fn test_decompress_window_mixed_partial_head_tail_dedup_and_eof() {
        for zero_padding in [true, false] {
            // File layout (total logical file_size = 22_000 bytes):
            //   0..2048:       extent 0 (Plain, completely before window -> skipped)
            //   2048..10240:   extent 1 (CompressedLz4, 8 KiB -> starts before window 4096, partial head)
            //   10240..12288:  extent 2 (Sparse, 2 KiB)
            //   12288..16384:  extent 3 (Plain, 4 KiB)
            //   16384..20480:  extent 4 (CompressedLz4, 4 KiB, full extent -> direct dest fast path)
            //   20480..24576:  extent 5 (CompressedLz4, 4 KiB, deduplicated reuse of extent 4's
            //                            pcluster, straddles file_size = 22_000 -> partial tail + EOF zero-fill)
            let ext0_plain = pattern_bytes(0x10, 2048);
            let ext1_plain = pattern_bytes(0x20, 8192);
            let ext3_plain = pattern_bytes(0x30, 4096);
            let ext4_plain = pattern_bytes(0x40, 4096);

            let ext1_pcluster = make_lz4_pcluster(&ext1_plain, 4096, zero_padding);
            let ext4_pcluster = make_lz4_pcluster(&ext4_plain, 4096, zero_padding);

            let mut runs_bytes = Vec::new();
            let ext0_off = runs_bytes.len() as u32;
            runs_bytes.extend_from_slice(&ext0_plain);
            let ext1_off = runs_bytes.len() as u32;
            runs_bytes.extend_from_slice(&ext1_pcluster);
            let ext3_off = runs_bytes.len() as u32;
            runs_bytes.extend_from_slice(&ext3_plain);
            let ext4_off = runs_bytes.len() as u32;
            runs_bytes.extend_from_slice(&ext4_pcluster);

            let extents = [
                RawWindowExtent::plain(2048, ext0_off),
                RawWindowExtent::compressed_lz4(8192, ext1_off, ext1_pcluster.len() as u32),
                RawWindowExtent::sparse(2048),
                RawWindowExtent::plain(4096, ext3_off),
                RawWindowExtent::compressed_lz4(4096, ext4_off, ext4_pcluster.len() as u32),
                // Deduplicated reference to the exact same compressed pcluster as extent 4.
                RawWindowExtent::compressed_lz4(4096, ext4_off, ext4_pcluster.len() as u32),
            ];
            let header = CompressedWindowHeader::new(1, extents.len() as u16, zero_padding, 0);

            let file_size = 22_000u64;
            let logical_window = 4096u64..24_576u64; // Straddles file_size; last 2576 B zero-filled.
            let mut dest = vec![0xCCu8; (logical_window.end - logical_window.start) as usize];
            // Pre-populate scratch with stale garbage larger than any extent to verify resize/overwrite.
            let mut scratch = vec![0xFFu8; 16_384];

            decompress_window(
                &header,
                &extents,
                &runs_bytes,
                logical_window.clone(),
                file_size,
                &mut dest,
                &mut scratch,
            )
            .unwrap();

            let mut expected = Vec::new();
            expected.extend_from_slice(&ext1_plain[2048..]); // 4096..10240 (6144 B)
            expected.extend_from_slice(&vec![0u8; 2048]); // 10240..12288 (2048 B)
            expected.extend_from_slice(&ext3_plain); // 12288..16384 (4096 B)
            expected.extend_from_slice(&ext4_plain); // 16384..20480 (4096 B)
            expected.extend_from_slice(&ext4_plain[..1520]); // 20480..22000 (1520 B)
            expected.extend_from_slice(&vec![0u8; 2576]); // 22000..24576 (EOF zero-fill)
            assert_eq!(dest, expected);

            // Also verify partial Plain/Sparse head & tail slicing directly.
            let mid_window = 11_000u64..15_000u64;
            let mut mid_dest = vec![0xDDu8; (mid_window.end - mid_window.start) as usize];
            decompress_window(
                &header,
                &extents,
                &runs_bytes,
                mid_window,
                file_size,
                &mut mid_dest,
                &mut scratch,
            )
            .unwrap();
            let mut mid_expected = Vec::new();
            mid_expected.extend_from_slice(&vec![0u8; 1288]); // 11000..12288 (Sparse tail)
            mid_expected.extend_from_slice(&ext3_plain[..2712]); // 12288..15000 (Plain head)
            assert_eq!(mid_dest, mid_expected);
        }
    }

    #[test]
    fn test_decompress_window_empty_and_past_eof() {
        let header = CompressedWindowHeader::new(1, 1, true, 0);
        let mut scratch = Vec::new();

        // Empty window succeeds without touching extents.
        let mut empty = [];
        decompress_window(&header, &[], &[], 4096..4096, 8192, &mut empty, &mut scratch).unwrap();

        // Window starting at file_size, strictly past file_size, and with file_size == 0 all
        // zero-fill dest even with empty extents.
        for (window, file_size) in [(8192..12288, 8192), (16384..20480, 8192), (0..4096, 0)] {
            let mut past_eof = vec![0xABu8; 4096];
            decompress_window(&header, &[], &[], window, file_size, &mut past_eof, &mut scratch)
                .unwrap();
            assert!(past_eof.iter().all(|&b| b == 0));
        }

        // Real `resolve_window` EOF shape: extents end exactly at `file_size` (< window.end).
        let eof_plain = pattern_bytes(0x77, 1904);
        let eof_header = CompressedWindowHeader::new(1, 1, true, 4096);
        let mut eof_dest = vec![0xCCu8; 4096];
        decompress_window(
            &eof_header,
            &[RawWindowExtent::plain(1904, 0)],
            &eof_plain,
            4096..8192,
            6000,
            &mut eof_dest,
            &mut scratch,
        )
        .unwrap();
        assert_eq!(&eof_dest[..1904], eof_plain.as_slice());
        assert!(eof_dest[1904..].iter().all(|&b| b == 0));

        // Shortfall before `file_size` when `file_size < logical_window.end` must fail.
        assert_eq!(
            decompress_window(
                &eof_header,
                &[RawWindowExtent::plain(1404, 0)],
                &eof_plain,
                4096..8192,
                6000,
                &mut eof_dest,
                &mut scratch,
            ),
            Err(ZmapError::InvalidWireFormat("extents did not cover requested logical window"))
        );
    }

    #[test]
    fn test_decompress_window_single_extent_spanning_both_ends_and_nonzero_start() {
        for zero_padding in [true, false] {
            // 1. Single Plain extent spanning BOTH before window.start and past window.end
            // (`offset_in_extent > 0` AND clipped tail), with non-zero `first_extent_logical_start`.
            let plain_data = pattern_bytes(0x11, 8192);
            let plain_header = CompressedWindowHeader::new(1, 1, zero_padding, 1000);
            let mut plain_dest = vec![0xCCu8; 4000];
            let mut scratch = Vec::new();
            decompress_window(
                &plain_header,
                &[RawWindowExtent::plain(8192, 0)],
                &plain_data,
                2500..6500,
                16384,
                &mut plain_dest,
                &mut scratch,
            )
            .unwrap();
            assert_eq!(plain_dest.as_slice(), &plain_data[1500..5500]);

            // 2. Single CompressedLz4 extent spanning BOTH before window.start and past window.end
            // (non-EOF), plus scratch growth from empty (4 KiB partial -> 8 KiB partial).
            let comp4_plain = pattern_bytes(0x22, 4096);
            let comp4_pcluster = make_lz4_pcluster(&comp4_plain, 4096, zero_padding);
            let comp8_plain = pattern_bytes(0x33, 8192);
            let comp8_pcluster = make_lz4_pcluster(&comp8_plain, 4096, zero_padding);

            let mut small_dest = vec![0xDDu8; 2000];
            decompress_window(
                &CompressedWindowHeader::new(1, 1, zero_padding, 4096),
                &[RawWindowExtent::compressed_lz4(4096, 0, comp4_pcluster.len() as u32)],
                &comp4_pcluster,
                5096..7096,
                16384,
                &mut small_dest,
                &mut scratch,
            )
            .unwrap();
            assert_eq!(small_dest.as_slice(), &comp4_plain[1000..3000]);

            let mut mid_dest = vec![0xEEu8; 4000];
            decompress_window(
                &CompressedWindowHeader::new(1, 1, zero_padding, 4096),
                &[RawWindowExtent::compressed_lz4(8192, 0, comp8_pcluster.len() as u32)],
                &comp8_pcluster,
                6000..10000,
                16384,
                &mut mid_dest,
                &mut scratch,
            )
            .unwrap();
            assert_eq!(mid_dest.as_slice(), &comp8_plain[1904..5904]);

            // 3. > 4 GiB 64-bit offsets with a preceding extent ending at exact `ext_end == cursor`
            // boundary (`<=` skip check).
            let base = 1u64 << 33;
            let header_64 = CompressedWindowHeader::new(1, 2, zero_padding, base);
            let mut dest_64 = vec![0xAAu8; 4096];
            decompress_window(
                &header_64,
                &[
                    RawWindowExtent::sparse(4096), // ends exactly at `base + 4096 == cursor`
                    RawWindowExtent::compressed_lz4(4096, 0, comp4_pcluster.len() as u32),
                ],
                &comp4_pcluster,
                (base + 4096)..(base + 8192),
                base + 16384,
                &mut dest_64,
                &mut scratch,
            )
            .unwrap();
            assert_eq!(dest_64, comp4_plain);
        }
    }

    #[test]
    fn test_decompress_window_all_zero_pcluster_and_truncated_lz4_rejected() {
        let mut scratch = Vec::new();
        let header_zp = CompressedWindowHeader::new(1, 1, true, 0);
        let header_no_zp = CompressedWindowHeader::new(1, 1, false, 0);
        let zeros = vec![0u8; 4096];
        let mut dest = vec![0u8; 4096];

        // All-zero pcluster must fail for both ZERO_PADDING=true and ZERO_PADDING=false.
        for header in [&header_zp, &header_no_zp] {
            assert_eq!(
                decompress_window(
                    header,
                    &[RawWindowExtent::compressed_lz4(4096, 0, 4096)],
                    &zeros,
                    0..4096,
                    4096,
                    &mut dest,
                    &mut scratch,
                ),
                Err(ZmapError::DecompressionFailed(lz4::Error::DecompressionFailed))
            );
        }

        // ZERO_PADDING=true with 0 leading zero bytes (`margin == 0`) succeeds.
        let exact_plain = pattern_bytes(0x66, 4096);
        let exact_compressed = lz4::compress(&exact_plain);
        assert_ne!(exact_compressed[0], 0);
        decompress_window(
            &header_zp,
            &[RawWindowExtent::compressed_lz4(4096, 0, exact_compressed.len() as u32)],
            &exact_compressed,
            0..4096,
            4096,
            &mut dest,
            &mut scratch,
        )
        .unwrap();
        assert_eq!(dest, exact_plain);

        // Under-expanding valid LZ4 stream (2048 B claimed as 4096 B) must fail on both direct-dest
        // and scratch paths for BOTH ZERO_PADDING=true (decompress_into) and ZERO_PADDING=false
        // (decompress_partial_into returning Ok(2048 < 4096)).
        let short_plain = pattern_bytes(0x55, 2048);
        let short_pcluster_zp = make_lz4_pcluster(&short_plain, 4096, true);
        let short_exact_no_zp = lz4::compress(&short_plain);
        let mut partial_dest = vec![0u8; 2048];
        for (header, buf) in [
            (&header_zp, short_pcluster_zp.as_slice()),
            (&header_no_zp, short_exact_no_zp.as_slice()),
        ] {
            assert_eq!(
                decompress_window(
                    header,
                    &[RawWindowExtent::compressed_lz4(4096, 0, buf.len() as u32)],
                    buf,
                    0..4096,
                    4096,
                    &mut dest,
                    &mut scratch,
                ),
                Err(ZmapError::DecompressionFailed(lz4::Error::DecompressionFailed))
            );
            assert_eq!(
                decompress_window(
                    header,
                    &[RawWindowExtent::compressed_lz4(4096, 0, buf.len() as u32)],
                    buf,
                    1024..3072,
                    4096,
                    &mut partial_dest,
                    &mut scratch,
                ),
                Err(ZmapError::DecompressionFailed(lz4::Error::DecompressionFailed))
            );
        }

        // Over-expanding valid LZ4 stream (8192 B claimed as 4096 B) with ZERO_PADDING=true must
        // fail on both direct-dest and scratch paths.
        let long_plain = pattern_bytes(0x88, 8192);
        let long_pcluster = make_lz4_pcluster(&long_plain, 4096, true);
        assert_eq!(
            decompress_window(
                &header_zp,
                &[RawWindowExtent::compressed_lz4(4096, 0, 4096)],
                &long_pcluster,
                0..4096,
                4096,
                &mut dest,
                &mut scratch,
            ),
            Err(ZmapError::DecompressionFailed(lz4::Error::DecompressionFailed))
        );
        assert_eq!(
            decompress_window(
                &header_zp,
                &[RawWindowExtent::compressed_lz4(4096, 0, 4096)],
                &long_pcluster,
                1024..3072,
                4096,
                &mut partial_dest,
                &mut scratch,
            ),
            Err(ZmapError::DecompressionFailed(lz4::Error::DecompressionFailed))
        );

        // Corrupt non-zero LZ4 payload with ZERO_PADDING=false.
        let corrupt = [0xFFu8; 64];
        assert_eq!(
            decompress_window(
                &header_no_zp,
                &[RawWindowExtent::compressed_lz4(4096, 0, 64)],
                &corrupt,
                0..4096,
                4096,
                &mut dest,
                &mut scratch,
            ),
            Err(ZmapError::DecompressionFailed(lz4::Error::DecompressionFailed))
        );
    }

    #[test]
    fn test_decompress_window_error_branches() {
        let mut dest = vec![0u8; 4096];
        let mut scratch = Vec::new();
        let runs = vec![0u8; 4096];

        // Unknown header flags.
        let mut bad_flags = CompressedWindowHeader::new(1, 1, false, 0);
        bad_flags.flags = LEU32::new(4);
        assert_eq!(
            decompress_window(
                &bad_flags,
                &[RawWindowExtent::sparse(4096)],
                &runs,
                0..4096,
                4096,
                &mut dest,
                &mut scratch,
            ),
            Err(ZmapError::InvalidWireFormat("unknown compressed window flags"))
        );

        let header = CompressedWindowHeader::new(1, 1, true, 0);

        // Inverted logical_window.
        #[allow(clippy::reversed_empty_ranges)]
        let inverted = 8192..4096;
        assert_eq!(
            decompress_window(
                &header,
                &[RawWindowExtent::sparse(4096)],
                &runs,
                inverted,
                8192,
                &mut [],
                &mut scratch,
            ),
            Err(ZmapError::InvalidWireFormat("inverted logical_window"))
        );

        // dest.len() != window length (both too short and too long).
        assert_eq!(
            decompress_window(
                &header,
                &[RawWindowExtent::sparse(4096)],
                &runs,
                0..4096,
                4096,
                &mut [0u8; 1024],
                &mut scratch,
            ),
            Err(ZmapError::InvalidWireFormat("dest length does not match logical_window"))
        );
        assert_eq!(
            decompress_window(
                &header,
                &[RawWindowExtent::sparse(4096)],
                &runs,
                0..4096,
                4096,
                &mut [0u8; 8192],
                &mut scratch,
            ),
            Err(ZmapError::InvalidWireFormat("dest length does not match logical_window"))
        );

        // first_extent_logical_start > logical_window.start.
        let late_start = CompressedWindowHeader::new(1, 1, true, 1024);
        assert_eq!(
            decompress_window(
                &late_start,
                &[RawWindowExtent::sparse(4096)],
                &runs,
                0..4096,
                4096,
                &mut dest,
                &mut scratch,
            ),
            Err(ZmapError::InvalidWireFormat(
                "first_extent_logical_start is after logical_window.start"
            ))
        );

        // Zero logical_len.
        assert_eq!(
            decompress_window(
                &header,
                &[RawWindowExtent::sparse(0)],
                &runs,
                0..4096,
                4096,
                &mut dest,
                &mut scratch,
            ),
            Err(ZmapError::InvalidWireFormat("zero logical_len in RawWindowExtent"))
        );

        // ext_start + ext_len overflow.
        let overflow_header = CompressedWindowHeader::new(1, 1, true, u64::MAX - 10);
        let mut tiny_dest = [0u8; 4];
        assert_eq!(
            decompress_window(
                &overflow_header,
                &[RawWindowExtent::sparse(4096)],
                &runs,
                (u64::MAX - 4)..u64::MAX,
                u64::MAX,
                &mut tiny_dest,
                &mut scratch,
            ),
            Err(ZmapError::Overflow)
        );

        // Malformed Sparse / Plain / CompressedLz4 extents & unknown kind.
        let mut decode_ext = |ext: RawWindowExtent| {
            decompress_window(&header, &[ext], &runs, 0..4096, 4096, &mut dest, &mut scratch)
        };
        let mut bad_sparse = RawWindowExtent::sparse(4096);
        bad_sparse.stored_len = LEU32::new(4);
        let mut bad_sparse_off = RawWindowExtent::sparse(4096);
        bad_sparse_off.data_offset = LEU32::new(4);
        let mut bad_plain = RawWindowExtent::plain(4096, 0);
        bad_plain.stored_len = LEU32::new(2048);
        let mut bad_kind = RawWindowExtent::sparse(4096);
        bad_kind.kind = 7;

        for (ext, expected) in [
            (
                bad_sparse,
                ZmapError::InvalidWireFormat(
                    "sparse extent has non-zero data_offset or stored_len",
                ),
            ),
            (
                bad_sparse_off,
                ZmapError::InvalidWireFormat(
                    "sparse extent has non-zero data_offset or stored_len",
                ),
            ),
            (
                bad_plain,
                ZmapError::InvalidWireFormat("plain extent stored_len does not match logical_len"),
            ),
            (RawWindowExtent::plain(4096, 1), ZmapError::ExtentOutOfBounds),
            (
                RawWindowExtent::compressed_lz4(4096, 0, 0),
                ZmapError::InvalidWireFormat(
                    "compressed extent has invalid stored_len or logical_len",
                ),
            ),
            (
                RawWindowExtent::compressed_lz4(MAX_COMPRESSED_EXTENT_LOGICAL_LEN + 1, 0, 4096),
                ZmapError::InvalidWireFormat(
                    "compressed extent has invalid stored_len or logical_len",
                ),
            ),
            (RawWindowExtent::compressed_lz4(4096, 16, 4096), ZmapError::ExtentOutOfBounds),
            (bad_kind, ZmapError::InvalidWireFormat("unknown RawWindowExtent kind")),
        ] {
            assert_eq!(decode_ext(ext), Err(expected));
        }

        for overflow_ext in [
            RawWindowExtent::plain(4096, u32::MAX - 10),
            RawWindowExtent::compressed_lz4(4096, u32::MAX - 10, 4096),
        ] {
            assert!(matches!(
                decode_ext(overflow_ext),
                Err(ZmapError::ExtentOutOfBounds | ZmapError::Overflow)
            ));
        }

        // Extents shorter than requested logical window (including empty slice).
        for short_extents in [&[][..], &[RawWindowExtent::sparse(2048)][..]] {
            assert_eq!(
                decompress_window(
                    &header,
                    short_extents,
                    &runs,
                    0..4096,
                    4096,
                    &mut dest,
                    &mut scratch,
                ),
                Err(ZmapError::InvalidWireFormat("extents did not cover requested logical window"))
            );
        }
    }

    #[test]
    fn test_end_to_end_spec_resolve_wire_decompress() {
        let block_size = 4096usize;
        let zmap_offset = 4096usize;

        for zero_padding in [true, false] {
            // 4-cluster (16 KiB) file:
            //   lcn 0..2 (0..8192):      CompressedLz4 (8 KiB -> 1 pcluster at block 4)
            //   lcn 2    (8192..12288):  Sparse
            //   lcn 3    (12288..16384): Plain (at block 5)
            let comp_plain = pattern_bytes(0x91, 8192);
            let comp_pcluster = make_lz4_pcluster(&comp_plain, block_size, zero_padding);
            let plain_block = pattern_bytes(0xA2, block_size);

            let mut parent = vec![0u8; 8 * block_size];
            let entries = [
                LClusterIndex {
                    advisory_flags: LEU16::new(1), // Head1 (compressed)
                    extent_start_offset: LEU16::new(0),
                    data_union: 4u32.to_le_bytes(),
                },
                LClusterIndex {
                    advisory_flags: LEU16::new(2), // NonHead (delta0 = 1)
                    extent_start_offset: LEU16::new(0),
                    data_union: [1, 0, 0, 0],
                },
                LClusterIndex {
                    advisory_flags: LEU16::new(0), // Sparse (block_addr = 0)
                    extent_start_offset: LEU16::new(0),
                    data_union: 0u32.to_le_bytes(),
                },
                LClusterIndex {
                    advisory_flags: LEU16::new(0), // Plain (block 5)
                    extent_start_offset: LEU16::new(0),
                    data_union: 5u32.to_le_bytes(),
                },
            ];
            for (idx, entry) in entries.iter().enumerate() {
                let off = zmap_offset + idx * 8;
                parent[off..off + 8].copy_from_slice(entry.as_bytes());
            }
            parent[4 * block_size..5 * block_size].copy_from_slice(&comp_pcluster);
            parent[5 * block_size..6 * block_size].copy_from_slice(&plain_block);

            let spec = ErofsZmapSpec {
                image_offset: 0,
                zmap_offset: zmap_offset as u64,
                zmap_length: (entries.len() * 8) as u32,
                file_size: (4 * block_size) as u64,
                block_size: block_size as u32,
                layout: ZmapLayout::Full,
                zero_padding,
            };
            spec.validate(parent.len() as u64).unwrap();

            // Window 4096..14336 starts halfway into the 8 KiB compressed extent and ends halfway
            // into the 4 KiB plain extent.
            let window = 4096u64..14336u64;
            let resolved = spec
                .resolve_window(parent.as_slice(), window.clone(), parent.len() as u64)
                .unwrap();

            let mut runs = Vec::new();
            let mut runs_bytes = Vec::new();
            let mut wire_extents = Vec::new();
            for ext in &resolved {
                match ext.kind {
                    ResolvedExtentKind::Sparse => {
                        wire_extents.push(RawWindowExtent::sparse(ext.logical_len));
                    }
                    ResolvedExtentKind::Plain { parent_offset } => {
                        let data_offset = runs_bytes.len() as u32;
                        let po = parent_offset as usize;
                        runs.push(RawParentRun::new(parent_offset, ext.logical_len));
                        runs_bytes.extend_from_slice(&parent[po..po + ext.logical_len as usize]);
                        wire_extents.push(RawWindowExtent::plain(ext.logical_len, data_offset));
                    }
                    ResolvedExtentKind::CompressedLz4 { parent_offset, stored_len } => {
                        let data_offset = runs_bytes.len() as u32;
                        let po = parent_offset as usize;
                        runs.push(RawParentRun::new(parent_offset, stored_len));
                        runs_bytes.extend_from_slice(&parent[po..po + stored_len as usize]);
                        wire_extents.push(RawWindowExtent::compressed_lz4(
                            ext.logical_len,
                            data_offset,
                            stored_len,
                        ));
                    }
                }
            }

            let header = CompressedWindowHeader::new(
                runs.len() as u16,
                wire_extents.len() as u16,
                spec.zero_padding,
                resolved[0].logical_start,
            );
            let mut meta_page = [0u8; METADATA_PAGE_SIZE];
            encode_window_metadata(&header, &runs, &wire_extents, &mut meta_page).unwrap();
            let (dec_header, _dec_runs, dec_extents) = decode_window_metadata(&meta_page).unwrap();

            let mut dest = vec![0xBBu8; (window.end - window.start) as usize];
            let mut scratch = vec![0xAAu8; 16384];
            decompress_window(
                &dec_header,
                dec_extents,
                &runs_bytes,
                window,
                spec.file_size,
                &mut dest,
                &mut scratch,
            )
            .unwrap();
            // Existing larger scratch capacity/len is retained without shrinking.
            assert_eq!(scratch.len(), 16384);

            let mut expected = Vec::new();
            expected.extend_from_slice(&comp_plain[4096..8192]);
            expected.extend_from_slice(&vec![0u8; 4096]);
            expected.extend_from_slice(&plain_block[..2048]);
            assert_eq!(dest, expected);
        }
    }

    #[test]
    fn test_decompress_window_custom_scratch() {
        struct FixedScratch<const N: usize> {
            buf: [u8; N],
            calls: usize,
            max_requested: usize,
        }

        impl<const N: usize> DecompressScratch for FixedScratch<N> {
            fn as_mut_slice(&mut self, len: usize) -> Result<&mut [u8], ZmapError> {
                self.calls += 1;
                self.max_requested = self.max_requested.max(len);
                if len > N {
                    return Err(ZmapError::InvalidWireFormat("fixed scratch overflow"));
                }
                Ok(&mut self.buf[..len])
            }
        }

        let plain = pattern_bytes(0x55, 8192);
        let pcluster = make_lz4_pcluster(&plain, 4096, true);
        let extents = [RawWindowExtent::compressed_lz4(8192, 0, 4096)];
        let header = CompressedWindowHeader::new(1, 1, true, 0);

        // Full-extent decompression must never invoke `DecompressScratch`.
        let mut dest_full = vec![0u8; 8192];
        let mut zero_scratch = FixedScratch::<0> { buf: [], calls: 0, max_requested: 0 };
        decompress_window(
            &header,
            &extents,
            &pcluster,
            0..8192,
            8192,
            &mut dest_full,
            &mut zero_scratch,
        )
        .unwrap();
        assert_eq!(dest_full, plain);
        assert_eq!(zero_scratch.calls, 0);

        // Partial window uses the custom scratch without heap allocation.
        let mut dest_partial = vec![0u8; 4096];
        let mut ok_scratch = FixedScratch::<8192> { buf: [0u8; 8192], calls: 0, max_requested: 0 };
        decompress_window(
            &header,
            &extents,
            &pcluster,
            4096..8192,
            8192,
            &mut dest_partial,
            &mut ok_scratch,
        )
        .unwrap();
        assert_eq!(dest_partial, plain[4096..8192]);
        assert_eq!(ok_scratch.calls, 1);
        assert_eq!(ok_scratch.max_requested, 8192);

        // Undersized custom scratch propagates its error cleanly.
        let mut small_scratch =
            FixedScratch::<4096> { buf: [0u8; 4096], calls: 0, max_requested: 0 };
        assert_eq!(
            decompress_window(
                &header,
                &extents,
                &pcluster,
                4096..8192,
                8192,
                &mut dest_partial,
                &mut small_scratch,
            ),
            Err(ZmapError::InvalidWireFormat("fixed scratch overflow"))
        );

        // A buggy `DecompressScratch` returning a too-short slice is rejected cleanly.
        struct TooShortScratch([u8; 16]);
        impl DecompressScratch for TooShortScratch {
            fn as_mut_slice(&mut self, _len: usize) -> Result<&mut [u8], ZmapError> {
                Ok(&mut self.0)
            }
        }
        let mut short_scratch = TooShortScratch([0u8; 16]);
        assert_eq!(
            decompress_window(
                &header,
                &extents,
                &pcluster,
                4096..8192,
                8192,
                &mut dest_partial,
                &mut short_scratch,
            ),
            Err(ZmapError::InvalidWireFormat(
                "scratch buffer shorter than compressed extent logical_len"
            ))
        );
    }

    #[test]
    fn test_decompress_window_without_zero_padding_does_not_leak_stale_bytes() {
        // Construct a valid LZ4 prefix that expands to 4092 bytes (`4096 - 4`, within
        // `MATCH_SAFEGUARD_DISTANCE` of the 4096-byte output), followed by `0x00, 0x00, 0x00`
        // (0 literals + 4-byte match with `offset == 0`). With `zero_padding = false`,
        // `LZ4_decompress_safe_partial` hits its safeguard overlap copy with `match == op`, so
        // `decompress_window` must zero the output slice first to prevent leaking stale bytes
        // from reused destination or scratch buffers.
        let mut pcluster = vec![0u8; 4096];
        // Sequence 1: 1 literal (`0x33`) + match of length 4091 at offset 1 (1 + 4091 = 4092B).
        let mut pos = 0;
        pcluster[pos] = 0x1f; // 1 literal, match length >= 19
        pos += 1;
        pcluster[pos] = 0x33;
        pos += 1;
        pcluster[pos..pos + 2].copy_from_slice(&1u16.to_le_bytes()); // offset = 1
        pos += 2;
        let mut rem = 4091usize - 19; // extra match length bytes
        while rem >= 255 {
            pcluster[pos] = 255;
            pos += 1;
            rem -= 255;
        }
        pcluster[pos] = rem as u8;
        // Remaining bytes in `pcluster` are 0x00 (sequence 2: token=0x00, offset=0 -> 4B match).

        let header = CompressedWindowHeader::new(1, 1, false, 0);
        let extents = [RawWindowExtent::compressed_lz4(4096, 0, pcluster.len() as u32)];

        // Direct-into-dest path with pre-poisoned `dest`: no stale `0xAA` bytes may survive.
        let mut dest = vec![0xAAu8; 4096];
        let mut scratch = Vec::new();
        decompress_window(&header, &extents, &pcluster, 0..4096, 4096, &mut dest, &mut scratch)
            .unwrap();
        assert_eq!(&dest[..4092], &vec![0x33u8; 4092][..]);
        assert_eq!(&dest[4092..], &[0u8; 4]);

        // Partial-window scratch path with pre-poisoned `scratch`: no stale `0xBB` bytes may leak.
        let mut partial_dest = vec![0xCCu8; 2048];
        let mut poisoned_scratch = vec![0xBBu8; 4096];
        decompress_window(
            &header,
            &extents,
            &pcluster,
            2048..4096,
            4096,
            &mut partial_dest,
            &mut poisoned_scratch,
        )
        .unwrap();
        assert_eq!(&partial_dest[..2044], &vec![0x33u8; 2044][..]);
        assert_eq!(&partial_dest[2044..], &[0u8; 4]);
    }
}
