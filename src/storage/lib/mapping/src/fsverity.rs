// Copyright 2026 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

//! Reading, decoding, and verifying on-disk fsverity Merkle metadata for mapped files.

use crate::file::is_cancelled;
use crate::reader::{BlockService, read_aligned_range};
use crate::{BLOCK_SIZE, DeviceExtent, Extents, Transform};
use anyhow::{Error, anyhow, bail};
use fsverity_merkle::{FsVerityDescriptor, MerkleVerifier};
use fxfs_crypto::Cipher;
use std::cmp::min;
use std::ops::ControlFlow;
use std::sync::Arc;

/// Fxfs attribute ID for fsverity Merkle tree and descriptor blocks
/// (`AttributeId::FSVERITY_MERKLE` in Fxfs).
pub const FSVERITY_MERKLE_ATTRIBUTE_ID: u64 = 2;

/// Upper bound on fsverity metadata read into driver memory (128 MiB, sufficient for a >16 GiB
/// file with 4 KiB blocks and SHA-256).
pub const MAX_FSVERITY_METADATA_SIZE: u64 = 128 * 1024 * 1024;

/// Decodes and validates an on-disk `AttributeId::FSVERITY_MERKLE` buffer into a
/// [`MerkleVerifier`].
///
/// In Fxfs (matching F2FS's on-disk fsverity format), the Merkle attribute stores each non-root
/// level of the Merkle tree padded to a [`BLOCK_SIZE`] boundary (omitted when the file has at most
/// one data block), followed by a trailing [`BLOCK_SIZE`] block starting with a 256-byte
/// `FsVerityDescriptorRaw` header recording the hash algorithm, block size, salt, `file_size`, and
/// expected root digest.
pub fn decode_fsverity_metadata(
    mut metadata_bytes: Vec<u8>,
    stored_data_size: u64,
) -> Result<MerkleVerifier, Error> {
    let (root_digest, digest_len, hasher, leaf_range) = {
        // Parse and validate the trailing descriptor block (checks version == 1, supported hash
        // algorithm, salt size <= 32, and descriptor block size == BLOCK_SIZE).
        let descriptor = FsVerityDescriptor::new(&metadata_bytes[..], BLOCK_SIZE as usize)?;
        if descriptor.file_size() as u64 != stored_data_size {
            let desc_size = descriptor.file_size();
            bail!(
                "Fsverity descriptor file_size ({desc_size}) != stored_size ({stored_data_size})"
            );
        }
        let digest_len = descriptor.digest_len();
        let mut root_digest = [0u8; 64];
        root_digest[..digest_len].copy_from_slice(descriptor.root_digest());
        (root_digest, digest_len, descriptor.hasher(), descriptor.leaf_digests_range()?)
    };

    // Reuse `metadata_bytes` in place for multi-block files to avoid holding two full copies of the
    // leaf digest layer in heap memory simultaneously.
    let leaf_hashes = match leaf_range {
        Some(range) => {
            let leaf_len = range.len();
            if range.start > 0 {
                metadata_bytes.copy_within(range, 0);
            }
            metadata_bytes.truncate(leaf_len);
            metadata_bytes.shrink_to_fit();
            metadata_bytes.into_boxed_slice()
        }
        None if stored_data_size == 0 => Box::new([]),
        None => root_digest[..digest_len].to_vec().into_boxed_slice(),
    };

    let expected_blocks = usize::try_from(stored_data_size.div_ceil(BLOCK_SIZE))
        .map_err(|_| anyhow!("stored_size ({stored_data_size}) block count overflows usize"))?;
    let expected_leaf_bytes = expected_blocks
        .checked_mul(hasher.hash_size())
        .ok_or_else(|| anyhow!("Overflow calculating expected fsverity leaf_hashes length"))?;
    if leaf_hashes.len() != expected_leaf_bytes {
        bail!(
            "Invalid fsverity leaf_hashes length: {} (expected {expected_leaf_bytes})",
            leaf_hashes.len()
        );
    }

    // Rebuild the Merkle root from `leaf_hashes` and verify that it matches the descriptor's root
    // digest before caching `leaf_hashes` for per-block verification during page faults.
    MerkleVerifier::new(&root_digest[..digest_len], leaf_hashes, hasher)
        .map_err(|status| anyhow!("Fsverity merkle tree validation failed: {status}"))
}

/// Asynchronously reads, optionally decrypts, and validates a file's fsverity metadata from
/// `metadata_extents` (`AttributeId::FSVERITY_MERKLE`), invoking `callback` with the resulting
/// [`Transform::Fsverity`] once the Merkle tree has been verified against its root digest, or
/// `Err(zx::Status)` (`CANCELED` on cancellation, `IO` on storage read errors, `IO_DATA_INTEGRITY`
/// on invalid/corrupted metadata).
pub fn read_fsverity_metadata(
    service: &(impl BlockService + ?Sized),
    metadata_extents: &Extents,
    stored_data_size: u64,
    cipher: Option<Arc<dyn Cipher>>,
    callback: impl FnOnce(Result<Transform, zx::Status>) + Send + 'static,
) {
    read_fsverity_metadata_boxed(
        service,
        metadata_extents,
        stored_data_size,
        cipher,
        Box::new(callback),
    );
}

fn read_fsverity_metadata_boxed(
    service: &(impl BlockService + ?Sized),
    metadata_extents: &Extents,
    stored_data_size: u64,
    cipher: Option<Arc<dyn Cipher>>,
    callback: Box<dyn FnOnce(Result<Transform, zx::Status>) + Send>,
) {
    let mut total_metadata_len = 0u64;
    for extent in metadata_extents.iter_extents(0) {
        if !matches!(extent.device_extent(), DeviceExtent::Block(_)) {
            log::error!(
                "Fsverity metadata extents must be block-backed, got {:?}",
                extent.device_extent()
            );
            callback(Err(zx::Status::IO_DATA_INTEGRITY));
            return;
        }
        let Some(new_len) = total_metadata_len.checked_add(extent.len()) else {
            log::error!("Overflow calculating fsverity metadata length");
            callback(Err(zx::Status::IO_DATA_INTEGRITY));
            return;
        };
        total_metadata_len = new_len;
    }
    if total_metadata_len == 0
        || total_metadata_len > MAX_FSVERITY_METADATA_SIZE
        || !total_metadata_len.is_multiple_of(BLOCK_SIZE)
    {
        log::error!("Invalid fsverity metadata length: {total_metadata_len}");
        callback(Err(zx::Status::IO_DATA_INTEGRITY));
        return;
    }

    let total_len = total_metadata_len as usize;
    let mut callback = Some(callback);
    let mut metadata_bytes = Some(Vec::with_capacity(total_len));
    let mut current_offset = 0u64;
    read_aligned_range(metadata_extents, 0..total_metadata_len, service, move |res| {
        let mut buffer = match res {
            Ok(buffer) => buffer,
            Err(error) => {
                let status = if is_cancelled(&error) {
                    zx::Status::CANCELED
                } else {
                    log::error!(error:?; "Failed to read fsverity metadata blocks");
                    zx::Status::IO
                };
                if let Some(cb) = callback.take() {
                    cb(Err(status));
                }
                return ControlFlow::Break(());
            }
        };
        if let Some(cipher) = &cipher {
            // Fxfs encrypts `AttributeId::FSVERITY_MERKLE` with the file's data key using
            // `FSVERITY_MERKLE_ATTRIBUTE_ID` in the AES-XTS tweak and the logical offset within
            // the Merkle attribute.
            if let Err(error) = cipher.decrypt(
                0,
                FSVERITY_MERKLE_ATTRIBUTE_ID,
                0,
                current_offset,
                buffer.as_mut_ptr_slice(),
            ) {
                log::error!(error:?; "Failed to decrypt fsverity metadata");
                if let Some(cb) = callback.take() {
                    cb(Err(zx::Status::IO_DATA_INTEGRITY));
                }
                return ControlFlow::Break(());
            }
        }
        current_offset += buffer.len() as u64;
        let bytes = metadata_bytes.as_mut().unwrap();
        let copy_len = min(buffer.len(), total_len - bytes.len());
        buffer.as_ptr_slice().subslice(0..copy_len).append_to(bytes);
        if bytes.len() < total_len {
            return ControlFlow::Continue(());
        }
        drop(buffer);

        let metadata_bytes = metadata_bytes.take().unwrap();
        if let Some(cb) = callback.take() {
            match decode_fsverity_metadata(metadata_bytes, stored_data_size) {
                Ok(verifier) => {
                    cb(Ok(Transform::Fsverity { cipher: cipher.clone(), verifier }));
                }
                Err(error) => {
                    log::error!(error:?; "Failed to decode fsverity metadata");
                    cb(Err(zx::Status::IO_DATA_INTEGRITY));
                }
            }
        }
        ControlFlow::Break(())
    });
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::file::DATA_ATTRIBUTE_ID;
    use crate::file::tests::DelayedBlockService;
    use crate::reader::OwnedBuffer;
    use crate::reader::tests::FakeBlockService;
    use crate::testing::{
        TestDeliveryHandler, TestVecBuffer, serialize_fsverity_metadata,
        serialize_fsverity_metadata_with_algorithm,
    };
    use crate::{
        DeliveryHandler, ENCRYPTION_KEY_SIZE, Extent, File, Files, MappingCommand,
        RawMappingCommand, process_mapping_command,
    };
    use fuchsia_sync::Mutex;
    use fxfs_crypto::{FxfsCipher, derive_xts_key};
    use std::ops::Range;
    use std::sync::atomic::{AtomicBool, Ordering};
    use storage_ptr_slice::MutPtrByteSlice;
    use storage_units::BlockSize;
    use vmo_fifo::{Receiver, SyncSender};

    fn send_fsverity_mappings_command<S: BlockService + ?Sized + 'static, D: DeliveryHandler>(
        files: &Arc<Files<S, D>>,
        key: u64,
        stored_size: u64,
        data_extents: &Extents,
        metadata_extents: &Extents,
        encryption_key: Option<&[u8; ENCRYPTION_KEY_SIZE]>,
    ) -> Result<(), Error> {
        let mut payload_bytes = Vec::new();
        for w in Extents::encode_extents(data_extents) {
            payload_bytes.extend_from_slice(&w.to_le_bytes());
        }
        for w in Extents::encode_extents(metadata_extents) {
            payload_bytes.extend_from_slice(&w.to_le_bytes());
        }
        if let Some(raw_key) = encryption_key {
            payload_bytes.extend_from_slice(raw_key);
        }

        let vmo = zx::Vmo::create(65536).unwrap();
        let mut sender = SyncSender::<RawMappingCommand>::new(
            vmo.duplicate_handle(zx::Rights::SAME_RIGHTS).unwrap(),
            vmo_fifo::Alignment::SIZE_1KIB,
            16,
        )
        .unwrap();
        let mut payload_buf = sender.reserve_payload(payload_bytes.len()).unwrap();
        payload_buf.data().copy_from_slice(&payload_bytes);
        let cmd = MappingCommand::FsverityMappings {
            key,
            offset: payload_buf.offset(),
            stored_size,
            device_offset: 0,
            metadata_count: metadata_extents.len() as u32,
            extent_count: data_extents.len() as u32,
            encrypted: encryption_key.is_some(),
        };
        payload_buf.commit(cmd.into()).unwrap();

        let receiver = Arc::new(Receiver::<RawMappingCommand>::new(vmo, 16).unwrap());
        let msg = receiver.claim().unwrap();
        process_mapping_command(msg, &receiver, files)
    }

    #[test]
    fn test_read_range_fsverity_block_service_error() {
        struct FailingBlockService;
        impl BlockService for FailingBlockService {
            fn allocate_buffer(&self, max_len: usize) -> Result<OwnedBuffer, Error> {
                FakeBlockService::new(vec![0u8; max_len]).allocate_buffer(max_len)
            }
            fn read_blocks(
                &self,
                _device_offset: u64,
                _dest_buffer: OwnedBuffer,
                _on_complete: Box<dyn FnOnce(Result<OwnedBuffer, Error>) + Send>,
            ) -> Result<(), Error> {
                Err(anyhow!("block read failure"))
            }
        }

        // Storage read failure on an fsverity file must report `zx::Status::IO` rather than
        // `zx::Status::IO_DATA_INTEGRITY`.
        let extents = Extents::try_new([Extent::new(0..8192, Some(0))], 0).unwrap();
        let merkle_attr = serialize_fsverity_metadata(&vec![0x11u8; 8192], 8192, &[]);
        let verifier = decode_fsverity_metadata(merkle_attr, 8192).unwrap();
        let fsverity_file =
            Arc::new(File::new(extents, 8192, Transform::Fsverity { cipher: None, verifier }));
        let (fsverity_req, fsverity_rx) = TestVecBuffer::new_with_range(0..8192);
        fsverity_file.read_range(&FailingBlockService, fsverity_req);
        assert_eq!(fsverity_rx.commits().len(), 0);
        assert_eq!(fsverity_rx.failure_status(), Some(zx::Status::IO));
    }

    #[fuchsia::test]
    fn test_fsverity_mappings_encrypted_read_and_corruption() {
        // 3 blocks: block 0 allocated at device offset 0, block 1 sparse hole, block 2 allocated
        // at device offset 4096 (with unaligned file size 10000).
        // Blocks 2 and 3 on device (8192..16384) hold the fsverity merkle tree + descriptor.
        let stored_size = 10000u64;
        let aligned_size = 3 * BLOCK_SIZE;
        let mut plaintext = vec![0u8; aligned_size as usize];
        plaintext[0..4096].fill(0xA5);

        // Block 1 (4096..8192) is sparse zeros.
        plaintext[8192..10000].fill(0x5A);

        let salt = [0x11u8; 8];
        let merkle_attr =
            serialize_fsverity_metadata(&plaintext[..stored_size as usize], stored_size, &salt);
        assert_eq!(merkle_attr.len(), (2 * BLOCK_SIZE) as usize);

        let key_bytes = derive_xts_key(&[0x42u8; 32]).unwrap();
        let cipher = FxfsCipher::from(&key_bytes);
        let mut device_data = vec![0u8; (4 * BLOCK_SIZE) as usize];
        device_data[0..4096].copy_from_slice(&plaintext[0..4096]);
        cipher
            .encrypt(0, DATA_ATTRIBUTE_ID, 0, 0, MutPtrByteSlice::from(&mut device_data[0..4096]))
            .unwrap();
        device_data[4096..8192].copy_from_slice(&plaintext[8192..12288]);

        // Non-zero plaintext bytes past `stored_size` before encryption verify that post-EOF bytes
        // are zeroed after block decryption and before fsverity Merkle verification.
        device_data[4096 + (10000 - 8192)..8192].fill(0xEE);
        cipher
            .encrypt(
                0,
                DATA_ATTRIBUTE_ID,
                4096,
                8192,
                MutPtrByteSlice::from(&mut device_data[4096..8192]),
            )
            .unwrap();
        device_data[8192..16384].copy_from_slice(&merkle_attr);
        cipher
            .encrypt(
                0,
                FSVERITY_MERKLE_ATTRIBUTE_ID,
                8192,
                0,
                MutPtrByteSlice::from(&mut device_data[8192..16384]),
            )
            .unwrap();

        let extents = Extents::try_new(
            [
                Extent::new(0..4096, Some(0)),
                Extent::new(4096..8192, None),
                Extent::new(8192..12288, Some(4096)),
            ],
            0,
        )
        .unwrap();
        let metadata_extents = Extents::try_new([Extent::new(0..8192, Some(8192))], 0).unwrap();

        let service = Arc::new(FakeBlockService::new(device_data.clone()));
        let files = Arc::new(Files::new(
            service,
            TestDeliveryHandler(|_k, r| TestVecBuffer::new_with_range(r).0),
            zx::Port::create(),
        ));
        send_fsverity_mappings_command(
            &files,
            77,
            stored_size,
            &extents,
            &metadata_extents,
            Some(key_bytes.as_bytes()),
        )
        .unwrap();

        let file = files.get_file(77).expect("fsverity file should be loaded");
        let (buf, result) = TestVecBuffer::new_with_range(0..aligned_size);
        file.read_range(files.service().as_ref(), buf);
        assert_eq!(result.output(), plaintext);

        // Corrupt the first data block on disk and verify that Merkle verification rejects the
        // read.
        let mut corrupted_device_data = device_data.clone();
        corrupted_device_data[0] ^= 0xFF;
        let bad_service = FakeBlockService::new(corrupted_device_data);
        let (buf2, result2) = TestVecBuffer::new_with_range(0..aligned_size);
        file.read_range(&bad_service, buf2);
        assert!(result2.commits().is_empty(), "Corrupted fsverity block must not be committed");
        assert_eq!(result2.failure_status(), Some(zx::Status::IO_DATA_INTEGRITY));

        // Corrupt the merkle leaf block on disk and verify that metadata loading rejects the tree.
        let mut corrupted_merkle_device_data = device_data;
        corrupted_merkle_device_data[8192] ^= 0xFF;
        let bad_merkle_service = Arc::new(FakeBlockService::new(corrupted_merkle_device_data));
        let bad_files = Arc::new(Files::new(
            bad_merkle_service,
            TestDeliveryHandler(|_k, r| TestVecBuffer::new_with_range(r).0),
            zx::Port::create(),
        ));
        send_fsverity_mappings_command(
            &bad_files,
            78,
            stored_size,
            &extents,
            &metadata_extents,
            Some(key_bytes.as_bytes()),
        )
        .unwrap();
        assert!(
            bad_files.get_file(78).is_none(),
            "Corrupted fsverity merkle tree must fail to load"
        );
        assert_eq!(bad_files.failed_status(78), Some(zx::Status::IO_DATA_INTEGRITY));
    }

    #[fuchsia::test]
    fn test_fsverity_mappings_unencrypted_single_block() {
        // Single-block unaligned fsverity files have no separate leaf layer on disk (their single
        // leaf digest is the descriptor's root digest).
        let stored_size = 3000u64;
        let mut expected_plaintext = vec![0u8; BLOCK_SIZE as usize];
        expected_plaintext[..stored_size as usize].fill(0x3C);

        let merkle_attr = serialize_fsverity_metadata(
            &expected_plaintext[..stored_size as usize],
            stored_size,
            &[],
        );
        assert_eq!(merkle_attr.len(), BLOCK_SIZE as usize);

        let mut device_data = vec![0u8; (2 * BLOCK_SIZE) as usize];
        device_data[0..4096].copy_from_slice(&expected_plaintext);
        device_data[3000..4096].fill(0xEE);
        device_data[4096..8192].copy_from_slice(&merkle_attr);

        let data_extents = Extents::try_new([Extent::new(0..4096, Some(0))], 0).unwrap();
        let metadata_extents = Extents::try_new([Extent::new(0..4096, Some(4096))], 0).unwrap();

        let service = Arc::new(FakeBlockService::new(device_data.clone()));
        let files = Arc::new(Files::new(
            service,
            TestDeliveryHandler(|_k, r| TestVecBuffer::new_with_range(r).0),
            zx::Port::create(),
        ));
        send_fsverity_mappings_command(
            &files,
            80,
            stored_size,
            &data_extents,
            &metadata_extents,
            None,
        )
        .unwrap();

        let file = files.get_file(80).expect("unencrypted single-block fsverity file should load");
        assert!(file.cipher().is_none());
        let (buf, result) = TestVecBuffer::new_with_range(0..BLOCK_SIZE);
        file.read_range(files.service().as_ref(), buf);
        assert_eq!(result.output(), expected_plaintext);

        // Corrupt the single block and verify that Merkle verification rejects it.
        let mut corrupted_device_data = device_data;
        corrupted_device_data[100] ^= 0xFF;
        let bad_service = FakeBlockService::new(corrupted_device_data);
        let (buf2, result2) = TestVecBuffer::new_with_range(0..BLOCK_SIZE);
        file.read_range(&bad_service, buf2);
        assert!(result2.commits().is_empty());
        assert_eq!(result2.failure_status(), Some(zx::Status::IO_DATA_INTEGRITY));
    }

    #[fuchsia::test]
    fn test_fsverity_mappings_invalid_metadata_rejected() {
        let stored_size = BLOCK_SIZE;
        let data = vec![0x77u8; BLOCK_SIZE as usize];

        // Build a descriptor whose `file_size` mismatches `stored_size`.
        let mismatched_merkle_attr = serialize_fsverity_metadata(&data, stored_size - 1, &[]);
        let mut device_data = vec![0u8; (2 * BLOCK_SIZE) as usize];
        device_data[0..4096].copy_from_slice(&data);
        device_data[4096..8192].copy_from_slice(&mismatched_merkle_attr);

        let data_extents = Extents::try_new([Extent::new(0..4096, Some(0))], 0).unwrap();
        let empty_metadata_extents = Extents::default();
        let sparse_metadata_extents = Extents::try_new([Extent::new(0..4096, None)], 0).unwrap();
        let valid_metadata_extents =
            Extents::try_new([Extent::new(0..4096, Some(4096))], 0).unwrap();

        let service = Arc::new(FakeBlockService::new(device_data));
        let files = Arc::new(Files::new(
            service,
            TestDeliveryHandler(|_k, r| TestVecBuffer::new_with_range(r).0),
            zx::Port::create(),
        ));

        // 1. `metadata_count == 0` must fail synchronously in `process_mapping_command`.
        assert!(
            send_fsverity_mappings_command(
                &files,
                90,
                stored_size,
                &data_extents,
                &empty_metadata_extents,
                None,
            )
            .is_err()
        );
        assert_eq!(files.failed_status(90), Some(zx::Status::IO_DATA_INTEGRITY));

        // 2. Sparse metadata extents must be rejected during `read_fsverity_metadata`.
        send_fsverity_mappings_command(
            &files,
            91,
            stored_size,
            &data_extents,
            &sparse_metadata_extents,
            None,
        )
        .unwrap();
        assert!(files.get_file(91).is_none());
        assert_eq!(files.failed_status(91), Some(zx::Status::IO_DATA_INTEGRITY));

        // 3. Mismatched `stored_size` vs `descriptor.file_size()` must be rejected.
        send_fsverity_mappings_command(
            &files,
            92,
            stored_size,
            &data_extents,
            &valid_metadata_extents,
            None,
        )
        .unwrap();
        assert!(files.get_file(92).is_none());
        assert_eq!(files.failed_status(92), Some(zx::Status::IO_DATA_INTEGRITY));
    }

    #[fuchsia::test]
    async fn test_fsverity_corrupt_metadata_fails_queued_and_subsequent_page_requests() {
        struct TrackingHandler {
            failed_blobs: Mutex<Vec<(u64, zx::Status)>>,
            failed_requests: Mutex<Vec<(u64, zx::Status, Range<u64>)>>,
            unregistered: AtomicBool,
        }
        impl DeliveryHandler for TrackingHandler {
            type Request = TestVecBuffer;
            type BlobRegistration = ();
            fn get_page_request(self: &Arc<Self>, _key: u64, range: Range<u64>) -> TestVecBuffer {
                TestVecBuffer::new_with_range(range).0
            }
            fn prepare_register_blob(
                &self,
                _key: u64,
                _max_leaf_bytes: usize,
            ) -> Result<(), Error> {
                Ok(())
            }
            fn fail_blob(&self, key: u64, status: zx::Status) {
                self.failed_blobs.lock().push((key, status));
            }
            fn fail_page_request(&self, key: u64, status: zx::Status, range: Range<u64>) {
                self.failed_requests.lock().push((key, status, range));
            }
            fn unregister_file(&self, _key: u64) {
                self.unregistered.store(true, Ordering::Relaxed);
            }
        }

        // Use a 2-block file so `merkle_attr` has a separate leaf-digest layer (block 0) and
        // descriptor block (block 1); corrupting leaf 0 causes `MerkleVerifier::new` in
        // `decode_fsverity_metadata` to fail root validation with `IO_DATA_INTEGRITY`.
        let stored_size = 2 * BLOCK_SIZE;
        let data = vec![0x55u8; stored_size as usize];
        let mut merkle_attr = serialize_fsverity_metadata(&data, stored_size, &[]);
        assert_eq!(merkle_attr.len(), (2 * BLOCK_SIZE) as usize);
        merkle_attr[0] ^= 0xFF;

        let mut device_data = vec![0u8; (4 * BLOCK_SIZE) as usize];
        device_data[0..8192].copy_from_slice(&data);
        device_data[8192..16384].copy_from_slice(&merkle_attr);

        let service = DelayedBlockService::new(device_data);
        let handler = Arc::new(TrackingHandler {
            failed_blobs: Mutex::new(Vec::new()),
            failed_requests: Mutex::new(Vec::new()),
            unregistered: AtomicBool::new(false),
        });
        let files = Arc::new(Files::new_with_shared_handler(
            service.clone(),
            handler.clone(),
            zx::Port::create(),
        ));

        let data_extents = Extents::try_new([Extent::new(0..8192, Some(0))], 0).unwrap();
        let metadata_extents = Extents::try_new([Extent::new(0..8192, Some(8192))], 0).unwrap();

        let key = 95u64;
        send_fsverity_mappings_command(
            &files,
            key,
            stored_size,
            &data_extents,
            &metadata_extents,
            None,
        )
        .unwrap();
        assert!(files.is_loading(key));

        // Queue a page request while metadata is still loading.
        files.handle_page_request(key, 0..4096);
        assert!(files.has_queued_page_requests(key));

        // Complete the metadata read; `decode_fsverity_metadata` will fail.
        service.wait_and_trigger_sync();

        assert!(!files.is_loading(key));
        assert_eq!(files.failed_status(key), Some(zx::Status::IO_DATA_INTEGRITY));

        // The file must remain registered in `delivery_handler` until `CloseBlob` (`remove`) so
        // `DirectPager` can fail both queued and subsequent page requests on its VMO.
        assert!(!handler.unregistered.load(Ordering::Relaxed));

        // The transition must have notified `delivery_handler` with `IO_DATA_INTEGRITY`.
        assert_eq!(&*handler.failed_blobs.lock(), &[(key, zx::Status::IO_DATA_INTEGRITY)]);

        // Any subsequent page request arriving before `CloseBlob` must also fail immediately with
        // `IO_DATA_INTEGRITY` rather than re-entering `Loading` and hanging.
        files.handle_page_request(key, 0..4096);
        assert!(!files.is_loading(key));
        assert_eq!(
            &*handler.failed_requests.lock(),
            &[(key, zx::Status::IO_DATA_INTEGRITY, 0..4096)]
        );
        assert!(files.wait_for_file(key).await.is_err());

        // `remove` (`CloseBlob`) finally unregisters the file and clears the failed entry.
        files.remove(key);
        assert!(handler.unregistered.load(Ordering::Relaxed));
        assert_eq!(files.failed_status(key), None);
    }

    #[fuchsia::test]
    async fn test_fsverity_metadata_io_error_fails_with_io_status() {
        struct FailingBlockService;
        impl BlockService for FailingBlockService {
            fn allocate_buffer(&self, max_len: usize) -> Result<OwnedBuffer, Error> {
                FakeBlockService::new(vec![0u8; max_len]).allocate_buffer(max_len)
            }
            fn read_blocks(
                &self,
                _device_offset: u64,
                _dest_buffer: OwnedBuffer,
                on_complete: Box<dyn FnOnce(Result<OwnedBuffer, Error>) + Send>,
            ) -> Result<(), Error> {
                on_complete(Err(anyhow!("simulated metadata block I/O failure")));
                Ok(())
            }
        }

        struct TrackingHandler {
            failed_blobs: Mutex<Vec<(u64, zx::Status)>>,
            failed_requests: Mutex<Vec<(u64, zx::Status, Range<u64>)>>,
        }
        impl DeliveryHandler for TrackingHandler {
            type Request = TestVecBuffer;
            type BlobRegistration = ();
            fn get_page_request(self: &Arc<Self>, _key: u64, range: Range<u64>) -> TestVecBuffer {
                TestVecBuffer::new_with_range(range).0
            }
            fn prepare_register_blob(
                &self,
                _key: u64,
                _max_leaf_bytes: usize,
            ) -> Result<(), Error> {
                Ok(())
            }
            fn fail_blob(&self, key: u64, status: zx::Status) {
                self.failed_blobs.lock().push((key, status));
            }
            fn fail_page_request(&self, key: u64, status: zx::Status, range: Range<u64>) {
                self.failed_requests.lock().push((key, status, range));
            }
        }

        let handler = Arc::new(TrackingHandler {
            failed_blobs: Mutex::new(Vec::new()),
            failed_requests: Mutex::new(Vec::new()),
        });
        let files = Arc::new(Files::new_with_shared_handler(
            Arc::new(FailingBlockService),
            handler.clone(),
            zx::Port::create(),
        ));

        let key = 96u64;

        // Queue a page request before `FsverityMappings` arrives so it is held in `Loading`.
        files.handle_page_request(key, 0..4096);
        assert!(files.has_queued_page_requests(key));

        let data_extents = Extents::try_new([Extent::new(0..4096, Some(0))], 0).unwrap();
        let metadata_extents = Extents::try_new([Extent::new(0..4096, Some(4096))], 0).unwrap();
        send_fsverity_mappings_command(
            &files,
            key,
            BLOCK_SIZE,
            &data_extents,
            &metadata_extents,
            None,
        )
        .unwrap();

        // Storage I/O failure while reading metadata must record `zx::Status::IO` (not
        // `IO_DATA_INTEGRITY`) for both the queued transition and subsequent requests.
        assert_eq!(files.failed_status(key), Some(zx::Status::IO));
        assert_eq!(&*handler.failed_blobs.lock(), &[(key, zx::Status::IO)]);

        files.handle_page_request(key, 0..4096);
        assert_eq!(&*handler.failed_requests.lock(), &[(key, zx::Status::IO, 0..4096)]);
        assert!(files.wait_for_file(key).await.is_err());
    }

    #[fuchsia::test]
    fn test_fsverity_multi_level_sha512_streaming_and_16k_page_size() {
        // 66 blocks with SHA-512 (64-byte digests, 64 digests per 4 KiB block) produces a 3-level
        // Merkle tree (2 leaf blocks + 1 intermediate block + 1 descriptor block = 16 KiB).
        let stored_size = 66 * BLOCK_SIZE + 500;
        let aligned_size = stored_size.next_multiple_of(BLOCK_SIZE);
        let mut plaintext: Vec<u8> = (0..aligned_size as usize).map(|i| (i % 251) as u8).collect();
        plaintext[stored_size as usize..].fill(0);

        let salt = [0x37u8; 13];
        let merkle_attr = serialize_fsverity_metadata_with_algorithm(
            &plaintext[..stored_size as usize],
            stored_size,
            &salt,
            2,
        );
        assert_eq!(merkle_attr.len(), (4 * BLOCK_SIZE) as usize);

        let key_bytes = derive_xts_key(&[0x99u8; 32]).unwrap();
        let cipher = FxfsCipher::from(&key_bytes);
        let mut device_data = vec![0u8; aligned_size as usize + merkle_attr.len()];
        device_data[..aligned_size as usize].copy_from_slice(&plaintext);

        // Fill post-EOF bytes before encryption to verify post-decryption zeroing.
        device_data[stored_size as usize..aligned_size as usize].fill(0xEE);
        cipher
            .encrypt(
                0,
                DATA_ATTRIBUTE_ID,
                0,
                0,
                MutPtrByteSlice::from(&mut device_data[..aligned_size as usize]),
            )
            .unwrap();
        device_data[aligned_size as usize..].copy_from_slice(&merkle_attr);
        cipher
            .encrypt(
                0,
                FSVERITY_MERKLE_ATTRIBUTE_ID,
                aligned_size,
                0,
                MutPtrByteSlice::from(&mut device_data[aligned_size as usize..]),
            )
            .unwrap();

        let data_extents = Extents::try_new([Extent::new(0..aligned_size, Some(0))], 0).unwrap();
        let meta_extents =
            Extents::try_new([Extent::new(0..merkle_attr.len() as u64, Some(aligned_size))], 0)
                .unwrap();

        // Cap buffer allocations to 4 KiB to exercise multi-chunk streaming metadata & data reads.
        let service = Arc::new(FakeBlockService::new_with_cap(device_data, Some(4096)));
        let files = Arc::new(Files::new(
            service,
            TestDeliveryHandler(|_k, r| TestVecBuffer::new_with_range(r).0),
            zx::Port::create(),
        ));
        send_fsverity_mappings_command(
            &files,
            110,
            stored_size,
            &data_extents,
            &meta_extents,
            Some(key_bytes.as_bytes()),
        )
        .unwrap();

        let file = files.get_file(110).expect("multi-level SHA-512 fsverity file should load");
        let (buf, rx) = TestVecBuffer::new_with_range(0..aligned_size);
        file.read_range(files.service().as_ref(), buf);
        assert_eq!(rx.output(), plaintext);

        // Also test 16 KiB `page_size` on the final partial 16 KiB page (blocks 64..67 = 12 KiB
        // stored on disk, padded to 16 KiB in memory).
        let tail_start = 64 * BLOCK_SIZE;
        let (req16, rx16) = TestVecBuffer::new_with_range(tail_start..tail_start + 4096);
        file.read_single_window_for_page_size(
            16384,
            BlockSize::SIZE_16KIB,
            files.service().as_ref(),
            req16,
            &|_| {},
        );
        let mut expected_tail = plaintext[tail_start as usize..].to_vec();
        expected_tail.resize(16384, 0);
        assert_eq!(rx16.output(), expected_tail);
    }

    #[fuchsia::test]
    fn test_fsverity_metadata_bounds_and_inline_tail_rejected() {
        let service = Arc::new(FakeBlockService::new(vec![0u8; 8192]));
        let files = Arc::new(Files::new(
            service,
            TestDeliveryHandler(|_k, r| TestVecBuffer::new_with_range(r).0),
            zx::Port::create(),
        ));
        let data_extents = Extents::try_new([Extent::new(0..4096, Some(0))], 0).unwrap();

        // 1. `InlineTail` metadata extent must be rejected.
        let inline_meta =
            Extents::try_new([Extent::new(0..4096, DeviceExtent::InlineTail(128))], 0).unwrap();
        send_fsverity_mappings_command(&files, 120, 4096, &data_extents, &inline_meta, None)
            .unwrap();
        assert_eq!(files.failed_status(120), Some(zx::Status::IO_DATA_INTEGRITY));

        // 2. Metadata exceeding `MAX_FSVERITY_METADATA_SIZE` must be rejected before reading.
        let oversized_len = MAX_FSVERITY_METADATA_SIZE + BLOCK_SIZE;
        let oversized_meta = Extents::try_new([Extent::new(0..oversized_len, Some(0))], 0).unwrap();
        send_fsverity_mappings_command(&files, 121, 4096, &data_extents, &oversized_meta, None)
            .unwrap();
        assert_eq!(files.failed_status(121), Some(zx::Status::IO_DATA_INTEGRITY));
    }

    #[fuchsia::test]
    fn test_read_fsverity_metadata_canceled_aborts_loading() {
        struct CancelingBlockService(FakeBlockService);

        impl BlockService for CancelingBlockService {
            fn allocate_buffer(&self, max_len: usize) -> Result<OwnedBuffer, Error> {
                self.0.allocate_buffer(max_len)
            }

            fn read_blocks(
                &self,
                _device_offset: u64,
                _dest_buffer: OwnedBuffer,
                on_complete: Box<dyn FnOnce(Result<OwnedBuffer, Error>) + Send>,
            ) -> Result<(), Error> {
                on_complete(Err(zx::Status::CANCELED.into()));
                Ok(())
            }
        }

        let service = Arc::new(CancelingBlockService(FakeBlockService::new(vec![0u8; 8192])));
        let files = Arc::new(Files::new(
            service.clone(),
            TestDeliveryHandler(|_k, r| TestVecBuffer::new_with_range(r).0),
            zx::Port::create(),
        ));
        let data_extents = Extents::try_new([Extent::new(0..4096, Some(0))], 0).unwrap();
        let meta_extents = Extents::try_new([Extent::new(0..4096, Some(BLOCK_SIZE))], 0).unwrap();

        // Direct `read_fsverity_metadata` reports `Err(CANCELED)` without logging an error.
        let (tx, rx) = std::sync::mpsc::channel();
        read_fsverity_metadata(service.as_ref(), &meta_extents, 4096, None, move |res| {
            let _ = tx.send(res);
        });
        assert_eq!(
            rx.recv().expect("callback should be invoked").err(),
            Some(zx::Status::CANCELED)
        );

        // `process_mapping_command` aborts loading cleanly (no `Failed(IO)` state recorded).
        send_fsverity_mappings_command(&files, 122, 4096, &data_extents, &meta_extents, None)
            .unwrap();
        assert!(!files.is_loading(122));
        assert_eq!(files.failed_status(122), None);
        assert!(files.get_file(122).is_none());
    }
}
