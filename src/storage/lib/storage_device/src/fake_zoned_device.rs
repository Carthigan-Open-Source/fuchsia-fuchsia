// Copyright 2026 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

//! An in-memory hybrid conventional + host-managed sequential zoned [`Device`] for testing.
//!
//! # How Zoned UFS (ZUFS / SCSI ZBC-2) works
//!
//! Zoned UFS pairs a small random-access *conventional* logical unit (`[0, conventional_size)`)
//! with a large *sequential-write-required* (SWR) zoned logical unit split into uniform-stride
//! zones (`zone_stride`), each with `zone_capacity <= zone_stride` writable bytes (any trailing
//! `[zone_capacity, zone_stride)` gap is unwritable and unreadable). Each SWR zone maintains a
//! **write pointer** (`write_pointer`) where the next write must begin. Because SCSI ZBC-2 has no
//! hardware zone-append command, the host must strictly serialize writes per open zone at its
//! current `write_pointer`; out-of-order writes and in-place overwrites are rejected.
//!
//! ## Write pointers across resets and reboots
//! - **Clean reboot / reset:** The device persists each zone's `write_pointer` and condition in
//!   non-volatile metadata. On mount, the filesystem queries [`Device::report_zones`] to obtain
//!   the authoritative state of every zone. Zones that were `Open` with partial data typically
//!   reappear as `Closed` (`Empty` if `write_pointer == start`, `Full` if written to capacity).
//!   Under ZBC-2, a `Full` zone's `write_pointer` field may hold an invalid sentinel, so callers
//!   must check [`ZoneCondition::Full`] and treat the zone as written up to `start + capacity`.
//! - **Unclean power loss:** Flushed writes ([`Device::flush`] / `SYNCHRONIZE CACHE`) are durable
//!   and reflected in `write_pointer`. Unflushed writes (or an unflushed reset) may be lost or only
//!   partially persisted, leaving `write_pointer` at or *ahead* of the last committed filesystem
//!   state (an uncommitted crash tail). After a crash or write error, the filesystem re-queries
//!   `report_zones` and resumes appending from the hardware `write_pointer` rather than assuming
//!   its cached pointer or blindly rolling it back.
//! - **Zone reset:** [`Device::reset_zone`] (`RESET WRITE POINTER`) resets `write_pointer` back
//!   to `start`, discards all data in the zone, transitions it to `Empty`, and releases its slot.
//!
//! ## Picking zones and open/active zone limits
//! - **Host-managed selection:** The filesystem (not the driver or device) chooses which zones to
//!   use. The driver exposes static geometry and limits via [`Device::zoned_info`] and reports
//!   current per-zone conditions and write pointers on demand via [`Device::report_zones`] (there
//!   is no push notification or driver-side allocator).
//! - **Opening and closing zones:** ZUFS has no open-zone or close-zone commands (only report
//!   zones, reset write pointer, and finish zone). Zones open implicitly when written at
//!   `write_pointer` (whether `Empty` or hardware-reported `Closed`). Under ZUFS
//!   (JESD220H 13.4.23.3), both `Open` and `Closed` zones count together toward `max_open_zones`;
//!   `Empty` and `Full` zones consume no slot.
//!
//! ## Moving on to a new zone
//! - **When a zone fills:** Once a write reaches `start + zone_capacity`, the device automatically
//!   transitions the zone to `Full` and frees its open/active slot; the filesystem simply picks
//!   another `Empty` zone (or resumes a `Closed` one) and writes to it.
//! - **Switching before full:**
//!   - [`Device::finish_zone`] seals a partial zone as `Full` (advancing `write_pointer` to
//!     `start + zone_capacity` and stranding the unwritten tail), freeing its open/active slot.
//!   - [`Device::reset_zone`] reclaims a zone for reuse once all live data has been deleted or
//!     evacuated by GC and all active readers/flushes have drained.
//!
//! # What this fake enforces
//! - Random-access reads, writes, overwrites, and trim in `[0, conventional_size)`.
//! - Strict sequential writes at each zone's `write_pointer` (no overwrites, no out-of-order
//!   writes, no writes past `zone_capacity` into the gap region, no cross-zone writes).
//! - No reads into gap regions or past `write_pointer` (including after `reset_zone`); rejecting
//!   reads past `write_pointer` is stricter than ZUFS hardware and serves as a test guard.
//! - `finish_zone` zero-fills `[write_pointer, start + capacity)` in this fake (a fake-specific
//!   test behavior, not a [`Device::finish_zone`] guarantee).
//! - `max_open_zones` cap counting `Open` + `Closed` zones together (JESD220H 13.4.23.3). Failing
//!   `Empty -> Open` writes over the limit is stricter than ZUFS hardware and serves as a test
//!   guard; `Closed -> Open` is allowed because a `Closed` zone already holds a slot (tests may
//!   call [`FakeZonedDevice::simulate_close_zone`] to simulate hardware-reported `Closed` zones).
//! - `reset_zone` poisons zone contents with `0xde` and resets `write_pointer` to zone `start`.

use crate::buffer::{BufferFuture, BufferRef, MutableBufferRef};
use crate::buffer_allocator::{BufferAllocator, BufferSource};
use crate::{Device, DeviceHolder, ZoneCondition, ZoneDescriptor, ZonedDeviceInfo};
use anyhow::{Error, anyhow, bail, ensure};
use async_trait::async_trait;
use block_protocol::{ReadOptions, WriteOptions};
use fuchsia_sync::Mutex;
use std::ops::Range;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use storage_units::BlockSize;

/// Snapshot of I/O bytes and request counts separated by conventional (`[0, conventional_size)`)
/// and sequential zoned (`[conventional_size, total_size)`) regions.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub struct ZonedIoStats {
    /// Number of non-empty reads targeting the conventional region.
    pub conv_reads: u64,
    /// Total bytes read from the conventional region.
    pub conv_bytes_read: u64,
    /// Number of non-empty writes targeting the conventional region.
    pub conv_writes: u64,
    /// Total bytes written to the conventional region.
    pub conv_bytes_written: u64,
    /// Number of non-empty reads targeting sequential zoned regions.
    pub zoned_reads: u64,
    /// Total bytes read from sequential zoned regions.
    pub zoned_bytes_read: u64,
    /// Number of non-empty writes targeting sequential zoned regions.
    pub zoned_writes: u64,
    /// Total bytes written to sequential zoned regions.
    pub zoned_bytes_written: u64,
}

/// Shared lock-free I/O counters for a [`FakeZonedDevice`].
#[derive(Debug, Default)]
pub struct ZonedIoCounters {
    conv_reads: AtomicU64,
    conv_bytes_read: AtomicU64,
    conv_writes: AtomicU64,
    conv_bytes_written: AtomicU64,
    zoned_reads: AtomicU64,
    zoned_bytes_read: AtomicU64,
    zoned_writes: AtomicU64,
    zoned_bytes_written: AtomicU64,
}

impl ZonedIoCounters {
    /// Returns a point-in-time snapshot of all counters (not atomic across fields under
    /// concurrent I/O).
    pub fn snapshot(&self) -> ZonedIoStats {
        ZonedIoStats {
            conv_reads: self.conv_reads.load(Ordering::Relaxed),
            conv_bytes_read: self.conv_bytes_read.load(Ordering::Relaxed),
            conv_writes: self.conv_writes.load(Ordering::Relaxed),
            conv_bytes_written: self.conv_bytes_written.load(Ordering::Relaxed),
            zoned_reads: self.zoned_reads.load(Ordering::Relaxed),
            zoned_bytes_read: self.zoned_bytes_read.load(Ordering::Relaxed),
            zoned_writes: self.zoned_writes.load(Ordering::Relaxed),
            zoned_bytes_written: self.zoned_bytes_written.load(Ordering::Relaxed),
        }
    }

    /// Resets all counters to zero.
    pub fn reset(&self) {
        self.conv_reads.store(0, Ordering::Relaxed);
        self.conv_bytes_read.store(0, Ordering::Relaxed);
        self.conv_writes.store(0, Ordering::Relaxed);
        self.conv_bytes_written.store(0, Ordering::Relaxed);
        self.zoned_reads.store(0, Ordering::Relaxed);
        self.zoned_bytes_read.store(0, Ordering::Relaxed);
        self.zoned_writes.store(0, Ordering::Relaxed);
        self.zoned_bytes_written.store(0, Ordering::Relaxed);
    }

    fn record_read(&self, conventional: bool, len: u64) {
        if conventional {
            self.conv_reads.fetch_add(1, Ordering::Relaxed);
            self.conv_bytes_read.fetch_add(len, Ordering::Relaxed);
        } else {
            self.zoned_reads.fetch_add(1, Ordering::Relaxed);
            self.zoned_bytes_read.fetch_add(len, Ordering::Relaxed);
        }
    }

    fn record_write(&self, conventional: bool, len: u64) {
        if conventional {
            self.conv_writes.fetch_add(1, Ordering::Relaxed);
            self.conv_bytes_written.fetch_add(len, Ordering::Relaxed);
        } else {
            self.zoned_writes.fetch_add(1, Ordering::Relaxed);
            self.zoned_bytes_written.fetch_add(len, Ordering::Relaxed);
        }
    }
}

const TRANSFER_HEAP_SIZE: usize = 16 * 1024 * 1024;
const RESET_POISON_BYTE: u8 = 0xde;
const TRIM_POISON_BYTE: u8 = 0xab;

#[derive(Clone)]
struct Inner {
    data: Vec<u8>,
    zones: Vec<ZoneDescriptor>,
    reset_counts: Vec<u64>,
}

impl Inner {
    /// Counts `Open` + `Closed` zones together; under ZUFS (JESD220H 13.4.23.3), both count
    /// toward the open-zone resource limit (`Empty` and `Full` zones do not).
    fn active_zone_count(&self) -> u32 {
        self.zones
            .iter()
            .filter(|z| matches!(z.condition, ZoneCondition::Open | ZoneCondition::Closed))
            .count() as u32
    }

    fn ensure_open(&mut self, zone_index: usize, max_open_zones: u32) -> Result<(), Error> {
        match self.zones[zone_index].condition {
            ZoneCondition::Open => Ok(()),
            ZoneCondition::Closed => {
                // Already holds an `Open | Closed` slot under ZUFS; reopening consumes no new slot.
                self.zones[zone_index].condition = ZoneCondition::Open;
                Ok(())
            }
            ZoneCondition::Empty => {
                // `max_open_zones == 0` means unlimited. Counting `Open | Closed` together matches
                // ZUFS (JESD220H 13.4.23.3); failing writes over the limit is stricter than ZUFS
                // hardware and serves as a test guard.
                if max_open_zones > 0 {
                    let active = self.active_zone_count();
                    ensure!(
                        active < max_open_zones,
                        "max_open_zones ({max_open_zones}) exceeded opening zone {zone_index}"
                    );
                }
                self.zones[zone_index].condition = ZoneCondition::Open;
                Ok(())
            }
            ZoneCondition::Full => bail!("cannot open full zone {zone_index}"),
        }
    }
}

/// An in-memory hybrid conventional + sequential zoned block device.
pub struct FakeZonedDevice {
    allocator: Arc<BufferAllocator>,
    info: ZonedDeviceInfo,
    inner: Mutex<Inner>,
    io: Arc<ZonedIoCounters>,
    closed: AtomicBool,
    read_only: AtomicBool,
    poisoned: AtomicBool,
    supports_barriers: bool,
}

impl FakeZonedDevice {
    /// Creates a new in-memory zoned device with the given `block_size` and geometry `info`.
    ///
    /// # Panics
    ///
    /// Panics if `block_size` is not a non-zero power of two, exceeds the internal transfer heap
    /// size, if `info` fields are misaligned or invalid (`zone_capacity == 0`,
    /// `zone_capacity > zone_stride`, or `zone_count == 0`), or if `info.total_size()` does not
    /// fit in `usize`.
    pub fn new(block_size: u32, info: ZonedDeviceInfo) -> Self {
        let block_size =
            BlockSize::new(block_size as u64).expect("block_size must be a non-zero power of two");
        assert!(block_size.get() as usize <= TRANSFER_HEAP_SIZE);
        assert!(block_size.is_aligned(info.conventional_size));
        assert!(block_size.is_aligned(info.zone_stride));
        assert!(block_size.is_aligned(info.zone_capacity));
        assert!(info.zone_capacity > 0 && info.zone_capacity <= info.zone_stride);
        assert!(info.zone_count > 0);

        let total_size = usize::try_from(info.total_size()).expect("total_size must fit in usize");
        let zones = (0..info.zone_count)
            .map(|index| ZoneDescriptor {
                write_pointer: info.zone_start(index),
                condition: ZoneCondition::Empty,
            })
            .collect();
        let allocator =
            Arc::new(BufferAllocator::new(block_size, BufferSource::new(TRANSFER_HEAP_SIZE)));
        Self {
            allocator,
            info,
            inner: Mutex::new(Inner {
                data: vec![0u8; total_size],
                zones,
                reset_counts: vec![0u64; info.zone_count as usize],
            }),
            io: Arc::new(ZonedIoCounters::default()),
            closed: AtomicBool::new(false),
            read_only: AtomicBool::new(false),
            poisoned: AtomicBool::new(false),
            supports_barriers: false,
        }
    }

    /// Configures whether [`Device::supports_barriers`] reports `true` (defaults to `false`;
    /// writes are synchronous and ignore `WriteOptions`).
    pub fn set_supports_barriers(&mut self, supported: bool) {
        self.supports_barriers = supported;
    }

    /// Returns the number of times [`Device::reset_zone`] has succeeded on `zone_index`.
    ///
    /// # Panics
    ///
    /// Panics if `zone_index >= info.zone_count`.
    pub fn reset_count(&self, zone_index: u32) -> u64 {
        self.inner.lock().reset_counts[zone_index as usize]
    }

    /// Returns a handle to this device's I/O counters. The returned handle tracks this instance
    /// only; devices created by [`Device::snapshot`] start with fresh zeroed counters.
    pub fn io_counters(&self) -> Arc<ZonedIoCounters> {
        self.io.clone()
    }

    /// Simulates hardware transitioning an `Open` zone to `Closed`, e.g. across reboot or power
    /// loss.
    ///
    /// # Panics
    ///
    /// Panics if `zone_index >= info.zone_count`.
    pub fn simulate_close_zone(&self, zone_index: u32) {
        let mut inner = self.inner.lock();
        let zone = &mut inner.zones[zone_index as usize];
        if zone.condition == ZoneCondition::Open {
            zone.condition = ZoneCondition::Closed;
        }
    }

    fn check_open(&self) -> Result<(), Error> {
        ensure!(!self.closed.load(Ordering::Acquire), "device is closed");
        Ok(())
    }

    fn check_writable(&self) -> Result<(), Error> {
        self.check_open()?;
        ensure!(!self.read_only.load(Ordering::Acquire), "device is read-only");
        Ok(())
    }

    fn validate_io_range(
        &self,
        op: &str,
        offset: u64,
        buf_range: Range<usize>,
    ) -> Result<Range<u64>, Error> {
        let block_size = self.allocator.block_size();
        ensure!(block_size.is_aligned(offset), "unaligned {op} offset {offset:#x}");
        let buf_start = buf_range.start as u64;
        ensure!(block_size.is_aligned(buf_start), "unaligned {op} buffer offset {buf_start:#x}");
        let len = buf_range.len() as u64;
        ensure!(block_size.is_aligned(len), "unaligned {op} len {len:#x}");
        let end = offset.checked_add(len).ok_or_else(|| anyhow!("{op} offset overflow"))?;
        let total_size = self.info.total_size();
        ensure!(
            end <= total_size,
            "{op} out of bounds: {offset:#x}..{end:#x} (len {total_size:#x})"
        );
        Ok(offset..end)
    }
}

#[async_trait]
impl Device for FakeZonedDevice {
    fn allocate_buffer(&self, size: usize) -> BufferFuture<'_> {
        assert!(!self.closed.load(Ordering::Acquire));
        self.allocator.allocate_buffer(size)
    }

    fn block_size(&self) -> u32 {
        self.allocator.block_size().get() as u32
    }

    fn block_count(&self) -> u64 {
        self.info.total_size() / self.allocator.block_size()
    }

    async fn read_with_opts(
        &self,
        offset: u64,
        mut buffer: MutableBufferRef<'_>,
        _read_opts: ReadOptions,
    ) -> Result<(), Error> {
        self.check_open()?;
        let range = self.validate_io_range("read", offset, buffer.range())?;
        let end = range.end;
        let len = end - offset;
        // Zero-length reads are no-ops once offset/bounds validation passes (do not lock or bump
        // counters).
        if len == 0 {
            return Ok(());
        }

        let inner = self.inner.lock();
        let conventional = self.info.is_conventional(offset);
        if conventional {
            let conv_size = self.info.conventional_size;
            ensure!(
                end <= conv_size,
                "read {offset:#x}..{end:#x} straddles conventional boundary {conv_size:#x}"
            );
        } else {
            let zone_idx = self
                .info
                .zone_index(offset)
                .ok_or_else(|| anyhow!("read offset {offset:#x} beyond zones"))?;
            let zone = &inner.zones[zone_idx as usize];
            let start = self.info.zone_start(zone_idx);
            let cap_end = self.info.zone_writable_end(zone_idx);
            ensure!(
                end <= start + self.info.zone_stride,
                "read {offset:#x}..{end:#x} straddles zone {zone_idx} boundary"
            );
            ensure!(
                end <= cap_end,
                "read {offset:#x}..{end:#x} extends into gap of zone {zone_idx} \
                 (cap end {cap_end:#x})"
            );
            // Under ZBC-2, a `Full` zone's reported `write_pointer` may be an invalid sentinel, so
            // clamp readable bounds to `start + capacity`.
            let wp =
                if zone.condition == ZoneCondition::Full { cap_end } else { zone.write_pointer };
            let cond = zone.condition;
            ensure!(
                end <= wp,
                "read {offset:#x}..{end:#x} past write pointer {wp:#x} of zone {zone_idx} \
                 ({cond:?})"
            );
        }
        self.io.record_read(conventional, len);
        buffer.copy_from_slice(&inner.data[offset as usize..end as usize]);
        Ok(())
    }

    async fn write_with_opts(
        &self,
        offset: u64,
        buffer: BufferRef<'_>,
        _write_opts: WriteOptions,
    ) -> Result<(), Error> {
        self.check_writable()?;
        let range = self.validate_io_range("write", offset, buffer.range())?;
        let end = range.end;
        let len = end - offset;
        // Zero-length writes are no-ops once offset/bounds validation passes (do not open zones,
        // lock, or bump counters).
        if len == 0 {
            return Ok(());
        }

        let mut inner = self.inner.lock();
        let conventional = self.info.is_conventional(offset);
        if conventional {
            let conv_size = self.info.conventional_size;
            ensure!(
                end <= conv_size,
                "write {offset:#x}..{end:#x} straddles conventional boundary {conv_size:#x}"
            );
            buffer.copy_to_slice(&mut inner.data[offset as usize..end as usize]);
            self.io.record_write(true, len);
            return Ok(());
        }

        let zone_idx = self
            .info
            .zone_index(offset)
            .ok_or_else(|| anyhow!("write offset {offset:#x} beyond zones"))?
            as usize;
        let zone = inner.zones[zone_idx];
        let zone_idx_u32 = zone_idx as u32;
        let start = self.info.zone_start(zone_idx_u32);
        let cap_end = self.info.zone_writable_end(zone_idx_u32);
        let wp = zone.write_pointer;
        ensure!(zone.condition != ZoneCondition::Full, "cannot write to full zone {zone_idx}");
        ensure!(
            end <= start + self.info.zone_stride,
            "write {offset:#x}..{end:#x} straddles zone {zone_idx} boundary"
        );
        ensure!(
            end <= cap_end,
            "write {offset:#x}..{end:#x} exceeds zone {zone_idx} capacity (cap end {cap_end:#x})"
        );
        ensure!(
            offset == wp,
            "non-sequential write to zone {zone_idx}: offset {offset:#x} != wp {wp:#x}"
        );
        inner.ensure_open(zone_idx, self.info.max_open_zones)?;
        buffer.copy_to_slice(&mut inner.data[offset as usize..end as usize]);
        let zone = &mut inner.zones[zone_idx];
        zone.write_pointer = end;
        if zone.write_pointer == cap_end {
            zone.condition = ZoneCondition::Full;
        }
        self.io.record_write(false, len);
        Ok(())
    }

    async fn trim(&self, range: Range<u64>) -> Result<(), Error> {
        self.check_writable()?;
        ensure!(range.start <= range.end, "invalid trim range {range:?}");
        ensure!(self.allocator.block_size().is_aligned(&range), "unaligned trim {range:?}");
        ensure!(
            range.end <= self.info.conventional_size,
            "cannot trim sequential zone range {range:?}; use reset_zone"
        );
        if range.start == range.end {
            return Ok(());
        }
        let mut inner = self.inner.lock();
        inner.data[range.start as usize..range.end as usize].fill(TRIM_POISON_BYTE);
        Ok(())
    }

    async fn close(&self) -> Result<(), Error> {
        self.closed.store(true, Ordering::Release);
        Ok(())
    }

    async fn flush(&self) -> Result<(), Error> {
        self.check_writable()
    }

    fn reopen(&self, read_only: bool) {
        // Store `read_only` before clearing `closed` with Release ordering so readers observing
        // `!closed` via Acquire also see the updated `read_only` flag.
        self.read_only.store(read_only, Ordering::Release);
        self.closed.store(false, Ordering::Release);
    }

    fn is_read_only(&self) -> bool {
        self.read_only.load(Ordering::Acquire)
    }

    fn supports_trim(&self) -> bool {
        self.info.conventional_size > 0
    }

    fn supports_barriers(&self) -> bool {
        self.supports_barriers
    }

    fn snapshot(&self) -> Result<DeviceHolder, Error> {
        Ok(DeviceHolder::new(Self {
            allocator: Arc::clone(&self.allocator),
            info: self.info,
            inner: Mutex::new(self.inner.lock().clone()),
            io: Arc::new(ZonedIoCounters::default()),
            closed: AtomicBool::new(false),
            read_only: AtomicBool::new(false),
            poisoned: AtomicBool::new(false),
            supports_barriers: self.supports_barriers,
        }))
    }

    fn poison(&self) -> Result<(), Error> {
        self.poisoned.store(true, Ordering::Release);
        Ok(())
    }

    fn zoned_info(&self) -> Option<ZonedDeviceInfo> {
        Some(self.info)
    }

    async fn report_zones(&self) -> Result<Vec<ZoneDescriptor>, Error> {
        self.check_open()?;
        Ok(self.inner.lock().zones.clone())
    }

    async fn finish_zone(&self, zone_index: u32) -> Result<(), Error> {
        self.check_writable()?;
        ensure!(zone_index < self.info.zone_count, "invalid zone index {zone_index}");
        let mut inner = self.inner.lock();
        let Inner { data, zones, .. } = &mut *inner;
        let zone = &mut zones[zone_index as usize];
        if zone.condition == ZoneCondition::Full {
            return Ok(());
        }
        let end = self.info.zone_writable_end(zone_index);
        // Zero-fill the unwritten tail so reads after finish observe deterministic zeros rather
        // than stale reset-poison bytes.
        if zone.write_pointer < end {
            data[zone.write_pointer as usize..end as usize].fill(0);
        }
        zone.write_pointer = end;
        zone.condition = ZoneCondition::Full;
        Ok(())
    }

    async fn reset_zone(&self, zone_index: u32) -> Result<(), Error> {
        self.check_writable()?;
        ensure!(zone_index < self.info.zone_count, "invalid zone index {zone_index}");
        let mut inner = self.inner.lock();
        let Inner { data, zones, reset_counts, .. } = &mut *inner;
        let zone = &mut zones[zone_index as usize];
        let start = self.info.zone_start(zone_index);
        let end = self.info.zone_writable_end(zone_index);
        data[start as usize..end as usize].fill(RESET_POISON_BYTE);
        zone.write_pointer = start;
        zone.condition = ZoneCondition::Empty;
        reset_counts[zone_index as usize] += 1;
        Ok(())
    }
}

impl Drop for FakeZonedDevice {
    fn drop(&mut self) {
        if self.poisoned.load(Ordering::Acquire) {
            panic!("This device was poisoned to crash whomever is holding a reference here.");
        }
    }
}

#[cfg(test)]
mod tests {
    use super::{Device, FakeZonedDevice, TRIM_POISON_BYTE, ZoneCondition, ZonedDeviceInfo};
    use crate::fake_device::FakeDevice;

    const TEST_BLOCK_SIZE: u64 = 4096;

    fn test_info() -> ZonedDeviceInfo {
        ZonedDeviceInfo {
            conventional_size: 2 * TEST_BLOCK_SIZE,
            zone_stride: 3 * TEST_BLOCK_SIZE,
            zone_capacity: 2 * TEST_BLOCK_SIZE,
            zone_count: 3,
            max_open_zones: 2,
        }
    }

    async fn read_bytes(dev: &impl Device, offset: u64, len: usize) -> Vec<u8> {
        let mut buf = dev.allocate_buffer(len).await;
        dev.read(offset, buf.as_mut()).await.expect("read_bytes");
        buf.to_vec()
    }

    #[fuchsia::test]
    fn test_zoned_device_info_helpers() {
        let info = test_info();
        assert_eq!(info.total_size(), 8192 + 3 * 3 * TEST_BLOCK_SIZE);
        assert_eq!(info.total_writable_bytes(), 8192 + 3 * 2 * TEST_BLOCK_SIZE);
        assert!(info.is_conventional(0));
        assert!(info.is_conventional(8191));
        assert!(!info.is_conventional(8192));

        assert_eq!(info.zone_start(0), 8192);
        assert_eq!(info.zone_writable_end(0), 8192 + 8192);
        assert_eq!(info.zone_start(2), 8192 + 2 * 12288);
        assert_eq!(info.zone_writable_end(2), 8192 + 2 * 12288 + 8192);

        assert_eq!(info.zone_index(0), None);
        assert_eq!(info.zone_index(8191), None);
        assert_eq!(info.zone_index(8192), Some(0));
        // Gap offset within zone 0 still maps to zone 0.
        assert_eq!(info.zone_index(8192 + 2 * TEST_BLOCK_SIZE), Some(0));
        assert_eq!(info.zone_index(8192 + 3 * TEST_BLOCK_SIZE), Some(1));
        assert_eq!(info.zone_index(info.total_size() - 1), Some(2));
        assert_eq!(info.zone_index(info.total_size()), None);
        assert_eq!(info.zone_index(u64::MAX), None);

        // Zero zone_stride returns None instead of panicking with division by zero.
        let zero_stride = ZonedDeviceInfo { zone_stride: 0, ..info };
        assert_eq!(zero_stride.zone_index(8192), None);
    }

    #[test]
    #[should_panic(expected = "total_size overflow")]
    fn test_zoned_device_info_total_size_overflow_panics() {
        let info = ZonedDeviceInfo {
            conventional_size: u64::MAX,
            zone_stride: TEST_BLOCK_SIZE,
            zone_capacity: TEST_BLOCK_SIZE,
            zone_count: 1,
            max_open_zones: 1,
        };
        let _ = info.total_size();
    }

    #[test]
    #[should_panic(expected = "out of range")]
    fn test_zoned_device_info_zone_start_oob_panics() {
        let info = ZonedDeviceInfo {
            conventional_size: TEST_BLOCK_SIZE,
            zone_stride: TEST_BLOCK_SIZE,
            zone_capacity: TEST_BLOCK_SIZE,
            zone_count: 2,
            max_open_zones: 1,
        };
        let _ = info.zone_start(2);
    }

    #[fuchsia::test]
    async fn test_fake_zoned_device_constraints() {
        let info = test_info();
        let dev = FakeZonedDevice::new(TEST_BLOCK_SIZE as u32, info);
        let counters = dev.io_counters();
        let mut blk = dev.allocate_buffer(TEST_BLOCK_SIZE as usize).await;
        blk.fill(0x55);

        // Conventional allows random overwrite and trim.
        dev.write(TEST_BLOCK_SIZE, blk.as_ref()).await.expect("conv write");
        dev.write(TEST_BLOCK_SIZE, blk.as_ref()).await.expect("conv overwrite");
        dev.trim(0..TEST_BLOCK_SIZE).await.expect("conv trim");

        let z0 = info.zone_start(0);
        let z1 = info.zone_start(1);
        let z2 = info.zone_start(2);

        // Reject out-of-order write, read past wp, and trim in sequential zone.
        assert!(dev.write(z0 + TEST_BLOCK_SIZE, blk.as_ref()).await.is_err());
        let mut rbuf = dev.allocate_buffer(TEST_BLOCK_SIZE as usize).await;
        assert!(dev.read(z0, rbuf.as_mut()).await.is_err());
        assert!(dev.trim(z0..z0 + TEST_BLOCK_SIZE).await.is_err());

        // Sequential write to z0 and z1 consumes both open-zone slots.
        dev.write(z0, blk.as_ref()).await.expect("z0 blk0");
        dev.write(z1, blk.as_ref()).await.expect("z1 blk0");
        assert!(dev.write(z0, blk.as_ref()).await.is_err(), "overwrite must fail");
        assert!(dev.write(z2, blk.as_ref()).await.is_err(), "max_open_zones must fail");

        // Filling z0 transitions it to Full and frees an open-zone slot; writing gap fails.
        dev.write(z0 + TEST_BLOCK_SIZE, blk.as_ref()).await.expect("z0 blk1");
        assert!(dev.write(z0 + 2 * TEST_BLOCK_SIZE, blk.as_ref()).await.is_err(), "gap write");
        assert!(
            dev.read(z0 + 2 * TEST_BLOCK_SIZE, rbuf.as_mut()).await.is_err(),
            "gap read must fail"
        );
        assert_eq!(dev.report_zones().await.unwrap()[0].condition, ZoneCondition::Full);

        // Now z2 can open and be written.
        dev.write(z2, blk.as_ref()).await.expect("z2 blk0");

        // Resetting z0 returns it to Empty and rejects stale reads.
        dev.reset_zone(0).await.expect("reset z0");
        assert_eq!(dev.reset_count(0), 1);
        let z0_desc = dev.report_zones().await.unwrap()[0];
        assert_eq!(z0_desc.condition, ZoneCondition::Empty);
        assert_eq!(z0_desc.write_pointer, z0);
        assert!(dev.read(z0, rbuf.as_mut()).await.is_err());
        // Under ZUFS, `Closed` zones still count toward `max_open_zones`, so closing z1 does not
        // free a slot for opening empty z0; finishing z1 to `Full` frees the slot.
        dev.simulate_close_zone(1);
        assert!(
            dev.write(z0, blk.as_ref()).await.is_err(),
            "Empty -> Open must fail while Closed + Open == max_open_zones"
        );
        dev.finish_zone(1).await.expect("finish z1 to free slot");
        dev.write(z0, blk.as_ref()).await.expect("rewrite z0 after finish_zone freed slot");

        let stats = counters.snapshot();
        assert_eq!(stats.conv_bytes_written, 2 * TEST_BLOCK_SIZE);
        assert_eq!(stats.zoned_bytes_written, 5 * TEST_BLOCK_SIZE);
    }

    #[fuchsia::test]
    async fn test_zone_lifecycle_finish_reset_and_unlimited_mor() {
        let info = ZonedDeviceInfo {
            conventional_size: TEST_BLOCK_SIZE,
            max_open_zones: 1,
            ..test_info()
        };
        let dev = FakeZonedDevice::new(TEST_BLOCK_SIZE as u32, info);
        let z0 = info.zone_start(0);
        let z1 = info.zone_start(1);
        let z2 = info.zone_start(2);

        let mut blk = dev.allocate_buffer(TEST_BLOCK_SIZE as usize).await;
        blk.fill(0x77);
        let mut rbuf = dev.allocate_buffer(TEST_BLOCK_SIZE as usize).await;

        // Invalid zone indices fail across zone management commands.
        assert!(dev.finish_zone(3).await.is_err());
        assert!(dev.reset_zone(3).await.is_err());

        // Implicit open on write consumes the open-zone slot; second empty zone fails MOR=1.
        dev.write(z0, blk.as_ref()).await.expect("write z0 blk0");
        assert_eq!(dev.report_zones().await.unwrap()[0].condition, ZoneCondition::Open);
        assert!(dev.write(z1, blk.as_ref()).await.is_err(), "MOR=1 must reject opening z1");

        // Simulating hardware close transitions partially written zone to Closed without freeing
        // the `Open | Closed` slot; calling it again on an already-Closed zone is a no-op.
        dev.simulate_close_zone(0);
        assert_eq!(dev.report_zones().await.unwrap()[0].condition, ZoneCondition::Closed);
        dev.simulate_close_zone(0);
        assert_eq!(dev.report_zones().await.unwrap()[0].condition, ZoneCondition::Closed);
        assert!(
            dev.write(z1, blk.as_ref()).await.is_err(),
            "Empty -> Open must still fail while Closed z0 holds the MOR=1 slot"
        );

        // Re-opening Closed z0 succeeds at the cap because it already holds a slot.
        dev.write(z0 + TEST_BLOCK_SIZE, blk.as_ref())
            .await
            .expect("Closed -> Open write to z0 succeeds at cap");
        assert_eq!(dev.report_zones().await.unwrap()[0].condition, ZoneCondition::Full);

        // Resetting a zone returns it to Empty and poisons data.
        dev.reset_zone(0).await.expect("reset z0");
        assert_eq!(dev.report_zones().await.unwrap()[0].condition, ZoneCondition::Empty);
        // After poison (0xde), writing 1 block then finishing must zero-fill the unwritten tail.
        dev.write(z0, blk.as_ref()).await.expect("write z0 blk0 after reset");
        dev.finish_zone(0).await.expect("finish z0");
        let desc0 = dev.report_zones().await.unwrap()[0];
        assert_eq!(desc0.condition, ZoneCondition::Full);
        assert_eq!(desc0.write_pointer, z0 + info.zone_capacity);

        // Written prefix holds 0x77, finished tail holds 0x00, gap still fails.
        let raw = read_bytes(&dev, z0, TEST_BLOCK_SIZE as usize).await;
        assert!(raw.iter().all(|&b| b == 0x77));
        let raw = read_bytes(&dev, z0 + TEST_BLOCK_SIZE, TEST_BLOCK_SIZE as usize).await;
        assert!(raw.iter().all(|&b| b == 0x00));
        assert!(dev.read(z0 + 2 * TEST_BLOCK_SIZE, rbuf.as_mut()).await.is_err(), "gap read");

        // Full zone rejects writes; finish_zone is an idempotent no-op.
        assert!(dev.write(z0, blk.as_ref()).await.is_err(), "cannot write Full zone");
        assert!(
            dev.write(z0 + info.zone_capacity, blk.as_ref()).await.is_err(),
            "cannot write at Full zone cap end"
        );
        dev.finish_zone(0).await.expect("finish full zone no-op");
        assert_eq!(dev.report_zones().await.unwrap()[0].condition, ZoneCondition::Full);

        // Single multi-block write filling entire zone capacity transitions directly to Full.
        let mut two_blks = dev.allocate_buffer(2 * TEST_BLOCK_SIZE as usize).await;
        two_blks.fill(0x99);
        dev.write(z1, two_blks.as_ref()).await.expect("fill z1 in one write");
        assert_eq!(dev.report_zones().await.unwrap()[1].condition, ZoneCondition::Full);
        // MOR slot is immediately free after z1 became Full, so z2 accepts writes.
        dev.write(z2, blk.as_ref()).await.expect("write z2 after z1 full");
        assert_eq!(dev.report_zones().await.unwrap()[2].write_pointer, z2 + TEST_BLOCK_SIZE);

        // Unlimited MOR (`max_open_zones == 0`) permits opening all zones simultaneously.
        let unlimited_info = ZonedDeviceInfo { max_open_zones: 0, ..info };
        let unlimited = FakeZonedDevice::new(TEST_BLOCK_SIZE as u32, unlimited_info);
        for z in 0..3 {
            unlimited.write(unlimited_info.zone_start(z), blk.as_ref()).await.expect("unlimited");
        }
        assert!(
            unlimited
                .report_zones()
                .await
                .unwrap()
                .iter()
                .all(|d| d.condition == ZoneCondition::Open)
        );
    }

    #[fuchsia::test]
    async fn test_boundary_alignment_trim_zero_len_and_pure_zoned() {
        let info = ZonedDeviceInfo { zone_count: 2, ..test_info() };
        let dev = FakeZonedDevice::new(TEST_BLOCK_SIZE as u32, info);
        let counters = dev.io_counters();

        let mut two_blks = dev.allocate_buffer(2 * TEST_BLOCK_SIZE as usize).await;
        two_blks.fill(0xaa);
        let mut one_blk = dev.allocate_buffer(TEST_BLOCK_SIZE as usize).await;
        one_blk.fill(0xbb);
        let mut rbuf2 = dev.allocate_buffer(2 * TEST_BLOCK_SIZE as usize).await;
        let mut rbuf1 = dev.allocate_buffer(TEST_BLOCK_SIZE as usize).await;

        // Unaligned offsets, lengths, and buffer starts fail.
        assert!(dev.write(512, one_blk.as_ref()).await.is_err());
        assert!(dev.read(512, rbuf1.as_mut()).await.is_err());
        assert!(dev.write(0, one_blk.subslice(0..512)).await.is_err());
        assert!(dev.read(0, rbuf1.subslice_mut(0..512)).await.is_err());
        assert!(dev.write(0, two_blks.subslice(512..4608)).await.is_err());
        assert!(dev.read(0, rbuf2.subslice_mut(512..4608)).await.is_err());

        // Straddling conventional/zoned boundary fails for both write and read.
        assert!(dev.write(TEST_BLOCK_SIZE, two_blks.as_ref()).await.is_err());
        assert!(dev.read(TEST_BLOCK_SIZE, rbuf2.as_mut()).await.is_err());

        // Straddling zone boundary or extending into gap fails.
        let z0 = info.zone_start(0);
        dev.write(z0, one_blk.as_ref()).await.expect("z0 blk0");
        assert!(dev.write(z0 + TEST_BLOCK_SIZE, two_blks.as_ref()).await.is_err(), "write gap");
        dev.write(z0 + TEST_BLOCK_SIZE, one_blk.as_ref()).await.expect("z0 blk1");
        assert!(
            dev.read(z0 + TEST_BLOCK_SIZE, rbuf2.as_mut()).await.is_err(),
            "read into gap/next zone"
        );

        // Out-of-bounds offset fails, including zero-length reads/writes and u64::MAX overflow.
        let total = info.total_size();
        assert!(dev.read(total, rbuf1.as_mut()).await.is_err());
        assert!(dev.write(total, one_blk.as_ref()).await.is_err());
        assert!(dev.read(total + TEST_BLOCK_SIZE, rbuf1.subslice_mut(0..0)).await.is_err());
        assert!(dev.write(total + TEST_BLOCK_SIZE, one_blk.subslice(0..0)).await.is_err());
        assert!(dev.read(u64::MAX - 4095, rbuf1.as_mut()).await.is_err());
        assert!(dev.write(u64::MAX - 4095, one_blk.as_ref()).await.is_err());

        // In-bounds zero-length read/write is a no-op and does not bump counters or open zones.
        let before = counters.snapshot();
        dev.read(0, rbuf1.subslice_mut(0..0)).await.expect("zero-len read conv");
        dev.write(0, one_blk.subslice(0..0)).await.expect("zero-len write conv");
        dev.read(total, rbuf1.subslice_mut(0..0)).await.expect("zero-len read at total");
        dev.write(info.zone_start(1), one_blk.subslice(0..0))
            .await
            .expect("zero-len write on empty zone");
        assert_eq!(dev.report_zones().await.unwrap()[1].condition, ZoneCondition::Empty);
        assert_eq!(counters.snapshot(), before);

        // Trim edge cases: inverted range, unaligned, crossing conventional_size, empty range.
        assert!(
            dev.trim(std::ops::Range { start: 8192, end: 4096 }).await.is_err(),
            "inverted trim range must fail, not panic"
        );
        assert!(
            dev.trim(std::ops::Range { start: 12288, end: 0 }).await.is_err(),
            "inverted trim starting in zoned must fail"
        );
        assert!(dev.trim(512..TEST_BLOCK_SIZE).await.is_err(), "unaligned trim");
        assert!(dev.trim(TEST_BLOCK_SIZE..12288).await.is_err(), "trim straddling conv boundary");
        dev.trim(TEST_BLOCK_SIZE..TEST_BLOCK_SIZE).await.expect("empty trim is no-op");
        dev.trim(0..TEST_BLOCK_SIZE).await.expect("conv trim");
        let raw = read_bytes(&dev, 0, TEST_BLOCK_SIZE as usize).await;
        assert!(raw.iter().all(|&b| b == TRIM_POISON_BYTE));

        // Counter reset zeroes all counters.
        counters.reset();
        let cleared = counters.snapshot();
        assert_eq!(cleared, Default::default());

        // Pure zoned device (`conventional_size == 0`) works cleanly and reports !supports_trim().
        assert!(dev.supports_trim());
        let pure_info = ZonedDeviceInfo { conventional_size: 0, ..info };
        let pure = FakeZonedDevice::new(TEST_BLOCK_SIZE as u32, pure_info);
        assert!(!pure.supports_trim());
        assert_eq!(pure.size(), pure_info.total_size());
        assert!(pure.trim(0..TEST_BLOCK_SIZE).await.is_err());
        let mut pblk = pure.allocate_buffer(TEST_BLOCK_SIZE as usize).await;
        pblk.fill(0x33);
        pure.write(0, pblk.as_ref()).await.expect("pure zoned write at 0");
        let raw = read_bytes(&pure, 0, TEST_BLOCK_SIZE as usize).await;
        assert!(raw.iter().all(|&b| b == 0x33));
    }

    #[fuchsia::test]
    async fn test_closed_read_only_reopen_snapshot_barriers_and_default_trait() {
        let info = ZonedDeviceInfo {
            conventional_size: TEST_BLOCK_SIZE,
            zone_stride: 2 * TEST_BLOCK_SIZE,
            zone_capacity: 2 * TEST_BLOCK_SIZE,
            zone_count: 2,
            max_open_zones: 2,
        };
        let mut dev = FakeZonedDevice::new(TEST_BLOCK_SIZE as u32, info);
        assert!(!dev.supports_barriers());
        dev.set_supports_barriers(true);
        assert!(dev.supports_barriers());
        assert_eq!(dev.zoned_info(), Some(info));
        assert!(dev.supports_trim());
        assert!(!dev.is_read_only());

        let z0 = info.zone_start(0);
        let mut blk = dev.allocate_buffer(TEST_BLOCK_SIZE as usize).await;
        blk.fill(0x42);
        dev.write(z0, blk.as_ref()).await.expect("write z0");
        dev.flush().await.expect("flush");

        // Snapshot isolates state and preserves supports_barriers.
        let snap = dev.snapshot().expect("snapshot");
        assert!(snap.supports_barriers());
        assert_eq!(snap.zoned_info(), Some(info));
        let mut sblk = snap.allocate_buffer(TEST_BLOCK_SIZE as usize).await;
        sblk.fill(0x99);
        snap.write(z0 + TEST_BLOCK_SIZE, sblk.as_ref()).await.expect("write on snap");
        assert_eq!(snap.report_zones().await.unwrap()[0].condition, ZoneCondition::Full);
        assert_eq!(dev.report_zones().await.unwrap()[0].condition, ZoneCondition::Open);

        let mut rbuf = dev.allocate_buffer(TEST_BLOCK_SIZE as usize).await;

        // Closed rejects all I/O and zone operations.
        dev.close().await.expect("close");
        assert!(dev.read(z0, rbuf.as_mut()).await.is_err());
        assert!(dev.write(0, blk.as_ref()).await.is_err());
        assert!(dev.trim(0..TEST_BLOCK_SIZE).await.is_err());
        assert!(dev.flush().await.is_err());
        assert!(dev.report_zones().await.is_err());
        assert!(dev.finish_zone(0).await.is_err());
        assert!(dev.reset_zone(0).await.is_err());

        // Reopen read-only allows reads and report_zones, rejects all mutating ops.
        dev.reopen(true);
        assert!(dev.is_read_only());
        let raw = read_bytes(&dev, z0, TEST_BLOCK_SIZE as usize).await;
        assert!(raw.iter().all(|&b| b == 0x42));
        assert_eq!(dev.report_zones().await.unwrap()[0].write_pointer, z0 + TEST_BLOCK_SIZE);
        assert!(dev.write(0, blk.as_ref()).await.is_err());
        assert!(dev.trim(0..TEST_BLOCK_SIZE).await.is_err());
        assert!(dev.flush().await.is_err());
        assert!(dev.finish_zone(0).await.is_err());
        assert!(dev.reset_zone(0).await.is_err());

        // Reopen writable restores mutations.
        dev.reopen(false);
        assert!(!dev.is_read_only());
        dev.write(0, blk.as_ref()).await.expect("write after reopen rw");

        // Default Device trait impls on a non-zoned FakeDevice report None / Err.
        let plain = FakeDevice::new(8, TEST_BLOCK_SIZE as u32);
        assert_eq!(plain.zoned_info(), None);
        assert!(plain.report_zones().await.is_err());
        assert!(plain.finish_zone(0).await.is_err());
        assert!(plain.reset_zone(0).await.is_err());
    }

    #[test]
    #[should_panic(expected = "This device was poisoned")]
    fn test_poison_panics_on_drop() {
        let info = ZonedDeviceInfo {
            conventional_size: TEST_BLOCK_SIZE,
            zone_stride: TEST_BLOCK_SIZE,
            zone_capacity: TEST_BLOCK_SIZE,
            zone_count: 1,
            max_open_zones: 1,
        };
        let dev = FakeZonedDevice::new(TEST_BLOCK_SIZE as u32, info);
        dev.poison().expect("poison");
    }
}
