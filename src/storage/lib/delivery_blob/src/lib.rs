// Copyright 2023 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

//! Library for creating, serializing, and deserializing RFC 0207 delivery blobs. For example, to
//! create a Type 1 delivery blob:
//!
//! ```
//! use delivery_blob::{CompressionMode, Type1Blob};
//! let merkle = "68d131bc271f9c192d4f6dcd8fe61bef90004856da19d0f2f514a7f4098b0737";
//! let data: Vec<u8> = vec![0xFF; 8192];
//! let payload: Vec<u8> = Type1Blob::generate(&data, CompressionMode::Attempt);
//! ```

use crate::compression::{ChunkedArchive, ChunkedArchiveOptions, ChunkedDecompressor};
use crate::format::{SerializedType1Blob, SerializedType3Blob};
use serde::{Deserialize, Serialize};
use static_assertions::assert_eq_size;
use thiserror::Error;
use zerocopy::{IntoBytes, Ref};

pub mod compression;
pub use compression::DataBuffer;
mod format;

/// Pre-computed CRC-32 ISO HDLC lookup table.
pub(crate) const CRC_32: crc::Crc<u32> = crc::Crc::<u32>::new(&crc::CRC_32_ISO_HDLC);

/// Maximum supported uncompressed blob size (2 GiB).
///
/// The driver-verifier delivery queue reserves a single contiguous allocation for a blob's Merkle
/// tree leaf hashes (8 KiB blocks, 32-byte SHA-256 leaves), so capping blobs at 2 GiB bounds the
/// leaf table to 8 MiB.
pub const MAX_BLOB_SIZE: u64 = 2 * 1024 * 1024 * 1024;

/// Returns the number of Merkle tree leaf hashes stored in blob metadata for a blob of
/// `uncompressed_size` bytes. Single-block blobs (`<= fuchsia_merkle::BLOCK_SIZE`) omit the single
/// leaf hash since it equals the root hash.
pub const fn expected_merkle_leaf_count(uncompressed_size: u64) -> u64 {
    let block_size = fuchsia_merkle::BLOCK_SIZE as u64;
    if uncompressed_size <= block_size { 0 } else { uncompressed_size.div_ceil(block_size) }
}

/// Returns the byte length of the Merkle tree leaf hashes stored in blob metadata for a blob of
/// `uncompressed_size` bytes.
pub const fn expected_merkle_leaf_bytes(uncompressed_size: u64) -> u64 {
    expected_merkle_leaf_count(uncompressed_size) * fuchsia_merkle::HASH_SIZE as u64
}

// This library assumes usize is large enough to hold a u64.
assert_eq_size!(usize, u64);

fn validate_blob_size(len: u64) -> Result<(), std::io::Error> {
    if len > MAX_BLOB_SIZE {
        return Err(std::io::Error::new(
            std::io::ErrorKind::FileTooLarge,
            format!("blob size {len} exceeds maximum supported size of {MAX_BLOB_SIZE} bytes"),
        ));
    }
    Ok(())
}

/// Generate a delivery blob of the specified `delivery_type` for `data` using default parameters.
///
/// Panics if `data.len()` exceeds [`MAX_BLOB_SIZE`].
pub fn generate(delivery_type: DeliveryBlobType, data: &[u8]) -> Vec<u8> {
    generate_with_mode(delivery_type, data, CompressionMode::Attempt)
}

/// Generate a delivery blob of the specified `delivery_type` for `data` using the specified `mode`.
///
/// Panics if `data.len()` exceeds [`MAX_BLOB_SIZE`].
pub fn generate_with_mode(
    delivery_type: DeliveryBlobType,
    data: &[u8],
    mode: CompressionMode,
) -> Vec<u8> {
    match delivery_type {
        DeliveryBlobType::Type1 => Type1Blob::generate(data, mode),
        DeliveryBlobType::Type2 => Type2Blob::generate(data, mode),
        DeliveryBlobType::Type3 => Type3Blob::generate(data, mode),
    }
}

/// Generate a delivery blob of the specified `delivery_type` for `data` using default parameters
/// and write the generated blob to `writer`.
///
/// Returns an error with [`std::io::ErrorKind::FileTooLarge`] if `data.len()` exceeds
/// [`MAX_BLOB_SIZE`].
pub fn generate_to(
    delivery_type: DeliveryBlobType,
    data: &[u8],
    writer: impl std::io::Write,
) -> Result<(), std::io::Error> {
    match delivery_type {
        DeliveryBlobType::Type1 => Type1Blob::generate_to(data, CompressionMode::Attempt, writer),
        DeliveryBlobType::Type2 => Type2Blob::generate_to(data, CompressionMode::Attempt, writer),
        DeliveryBlobType::Type3 => Type3Blob::generate_to(data, CompressionMode::Attempt, writer),
    }
}

/// Returns the type of delivery blob represented by `data`.
/// Returns an error if `data` is too short to contain a valid header.
///
/// **Note**: Only the header portion of the delivery blob needs to be present
/// in `data` (the full payload is not required).
pub fn delivery_blob_type(data: &[u8]) -> Result<DeliveryBlobType, DecompressError> {
    let header = DeliveryBlobHeader::parse(data)?.ok_or(DecompressError::NeedMoreData)?;
    Ok(header.delivery_type)
}

/// Returns the decompressed size of `delivery_blob`, delivery blob type is auto detected.
pub fn decompressed_size(delivery_blob: &[u8]) -> Result<u64, DecompressError> {
    DeliveryBlob::decompressed_size(delivery_blob)
}

/// Returns the decompressed size of the delivery blob from `reader`.
pub fn decompressed_size_from_reader(
    mut reader: impl std::io::Read,
) -> Result<u64, DecompressError> {
    let mut buf = vec![];
    loop {
        let already_read = buf.len();
        let new_size = already_read + 4096;
        buf.resize(new_size, 0);
        let new_size = already_read + reader.read(&mut buf[already_read..new_size])?;
        if new_size == already_read {
            return Err(DecompressError::NeedMoreData);
        }
        buf.truncate(new_size);
        match decompressed_size(&buf) {
            Ok(size) => {
                return Ok(size);
            }
            Err(DecompressError::NeedMoreData) => {}
            Err(e) => {
                return Err(e);
            }
        }
    }
}

/// Decompress a delivery blob in `delivery_blob`, delivery blob type is auto detected.
pub fn decompress(delivery_blob: &[u8]) -> Result<Vec<u8>, DecompressError> {
    DeliveryBlob::decompress(delivery_blob)
}

/// Decompress a delivery blob in `delivery_blob`, and write the decompressed blob to `writer`,
/// delivery blob type is auto detected.
pub fn decompress_to(
    delivery_blob: &[u8],
    writer: impl std::io::Write,
) -> Result<(), DecompressError> {
    DeliveryBlob::decompress_to(delivery_blob, writer)
}

/// Calculate the merkle root digest of the decompressed `delivery_blob`, delivery blob type is auto
/// detected.
pub fn calculate_digest(delivery_blob: &[u8]) -> Result<fuchsia_merkle::Hash, DecompressError> {
    let mut writer = fuchsia_merkle::BufferedMerkleRootBuilder::default();
    let () = DeliveryBlob::decompress_to(delivery_blob, &mut writer)?;
    Ok(writer.complete())
}

#[derive(Clone, Copy, Debug, Eq, Error, PartialEq)]
pub enum DeliveryBlobError {
    #[error("Invalid or unsupported delivery blob type.")]
    InvalidType,

    #[error("Delivery blob header has incorrect magic.")]
    BadMagic,

    #[error("Integrity/checksum or other validity checks failed.")]
    IntegrityError,
}

#[derive(Debug, Error)]
pub enum DecompressError {
    #[error("DeliveryBlob error")]
    DeliveryBlob(#[from] DeliveryBlobError),

    #[error("ChunkedArchive error")]
    ChunkedArchive(#[from] compression::ChunkedArchiveError),

    #[error("Need more data")]
    NeedMoreData,

    #[error("io error")]
    IoError(#[from] std::io::Error),
}

#[cfg(target_os = "fuchsia")]
impl From<DeliveryBlobError> for zx::Status {
    fn from(value: DeliveryBlobError) -> Self {
        match value {
            // Unsupported delivery blob type.
            DeliveryBlobError::InvalidType => zx::Status::NOT_SUPPORTED,
            // Potentially corrupted delivery blob.
            DeliveryBlobError::BadMagic | DeliveryBlobError::IntegrityError => {
                zx::Status::IO_DATA_INTEGRITY
            }
        }
    }
}

/// Typed header of an RFC 0207 compliant delivery blob.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct DeliveryBlobHeader {
    pub delivery_type: DeliveryBlobType,
    pub header_length: u32,
}

impl DeliveryBlobHeader {
    /// Attempt to parse `data` as a delivery blob. On success, returns validated blob header.
    /// **WARNING**: This function does not verify that the payload is complete. Only the full
    /// header of a delivery blob are required to be present in `data`.
    pub fn parse(data: &[u8]) -> Result<Option<DeliveryBlobHeader>, DeliveryBlobError> {
        let Ok((serialized_header, _metadata_and_payload)) =
            Ref::<_, format::SerializedHeader>::from_prefix(data)
        else {
            return Ok(None);
        };
        serialized_header.decode().map(Some)
    }
}

/// Type of delivery blob.
///
/// **WARNING**: These constants are used when generating delivery blobs and should not be changed.
/// Non backwards-compatible changes to delivery blob formats should be made by creating a new type.
#[derive(Clone, Copy, Debug, Default, Eq, Hash, PartialEq, Serialize, Deserialize)]
#[repr(u32)]
pub enum DeliveryBlobType {
    /// Type 1 delivery blobs use zstd-chunked compression with level 14 and 32KiB chunk size.
    #[default]
    Type1 = 1,
    /// Type 2 delivery blobs use zstd-chunked compression with level 21 and 128KiB chunk size.
    Type2 = 2,
    /// Type 3 delivery blobs support the lz4-chunked compression format.
    /// NOTE: Type 3 delivery blobs are currently UNSTABLE / EXPERIMENTAL and subject to change.
    Type3 = 3,
}

impl DeliveryBlobType {
    /// Returns the subdirectory name used for delivery blobs of this type in blob directories and
    /// URLs (e.g., `"1"` in `blobs/1/<merkle>`).
    pub const fn as_blob_dir_name(&self) -> &'static str {
        match self {
            DeliveryBlobType::Type1 => "1",
            DeliveryBlobType::Type2 => "2",
            DeliveryBlobType::Type3 => "3",
        }
    }

    /// Returns all delivery blob types in probe order starting with `preferred`.
    pub const fn probe_order(preferred: Self) -> &'static [Self] {
        match preferred {
            Self::Type1 => &[Self::Type1, Self::Type2, Self::Type3],
            Self::Type2 => &[Self::Type2, Self::Type1, Self::Type3],
            Self::Type3 => &[Self::Type3, Self::Type2, Self::Type1],
        }
    }
}

impl std::fmt::Display for DeliveryBlobType {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            DeliveryBlobType::Type1 => f.write_str("Type1"),
            DeliveryBlobType::Type2 => f.write_str("Type2"),
            DeliveryBlobType::Type3 => f.write_str("Type3"),
        }
    }
}

impl std::str::FromStr for DeliveryBlobType {
    type Err = DeliveryBlobError;
    fn from_str(s: &str) -> Result<Self, Self::Err> {
        match s {
            "1" => Ok(DeliveryBlobType::Type1),
            "2" => Ok(DeliveryBlobType::Type2),
            "3" => Ok(DeliveryBlobType::Type3),
            s if s.eq_ignore_ascii_case("type1") => Ok(DeliveryBlobType::Type1),
            s if s.eq_ignore_ascii_case("type2") => Ok(DeliveryBlobType::Type2),
            s if s.eq_ignore_ascii_case("type3") => Ok(DeliveryBlobType::Type3),
            _ => Err(DeliveryBlobError::InvalidType),
        }
    }
}

/// Serde helpers for serializing and deserializing [`DeliveryBlobType`] as its `u32`
/// representation.
pub mod serde_u32 {
    use super::DeliveryBlobType;
    use serde::{Deserialize, Deserializer, Serialize, Serializer};

    pub fn serialize<S: Serializer>(
        value: &DeliveryBlobType,
        serializer: S,
    ) -> Result<S::Ok, S::Error> {
        u32::from(*value).serialize(serializer)
    }

    pub fn deserialize<'de, D: Deserializer<'de>>(
        deserializer: D,
    ) -> Result<DeliveryBlobType, D::Error> {
        let value = u32::deserialize(deserializer)?;
        DeliveryBlobType::try_from(value).map_err(serde::de::Error::custom)
    }
}

impl TryFrom<u32> for DeliveryBlobType {
    type Error = DeliveryBlobError;
    fn try_from(value: u32) -> Result<Self, Self::Error> {
        match value {
            value if value == DeliveryBlobType::Type1 as u32 => Ok(DeliveryBlobType::Type1),
            value if value == DeliveryBlobType::Type2 as u32 => Ok(DeliveryBlobType::Type2),
            value if value == DeliveryBlobType::Type3 as u32 => Ok(DeliveryBlobType::Type3),
            _ => Err(DeliveryBlobError::InvalidType),
        }
    }
}

impl From<DeliveryBlobType> for u32 {
    fn from(value: DeliveryBlobType) -> Self {
        value as u32
    }
}

/// Mode specifying when a delivery blob should be compressed.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum CompressionMode {
    /// Never compress input, output uncompressed.
    Never,
    /// Compress input, output compressed if saves space, otherwise uncompressed.
    Attempt,
    /// Compress input, output compressed unconditionally (even if space is wasted).
    Always,
}

/// Untyped header + metadata fields of an RFC 0207 delivery blob.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct DeliveryBlob {
    pub header: DeliveryBlobHeader,
    pub payload_length: usize,
    pub is_compressed: bool,
}

impl DeliveryBlob {
    /// Attempt to parse `data` as a delivery blob. On success, returns validated blob info,
    /// and the remainder of `data` representing the blob payload.
    ///
    /// If `allow_type3` is false, Type 3 delivery blobs will return
    /// `DeliveryBlobError::InvalidType`.
    pub fn parse(
        data: &[u8],
        allow_type3: bool,
    ) -> Result<Option<(DeliveryBlob, &[u8])>, DeliveryBlobError> {
        let Some(header) = DeliveryBlobHeader::parse(data)? else {
            return Ok(None);
        };
        match header.delivery_type {
            DeliveryBlobType::Type1 | DeliveryBlobType::Type2 => {
                let Ok((serialized_header, payload)) =
                    Ref::<_, format::SerializedType1Blob>::from_prefix(data)
                else {
                    return Ok(None);
                };
                serialized_header.decode().map(|metadata| Some((metadata, payload)))
            }
            DeliveryBlobType::Type3 => {
                if !allow_type3 {
                    return Err(DeliveryBlobError::InvalidType);
                }
                let Ok((serialized_header, payload)) =
                    Ref::<_, format::SerializedType3Blob>::from_prefix(data)
                else {
                    return Ok(None);
                };
                serialized_header.decode().map(|metadata| Some((metadata.into(), payload)))
            }
        }
    }

    /// Return the decompressed size of the blob without decompressing it.
    pub fn decompressed_size(delivery_blob: &[u8]) -> Result<u64, DecompressError> {
        let (header, payload) =
            Self::parse(delivery_blob, true)?.ok_or(DecompressError::NeedMoreData)?;
        if !header.is_compressed {
            return Ok(header.payload_length as u64);
        }

        let (decoded_archive, _chunk_data) =
            compression::decode_archive(payload, header.payload_length)?
                .ok_or(DecompressError::NeedMoreData)?;
        Ok(decoded_archive.decompressed_size() as u64)
    }

    /// Decompress a delivery blob in `delivery_blob`.
    pub fn decompress(delivery_blob: &[u8]) -> Result<Vec<u8>, DecompressError> {
        let mut decompressed = vec![];
        decompressed.reserve(Self::decompressed_size(delivery_blob)? as usize);
        Self::decompress_to(delivery_blob, &mut decompressed)?;
        Ok(decompressed)
    }

    /// Decompress a delivery blob in `delivery_blob` to `writer`.
    pub fn decompress_to(
        delivery_blob: &[u8],
        mut writer: impl std::io::Write,
    ) -> Result<(), DecompressError> {
        let (header, payload) =
            Self::parse(delivery_blob, true)?.ok_or(DecompressError::NeedMoreData)?;
        if !header.is_compressed {
            return Ok(writer.write_all(payload)?);
        }

        let (decoded_archive, chunk_data) =
            compression::decode_archive(payload, header.payload_length)?
                .ok_or(DecompressError::NeedMoreData)?;
        let mut decompressor = ChunkedDecompressor::new(decoded_archive)?;
        let mut result = Ok(());
        let mut chunk_callback = |chunk: &[u8]| {
            if let Err(e) = writer.write_all(chunk) {
                result = Err(e.into());
            }
        };
        decompressor.update(chunk_data, &mut chunk_callback)?;
        result
    }
}

/// Header + metadata fields of a Type 1 blob.
///
/// **WARNING**: Outside of storage-owned components, this should only be used for informational
/// or debugging purposes. The contents of this struct should be considered internal implementation
/// details and are subject to change at any time.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Type1Blob {
    pub header: DeliveryBlobHeader,
    pub payload_length: usize,
    pub is_compressed: bool,
}

impl From<DeliveryBlob> for Type1Blob {
    fn from(blob: DeliveryBlob) -> Self {
        Self {
            header: blob.header,
            payload_length: blob.payload_length,
            is_compressed: blob.is_compressed,
        }
    }
}

impl From<Type1Blob> for DeliveryBlob {
    fn from(blob: Type1Blob) -> Self {
        Self {
            header: blob.header,
            payload_length: blob.payload_length,
            is_compressed: blob.is_compressed,
        }
    }
}

impl Type1Blob {
    pub const HEADER: DeliveryBlobHeader = DeliveryBlobHeader {
        delivery_type: DeliveryBlobType::Type1,
        header_length: std::mem::size_of::<SerializedType1Blob>() as u32,
    };

    pub const CHUNKED_ARCHIVE_OPTIONS: ChunkedArchiveOptions = ChunkedArchiveOptions::V2 {
        chunk_alignment: fuchsia_merkle::BLOCK_SIZE,
        minimum_chunk_size: 32 * 1024,
        compression_level: 14,
    };

    /// Serialize the Type 1 delivery blob header.
    pub fn header_bytes(&self) -> Vec<u8> {
        let serialized_header: SerializedType1Blob = (*self).into();
        serialized_header.as_bytes().to_vec()
    }

    /// Generate a Type 1 delivery blob for `data` using the specified `mode`.
    ///
    /// Panics if `data.len()` exceeds [`MAX_BLOB_SIZE`].
    pub fn generate(data: &[u8], mode: CompressionMode) -> Vec<u8> {
        let mut delivery_blob: Vec<u8> = vec![];
        Self::generate_to(data, mode, &mut delivery_blob).unwrap();
        delivery_blob
    }

    /// Generate a Type 1 delivery blob for `data` using the specified `mode`. Writes delivery blob
    /// directly into `writer`.
    ///
    /// Returns an error with [`std::io::ErrorKind::FileTooLarge`] if `data.len()` exceeds
    /// [`MAX_BLOB_SIZE`].
    pub fn generate_to(
        data: &[u8],
        mode: CompressionMode,
        writer: impl std::io::Write,
    ) -> Result<(), std::io::Error> {
        generate_blob_to(Self::HEADER, Self::CHUNKED_ARCHIVE_OPTIONS, data, mode, writer)
    }

    /// Attempt to parse `data` as a Type 1 delivery blob. On success, returns validated blob info,
    /// and the remainder of `data` representing the blob payload.
    pub fn parse(data: &[u8]) -> Result<Option<(Type1Blob, &[u8])>, DeliveryBlobError> {
        match DeliveryBlob::parse(data, true)? {
            Some((blob, payload)) if blob.header.delivery_type == DeliveryBlobType::Type1 => {
                Ok(Some((blob.into(), payload)))
            }
            Some(_) => Err(DeliveryBlobError::InvalidType),
            None => Ok(None),
        }
    }
}

/// Header + metadata fields of a Type 2 blob.
///
/// **WARNING**: Outside of storage-owned components, this should only be used for informational
/// or debugging purposes. The contents of this struct should be considered internal implementation
/// details and are subject to change at any time.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Type2Blob {
    pub header: DeliveryBlobHeader,
    pub payload_length: usize,
    pub is_compressed: bool,
}

impl From<DeliveryBlob> for Type2Blob {
    fn from(blob: DeliveryBlob) -> Self {
        Self {
            header: blob.header,
            payload_length: blob.payload_length,
            is_compressed: blob.is_compressed,
        }
    }
}

impl From<Type2Blob> for DeliveryBlob {
    fn from(blob: Type2Blob) -> Self {
        Self {
            header: blob.header,
            payload_length: blob.payload_length,
            is_compressed: blob.is_compressed,
        }
    }
}

impl Type2Blob {
    pub const HEADER: DeliveryBlobHeader = DeliveryBlobHeader {
        delivery_type: DeliveryBlobType::Type2,
        header_length: std::mem::size_of::<SerializedType1Blob>() as u32,
    };

    pub const CHUNKED_ARCHIVE_OPTIONS: ChunkedArchiveOptions = ChunkedArchiveOptions::V2 {
        chunk_alignment: fuchsia_merkle::BLOCK_SIZE,
        minimum_chunk_size: 128 * 1024,
        compression_level: 21,
    };

    /// Generate a Type 2 delivery blob for `data` using the specified `mode`.
    ///
    /// Panics if `data.len()` exceeds [`MAX_BLOB_SIZE`].
    pub fn generate(data: &[u8], mode: CompressionMode) -> Vec<u8> {
        let mut delivery_blob: Vec<u8> = vec![];
        Self::generate_to(data, mode, &mut delivery_blob).unwrap();
        delivery_blob
    }

    /// Generate a Type 2 delivery blob for `data` using the specified `mode`. Writes delivery blob
    /// directly into `writer`.
    ///
    /// Returns an error with [`std::io::ErrorKind::FileTooLarge`] if `data.len()` exceeds
    /// [`MAX_BLOB_SIZE`].
    pub fn generate_to(
        data: &[u8],
        mode: CompressionMode,
        writer: impl std::io::Write,
    ) -> Result<(), std::io::Error> {
        generate_blob_to(Self::HEADER, Self::CHUNKED_ARCHIVE_OPTIONS, data, mode, writer)
    }

    /// Attempt to parse `data` as a Type 2 delivery blob. On success, returns validated blob info,
    /// and the remainder of `data` representing the blob payload.
    pub fn parse(data: &[u8]) -> Result<Option<(Type2Blob, &[u8])>, DeliveryBlobError> {
        match DeliveryBlob::parse(data, true)? {
            Some((blob, payload)) if blob.header.delivery_type == DeliveryBlobType::Type2 => {
                Ok(Some((blob.into(), payload)))
            }
            Some(_) => Err(DeliveryBlobError::InvalidType),
            None => Ok(None),
        }
    }
}

/// Header + metadata fields of a Type 3 blob.
///
/// **NOTE**: Type 3 delivery blobs are currently UNSTABLE / EXPERIMENTAL and subject to change.
///
/// **WARNING**: Outside of storage-owned components, this should only be used for informational
/// or debugging purposes. The contents of this struct should be considered internal implementation
/// details and are subject to change at any time.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Type3Blob {
    pub header: DeliveryBlobHeader,
    pub payload_length: usize,
    pub is_compressed: bool,
}

impl From<DeliveryBlob> for Type3Blob {
    fn from(blob: DeliveryBlob) -> Self {
        Self {
            header: blob.header,
            payload_length: blob.payload_length,
            is_compressed: blob.is_compressed,
        }
    }
}

impl From<Type3Blob> for DeliveryBlob {
    fn from(blob: Type3Blob) -> Self {
        Self {
            header: blob.header,
            payload_length: blob.payload_length,
            is_compressed: blob.is_compressed,
        }
    }
}

impl Type3Blob {
    pub const HEADER: DeliveryBlobHeader = DeliveryBlobHeader {
        delivery_type: DeliveryBlobType::Type3,
        header_length: std::mem::size_of::<SerializedType3Blob>() as u32,
    };

    pub const CHUNKED_ARCHIVE_OPTIONS: ChunkedArchiveOptions =
        ChunkedArchiveOptions::V3 { compression_algorithm: compression::CompressionAlgorithm::Lz4 };

    /// Generate a Type 3 delivery blob for `data` using the specified `mode`.
    ///
    /// Panics if `data.len()` exceeds [`MAX_BLOB_SIZE`].
    pub fn generate(data: &[u8], mode: CompressionMode) -> Vec<u8> {
        let mut delivery_blob: Vec<u8> = vec![];
        Self::generate_to(data, mode, &mut delivery_blob).unwrap();
        delivery_blob
    }

    /// Generate a Type 3 delivery blob for `data` using the specified `mode`. Writes delivery blob
    /// directly into `writer`.
    ///
    /// Returns an error with [`std::io::ErrorKind::FileTooLarge`] if `data.len()` exceeds
    /// [`MAX_BLOB_SIZE`].
    pub fn generate_to(
        data: &[u8],
        mode: CompressionMode,
        mut writer: impl std::io::Write,
    ) -> Result<(), std::io::Error> {
        validate_blob_size(data.len() as u64)?;
        let compressed = match mode {
            CompressionMode::Attempt | CompressionMode::Always => {
                let compressed = ChunkedArchive::new(data, Self::CHUNKED_ARCHIVE_OPTIONS)
                    .expect("failed to compress data");
                if mode == CompressionMode::Always || compressed.serialized_size() <= data.len() {
                    Some(compressed)
                } else {
                    None
                }
            }
            CompressionMode::Never => None,
        };

        let payload_length =
            compressed.as_ref().map(|archive| archive.serialized_size()).unwrap_or(data.len());
        let header =
            Self { header: Self::HEADER, payload_length, is_compressed: compressed.is_some() };
        let serialized_header: SerializedType3Blob = header.into();
        writer.write_all(serialized_header.as_bytes())?;

        if let Some(archive) = compressed {
            archive.write(writer)?;
        } else {
            writer.write_all(data)?;
        }
        Ok(())
    }

    /// Attempt to parse `data` as a Type 3 delivery blob. On success, returns validated blob info,
    /// and the remainder of `data` representing the blob payload.
    pub fn parse(data: &[u8]) -> Result<Option<(Type3Blob, &[u8])>, DeliveryBlobError> {
        let Ok((serialized_header, payload)) = Ref::<_, SerializedType3Blob>::from_prefix(data)
        else {
            return Ok(None);
        };
        serialized_header.decode().map(|metadata| Some((metadata, payload)))
    }
}

fn generate_blob_to(
    header_info: DeliveryBlobHeader,
    options: ChunkedArchiveOptions,
    data: &[u8],
    mode: CompressionMode,
    mut writer: impl std::io::Write,
) -> Result<(), std::io::Error> {
    validate_blob_size(data.len() as u64)?;
    let compressed = match mode {
        CompressionMode::Attempt | CompressionMode::Always => {
            let compressed = ChunkedArchive::new(data, options).expect("failed to compress data");
            if mode == CompressionMode::Always || compressed.serialized_size() <= data.len() {
                Some(compressed)
            } else {
                None
            }
        }
        CompressionMode::Never => None,
    };

    let payload_length =
        compressed.as_ref().map(|archive| archive.serialized_size()).unwrap_or(data.len());
    let blob =
        DeliveryBlob { header: header_info, payload_length, is_compressed: compressed.is_some() };
    let serialized_header: SerializedType1Blob = blob.into();
    writer.write_all(serialized_header.as_bytes())?;

    if let Some(archive) = compressed {
        archive.write(writer)?;
    } else {
        writer.write_all(data)?;
    }
    Ok(())
}

pub const MINIMUM_HEADER_SIZE: u32 = Type1Blob::HEADER.header_length;

#[cfg(test)]
mod tests {

    use super::*;
    use rand::RngExt as _;

    const DATA_LEN: usize = 500_000;

    #[test]
    fn compression_mode_never() {
        let data: Vec<u8> = vec![0; DATA_LEN];
        let delivery_blob = Type1Blob::generate(&data, CompressionMode::Never);
        // Payload should be uncompressed and have the same size as the original input data.
        let (header, _) = Type1Blob::parse(&delivery_blob).unwrap().unwrap();
        assert!(!header.is_compressed);
        assert_eq!(header.payload_length, data.len());
        assert_eq!(decompress(&delivery_blob).unwrap(), data);
    }

    #[test]
    fn compression_mode_always() {
        let data: Vec<u8> = {
            let range = rand::distr::Uniform::<u8>::new_inclusive(0, 255).unwrap();
            rand::rng().sample_iter(&range).take(DATA_LEN).collect()
        };
        let delivery_blob = Type1Blob::generate(&data, CompressionMode::Always);
        let (header, _) = Type1Blob::parse(&delivery_blob).unwrap().unwrap();
        // Payload is not very compressible, so we expect it to be larger than the original.
        assert!(header.is_compressed);
        assert!(header.payload_length > data.len());
        assert_eq!(decompress(&delivery_blob).unwrap(), data);
    }

    #[test]
    fn compression_mode_attempt_uncompressible() {
        let data: Vec<u8> = {
            let range = rand::distr::Uniform::<u8>::new_inclusive(0, 255).unwrap();
            rand::rng().sample_iter(&range).take(DATA_LEN).collect()
        };
        // Data is random and therefore shouldn't be very compressible.
        let delivery_blob = Type1Blob::generate(&data, CompressionMode::Attempt);
        let (header, _) = Type1Blob::parse(&delivery_blob).unwrap().unwrap();
        assert!(!header.is_compressed);
        assert_eq!(header.payload_length, data.len());
        assert_eq!(decompress(&delivery_blob).unwrap(), data);
    }

    #[test]
    fn compression_mode_attempt_compressible() {
        let data: Vec<u8> = vec![0; DATA_LEN];
        let delivery_blob = Type1Blob::generate(&data, CompressionMode::Attempt);
        let (header, _) = Type1Blob::parse(&delivery_blob).unwrap().unwrap();
        // Payload should be compressed and smaller than the original input.
        assert!(header.is_compressed);
        assert!(header.payload_length < data.len());
        assert_eq!(decompress(&delivery_blob).unwrap(), data);
    }

    #[test]
    fn get_decompressed_size() {
        let data: Vec<u8> = {
            let range = rand::distr::Uniform::<u8>::new_inclusive(0, 255).unwrap();
            rand::rng().sample_iter(&range).take(DATA_LEN).collect()
        };
        let delivery_blob = Type1Blob::generate(&data, CompressionMode::Always);
        assert_eq!(decompressed_size(&delivery_blob).unwrap(), DATA_LEN as u64);
        assert_eq!(decompressed_size_from_reader(&delivery_blob[..]).unwrap(), DATA_LEN as u64);
    }

    #[test]
    fn get_delivery_blob_type() {
        let delivery_blob = Type1Blob::generate(&[], CompressionMode::Never);
        assert_eq!(delivery_blob_type(&delivery_blob).unwrap(), DeliveryBlobType::Type1);
    }

    #[test]
    fn get_delivery_blob_type_truncated() {
        let delivery_blob = Type1Blob::generate(&[], CompressionMode::Never);
        // Truncate the blob to 2 bytes, which is too short to contain a valid header.
        assert!(matches!(
            delivery_blob_type(&delivery_blob[..2]).unwrap_err(),
            DecompressError::NeedMoreData
        ));
    }

    #[test]
    fn get_delivery_blob_type_corrupted() {
        // Provide enough bytes to bypass the length check (64 bytes), but fill them with garbage.
        let bad_data = vec![0xFF; 64];

        // This should fail to parse the header (usually returning BadMagic or InvalidType).
        assert!(matches!(
            delivery_blob_type(&bad_data).unwrap_err(),
            DecompressError::DeliveryBlob(_)
        ));
    }

    #[test]
    fn test_calculate_digest() {
        let data: Vec<u8> = {
            let range = rand::distr::Uniform::<u8>::new_inclusive(0, 255).unwrap();
            rand::rng().sample_iter(&range).take(DATA_LEN).collect()
        };
        let delivery_blob = Type1Blob::generate(&data, CompressionMode::Always);
        assert_eq!(
            calculate_digest(&delivery_blob).unwrap(),
            fuchsia_merkle::root_from_slice(&data)
        );
    }

    #[test]
    fn type_2_round_trip() {
        let data: Vec<u8> = vec![0x42; DATA_LEN];
        let delivery_blob = Type2Blob::generate(&data, CompressionMode::Attempt);
        let (header, _) = Type2Blob::parse(&delivery_blob).unwrap().unwrap();
        assert_eq!(header.header.delivery_type, DeliveryBlobType::Type2);
        assert!(header.is_compressed);
        assert_eq!(decompress(&delivery_blob).unwrap(), data);
    }

    #[test]
    fn type_2_vs_type_1_chunk_size() {
        let data: Vec<u8> = vec![0x42; 256 * 1024];
        let blob_v1 = Type1Blob::generate(&data, CompressionMode::Always);
        let blob_v2 = Type2Blob::generate(&data, CompressionMode::Always);

        let (_, payload_v1) = DeliveryBlob::parse(&blob_v1, true).unwrap().unwrap();
        let (decoded_v1, _) =
            compression::decode_archive(payload_v1, payload_v1.len()).unwrap().unwrap();
        assert_eq!(decoded_v1.seek_table().len(), 8);

        let (_, payload_v2) = DeliveryBlob::parse(&blob_v2, true).unwrap().unwrap();
        let (decoded_v2, _) =
            compression::decode_archive(payload_v2, payload_v2.len()).unwrap().unwrap();
        assert_eq!(decoded_v2.seek_table().len(), 2);
    }

    #[test]
    fn type_3_compression_mode_never() {
        let data: Vec<u8> = vec![0; DATA_LEN];
        let delivery_blob = Type3Blob::generate(&data, CompressionMode::Never);
        let (header, _) = Type3Blob::parse(&delivery_blob).unwrap().unwrap();
        assert!(!header.is_compressed);
        assert_eq!(header.payload_length, data.len());
        assert_eq!(decompress(&delivery_blob).unwrap(), data);
    }

    #[test]
    fn type_3_compression_mode_always() {
        let data: Vec<u8> = {
            let range = rand::distr::Uniform::<u8>::new_inclusive(0, 255).unwrap();
            rand::rng().sample_iter(&range).take(DATA_LEN).collect()
        };
        let delivery_blob = Type3Blob::generate(&data, CompressionMode::Always);
        let (header, _) = Type3Blob::parse(&delivery_blob).unwrap().unwrap();
        assert!(header.is_compressed);
        assert!(header.payload_length > data.len());
        assert_eq!(decompress(&delivery_blob).unwrap(), data);
    }

    #[test]
    fn type_3_compression_mode_attempt_compressible() {
        let data: Vec<u8> = vec![0; DATA_LEN];
        let delivery_blob = Type3Blob::generate(&data, CompressionMode::Attempt);
        let (header, _) = Type3Blob::parse(&delivery_blob).unwrap().unwrap();
        assert!(header.is_compressed);
        assert!(header.payload_length < data.len());
        assert_eq!(decompress(&delivery_blob).unwrap(), data);
    }

    #[test]
    fn type_3_get_decompressed_size_and_digest() {
        let data: Vec<u8> = {
            let range = rand::distr::Uniform::<u8>::new_inclusive(0, 255).unwrap();
            rand::rng().sample_iter(&range).take(DATA_LEN).collect()
        };
        let delivery_blob = generate(DeliveryBlobType::Type3, &data);
        assert_eq!(decompressed_size(&delivery_blob).unwrap(), DATA_LEN as u64);
        assert_eq!(
            calculate_digest(&delivery_blob).unwrap(),
            fuchsia_merkle::root_from_slice(&data)
        );
        assert_eq!(decompress(&delivery_blob).unwrap(), data);
    }

    #[test]
    fn test_delivery_blob_parse() {
        let data: Vec<u8> = vec![1, 2, 3, 4];
        let type1_blob = generate(DeliveryBlobType::Type1, &data);
        let type3_blob = generate(DeliveryBlobType::Type3, &data);

        assert!(DeliveryBlob::parse(&type1_blob, false).unwrap().is_some());
        assert!(DeliveryBlob::parse(&type1_blob, true).unwrap().is_some());

        assert_eq!(
            DeliveryBlob::parse(&type3_blob, false).unwrap_err(),
            DeliveryBlobError::InvalidType
        );
        assert!(DeliveryBlob::parse(&type3_blob, true).unwrap().is_some());
    }

    #[test]
    fn generate_with_mode_types_and_modes() {
        let data: Vec<u8> = vec![0x42; 1024];
        for delivery_type in
            [DeliveryBlobType::Type1, DeliveryBlobType::Type2, DeliveryBlobType::Type3]
        {
            let uncompressed = generate_with_mode(delivery_type, &data, CompressionMode::Never);
            let (header, _) = DeliveryBlob::parse(&uncompressed, true).unwrap().unwrap();
            assert_eq!(header.header.delivery_type, delivery_type);
            assert!(!header.is_compressed);
            assert_eq!(decompress(&uncompressed).unwrap(), data);

            let compressed = generate_with_mode(delivery_type, &data, CompressionMode::Always);
            let (header, _) = DeliveryBlob::parse(&compressed, true).unwrap().unwrap();
            assert_eq!(header.header.delivery_type, delivery_type);
            assert!(header.is_compressed);
            assert_eq!(decompress(&compressed).unwrap(), data);
        }
    }

    #[test]
    fn delivery_blob_type_display_and_from_str() {
        for (delivery_type, expected_display, expected_lower, expected_dir) in [
            (DeliveryBlobType::Type1, "Type1", "type1", "1"),
            (DeliveryBlobType::Type2, "Type2", "type2", "2"),
            (DeliveryBlobType::Type3, "Type3", "type3", "3"),
        ] {
            assert_eq!(delivery_type.to_string(), expected_display);
            assert_eq!(delivery_type.as_blob_dir_name(), expected_dir);
            assert_eq!(expected_display.parse::<DeliveryBlobType>(), Ok(delivery_type));
            assert_eq!(expected_lower.parse::<DeliveryBlobType>(), Ok(delivery_type));
            assert_eq!(expected_dir.parse::<DeliveryBlobType>(), Ok(delivery_type));
        }

        for invalid in ["0", "4", "Reserved", "reserved", "invalid"] {
            assert_eq!(invalid.parse::<DeliveryBlobType>(), Err(DeliveryBlobError::InvalidType));
        }
        assert_eq!(DeliveryBlobType::try_from(0), Err(DeliveryBlobError::InvalidType));
    }

    #[test]
    fn delivery_blob_type_probe_order() {
        assert_eq!(
            DeliveryBlobType::probe_order(DeliveryBlobType::Type1),
            &[DeliveryBlobType::Type1, DeliveryBlobType::Type2, DeliveryBlobType::Type3]
        );
        assert_eq!(
            DeliveryBlobType::probe_order(DeliveryBlobType::Type2),
            &[DeliveryBlobType::Type2, DeliveryBlobType::Type1, DeliveryBlobType::Type3]
        );
        assert_eq!(
            DeliveryBlobType::probe_order(DeliveryBlobType::Type3),
            &[DeliveryBlobType::Type3, DeliveryBlobType::Type2, DeliveryBlobType::Type1]
        );
    }

    #[test]
    fn validate_blob_size_enforces_max_blob_size() {
        assert!(validate_blob_size(0).is_ok());
        assert!(validate_blob_size(MAX_BLOB_SIZE).is_ok());
        let err = validate_blob_size(MAX_BLOB_SIZE + 1).unwrap_err();
        assert_eq!(err.kind(), std::io::ErrorKind::FileTooLarge);
    }

    #[test]
    fn expected_merkle_leaf_counts_and_bytes() {
        let block_size = fuchsia_merkle::BLOCK_SIZE as u64;
        let hash_size = fuchsia_merkle::HASH_SIZE as u64;
        assert_eq!(expected_merkle_leaf_count(0), 0);
        assert_eq!(expected_merkle_leaf_count(1), 0);
        assert_eq!(expected_merkle_leaf_count(block_size), 0);
        assert_eq!(expected_merkle_leaf_count(block_size + 1), 2);
        assert_eq!(expected_merkle_leaf_bytes(block_size + 1), 2 * hash_size);
        assert_eq!(expected_merkle_leaf_bytes(MAX_BLOB_SIZE), 8 * 1024 * 1024);
        assert_eq!(expected_merkle_leaf_bytes(MAX_BLOB_SIZE + 1), 8 * 1024 * 1024 + hash_size);
    }
}
