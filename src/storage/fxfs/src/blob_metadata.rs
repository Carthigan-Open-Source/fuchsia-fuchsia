// Copyright 2026 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

use crate::errors::FxfsError;
use crate::object_store::{AttributeId, DataObjectHandle, LocalHandleOwner, StoreObjectHandle};
use crate::serialized_types::{Version, Versioned, VersionedLatest};
use anyhow::{Context, Error, bail};
use fuchsia_merkle::{Hash, LeafHashCollector};

pub use blob_metadata::{
    BlobFormat, BlobFormatV64, BlobMetadata, BlobMetadataV64, MAX_BLOB_SIZE, MerkleLeaves,
};
pub(crate) use blob_metadata::{BlobMetadataV53, BlobMetadataV66};

pub trait FxfsBlobMetadataExt: Sized {
    /// Reads the blob metadata from an attribute on `blob_object`. If the attribute doesn't exist
    /// then it's assumed to be `BlobMetadata::empty()`.
    fn read_from<S: LocalHandleOwner>(
        blob_object: &StoreObjectHandle<S>,
    ) -> impl std::future::Future<Output = Result<Self, Error>> + Send;

    /// Reads the blob metadata and its recorded uncompressed byte size from `blob_object`.
    ///
    /// Returns `Some(uncompressed_size)` from `ObjectValue::BlobMetadataAttribute` or a legacy
    /// compressed `BlobMetadata` payload, and `None` when `AttributeId::BLOB_METADATA` is absent
    /// (returning `BlobMetadata::empty()`) or is a legacy uncompressed record (where the
    /// uncompressed size equals the stored `AttributeId::DATA` size).
    fn read_with_uncompressed_size<S: LocalHandleOwner>(
        blob_object: &StoreObjectHandle<S>,
    ) -> impl std::future::Future<Output = Result<(Self, Option<u64>), Error>> + Send;

    /// Writes the metadata to a new `AttributeId::BLOB_METADATA` attribute on `blob_object`
    /// (which must not already exist), recording `uncompressed_size` inline on the attribute
    /// record. If the metadata is equal to `BlobMetadata::empty()` then the attribute isn't
    /// written.
    fn write_to<S: LocalHandleOwner>(
        &self,
        blob_object: &DataObjectHandle<S>,
        uncompressed_size: u64,
    ) -> impl std::future::Future<Output = Result<(), Error>> + Send;

    /// Returns the size of the serialized metadata. If the metadata is equal to
    /// `BlobMetadata::empty()` then the metadata won't get written, so 0 is returned.
    fn serialized_size(&self) -> Result<usize, Error>;
}

impl FxfsBlobMetadataExt for BlobMetadata {
    fn read_from<S: LocalHandleOwner>(
        blob_object: &StoreObjectHandle<S>,
    ) -> impl std::future::Future<Output = Result<Self, Error>> + Send {
        async move {
            let Some(serialized_metadata) =
                blob_object.read_attr(AttributeId::BLOB_METADATA).await?
            else {
                return Ok(Self::empty());
            };
            Ok(Self::deserialize_with_version(&mut &*serialized_metadata)?.0)
        }
    }

    fn read_with_uncompressed_size<S: LocalHandleOwner>(
        blob_object: &StoreObjectHandle<S>,
    ) -> impl std::future::Future<Output = Result<(Self, Option<u64>), Error>> + Send {
        async move {
            let Some((serialized_metadata, inline_uncompressed_size)) =
                blob_object.read_blob_metadata_attr().await?
            else {
                return Ok((Self::empty(), None));
            };
            if let Some(uncompressed_size) = inline_uncompressed_size {
                let (metadata, _) = Self::deserialize_with_version(&mut &*serialized_metadata)?;
                return Ok((metadata, Some(uncompressed_size)));
            }
            // Legacy blobs store plain `ObjectValue::Attribute` without an inline uncompressed
            // size; decode the legacy version directly to recover it before migrating to v66.
            let mut cursor = &*serialized_metadata;
            let version = Version::deserialize_from(&mut cursor)?;
            let v64 = match version.major {
                53..64 => BlobMetadataV53::deserialize_from(&mut cursor, version)?.into(),
                64..66 => BlobMetadataV64::deserialize_from(&mut cursor, version)?,
                _ => bail!(FxfsError::Inconsistent),
            };
            let uncompressed_size = v64.format.uncompressed_size();
            Ok((v64.into(), uncompressed_size))
        }
    }

    fn write_to<S: LocalHandleOwner>(
        &self,
        blob_object: &DataObjectHandle<S>,
        uncompressed_size: u64,
    ) -> impl std::future::Future<Output = Result<(), Error>> + Send {
        async move {
            if uncompressed_size > MAX_BLOB_SIZE {
                return Err(FxfsError::TooBig).with_context(|| {
                    format!(
                        "Blob uncompressed size {uncompressed_size} exceeds maximum size of \
                         {MAX_BLOB_SIZE} bytes"
                    )
                });
            }

            // Don't write the attribute when there's no metadata.
            if self.is_empty() {
                return Ok(());
            }
            let mut buf = Vec::new();
            self.serialize_with_version(&mut buf)?;
            blob_object
                .write_new_blob_metadata_attr(&buf, uncompressed_size)
                .await
                .context("Failed to write blob metadata attribute.")
        }
    }

    fn serialized_size(&self) -> Result<usize, Error> {
        if self.is_empty() {
            return Ok(0);
        }
        struct CountingWriter(usize);
        impl std::io::Write for CountingWriter {
            fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
                self.0 += buf.len();
                Ok(buf.len())
            }
            fn flush(&mut self) -> std::io::Result<()> {
                Ok(())
            }
        }
        let mut writer = CountingWriter(0);
        self.serialize_with_version(&mut writer)?;
        Ok(writer.0)
    }
}

impl Versioned for BlobMetadataV66 {
    fn max_serialized_size() -> Option<u64> {
        // There's no restriction on the size of the blob metadata.
        None
    }
}

impl Versioned for BlobMetadataV64 {
    fn max_serialized_size() -> Option<u64> {
        // There's no restriction on the size of the blob metadata.
        None
    }
}

impl Versioned for BlobMetadataV53 {
    fn max_serialized_size() -> Option<u64> {
        // There's no restriction on the size of the blob metadata.
        None
    }
}

#[derive(Default)]
pub struct BlobMetadataLeafHashCollector(MerkleLeaves);

impl BlobMetadataLeafHashCollector {
    pub fn new() -> Self {
        Self(Vec::new())
    }
}

impl LeafHashCollector for BlobMetadataLeafHashCollector {
    type Output = (Hash, MerkleLeaves);

    fn add_leaf_hash(&mut self, hash: Hash) {
        self.0.push(hash.into())
    }

    fn complete(mut self, root: Hash) -> Self::Output {
        // If the there's only 1 hash then it's the root and doesn't get stored in the metadata.
        if self.0.len() == 1 {
            debug_assert!(*root == self.0[0]);
            self.0 = Vec::new();
        }
        (root, self.0)
    }
}

#[cfg(test)]
mod tests {
    use super::{BlobFormatV64, BlobMetadata, BlobMetadataV64};
    use crate::blob_metadata::{
        BlobFormat, BlobMetadataLeafHashCollector, FxfsBlobMetadataExt, MAX_BLOB_SIZE,
    };
    use crate::errors::FxfsError;
    use crate::filesystem::{FxFilesystem, OpenFxFilesystem};
    use crate::fsck::fsck;
    use crate::object_handle::{ObjectHandle as _, WriteObjectHandle as _};
    use crate::object_store::transaction::{LockKey, Options, lock_keys};
    use crate::object_store::{
        AttributeId, AttributeKey, DataObjectHandle, Directory, HandleOptions, ObjectKey,
        ObjectStore, ObjectValue,
    };
    use crate::serialized_types::{Version, Versioned, VersionedLatest};
    use assert_matches::assert_matches;
    use fuchsia_merkle::MerkleRootBuilder;
    use storage_device::DeviceHolder;
    use storage_device::fake_device::FakeDevice;

    const TEST_DEVICE_BLOCK_SIZE: u32 = 512;
    const TEST_DEVICE_BLOCK_COUNT: u64 = 16 * 1024;
    const TEST_OBJECT_NAME: &str = "foo";

    async fn test_filesystem_with_block_count(block_count: u64) -> OpenFxFilesystem {
        let device = DeviceHolder::new(FakeDevice::new(block_count, TEST_DEVICE_BLOCK_SIZE));
        FxFilesystem::new_empty(device).await.expect("new_empty failed")
    }

    async fn test_filesystem_and_empty_object_with_block_count(
        block_count: u64,
    ) -> (OpenFxFilesystem, DataObjectHandle<ObjectStore>) {
        let fs = test_filesystem_with_block_count(block_count).await;
        let store = fs.root_store();

        let mut transaction = fs
            .root_store()
            .new_transaction(
                lock_keys![LockKey::object(
                    store.store_object_id(),
                    store.root_directory_object_id()
                )],
                Options::default(),
            )
            .await
            .expect("new_transaction failed");

        let object =
            ObjectStore::create_object(&store, &mut transaction, HandleOptions::default(), None)
                .await
                .expect("create_object failed");

        let root_directory =
            Directory::open(&store, store.root_directory_object_id()).await.expect("open failed");
        root_directory
            .add_child_file(&mut transaction, TEST_OBJECT_NAME, &object)
            .await
            .expect("add_child_file failed");

        transaction.commit().await.expect("commit failed");

        (fs, object)
    }

    async fn test_filesystem_and_empty_object() -> (OpenFxFilesystem, DataObjectHandle<ObjectStore>)
    {
        test_filesystem_and_empty_object_with_block_count(TEST_DEVICE_BLOCK_COUNT).await
    }

    #[fuchsia::test(threads = 3)]
    async fn test_write_read_zstd() {
        let (fs, object) = test_filesystem_and_empty_object().await;

        let metadata = BlobMetadata {
            merkle_leaves: vec![[1; 32], [2; 32], [3; 32], [4; 32]],
            format: BlobFormat::ChunkedZstd {
                chunk_size: 32 * 1024,
                compressed_offsets: vec![0, 100, 200, 400],
            },
        };
        let uncompressed_size = 128 * 1024;
        metadata.write_to(&object, uncompressed_size).await.expect("failed to write attribute");
        let (read_metadata, read_size) = BlobMetadata::read_with_uncompressed_size(&object)
            .await
            .expect("failed to read attribute");
        assert_eq!(read_metadata, metadata);
        assert_eq!(read_size, Some(uncompressed_size));

        fs.close().await.expect("close failed");
    }

    #[fuchsia::test(threads = 3)]
    async fn test_write_uncompressed_records_inline_size() {
        let (fs, object) = test_filesystem_and_empty_object().await;
        let expected_size = 16 * 1024u64;
        object.truncate(expected_size).await.expect("truncate failed");

        let metadata = BlobMetadata {
            merkle_leaves: vec![[1; 32], [2; 32]],
            format: BlobFormat::Uncompressed,
        };
        metadata.write_to(&object, expected_size).await.expect("failed to write attribute");

        let value = object
            .store()
            .tree()
            .find_value(&ObjectKey::attribute(
                object.object_id(),
                AttributeId::BLOB_METADATA,
                AttributeKey::Attribute,
            ))
            .await
            .expect("find_value failed")
            .expect("BLOB_METADATA attribute should exist");
        assert_matches!(
            value,
            ObjectValue::BlobMetadataAttribute { uncompressed_size, .. }
                if uncompressed_size == expected_size
        );
        let (read_metadata, read_size) = BlobMetadata::read_with_uncompressed_size(&object)
            .await
            .expect("failed to read attribute");
        assert_eq!(read_metadata, metadata);
        assert_eq!(read_size, Some(expected_size));

        fs.close().await.expect("close failed");
    }

    #[fuchsia::test(threads = 3)]
    async fn test_write_read_lz4() {
        let (fs, object) = test_filesystem_and_empty_object().await;

        let metadata = BlobMetadata {
            merkle_leaves: vec![[1; 32], [2; 32], [3; 32], [4; 32]],
            format: BlobFormat::ChunkedLz4WithRawChunks {
                chunk_size: 32 * 1024,
                compressed_offsets: vec![0, 100, 200, 400],
            },
        };
        let uncompressed_size = 128 * 1024;
        metadata.write_to(&object, uncompressed_size).await.expect("failed to write attribute");
        let (read_metadata, read_size) = BlobMetadata::read_with_uncompressed_size(&object)
            .await
            .expect("failed to read attribute");
        assert_eq!(read_metadata, metadata);
        assert_eq!(read_size, Some(uncompressed_size));

        fs.close().await.expect("close failed");
    }

    #[fuchsia::test(threads = 3)]
    async fn test_read_with_uncompressed_size_legacy_v64() {
        let (fs, object) = test_filesystem_and_empty_object().await;
        let legacy = BlobMetadataV64 {
            merkle_leaves: vec![[1; 32], [2; 32]],
            format: BlobFormatV64::ChunkedLz4WithRawChunks {
                uncompressed_size: 65536,
                chunk_size: 32768,
                compressed_offsets: vec![0, 100],
            },
        };
        let mut buf = Vec::new();
        Version { major: 64, minor: 0 }.serialize_into(&mut buf).expect("serialize version");
        legacy.serialize_into(&mut buf).expect("serialize v64 metadata");
        object
            .write_attr(AttributeId::BLOB_METADATA, &buf)
            .await
            .expect("write legacy attr failed");

        let (read_metadata, read_size) = BlobMetadata::read_with_uncompressed_size(&object)
            .await
            .expect("read legacy metadata failed");
        assert_eq!(read_metadata, legacy.into());
        assert_eq!(read_size, Some(65536));

        // Legacy uncompressed v64 payload records no uncompressed size, returning `None`.
        let legacy_uncompressed = BlobMetadataV64 {
            merkle_leaves: vec![[1; 32], [2; 32]],
            format: BlobFormatV64::Uncompressed,
        };
        let mut uncompressed_buf = Vec::new();
        Version { major: 64, minor: 0 }
            .serialize_into(&mut uncompressed_buf)
            .expect("serialize version");
        legacy_uncompressed
            .serialize_into(&mut uncompressed_buf)
            .expect("serialize legacy uncompressed metadata");
        object
            .write_attr(AttributeId::BLOB_METADATA, &uncompressed_buf)
            .await
            .expect("write legacy uncompressed attr failed");
        let (read_metadata, read_size) = BlobMetadata::read_with_uncompressed_size(&object)
            .await
            .expect("read legacy uncompressed metadata failed");
        assert_eq!(read_metadata, legacy_uncompressed.into());
        assert_eq!(read_size, None);

        fs.close().await.expect("close failed");
    }

    #[fuchsia::test(threads = 3)]
    async fn test_read_with_uncompressed_size_absent_v53_and_inconsistent_v66() {
        let (fs, object) = test_filesystem_and_empty_object().await;

        // Absent attribute returns empty metadata and `None`.
        let (empty_meta, empty_size) = BlobMetadata::read_with_uncompressed_size(&object)
            .await
            .expect("read absent metadata failed");
        assert_eq!(empty_meta, BlobMetadata::empty());
        assert_eq!(empty_size, None);

        // Legacy v53 (`53..64`) payload stored under plain `ObjectValue::Attribute` recovers
        // `uncompressed_size` and migrates to v66.
        let legacy_v53_as_v64 = BlobMetadataV64 {
            merkle_leaves: vec![[3; 32], [4; 32]],
            format: BlobFormatV64::ChunkedZstd {
                uncompressed_size: 65536,
                chunk_size: 32768,
                compressed_offsets: vec![0, 200],
            },
        };
        let mut buf = Vec::new();
        Version { major: 63, minor: 0 }.serialize_into(&mut buf).expect("serialize v63 version");
        legacy_v53_as_v64.serialize_into(&mut buf).expect("serialize v53-compatible metadata");
        object
            .write_attr(AttributeId::BLOB_METADATA, &buf)
            .await
            .expect("write legacy v53 attr failed");
        let (read_metadata, read_size) = BlobMetadata::read_with_uncompressed_size(&object)
            .await
            .expect("read legacy v53 metadata failed");
        assert_eq!(read_metadata, legacy_v53_as_v64.into());
        assert_eq!(read_size, Some(65536));

        // Legacy v65 payload (`BlobMetadataV64` serialized with version 65) stored under plain
        // `ObjectValue::Attribute` also recovers `uncompressed_size`.
        let legacy_v65_as_v64 = BlobMetadataV64 {
            merkle_leaves: vec![[7; 32], [8; 32]],
            format: BlobFormatV64::ChunkedLz4WithRawChunks {
                uncompressed_size: 65536,
                chunk_size: 32768,
                compressed_offsets: vec![0, 100],
            },
        };
        let mut v65_buf = Vec::new();
        Version { major: 65, minor: 0 }
            .serialize_into(&mut v65_buf)
            .expect("serialize v65 version");
        legacy_v65_as_v64.serialize_into(&mut v65_buf).expect("serialize v65 metadata");
        object
            .write_attr(AttributeId::BLOB_METADATA, &v65_buf)
            .await
            .expect("write legacy v65 attr failed");
        let (read_metadata, read_size) = BlobMetadata::read_with_uncompressed_size(&object)
            .await
            .expect("read legacy v65 metadata failed");
        assert_eq!(read_metadata, legacy_v65_as_v64.into());
        assert_eq!(read_size, Some(65536));

        // A plain `ObjectValue::Attribute` carrying a v66 payload (missing inline
        // `uncompressed_size`) is rejected as `FxfsError::Inconsistent`.
        let v66 = BlobMetadata {
            merkle_leaves: vec![[5; 32], [6; 32]],
            format: BlobFormat::Uncompressed,
        };
        let mut v66_buf = Vec::new();
        v66.serialize_with_version(&mut v66_buf).expect("serialize v66 metadata");
        object
            .write_attr(AttributeId::BLOB_METADATA, &v66_buf)
            .await
            .expect("write plain v66 attr failed");
        let err = BlobMetadata::read_with_uncompressed_size(&object)
            .await
            .expect_err("plain Attribute with v66 payload should fail");
        assert_matches!(err.downcast_ref::<FxfsError>(), Some(FxfsError::Inconsistent));

        fs.close().await.expect("close failed");
    }

    #[fuchsia::test]
    fn test_v53_and_v64_compatibility() {
        let v63 = Version { major: 63, minor: 0 };
        let v64 = Version { major: 64, minor: 0 };

        let make_lz4_v64 = || BlobMetadataV64 {
            merkle_leaves: vec![[1; 32], [2; 32]],
            format: BlobFormatV64::ChunkedLz4 {
                uncompressed_size: 65536,
                chunk_size: 32768,
                compressed_offsets: vec![0, 32898],
            },
        };
        let mut bytes = Vec::new();
        make_lz4_v64().serialize_into(&mut bytes).expect("serialize v64 lz4");
        assert_eq!(
            BlobMetadata::deserialize_from_version(&mut &bytes[..], v63).expect("decode v63"),
            BlobMetadata::from(make_lz4_v64())
        );
        assert_eq!(
            BlobMetadata::deserialize_from_version(&mut &bytes[..], v64).expect("decode v64"),
            BlobMetadata::from(make_lz4_v64())
        );

        // Older versions (< 64) can't decode blobs with raw chunks, while v64 can.
        let raw_v64 = BlobMetadataV64 {
            merkle_leaves: vec![[1; 32], [2; 32]],
            format: BlobFormatV64::ChunkedLz4WithRawChunks {
                uncompressed_size: 65536,
                chunk_size: 32768,
                compressed_offsets: vec![0, 100],
            },
        };
        let mut bytes = Vec::new();
        raw_v64.serialize_into(&mut bytes).expect("serialize v64 raw");
        assert!(BlobMetadata::deserialize_from_version(&mut &bytes[..], v63).is_err());
        assert_eq!(
            BlobMetadata::deserialize_from_version(&mut &bytes[..], v64).expect("decode v64 raw"),
            BlobMetadata::from(raw_v64)
        );
    }

    #[fuchsia::test(threads = 3)]
    async fn test_empty_attribute_is_not_written() {
        let (fs, object) = test_filesystem_and_empty_object().await;

        BlobMetadata::empty().write_to(&object, 0).await.expect("failed to write attribute");
        let result = object
            .read_attr(AttributeId::BLOB_METADATA)
            .await
            .expect("reading the attribute failed");
        assert_eq!(result, None);

        fs.close().await.expect("close failed");
    }

    #[fuchsia::test(threads = 3)]
    async fn test_read_corrupt_attribute_fails() {
        let (fs, object) = test_filesystem_and_empty_object().await;

        object
            .write_attr(AttributeId::BLOB_METADATA, b"garbage")
            .await
            .expect("failed to write attribute");
        BlobMetadata::read_from(&object).await.expect_err("reading the metadata should fail");

        fs.close().await.expect("close failed");
    }

    #[fuchsia::test]
    async fn test_serialized_size() {
        assert_matches!(BlobMetadata::empty().serialized_size(), Ok(0));
        assert_matches!(
            BlobMetadata {
                merkle_leaves: vec![[54; 32], [55; 32]],
                format: BlobFormat::Uncompressed,
            }
            .serialized_size(),
            // 4 bytes for the version.
            // 1 byte for the count of merkle leaves.
            // 64 bytes of merkle leaves.
            // 1 byte discriminant for the format.
            Ok(70)
        );
        assert_matches!(
            BlobMetadata {
                merkle_leaves: vec![[54; 32], [55; 32]],
                format: BlobFormat::ChunkedZstd {
                    chunk_size: 32 * 1024,
                    compressed_offsets: vec![0, 100, 200, 400],
                },
            }
            .serialized_size(),
            // 4 bytes for the version.
            // 1 byte for the count of merkle leaves.
            // 64 bytes of merkle leaves.
            // 1 byte discriminant for the format.
            // 3 bytes for the chunk size.
            // 1 byte for the count of compressed offsets.
            // 6 bytes of compressed offsets.
            Ok(80)
        );
    }

    #[fuchsia::test]
    fn test_leaf_hash_collector_with_only_root() {
        let data = vec![3; 4096];
        let (_root, leaves) =
            MerkleRootBuilder::new(BlobMetadataLeafHashCollector::new()).complete(&data);
        assert!(leaves.is_empty());
    }

    #[fuchsia::test]
    fn test_leaf_hash_collector_with_leaves() {
        let data = vec![3; 12 * 1024];
        let (_root, leaves) =
            MerkleRootBuilder::new(BlobMetadataLeafHashCollector::new()).complete(&data);
        assert_eq!(leaves.len(), 2);
    }

    #[fuchsia::test(threads = 3)]
    async fn test_write_and_read_large_blob_metadata() {
        // 32 MiB fake device to comfortably hold an ~8.5 MiB serialized `BlobMetadata` attribute
        // (corresponding to a compressed 2 GiB blob) alongside journal overhead.
        let (fs, object) = test_filesystem_and_empty_object_with_block_count(64 * 1024).await;

        let uncompressed_size = 2u64 * 1024 * 1024 * 1024;
        let merkle_leaves: Vec<[u8; 32]> = (0..262_144u32)
            .map(|i| {
                let mut leaf = [0u8; 32];
                leaf[..4].copy_from_slice(&i.to_le_bytes());
                leaf
            })
            .collect();
        let compressed_offsets: Vec<u64> = (0..65_536u64).map(|i| i * 16 * 1024).collect();
        let metadata = BlobMetadata {
            merkle_leaves,
            format: BlobFormat::ChunkedZstd { chunk_size: 32 * 1024, compressed_offsets },
        };

        let serialized_size = metadata.serialized_size().expect("serialized_size failed");
        assert!(
            serialized_size > 8 * 1024 * 1024,
            "expected serialized BlobMetadata ({serialized_size} bytes) to exceed 8 MiB"
        );

        metadata
            .write_to(&object, uncompressed_size)
            .await
            .expect("failed to write large metadata");
        assert_eq!(object.store().graveyard_count(), 0);

        let (read_metadata, read_size) = BlobMetadata::read_with_uncompressed_size(&object)
            .await
            .expect("failed to read large metadata");
        assert_eq!(read_metadata, metadata);
        assert_eq!(read_size, Some(uncompressed_size));

        fsck(fs.clone()).await.expect("fsck failed");
        fs.close().await.expect("close failed");
    }

    #[fuchsia::test]
    fn test_merkle_serialization() {}

    #[fuchsia::test(threads = 3)]
    async fn test_write_rejects_oversized_blob() {
        let (fs, object) = test_filesystem_and_empty_object().await;
        let err = BlobMetadata::empty()
            .write_to(&object, MAX_BLOB_SIZE + 1)
            .await
            .expect_err("expected oversized blob metadata write to fail");
        assert_matches!(err.root_cause().downcast_ref::<FxfsError>(), Some(FxfsError::TooBig));
        fs.close().await.expect("close failed");
    }
}
