// Copyright 2026 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.
use anyhow::Error;
use arbitrary::Unstructured;
use async_trait::async_trait;
use f2fs_reader::{BLOCK_SIZE, F2fsReader};
use fuchsia_runtime as _;
use fuzz::fuzz;
use std::io::Read;
use std::ops::Range;
use std::sync::{Arc, LazyLock};
use storage_device::buffer::{BufferFuture, BufferRef, MutableBufferRef};
use storage_device::buffer_allocator::{BufferAllocator, BufferSource};
use storage_device::{Device, ReadOptions, WriteOptions};
use storage_units::BlockSize;

const DECOMPRESS_CHUNK_SIZE: usize = 1024 * 1024;
static ZERO_BLOCK: [u8; BLOCK_SIZE] = [0; BLOCK_SIZE];

fn read_chunk(reader: &mut impl Read, buf: &mut [u8]) -> usize {
    let mut filled = 0;
    while filled < buf.len() {
        match reader.read(&mut buf[filled..]) {
            Ok(0) => break,
            Ok(n) => filled += n,
            Err(e) if e.kind() == std::io::ErrorKind::Interrupted => continue,
            Err(e) => panic!("failed to decode f2fs.img.zst: {e}"),
        }
    }
    filled
}

/// Decompresses `reader` into a sparse VMO, skipping all-zero blocks so Zircon
/// leaves them as uncommitted zero pages and avoiding a full-image heap copy.
fn load_sparse_vmo(mut reader: impl Read) -> zx::Vmo {
    let mut vmo_size = DECOMPRESS_CHUNK_SIZE as u64;
    let vmo = zx::Vmo::create_with_opts(zx::VmoOptions::RESIZABLE, vmo_size)
        .expect("failed to create VMO");
    let mut buf = vec![0u8; DECOMPRESS_CHUNK_SIZE];
    let mut offset = 0u64;

    loop {
        let filled = read_chunk(&mut reader, &mut buf);
        if filled == 0 {
            break;
        }
        let chunk = &buf[..filled];

        let flush_range = |start: usize, end: usize, vmo_size: &mut u64| {
            let write_end = offset + end as u64;
            if write_end > *vmo_size {
                *vmo_size = vmo_size.saturating_mul(2).max(write_end);
                vmo.set_size(*vmo_size).expect("failed to resize VMO");
            }
            vmo.write(&chunk[start..end], offset + start as u64).expect("failed to write to VMO");
        };

        let mut pending_start = None;
        let mut pos = 0;
        while pos < chunk.len() {
            let end = (pos + BLOCK_SIZE).min(chunk.len());
            if chunk[pos..end] == ZERO_BLOCK[..end - pos] {
                if let Some(start) = pending_start.take() {
                    flush_range(start, pos, &mut vmo_size);
                }
            } else if pending_start.is_none() {
                pending_start = Some(pos);
            }
            pos = end;
        }
        if let Some(start) = pending_start {
            flush_range(start, chunk.len(), &mut vmo_size);
        }

        offset += chunk.len() as u64;
    }

    if vmo_size != offset {
        vmo.set_size(offset).expect("failed to resize VMO to image size");
    }
    vmo.set_name(&zx::Name::new("f2fs-base-image").unwrap()).ok();
    vmo
}

// Allocate the base image once in a sparse VMO (~256 MiB logical, ~26 MiB non-zero).
static BASE_IMAGE_VMO: LazyLock<zx::Vmo> = LazyLock::new(|| {
    let file =
        std::fs::File::open("/pkg/testdata/f2fs.img.zst").expect("failed to open f2fs.img.zst");
    let decoder = zstd::Decoder::new(file).expect("failed to create zstd decoder");
    load_sparse_vmo(decoder)
});

// Reuse a single transfer buffer pool across iterations instead of creating and
// VMAR-mapping a 16 MiB VMO on every fuzz input.
static BUFFER_ALLOCATOR: LazyLock<BufferAllocator> = LazyLock::new(|| {
    BufferAllocator::new(
        const { BlockSize::new(BLOCK_SIZE as u64).unwrap() },
        BufferSource::new(16 * 1024 * 1024),
    )
});

// Anonymous constant matches `#[fuzz]` so Rust code cannot invoke this symbol directly.
const _: () = {
    #[cfg(fuzz_target = "f2fs_reader_fuzzer")]
    // SAFETY: `LLVMFuzzerInitialize` is libFuzzer's optional one-time init hook.
    // This symbol is only exported once because we compile one fuzz target at a time.
    #[unsafe(no_mangle)]
    pub extern "C" fn LLVMFuzzerInitialize(
        _argc: *mut std::ffi::c_int,
        _argv: *mut *mut *mut std::ffi::c_char,
    ) -> std::ffi::c_int {
        // Eagerly decompress the base image and map the transfer buffer before
        // libFuzzer starts running inputs so one-time setup is excluded from the
        // per-unit timeout.
        LazyLock::force(&BASE_IMAGE_VMO);
        LazyLock::force(&BUFFER_ALLOCATOR);
        0
    }
};

struct VmoBackedDevice {
    vmo: zx::Vmo,
    allocator: &'static BufferAllocator,
}

#[async_trait]
impl Device for VmoBackedDevice {
    fn allocate_buffer(&self, size: usize) -> BufferFuture<'_> {
        self.allocator.allocate_buffer(size)
    }

    fn block_size(&self) -> u32 {
        BLOCK_SIZE as u32
    }

    fn block_count(&self) -> u64 {
        self.vmo.get_size().unwrap() / BLOCK_SIZE as u64
    }

    async fn read_with_opts(
        &self,
        offset: u64,
        mut buffer: MutableBufferRef<'_>,
        _read_opts: ReadOptions,
    ) -> Result<(), Error> {
        buffer.copy_from_vmo(&self.vmo, offset)?;
        Ok(())
    }

    async fn write_with_opts(
        &self,
        offset: u64,
        buffer: BufferRef<'_>,
        _write_opts: WriteOptions,
    ) -> Result<(), Error> {
        buffer.copy_to_vmo(&self.vmo, offset)?;
        Ok(())
    }

    async fn trim(&self, _range: Range<u64>) -> Result<(), Error> {
        Ok(())
    }

    async fn close(&self) -> Result<(), Error> {
        Ok(())
    }

    async fn flush(&self) -> Result<(), Error> {
        Ok(())
    }

    fn is_read_only(&self) -> bool {
        false
    }

    fn supports_trim(&self) -> bool {
        false
    }
}
#[fuzz]
fn f2fs_reader_fuzzer(bytes: &[u8]) {
    if bytes.len() > 1024 * 1024 {
        return; // Oversized payload
    }

    // Create a CoW snapshot of the base image VMO.
    let base_vmo = &*BASE_IMAGE_VMO;
    let vmo_size = base_vmo.get_size().expect("failed to get VMO size");
    let child_vmo = base_vmo
        .create_child(zx::VmoChildOptions::SNAPSHOT_AT_LEAST_ON_WRITE, 0, vmo_size)
        .expect("failed to create CoW VMO");

    let mut u = Unstructured::new(bytes);

    // Allow the fuzzer to specify a few block overlays.
    // We only take a maximum of 16 blocks to keep memory usage reasonable.
    for _ in 0..16 {
        let Ok(offset) = u.arbitrary::<u32>() else { break };
        let Ok(data) = u.arbitrary::<Vec<u8>>() else { break };
        if data.is_empty() || data.len() > BLOCK_SIZE {
            continue;
        }

        let write_offset = (offset as u64 / BLOCK_SIZE as u64) * BLOCK_SIZE as u64
            + (offset as u64 % BLOCK_SIZE as u64);
        if write_offset + data.len() as u64 <= vmo_size {
            let _ = child_vmo.write(&data, write_offset);
        }
    }

    let device = VmoBackedDevice { vmo: child_vmo, allocator: &BUFFER_ALLOCATOR };

    let reader_result = futures::executor::block_on(F2fsReader::open_device(Arc::new(device)));
    if let Ok(reader) = reader_result {
        // We successfully parsed the SuperBlock and Checkpoint!

        // Let's do a few simple operations to fuzz the data structures:
        let _ = reader.root_ino();
        let _ = reader.max_ino();
        let _ = reader.summary_block_addr();

        // Always try to hit the root inode (guarantees directory coverage if the FS is vaguely valid),
        // plus one arbitrary fuzzer-chosen inode.
        let mut inodes_to_test = vec![reader.root_ino()];
        if let Ok(random_inode) = u.arbitrary::<u32>() {
            inodes_to_test.push(random_inode);
        }

        for target_inode in inodes_to_test {
            // Note that read_inode will try to read crypto context and xattr if they exist, so
            // while it looks like we don't test these here, we are still getting some coverage.
            if let Ok(_inode) = futures::executor::block_on(reader.read_inode(target_inode)) {
                // It was a valid inode!
                if let Ok(entries) = futures::executor::block_on(reader.readdir(target_inode)) {
                    for _ in entries {}
                }
                if let Ok(symlink) = futures::executor::block_on(reader.read_symlink(&_inode)) {
                    let _ = symlink;
                }

                // Exercise the xattr parsing
                let _ = &_inode.xattr;

                // Try reading a few arbitrary data blocks instead of just one
                for _ in 0..4 {
                    if let Ok(block_idx) = u.arbitrary::<u32>() {
                        if let Ok(data) =
                            futures::executor::block_on(reader.read_data(&_inode, block_idx))
                        {
                            let _ = data;
                        }
                    }
                }
            }
        }
    }
}
