// Copyright 2026 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

use anyhow::{Context, Error, anyhow, ensure};
use async_trait::async_trait;
use sparse::Chunk;
use sparse::reader::SparseReader;
use std::fs::File;
use std::ops::Range;
use std::os::unix::fs::FileExt as _;
use storage_device::buffer::{BufferFuture, BufferRef, MutableBufferRef};
use storage_device::buffer_allocator::{BufferAllocator, BufferSource};
use storage_device::{Device, ReadOptions, WriteOptions};
use storage_units::BlockSize;

const TRANSFER_HEAP_SIZE: usize = 32 * 1024 * 1024;

enum ChunkData {
    Raw { file_offset: u64 },
    Fill(u32),
    DontCare,
}

struct SparseChunk {
    logical_start: u64,
    logical_end: u64,
    data: ChunkData,
}

/// Read-only [`Device`] implementation backed directly by an Android sparse image file.
///
/// Parses the sparse chunk table once on construction and serves concurrent `read` requests
/// lock-free via [`FileExt::read_exact_at`] without unsparsing the image to disk.
pub(crate) struct SparseFileDevice {
    allocator: BufferAllocator,
    file: File,
    block_count: u64,
    chunks: Vec<SparseChunk>,
}

impl SparseFileDevice {
    /// Creates a new read-only [`SparseFileDevice`] over an Android sparse image `file`.
    pub(crate) fn new(file: File, block_size: u32) -> Result<Self, Error> {
        let block_size = BlockSize::new(block_size as u64)
            .ok_or_else(|| anyhow!("block_size {block_size} must be a non-zero power of two"))?;
        ensure!(
            block_size.get() <= TRANSFER_HEAP_SIZE as u64,
            "block_size {block_size} exceeds transfer heap size {TRANSFER_HEAP_SIZE}"
        );
        let (file, _offset, unsparsed_size, raw_chunks, sparse_block_size) =
            SparseReader::new(file)?.destruct();

        ensure!(
            sparse_block_size % 4 == 0,
            "Sparse image block size {sparse_block_size} is not a multiple of 4"
        );
        ensure!(unsparsed_size > 0, "Sparse image is empty");
        ensure!(
            block_size.is_aligned(unsparsed_size),
            "Sparse image size {unsparsed_size} is not aligned to block size {block_size}"
        );

        let file_len = {
            let metadata = file.metadata()?;
            metadata.is_file().then_some(metadata.len())
        };

        let mut chunks = Vec::with_capacity(raw_chunks.len());
        let mut expected_offset = 0u64;
        for (chunk, file_offset) in raw_chunks {
            let (start, size, data) = match chunk {
                Chunk::Raw { start, size } => {
                    let file_offset = file_offset
                        .ok_or_else(|| anyhow!("Raw sparse chunk missing file offset"))?;
                    let file_end = file_offset
                        .checked_add(size)
                        .ok_or_else(|| anyhow!("Raw sparse chunk file offset overflow"))?;
                    if let Some(file_len) = file_len {
                        ensure!(
                            file_end <= file_len,
                            "Sparse raw chunk {file_offset}..{file_end} past EOF ({file_len})"
                        );
                    }
                    (start, size, ChunkData::Raw { file_offset })
                }
                Chunk::Fill { start, size, value } => {
                    ensure!(size % 4 == 0, "Fill chunk size {size} is not a multiple of 4");
                    (start, size, ChunkData::Fill(value))
                }
                Chunk::DontCare { start, size } => (start, size, ChunkData::DontCare),
                Chunk::Crc32 { .. } => continue,
            };
            if size == 0 {
                continue;
            }
            ensure!(
                start == expected_offset,
                "Non-contiguous sparse chunk: expected offset {expected_offset}, got {start}"
            );
            let logical_end = start
                .checked_add(size)
                .ok_or_else(|| anyhow!("Sparse chunk logical offset overflow"))?;
            expected_offset = logical_end;
            chunks.push(SparseChunk { logical_start: start, logical_end, data });
        }
        ensure!(
            expected_offset == unsparsed_size,
            "Sparse chunks end at {expected_offset}, expected unsparsed size {unsparsed_size}"
        );

        let block_count = unsparsed_size / block_size.get();
        let allocator =
            BufferAllocator::new(block_size, BufferSource::new_trusted(TRANSFER_HEAP_SIZE));
        Ok(Self { allocator, file, block_count, chunks })
    }

    fn read_at(&self, mut dst: &mut [u8], mut logical_offset: u64) -> Result<(), Error> {
        if dst.is_empty() {
            return Ok(());
        }
        // `self.chunks` is strictly contiguous and non-empty over `0..self.size()`, so
        // `partition_point` locates the unique chunk covering `logical_offset` in O(log N).
        let mut chunk_idx = self.chunks.partition_point(|c| c.logical_end <= logical_offset);
        while !dst.is_empty() {
            let chunk = self.chunks.get(chunk_idx).ok_or_else(|| {
                anyhow!("Logical offset {logical_offset} out of bounds of sparse chunks")
            })?;
            debug_assert!(
                logical_offset >= chunk.logical_start && logical_offset < chunk.logical_end
            );
            let offset_in_chunk = logical_offset - chunk.logical_start;
            let avail = chunk.logical_end - logical_offset;
            let to_read = std::cmp::min(dst.len() as u64, avail) as usize;
            let (head, tail) = dst.split_at_mut(to_read);

            match chunk.data {
                ChunkData::Raw { file_offset } => {
                    let phys_offset = file_offset
                        .checked_add(offset_in_chunk)
                        .ok_or_else(|| anyhow!("Sparse raw file offset overflow"))?;
                    self.file.read_exact_at(head, phys_offset).with_context(|| {
                        format!(
                            "Failed to read {to_read} bytes at sparse file offset {phys_offset}"
                        )
                    })?;
                }
                ChunkData::Fill(value) => {
                    fill_pattern(head, value, offset_in_chunk);
                }
                ChunkData::DontCare => {
                    head.fill(0);
                }
            }

            dst = tail;
            logical_offset += to_read as u64;
            if logical_offset == chunk.logical_end {
                chunk_idx += 1;
            }
        }
        Ok(())
    }
}

fn fill_pattern(dst: &mut [u8], value: u32, offset_in_chunk: u64) {
    if value == 0 {
        dst.fill(0);
        return;
    }
    let mut pattern = value.to_le_bytes();
    pattern.rotate_left((offset_in_chunk % 4) as usize);
    let mut chunks = dst.chunks_exact_mut(4);
    for chunk in &mut chunks {
        chunk.copy_from_slice(&pattern);
    }
    let remainder = chunks.into_remainder();
    remainder.copy_from_slice(&pattern[..remainder.len()]);
}

#[async_trait]
impl Device for SparseFileDevice {
    fn allocate_buffer(&self, size: usize) -> BufferFuture<'_> {
        self.allocator.allocate_buffer(size)
    }

    fn block_size(&self) -> u32 {
        self.allocator.block_size().get() as u32
    }

    fn block_count(&self) -> u64 {
        self.block_count
    }

    async fn read_with_opts(
        &self,
        offset: u64,
        mut buffer: MutableBufferRef<'_>,
        _read_opts: ReadOptions,
    ) -> Result<(), Error> {
        let block_size = self.allocator.block_size();
        ensure!(block_size.is_aligned(offset), "Unaligned read offset: {offset}");
        ensure!(
            block_size.is_aligned(buffer.range().start as u64),
            "Unaligned buffer start: {}",
            buffer.range().start
        );
        ensure!(
            block_size.is_aligned(buffer.len() as u64),
            "Unaligned buffer length: {}",
            buffer.len()
        );
        let end = offset
            .checked_add(buffer.len() as u64)
            .ok_or_else(|| anyhow!("Read offset overflow: {offset} + {}", buffer.len()))?;
        ensure!(
            end <= self.size(),
            "Read out of bounds: {offset}..{end} exceeds device size {}",
            self.size()
        );
        if buffer.is_empty() {
            return Ok(());
        }
        if let Some(slice) = buffer.try_as_mut_slice() {
            self.read_at(slice, offset)?;
        } else {
            let mut data = vec![0u8; buffer.len()];
            self.read_at(&mut data, offset)?;
            buffer.copy_from_slice(&data);
        }
        Ok(())
    }

    async fn write_with_opts(
        &self,
        _offset: u64,
        _buffer: BufferRef<'_>,
        _write_opts: WriteOptions,
    ) -> Result<(), Error> {
        Err(anyhow!("SparseFileDevice is read-only"))
    }

    async fn trim(&self, _range: Range<u64>) -> Result<(), Error> {
        Err(anyhow!("SparseFileDevice is read-only"))
    }

    async fn close(&self) -> Result<(), Error> {
        Ok(())
    }

    async fn flush(&self) -> Result<(), Error> {
        Err(anyhow!("SparseFileDevice is read-only"))
    }

    fn is_read_only(&self) -> bool {
        true
    }

    fn supports_trim(&self) -> bool {
        false
    }
}

#[cfg(test)]
mod tests {
    use super::{SparseFileDevice, fill_pattern};
    use fuchsia_async as fasync;
    use futures::future::join_all;
    use sparse::builder::{DataSource, SparseImageBuilder};
    use sparse::reader::SparseReader;
    use std::fs::File;
    use std::io::{Read as _, Seek as _, SeekFrom, Write as _};
    use std::sync::Arc;
    use storage_device::Device;
    use tempfile::NamedTempFile;

    fn build_sparse_image(block_size: u32, sources: Vec<DataSource>) -> (NamedTempFile, Vec<u8>) {
        let mut temp = NamedTempFile::new().unwrap();
        let mut builder = SparseImageBuilder::new().set_block_size(block_size);
        for source in sources {
            builder = builder.add_source(source);
        }
        builder.build(temp.as_file_mut()).expect("build sparse image");
        temp.as_file_mut().seek(SeekFrom::Start(0)).unwrap();

        let mut expected = Vec::new();
        let mut reader = SparseReader::new(temp.reopen().unwrap()).expect("open SparseReader");
        reader.read_to_end(&mut expected).expect("read expected bytes");
        (temp, expected)
    }

    async fn read_device(device: &SparseFileDevice, offset: u64, len: usize) -> Vec<u8> {
        let mut buf = device.allocate_buffer(len).await;
        // Pre-fill with a non-zero sentinel so DontCare / zero-fill bugs cannot hide.
        buf.fill(0x5a);
        device.read(offset, buf.as_mut()).await.expect("device read failed");
        let mut data = vec![0u8; len];
        buf.copy_to_slice(&mut data);
        data
    }

    #[fuchsia::test]
    async fn test_read_raw_fill_dont_care_and_cross_chunk() {
        let raw_a: Vec<u8> = (0..8192).map(|i| (i % 251) as u8).collect();
        let raw_b: Vec<u8> = (0..4096).map(|i| ((i * 7 + 3) % 251) as u8).collect();
        let (sparse_file, expected) = build_sparse_image(
            4096,
            vec![
                DataSource::Buffer(raw_a.into_boxed_slice()),
                // 2048 u32s = 8192 bytes of 0x0102_0304 (LE: [0x04, 0x03, 0x02, 0x01])
                DataSource::Fill(0x0102_0304, 2048),
                DataSource::Skip(8192),
                // 1024 u32s = 4096 bytes of zero fill
                DataSource::Fill(0, 1024),
                DataSource::Buffer(raw_b.into_boxed_slice()),
            ],
        );
        let device =
            SparseFileDevice::new(sparse_file.reopen().unwrap(), 4096).expect("create device");

        assert_eq!(device.block_size(), 4096);
        assert_eq!(device.block_count(), (expected.len() / 4096) as u64);
        assert_eq!(device.size(), expected.len() as u64);
        assert!(device.is_read_only());
        assert!(!device.supports_trim());

        // Single-chunk reads from each chunk type.
        for block in 0..device.block_count() {
            let offset = block * 4096;
            let got = read_device(&device, offset, 4096).await;
            assert_eq!(got, expected[offset as usize..offset as usize + 4096]);
        }

        // Cross-chunk reads spanning Raw -> Fill -> DontCare -> ZeroFill -> Raw.
        let cross = read_device(&device, 4096, 24576).await;
        assert_eq!(cross, expected[4096..4096 + 24576]);

        // Full-image read in a single call.
        let full = read_device(&device, 0, expected.len()).await;
        assert_eq!(full, expected);

        // Zero-length reads at start and exact end of device succeed.
        let mut buf = device.allocate_buffer(4096).await;
        device.read(0, buf.subslice_mut(0..0)).await.expect("zero-len read at 0");
        device.read(device.size(), buf.subslice_mut(0..0)).await.expect("zero-len read at end");
    }

    #[fuchsia::test]
    async fn test_different_sparse_and_device_block_sizes() {
        // Case 1: sparse blk_sz (8192) > device block_size (4096), testing mid-chunk offsets.
        let raw: Vec<u8> = (0..16384).map(|i| (i % 199) as u8).collect();
        let (sparse_8k, expected_8k) = build_sparse_image(
            8192,
            vec![
                DataSource::Buffer(raw.into_boxed_slice()),
                DataSource::Fill(0xdead_beef, 2048), // 8192 bytes
                DataSource::Skip(8192),
            ],
        );
        let device_4k =
            SparseFileDevice::new(sparse_8k.reopen().unwrap(), 4096).expect("create 4k device");
        assert_eq!(device_4k.size(), expected_8k.len() as u64);
        for offset in (0..expected_8k.len()).step_by(4096) {
            let got = read_device(&device_4k, offset as u64, 4096).await;
            assert_eq!(got, expected_8k[offset..offset + 4096]);
        }
        // Cross-chunk read starting mid-Raw and ending mid-DontCare.
        let got = read_device(&device_4k, 12288, 16384).await;
        assert_eq!(got, expected_8k[12288..12288 + 16384]);

        // Case 2: sparse blk_sz (512) < device block_size (4096), so a single device block read
        // crosses 8 distinct sparse chunks.
        let (sparse_512, expected_512) = build_sparse_image(
            512,
            vec![
                DataSource::Buffer(vec![0x11; 512].into_boxed_slice()),
                DataSource::Fill(0x0102_0304, 128), // 512 bytes
                DataSource::Skip(512),
                DataSource::Buffer(vec![0x22; 512].into_boxed_slice()),
                DataSource::Fill(0x0506_0708, 128), // 512 bytes
                DataSource::Skip(512),
                DataSource::Fill(0, 128), // 512 bytes
                DataSource::Buffer(vec![0x33; 512].into_boxed_slice()),
            ],
        );
        let device_4k =
            SparseFileDevice::new(sparse_512.reopen().unwrap(), 4096).expect("create 4k device");
        assert_eq!(device_4k.block_count(), 1);
        let got = read_device(&device_4k, 0, 4096).await;
        assert_eq!(got, expected_512);
    }

    #[fuchsia::test(threads = 4)]
    async fn test_concurrent_reads() {
        let raw_a: Vec<u8> = (0..16384).map(|i| (i % 239) as u8).collect();
        let raw_b: Vec<u8> = (0..16384).map(|i| ((i * 13 + 5) % 239) as u8).collect();
        let (sparse_file, expected) = build_sparse_image(
            4096,
            vec![
                DataSource::Buffer(raw_a.into_boxed_slice()),
                DataSource::Fill(0x1122_3344, 4096), // 16384 bytes
                DataSource::Skip(16384),
                DataSource::Buffer(raw_b.into_boxed_slice()),
            ],
        );
        let device = Arc::new(
            SparseFileDevice::new(sparse_file.reopen().unwrap(), 4096).expect("create device"),
        );
        let expected = Arc::new(expected);
        let scope = fasync::Scope::new();
        let mut tasks = Vec::new();
        for task_idx in 0..16usize {
            let device = device.clone();
            let expected = expected.clone();
            tasks.push(scope.compute(async move {
                for iter in 0..8usize {
                    let block = ((task_idx * 5 + iter * 3) as u64) % (device.block_count() - 2);
                    let len = ((iter % 3) + 1) * 4096;
                    let offset = block * 4096;
                    let got = read_device(&device, offset, len).await;
                    assert_eq!(got, expected[offset as usize..offset as usize + len]);
                }
            }));
        }
        join_all(tasks).await;
    }

    #[fuchsia::test]
    async fn test_alignment_and_bounds_errors() {
        let (sparse_file, _) =
            build_sparse_image(4096, vec![DataSource::Buffer(vec![0xaa; 8192].into_boxed_slice())]);
        let device =
            SparseFileDevice::new(sparse_file.reopen().unwrap(), 4096).expect("create device");

        let mut buf = device.allocate_buffer(8192).await;

        // Unaligned device offset.
        device
            .read(512, buf.subslice_mut(0..4096))
            .await
            .expect_err("unaligned offset should fail");

        // Unaligned buffer length.
        device
            .read(0, buf.subslice_mut(0..512))
            .await
            .expect_err("unaligned buffer len should fail");

        // Unaligned buffer start offset.
        device
            .read(0, buf.subslice_mut(512..4608))
            .await
            .expect_err("unaligned buffer start should fail");

        // Read past end of device.
        device.read(4096, buf.subslice_mut(0..8192)).await.expect_err("read past end should fail");
        device
            .read(8192, buf.subslice_mut(0..4096))
            .await
            .expect_err("read starting at end should fail");

        // Offset overflow.
        let near_max = u64::MAX & !(4096u64 - 1);
        device
            .read(near_max, buf.subslice_mut(0..4096))
            .await
            .expect_err("offset overflow should fail");
    }

    #[fuchsia::test]
    async fn test_read_only_operations_rejected() {
        let (sparse_file, _) = build_sparse_image(4096, vec![DataSource::Skip(4096)]);
        let device =
            SparseFileDevice::new(sparse_file.reopen().unwrap(), 4096).expect("create device");

        let buf = device.allocate_buffer(4096).await;
        device.write(0, buf.as_ref()).await.expect_err("write should fail on read-only device");
        device.trim(0..4096).await.expect_err("trim should fail on read-only device");
        device.flush().await.expect_err("flush should fail on read-only device");
        device.close().await.expect("close should succeed");
    }

    #[fuchsia::test]
    async fn test_invalid_sparse_images() {
        // Empty sparse image (0 chunks).
        let mut empty_sparse = NamedTempFile::new().unwrap();
        SparseImageBuilder::new().build(empty_sparse.as_file_mut()).unwrap();
        empty_sparse.as_file_mut().seek(SeekFrom::Start(0)).unwrap();
        assert!(SparseFileDevice::new(empty_sparse.reopen().unwrap(), 4096).is_err());

        // Non-power-of-two device block size.
        let (valid_sparse, _) = build_sparse_image(4096, vec![DataSource::Skip(4096)]);
        assert!(SparseFileDevice::new(valid_sparse.reopen().unwrap(), 3000).is_err());
        assert!(SparseFileDevice::new(valid_sparse.reopen().unwrap(), 0).is_err());

        // Unsparsed size not aligned to requested device block size.
        let (small_sparse, _) = build_sparse_image(512, vec![DataSource::Skip(1536)]);
        assert!(SparseFileDevice::new(small_sparse.reopen().unwrap(), 4096).is_err());

        // Truncated sparse file (Raw payload cut short).
        let (truncated_sparse, _) =
            build_sparse_image(4096, vec![DataSource::Buffer(vec![0xab; 8192].into_boxed_slice())]);
        let len = truncated_sparse.as_file().metadata().unwrap().len();
        truncated_sparse.as_file().set_len(len - 1024).unwrap();
        assert!(SparseFileDevice::new(truncated_sparse.reopen().unwrap(), 4096).is_err());

        // Non-sparse file.
        let mut non_sparse = NamedTempFile::new().unwrap();
        non_sparse.write_all(&[0x42u8; 4096]).unwrap();
        non_sparse.flush().unwrap();
        let file = File::open(non_sparse.path()).unwrap();
        assert!(SparseFileDevice::new(file, 4096).is_err());

        // Malformed sparse image whose `blk_sz` (2) is not a multiple of 4, with two Fill chunks
        // summing to 4096 bytes (2 + 4094).
        let mut bad_blk_sz = NamedTempFile::new().unwrap();
        let mut raw_bytes = Vec::new();
        // SparseHeader (28 bytes, little-endian):
        // magic=0xED26FF3A, major=1, minor=0, file_hdr_sz=28, chunk_hdr_sz=12,
        // blk_sz=2, total_blks=2048, total_chunks=2, image_checksum=0.
        raw_bytes.extend_from_slice(&0xED26_FF3Au32.to_le_bytes());
        raw_bytes.extend_from_slice(&1u16.to_le_bytes());
        raw_bytes.extend_from_slice(&0u16.to_le_bytes());
        raw_bytes.extend_from_slice(&28u16.to_le_bytes());
        raw_bytes.extend_from_slice(&12u16.to_le_bytes());
        raw_bytes.extend_from_slice(&2u32.to_le_bytes());
        raw_bytes.extend_from_slice(&2048u32.to_le_bytes());
        raw_bytes.extend_from_slice(&2u32.to_le_bytes());
        raw_bytes.extend_from_slice(&0u32.to_le_bytes());
        // Chunk 1: CHUNK_TYPE_FILL (0xCAC2), chunk_sz=1 (2 bytes), total_sz=16, value=0x11223344.
        raw_bytes.extend_from_slice(&0xCAC2u16.to_le_bytes());
        raw_bytes.extend_from_slice(&0u16.to_le_bytes());
        raw_bytes.extend_from_slice(&1u32.to_le_bytes());
        raw_bytes.extend_from_slice(&16u32.to_le_bytes());
        raw_bytes.extend_from_slice(&0x1122_3344u32.to_le_bytes());
        // Chunk 2: CHUNK_TYPE_FILL (0xCAC2), chunk_sz=2047 (4094 bytes), total_sz=16.
        raw_bytes.extend_from_slice(&0xCAC2u16.to_le_bytes());
        raw_bytes.extend_from_slice(&0u16.to_le_bytes());
        raw_bytes.extend_from_slice(&2047u32.to_le_bytes());
        raw_bytes.extend_from_slice(&16u32.to_le_bytes());
        raw_bytes.extend_from_slice(&0x5566_7788u32.to_le_bytes());
        bad_blk_sz.write_all(&raw_bytes).unwrap();
        bad_blk_sz.flush().unwrap();
        assert!(SparseFileDevice::new(bad_blk_sz.reopen().unwrap(), 4096).is_err());
    }

    #[fuchsia::test]
    fn test_fill_pattern_unaligned_offsets() {
        // 0x0102_0304 in LE is [0x04, 0x03, 0x02, 0x01].
        let mut buf = [0u8; 9];
        fill_pattern(&mut buf, 0x0102_0304, 3);
        assert_eq!(buf, [0x01, 0x04, 0x03, 0x02, 0x01, 0x04, 0x03, 0x02, 0x01]);

        let mut short = [0u8; 2];
        fill_pattern(&mut short, 0x0102_0304, 1);
        assert_eq!(short, [0x03, 0x02]);

        let mut empty = [];
        fill_pattern(&mut empty, 0x0102_0304, 2);

        let mut zero = [0xffu8; 7];
        fill_pattern(&mut zero, 0, 1);
        assert_eq!(zero, [0u8; 7]);
    }
}
