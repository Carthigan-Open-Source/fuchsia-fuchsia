// Copyright 2026 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

pub mod zerocopy_serialization;

pub use delivery_blob::MAX_BLOB_SIZE;
use delivery_blob::compression::{ChunkedArchiveError, CompressionAlgorithm, CompressionInfo};
use fprint::TypeFingerprint;
use fxfs_macros::{Migrate, migrate_nodefault, migrate_to_version};
use serde::{Deserialize, Serialize};

pub type BlobMetadata = BlobMetadataV66;
pub type BlobFormat = BlobFormatV66;
pub type MerkleLeaves = Vec<[u8; 32]>;

#[derive(Serialize, Deserialize, Debug, Clone, PartialEq, Eq, TypeFingerprint)]
pub struct BlobMetadataV66 {
    #[serde(with = "zerocopy_serialization")]
    pub merkle_leaves: MerkleLeaves,
    pub format: BlobFormatV66,
}

impl BlobMetadata {
    pub fn empty() -> Self {
        Self { merkle_leaves: Vec::new(), format: BlobFormat::Uncompressed }
    }

    pub fn is_empty(&self) -> bool {
        *self == Self::empty()
    }
}

#[derive(Serialize, Deserialize, Debug, Clone, PartialEq, Eq, TypeFingerprint)]
pub enum BlobFormatV66 {
    Uncompressed,
    ChunkedZstd {
        chunk_size: u64,
        compressed_offsets: Vec<u64>,
    },
    /// Every chunk is LZ4 compressed, even if that makes it larger. Only written by older versions.
    ChunkedLz4 {
        chunk_size: u64,
        compressed_offsets: Vec<u64>,
    },
    /// Chunks that LZ4 can't make smaller are stored raw (uncompressed). `compressed_offsets[i]` is
    /// where chunk `i - 1` ends (0 for chunk 0), and a raw chunk starts at the next 4 KiB boundary
    /// at or after that.
    ChunkedLz4WithRawChunks {
        chunk_size: u64,
        compressed_offsets: Vec<u64>,
    },
}

impl BlobFormat {
    /// Returns the `CompressionInfo` for a blob stored in this format with `stored_size` bytes on
    /// disk and `uncompressed_size` logical bytes, or `None` if the blob is uncompressed.
    pub fn compression_info(
        &self,
        stored_size: u64,
        uncompressed_size: u64,
    ) -> Result<Option<CompressionInfo>, ChunkedArchiveError> {
        match self {
            Self::Uncompressed => {
                if stored_size != uncompressed_size {
                    return Err(ChunkedArchiveError::IntegrityError);
                }
                Ok(None)
            }
            Self::ChunkedZstd { chunk_size, compressed_offsets }
            | Self::ChunkedLz4 { chunk_size, compressed_offsets } => {
                let algorithm = match self {
                    Self::ChunkedZstd { .. } => CompressionAlgorithm::Zstd,
                    Self::ChunkedLz4 { .. } => CompressionAlgorithm::Lz4,
                    _ => unreachable!(),
                };
                let info =
                    CompressionInfo::new(*chunk_size, stored_size, compressed_offsets, algorithm)?;
                if uncompressed_size == 0
                    || uncompressed_size.div_ceil(*chunk_size) != compressed_offsets.len() as u64
                {
                    return Err(ChunkedArchiveError::IntegrityError);
                }
                Ok(Some(info))
            }
            Self::ChunkedLz4WithRawChunks { chunk_size, compressed_offsets } => {
                Ok(Some(CompressionInfo::new_lz4_with_raw_chunks(
                    *chunk_size,
                    uncompressed_size,
                    stored_size,
                    compressed_offsets,
                )?))
            }
        }
    }
}

#[derive(Debug, Serialize, Deserialize, TypeFingerprint)]
pub struct BlobMetadataV64 {
    #[serde(with = "zerocopy_serialization")]
    pub merkle_leaves: MerkleLeaves,
    pub format: BlobFormatV64,
}

#[derive(Debug, Serialize, Deserialize, TypeFingerprint)]
pub enum BlobFormatV64 {
    Uncompressed,
    ChunkedZstd {
        uncompressed_size: u64,
        chunk_size: u64,
        compressed_offsets: Vec<u64>,
    },
    ChunkedLz4 {
        uncompressed_size: u64,
        chunk_size: u64,
        compressed_offsets: Vec<u64>,
    },
    ChunkedLz4WithRawChunks {
        uncompressed_size: u64,
        chunk_size: u64,
        compressed_offsets: Vec<u64>,
    },
}

impl BlobFormatV64 {
    /// Returns the uncompressed size stored in legacy metadata, or `None` if the blob is
    /// uncompressed.
    pub fn uncompressed_size(&self) -> Option<u64> {
        match self {
            Self::Uncompressed => None,
            Self::ChunkedZstd { uncompressed_size, .. }
            | Self::ChunkedLz4 { uncompressed_size, .. }
            | Self::ChunkedLz4WithRawChunks { uncompressed_size, .. } => Some(*uncompressed_size),
        }
    }
}

impl From<BlobFormatV64> for BlobFormatV66 {
    fn from(format: BlobFormatV64) -> Self {
        match format {
            BlobFormatV64::Uncompressed => Self::Uncompressed,
            BlobFormatV64::ChunkedZstd { chunk_size, compressed_offsets, .. } => {
                Self::ChunkedZstd { chunk_size, compressed_offsets }
            }
            BlobFormatV64::ChunkedLz4 { chunk_size, compressed_offsets, .. } => {
                Self::ChunkedLz4 { chunk_size, compressed_offsets }
            }
            BlobFormatV64::ChunkedLz4WithRawChunks { chunk_size, compressed_offsets, .. } => {
                Self::ChunkedLz4WithRawChunks { chunk_size, compressed_offsets }
            }
        }
    }
}

impl From<BlobMetadataV64> for BlobMetadataV66 {
    fn from(metadata: BlobMetadataV64) -> Self {
        Self { merkle_leaves: metadata.merkle_leaves, format: metadata.format.into() }
    }
}

#[derive(Serialize, Deserialize, TypeFingerprint, Migrate)]
#[migrate_to_version(BlobMetadataV64)]
#[migrate_nodefault]
pub struct BlobMetadataV53 {
    #[serde(with = "zerocopy_serialization")]
    merkle_leaves: MerkleLeaves,
    format: BlobFormatV53,
}

#[derive(Serialize, Deserialize, TypeFingerprint, Migrate)]
#[migrate_to_version(BlobFormatV64)]
#[migrate_nodefault]
enum BlobFormatV53 {
    Uncompressed,
    ChunkedZstd { uncompressed_size: u64, chunk_size: u64, compressed_offsets: Vec<u64> },
    ChunkedLz4 { uncompressed_size: u64, chunk_size: u64, compressed_offsets: Vec<u64> },
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_compression_info() {
        assert!(
            BlobFormat::Uncompressed
                .compression_info(1234, 1234)
                .expect("uncompressed compression_info failed")
                .is_none()
        );
        assert!(matches!(
            BlobFormat::Uncompressed.compression_info(1234, 5678),
            Err(ChunkedArchiveError::IntegrityError)
        ));

        let zstd = BlobFormat::ChunkedZstd { chunk_size: 32768, compressed_offsets: vec![0, 500] };
        let info = zstd
            .compression_info(1000, 65536)
            .expect("zstd compression_info failed")
            .expect("expected zstd CompressionInfo");
        assert_eq!(info.chunk_size(), 32768);
        assert_eq!(info.compressed_size(), 1000);

        // Zero uncompressed size or mismatched chunk count is rejected for Zstd.
        assert!(matches!(
            BlobFormat::ChunkedZstd { chunk_size: 32768, compressed_offsets: vec![0] }
                .compression_info(100, 0),
            Err(ChunkedArchiveError::IntegrityError)
        ));
        assert!(matches!(
            BlobFormat::ChunkedZstd { chunk_size: 32768, compressed_offsets: vec![0, 500] }
                .compression_info(1000, 100000),
            Err(ChunkedArchiveError::IntegrityError)
        ));
        assert!(matches!(
            BlobFormat::ChunkedZstd { chunk_size: 32768, compressed_offsets: vec![0, 500] }
                .compression_info(1000, 32768),
            Err(ChunkedArchiveError::IntegrityError)
        ));

        // Valid and invalid legacy ChunkedLz4.
        let lz4 = BlobFormat::ChunkedLz4 { chunk_size: 32768, compressed_offsets: vec![0, 500] };
        let info = lz4
            .compression_info(1000, 33000)
            .expect("lz4 compression_info failed")
            .expect("expected lz4 CompressionInfo");
        assert_eq!(info.chunk_size(), 32768);
        assert_eq!(info.compressed_size(), 1000);

        assert!(matches!(
            BlobFormat::ChunkedLz4 { chunk_size: 32768, compressed_offsets: vec![0] }
                .compression_info(100, 0),
            Err(ChunkedArchiveError::IntegrityError)
        ));
        assert!(matches!(
            BlobFormat::ChunkedLz4 { chunk_size: 32768, compressed_offsets: vec![0, 500] }
                .compression_info(1000, 32768),
            Err(ChunkedArchiveError::IntegrityError)
        ));

        // ChunkedLz4WithRawChunks.
        let lz4_raw = BlobFormat::ChunkedLz4WithRawChunks {
            chunk_size: 32768,
            compressed_offsets: vec![0, 32768],
        };
        let info = lz4_raw
            .compression_info(65536, 65536)
            .expect("lz4_raw compression_info failed")
            .expect("expected lz4_raw CompressionInfo");
        assert_eq!(info.raw_offset_for_uncompressed_range(&(0..65536), 4096), Some(0));
    }

    #[test]
    fn test_v64_migration_drops_uncompressed_size() {
        let v64 = BlobMetadataV64 {
            merkle_leaves: vec![[0xAB; 32], [0xCD; 32]],
            format: BlobFormatV64::ChunkedLz4WithRawChunks {
                uncompressed_size: 65536,
                chunk_size: 32768,
                compressed_offsets: vec![0, 1234],
            },
        };
        assert_eq!(v64.format.uncompressed_size(), Some(65536));
        let v66: BlobMetadataV66 = v64.into();
        assert_eq!(
            v66,
            BlobMetadataV66 {
                merkle_leaves: vec![[0xAB; 32], [0xCD; 32]],
                format: BlobFormatV66::ChunkedLz4WithRawChunks {
                    chunk_size: 32768,
                    compressed_offsets: vec![0, 1234],
                },
            }
        );
    }
}
