// Copyright 2021 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

use crate::buffer::{BufferFuture, BufferRef, MutableBufferRef};
use crate::buffer_allocator::{BufferAllocator, BufferSource};
use crate::{Device, DeviceHolder};
use anyhow::{Error, anyhow, ensure};
use async_trait::async_trait;
use block_protocol::{ReadOptions, WriteFlags, WriteOptions};
use fuchsia_sync::Mutex;
use rand::RngExt as _;
use std::collections::HashMap;
use std::collections::hash_map::Entry;
use std::ops::Range;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use storage_units::BlockSize;

const CHUNK_SIZE: usize = 4096;
const TRANSFER_HEAP_SIZE: usize = 64 * 1024 * 1024;
const TRIM_PATTERN: u8 = 0xab;
const DISCARD_PATTERN: u8 = 0xaf;

pub enum Op {
    Read,
    Write,
    Flush,
}

pub trait Observer: Send + Sync {
    fn barrier(&self) {}

    /// Called after `len` bytes have been written at `offset`.
    fn write(&self, _offset: u64, _len: usize) {}
}

/// Sparse in-memory backing store for [`FakeDevice`].
///
/// Storing fixed-size chunks in `HashMap`s rather than a single dense `Vec<u8>` lets tests and
/// fuzzers create large virtual disks (e.g. multi-MiB or GiB images) without allocating memory for
/// untouched zero regions. On [`Inner::snapshot`], `dirty` chunks are frozen into a shared `Arc`
/// `base` map so repeated snapshots copy-on-write only modified chunks, and cloning a shared base
/// map retains `Arc`-shared unmodified chunk buffers.
#[derive(Debug, Default)]
struct Inner {
    base: Option<Arc<HashMap<u64, Arc<[u8; CHUNK_SIZE]>>>>,
    dirty: HashMap<u64, Arc<[u8; CHUNK_SIZE]>>,
    blocks_written_since_last_barrier: Vec<u64>,
}

impl Inner {
    fn read(&self, offset: u64, mut buffer: MutableBufferRef<'_>) {
        let total_len = buffer.len();
        let mut read = 0;
        while read < total_len {
            let current = offset + read as u64;
            let chunk = current / CHUNK_SIZE as u64;
            let chunk_offset = (current % CHUNK_SIZE as u64) as usize;
            let len = (total_len - read).min(CHUNK_SIZE - chunk_offset);
            let mut dst = buffer.reborrow().subslice_mut(read..read + len);
            match self
                .dirty
                .get(&chunk)
                .or_else(|| self.base.as_ref().and_then(|base_chunks| base_chunks.get(&chunk)))
            {
                Some(chunk_data) => {
                    dst.copy_from_slice(&chunk_data[chunk_offset..chunk_offset + len]);
                }
                None => dst.fill(0),
            }
            read += len;
        }
    }

    fn for_each_chunk_mut(
        &mut self,
        offset: u64,
        total_len: u64,
        mut should_allocate: impl FnMut(u64, usize) -> bool,
        mut apply: impl FnMut(&mut [u8], u64),
    ) {
        let mut written = 0u64;
        while written < total_len {
            let current = offset + written;
            let chunk = current / CHUNK_SIZE as u64;
            let chunk_offset = (current % CHUNK_SIZE as u64) as usize;
            let len = (total_len - written).min((CHUNK_SIZE - chunk_offset) as u64) as usize;
            let full_chunk = chunk_offset == 0 && len == CHUNK_SIZE;
            let target = match self.dirty.entry(chunk) {
                Entry::Occupied(entry) => Some(Arc::make_mut(entry.into_mut())),
                Entry::Vacant(entry) => {
                    let base_chunk =
                        self.base.as_ref().and_then(|base_chunks| base_chunks.get(&chunk));
                    if base_chunk.is_some() || should_allocate(written, len) {
                        let data = match base_chunk {
                            Some(base_data) if !full_chunk => Arc::new(**base_data),
                            _ => Arc::new([0u8; CHUNK_SIZE]),
                        };
                        Some(Arc::make_mut(entry.insert(data)))
                    } else {
                        None
                    }
                }
            };
            if let Some(target) = target {
                apply(&mut target[chunk_offset..chunk_offset + len], written);
            }
            written += len as u64;
        }
    }

    fn write_buffer(&mut self, offset: u64, buffer: BufferRef<'_>) {
        self.for_each_chunk_mut(
            offset,
            buffer.len() as u64,
            |_, _| true,
            |dst, written| {
                let start = written as usize;
                buffer.subslice(start..start + dst.len()).copy_to_slice(dst);
            },
        );
    }

    fn write_slice(&mut self, offset: u64, bytes: &[u8]) {
        self.for_each_chunk_mut(
            offset,
            bytes.len() as u64,
            |written, len| {
                let start = written as usize;
                bytes[start..start + len].iter().any(|&byte| byte != 0)
            },
            |dst, written| {
                let start = written as usize;
                dst.copy_from_slice(&bytes[start..start + dst.len()]);
            },
        );
    }

    fn fill_range(&mut self, range: Range<u64>, byte: u8) {
        self.for_each_chunk_mut(
            range.start,
            range.end - range.start,
            |_, _| byte != 0,
            |dst, _| dst.fill(byte),
        );
    }

    fn snapshot(&mut self) -> Self {
        if !self.dirty.is_empty() {
            match &mut self.base {
                Some(base) => Arc::make_mut(base).extend(self.dirty.drain()),
                None => self.base = Some(Arc::new(std::mem::take(&mut self.dirty))),
            }
        }
        Self {
            base: self.base.clone(),
            dirty: HashMap::new(),
            blocks_written_since_last_barrier: self.blocks_written_since_last_barrier.clone(),
        }
    }
}

/// A portable in-memory [`Device`] backed by a sparse 4 KiB chunk map.
///
/// Unwritten chunks are not allocated, a [`BufferAllocator`] can be shared across instances via
/// [`FakeDevice::with_allocator`], and [`Device::snapshot`] creates copy-on-write snapshots in
/// O(1) once the base image has been frozen.
pub struct FakeDevice {
    allocator: Arc<BufferAllocator>,
    block_size: BlockSize,
    size: u64,
    inner: Mutex<Inner>,
    closed: AtomicBool,
    operation_closure: Box<dyn Fn(Op) -> Result<(), Error> + Send + Sync>,
    read_only: AtomicBool,
    poisoned: AtomicBool,
    observer: Option<Box<dyn Observer>>,
    supports_barriers: bool,
}

impl FakeDevice {
    /// Creates an empty writable fake device with a dedicated 64 MiB transfer buffer pool.
    ///
    /// # Panics
    ///
    /// Panics if `block_size` is not a non-zero power of two, exceeds the 64 MiB transfer buffer
    /// pool, or if `block_count * block_size` overflows `u64`.
    pub fn new(block_count: u64, block_size: u32) -> Self {
        let block_size =
            BlockSize::new(block_size as u64).expect("block_size must be a non-zero power of two");
        let allocator =
            Arc::new(BufferAllocator::new(block_size, BufferSource::new(TRANSFER_HEAP_SIZE)));
        Self::with_allocator(block_count, block_size.get() as u32, allocator)
    }

    /// Creates an empty writable fake device sharing `allocator`.
    ///
    /// `block_size` must be a non-zero power of two that is a multiple of `allocator.block_size()`
    /// and fits within `allocator`'s buffer pool.
    ///
    /// # Panics
    ///
    /// Panics if `block_size` is invalid, not a multiple of `allocator.block_size()`, exceeds
    /// `allocator`'s buffer pool size, or if `block_count * block_size` overflows `u64`.
    pub fn with_allocator(
        block_count: u64,
        block_size: u32,
        allocator: Arc<BufferAllocator>,
    ) -> Self {
        let block_size =
            BlockSize::new(block_size as u64).expect("block_size must be a non-zero power of two");
        let allocator_block_size = allocator.block_size();
        assert!(
            block_size >= allocator_block_size && allocator_block_size.is_aligned(block_size.get()),
            "block_size ({block_size}) must be a multiple of allocator block size ({allocator_block_size})",
        );
        let pool_size = allocator.buffer_source().size() as u64;
        assert!(
            block_size.get() <= pool_size,
            "block_size ({block_size}) exceeds pool size ({pool_size})",
        );
        let size = block_count.checked_mul(block_size.get()).expect("device size overflow");
        Self {
            allocator,
            block_size,
            size,
            inner: Mutex::new(Inner::default()),
            closed: AtomicBool::new(false),
            operation_closure: Box::new(|_: Op| Ok(())),
            read_only: AtomicBool::new(false),
            poisoned: AtomicBool::new(false),
            observer: None,
            supports_barriers: false,
        }
    }

    pub fn set_observer(&mut self, observer: Box<dyn Observer>) {
        self.observer = Some(observer);
    }

    pub fn set_supports_barriers(&mut self, supported: bool) {
        self.supports_barriers = supported;
    }

    /// Sets a callback that will run at the beginning of read, write, and flush which will forward
    /// any errors, and proceed on Ok().
    pub fn set_op_callback(
        &mut self,
        cb: impl Fn(Op) -> Result<(), Error> + Send + Sync + 'static,
    ) {
        self.operation_closure = Box::new(cb);
    }

    /// Creates a fake block device from an image (which can be anything that implements
    /// std::io::Read).  The size of the device is determined by how much data is read.
    pub fn from_image(
        mut reader: impl std::io::Read,
        block_size: u32,
    ) -> Result<Self, std::io::Error> {
        let mut data = Vec::new();
        reader.read_to_end(&mut data)?;
        Ok(Self::from_vec(data, block_size))
    }

    /// Creates a fake block device from a `Vec`. The size of the device is determined by the size
    /// of the `Vec`.
    pub fn from_vec(data: Vec<u8>, block_size: u32) -> Self {
        let block_size =
            BlockSize::new(block_size as u64).expect("block_size must be a non-zero power of two");
        let allocator =
            Arc::new(BufferAllocator::new(block_size, BufferSource::new(TRANSFER_HEAP_SIZE)));
        let size = data.len() as u64;
        let mut inner = Inner::default();
        inner.write_slice(0, &data);
        Self {
            allocator,
            block_size,
            size,
            inner: Mutex::new(inner),
            closed: AtomicBool::new(false),
            operation_closure: Box::new(|_| Ok(())),
            read_only: AtomicBool::new(false),
            poisoned: AtomicBool::new(false),
            observer: None,
            supports_barriers: false,
        }
    }

    /// Writes arbitrary (possibly unaligned) bytes directly into the sparse backing store,
    /// clamping to the end of the device.
    ///
    /// This bypasses `closed`, `read_only`, [`Observer`], and barrier tracking. All-zero slices
    /// targeting unallocated chunks are skipped without allocating memory.
    pub fn write_bytes(&self, offset: u64, bytes: &[u8]) {
        if offset >= self.size || bytes.is_empty() {
            return;
        }
        let available = (self.size - offset).min(bytes.len() as u64) as usize;
        self.inner.lock().write_slice(offset, &bytes[..available]);
    }

    /// Returns an open, writable copy-on-write snapshot sharing this device's buffer allocator
    /// and frozen base chunks.
    ///
    /// Repeated snapshots of an unmodified device are O(1) (`Arc::clone`).
    fn clone_snapshot(&self) -> Self {
        Self {
            allocator: self.allocator.clone(),
            block_size: self.block_size,
            size: self.size,
            inner: Mutex::new(self.inner.lock().snapshot()),
            closed: AtomicBool::new(false),
            operation_closure: Box::new(|_: Op| Ok(())),
            read_only: AtomicBool::new(false),
            poisoned: AtomicBool::new(false),
            observer: None,
            supports_barriers: self.supports_barriers,
        }
    }
}

#[async_trait]
impl Device for FakeDevice {
    fn allocate_buffer(&self, size: usize) -> BufferFuture<'_> {
        assert!(!self.closed.load(Ordering::Relaxed));
        self.allocator.allocate_buffer(size)
    }

    fn block_size(&self) -> u32 {
        self.block_size.get() as u32
    }

    fn block_count(&self) -> u64 {
        self.size / self.block_size
    }

    async fn read_with_opts(
        &self,
        offset: u64,
        buffer: MutableBufferRef<'_>,
        _read_opts: ReadOptions,
    ) -> Result<(), Error> {
        ensure!(!self.closed.load(Ordering::Relaxed));
        (self.operation_closure)(Op::Read)?;
        assert!(self.block_size.is_aligned(offset));
        let size = buffer.len();
        let device_size = self.size;
        let end = offset.checked_add(size as u64).ok_or_else(|| {
            anyhow!("offset: {offset} len: {size} overflow (data.len: {device_size})")
        })?;
        ensure!(end <= device_size, "offset: {offset} len: {size} data.len: {device_size}");
        self.inner.lock().read(offset, buffer);
        Ok(())
    }

    async fn write_with_opts(
        &self,
        offset: u64,
        buffer: BufferRef<'_>,
        write_opts: WriteOptions,
    ) -> Result<(), Error> {
        ensure!(!self.closed.load(Ordering::Relaxed));
        ensure!(!self.read_only.load(Ordering::Relaxed));
        let mut inner = self.inner.lock();

        if write_opts.flags.contains(WriteFlags::PRE_BARRIER) {
            if let Some(observer) = &self.observer {
                observer.barrier();
            }
            inner.blocks_written_since_last_barrier.clear();
        }

        (self.operation_closure)(Op::Write)?;
        let block_size = self.block_size;
        assert!(block_size.is_aligned(offset));

        let size = buffer.len();
        let device_size = self.size;
        let end = offset.checked_add(size as u64).ok_or_else(|| {
            anyhow!("offset: {offset} len: {size} overflow (data.len: {device_size})")
        })?;
        ensure!(end <= device_size, "offset: {offset} len: {size} data.len: {device_size}");
        inner.write_buffer(offset, buffer);
        let first_block = offset / block_size;
        let block_count = size as u64 / block_size;
        inner.blocks_written_since_last_barrier.extend(first_block..first_block + block_count);
        // Drop the lock before calling out to the observer, so that it can't deadlock.
        drop(inner);
        if let Some(observer) = &self.observer {
            observer.write(offset, size);
        }
        Ok(())
    }

    async fn trim(&self, range: Range<u64>) -> Result<(), Error> {
        ensure!(!self.closed.load(Ordering::Relaxed));
        ensure!(!self.read_only.load(Ordering::Relaxed));
        assert!(self.block_size.is_aligned(&range));
        let device_size = self.size;
        ensure!(
            range.start <= range.end && range.end <= device_size,
            "trim range: {range:?} data.len: {device_size}"
        );
        // Blast over the range to simulate it being used for something else.
        self.inner.lock().fill_range(range, TRIM_PATTERN);
        Ok(())
    }

    async fn close(&self) -> Result<(), Error> {
        self.closed.store(true, Ordering::Relaxed);
        Ok(())
    }

    async fn flush(&self) -> Result<(), Error> {
        ensure!(!self.closed.load(Ordering::Relaxed));
        ensure!(!self.read_only.load(Ordering::Relaxed));
        self.inner.lock().blocks_written_since_last_barrier.clear();
        (self.operation_closure)(Op::Flush)
    }

    fn reopen(&self, read_only: bool) {
        self.closed.store(false, Ordering::Relaxed);
        self.read_only.store(read_only, Ordering::Relaxed);
    }

    fn is_read_only(&self) -> bool {
        self.read_only.load(Ordering::Relaxed)
    }

    fn supports_trim(&self) -> bool {
        true
    }

    fn supports_barriers(&self) -> bool {
        self.supports_barriers
    }

    fn snapshot(&self) -> Result<DeviceHolder, Error> {
        Ok(DeviceHolder::new(self.clone_snapshot()))
    }

    fn discard_random_since_last_flush(&self) -> Result<(), Error> {
        let block_size = self.block_size.get();
        let mut rng = rand::rng();
        let mut inner = self.inner.lock();
        let blocks = std::mem::take(&mut inner.blocks_written_since_last_barrier);
        log::info!("Discarding from {blocks:?}");
        let mut discarded = Vec::new();
        for block in blocks {
            if rng.random() {
                let start = block * block_size;
                let end = (start + block_size).min(self.size);
                inner.fill_range(start..end, DISCARD_PATTERN);
                discarded.push(block);
            }
        }
        log::info!("Discarded {discarded:?}");
        Ok(())
    }

    /// Sets the poisoned state for the device. A poisoned device will panic the thread that
    /// performs Drop on it.
    fn poison(&self) -> Result<(), Error> {
        self.poisoned.store(true, Ordering::Relaxed);
        Ok(())
    }
}

impl Drop for FakeDevice {
    fn drop(&mut self) {
        if self.poisoned.load(Ordering::Relaxed) {
            panic!("This device was poisoned to crash whomever is holding a reference here.");
        }
    }
}

#[cfg(test)]
mod tests {
    use super::{CHUNK_SIZE, FakeDevice, Observer, TRIM_PATTERN};
    use crate::Device;
    use crate::buffer_allocator::{BufferAllocator, BufferSource};
    use block_protocol::{WriteFlags, WriteOptions};
    use fuchsia_sync::Mutex;
    use std::sync::{Arc, OnceLock, Weak};
    use storage_units::BlockSize;

    const TEST_DEVICE_BLOCK_SIZE: usize = 512;

    #[fuchsia::test]
    async fn test_observer_write() {
        struct WriteObserver {
            device: Arc<OnceLock<Weak<FakeDevice>>>,
            events: Arc<Mutex<Vec<(u64, usize)>>>,
        }

        impl Observer for WriteObserver {
            fn write(&self, offset: u64, len: usize) {
                self.events.lock().push((offset, len));
                // `FakeDevice` must release its internal lock before calling the observer so
                // taking a snapshot from the observer callback cannot deadlock.
                let device = self.device.get().unwrap().upgrade().unwrap();
                let _ = device.snapshot().expect("snapshot failed");
            }
        }

        let device_cell = Arc::new(OnceLock::new());
        let events = Arc::new(Mutex::new(Vec::new()));
        let mut device = FakeDevice::new(16, TEST_DEVICE_BLOCK_SIZE as u32);
        device.set_observer(Box::new(WriteObserver {
            device: device_cell.clone(),
            events: events.clone(),
        }));
        let device = Arc::new(device);
        device_cell.set(Arc::downgrade(&device)).ok().unwrap();

        let mut buffer = device.allocate_buffer(2 * TEST_DEVICE_BLOCK_SIZE).await;
        buffer.fill(0x5a);
        device.write(TEST_DEVICE_BLOCK_SIZE as u64, buffer.as_ref()).await.expect("write failed");

        assert_eq!(
            *events.lock(),
            vec![(TEST_DEVICE_BLOCK_SIZE as u64, 2 * TEST_DEVICE_BLOCK_SIZE)]
        );
    }

    #[fuchsia::test(threads = 10)]
    async fn test_discard_random_with_barriers() {
        let device = FakeDevice::new(8192, TEST_DEVICE_BLOCK_SIZE as u32);
        // Loop 1000 times to catch errors.
        for _ in 0..1000 {
            let mut data = vec![0; 7 * TEST_DEVICE_BLOCK_SIZE];
            rand::fill(&mut data[..]);
            // Ensure that barriers work with overwrites.
            let indices = [1, 2, 3, 4, 3, 5, 6];
            for i in 0..indices.len() {
                let mut buffer = device.allocate_buffer(TEST_DEVICE_BLOCK_SIZE).await;
                if i == 2 || i == 5 {
                    buffer.copy_from_slice(
                        &data[indices[i] * TEST_DEVICE_BLOCK_SIZE
                            ..indices[i] * TEST_DEVICE_BLOCK_SIZE + TEST_DEVICE_BLOCK_SIZE],
                    );
                    device
                        .write_with_opts(
                            i as u64 * TEST_DEVICE_BLOCK_SIZE as u64,
                            buffer.as_ref(),
                            WriteOptions { flags: WriteFlags::PRE_BARRIER, ..Default::default() },
                        )
                        .await
                        .expect("Failed to write to FakeDevice");
                } else {
                    buffer.copy_from_slice(
                        &data[indices[i] * TEST_DEVICE_BLOCK_SIZE
                            ..indices[i] * TEST_DEVICE_BLOCK_SIZE + TEST_DEVICE_BLOCK_SIZE],
                    );
                    device
                        .write_with_opts(
                            i as u64 * TEST_DEVICE_BLOCK_SIZE as u64,
                            buffer.as_ref(),
                            WriteOptions::default(),
                        )
                        .await
                        .expect("Failed to write to FakeDevice");
                }
            }
            device.discard_random_since_last_flush().expect("failed to randomly discard writes");
            let mut discard = false;
            let mut discard_2 = false;
            for i in 0..7 {
                let mut read_buffer = device.allocate_buffer(TEST_DEVICE_BLOCK_SIZE).await;
                device
                    .read(i as u64 * TEST_DEVICE_BLOCK_SIZE as u64, read_buffer.as_mut())
                    .await
                    .expect("failed to read from FakeDevice");
                let mut read_data = vec![0u8; TEST_DEVICE_BLOCK_SIZE];
                read_buffer.copy_to_slice(&mut read_data);
                let expected_data = &data[indices[i] * TEST_DEVICE_BLOCK_SIZE
                    ..indices[i] * TEST_DEVICE_BLOCK_SIZE + TEST_DEVICE_BLOCK_SIZE];
                if i < 2 {
                    if expected_data != &read_data[..] {
                        discard = true;
                    }
                } else if i < 5 {
                    if discard == true {
                        assert_ne!(expected_data, &read_data[..]);
                        discard_2 = true;
                    } else if expected_data != &read_data[..] {
                        discard_2 = true;
                    }
                } else if discard_2 == true {
                    assert_ne!(expected_data, &read_data[..]);
                }
            }
        }
    }

    async fn read_bytes(device: &FakeDevice, offset: u64, len: usize) -> Vec<u8> {
        let mut buf = device.allocate_buffer(len).await;
        device.read(offset, buf.as_mut()).await.expect("device read failed");
        buf.to_vec()
    }

    #[fuchsia::test]
    async fn test_sparse_read_write_trim_and_write_bytes() {
        // 1 GiB virtual device backed sparsely without allocating unused chunks.
        let device = FakeDevice::new(2 * 1024 * 1024, 512);
        let mut buf = device.allocate_buffer(4096).await;
        buf.fill(0xff);
        device.read(1024 * 1024 * 512, buf.as_mut()).await.expect("sparse zero read failed");
        assert_eq!(buf.to_vec(), vec![0u8; 4096]);
        // Zero reads and all-zero write_bytes on unallocated regions allocate no chunks.
        device.write_bytes(0, &[0u8; CHUNK_SIZE * 2]);
        assert!(device.inner.lock().dirty.is_empty());
        assert!(device.inner.lock().base.is_none());

        // Unaligned write_bytes spanning a 4 KiB chunk boundary.
        let payload: Vec<u8> = (0..1000u32).map(|i| (i % 251) as u8).collect();
        device.write_bytes(CHUNK_SIZE as u64 - 250, &payload);
        let read_raw = read_bytes(&device, 0, CHUNK_SIZE * 2).await;
        assert_eq!(&read_raw[CHUNK_SIZE - 250..CHUNK_SIZE + 750], &payload[..]);

        // Device::write and read back across chunk boundaries.
        let mut write_buf = device.allocate_buffer(1536).await;
        write_buf.fill(0x5a);
        device.write(3584, write_buf.as_ref()).await.expect("device write failed");
        assert_eq!(read_bytes(&device, 3584, 1536).await, vec![0x5a; 1536]);

        // Full-chunk Device::write fast path across two whole chunks.
        let mut full_buf = device.allocate_buffer(CHUNK_SIZE * 2).await;
        full_buf.fill(0x3c);
        device.write(CHUNK_SIZE as u64 * 4, full_buf.as_ref()).await.expect("full write failed");
        assert_eq!(
            read_bytes(&device, CHUNK_SIZE as u64 * 4, CHUNK_SIZE * 2).await,
            vec![0x3c; CHUNK_SIZE * 2]
        );

        // Trim across a chunk boundary fills with TRIM_PATTERN.
        device.trim(3584..3584 + 1536).await.expect("trim failed");
        assert_eq!(read_bytes(&device, 3584, 1536).await, vec![TRIM_PATTERN; 1536]);

        // write_bytes clamps past device end and ignores offsets at/beyond end or empty slices.
        let tail_offset = device.size() - 256;
        device.write_bytes(tail_offset, &[0x7e; 512]);
        let tail = read_bytes(&device, device.size() - 512, 512).await;
        assert_eq!(&tail[..256], &[0u8; 256]);
        assert_eq!(&tail[256..], &[0x7e; 256]);
        device.write_bytes(device.size(), &[0x99; 512]);
        device.write_bytes(0, &[]);

        // Out-of-bounds, inverted trim, and u64-overflowing read/write are rejected.
        let oob_offset = device.size() - 512;
        let mut oob_buf = device.allocate_buffer(1024).await;
        assert!(device.read(oob_offset, oob_buf.as_mut()).await.is_err());
        assert!(device.write(oob_offset, oob_buf.as_ref()).await.is_err());
        assert!(device.trim(oob_offset..device.size() + 512).await.is_err());
        let (inverted_start, inverted_end) = (1024, 512);
        assert!(device.trim(inverted_start..inverted_end).await.is_err());
        let overflow_offset = u64::MAX - 511;
        assert!(device.read(overflow_offset, oob_buf.as_mut()).await.is_err());
        assert!(device.write(overflow_offset, oob_buf.as_ref()).await.is_err());
    }

    #[fuchsia::test]
    async fn test_cow_snapshot_isolation_and_zero_overwrite() {
        let base = FakeDevice::new(64, 512);
        base.write_bytes(0, &[0xaa; CHUNK_SIZE]);
        base.write_bytes(CHUNK_SIZE as u64, &[0xbb; CHUNK_SIZE]);
        base.write_bytes(CHUNK_SIZE as u64 * 2, &[0xee; 512]);

        let snap_a = base.clone_snapshot();
        let snap_b = base.clone_snapshot();

        // Partial zeroing and full-chunk zeroing over non-zero base chunks must take effect in
        // snap_a only.
        snap_a.write_bytes(0, &[0u8; 512]);
        snap_a.write_bytes(CHUNK_SIZE as u64, &[0u8; CHUNK_SIZE]);
        let mut write_buf = snap_a.allocate_buffer(512).await;
        write_buf.fill(0xcc);
        snap_a.write(CHUNK_SIZE as u64 * 2, write_buf.as_ref()).await.expect("snap_a write failed");

        // Mutating base while snap_a/snap_b are live and taking a second-generation snapshot must
        // exercise the shared-base Arc::make_mut merge while sharing unmodified chunk Arcs.
        base.write_bytes(512, &[0xdd; 512]);
        let snap_c = base.clone_snapshot();
        base.write_bytes(CHUNK_SIZE as u64 * 2, &[0x11; 512]);

        {
            let inner_b = snap_b.inner.lock();
            let inner_c = snap_c.inner.lock();
            let base_b = inner_b.base.as_ref().unwrap();
            let base_c = inner_c.base.as_ref().unwrap();
            assert!(!Arc::ptr_eq(base_b, base_c));
            assert!(!Arc::ptr_eq(&base_b[&0], &base_c[&0]));
            assert!(Arc::ptr_eq(&base_b[&1], &base_c[&1]));
            assert!(Arc::ptr_eq(&base_b[&2], &base_c[&2]));
        }

        assert_eq!(read_bytes(&snap_a, 0, 512).await, vec![0u8; 512]);
        assert_eq!(read_bytes(&snap_a, 512, 512).await, vec![0xaa; 512]);
        assert_eq!(read_bytes(&snap_a, CHUNK_SIZE as u64, CHUNK_SIZE).await, vec![0u8; CHUNK_SIZE]);
        assert_eq!(read_bytes(&snap_a, CHUNK_SIZE as u64 * 2, 512).await, vec![0xcc; 512]);

        assert_eq!(read_bytes(&snap_b, 0, 512).await, vec![0xaa; 512]);
        assert_eq!(read_bytes(&snap_b, 512, 512).await, vec![0xaa; 512]);
        assert_eq!(
            read_bytes(&snap_b, CHUNK_SIZE as u64, CHUNK_SIZE).await,
            vec![0xbb; CHUNK_SIZE]
        );
        assert_eq!(read_bytes(&snap_b, CHUNK_SIZE as u64 * 2, 512).await, vec![0xee; 512]);

        assert_eq!(read_bytes(&snap_c, 0, 512).await, vec![0xaa; 512]);
        assert_eq!(read_bytes(&snap_c, 512, 512).await, vec![0xdd; 512]);
        assert_eq!(
            read_bytes(&snap_c, CHUNK_SIZE as u64, CHUNK_SIZE).await,
            vec![0xbb; CHUNK_SIZE]
        );
        assert_eq!(read_bytes(&snap_c, CHUNK_SIZE as u64 * 2, 512).await, vec![0xee; 512]);
        assert_eq!(read_bytes(&base, CHUNK_SIZE as u64 * 2, 512).await, vec![0x11; 512]);
    }

    #[fuchsia::test]
    async fn test_shared_allocator_and_read_only_close() {
        let allocator = Arc::new(BufferAllocator::new(
            BlockSize::new(512).unwrap(),
            BufferSource::new(1024 * 1024),
        ));
        let dev_4k = FakeDevice::with_allocator(16, 4096, allocator.clone());
        let dev_512 = FakeDevice::with_allocator(128, 512, allocator);

        // Buffer allocation preserves the exact requested size without rounding up.
        let unaligned_buf = dev_4k.allocate_buffer(512).await;
        assert_eq!(unaligned_buf.len(), 512);
        let buf_4k = dev_4k.allocate_buffer(4096).await;
        assert_eq!(buf_4k.len(), 4096);
        let buf_512 = dev_512.allocate_buffer(512).await;
        assert_eq!(buf_512.len(), 512);

        dev_4k.reopen(true);
        assert!(dev_4k.is_read_only());
        assert!(dev_4k.write(0, buf_4k.as_ref()).await.is_err());
        assert!(dev_4k.flush().await.is_err());

        dev_4k.close().await.unwrap();
        let mut read_buf = dev_512.allocate_buffer(4096).await;
        assert!(dev_4k.read(0, read_buf.as_mut()).await.is_err());
    }

    #[test]
    #[should_panic(expected = "exceeds pool size")]
    fn test_with_allocator_rejects_block_size_exceeding_pool() {
        let allocator =
            Arc::new(BufferAllocator::new(BlockSize::new(512).unwrap(), BufferSource::new(2048)));
        let _ = FakeDevice::with_allocator(1, 4096, allocator);
    }

    #[fuchsia::test]
    async fn test_from_vec_non_block_aligned_length() {
        let mut data = vec![0u8; 1000];
        data[999] = 0x42;
        let device = FakeDevice::from_vec(data.clone(), 512);
        assert_eq!(device.block_count(), 1);
        assert_eq!(read_bytes(&device, 0, 1000).await, data);
    }
}
