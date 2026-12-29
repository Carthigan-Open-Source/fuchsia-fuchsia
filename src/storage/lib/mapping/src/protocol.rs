// Copyright 2026 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

//! This module defines the communication protocol over the VMOs shared between the filesystem
//! (Fxfs), the block driver (`block_server`), and an optional external verifier (e.g.,
//! `pkg-cache`). Depending on the session mode passed to
//! `fuchsia.storage.block/Mapper.OpenSession`, one or two VMOs are used:
//!
//! 1. **Mapping Queue (`RawMappingCommand` + [`MappingPayload`])**:
//!    Direction: Filesystem (Fxfs) -> Driver
//!    Purpose: Informs the driver of where a file's data and optional metadata extents reside on
//!    the storage device (plus an optional encryption key). When the driver receives a page fault
//!    from the kernel for a specific `key`, it consults this mapping to read the required blocks.
//!    In direct pager sessions (such as encrypted regular files and [`MappingPayload::Fsverity`]),
//!    only this queue is used: the driver decrypts and/or verifies blocks in-process and supplies
//!    pages directly to the kernel pager (`zx_pager_supply_pages`).
//!
//!    Each fixed-size [`RawMappingCommand`] slot carries `key` inline: `CloseBlob` needs no
//!    payload allocation, while mapping registrations point to a [`MappingPayload`] serialized
//!    into the VMO payload region via `fxfs_serialization`.
//!
//! 2. **Delivery Queue (`RawDeliveryCommand`)** *(external-verifier sessions only)*:
//!    Direction: Driver -> Client/Verifier (e.g., `pkg-cache`, which also acts as the Pager)
//!    Purpose: After the driver reads (and decompresses) the requested blocks, it writes the
//!    data into the delivery queue VMO and sends a delivery command. The verifier receives this
//!    command, cryptographically verifies the payload against the Merkle tree, and then supplies
//!    it to the kernel pager (`zx_pager_supply_pages`). The blob's Merkle leaf data is also
//!    transported via the delivery queue when the driver fetches and caches the metadata.

use crate::Extents;
use anyhow::{Error, anyhow, bail};
use delivery_blob::{MAX_BLOB_SIZE, expected_merkle_leaf_bytes};
use fxfs_crypto::{FXFS_XTS_KEY_SIZE, XtsKey};
use fxfs_serialization::{FxfsSerialization, Reader as _, deserialize_from, serialize_into};
use std::fmt::{self, Debug, Formatter};
use vmo_fifo::{AsyncSender, Message, SyncSender};
use zerocopy::{FromBytes, Immutable, IntoBytes, KnownLayout};

/// Ring-buffer opcode for closing a mapped file (`key` inline, no payload allocation).
pub const MAPPING_SLOT_CLOSE: u32 = 1;

/// Ring-buffer opcode for a serialized [`MappingPayload`] stored in the VMO payload region.
pub const MAPPING_SLOT_PAYLOAD: u32 = 2;

/// Size of the encryption key in bytes (512 bits for two-key AES-256-XTS).
pub const ENCRYPTION_KEY_SIZE: usize = FXFS_XTS_KEY_SIZE;

// The `vmo-fifo` divides the VMO into two regions: a fixed-size command slots region, and a
// dynamically allocated payload region where serialized `MappingPayload` values are written.
//
// The following is the layout for a 512KB VMO with 256 capacity:
// [ Headers (64B) | Command Slots: 256 * 24B = 6,144B | .. Padding to 8KB .. | Payload (504KB) ]
// Note: Each command slot takes 24 bytes for `RawMappingCommand`.
pub const MAPPING_VMO_SIZE: u64 = 512 * 1024;

// Maximum number of in-flight mapping commands in the ring buffer.
pub const PENDING_COMMANDS_CAPACITY: u32 = 256;

/// Fixed-size command slot stored in the `vmo-fifo` ring buffer.
///
/// [`MAPPING_SLOT_CLOSE`] carries `key` inline so file unregistration never requires a payload
/// allocation and cannot block when the payload region is full.
/// [`MAPPING_SLOT_PAYLOAD`] carries `key` alongside `[offset .. offset + length)` in the VMO
/// payload region holding a serialized [`MappingPayload`]; carrying `key` in the slot ensures the
/// driver can still fail pending readers on `key` if payload decoding fails or the range is out of
/// bounds.
#[derive(FromBytes, IntoBytes, KnownLayout, Immutable, Copy, Clone, Debug, PartialEq, Eq)]
#[repr(C)]
pub struct RawMappingCommand {
    pub opcode: u32,
    pub offset: u32,
    pub length: u32,
    pub reserved: u32,
    pub key: u64,
}

const _: () = assert!(std::mem::size_of::<RawMappingCommand>() == 24);

impl RawMappingCommand {
    /// Creates a close command slot for `key` (requires no payload allocation).
    pub const fn close(key: u64) -> Self {
        Self { opcode: MAPPING_SLOT_CLOSE, offset: 0, length: 0, reserved: 0, key }
    }

    /// Creates a payload command slot for `key` referencing `[offset .. offset + length)` in the
    /// VMO payload region.
    pub const fn payload(key: u64, offset: u32, length: u32) -> Self {
        Self { opcode: MAPPING_SLOT_PAYLOAD, offset, length, reserved: 0, key }
    }
}

/// 64-byte raw AES-256-XTS encryption key (`data_key || tweak_key`), zeroized on drop and redacted
/// in [`Debug`] output.
#[derive(Clone, PartialEq, Eq, FxfsSerialization)]
pub struct RawEncryptionKey([u8; ENCRYPTION_KEY_SIZE]);

impl RawEncryptionKey {
    /// Creates a new `RawEncryptionKey` from raw key bytes.
    pub const fn new(bytes: [u8; ENCRYPTION_KEY_SIZE]) -> Self {
        Self(bytes)
    }

    /// Returns the underlying raw key bytes.
    pub fn as_bytes(&self) -> &[u8; ENCRYPTION_KEY_SIZE] {
        &self.0
    }
}

impl From<&XtsKey> for RawEncryptionKey {
    fn from(key: &XtsKey) -> Self {
        Self(*key.as_bytes())
    }
}

impl Drop for RawEncryptionKey {
    fn drop(&mut self) {
        self.0.fill(0);
        std::hint::black_box(&mut self.0);
    }
}

impl Debug for RawEncryptionKey {
    fn fmt(&self, f: &mut Formatter<'_>) -> fmt::Result {
        f.write_str("RawEncryptionKey(<redacted>)")
    }
}

/// Serialized payload for a [`MAPPING_SLOT_PAYLOAD`] command.
///
/// Parameterized by the extent container type `E` so producers can serialize borrowed
/// [`crate::ExtentsRef`] views with zero heap allocations while consumers decode directly into
/// owned [`Extents`].
#[derive(Clone, Debug, PartialEq, Eq, FxfsSerialization)]
pub enum MappingPayload<E = Extents> {
    /// Extent mappings for an unencrypted blob, file, or partition.
    Blob {
        /// Total stored size of the file's data (compressed size if compressed, or byte size).
        stored_size: u64,
        /// Uncompressed logical byte size of the file (equals `stored_size` if uncompressed).
        uncompressed_size: u64,
        /// File data extents on the underlying storage device.
        data_extents: E,
        /// Merkle tree / blob metadata extents on the underlying storage device.
        metadata_extents: E,
    },
    /// Extent mappings for a software-encrypted regular file.
    Encrypted {
        /// 64-byte AES-256-XTS encryption key.
        ///
        /// Must remain the first field so [`MappingCommand::decode`] scrubs only the 64-byte key
        /// at a fixed byte offset (`ENCRYPTED_KEY_OFFSET`) without zeroing full pages on large
        /// payloads.
        raw_key: RawEncryptionKey,
        /// Logical byte size of the file (stored uncompressed).
        stored_size: u64,
        /// File data extents on the underlying storage device.
        data_extents: E,
    },
    /// Extent mappings for an fsverity-enabled file.
    Fsverity {
        /// Optional 64-byte software encryption key.
        ///
        /// Must remain the first field so [`MappingCommand::decode`] scrubs only the 64-byte key
        /// at a fixed byte offset (`FSVERITY_KEY_OFFSET`) without zeroing full pages on large
        /// payloads.
        raw_key: Option<RawEncryptionKey>,
        /// Logical byte size of the file (fsverity files are stored uncompressed; must match the
        /// `file_size` recorded in the on-disk fsverity descriptor).
        stored_size: u64,
        /// File data extents on the underlying storage device.
        data_extents: E,
        /// Fsverity Merkle metadata extents (`AttributeId::FSVERITY_MERKLE`) on the underlying
        /// storage device.
        metadata_extents: E,
    },
    /// Extent mappings for a child file mapped over `parent_key` in the parent session.
    Child {
        /// Key of the backing parent file in the parent session.
        parent_key: u64,
        /// Logical byte size of the child file.
        stored_size: u64,
        /// Child file data extents relative to offset 0 in `parent_key`.
        data_extents: E,
    },
    /// Compressed EROFS child file mapped over `parent_key` in the parent session.
    ChildCompressed {
        /// Key of the backing parent file in the parent session.
        parent_key: u64,
        /// Logical uncompressed byte size of the child file.
        stored_size: u64,
        /// Byte offset in the backing parent file where the EROFS image begins (`fsoffset`).
        image_offset: u64,
        /// Byte offset in the backing parent file where the inode's zmap index table starts.
        zmap_offset: u64,
        /// Exact byte length of the inode's zmap index table.
        zmap_length: u32,
        /// EROFS block size in bytes (power of two in `512..=4096`).
        block_size: u32,
        /// Wire encoding of [`erofs_zmap::ZmapLayout`].
        layout: u8,
        /// Whether `EROFS_FEATURE_INCOMPAT_ZERO_PADDING` is set in the EROFS superblock.
        zero_padding: bool,
    },
}

/// Variant discriminant tags emitted by `#[derive(FxfsSerialization)]` for [`MappingPayload`].
const ENCRYPTED_VARIANT_TAG: u8 = 1;
const FSVERITY_VARIANT_TAG: u8 = 2;
const OPTION_SOME_TAG: u8 = 1;

/// Byte offset of `raw_key` within a serialized [`MappingPayload::Encrypted`] payload (after the
/// 1-byte enum discriminant).
const ENCRYPTED_KEY_OFFSET: u32 = 1;

/// Byte offset of `raw_key` within a serialized [`MappingPayload::Fsverity`] payload when
/// `raw_key` is `Some` (after the 1-byte enum discriminant and 1-byte `Option::Some` tag).
const FSVERITY_KEY_OFFSET: u32 = 2;

/// Returns `(offset_in_payload, len)` of any raw software encryption key bytes in a serialized
/// [`MappingPayload`] buffer based on its leading discriminant/option bytes. Works even when
/// trailing fields are truncated or corrupt so error paths still scrub key material.
fn secret_key_range_from_header(header: &[u8], payload_len: u32) -> Option<(u32, u32)> {
    let key_offset = match header {
        [ENCRYPTED_VARIANT_TAG, ..] => ENCRYPTED_KEY_OFFSET,
        [FSVERITY_VARIANT_TAG, OPTION_SOME_TAG, ..] => FSVERITY_KEY_OFFSET,
        _ => return None,
    };
    let len = payload_len.saturating_sub(key_offset).min(ENCRYPTION_KEY_SIZE as u32);
    (len > 0).then_some((key_offset, len))
}

const _: () = assert!(MappingPayload::<Extents>::SERIALIZED_SIZE_BOUNDS.min() > 0);
const _: () = assert!(ENCRYPTION_KEY_SIZE < 4096);

impl<E: FxfsSerialization> MappingPayload<E> {
    /// Returns the exact serialized byte length of `self`.
    pub fn encoded_len(&self) -> u64 {
        self.serialized_size()
    }

    /// Returns the byte offset of the 64-byte raw software encryption key within the serialized
    /// payload, if this payload carries one.
    pub fn secret_key_offset(&self) -> Option<u32> {
        match self {
            Self::Encrypted { .. } => Some(ENCRYPTED_KEY_OFFSET),
            Self::Fsverity { raw_key: Some(_), .. } => Some(FSVERITY_KEY_OFFSET),
            Self::Blob { .. }
            | Self::Fsverity { raw_key: None, .. }
            | Self::Child { .. }
            | Self::ChildCompressed { .. } => None,
        }
    }

    /// Serializes `self` into `sender`'s payload region and commits the mapping command for `key`.
    pub fn send_sync(
        &self,
        sender: &mut SyncSender<RawMappingCommand>,
        key: u64,
    ) -> Result<(), Error> {
        let size = usize::try_from(self.encoded_len())
            .map_err(|_| anyhow!("Mapping payload size overflows usize"))?;
        let len = u32::try_from(size).map_err(|_| anyhow!("Mapping payload size exceeds u32"))?;
        let mut payload = sender.reserve_payload(size)?;
        let offset = payload.offset();
        serialize_into(self, payload.data().subslice_mut(0..size))?;
        payload.commit(RawMappingCommand::payload(key, offset, len))?;
        Ok(())
    }

    /// Serializes `self` into `sender`'s payload region and commits the mapping command for `key`,
    /// returning the committed FIFO slot index.
    pub async fn send_async(
        &self,
        sender: &mut AsyncSender<RawMappingCommand>,
        key: u64,
    ) -> Result<u64, Error> {
        let size = usize::try_from(self.encoded_len())
            .map_err(|_| anyhow!("Mapping payload size overflows usize"))?;
        let len = u32::try_from(size).map_err(|_| anyhow!("Mapping payload size exceeds u32"))?;
        let mut payload = sender.reserve_payload(size).await?;
        let offset = payload.offset();
        serialize_into(self, payload.data().subslice_mut(0..size))?;
        Ok(payload.commit(RawMappingCommand::payload(key, offset, len)).await?)
    }
}

impl MappingPayload {
    /// Creates a [`MappingPayload::ChildCompressed`] payload from `parent_key` and `spec`.
    pub fn child_compressed(parent_key: u64, spec: &erofs_zmap::ErofsZmapSpec) -> Self {
        Self::ChildCompressed {
            parent_key,
            stored_size: spec.file_size,
            image_offset: spec.image_offset,
            zmap_offset: spec.zmap_offset,
            zmap_length: spec.zmap_length,
            block_size: spec.block_size,
            layout: spec.layout as u8,
            zero_padding: spec.zero_padding,
        }
    }
}

/// Decoded mapping queue command.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum MappingCommand {
    /// Informs the driver that a mapped file (blob, encrypted file, or fsverity file) is closed
    /// and its mappings can be discarded.
    CloseBlob {
        /// Session-unique identifier for the file.
        key: u64,
    },
    /// Informs the driver of extent mappings for `key`.
    Payload {
        /// Session-unique identifier for the file.
        key: u64,
        /// Deserialized mapping payload.
        payload: MappingPayload,
    },
}

impl MappingCommand {
    /// Decodes a [`RawMappingCommand`] slot and, for [`MAPPING_SLOT_PAYLOAD`], deserializes its
    /// [`MappingPayload`] from `msg`'s payload region.
    ///
    /// Automatically scrubs the VMO payload range after decoding any payload carrying a raw
    /// software encryption key.
    pub fn decode(msg: &Message<'_, RawMappingCommand>) -> Result<Self, Error> {
        let raw = **msg;
        if raw.reserved != 0 {
            bail!("Non-zero reserved field in RawMappingCommand: {:#x}", raw.reserved);
        }
        match raw.opcode {
            MAPPING_SLOT_CLOSE => {
                if raw.offset != 0 || raw.length != 0 {
                    bail!(
                        "CloseBlob command cannot specify payload range (offset={}, length={})",
                        raw.offset,
                        raw.length
                    );
                }
                Ok(Self::CloseBlob { key: raw.key })
            }
            MAPPING_SLOT_PAYLOAD => {
                if raw.length == 0 {
                    bail!("Mapping payload command cannot have zero length");
                }
                let (decode_result, scrub_range) = {
                    let mut slice = msg
                        .try_payload_slice(raw.offset, raw.length)
                        .ok_or_else(|| anyhow!("Mapping payload slice is out of bounds"))?;
                    let mut header = [0u8; 2];
                    let header_len = header.len().min(slice.len());
                    slice.subslice(0..header_len).copy_to_slice(&mut header[..header_len]);
                    let scrub_range =
                        secret_key_range_from_header(&header[..header_len], raw.length);
                    let result = deserialize_from::<MappingPayload, _>(&mut slice)
                        .map(|payload| (payload, slice.remaining()))
                        .map_err(|e| anyhow!("Failed to deserialize mapping payload: {e}"));
                    (result, scrub_range)
                };
                let scrub_result = if let Some((key_offset, key_len)) = scrub_range {
                    raw.offset
                        .checked_add(key_offset)
                        .ok_or_else(|| anyhow!("Overflow calculating encryption key VMO offset"))
                        .and_then(|vmo_key_offset| {
                            msg.zero_payload_range(vmo_key_offset, key_len).map_err(|status| {
                                anyhow!("Failed to zero secret mapping payload key: {status}")
                            })
                        })
                } else {
                    Ok(())
                };
                let (payload, remaining) = decode_result?;
                debug_assert_eq!(
                    payload.secret_key_offset().map(|off| (off, ENCRYPTION_KEY_SIZE as u32)),
                    scrub_range
                );
                scrub_result?;
                if remaining != 0 {
                    bail!("Unexpected {remaining} trailing bytes in mapping payload");
                }
                Ok(Self::Payload { key: raw.key, payload })
            }
            other => bail!("Unknown mapping slot opcode: {other}"),
        }
    }
}

pub const DELIVERY_DATA_COMMAND: u32 = 1;
pub const DELIVERY_REGISTER_BLOB_COMMAND: u32 = 2;
pub const DELIVERY_CHILD_DATA_COMMAND: u32 = 3;
pub const DELIVERY_CHILD_INLINE_TAIL_COMMAND: u32 = 4;
pub const DELIVERY_FAIL_BLOB_COMMAND: u32 = 5;
pub const DELIVERY_FAIL_RANGE_COMMAND: u32 = 6;
pub const DELIVERY_CHILD_COMPRESSED_DATA_COMMAND: u32 = 7;

// The Delivery Queue ring buffer holds `RawDeliveryCommand` structures, which are 64 bytes each
// (aligned to a 64-byte cache line). With a 16 MiB (16,777,216 bytes) VMO and a capacity of 256
// pending delivery commands, the struct sizes and capacities align the payload naturally to a
// 4 KiB hardware page boundary for zero-copy kernel transfers:
//
// Offsets: 0        64            16,448                  20,480                         16,777,216
// Layout:  | Header |  Cmd Slots  |  Padding to 4KB page  | Payload (Data & Merkle leaves)        |
// Sizes:   |  64 B  |  16,384 B   |       4,032 B         |         16,756,736 B                  |
//
// Payload slices are variable-sized (`RegisterBlob` leaf hashes, or page-aligned `Data` chunks up
// to the blob's `read_alignment`). At 16 MiB, the 16,756,736 B payload region holds an average of
// ~64 KiB per command when all 256 slots are occupied (or up to 127 full 128 KiB
// `TARGET_READ_AHEAD_SIZE` chunks), and the power-of-two `BuddyAllocator` allows a single
// contiguous allocation up to 8 MiB, which holds the Merkle leaves for blobs up to
// `delivery_blob::MAX_BLOB_SIZE` (2 GiB uncompressed at 8 KiB Merkle blocks and 32 B SHA-256
// leaves).
pub const DELIVERY_VMO_SIZE: u64 = 16 * 1024 * 1024;
pub const PENDING_DELIVERY_COMMANDS_CAPACITY: u32 = 256;

/// A command packet used by the driver to deliver merkle leaves and data chunks for verification.
#[derive(FromBytes, IntoBytes, KnownLayout, Immutable, Copy, Clone, Debug, Default, PartialEq)]
#[repr(C, align(64))]
pub struct RawDeliveryCommand {
    pub opcode: u32,
    /// For `DELIVERY_REGISTER_BLOB_COMMAND`, the blob's verification alignment in bytes.
    /// For `DELIVERY_CHILD_DATA_COMMAND`, reused to store `in_chunk_offset`.
    pub read_alignment: u32,
    pub key: u64,
    pub target_offset: u64,
    pub length: u32,
    pub offset: u32,
    /// Used by child delivery commands to specify the target slice in the child VMO.
    pub child_target_offset: u64,
    pub child_length: u32,
    /// For `DELIVERY_FAIL_BLOB_COMMAND` and `DELIVERY_FAIL_RANGE_COMMAND`, the raw `zx_status_t`
    /// describing the failure.
    pub status: i32,

    /// Optional Fuchsia trace flow ID (`0` when unset) linking driver delivery to verification.
    pub trace_flow_id: u64,
    pub padding: [u32; 2],
}

const _: () = assert!(std::mem::size_of::<RawDeliveryCommand>() == 64);

const _: () = {
    // Match `vmo-fifo`'s header + command slot layout, aligned up to the largest supported page
    // size so a `BuddyAllocator` block covering `MAX_BLOB_SIZE`'s Merkle leaves always fits.
    const MAX_PAGE_SIZE: u64 = 64 * 1024;
    const HEADER_SIZE: u64 = 64;
    const QUEUE_BYTES: u64 = HEADER_SIZE
        + PENDING_DELIVERY_COMMANDS_CAPACITY as u64
            * std::mem::size_of::<RawDeliveryCommand>() as u64;
    const MAX_PAYLOAD_OFFSET: u64 = QUEUE_BYTES.next_multiple_of(MAX_PAGE_SIZE);
    const MIN_PAYLOAD_SIZE: u64 = DELIVERY_VMO_SIZE - MAX_PAYLOAD_OFFSET;
    const MAX_LEAF_BYTES: u64 = expected_merkle_leaf_bytes(MAX_BLOB_SIZE);
    assert!(MAX_LEAF_BYTES.next_power_of_two() <= MIN_PAYLOAD_SIZE);
};

impl RawDeliveryCommand {
    /// Attaches a Fuchsia trace flow ID to `self`.
    pub fn with_trace_flow_id(mut self, trace_flow_id: u64) -> Self {
        self.trace_flow_id = trace_flow_id;
        self
    }
}

#[derive(Copy, Clone, Debug, PartialEq)]
pub enum DeliveryCommand {
    /// Informs the verifier that data has been read and decompressed into the delivery queue VMO,
    /// ready for verification.
    Data {
        /// Identifies the blob.
        key: u64,
        /// The logical byte offset of this data chunk in the target VMO.
        target_offset: u64,
        /// The length of the data chunk in bytes. Must be a multiple of the verifier's read size
        /// (or page-aligned for the final chunk of the blob).
        length: u32,
        /// The offset in this delivery queue where this data chunk resides.
        offset: u32,
    },
    /// Informs the verifier that the blob's Merkle tree metadata has been transferred to the queue.
    RegisterBlob {
        /// Identifies the blob.
        key: u64,
        /// The offset in this delivery queue where the Merkle leaves reside.
        offset: u32,
        /// The length of the Merkle leaf data in bytes.
        length: u32,
        /// Byte alignment of non-final chunks delivered for this file (a non-zero multiple of the
        /// 8 KiB Merkle leaf size).
        read_alignment: u32,
    },
    /// Informs the verifier that a parent blob chunk has been read and decompressed into the
    /// delivery queue VMO to service a page fault on a child file mapped over that blob.
    ///
    /// When `length > 0`, the verifier first verifies `[offset .. offset + length]` against the
    /// parent blob's Merkle tree at `parent_offset` and supplies `child_length` bytes from
    /// `in_chunk_offset` to `child_key` at `child_target_offset`.
    /// When `length == 0`, the child range is sparse and the verifier supplies `child_length` zero
    /// bytes to `child_key` at `child_target_offset`.
    ChildData {
        /// The `verification_alignment`-aligned byte offset of the chunk in the parent blob.
        parent_offset: u64,
        /// The byte offset in the delivery queue VMO where the parent blob chunk resides.
        offset: u32,
        /// The byte length of the parent blob chunk in the delivery queue VMO (0 if sparse).
        length: u32,
        /// Identifies the child VMO (and its associated parent blob in the verifier).
        child_key: u64,
        /// The page-aligned logical byte offset in the child VMO where pages should be supplied.
        child_target_offset: u64,
        /// Page-aligned byte offset within the verified parent chunk `[0..length)` where the child
        /// data starts.
        in_chunk_offset: u32,
        /// Page-aligned byte length to supply to the child VMO.
        child_length: u32,
    },
    /// Header-only command informing the verifier to supply a single inline-tail page to a child
    /// VMO by reading `tail_length` bytes directly from the verified parent VMO at
    /// `parent_byte_offset`.
    ChildInlineTail {
        /// Unaligned byte offset in the parent blob where the inline tail begins.
        parent_byte_offset: u64,
        /// Identifies the child VMO (and its associated parent blob in the verifier).
        child_key: u64,
        /// Page-aligned logical byte offset of the tail page in the child VMO.
        child_target_offset: u64,
        /// Number of valid inline-tail bytes to copy (`0..=4096`).
        tail_length: u32,
    },
    /// Header-only command informing the verifier that loading metadata for `key` failed with
    /// `status`.
    FailBlob {
        /// Identifies the blob or child VMO.
        key: u64,
        /// Non-OK status describing the failure.
        status: zx::Status,
    },
    /// Header-only command informing the verifier that reading or decompressing
    /// `[target_offset .. target_offset + length)` for `key` failed with `status`.
    ///
    /// Unlike [`DeliveryCommand::FailBlob`], this scopes `ZX_PAGER_OP_FAIL` to the affected range
    /// without transitioning a live cached blob to a permanent failed state.
    FailRange {
        /// Identifies the blob or child VMO.
        key: u64,
        /// Page-aligned logical byte offset of the failed range in the target VMO.
        target_offset: u64,
        /// Page-aligned byte length of the failed range.
        length: u32,
        /// Non-OK status describing the failure.
        status: zx::Status,
    },
    /// Informs the verifier that compressed EROFS parent runs plus a trailing 4 KiB window
    /// metadata page have been delivered into `delivery_vmo` for `child_key` covering
    /// `child_target_offset..child_target_offset + child_length`.
    ///
    /// `[offset .. offset + length)` holds the concatenated verification-aligned parent runs
    /// followed by a trailing 4 KiB metadata page containing
    /// `erofs_zmap::CompressedWindowHeader`, `RawParentRun[K]`, and `RawWindowExtent[E]`.
    ///
    /// Range failures before or during delivery use [`DeliveryCommand::FailRange`].
    ChildCompressedData {
        /// Identifies the child VMO (and its associated parent blob in the verifier).
        child_key: u64,
        /// Byte offset in the delivery queue VMO where the payload begins.
        offset: u32,
        /// Total byte length of the delivery payload including the trailing 4 KiB metadata page.
        length: u32,
        /// Page-aligned logical byte offset in the child VMO where decompressed pages belong.
        child_target_offset: u64,
        /// Page-aligned logical byte length to supply in the child VMO.
        child_length: u32,
    },
}

impl From<DeliveryCommand> for RawDeliveryCommand {
    fn from(cmd: DeliveryCommand) -> Self {
        match cmd {
            DeliveryCommand::Data { key, target_offset, length, offset } => RawDeliveryCommand {
                opcode: DELIVERY_DATA_COMMAND,
                key,
                target_offset,
                length,
                offset,
                ..Default::default()
            },
            DeliveryCommand::RegisterBlob { key, offset, length, read_alignment } => {
                RawDeliveryCommand {
                    opcode: DELIVERY_REGISTER_BLOB_COMMAND,
                    read_alignment,
                    key,
                    length,
                    offset,
                    ..Default::default()
                }
            }
            DeliveryCommand::ChildData {
                parent_offset,
                offset,
                length,
                child_key,
                child_target_offset,
                in_chunk_offset,
                child_length,
            } => RawDeliveryCommand {
                opcode: DELIVERY_CHILD_DATA_COMMAND,
                read_alignment: in_chunk_offset,
                key: child_key,
                target_offset: parent_offset,
                length,
                offset,
                child_target_offset,
                child_length,
                ..Default::default()
            },
            DeliveryCommand::ChildInlineTail {
                parent_byte_offset,
                child_key,
                child_target_offset,
                tail_length,
            } => RawDeliveryCommand {
                opcode: DELIVERY_CHILD_INLINE_TAIL_COMMAND,
                key: child_key,
                target_offset: parent_byte_offset,
                child_target_offset,
                child_length: tail_length,
                ..Default::default()
            },
            DeliveryCommand::FailBlob { key, status } => RawDeliveryCommand {
                opcode: DELIVERY_FAIL_BLOB_COMMAND,
                key,
                status: status.into_raw(),
                ..Default::default()
            },
            DeliveryCommand::FailRange { key, target_offset, length, status } => {
                RawDeliveryCommand {
                    opcode: DELIVERY_FAIL_RANGE_COMMAND,
                    key,
                    target_offset,
                    length,
                    status: status.into_raw(),
                    ..Default::default()
                }
            }
            DeliveryCommand::ChildCompressedData {
                child_key,
                offset,
                length,
                child_target_offset,
                child_length,
            } => RawDeliveryCommand {
                opcode: DELIVERY_CHILD_COMPRESSED_DATA_COMMAND,
                key: child_key,
                offset,
                length,
                child_target_offset,
                child_length,
                ..Default::default()
            },
        }
    }
}

impl TryFrom<RawDeliveryCommand> for DeliveryCommand {
    type Error = Error;

    fn try_from(cmd: RawDeliveryCommand) -> Result<Self, Self::Error> {
        match cmd.opcode {
            DELIVERY_DATA_COMMAND => Ok(DeliveryCommand::Data {
                key: cmd.key,
                target_offset: cmd.target_offset,
                length: cmd.length,
                offset: cmd.offset,
            }),
            DELIVERY_REGISTER_BLOB_COMMAND => Ok(DeliveryCommand::RegisterBlob {
                key: cmd.key,
                offset: cmd.offset,
                length: cmd.length,
                read_alignment: cmd.read_alignment,
            }),
            DELIVERY_CHILD_DATA_COMMAND => Ok(DeliveryCommand::ChildData {
                parent_offset: cmd.target_offset,
                offset: cmd.offset,
                length: cmd.length,
                child_key: cmd.key,
                child_target_offset: cmd.child_target_offset,
                in_chunk_offset: cmd.read_alignment,
                child_length: cmd.child_length,
            }),
            DELIVERY_CHILD_INLINE_TAIL_COMMAND => Ok(DeliveryCommand::ChildInlineTail {
                parent_byte_offset: cmd.target_offset,
                child_key: cmd.key,
                child_target_offset: cmd.child_target_offset,
                tail_length: cmd.child_length,
            }),
            DELIVERY_FAIL_BLOB_COMMAND => Ok(DeliveryCommand::FailBlob {
                key: cmd.key,
                status: zx::Status::try_from_raw(cmd.status).unwrap_or(zx::Status::IO),
            }),
            DELIVERY_FAIL_RANGE_COMMAND => Ok(DeliveryCommand::FailRange {
                key: cmd.key,
                target_offset: cmd.target_offset,
                length: cmd.length,
                status: zx::Status::try_from_raw(cmd.status).unwrap_or(zx::Status::IO),
            }),
            DELIVERY_CHILD_COMPRESSED_DATA_COMMAND => Ok(DeliveryCommand::ChildCompressedData {
                child_key: cmd.key,
                offset: cmd.offset,
                length: cmd.length,
                child_target_offset: cmd.child_target_offset,
                child_length: cmd.child_length,
            }),
            _ => Err(anyhow!("Unknown opcode: {}", cmd.opcode)),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{BLOCK_SIZE, Extent, ExtentsRef};
    use vmo_fifo::{Alignment, Receiver};
    use zx::Rights;

    fn make_fifo() -> (zx::Vmo, SyncSender<RawMappingCommand>, Receiver<RawMappingCommand>) {
        let vmo = zx::Vmo::create(65536).expect("Vmo::create failed");
        let sender = SyncSender::new(
            vmo.duplicate_handle(Rights::SAME_RIGHTS).expect("dup failed"),
            Alignment::SIZE_8B,
            16,
        )
        .expect("SyncSender::new failed");
        let receiver =
            Receiver::new(vmo.duplicate_handle(Rights::SAME_RIGHTS).expect("dup failed"), 16)
                .expect("Receiver::new failed");
        (vmo, sender, receiver)
    }

    #[test]
    fn test_mapping_payload_round_trips() {
        let (_vmo, mut sender, receiver) = make_fifo();
        let blob_data = Extents::try_new(
            [
                Extent::new(0..BLOCK_SIZE, Some(4096)),
                Extent::new(BLOCK_SIZE..3 * BLOCK_SIZE, Some(16384)),
            ],
            4096,
        )
        .unwrap();
        let blob_meta = Extents::try_new([Extent::new(0..BLOCK_SIZE, Some(8192))], 4096).unwrap();
        let enc_data = Extents::try_new(
            [Extent::new(0..BLOCK_SIZE, Some(0)), Extent::new(BLOCK_SIZE..2 * BLOCK_SIZE, None)],
            0,
        )
        .unwrap();
        let verity_data = Extents::try_new(
            [
                Extent::new(0..BLOCK_SIZE, Some(8192)),
                Extent::new(BLOCK_SIZE..2 * BLOCK_SIZE, None),
                Extent::new(2 * BLOCK_SIZE..3 * BLOCK_SIZE, Some(20480)),
            ],
            8192,
        )
        .unwrap();
        let verity_meta =
            Extents::try_new([Extent::new(0..2 * BLOCK_SIZE, Some(12288))], 8192).unwrap();
        let child_data = Extents::try_new([Extent::new(0..BLOCK_SIZE, Some(4096))], 0).unwrap();

        let payloads = [
            MappingPayload::Blob {
                stored_size: 789,
                uncompressed_size: 16384,
                data_extents: blob_data,
                metadata_extents: blob_meta,
            },
            MappingPayload::Encrypted {
                raw_key: RawEncryptionKey::new([0x5a; ENCRYPTION_KEY_SIZE]),
                stored_size: 8192,
                data_extents: enc_data,
            },
            MappingPayload::Fsverity {
                raw_key: None,
                stored_size: 12288,
                data_extents: verity_data.clone(),
                metadata_extents: verity_meta.clone(),
            },
            MappingPayload::Fsverity {
                raw_key: Some(RawEncryptionKey::new([0xa5; ENCRYPTION_KEY_SIZE])),
                stored_size: 12288,
                data_extents: verity_data,
                metadata_extents: verity_meta,
            },
            MappingPayload::Child { parent_key: 88, stored_size: 4096, data_extents: child_data },
        ];

        for (i, payload) in payloads.into_iter().enumerate() {
            let key = (i as u64) + 10;
            payload.send_sync(&mut sender, key).expect("send_sync failed");
            let msg = receiver.claim().expect("claim failed");
            assert_eq!(msg.opcode, MAPPING_SLOT_PAYLOAD);
            assert_eq!(msg.key, key);
            assert_eq!(msg.length as u64, payload.encoded_len());
            let decoded = MappingCommand::decode(&msg).expect("decode failed");
            assert_eq!(decoded, MappingCommand::Payload { key, payload });
            msg.pop().expect("pop failed");
        }
    }

    #[test]
    fn test_close_blob_command_round_trip_and_validation() {
        let (_vmo, sender, receiver) = make_fifo();
        sender.push(RawMappingCommand::close(42)).expect("push close failed");
        let msg = receiver.claim().expect("claim failed");
        assert_eq!(
            MappingCommand::decode(&msg).expect("decode close failed"),
            MappingCommand::CloseBlob { key: 42 }
        );
        msg.pop().expect("pop failed");

        // CloseBlob with non-zero offset or length must be rejected.
        for bad in [
            RawMappingCommand {
                opcode: MAPPING_SLOT_CLOSE,
                offset: 8,
                length: 0,
                reserved: 0,
                key: 42,
            },
            RawMappingCommand {
                opcode: MAPPING_SLOT_CLOSE,
                offset: 0,
                length: 8,
                reserved: 0,
                key: 42,
            },
        ] {
            sender.push(bad).expect("push bad close failed");
            let msg = receiver.claim().expect("claim failed");
            assert!(MappingCommand::decode(&msg).is_err());
            msg.pop().expect("pop failed");
        }
    }

    #[test]
    fn test_invalid_mapping_slots_and_payloads_rejected() {
        let (_vmo, mut sender, receiver) = make_fifo();

        // Unknown opcode, zero-initialized slot, non-zero reserved, zero-length payload, OOB range.
        for bad in [
            RawMappingCommand { opcode: 0, offset: 0, length: 0, reserved: 0, key: 1 },
            RawMappingCommand { opcode: 99, offset: 0, length: 0, reserved: 0, key: 1 },
            RawMappingCommand {
                opcode: MAPPING_SLOT_CLOSE,
                offset: 0,
                length: 0,
                reserved: 1,
                key: 1,
            },
            RawMappingCommand::payload(1, 0, 0),
            RawMappingCommand::payload(1, u32::MAX, 16),
        ] {
            sender.push(bad).expect("push bad slot failed");
            let msg = receiver.claim().expect("claim failed");
            assert!(MappingCommand::decode(&msg).is_err());
            msg.pop().expect("pop failed");
        }

        // Trailing bytes after a valid payload must be rejected.
        let child_extents = Extents::try_new([Extent::new(0..BLOCK_SIZE, Some(0))], 0).unwrap();
        let payload = MappingPayload::Child {
            parent_key: 7,
            stored_size: 4096,
            data_extents: child_extents.as_ref(),
        };
        let exact_len = payload.encoded_len() as usize;
        let mut buf = sender.reserve_payload(exact_len + 1).expect("reserve failed");
        let offset = buf.offset();
        serialize_into(&payload, buf.data().subslice_mut(0..exact_len)).expect("serialize failed");
        buf.data().subslice_mut(exact_len..exact_len + 1).copy_from_slice(&[0xaa]);
        buf.commit(RawMappingCommand::payload(1, offset, (exact_len + 1) as u32))
            .expect("commit failed");
        let msg = receiver.claim().expect("claim failed");
        assert!(MappingCommand::decode(&msg).is_err());
        msg.pop().expect("pop failed");
    }

    #[test]
    fn test_decode_scrubs_only_secret_key_bytes_without_decommitting_pages() {
        let (vmo, mut sender, receiver) = make_fifo();
        let raw_key = RawEncryptionKey::new([0x3c; ENCRYPTION_KEY_SIZE]);
        assert!(!format!("{raw_key:?}").contains("60"));
        assert!(format!("{raw_key:?}").contains("redacted"));

        let small_data = Extents::try_new([Extent::new(0..BLOCK_SIZE, Some(0))], 0).unwrap();
        let small_meta =
            Extents::try_new([Extent::new(0..BLOCK_SIZE, Some(BLOCK_SIZE))], 0).unwrap();

        // Large payload (>= 8 KiB, > 503 extents) spanning multiple 4 KiB pages: scrubbing only
        // the 64-byte key must zero all key bytes without decommitting any VMO pages.
        let large_extents: Vec<Extent> = (0..600u64)
            .map(|i| {
                let logical = i * BLOCK_SIZE;
                // Alternate allocated/sparse so extents do not coalesce.
                if i % 2 == 0 {
                    Extent::new(logical..logical + BLOCK_SIZE, Some(i * BLOCK_SIZE))
                } else {
                    Extent::new(logical..logical + BLOCK_SIZE, None)
                }
            })
            .collect();
        let large_data = Extents::try_new(&large_extents, 0).unwrap();
        assert!(large_data.len() == 600);

        let cases = [
            (
                5u64,
                MappingPayload::Encrypted {
                    raw_key: raw_key.clone(),
                    stored_size: 4096,
                    data_extents: small_data.clone(),
                },
            ),
            (
                6u64,
                MappingPayload::Fsverity {
                    raw_key: Some(raw_key.clone()),
                    stored_size: 4096,
                    data_extents: small_data,
                    metadata_extents: small_meta.clone(),
                },
            ),
            (
                7u64,
                MappingPayload::Encrypted {
                    raw_key: raw_key.clone(),
                    stored_size: 600 * BLOCK_SIZE,
                    data_extents: large_data.clone(),
                },
            ),
            (
                8u64,
                MappingPayload::Fsverity {
                    raw_key: Some(raw_key),
                    stored_size: 600 * BLOCK_SIZE,
                    data_extents: large_data,
                    metadata_extents: small_meta,
                },
            ),
        ];

        for (key, payload) in cases {
            let key_offset = payload.secret_key_offset().expect("expected key offset") as usize;
            payload.send_sync(&mut sender, key).expect("send_sync failed");
            let msg = receiver.claim().expect("claim failed");
            let vmo_offset = (msg.payload_region_offset() + msg.offset as usize) as u64;
            let len = msg.length as usize;
            let mut before = vec![0u8; len];
            vmo.read(&mut before, vmo_offset).expect("vmo read before failed");
            assert_eq!(
                &before[key_offset..key_offset + ENCRYPTION_KEY_SIZE],
                &[0x3c; ENCRYPTION_KEY_SIZE]
            );
            let committed_before = vmo.info().expect("vmo.info before failed").committed_bytes;

            let decoded = MappingCommand::decode(&msg).expect("decode failed");
            assert_eq!(decoded, MappingCommand::Payload { key, payload });

            let committed_after = vmo.info().expect("vmo.info after failed").committed_bytes;
            assert!(
                committed_after >= committed_before,
                "key scrub decommitted pages ({committed_before} -> {committed_after})"
            );

            let mut after = vec![0xffu8; len];
            vmo.read(&mut after, vmo_offset).expect("vmo read after failed");
            assert!(after[key_offset..key_offset + ENCRYPTION_KEY_SIZE].iter().all(|&b| b == 0));
            assert!(!after.windows(ENCRYPTION_KEY_SIZE).any(|w| w == [0x3c; ENCRYPTION_KEY_SIZE]));
            // Non-secret payload bytes remain intact (proving only the 64-byte key was scrubbed).
            assert_eq!(after[0], before[0]);
            assert_eq!(
                after[key_offset + ENCRYPTION_KEY_SIZE..],
                before[key_offset + ENCRYPTION_KEY_SIZE..]
            );
            msg.pop().expect("pop failed");
        }
        // Verify borrowed `ExtentsRef::EMPTY` encodes identically to `Extents::default()`.
        let empty_borrowed = MappingPayload::Blob {
            stored_size: 0,
            uncompressed_size: 0,
            data_extents: ExtentsRef::EMPTY,
            metadata_extents: ExtentsRef::EMPTY,
        };
        empty_borrowed.send_sync(&mut sender, 9).expect("send_sync empty failed");
        let msg = receiver.claim().expect("claim empty failed");
        assert_eq!(
            MappingCommand::decode(&msg).expect("decode empty failed"),
            MappingCommand::Payload {
                key: 9,
                payload: MappingPayload::Blob {
                    stored_size: 0,
                    uncompressed_size: 0,
                    data_extents: Extents::default(),
                    metadata_extents: Extents::default(),
                },
            }
        );
        msg.pop().expect("pop empty failed");
    }

    #[test]
    fn test_decode_scrubs_secret_key_on_deserialization_error() {
        let (vmo, mut sender, receiver) = make_fifo();
        let key_bytes = [0x6b; ENCRYPTION_KEY_SIZE];

        // 1. Corrupt trailing bytes after a full `Encrypted` key (truncating `stored_size` /
        //    `data_extents`).
        let mut corrupt_encrypted = vec![ENCRYPTED_VARIANT_TAG];
        corrupt_encrypted.extend_from_slice(&key_bytes);
        corrupt_encrypted.extend_from_slice(&[0xff; 4]);

        // 2. Truncated mid-key `Encrypted` payload (only first 20 bytes of key present).
        let mut partial_encrypted = vec![ENCRYPTED_VARIANT_TAG];
        partial_encrypted.extend_from_slice(&key_bytes[..20]);

        // 3. Corrupt trailing bytes after a full `Fsverity { raw_key: Some(..) }` key.
        let mut corrupt_fsverity = vec![FSVERITY_VARIANT_TAG, OPTION_SOME_TAG];
        corrupt_fsverity.extend_from_slice(&key_bytes);
        corrupt_fsverity.extend_from_slice(&[0xff; 4]);

        for (i, (bytes, key_offset, key_len)) in [
            (corrupt_encrypted, ENCRYPTED_KEY_OFFSET as usize, ENCRYPTION_KEY_SIZE),
            (partial_encrypted, ENCRYPTED_KEY_OFFSET as usize, 20),
            (corrupt_fsverity, FSVERITY_KEY_OFFSET as usize, ENCRYPTION_KEY_SIZE),
        ]
        .into_iter()
        .enumerate()
        {
            let mut buf = sender.reserve_payload(bytes.len()).expect("reserve failed");
            let offset = buf.offset();
            buf.data().subslice_mut(0..bytes.len()).copy_from_slice(&bytes);
            buf.commit(RawMappingCommand::payload(100 + i as u64, offset, bytes.len() as u32))
                .expect("commit failed");
            let msg = receiver.claim().expect("claim failed");
            let vmo_offset = (msg.payload_region_offset() + msg.offset as usize) as u64;

            assert!(MappingCommand::decode(&msg).is_err());

            let mut after = vec![0xffu8; bytes.len()];
            vmo.read(&mut after, vmo_offset).expect("vmo read after failed");
            assert!(
                after[key_offset..key_offset + key_len].iter().all(|&b| b == 0),
                "case {i}: key bytes were not scrubbed on decode error"
            );
            msg.pop().expect("pop failed");
        }
    }

    #[test]
    fn test_raw_delivery_command_trace_flow_id() {
        let cmd = DeliveryCommand::Data { key: 7, target_offset: 4096, length: 8192, offset: 4096 };
        let raw = RawDeliveryCommand::from(cmd);
        assert_eq!(raw.trace_flow_id, 0);
        let raw_with_flow = raw.with_trace_flow_id(0x1234_5678_9abc_def0);
        assert_eq!(raw_with_flow.trace_flow_id, 0x1234_5678_9abc_def0);
        assert_eq!(DeliveryCommand::try_from(raw_with_flow).unwrap(), cmd);
    }

    #[test]
    fn test_fail_blob_command_round_trip() {
        let cmd = DeliveryCommand::FailBlob { key: 99, status: zx::Status::IO_DATA_INTEGRITY };
        let raw = RawDeliveryCommand::from(cmd);
        assert_eq!(raw.opcode, DELIVERY_FAIL_BLOB_COMMAND);
        assert_eq!(raw.key, 99);
        assert_eq!(raw.status, zx::Status::IO_DATA_INTEGRITY.into_raw());
        assert_eq!(DeliveryCommand::try_from(raw).expect("decode FailBlob failed"), cmd);

        // Wire status `0` (`ZX_OK`) falls back to `ZX_ERR_IO` so readers are still unblocked.
        let zero_status = RawDeliveryCommand {
            opcode: DELIVERY_FAIL_BLOB_COMMAND,
            key: 99,
            status: 0,
            ..Default::default()
        };
        assert_eq!(
            DeliveryCommand::try_from(zero_status).expect("decode zero-status FailBlob failed"),
            DeliveryCommand::FailBlob { key: 99, status: zx::Status::IO }
        );
    }

    #[test]
    fn test_fail_range_command_round_trip() {
        let cmd = DeliveryCommand::FailRange {
            key: 77,
            target_offset: 8192,
            length: 16384,
            status: zx::Status::IO_DATA_INTEGRITY,
        };
        let raw = RawDeliveryCommand::from(cmd);
        assert_eq!(raw.opcode, DELIVERY_FAIL_RANGE_COMMAND);
        assert_eq!(raw.key, 77);
        assert_eq!(raw.target_offset, 8192);
        assert_eq!(raw.length, 16384);
        assert_eq!(raw.status, zx::Status::IO_DATA_INTEGRITY.into_raw());
        assert_eq!(DeliveryCommand::try_from(raw).expect("decode FailRange failed"), cmd);

        let zero_status = RawDeliveryCommand {
            opcode: DELIVERY_FAIL_RANGE_COMMAND,
            key: 77,
            target_offset: 8192,
            length: 16384,
            status: 0,
            ..Default::default()
        };
        assert_eq!(
            DeliveryCommand::try_from(zero_status).expect("decode zero-status FailRange failed"),
            DeliveryCommand::FailRange {
                key: 77,
                target_offset: 8192,
                length: 16384,
                status: zx::Status::IO,
            }
        );
    }

    #[test]
    fn test_expected_merkle_leaf_bytes() {
        assert_eq!(expected_merkle_leaf_bytes(0), 0);
        assert_eq!(expected_merkle_leaf_bytes(MAX_BLOB_SIZE), 8 * 1024 * 1024);
    }

    #[fuchsia::test]
    fn test_child_compressed_mappings_and_delivery_round_trip() {
        let (_vmo, mut sender, receiver) = make_fifo();
        let spec = erofs_zmap::ErofsZmapSpec {
            image_offset: 4096,
            zmap_offset: 8192,
            zmap_length: 64,
            file_size: 100_000,
            block_size: 4096,
            layout: erofs_zmap::ZmapLayout::Compact4B,
            zero_padding: true,
        };
        let payload = MappingPayload::child_compressed(66, &spec);
        payload.send_sync(&mut sender, 55).expect("send ChildCompressed failed");
        let msg = receiver.claim().expect("claim ChildCompressed failed");
        assert_eq!(
            MappingCommand::decode(&msg).expect("decode ChildCompressed failed"),
            MappingCommand::Payload { key: 55, payload }
        );
        msg.pop().expect("pop ChildCompressed failed");

        let del_ok = DeliveryCommand::ChildCompressedData {
            child_key: 55,
            offset: 4096,
            length: 36864,
            child_target_offset: 131072,
            child_length: 131072,
        };
        let raw_ok = RawDeliveryCommand::from(del_ok).with_trace_flow_id(0xabc);
        assert_eq!(raw_ok.opcode, DELIVERY_CHILD_COMPRESSED_DATA_COMMAND);
        assert_eq!(raw_ok.trace_flow_id, 0xabc);
        assert_eq!(DeliveryCommand::try_from(raw_ok).unwrap(), del_ok);
    }
}
