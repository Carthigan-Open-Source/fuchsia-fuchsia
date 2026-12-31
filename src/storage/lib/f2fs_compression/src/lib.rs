// Copyright 2026 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

//! Wire-format constants, CRC-32 checksums, and cluster compression/decompression compatible with
//! the Linux F2FS compressed cluster format.
//!
//! A compressed cluster holds `1 <= nr_cpages < cluster_blocks` blocks: a 24-byte little-endian
//! header (`clen: u32`, `chksum: u32`, `reserved: [u32; 4]`), compressed payload `cdata[..clen]`,
//! and zero-padding to `nr_cpages * block_size`.

use thiserror::Error;

/// CRC-32 seed for compressed cluster checksums (equal to Linux `F2FS_SUPER_MAGIC`).
const COMPRESS_CRC_SEED: u32 = 0xf2f5_2010;
/// Fixed byte size of the F2FS compressed cluster header (`struct compress_data`).
const COMPRESS_HEADER_SIZE: usize = 24;

/// Supported `log_block_size` range (4 KiB..=16 KiB).
pub const MIN_LOG_BLOCK_SIZE: u8 = 12;
pub const MAX_LOG_BLOCK_SIZE: u8 = 14;
const _: () = assert!(COMPRESS_HEADER_SIZE < (1usize << MIN_LOG_BLOCK_SIZE));

/// Supported `log_cluster_size` range (4..=256 blocks per cluster).
pub const MIN_LOG_CLUSTER_SIZE: u8 = 2;
pub const MAX_LOG_CLUSTER_SIZE: u8 = 8;

/// Flag bit 0: store and verify an F2FS CRC-32 checksum over compressed payload bytes.
pub const COMPRESS_FLAG_CHKSUM: u16 = 0x0001;
/// Supported `flags` bits: checksum in bit 0 and compression level in bits `8..=15`.
const COMPRESS_FLAGS_SUPPORTED: u16 = COMPRESS_FLAG_CHKSUM | 0xFF00;

/// Linux F2FS `enum compress_algorithm_type` values.
pub const COMPRESS_ALGORITHM_LZ4: u8 = 1;
pub const COMPRESS_ALGORITHM_ZSTD: u8 = 2;

/// Recognized compression codecs in the F2FS compressed cluster format.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
#[repr(u8)]
pub enum Algorithm {
    Lz4 = COMPRESS_ALGORITHM_LZ4,
    Zstd = COMPRESS_ALGORITHM_ZSTD,
}

impl Algorithm {
    const fn from_raw(algorithm: u8) -> Option<Self> {
        match algorithm {
            COMPRESS_ALGORITHM_LZ4 => Some(Self::Lz4),
            COMPRESS_ALGORITHM_ZSTD => Some(Self::Zstd),
            _ => None,
        }
    }
}

impl TryFrom<u8> for Algorithm {
    type Error = CompressionError;

    fn try_from(algorithm: u8) -> Result<Self, Self::Error> {
        Self::from_raw(algorithm).ok_or(CompressionError::NotSupported { algorithm, flags: 0 })
    }
}

impl From<Algorithm> for u8 {
    fn from(algorithm: Algorithm) -> Self {
        algorithm as u8
    }
}

/// Whether compressed cluster headers carry a CRC-32 payload checksum.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum Checksum {
    Disabled,
    Enabled,
}

/// Errors returned when validating cluster parameters or encoding/decoding a compressed cluster.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Error)]
pub enum CompressionError {
    #[error("invalid log_block_size {0} (expected {MIN_LOG_BLOCK_SIZE}..={MAX_LOG_BLOCK_SIZE})")]
    InvalidLogBlockSize(u8),
    #[error(
        "invalid log_cluster_size {0} (expected {MIN_LOG_CLUSTER_SIZE}..={MAX_LOG_CLUSTER_SIZE})"
    )]
    InvalidLogClusterSize(u8),
    #[error("invalid buffer size: {0}")]
    InvalidBufferSize(&'static str),
    #[error("unsupported compression algorithm {algorithm} or flags {flags:#06x}")]
    NotSupported { algorithm: u8, flags: u16 },
    #[error("corrupt compressed cluster: {0}")]
    Corrupt(&'static str),
    #[error("compressed payload decompression failed")]
    DecompressFailed,
}

/// Validated F2FS compressed cluster geometry and codec metadata.
///
/// Geometry bounds are checked at construction. Unknown `algorithm` IDs and reserved `flags` bits
/// are preserved for metadata inspection and rejected by [`Self::compress_into`] and
/// [`Self::decompress_into`].
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct ClusterParams {
    algorithm: u8,
    log_block_size: u8,
    log_cluster_size: u8,
    flags: u16,
}

impl ClusterParams {
    /// Creates cluster parameters after validating `log_block_size` and `log_cluster_size` bounds.
    pub const fn new(
        algorithm: u8,
        log_block_size: u8,
        log_cluster_size: u8,
        flags: u16,
    ) -> Result<Self, CompressionError> {
        if log_block_size < MIN_LOG_BLOCK_SIZE || log_block_size > MAX_LOG_BLOCK_SIZE {
            return Err(CompressionError::InvalidLogBlockSize(log_block_size));
        }
        if log_cluster_size < MIN_LOG_CLUSTER_SIZE || log_cluster_size > MAX_LOG_CLUSTER_SIZE {
            return Err(CompressionError::InvalidLogClusterSize(log_cluster_size));
        }
        Ok(Self { algorithm, log_block_size, log_cluster_size, flags })
    }

    /// Creates cluster parameters from a typed codec and checksum mode.
    pub const fn from_codec(
        algorithm: Algorithm,
        log_block_size: u8,
        log_cluster_size: u8,
        checksum: Checksum,
    ) -> Result<Self, CompressionError> {
        let flags = match checksum {
            Checksum::Disabled => 0,
            Checksum::Enabled => COMPRESS_FLAG_CHKSUM,
        };
        Self::new(algorithm as u8, log_block_size, log_cluster_size, flags)
    }

    /// Returns the recognized codec if `self` has a known algorithm and no unknown flag bits.
    pub const fn codec(&self) -> Result<Algorithm, CompressionError> {
        if (self.flags & !COMPRESS_FLAGS_SUPPORTED) != 0 {
            return Err(CompressionError::NotSupported {
                algorithm: self.algorithm,
                flags: self.flags,
            });
        }
        match Algorithm::from_raw(self.algorithm) {
            Some(algorithm) => Ok(algorithm),
            None => {
                Err(CompressionError::NotSupported { algorithm: self.algorithm, flags: self.flags })
            }
        }
    }

    /// Raw F2FS `i_compress_algorithm` ID.
    #[inline]
    pub const fn algorithm(&self) -> u8 {
        self.algorithm
    }

    /// Base-2 log of the compression block size in bytes.
    #[inline]
    pub const fn log_block_size(&self) -> u8 {
        self.log_block_size
    }

    /// Base-2 log of compression blocks per cluster.
    #[inline]
    pub const fn log_cluster_size(&self) -> u8 {
        self.log_cluster_size
    }

    /// Raw F2FS `i_compress_flag` bitfield (`COMPRESS_FLAG_CHKSUM` in bit 0, level in `8..=15`).
    #[inline]
    pub const fn flags(&self) -> u16 {
        self.flags
    }

    /// Returns true if this build can encode and decode this algorithm and flag combination.
    #[inline]
    pub const fn is_supported(&self) -> bool {
        self.algorithm == COMPRESS_ALGORITHM_LZ4 && (self.flags & !COMPRESS_FLAGS_SUPPORTED) == 0
    }

    /// Compression block size in bytes (`1 << log_block_size`).
    #[inline]
    pub const fn block_size(&self) -> u64 {
        1u64 << self.log_block_size
    }

    /// Number of compression blocks per cluster (`1 << log_cluster_size`).
    #[inline]
    pub const fn cluster_blocks(&self) -> u64 {
        1u64 << self.log_cluster_size
    }

    /// Byte size of an uncompressed cluster (`1 << (log_block_size + log_cluster_size)`).
    #[inline]
    pub const fn cluster_size(&self) -> u64 {
        1u64 << (self.log_block_size + self.log_cluster_size)
    }

    /// Maximum compressed cluster buffer size (`(cluster_blocks - 1) * block_size`).
    #[inline]
    pub const fn max_compressed_size(&self) -> u64 {
        (self.cluster_blocks() - 1) * self.block_size()
    }

    /// Returns true if compressed cluster checksums are enabled.
    #[inline]
    pub const fn has_checksum(&self) -> bool {
        (self.flags & COMPRESS_FLAG_CHKSUM) != 0
    }

    /// Rounds `offset` up to the next multiple of `block_size`, or `None` on overflow.
    #[inline]
    pub const fn align_up_block(&self, offset: u64) -> Option<u64> {
        offset.checked_next_multiple_of(self.block_size())
    }

    /// Rounds `offset` down to the start of its containing uncompressed cluster.
    #[inline]
    pub const fn align_down_cluster(&self, offset: u64) -> u64 {
        offset & !(self.cluster_size() - 1)
    }

    /// Rounds `offset` up to the next multiple of `cluster_size`, or `None` on overflow.
    #[inline]
    pub const fn align_up_cluster(&self, offset: u64) -> Option<u64> {
        offset.checked_next_multiple_of(self.cluster_size())
    }

    /// Compresses one full cluster into `out` (24-byte header + payload + block zero-padding).
    ///
    /// Returns `Ok(Some(padded_len))` if at least one block is saved, or `Ok(None)` if
    /// incompressible (`out` contents are unspecified on `Ok(None)` or `Err`). Uses
    /// `LZ4_compress_default` and ignores any compression level in bits `8..=15` of `flags`.
    pub fn compress_into(
        &self,
        uncompressed: &[u8],
        out: &mut [u8],
    ) -> Result<Option<usize>, CompressionError> {
        if !self.is_supported() {
            return Err(CompressionError::NotSupported {
                algorithm: self.algorithm,
                flags: self.flags,
            });
        }
        let block_size = self.block_size() as usize;
        let cluster_size = self.cluster_size() as usize;
        if uncompressed.len() != cluster_size {
            return Err(CompressionError::InvalidBufferSize(
                "uncompressed buffer must equal cluster size",
            ));
        }

        let max_total_bytes = self.max_compressed_size() as usize;
        let Some((header, payload)) = out
            .get_mut(..max_total_bytes)
            .and_then(|dst| dst.split_first_chunk_mut::<COMPRESS_HEADER_SIZE>())
        else {
            return Err(CompressionError::InvalidBufferSize(
                "output buffer smaller than maximum compressed cluster size",
            ));
        };

        // `is_supported()` guarantees LZ4, and `cluster_size <= 4 MiB` fits in `c_int`, so
        // `lz4::compress_into` only fails when the payload does not fit in `payload`.
        let Ok(compressed_len) = lz4::compress_into(uncompressed, payload) else {
            return Ok(None);
        };

        let checksum = if self.has_checksum() {
            f2fs_crc32(COMPRESS_CRC_SEED, &payload[..compressed_len])
        } else {
            0
        };
        header[0..4].copy_from_slice(&(compressed_len as u32).to_le_bytes());
        header[4..8].copy_from_slice(&checksum.to_le_bytes());
        header[8..].fill(0);

        let padded_len = (COMPRESS_HEADER_SIZE + compressed_len).next_multiple_of(block_size);
        payload[compressed_len..padded_len - COMPRESS_HEADER_SIZE].fill(0);
        Ok(Some(padded_len))
    }

    /// Decompresses an F2FS compressed cluster buffer into `out`.
    ///
    /// When `has_checksum()` is set, CRC-32 mismatches fail closed with `Corrupt` before
    /// decompression (stricter than Linux, which logs and returns decoded bytes). Accepts trailing
    /// slack blocks strictly below `cluster_size()` and ignores reserved header words (`8..24`).
    /// `out` contents are unspecified on `Err`.
    pub fn decompress_into(
        &self,
        compressed: &[u8],
        out: &mut [u8],
    ) -> Result<(), CompressionError> {
        if !self.is_supported() {
            return Err(CompressionError::NotSupported {
                algorithm: self.algorithm,
                flags: self.flags,
            });
        }
        let block_size = self.block_size() as usize;
        let cluster_size = self.cluster_size() as usize;
        if out.len() != cluster_size {
            return Err(CompressionError::InvalidBufferSize(
                "output buffer must equal cluster size",
            ));
        }

        let max_compressed_size = self.max_compressed_size() as usize;
        if compressed.len() < block_size
            || compressed.len() > max_compressed_size
            || !compressed.len().is_multiple_of(block_size)
        {
            return Err(CompressionError::Corrupt(
                "compressed cluster length not a valid sub-cluster multiple of block size",
            ));
        }
        // Proven at compile time: `block_size >= (1 << MIN_LOG_BLOCK_SIZE) > COMPRESS_HEADER_SIZE`.
        let (header, payload) = compressed.split_at(COMPRESS_HEADER_SIZE);
        let compressed_len =
            u32::from_le_bytes([header[0], header[1], header[2], header[3]]) as usize;
        let stored_checksum = u32::from_le_bytes([header[4], header[5], header[6], header[7]]);
        if compressed_len == 0 || compressed_len > payload.len() {
            return Err(CompressionError::Corrupt("compressed payload length out of bounds"));
        }
        let compressed_data = &payload[..compressed_len];
        if self.has_checksum() && f2fs_crc32(COMPRESS_CRC_SEED, compressed_data) != stored_checksum
        {
            return Err(CompressionError::Corrupt("CRC-32 mismatch"));
        }

        let written = lz4::decompress_into(compressed_data, out)
            .map_err(|_| CompressionError::DecompressFailed)?;
        if written != cluster_size {
            return Err(CompressionError::Corrupt(
                "decompressed length did not match cluster size",
            ));
        }
        Ok(())
    }
}

/// Computes Linux F2FS CRC-32 (reflected IEEE 802.3 without initial or final bit-inversion).
#[inline]
pub fn f2fs_crc32(seed: u32, data: &[u8]) -> u32 {
    let mut hasher = crc32fast::Hasher::new_with_initial(!seed);
    hasher.update(data);
    !hasher.finalize()
}

#[cfg(test)]
mod tests {
    use super::*;
    use assert_matches::assert_matches;
    use test_case::test_case;

    fn reference_f2fs_crc32(mut seed: u32, buf: &[u8]) -> u32 {
        const CRC_POLY: u32 = 0xedb8_8320;
        for &byte in buf {
            seed ^= byte as u32;
            for _ in 0..8 {
                seed = (seed >> 1) ^ (if (seed & 1) == 1 { CRC_POLY } else { 0 });
            }
        }
        seed
    }

    fn compressible_bytes(len: usize, tag: u8) -> Vec<u8> {
        (0..len).map(|i| tag.wrapping_add(((i / 128) % 7) as u8)).collect()
    }

    fn incompressible_bytes(len: usize, seed: u64) -> Vec<u8> {
        let mut state = seed | 1;
        (0..len)
            .map(|_| {
                state ^= state >> 12;
                state ^= state << 25;
                state ^= state >> 27;
                (state.wrapping_mul(0x2545_f491_4f6c_dd1d) >> 56) as u8
            })
            .collect()
    }

    fn compress_valid(params: ClusterParams, plain: &[u8]) -> Vec<u8> {
        // Oversized buffer (`cluster_size > max_compressed_size`) verifies caller slack handling.
        let mut out = vec![0xA5u8; params.cluster_size() as usize];
        let padded_len = params.compress_into(plain, &mut out).unwrap().unwrap();
        out.truncate(padded_len);
        out
    }

    fn make_cluster(block_size: usize, cdata: &[u8], with_chksum: bool) -> Vec<u8> {
        let mut buf = vec![0u8; (COMPRESS_HEADER_SIZE + cdata.len()).next_multiple_of(block_size)];
        buf[0..4].copy_from_slice(&(cdata.len() as u32).to_le_bytes());
        if with_chksum {
            buf[4..8].copy_from_slice(&f2fs_crc32(COMPRESS_CRC_SEED, cdata).to_le_bytes());
        }
        buf[COMPRESS_HEADER_SIZE..COMPRESS_HEADER_SIZE + cdata.len()].copy_from_slice(cdata);
        buf
    }

    #[test]
    fn test_f2fs_crc32_matches_reference() {
        let block_4k = incompressible_bytes(4096, 0xA1B2_C3D4);
        let unaligned_large = incompressible_bytes(4113, 0x55AA_1234);
        for seed in [0, COMPRESS_CRC_SEED, 0x1234_5678, u32::MAX] {
            for input in [
                &b""[..],
                b"hello",
                b"The quick brown fox jumps over the lazy dog",
                block_4k.as_slice(),
                unaligned_large.as_slice(),
            ] {
                assert_eq!(f2fs_crc32(seed, input), reference_f2fs_crc32(seed, input));
            }
        }
        let (part1, part2) = block_4k.split_at(192);
        assert_eq!(
            f2fs_crc32(f2fs_crc32(COMPRESS_CRC_SEED, part1), part2),
            f2fs_crc32(COMPRESS_CRC_SEED, &block_4k)
        );
    }

    #[test]
    fn test_cluster_params_validation_and_geometry() {
        let flags = COMPRESS_FLAG_CHKSUM | (9u16 << 8);
        let p = ClusterParams::new(COMPRESS_ALGORITHM_LZ4, 12, 2, flags).unwrap();
        assert_eq!(
            (p.algorithm(), p.log_block_size(), p.log_cluster_size(), p.flags()),
            (COMPRESS_ALGORITHM_LZ4, 12, 2, flags)
        );
        assert!(p.has_checksum() && p.is_supported());
        assert_eq!(
            (p.align_up_block(0), p.align_up_block(1), p.align_up_block(u64::MAX)),
            (Some(0), Some(4096), None)
        );
        for (off, down, up) in [
            (0, 0, Some(0)),
            (1, 0, Some(16384)),
            (16383, 0, Some(16384)),
            (16384, 16384, Some(16384)),
            (16385, 16384, Some(32768)),
            (u64::MAX, u64::MAX & !16383, None),
        ] {
            assert_eq!((p.align_down_cluster(off), p.align_up_cluster(off)), (down, up));
        }

        for (lbs, lcs, expected) in [
            (12, 2, (4096, 4, 16384, 12288)),
            (14, 2, (16384, 4, 65536, 49152)),
            (12, 8, (4096, 256, 1024 * 1024, 255 * 4096)),
            (14, 8, (16384, 256, 4 * 1024 * 1024, 255 * 16384)),
        ] {
            let g = ClusterParams::new(COMPRESS_ALGORITHM_LZ4, lbs, lcs, 0).unwrap();
            assert_eq!(
                (g.block_size(), g.cluster_blocks(), g.cluster_size(), g.max_compressed_size()),
                expected
            );
        }

        for lbs in [11, 15] {
            assert_eq!(
                ClusterParams::new(COMPRESS_ALGORITHM_LZ4, lbs, 2, 0),
                Err(CompressionError::InvalidLogBlockSize(lbs))
            );
        }
        for lcs in [1, 9] {
            assert_eq!(
                ClusterParams::new(COMPRESS_ALGORITHM_LZ4, 12, lcs, 0),
                Err(CompressionError::InvalidLogClusterSize(lcs))
            );
        }

        let zstd = ClusterParams::new(COMPRESS_ALGORITHM_ZSTD, 12, 2, flags).unwrap();
        let bad_flags = ClusterParams::new(COMPRESS_ALGORITHM_LZ4, 12, 2, 0x0002).unwrap();
        assert!(!zstd.is_supported() && !bad_flags.is_supported());
        let mut out = vec![0u8; 16384];
        assert_eq!(
            bad_flags.compress_into(&[0u8; 16384], &mut out),
            Err(CompressionError::NotSupported {
                algorithm: COMPRESS_ALGORITHM_LZ4,
                flags: 0x0002
            })
        );
        assert_eq!(
            zstd.decompress_into(&[0u8; 4096], &mut out),
            Err(CompressionError::NotSupported { algorithm: COMPRESS_ALGORITHM_ZSTD, flags })
        );

        assert_eq!(Algorithm::try_from(COMPRESS_ALGORITHM_LZ4), Ok(Algorithm::Lz4));
        assert_eq!(Algorithm::try_from(COMPRESS_ALGORITHM_ZSTD), Ok(Algorithm::Zstd));
        assert_eq!(
            Algorithm::try_from(99),
            Err(CompressionError::NotSupported { algorithm: 99, flags: 0 })
        );
        assert_eq!(u8::from(Algorithm::Lz4), COMPRESS_ALGORITHM_LZ4);
        assert_eq!(u8::from(Algorithm::Zstd), COMPRESS_ALGORITHM_ZSTD);

        let typed = ClusterParams::from_codec(Algorithm::Lz4, 12, 2, Checksum::Enabled).unwrap();
        assert_eq!(typed.codec(), Ok(Algorithm::Lz4));
        assert!(typed.has_checksum());
        let no_chksum =
            ClusterParams::from_codec(Algorithm::Zstd, 12, 2, Checksum::Disabled).unwrap();
        assert_eq!(no_chksum.codec(), Ok(Algorithm::Zstd));
        assert!(!no_chksum.has_checksum());
        assert_eq!(p.codec(), Ok(Algorithm::Lz4));
        assert_eq!(zstd.codec(), Ok(Algorithm::Zstd));
        assert_eq!(
            bad_flags.codec(),
            Err(CompressionError::NotSupported {
                algorithm: COMPRESS_ALGORITHM_LZ4,
                flags: 0x0002
            })
        );
        let unknown_alg = ClusterParams::new(99, 12, 2, 0).unwrap();
        assert_eq!(
            unknown_alg.codec(),
            Err(CompressionError::NotSupported { algorithm: 99, flags: 0 })
        );
    }

    #[test]
    fn test_decompress_linux_golden_cluster() {
        // 4-block cluster compressed into 1 block by Linux 7.3 F2FS (lz4 + chksum; 4 x 4 KiB pages
        // of `[page_idx_le32, b'A'; 4092]`): header (`clen = 90`, `chksum = 0xe7c28640`) + payload.
        const LINUX_CLUSTER_PREFIX: [u8; 114] = [
            0x5a, 0x00, 0x00, 0x00, 0x40, 0x86, 0xc2, 0xe7, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00,
            0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x5f, 0x00, 0x00, 0x00,
            0x00, 0x41, 0x01, 0x00, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff,
            0xff, 0xff, 0xff, 0xff, 0xff, 0xf7, 0x1f, 0x01, 0x00, 0x10, 0xff, 0xff, 0xff, 0xff,
            0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xfb, 0x1f, 0x02,
            0x00, 0x10, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff,
            0xff, 0xff, 0xff, 0xfb, 0x1f, 0x03, 0x00, 0x10, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff,
            0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xf6, 0x50, 0x41, 0x41, 0x41,
            0x41, 0x41,
        ];
        let mut compressed = vec![0u8; 4096];
        compressed[..LINUX_CLUSTER_PREFIX.len()].copy_from_slice(&LINUX_CLUSTER_PREFIX);

        let params =
            ClusterParams::new(COMPRESS_ALGORITHM_LZ4, 12, 2, COMPRESS_FLAG_CHKSUM).unwrap();
        let mut decoded = vec![0u8; params.cluster_size() as usize];
        params.decompress_into(&compressed, &mut decoded).unwrap();

        let mut expected = vec![b'A'; 16384];
        for page in 0u32..4 {
            expected[page as usize * 4096..page as usize * 4096 + 4]
                .copy_from_slice(&page.to_le_bytes());
        }
        assert_eq!(decoded, expected);
    }

    #[test_case(12, 2, COMPRESS_FLAG_CHKSUM | (6u16 << 8); "bs_4k_cs_4_chksum")]
    #[test_case(14, 2, COMPRESS_FLAG_CHKSUM | (6u16 << 8); "bs_16k_cs_4_chksum")]
    #[test_case(12, 2, 0; "bs_4k_cs_4_no_chksum")]
    #[test_case(12, 8, COMPRESS_FLAG_CHKSUM; "bs_4k_cs_256_chksum")]
    fn test_lz4_cluster_roundtrip(log_block_size: u8, log_cluster_size: u8, flags: u16) {
        let params =
            ClusterParams::new(COMPRESS_ALGORITHM_LZ4, log_block_size, log_cluster_size, flags)
                .unwrap();
        let (block_size, cluster_size, max_compressed_size) = (
            params.block_size() as usize,
            params.cluster_size() as usize,
            params.max_compressed_size() as usize,
        );
        let plain = compressible_bytes(cluster_size, 0x11);
        let compressed = compress_valid(params, &plain);
        assert!(compressed.len() >= block_size && compressed.len() <= max_compressed_size);
        assert!(compressed.len().is_multiple_of(block_size));

        let (header, payload) = compressed.split_first_chunk::<COMPRESS_HEADER_SIZE>().unwrap();
        let clen = u32::from_le_bytes([header[0], header[1], header[2], header[3]]) as usize;
        let checksum = u32::from_le_bytes([header[4], header[5], header[6], header[7]]);
        assert_eq!(&header[8..], &[0u8; 16]);
        assert_eq!(
            checksum,
            if params.has_checksum() {
                reference_f2fs_crc32(COMPRESS_CRC_SEED, &payload[..clen])
            } else {
                0
            }
        );
        assert!(payload[clen..].iter().all(|&b| b == 0));

        let mut decoded = vec![0u8; cluster_size];
        params.decompress_into(&compressed, &mut decoded).unwrap();
        assert_eq!(decoded, plain);

        // Non-zero reserved words, trailing slack up to `max_compressed_size`, and (when disabled)
        // non-zero checksum bytes are ignored on decode, matching Linux.
        let mut with_slack = compressed.clone();
        if !params.has_checksum() {
            with_slack[4..8].copy_from_slice(&0xDEAD_BEEFu32.to_le_bytes());
        }
        with_slack[8..COMPRESS_HEADER_SIZE].fill(0xAA);
        with_slack[COMPRESS_HEADER_SIZE + clen..].fill(0xBB);
        with_slack.resize(max_compressed_size, 0xCC);
        decoded.fill(0);
        params.decompress_into(&with_slack, &mut decoded).unwrap();
        assert_eq!(decoded, plain);

        // Exact `max_compressed_size` encode/decode (`cluster_blocks - 1` blocks).
        if log_cluster_size == 2 {
            let mut max_plain = incompressible_bytes(2 * block_size, 0xCAFE_BABE);
            max_plain.resize(cluster_size, 0x42);
            let mut max_out = vec![0xA5u8; max_compressed_size];
            assert_eq!(
                params.compress_into(&max_plain, &mut max_out).unwrap(),
                Some(max_compressed_size)
            );
            decoded.fill(0);
            params.decompress_into(&max_out, &mut decoded).unwrap();
            assert_eq!(decoded, max_plain);
        }

        // Incompressible and barely-compressible clusters (saving 0 blocks) return `Ok(None)`.
        let mut scratch = vec![0u8; cluster_size];
        assert_eq!(
            params.compress_into(&incompressible_bytes(cluster_size, 0x1234_5678), &mut scratch),
            Ok(None)
        );
        let mut barely = incompressible_bytes(max_compressed_size, 0x8765_4321);
        barely.resize(cluster_size, 0);
        assert_eq!(params.compress_into(&barely, &mut scratch), Ok(None));
    }

    #[test_case(12; "bs_4k")]
    #[test_case(14; "bs_16k")]
    fn test_lz4_cluster_invalid_buffer_sizes(log_block_size: u8) {
        let p = ClusterParams::new(COMPRESS_ALGORITHM_LZ4, log_block_size, 2, COMPRESS_FLAG_CHKSUM)
            .unwrap();
        let (bs, cs, max_cs) =
            (p.block_size() as usize, p.cluster_size() as usize, p.max_compressed_size() as usize);
        let plain = vec![0u8; cs + 1];
        let mut scratch = vec![0u8; max_cs];
        let mut decoded = vec![0u8; cs + 1];
        let placeholder = vec![0u8; bs];

        for bad_len in [cs - 1, cs + 1] {
            assert_matches!(
                p.compress_into(&plain[..bad_len], &mut scratch),
                Err(CompressionError::InvalidBufferSize(_))
            );
            assert_matches!(
                p.decompress_into(&placeholder, &mut decoded[..bad_len]),
                Err(CompressionError::InvalidBufferSize(_))
            );
        }
        assert_matches!(
            p.compress_into(&plain[..cs], &mut scratch[..max_cs - 1]),
            Err(CompressionError::InvalidBufferSize(_))
        );
    }

    #[test_case(12; "bs_4k")]
    #[test_case(14; "bs_16k")]
    fn test_lz4_cluster_corruption(log_block_size: u8) {
        let p = ClusterParams::new(COMPRESS_ALGORITHM_LZ4, log_block_size, 2, COMPRESS_FLAG_CHKSUM)
            .unwrap();
        let (bs, cs) = (p.block_size() as usize, p.cluster_size() as usize);
        let compressed = compress_valid(p, &compressible_bytes(cs, 0x33));
        let mut decoded = vec![0u8; cs];

        for bad_len in [0, COMPRESS_HEADER_SIZE - 1, bs - 1, bs + 1, 2 * bs - 1, cs] {
            let mut bad = compressed.clone();
            bad.resize(bad_len, 0);
            assert_matches!(
                p.decompress_into(&bad, &mut decoded),
                Err(CompressionError::Corrupt(_))
            );
        }

        // Corrupt CRC-32 and exact `clen == payload.len()` both reach CRC validation.
        let mut bad_crc = compressed.clone();
        bad_crc[4] ^= 0xff;
        assert_eq!(
            p.decompress_into(&bad_crc, &mut decoded),
            Err(CompressionError::Corrupt("CRC-32 mismatch"))
        );

        let max_clen = (compressed.len() - COMPRESS_HEADER_SIZE) as u32;
        let mut bad = compressed.clone();
        bad[0..4].copy_from_slice(&max_clen.to_le_bytes());
        assert_eq!(
            p.decompress_into(&bad, &mut decoded),
            Err(CompressionError::Corrupt("CRC-32 mismatch"))
        );

        for clen in [0u32, max_clen + 1, compressed.len() as u32, u32::MAX] {
            bad[0..4].copy_from_slice(&clen.to_le_bytes());
            assert_eq!(
                p.decompress_into(&bad, &mut decoded),
                Err(CompressionError::Corrupt("compressed payload length out of bounds"))
            );
        }

        // Valid LZ4 stream decoding to fewer than `cluster_size` bytes.
        let short = make_cluster(bs, &lz4::compress(&vec![0x5Au8; bs]), true);
        assert_eq!(
            p.decompress_into(&short, &mut decoded),
            Err(CompressionError::Corrupt("decompressed length did not match cluster size"))
        );

        // Malformed LZ4 stream (truncated after match offset) with CRC disabled.
        let no_crc = ClusterParams::new(COMPRESS_ALGORITHM_LZ4, log_block_size, 2, 0).unwrap();
        let bad_payload = make_cluster(bs, &[0x10, 0x41, 0x00, 0x00], false);
        assert_eq!(
            no_crc.decompress_into(&bad_payload, &mut decoded),
            Err(CompressionError::DecompressFailed)
        );
    }
}
