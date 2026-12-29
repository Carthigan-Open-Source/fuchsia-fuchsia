// Copyright 2021 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

//! `storage_device` provides a higher-level portable API ([`Device`]) for interacting with block
//! devices.  This library also provides the [`Buffer`] type which is a contiguous, splittable
//! transfer buffer allocated out of a shared pool which can be used for I/O.
//!
//! The two main implementations are
//!   - [`block_device::BlockDevice`], which is backed by a [`block_client::Device`] and used on
//!     Fuchsia devices, and
//!   - [`file_backed_device::FileBackedDevice`], which is backed by a regular file and is portable.

use crate::buffer::{BufferFuture, BufferRef, MutableBufferRef};
use anyhow::{Error, bail};
use async_trait::async_trait;
// pub so `Device` trait implementations don't need to depend on the `block_protocol` crate
pub use block_protocol::{InlineCryptoOptions, ReadOptions, WriteFlags, WriteOptions};
use futures::channel::oneshot::{Sender, channel};
use std::future::Future;
use std::mem::ManuallyDrop;
use std::ops::{Deref, Range};
use std::pin::Pin;
use std::sync::{Arc, OnceLock};

pub mod buffer;
pub mod buffer_allocator;
pub mod splittable_buffer;

pub use splittable_buffer::{SplittableBuffer, SubHandle};

#[cfg(target_os = "fuchsia")]
pub mod block_device;
#[cfg(target_os = "fuchsia")]
pub mod pinned_buffer_allocator;

#[cfg(target_family = "unix")]
pub mod file_backed_device;

pub mod fake_device;
pub mod fake_zoned_device;

pub mod ranged_device;

/// Geometry of a hybrid conventional + host-managed sequential zoned block device.
///
/// Bytes `[0, conventional_size)` support random-access reads, writes, overwrites, and trim.
/// Starting at `conventional_size`, `zone_count` sequential-write-required zones are spaced by
/// `zone_stride` bytes, each exposing `zone_capacity <= zone_stride` writable bytes (any trailing
/// `[zone_capacity, zone_stride)` gap is unreadable and unwritable).
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct ZonedDeviceInfo {
    /// Size in bytes of the random-access conventional region `[0, conventional_size)`. Must be
    /// block-aligned; may be `0` for a pure sequential zoned device.
    pub conventional_size: u64,
    /// Distance in bytes between consecutive sequential zone start offsets (`>= zone_capacity`,
    /// non-zero, block-aligned).
    pub zone_stride: u64,
    /// Writable capacity in bytes of each sequential zone (`0 < zone_capacity <= zone_stride`,
    /// block-aligned).
    pub zone_capacity: u64,
    /// Number of sequential-write-required zones starting at `conventional_size`.
    pub zone_count: u32,
    /// Maximum active (`Open` + `Closed`) sequential zones allowed simultaneously by the device.
    /// Under ZUFS (JESD220H 13.4.23.3), both `Open` and `Closed` zones count toward this limit;
    /// `0` means unlimited.
    pub max_open_zones: u32,
}

impl ZonedDeviceInfo {
    /// Returns the total addressable byte span (`conventional_size + zone_count * zone_stride`),
    /// including any trailing unwritable gap bytes between `zone_capacity` and `zone_stride`.
    ///
    /// # Panics
    ///
    /// Panics if the computation overflows `u64`.
    pub fn total_size(&self) -> u64 {
        self.zone_stride
            .checked_mul(self.zone_count as u64)
            .and_then(|z| self.conventional_size.checked_add(z))
            .expect("ZonedDeviceInfo::total_size overflow")
    }

    /// Returns the total writable byte capacity (`conventional_size + zone_count * zone_capacity`),
    /// excluding unwritable gap bytes.
    ///
    /// # Panics
    ///
    /// Panics if the computation overflows `u64`.
    pub fn total_writable_bytes(&self) -> u64 {
        self.zone_capacity
            .checked_mul(self.zone_count as u64)
            .and_then(|z| self.conventional_size.checked_add(z))
            .expect("ZonedDeviceInfo::total_writable_bytes overflow")
    }

    /// Returns `true` if `phys_offset` falls inside the random-access conventional region.
    pub fn is_conventional(&self, phys_offset: u64) -> bool {
        phys_offset < self.conventional_size
    }

    /// Returns the physical start byte offset of sequential zone `zone_index`.
    ///
    /// # Panics
    ///
    /// Panics if `zone_index >= self.zone_count` or if the offset overflows `u64`.
    pub fn zone_start(&self, zone_index: u32) -> u64 {
        let zone_count = self.zone_count;
        assert!(
            zone_index < zone_count,
            "zone_index ({zone_index}) out of range (zone_count={zone_count})"
        );
        self.zone_stride
            .checked_mul(zone_index as u64)
            .and_then(|off| self.conventional_size.checked_add(off))
            .expect("ZonedDeviceInfo::zone_start overflow")
    }

    /// Returns the exclusive physical byte offset of the writable portion of `zone_index`
    /// (`zone_start(zone_index) + zone_capacity`).
    ///
    /// # Panics
    ///
    /// Panics if `zone_index >= self.zone_count` or if the offset overflows `u64`.
    pub fn zone_writable_end(&self, zone_index: u32) -> u64 {
        self.zone_start(zone_index)
            .checked_add(self.zone_capacity)
            .expect("ZonedDeviceInfo::zone_writable_end overflow")
    }

    /// Maps a physical byte offset in `[conventional_size, total_size)` to its sequential zone
    /// index (returning `Some(zone_index)` for trailing `[zone_capacity, zone_stride)` gap offsets
    /// as well), or returns `None` if `phys_offset` is conventional, out of range, or `zone_stride`
    /// is `0`.
    pub fn zone_index(&self, phys_offset: u64) -> Option<u32> {
        let rel = phys_offset.checked_sub(self.conventional_size)?;
        let idx = rel.checked_div(self.zone_stride)?;
        u32::try_from(idx).ok().filter(|&i| i < self.zone_count)
    }
}

/// ZBC-2 condition of a sequential-write-required zone.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum ZoneCondition {
    /// Zone contains no written data (`write_pointer == start`).
    Empty,
    /// Zone is currently open for sequential writes (collapses ZBC-2 implicit and explicit open).
    Open,
    /// Zone holds partial data and is not currently open (typically after reboot or power loss).
    Closed,
    /// Zone has been written or finished to capacity (`start + capacity`).
    Full,
}

/// Snapshot descriptor for a single sequential-write-required zone returned by
/// [`Device::report_zones`].
///
/// Per-device zone geometry (`zone_start`, `zone_stride`, `zone_capacity`) lives in
/// [`ZonedDeviceInfo`]; descriptors are ordered by zone index `0..zone_count`.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct ZoneDescriptor {
    /// Absolute physical byte offset where the next sequential write must begin. Under ZBC-2,
    /// hardware may report an invalid sentinel value when `condition == ZoneCondition::Full`;
    /// callers should treat a `Full` zone as written up to `info.zone_writable_end(zone_index)`.
    pub write_pointer: u64,
    /// Current ZBC-2 condition of this zone.
    pub condition: ZoneCondition,
}

#[async_trait]
/// Device is an abstract representation of an underlying block device.
pub trait Device: Send + Sync {
    /// Allocates a transfer buffer of at least `size` bytes for doing I/O with the device.
    /// The actual size of the buffer will be rounded up to a block-aligned size.
    /// Blocks until enough capacity is available in the buffer.
    ///
    /// # Panics
    ///
    /// Panics if `size` exceeds the device's maximum single transfer buffer allocation size.
    fn allocate_buffer(&self, size: usize) -> BufferFuture<'_>;

    /// Cleans up any transfer buffers that are no longer in use.
    fn clean_transfer_buffer(&self) {}

    /// Returns the block size of the device. Buffers are aligned to block-aligned chunks.
    fn block_size(&self) -> u32;

    /// Returns the number of blocks of the device.
    fn block_count(&self) -> u64;

    /// Returns the size in bytes of the device.
    fn size(&self) -> u64 {
        self.block_size() as u64 * self.block_count()
    }

    /// Fills `buffer` with blocks read from `offset`.
    fn read<'a>(
        &'a self,
        offset: u64,
        buffer: MutableBufferRef<'a>,
    ) -> Pin<Box<dyn Future<Output = Result<(), Error>> + Send + 'a>> {
        self.read_with_opts(offset, buffer, ReadOptions::default())
    }

    /// Fills `buffer` with blocks read from `offset`.
    async fn read_with_opts(
        &self,
        offset: u64,
        buffer: MutableBufferRef<'_>,
        read_opts: ReadOptions,
    ) -> Result<(), Error>;

    /// Writes the contents of `buffer` to the device at `offset`.
    fn write<'a>(
        &'a self,
        offset: u64,
        buffer: BufferRef<'a>,
    ) -> Pin<Box<dyn Future<Output = Result<(), Error>> + Send + 'a>> {
        self.write_with_opts(offset, buffer, WriteOptions::default())
    }

    /// Writes the contents of `buffer` to the device at `offset`.
    async fn write_with_opts(
        &self,
        offset: u64,
        buffer: BufferRef<'_>,
        write_opts: WriteOptions,
    ) -> Result<(), Error>;

    /// Trims the given device `range`.
    async fn trim(&self, range: Range<u64>) -> Result<(), Error>;

    /// Closes the block device. It is an error to continue using the device after this, but close
    /// itself is idempotent.
    async fn close(&self) -> Result<(), Error>;

    /// Flush the device.
    async fn flush(&self) -> Result<(), Error>;

    /// Reopens the device, making it usable again. (Only implemented for testing devices.)
    fn reopen(&self, _read_only: bool) {
        unreachable!();
    }
    /// Returns whether the device is read-only.
    fn is_read_only(&self) -> bool;

    /// Returns whether the device supports trim.
    fn supports_trim(&self) -> bool;

    /// Returns whether the device natively supports `WriteFlags::PRE_BARRIER` without emulating
    /// barriers with a device flush.
    fn supports_barriers(&self) -> bool {
        false
    }

    /// Returns a snapshot of the device.
    fn snapshot(&self) -> Result<DeviceHolder, Error> {
        bail!("Not supported");
    }

    /// Discards random blocks since the last flush.
    fn discard_random_since_last_flush(&self) -> Result<(), Error> {
        bail!("Not supported");
    }

    /// Poisons a device to panic on drop. Used to find hanging references.
    fn poison(&self) -> Result<(), Error> {
        bail!("Not supported");
    }

    /// Connects to the device's Mapper protocol.
    #[cfg(target_os = "fuchsia")]
    async fn connect_mapper(
        &self,
        server_end: fidl::endpoints::ServerEnd<fidl_fuchsia_storage_block::MapperMarker>,
    ) -> Result<(), zx::Status> {
        let _ = server_end.close_with_epitaph(zx::Status::NOT_SUPPORTED);
        Err(zx::Status::NOT_SUPPORTED)
    }

    /// Registers an inline encryption key handle with the underlying block session.
    #[cfg(target_os = "fuchsia")]
    async fn register_key(&self, _key_token: zx::EventPair) -> Result<u8, zx::Status> {
        Err(zx::Status::NOT_SUPPORTED)
    }

    /// Returns zoned geometry if this device exposes a hybrid conventional + sequential zoned
    /// layout, or `None` for standard random-access devices.
    ///
    /// Wrappers implementing [`Device`] around an inner device must either forward the zoned
    /// methods (`zoned_info`, `report_zones`, `finish_zone`, `reset_zone`) or reject zoned inner
    /// devices (as [`ranged_device::RangedDevice::new`] does).
    fn zoned_info(&self) -> Option<ZonedDeviceInfo> {
        None
    }

    /// Reports the current descriptor (condition and hardware write pointer) for every sequential
    /// zone, ordered by zone index `0..zone_count`.
    ///
    /// Returns `Err` by default on non-zoned devices.
    async fn report_zones(&self) -> Result<Vec<ZoneDescriptor>, Error> {
        bail!("Zoned operations not supported");
    }

    /// Finishes a sequential zone, advancing its write pointer to `start + capacity` (`Full`) and
    /// releasing any open-zone slot. Idempotent on zones that are already `Full`.
    ///
    /// Returns `Err` by default on non-zoned devices.
    async fn finish_zone(&self, _zone_index: u32) -> Result<(), Error> {
        bail!("Zoned operations not supported");
    }

    /// Resets a sequential zone's write pointer back to `start` (`Empty`), discarding all contents
    /// and releasing any open-zone slot. Idempotent on zones that are already `Empty`.
    ///
    /// Returns `Err` by default on non-zoned devices.
    async fn reset_zone(&self, _zone_index: u32) -> Result<(), Error> {
        bail!("Zoned operations not supported");
    }
}

// Arc<dyn Device> can easily be cloned and supports concurrent access, but sometimes exclusive
// access is required, in which case APIs should accept DeviceHolder.  It doesn't guarantee there
// aren't some users that hold an Arc<dyn Device> somewhere, but it does mean that something that
// accepts a DeviceHolder won't be sharing the device with something else that accepts a
// DeviceHolder.  For example, FxFilesystem accepts a DeviceHolder which means that you cannot
// create two FxFilesystem instances that are both sharing the same device.
pub struct DeviceHolder {
    device: ManuallyDrop<Arc<dyn Device>>,
    on_drop: OnceLock<Sender<DeviceHolder>>,
}

impl DeviceHolder {
    pub fn new(device: impl Device + 'static) -> Self {
        DeviceHolder { device: ManuallyDrop::new(Arc::new(device)), on_drop: OnceLock::new() }
    }

    // Ensures there are no dangling references to the device. Useful for tests to ensure orderly
    // shutdown.
    pub fn ensure_unique(&self) {
        assert_eq!(Arc::strong_count(&self.device), 1);
    }

    pub fn take_when_dropped(&self) -> impl Future<Output = DeviceHolder> + use<> {
        let (sender, receiver) = channel::<DeviceHolder>();
        self.on_drop
            .set(sender)
            .unwrap_or_else(|_| panic!("take_when_dropped should only be called once"));
        async { receiver.await.unwrap() }
    }
}

impl Drop for DeviceHolder {
    fn drop(&mut self) {
        if let Some(sender) = self.on_drop.take() {
            // SAFETY: `device` is not used again.
            let device = ManuallyDrop::new(unsafe { ManuallyDrop::take(&mut self.device) });
            // We don't care if this fails to send.
            let _ = sender.send(DeviceHolder { device, on_drop: OnceLock::new() });
        } else {
            // SAFETY: `device` is not used again.
            unsafe { ManuallyDrop::drop(&mut self.device) }
        }
    }
}

impl Deref for DeviceHolder {
    type Target = Arc<dyn Device>;

    fn deref(&self) -> &Self::Target {
        &self.device
    }
}

#[cfg(test)]
mod tests {
    use super::DeviceHolder;
    use crate::fake_device::FakeDevice;

    #[fuchsia::test]
    async fn test_take_when_dropped() {
        let holder = DeviceHolder::new(FakeDevice::new(1, 512));
        let fut = holder.take_when_dropped();
        std::mem::drop(holder);
        fut.await.ensure_unique();
    }
}
