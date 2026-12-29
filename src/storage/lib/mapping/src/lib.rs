// Copyright 2026 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

pub mod extents;
pub mod file;
pub mod fsverity;
pub mod page_request;
pub mod protocol;
pub mod reader;
pub mod testing;

pub use delivery_blob::{expected_merkle_leaf_bytes, expected_merkle_leaf_count};
pub use extents::{DeviceExtent, Extent, Extents, ExtentsBuilder, ExtentsIterator, ExtentsRef};
pub use file::{
    BlobRegistration, DEFAULT_VERIFICATION_ALIGNMENT, DecodedBlobMetadata, DeliveryHandler, File,
    Files, NoopDeliveryHandler, TARGET_READ_AHEAD_SIZE, Transform, process_mapping_command,
    read_blob_metadata,
};
pub use fxfs_crypto::Cipher;
pub use page_request::{DeliveryAlignment, NullPageRequest, PagePrecommit, PageRequest};
pub use protocol::{
    DELIVERY_CHILD_COMPRESSED_DATA_COMMAND, DELIVERY_CHILD_DATA_COMMAND,
    DELIVERY_CHILD_INLINE_TAIL_COMMAND, DELIVERY_DATA_COMMAND, DELIVERY_FAIL_BLOB_COMMAND,
    DELIVERY_FAIL_RANGE_COMMAND, DELIVERY_REGISTER_BLOB_COMMAND, DELIVERY_VMO_SIZE,
    DeliveryCommand, ENCRYPTION_KEY_SIZE, MAPPING_SLOT_CLOSE, MAPPING_SLOT_PAYLOAD,
    MAPPING_VMO_SIZE, MappingCommand, MappingPayload, PENDING_COMMANDS_CAPACITY,
    PENDING_DELIVERY_COMMANDS_CAPACITY, RawDeliveryCommand, RawEncryptionKey, RawMappingCommand,
};
pub use reader::{ChildBlockService, read_buffer_from_extents};

pub const BLOCK_SIZE: u64 = 4096;

/// Maps `status` to the subset of status codes accepted by `ZX_PAGER_OP_FAIL` (`ZX_ERR_IO`,
/// `ZX_ERR_IO_DATA_INTEGRITY`, `ZX_ERR_BAD_STATE`, `ZX_ERR_NO_SPACE`, and
/// `ZX_ERR_BUFFER_TOO_SMALL`).
pub fn pager_fail_status(status: zx::Status) -> zx::Status {
    match status {
        zx::Status::IO_DATA_INTEGRITY => zx::Status::IO_DATA_INTEGRITY,
        zx::Status::NO_SPACE => zx::Status::NO_SPACE,
        zx::Status::BUFFER_TOO_SMALL | zx::Status::FILE_BIG => zx::Status::BUFFER_TOO_SMALL,
        zx::Status::IO
        | zx::Status::IO_DATA_LOSS
        | zx::Status::IO_INVALID
        | zx::Status::IO_MISSED_DEADLINE
        | zx::Status::IO_NOT_PRESENT
        | zx::Status::IO_OVERRUN
        | zx::Status::IO_REFUSED
        | zx::Status::PEER_CLOSED => zx::Status::IO,
        _ => zx::Status::BAD_STATE,
    }
}

#[cfg(test)]
mod tests {
    use super::pager_fail_status;

    #[fuchsia::test]
    fn test_pager_fail_status() {
        assert_eq!(pager_fail_status(zx::Status::IO_DATA_INTEGRITY), zx::Status::IO_DATA_INTEGRITY);
        assert_eq!(pager_fail_status(zx::Status::NO_SPACE), zx::Status::NO_SPACE);
        assert_eq!(pager_fail_status(zx::Status::BUFFER_TOO_SMALL), zx::Status::BUFFER_TOO_SMALL);
        assert_eq!(pager_fail_status(zx::Status::FILE_BIG), zx::Status::BUFFER_TOO_SMALL);
        assert_eq!(pager_fail_status(zx::Status::IO), zx::Status::IO);
        assert_eq!(pager_fail_status(zx::Status::PEER_CLOSED), zx::Status::IO);
        assert_eq!(pager_fail_status(zx::Status::INVALID_ARGS), zx::Status::BAD_STATE);
    }
}
