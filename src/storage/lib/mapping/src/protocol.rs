// Copyright 2026 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

//! This module defines the communication protocol over the VMOs shared between the filesystem
//! (Fxfs), the block driver (`block_server`), and an optional external verifier (e.g.,
//! `pkg-cache`). Depending on the session mode passed to
//! `fuchsia.storage.block/Mapper.OpenSession`, one or two VMOs are used:
//!
//! 1. **Mapping Queue (`RawMappingCommand`)**:
//!    Direction: Filesystem (Fxfs) -> Driver
//!    Purpose: Informs the driver of where a file's data and optional metadata extents reside on
//!    the storage device (plus an optional encryption key). When the driver receives a page fault
//!    from the kernel for a specific `key`, it consults this mapping to read the required blocks.
//!    In direct pager sessions (such as encrypted regular files and
//!    [`MappingCommand::FsverityMappings`]), only this queue is used: the driver decrypts and/or
//!    verifies blocks in-process and supplies pages directly to the kernel pager
//!    (`zx_pager_supply_pages`).
//!
//! 2. **Delivery Queue (`RawDeliveryCommand`)** *(external-verifier sessions only)*:
//!    Direction: Driver -> Client/Verifier (e.g., `pkg-cache`, which also acts as the Pager)
//!    Purpose: After the driver reads (and decompresses) the requested blocks, it writes the
//!    data into the delivery queue VMO and sends a delivery command. The verifier receives this
//!    command, cryptographically verifies the payload against the Merkle tree, and then supplies
//!    it to the kernel pager (`zx_pager_supply_pages`). The blob's Merkle leaf data is also
//!    transported via the delivery queue when the driver fetches and caches the metadata.

use anyhow::{Error, anyhow};
use delivery_blob::{MAX_BLOB_SIZE, expected_merkle_leaf_bytes};
use zerocopy::{FromBytes, Immutable, IntoBytes, KnownLayout};

pub const MAPPINGS_COMMAND: u32 = 1;
pub const CLOSE_BLOB_COMMAND: u32 = 2;
pub const CHILD_MAPPINGS_COMMAND: u32 = 3;
pub const FSVERITY_MAPPINGS_COMMAND: u32 = 4;

const OPCODE_MASK: u32 = 0xffff;

/// Flag indicating that the mapping payload contains an encryption key.
pub const MAPPINGS_FLAG_ENCRYPTED: u32 = 1 << 16;

/// Size of the encryption key in bytes (512 bits for two-key AES-256-XTS).
pub const ENCRYPTION_KEY_SIZE: usize = fxfs_crypto::FXFS_XTS_KEY_SIZE;

// The `vmo-fifo` divides the VMO into two regions: a fixed-size command slots region, and a
// dynamically allocated payload region where the actual extents are written.
//
// The following is the layout for a 512KB VMO with 256 capacity:
// [ Headers (64B) | Command Slots: 256 * 48B = 12,288B | .. Padding to 16KB .. | Payload (496KB) ]
// Note: Each command slot takes 48 bytes for `RawMappingCommand`.
//
// 496KB / 8-bytes per extent = 63,488 maximum extents bounded by the payload block.
pub const MAPPING_VMO_SIZE: u64 = 512 * 1024;

// With a maximum capacity of 256 pending mapping commands, this allows for an average of ~248
// extents per blob. In the worst case of maximum fragmentation (every 4KB block maps to one
// extent), 63,488 extents can map up to ~248MB of blob data (or ~496MB if block size is 8KB).
pub const PENDING_COMMANDS_CAPACITY: u32 = 256;

/// A command packet used to communicate extent mappings.
#[derive(FromBytes, IntoBytes, KnownLayout, Immutable, Copy, Clone, Debug, PartialEq)]
#[repr(C)]
pub struct RawMappingCommand {
    pub opcode: u32,
    pub offset: u32,
    pub key: u64,
    pub stored_size: u64,
    /// For `MAPPINGS_COMMAND`, the uncompressed logical byte size of the file.
    pub uncompressed_size: u64,
    /// For `MAPPINGS_COMMAND`, the base physical byte offset on the underlying storage device.
    /// For `CHILD_MAPPINGS_COMMAND`, reused to store `parent_key`.
    pub device_offset: u64,
    pub metadata_count: u32,
    pub extent_count: u32,
}

impl RawMappingCommand {
    /// Returns the command opcode without flags.
    pub fn opcode(&self) -> u32 {
        self.opcode & OPCODE_MASK
    }

    /// Returns whether the command has the encrypted flag set.
    pub fn is_encrypted(&self) -> bool {
        (self.opcode & MAPPINGS_FLAG_ENCRYPTED) != 0
    }
}

#[derive(Copy, Clone, Debug, PartialEq)]
pub enum MappingCommand {
    /// Informs the driver of the extent mappings for a file.
    /// The VMO payload contains `extent_count` data extent mappings followed by `metadata_count`
    /// Merkle extent mappings, and optionally a 64-byte encryption key if `encrypted` is true.
    Mappings {
        /// Session-unique identifier for the file.
        key: u64,
        /// Byte offset within the shared VMO where the extent descriptors begin.
        offset: u32,
        /// Total stored size of the file's data (compressed size if compressed, or byte size).
        stored_size: u64,
        /// Uncompressed logical byte size of the file (equals `stored_size` if uncompressed).
        uncompressed_size: u64,
        /// Base physical device byte offset on the underlying storage device.
        device_offset: u64,
        /// Number of Merkle tree metadata extent mappings.
        metadata_count: u32,
        /// Number of file data extent mappings.
        extent_count: u32,
        /// Whether the file is encrypted. If true, the payload contains a 64-byte key following
        /// the extent descriptors.
        encrypted: bool,
    },
    /// Informs the driver of the extent mappings for a child file mapped over `parent_key`.
    /// The VMO payload contains `extent_count` data extent mappings encoded relative to offset 0 in
    /// `parent_key`.
    ChildMappings {
        /// Session-unique identifier for the child file.
        key: u64,
        /// Key of the backing parent file in the parent session.
        parent_key: u64,
        /// Byte offset within the shared VMO where the extent descriptors begin.
        offset: u32,
        /// Logical byte size of the child file.
        stored_size: u64,
        /// Number of child file data extent mappings.
        extent_count: u32,
    },
    /// Informs the driver that a mapped file (blob, encrypted file, or fsverity file) is closed
    /// and its mappings can be discarded.
    CloseBlob {
        /// Session-unique identifier for the file.
        key: u64,
    },
    /// Informs the driver of the extent mappings for an fsverity-enabled file.
    /// The VMO payload contains `extent_count` data extent mappings followed by `metadata_count`
    /// fsverity Merkle extent mappings (`AttributeId::FSVERITY_MERKLE`), and optionally a 64-byte
    /// encryption key if `encrypted` is true.
    FsverityMappings {
        /// Session-unique identifier for the file.
        key: u64,
        /// Byte offset within the shared VMO where the extent descriptors begin.
        offset: u32,
        /// Logical byte size of the file (fsverity files are stored uncompressed; must match the
        /// `file_size` recorded in the on-disk fsverity descriptor).
        stored_size: u64,
        /// Base physical device byte offset on the underlying storage device.
        device_offset: u64,
        /// Number of fsverity Merkle metadata extent mappings.
        metadata_count: u32,
        /// Number of file data extent mappings.
        extent_count: u32,
        /// Whether the file is encrypted. If true, the payload contains a 64-byte key following
        /// the extent descriptors.
        encrypted: bool,
    },
}

impl From<MappingCommand> for RawMappingCommand {
    fn from(cmd: MappingCommand) -> Self {
        match cmd {
            MappingCommand::Mappings {
                key,
                offset,
                stored_size,
                uncompressed_size,
                device_offset,
                metadata_count,
                extent_count,
                encrypted,
            } => RawMappingCommand {
                opcode: MAPPINGS_COMMAND | if encrypted { MAPPINGS_FLAG_ENCRYPTED } else { 0 },
                offset,
                key,
                stored_size,
                uncompressed_size,
                device_offset,
                metadata_count,
                extent_count,
            },
            MappingCommand::FsverityMappings {
                key,
                offset,
                stored_size,
                device_offset,
                metadata_count,
                extent_count,
                encrypted,
            } => RawMappingCommand {
                opcode: FSVERITY_MAPPINGS_COMMAND
                    | if encrypted { MAPPINGS_FLAG_ENCRYPTED } else { 0 },
                offset,
                key,
                stored_size,
                uncompressed_size: stored_size,
                device_offset,
                metadata_count,
                extent_count,
            },
            MappingCommand::ChildMappings {
                key,
                parent_key,
                offset,
                stored_size,
                extent_count,
            } => RawMappingCommand {
                opcode: CHILD_MAPPINGS_COMMAND,
                offset,
                key,
                stored_size,
                uncompressed_size: 0,
                device_offset: parent_key,
                metadata_count: 0,
                extent_count,
            },
            MappingCommand::CloseBlob { key } => RawMappingCommand {
                opcode: CLOSE_BLOB_COMMAND,
                offset: 0,
                key,
                stored_size: 0,
                uncompressed_size: 0,
                device_offset: 0,
                metadata_count: 0,
                extent_count: 0,
            },
        }
    }
}

impl TryFrom<RawMappingCommand> for MappingCommand {
    type Error = Error;

    fn try_from(cmd: RawMappingCommand) -> Result<Self, Self::Error> {
        let opcode = cmd.opcode();
        let encrypted = cmd.is_encrypted();
        let unknown_flags = cmd.opcode & !(OPCODE_MASK | MAPPINGS_FLAG_ENCRYPTED);
        if unknown_flags != 0 {
            return Err(anyhow!("Unknown flags in opcode: {:#x}", cmd.opcode));
        }
        match opcode {
            MAPPINGS_COMMAND => Ok(MappingCommand::Mappings {
                key: cmd.key,
                offset: cmd.offset,
                stored_size: cmd.stored_size,
                uncompressed_size: cmd.uncompressed_size,
                device_offset: cmd.device_offset,
                metadata_count: cmd.metadata_count,
                extent_count: cmd.extent_count,
                encrypted,
            }),
            CHILD_MAPPINGS_COMMAND => {
                if encrypted {
                    return Err(anyhow!("Encrypted flag not allowed for ChildMappings"));
                }
                if cmd.metadata_count != 0 {
                    return Err(anyhow!("ChildMappings cannot have metadata extents"));
                }
                Ok(MappingCommand::ChildMappings {
                    key: cmd.key,
                    parent_key: cmd.device_offset,
                    offset: cmd.offset,
                    stored_size: cmd.stored_size,
                    extent_count: cmd.extent_count,
                })
            }
            CLOSE_BLOB_COMMAND => {
                if encrypted {
                    return Err(anyhow!("Encrypted flag not allowed for CloseBlob"));
                }
                Ok(MappingCommand::CloseBlob { key: cmd.key })
            }
            FSVERITY_MAPPINGS_COMMAND => Ok(MappingCommand::FsverityMappings {
                key: cmd.key,
                offset: cmd.offset,
                stored_size: cmd.stored_size,
                device_offset: cmd.device_offset,
                metadata_count: cmd.metadata_count,
                extent_count: cmd.extent_count,
                encrypted,
            }),
            _ => Err(anyhow!("Unknown opcode: {}", cmd.opcode)),
        }
    }
}

pub const DELIVERY_DATA_COMMAND: u32 = 1;
pub const DELIVERY_REGISTER_BLOB_COMMAND: u32 = 2;
pub const DELIVERY_CHILD_DATA_COMMAND: u32 = 3;
pub const DELIVERY_CHILD_INLINE_TAIL_COMMAND: u32 = 4;
pub const DELIVERY_FAIL_BLOB_COMMAND: u32 = 5;
pub const DELIVERY_FAIL_RANGE_COMMAND: u32 = 6;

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
            _ => Err(anyhow!("Unknown opcode: {}", cmd.opcode)),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_mappings_command_round_trip() {
        let cmd = MappingCommand::Mappings {
            key: 123,
            offset: 456,
            stored_size: 789,
            uncompressed_size: 16384,
            device_offset: 1011,
            metadata_count: 2,
            extent_count: 3,
            encrypted: false,
        };
        let raw = RawMappingCommand::from(cmd);
        assert_eq!(raw.opcode(), MAPPINGS_COMMAND);
        assert!(!raw.is_encrypted());
        assert_eq!(MappingCommand::try_from(raw).unwrap(), cmd);
    }

    #[test]
    fn test_mappings_command_encrypted_round_trip() {
        let cmd = MappingCommand::Mappings {
            key: 123,
            offset: 456,
            stored_size: 789,
            uncompressed_size: 789,
            device_offset: 1011,
            metadata_count: 2,
            extent_count: 3,
            encrypted: true,
        };
        let raw = RawMappingCommand::from(cmd);
        assert_eq!(raw.opcode(), MAPPINGS_COMMAND);
        assert!(raw.is_encrypted());
        assert_eq!(MappingCommand::try_from(raw).unwrap(), cmd);
    }

    #[fuchsia::test]
    fn test_fsverity_mappings_command_round_trip() {
        for encrypted in [false, true] {
            let cmd = MappingCommand::FsverityMappings {
                key: 123,
                offset: 456,
                stored_size: 789,
                device_offset: 1011,
                metadata_count: 2,
                extent_count: 3,
                encrypted,
            };
            let raw = RawMappingCommand::from(cmd);
            assert_eq!(raw.opcode(), FSVERITY_MAPPINGS_COMMAND);
            assert_eq!(raw.is_encrypted(), encrypted);
            assert_eq!(MappingCommand::try_from(raw).unwrap(), cmd);
        }
    }

    #[test]
    fn test_child_mappings_command_round_trip() {
        let cmd = MappingCommand::ChildMappings {
            key: 77,
            parent_key: 88,
            offset: 256,
            stored_size: 4096,
            extent_count: 2,
        };
        let raw = RawMappingCommand::from(cmd);
        assert_eq!(raw.opcode(), CHILD_MAPPINGS_COMMAND);
        assert!(!raw.is_encrypted());
        assert_eq!(MappingCommand::try_from(raw).unwrap(), cmd);
    }

    #[test]
    fn test_child_mappings_invalid_flags_and_metadata_rejected() {
        let encrypted = RawMappingCommand {
            opcode: CHILD_MAPPINGS_COMMAND | MAPPINGS_FLAG_ENCRYPTED,
            offset: 256,
            key: 77,
            stored_size: 4096,
            uncompressed_size: 0,
            device_offset: 88,
            metadata_count: 0,
            extent_count: 2,
        };
        assert!(MappingCommand::try_from(encrypted).is_err());

        let with_metadata = RawMappingCommand {
            opcode: CHILD_MAPPINGS_COMMAND,
            offset: 256,
            key: 77,
            stored_size: 4096,
            uncompressed_size: 0,
            device_offset: 88,
            metadata_count: 1,
            extent_count: 2,
        };
        assert!(MappingCommand::try_from(with_metadata).is_err());
    }

    #[test]
    fn test_close_blob_command_round_trip() {
        let cmd = MappingCommand::CloseBlob { key: 42 };
        let raw = RawMappingCommand::from(cmd);
        assert_eq!(raw.opcode(), CLOSE_BLOB_COMMAND);
        assert!(!raw.is_encrypted());
        assert_eq!(MappingCommand::try_from(raw).unwrap(), cmd);
    }

    #[test]
    fn test_close_blob_encrypted_flag_rejected() {
        let raw = RawMappingCommand {
            opcode: CLOSE_BLOB_COMMAND | MAPPINGS_FLAG_ENCRYPTED,
            offset: 0,
            key: 42,
            stored_size: 0,
            uncompressed_size: 0,
            device_offset: 0,
            metadata_count: 0,
            extent_count: 0,
        };
        assert!(MappingCommand::try_from(raw).is_err());
    }

    #[test]
    fn test_unknown_opcode_rejected() {
        let raw = RawMappingCommand {
            opcode: 99,
            offset: 0,
            key: 42,
            stored_size: 0,
            uncompressed_size: 0,
            device_offset: 0,
            metadata_count: 0,
            extent_count: 0,
        };
        assert!(MappingCommand::try_from(raw).is_err());
    }

    #[test]
    fn test_unknown_flags_rejected() {
        let raw = RawMappingCommand {
            opcode: MAPPINGS_COMMAND | (1 << 31),
            offset: 0,
            key: 42,
            stored_size: 0,
            uncompressed_size: 0,
            device_offset: 0,
            metadata_count: 0,
            extent_count: 0,
        };
        assert!(MappingCommand::try_from(raw).is_err());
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
}
