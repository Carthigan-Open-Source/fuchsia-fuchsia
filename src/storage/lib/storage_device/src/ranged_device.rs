// Copyright 2025 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

use crate::buffer::{BufferRef, MutableBufferRef};
use crate::buffer_allocator::BufferFuture;
use crate::{Device, ReadOptions, WriteOptions};
use anyhow::{Error, ensure};
use std::future::{Future, ready};
use std::ops::Range;
use std::pin::Pin;
use std::sync::Arc;

/// Wrapper around a Device where we can only access a region within it.
pub struct RangedDevice {
    // The underlying device.
    source: Arc<dyn Device>,
    // Range (in bytes) of the accessible region in `source`.
    range: Range<u64>,
}

impl RangedDevice {
    /// Creates a new RangedDevice covering the given byte range of the source device.
    /// The range must be block-aligned. Zoned source devices are not supported.
    pub fn new(source: Arc<dyn Device>, range: Range<u64>) -> Result<Self, Error> {
        ensure!(source.zoned_info().is_none(), "RangedDevice does not support zoned devices");
        let block_size = source.block_size() as u64;
        ensure!(range.start % block_size == 0, "range.start must be block aligned");
        ensure!(range.end % block_size == 0, "range.end must be block aligned");
        ensure!(
            range.end <= source.block_count() * block_size,
            "failed to create RangedDevice (out of range)"
        );
        ensure!(range.end > range.start, "failed to create RangedDevice (no size)");
        Ok(Self { source: source.clone(), range })
    }

    fn num_blocks(&self) -> u64 {
        (self.range.end - self.range.start) / self.block_size() as u64
    }

    fn adjust_offset(&self, offset: u64, len: usize) -> Result<u64, Error> {
        let adjusted_offset = self
            .range
            .start
            .checked_add(offset)
            .ok_or_else(|| Error::msg("arithmetic overflow calculating offset"))?;
        let end = adjusted_offset
            .checked_add(len as u64)
            .ok_or_else(|| Error::msg("arithmetic overflow calculating offset"))?;
        if end > self.range.end {
            return Err(Error::msg("range end past end of device"));
        }
        Ok(adjusted_offset)
    }
}

// `#[async_trait]` is intentionally omitted so that forwarding methods return `self.source`'s
// boxed future directly without an extra heap allocation and dynamic poll indirection.
impl Device for RangedDevice {
    fn allocate_buffer(&self, size: usize) -> BufferFuture<'_> {
        self.source.allocate_buffer(size)
    }

    fn block_size(&self) -> u32 {
        self.source.block_size()
    }

    fn block_count(&self) -> u64 {
        self.num_blocks()
    }

    fn read_with_opts<'life0, 'life1, 'async_trait>(
        &'life0 self,
        offset: u64,
        buffer: MutableBufferRef<'life1>,
        read_opts: ReadOptions,
    ) -> Pin<Box<dyn Future<Output = Result<(), Error>> + Send + 'async_trait>>
    where
        'life0: 'async_trait,
        'life1: 'async_trait,
        Self: 'async_trait,
    {
        match self.adjust_offset(offset, buffer.len()) {
            Ok(adjusted_offset) => self.source.read_with_opts(adjusted_offset, buffer, read_opts),
            Err(error) => Box::pin(ready(Err(error))),
        }
    }

    fn write_with_opts<'life0, 'life1, 'async_trait>(
        &'life0 self,
        offset: u64,
        buffer: BufferRef<'life1>,
        opts: WriteOptions,
    ) -> Pin<Box<dyn Future<Output = Result<(), Error>> + Send + 'async_trait>>
    where
        'life0: 'async_trait,
        'life1: 'async_trait,
        Self: 'async_trait,
    {
        match self.adjust_offset(offset, buffer.len()) {
            Ok(adjusted_offset) => self.source.write_with_opts(adjusted_offset, buffer, opts),
            Err(error) => Box::pin(ready(Err(error))),
        }
    }

    fn trim<'life0, 'async_trait>(
        &'life0 self,
        _range: Range<u64>,
    ) -> Pin<Box<dyn Future<Output = Result<(), Error>> + Send + 'async_trait>>
    where
        'life0: 'async_trait,
        Self: 'async_trait,
    {
        Box::pin(ready(Err(Error::msg("RangedDevice does not support trim"))))
    }

    fn close<'life0, 'async_trait>(
        &'life0 self,
    ) -> Pin<Box<dyn Future<Output = Result<(), Error>> + Send + 'async_trait>>
    where
        'life0: 'async_trait,
        Self: 'async_trait,
    {
        self.source.close()
    }

    fn flush<'life0, 'async_trait>(
        &'life0 self,
    ) -> Pin<Box<dyn Future<Output = Result<(), Error>> + Send + 'async_trait>>
    where
        'life0: 'async_trait,
        Self: 'async_trait,
    {
        self.source.flush()
    }

    fn is_read_only(&self) -> bool {
        self.source.is_read_only()
    }

    fn supports_trim(&self) -> bool {
        false
    }

    fn supports_barriers(&self) -> bool {
        self.source.supports_barriers()
    }

    fn reopen(&self, read_only: bool) {
        self.source.reopen(read_only)
    }

    #[cfg(target_os = "fuchsia")]
    fn register_key<'life0, 'async_trait>(
        &'life0 self,
        key_token: zx::EventPair,
    ) -> Pin<Box<dyn Future<Output = Result<u8, zx::Status>> + Send + 'async_trait>>
    where
        'life0: 'async_trait,
        Self: 'async_trait,
    {
        self.source.register_key(key_token)
    }
}

#[cfg(test)]
mod tests {
    use super::RangedDevice;
    use crate::buffer::{BufferFuture, BufferRef, MutableBufferRef};
    use crate::fake_device::FakeDevice;
    use crate::{Device, InlineCryptoOptions, ReadOptions, WriteFlags, WriteOptions};
    use anyhow::Error;
    use async_trait::async_trait;
    use fuchsia_sync::Mutex;
    use std::ops::Range;
    use std::sync::Arc;

    #[derive(Debug, PartialEq)]
    enum Op {
        Read(u64, ReadOptions),
        Write(u64, WriteOptions),
    }

    /// Wraps a FakeDevice and records the offset and options of every read and write.
    struct RecordingDevice {
        inner: FakeDevice,
        ops: Mutex<Vec<Op>>,
    }

    #[async_trait]
    impl Device for RecordingDevice {
        fn allocate_buffer(&self, size: usize) -> BufferFuture<'_> {
            self.inner.allocate_buffer(size)
        }
        fn block_size(&self) -> u32 {
            self.inner.block_size()
        }
        fn block_count(&self) -> u64 {
            self.inner.block_count()
        }
        async fn read_with_opts(
            &self,
            offset: u64,
            buffer: MutableBufferRef<'_>,
            read_opts: ReadOptions,
        ) -> Result<(), Error> {
            self.ops.lock().push(Op::Read(offset, read_opts));
            self.inner.read_with_opts(offset, buffer, read_opts).await
        }
        async fn write_with_opts(
            &self,
            offset: u64,
            buffer: BufferRef<'_>,
            write_opts: WriteOptions,
        ) -> Result<(), Error> {
            self.ops.lock().push(Op::Write(offset, write_opts));
            self.inner.write_with_opts(offset, buffer, write_opts).await
        }
        async fn trim(&self, range: Range<u64>) -> Result<(), Error> {
            self.inner.trim(range).await
        }
        async fn close(&self) -> Result<(), Error> {
            self.inner.close().await
        }
        async fn flush(&self) -> Result<(), Error> {
            self.inner.flush().await
        }
        fn is_read_only(&self) -> bool {
            false
        }
        fn supports_trim(&self) -> bool {
            false
        }
        fn supports_barriers(&self) -> bool {
            self.inner.supports_barriers()
        }
        #[cfg(target_os = "fuchsia")]
        async fn register_key(&self, _key_token: zx::EventPair) -> Result<u8, zx::Status> {
            Ok(7)
        }
    }

    #[fuchsia::test]
    async fn test_ranged_device_forwards_options() {
        const BLOCK_SIZE: usize = 512;
        let device = Arc::new(RecordingDevice {
            inner: FakeDevice::new(8, BLOCK_SIZE as u32),
            ops: Mutex::new(Vec::new()),
        });
        let sub_device =
            RangedDevice::new(device.clone(), 2 * BLOCK_SIZE as u64..6 * BLOCK_SIZE as u64)
                .expect("failed to create new RangedDevice");

        let write_opts = WriteOptions {
            inline_crypto: InlineCryptoOptions::enabled(3, 0x1234_5678_0000_0042),
            flags: WriteFlags::FORCE_ACCESS,
        };
        let read_opts = ReadOptions { inline_crypto: InlineCryptoOptions::enabled(4, 0x99) };
        let mut buffer = sub_device.allocate_buffer(BLOCK_SIZE).await;
        sub_device
            .write_with_opts(BLOCK_SIZE as u64, buffer.as_ref(), write_opts)
            .await
            .expect("write failed");
        sub_device
            .read_with_opts(BLOCK_SIZE as u64, buffer.as_mut(), read_opts)
            .await
            .expect("read failed");

        // Offsets are translated into the source device; options (including the DUN) are passed
        // through unchanged.
        assert_eq!(
            *device.ops.lock(),
            vec![
                Op::Write(3 * BLOCK_SIZE as u64, write_opts),
                Op::Read(3 * BLOCK_SIZE as u64, read_opts)
            ]
        );
    }

    #[cfg(target_os = "fuchsia")]
    #[fuchsia::test]
    async fn test_ranged_device_forwards_register_key() {
        let device = Arc::new(RecordingDevice {
            inner: FakeDevice::new(8, 512),
            ops: Mutex::new(Vec::new()),
        });
        let sub_device =
            RangedDevice::new(device, 0..512).expect("failed to create new RangedDevice");
        let (token, _peer) = zx::EventPair::create();
        assert_eq!(sub_device.register_key(token).await, Ok(7));
    }

    #[fuchsia::test]
    async fn test_ranged_device_forwards_supports_barriers() {
        for supported in [false, true] {
            let mut fake = FakeDevice::new(8, 512);
            fake.set_supports_barriers(supported);
            let device = Arc::new(RecordingDevice { inner: fake, ops: Mutex::new(Vec::new()) });
            let sub_device =
                RangedDevice::new(device, 0..512).expect("failed to create new RangedDevice");
            assert_eq!(sub_device.supports_barriers(), supported);
        }
    }

    #[fuchsia::test]
    async fn test_ranged_device_reads() {
        const BLOCK_SIZE: usize = 512;
        let device = Arc::new(FakeDevice::new(8, BLOCK_SIZE as u32));

        let mut buffer = device.allocate_buffer(BLOCK_SIZE).await;
        buffer.fill(1);
        device.write(BLOCK_SIZE as u64, buffer.as_ref()).await.expect("failed to write to device");

        buffer.fill(2);
        device
            .write(2 * BLOCK_SIZE as u64, buffer.as_ref())
            .await
            .expect("failed to write to device");

        // Create a RangedDevice starting from block offset one, for three blocks.
        let sub_device =
            RangedDevice::new(device.clone(), BLOCK_SIZE as u64..4 * BLOCK_SIZE as u64)
                .expect("failed to create new RangedDevice");

        // Test reading from RangedDevice
        let mut ranged_device_buffer = sub_device.allocate_buffer(BLOCK_SIZE).await;
        sub_device
            .read(0, ranged_device_buffer.as_mut())
            .await
            .expect("failed to read from RangedDevice");
        let mut data = [0u8; 512];
        ranged_device_buffer.copy_to_slice(&mut data);
        assert_eq!(data, [1; 512]);

        sub_device
            .read(BLOCK_SIZE as u64, ranged_device_buffer.as_mut())
            .await
            .expect("failed to read from RangedDevice");
        let mut data = [0u8; 512];
        ranged_device_buffer.copy_to_slice(&mut data);
        assert_eq!(data, [2; 512]);

        sub_device
            .read(2 * BLOCK_SIZE as u64, ranged_device_buffer.as_mut())
            .await
            .expect("failed to read from RangedDevice");
        let mut data = [0u8; 512];
        ranged_device_buffer.copy_to_slice(&mut data);
        assert_eq!(data, [0; 512]);

        sub_device
            .read(3 * BLOCK_SIZE as u64, ranged_device_buffer.as_mut())
            .await
            .expect_err("unexepectedly passed reading out of range of RangedDevice");
    }

    #[fuchsia::test]
    async fn test_ranged_device_writes() {
        const BLOCK_SIZE: usize = 512;
        let device = Arc::new(FakeDevice::new(8, BLOCK_SIZE as u32));

        // Create a RangedDevice starting from block offset one, for three blocks.
        let block_offset = 1;
        let sub_device = RangedDevice::new(
            device.clone(),
            block_offset * BLOCK_SIZE as u64..(block_offset + 3) * BLOCK_SIZE as u64,
        )
        .expect("failed to create new RangedDevice");

        let mut invalid_buffer = sub_device.allocate_buffer(4 * BLOCK_SIZE).await;
        invalid_buffer.fill(3);
        sub_device
            .write(0, invalid_buffer.as_ref())
            .await
            .expect_err("unexpectedly passed writing a buffer that is too big");

        let mut write_buffer = sub_device.allocate_buffer(BLOCK_SIZE).await;
        write_buffer.fill(3);
        let write_block_offset = 2;
        sub_device
            .write(write_block_offset * BLOCK_SIZE as u64, write_buffer.as_ref())
            .await
            .expect("failed to write to RangedDevice");

        // Verify write on underlying device.
        let mut read_buffer = device.allocate_buffer(BLOCK_SIZE).await;
        device
            .read((block_offset + write_block_offset) * BLOCK_SIZE as u64, read_buffer.as_mut())
            .await
            .expect("failed to read from device");
        let mut data = [0u8; 512];
        read_buffer.copy_to_slice(&mut data);
        assert_eq!(data, [3; 512]);
    }

    #[fuchsia::test]
    async fn test_ranged_device_rejects_zoned_device() {
        use crate::ZonedDeviceInfo;
        use crate::fake_zoned_device::FakeZonedDevice;

        let info = ZonedDeviceInfo {
            conventional_size: 8192,
            zone_stride: 8192,
            zone_capacity: 8192,
            zone_count: 2,
            max_open_zones: 2,
        };
        let device: Arc<dyn Device> = Arc::new(FakeZonedDevice::new(4096, info));
        assert!(
            RangedDevice::new(device, 0..4096).is_err(),
            "RangedDevice::new must reject zoned source devices"
        );
    }
}
