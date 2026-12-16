// Copyright 2021 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

use crate::mm::{
    MappingOptions, MemoryManager, PAGE_SIZE, VMEX_RESOURCE, ZX_VM_SPECIFIC_OVERWRITE,
};
use fuchsia_runtime::UtcClock;
use mapped_clock::{CLOCK_SIZE, MappedClock};
use starnix_logging::{CATEGORY_STARNIX_MM, impossible_error, set_zx_name};
use starnix_sync::{LockDepMutex, ShmemRegistryObjectsLock};
use starnix_uapi::errno;
use starnix_uapi::errors::Errno;
use std::mem::MaybeUninit;
use std::sync::atomic::{AtomicU32, AtomicU64, Ordering};
use std::sync::{Arc, Weak};
use zerocopy::FromBytes;
use zx::Koid;

// This tracks a VMO handle along with basic information about the handle.
//
// The VMO is held behind an `Arc` so that every `VmoAndBasicInfo` referring to the same VMO with
// the same rights can share a single Zircon handle instead of each owning its own duplicate.
// Sharing a handle this way is equivalent to duplicating it with `ZX_RIGHT_SAME_RIGHTS`: the
// kernel object and the rights are identical, only the handle value differs.
#[derive(Debug)]
pub struct VmoAndBasicInfo {
    vmo: Arc<zx::Vmo>,
    /// Cached kernel object ID (`ZX_KOID_INVALID == 0` when uninitialized).
    ///
    /// `koid` is the publication sentinel for both `koid` and `rights` (both values are invariant
    /// for a given `vmo`, so concurrent `init_info` calls store identical values):
    /// - Write sequence (`init_info`): store `rights` (`Ordering::Relaxed`), then store `koid`
    ///   (`Ordering::Release`) so the non-zero `koid` publishes `rights`.
    /// - Read sequence (`cached_info`): load `koid` (`Ordering::Acquire`); only if it is
    ///   `!= ZX_KOID_INVALID`, load `rights` (`Ordering::Relaxed`). The `Release`/`Acquire` pair
    ///   on `koid` guarantees `rights` is visible before a non-zero `koid` is observed.
    koid: AtomicU64,
    /// Cached handle rights, valid once `koid` is observed as non-zero.
    rights: AtomicU32,
}

impl PartialEq for VmoAndBasicInfo {
    fn eq(&self, other: &Self) -> bool {
        Arc::ptr_eq(&self.vmo, &other.vmo)
    }
}

impl Eq for VmoAndBasicInfo {}

impl From<zx::Vmo> for VmoAndBasicInfo {
    fn from(vmo: zx::Vmo) -> Self {
        Self::from(Arc::new(vmo))
    }
}

impl From<Arc<zx::Vmo>> for VmoAndBasicInfo {
    fn from(vmo: Arc<zx::Vmo>) -> Self {
        Self { vmo, koid: AtomicU64::new(zx::sys::ZX_KOID_INVALID), rights: AtomicU32::new(0) }
    }
}

impl VmoAndBasicInfo {
    fn cached_info(&self) -> Option<(Koid, zx::Rights)> {
        // Read sequence: Acquire load of `koid` first, then Relaxed load of `rights` if valid.
        let raw_koid = self.koid.load(Ordering::Acquire);
        if raw_koid != zx::sys::ZX_KOID_INVALID {
            let raw_rights = self.rights.load(Ordering::Relaxed);
            Some((Koid::from_raw(raw_koid), zx::Rights::from_bits_retain(raw_rights)))
        } else {
            None
        }
    }

    #[cold]
    fn init_info(&self) -> (Koid, zx::Rights) {
        let info = self.vmo.basic_info().map_err(impossible_error).unwrap();
        debug_assert_ne!(info.koid.raw_koid(), zx::sys::ZX_KOID_INVALID);
        // Write sequence: store `rights` before publishing with a Release store to `koid`.
        self.rights.store(info.rights.bits(), Ordering::Relaxed);
        self.koid.store(info.koid.raw_koid(), Ordering::Release);
        (info.koid, info.rights)
    }

    fn get_info(&self) -> (Koid, zx::Rights) {
        self.cached_info().unwrap_or_else(|| self.init_info())
    }

    pub fn get_koid(&self) -> Koid {
        self.get_info().0
    }

    pub fn get_rights(&self) -> zx::Rights {
        self.get_info().1
    }

    /// Returns another reference to this VMO holding `rights`.
    ///
    /// If `rights` are the rights this handle already holds, the existing handle is shared rather
    /// than asking the kernel for a new one. Otherwise a rights-reduced duplicate is created.
    fn share_or_duplicate(&self, rights: zx::Rights) -> Result<Self, zx::Status> {
        if rights == zx::Rights::SAME_RIGHTS {
            // The cached info describes the kernel object and its rights, both of which are
            // unchanged by sharing, so carry the cache over to avoid re-querying it.
            let (raw_koid, raw_rights) = match self.cached_info() {
                Some((koid, cached_rights)) => (koid.raw_koid(), cached_rights.bits()),
                None => (zx::sys::ZX_KOID_INVALID, 0),
            };
            return Ok(Self {
                vmo: Arc::clone(&self.vmo),
                koid: AtomicU64::new(raw_koid),
                rights: AtomicU32::new(raw_rights),
            });
        }
        let (koid, current_rights) = self.get_info();
        let vmo = if rights == current_rights {
            Arc::clone(&self.vmo)
        } else {
            // Changing the rights does not change the koid and we know the target rights.
            Arc::new(self.vmo.duplicate_handle(rights)?)
        };
        Ok(Self {
            vmo,
            koid: AtomicU64::new(koid.raw_koid()),
            rights: AtomicU32::new(rights.bits()),
        })
    }

    /// Consumes `self` and returns an owned VMO handle with the same rights.
    ///
    /// If this was the last reference to the shared handle it is returned directly, otherwise a
    /// duplicate is created.
    fn into_owned_vmo(mut self) -> Result<zx::Vmo, zx::Status> {
        self.debug_check_cached_info();
        match Arc::get_mut(&mut self.vmo) {
            Some(vmo) => {
                // Move the valid zx::Vmo out of `self`, replacing it with an invalid
                // pointer which will be dropped when `self` goes out of scope.
                let owned_vmo = std::mem::replace(vmo, zx::NullableHandle::invalid().into());
                Ok(owned_vmo)
            }
            None => self.vmo.duplicate_handle(zx::Rights::SAME_RIGHTS),
        }
    }

    fn debug_check_cached_info(&self) {
        #[cfg(debug_assertions)]
        if let Some((koid, rights)) = self.cached_info() {
            if let Ok(info) = self.vmo.basic_info() {
                debug_assert_eq!(koid, info.koid, "Cached KOID mismatch");
                debug_assert_eq!(rights, info.rights, "Cached rights mismatch");
            }
        }
    }
}

impl Drop for VmoAndBasicInfo {
    fn drop(&mut self) {
        #[cfg(debug_assertions)]
        self.debug_check_cached_info();
    }
}

/// Keeps a root shared-memory VMO alive in [`ShmemRegistry`] for as long as any tracked
/// `MemoryObject::ShmemVmo` (or duplicated handle / CoW child derived from it) exists.
#[derive(Debug)]
struct ShmemRegistration {
    vmo: Arc<zx::Vmo>,
}

/// Per-`Kernel` registry of live shared-memory VMOs (tmpfs/memfd files, `MAP_SHARED` ashmem
/// regions, `/dev/zero` shared mappings, and `MAP_SHARED | MAP_ANONYMOUS` mappings) used to
/// report `/proc/meminfo`'s `Shmem` field without adding fields to non-shmem `MemoryObject`s.
#[derive(Debug, Default)]
pub struct ShmemRegistry {
    objects: LockDepMutex<Vec<Weak<ShmemRegistration>>, ShmemRegistryObjectsLock>,
}

impl ShmemRegistry {
    fn register_vmo(&self, vmo: Arc<zx::Vmo>) -> Arc<ShmemRegistration> {
        let reg = Arc::new(ShmemRegistration { vmo });
        let mut objects = self.objects.lock();
        if objects.len() >= 64 && objects.len().is_power_of_two() {
            objects.retain(|entry| entry.strong_count() > 0);
        }
        objects.push(Arc::downgrade(&reg));
        reg
    }

    /// Wraps `memory` as a tracked [`MemoryObject::ShmemVmo`] registered with this registry.
    /// If `memory` is already a `ShmemVmo` (or not a VMO), returns it unchanged.
    pub fn register_memory(&self, memory: MemoryObject) -> MemoryObject {
        match memory {
            MemoryObject::Vmo(vmo) => {
                let shmem = self.register_vmo(Arc::clone(&vmo.vmo));
                MemoryObject::ShmemVmo(Box::new(ShmemVmoInfo { vmo, shmem }))
            }
            other => other,
        }
    }

    /// Returns the live committed bytes across all registered shared-memory objects.
    pub fn committed_bytes(&self) -> u64 {
        let live: Vec<Arc<ShmemRegistration>> = {
            let mut objects = self.objects.lock();
            objects.retain(|entry| entry.strong_count() > 0);
            objects.iter().filter_map(Weak::upgrade).collect()
        };
        let mut total = 0u64;
        for reg in &live {
            if let Ok(info) = reg.vmo.info() {
                total = total.saturating_add(info.committed_bytes);
            }
        }
        total
    }
}

/// VMO handle metadata plus a reference to the root [`ShmemRegistration`], boxed inside
/// [`MemoryObject::ShmemVmo`] so non-shmem VMOs pay zero inline size overhead.
#[derive(Debug)]
pub struct ShmemVmoInfo {
    vmo: VmoAndBasicInfo,
    shmem: Arc<ShmemRegistration>,
}

#[derive(Debug)]
pub enum MemoryObject {
    Vmo(VmoAndBasicInfo),
    /// A VMO-backed object tracked by a kernel's [`ShmemRegistry`] (or a duplicated handle /
    /// CoW child retaining the root shmem registration).
    ShmemVmo(Box<ShmemVmoInfo>),
    /// The memory object is a bpf ring buffer. The layout it represents is:
    /// |Page1 - Page2 - Page3 .. PageN - Page3 .. PageN| where the vmo is
    /// |Page1 - Page2 - Page3 .. PageN|
    RingBuf(VmoAndBasicInfo),
    /// A memory mapped clock is backed by kernel memory, not by a VMO. So
    /// it is handled specially.  The lifecycle of this clock is:
    /// - starts off as an empty unmapped thing.
    /// - a MappedClock is created on `map_in_vmar`.
    /// - a name is added on `set_zx_name`.
    /// - most clone/resize operations return errors.
    /// - unmapped at the end of the process lifetime.
    MemoryMappedClock {
        // Koid of the `utc_clock`, cached for performance.
        koid: Koid,
        // The UTC clock handle to map to memory. Do not use it for clock reads, use
        // the public functions in `//src/starnix/kernel/core/time/utc.rs` instead
        utc_clock: UtcClock,
    },
}

// Keep `MemoryObject` at <= 32 B so `ArcInner<MemoryObject>` (48 B) stays in Scudo's 64 B slot.
#[cfg(target_pointer_width = "64")]
static_assertions::assert_eq_size!(VmoAndBasicInfo, [u8; 24]);
#[cfg(target_pointer_width = "64")]
static_assertions::assert_eq_size!(MemoryObject, [u8; 32]);

impl std::cmp::Eq for MemoryObject {}

// Implemented manually as `MemoryMappedClock`'s mutex is not transparent to
// `PartialEq`.
impl std::cmp::PartialEq for MemoryObject {
    fn eq(&self, other: &MemoryObject) -> bool {
        match (self, other) {
            (MemoryObject::Vmo(info1), MemoryObject::Vmo(info2)) => info1.vmo == info2.vmo,
            (MemoryObject::ShmemVmo(info1), MemoryObject::ShmemVmo(info2)) => {
                info1.vmo.vmo == info2.vmo.vmo
            }
            (MemoryObject::Vmo(info1), MemoryObject::ShmemVmo(info2))
            | (MemoryObject::ShmemVmo(info2), MemoryObject::Vmo(info1)) => {
                info1.vmo == info2.vmo.vmo
            }
            (MemoryObject::RingBuf(info1), MemoryObject::RingBuf(info2)) => info1.vmo == info2.vmo,
            (MemoryObject::MemoryMappedClock { .. }, MemoryObject::MemoryMappedClock { .. }) => {
                self.get_koid() == other.get_koid()
            }
            (_, _) => false,
        }
    }
}

impl From<zx::Vmo> for MemoryObject {
    fn from(vmo: zx::Vmo) -> Self {
        Self::Vmo(VmoAndBasicInfo::from(vmo))
    }
}

impl From<Arc<zx::Vmo>> for MemoryObject {
    fn from(vmo: Arc<zx::Vmo>) -> Self {
        Self::Vmo(VmoAndBasicInfo::from(vmo))
    }
}

impl From<UtcClock> for MemoryObject {
    fn from(utc_clock: UtcClock) -> MemoryObject {
        let koid = utc_clock.koid().expect("koid should always be readable");
        MemoryObject::MemoryMappedClock { koid, utc_clock }
    }
}

impl MemoryObject {
    fn as_vmo_info(&self) -> Option<&VmoAndBasicInfo> {
        match self {
            Self::Vmo(info) => Some(info),
            Self::ShmemVmo(info) => Some(&info.vmo),
            Self::RingBuf(_) | Self::MemoryMappedClock { .. } => None,
        }
    }

    pub fn as_vmo(&self) -> Option<&zx::Vmo> {
        self.as_vmo_info().map(|info| &*info.vmo)
    }

    /// Returns true if this [MemoryObject] is a memory mapped clock.
    pub fn is_clock(&self) -> bool {
        match self {
            Self::Vmo(_) | Self::ShmemVmo(_) | Self::RingBuf(_) => false,
            Self::MemoryMappedClock { .. } => true,
        }
    }

    pub fn into_vmo(self) -> Option<zx::Vmo> {
        match self {
            Self::Vmo(info) => {
                Some(info.into_owned_vmo().expect("duplicate_handle failed in into_vmo"))
            }
            Self::ShmemVmo(info) => {
                Some(info.vmo.into_owned_vmo().expect("duplicate_handle failed in into_vmo"))
            }
            Self::RingBuf(_) | Self::MemoryMappedClock { .. } => None,
        }
    }

    pub fn get_content_size(&self) -> u64 {
        match self {
            Self::Vmo(info) => info.vmo.get_stream_size().map_err(impossible_error).unwrap(),
            Self::ShmemVmo(info) => {
                info.vmo.vmo.get_stream_size().map_err(impossible_error).unwrap()
            }
            Self::RingBuf(_) => self.get_size(),
            Self::MemoryMappedClock { .. } => CLOCK_SIZE as u64,
        }
    }

    pub fn set_content_size(&self, size: u64) -> Result<(), zx::Status> {
        match self {
            Self::Vmo(info) => info.vmo.set_stream_size(size),
            Self::ShmemVmo(info) => info.vmo.vmo.set_stream_size(size),
            Self::RingBuf(_) => Ok(()),
            Self::MemoryMappedClock { .. } => Err(zx::Status::NOT_SUPPORTED),
        }
    }

    pub fn get_size(&self) -> u64 {
        match self {
            Self::Vmo(info) => info.vmo.get_size().map_err(impossible_error).unwrap(),
            Self::ShmemVmo(info) => info.vmo.vmo.get_size().map_err(impossible_error).unwrap(),
            Self::RingBuf(info) => {
                let base_size = info.vmo.get_size().map_err(impossible_error).unwrap();
                (base_size - *PAGE_SIZE) * 2
            }
            Self::MemoryMappedClock { .. } => CLOCK_SIZE as u64,
        }
    }

    pub fn set_size(&self, size: u64) -> Result<(), zx::Status> {
        match self {
            Self::Vmo(info) => info.vmo.set_size(size),
            Self::ShmemVmo(info) => info.vmo.vmo.set_size(size),
            Self::RingBuf(_) | Self::MemoryMappedClock { .. } => Err(zx::Status::NOT_SUPPORTED),
        }
    }

    pub fn create_child(
        &self,
        option: zx::VmoChildOptions,
        offset: u64,
        size: u64,
    ) -> Result<Self, zx::Status> {
        match self {
            Self::Vmo(info) => info.vmo.create_child(option, offset, size).map(Self::from),
            Self::ShmemVmo(info) => {
                let child = info.vmo.vmo.create_child(option, offset, size)?;
                Ok(Self::ShmemVmo(Box::new(ShmemVmoInfo {
                    vmo: VmoAndBasicInfo::from(child),
                    shmem: Arc::clone(&info.shmem),
                })))
            }
            Self::RingBuf(_) | Self::MemoryMappedClock { .. } => Err(zx::Status::NOT_SUPPORTED),
        }
    }

    /// Creates a writable `SNAPSHOT_AT_LEAST_ON_WRITE` child spanning all of this memory, for use
    /// as the backing of a private mapping.
    ///
    /// Zircon removes `Rights::EXECUTE` from snapshot children created without `NO_WRITE` (see
    /// `zx_vmo_create_child`). If this memory has `Rights::EXECUTE`, the right is restored on the
    /// child so that the private mapping can still be made executable.
    pub fn create_private_child(&self) -> Result<Self, zx::Status> {
        let child =
            self.create_child(zx::VmoChildOptions::SNAPSHOT_AT_LEAST_ON_WRITE, 0, self.get_size())?;
        if self.get_rights().contains(zx::Rights::EXECUTE) {
            child.replace_as_executable(&VMEX_RESOURCE)
        } else {
            Ok(child)
        }
    }

    pub fn duplicate_handle(&self, rights: zx::Rights) -> Result<Self, zx::Status> {
        match self {
            Self::Vmo(info) => info.share_or_duplicate(rights).map(Self::Vmo),
            Self::ShmemVmo(info) => info.vmo.share_or_duplicate(rights).map(|vmo| {
                Self::ShmemVmo(Box::new(ShmemVmoInfo { vmo, shmem: Arc::clone(&info.shmem) }))
            }),
            Self::RingBuf(info) => info.share_or_duplicate(rights).map(Self::RingBuf),
            Self::MemoryMappedClock { utc_clock, .. } => {
                utc_clock.duplicate_handle(rights).map(|c| Self::from(c))
            }
        }
    }

    pub fn read(&self, data: &mut [u8], offset: u64) -> Result<(), zx::Status> {
        match self.as_vmo_info() {
            Some(info) => info.vmo.read(data, offset),
            None => Err(zx::Status::NOT_SUPPORTED),
        }
    }

    pub fn read_to_array<T: Copy + FromBytes, const N: usize>(
        &self,
        offset: u64,
    ) -> Result<[T; N], zx::Status> {
        match self.as_vmo_info() {
            Some(info) => info.vmo.read_to_array(offset),
            None => Err(zx::Status::NOT_SUPPORTED),
        }
    }

    pub fn read_to_vec(&self, offset: u64, length: u64) -> Result<Vec<u8>, zx::Status> {
        match self.as_vmo_info() {
            Some(info) => info.vmo.read_to_vec(offset, length),
            None => Err(zx::Status::NOT_SUPPORTED),
        }
    }

    pub fn read_uninit<'a>(
        &self,
        data: &'a mut [MaybeUninit<u8>],
        offset: u64,
    ) -> Result<&'a mut [u8], zx::Status> {
        match self.as_vmo_info() {
            Some(info) => info.vmo.read_uninit(data, offset),
            None => Err(zx::Status::NOT_SUPPORTED),
        }
    }

    /// Reads from the memory.
    ///
    /// # Safety
    ///
    /// Callers must guarantee that the buffer is valid to write to.
    ///
    /// # Errors
    ///
    /// Returns `zx::Status::NOT_SUPPORTED` where unsupported.
    pub unsafe fn read_raw(
        &self,
        buffer: *mut u8,
        buffer_length: usize,
        offset: u64,
    ) -> Result<(), zx::Status> {
        match self.as_vmo_info() {
            #[allow(clippy::undocumented_unsafe_blocks, reason = "2024 edition migration")]
            Some(info) => unsafe { info.vmo.read_raw(buffer, buffer_length, offset) },
            None => Err(zx::Status::NOT_SUPPORTED),
        }
    }

    /// Write to memory.
    ///
    /// # Errors
    ///
    /// Returns `zx::Status::NOT_SUPPORTED` for read-only memory.
    pub fn write(&self, data: &[u8], offset: u64) -> Result<(), zx::Status> {
        match self.as_vmo_info() {
            Some(info) => info.vmo.write(data, offset),
            None => Err(zx::Status::NOT_SUPPORTED),
        }
    }

    /// Writes `buffer_length` bytes from `buffer` to the memory at `offset`.
    ///
    /// Unlike [`MemoryObject::write`], `buffer` may be a user address that is accessed by Zircon
    /// directly, so no intermediate kernel copy is needed.
    ///
    /// # Safety
    ///
    /// Callers must guarantee that `buffer` is valid to read `buffer_length` bytes from, or that
    /// it is a user address whose faults Zircon reports as errors.
    ///
    /// # Errors
    ///
    /// Returns `zx::Status::NOT_SUPPORTED` for read-only memory. Faults on `buffer` are reported
    /// as errors, in which case part of the range may already have been written.
    pub unsafe fn write_raw(
        &self,
        buffer: *const u8,
        buffer_length: usize,
        offset: u64,
    ) -> Result<(), zx::Status> {
        match self.as_vmo_info() {
            Some(info) => {
                // SAFETY: The caller guarantees that `buffer` can be read for `buffer_length`
                // bytes, and `zx_vmo_write` does not retain the pointer.
                let status = unsafe {
                    zx::sys::zx_vmo_write(info.vmo.raw_handle(), buffer, offset, buffer_length)
                };
                zx::Status::ok(status)
            }
            None => Err(zx::Status::NOT_SUPPORTED),
        }
    }

    /// Returns the koid of the underlying memory-like object.
    ///
    /// Should be cheap to call frequently.
    pub fn get_koid(&self) -> Koid {
        match self {
            Self::Vmo(info) | Self::RingBuf(info) => info.get_koid(),
            Self::ShmemVmo(info) => info.vmo.get_koid(),
            Self::MemoryMappedClock { koid, .. } => *koid,
        }
    }

    /// Returns the rights of the underlying memory-like object.
    pub fn get_rights(&self) -> zx::Rights {
        match self {
            Self::Vmo(info) | Self::RingBuf(info) => info.get_rights(),
            Self::ShmemVmo(info) => info.vmo.get_rights(),
            Self::MemoryMappedClock { utc_clock, .. } => {
                utc_clock.basic_info().map_err(impossible_error).unwrap().rights
            }
        }
    }

    /// Returns `zx::VmoInfo` for a memory object that supports it.
    ///
    /// # Panics
    ///
    /// Calling `info` on a `MemoryObject` that is not represented by a VMO
    /// will panic. To avoid this in code, call `is_clock` before attempting.
    pub fn info(&self) -> Result<zx::VmoInfo, Errno> {
        match self {
            Self::Vmo(info) | Self::RingBuf(info) => info.vmo.info().map_err(|_| errno!(EIO)),
            Self::ShmemVmo(info) => info.vmo.vmo.info().map_err(|_| errno!(EIO)),
            // Use `is_clock` to avoid calling info on a clock.
            Self::MemoryMappedClock { .. } => {
                panic!("info() is not supported on a memory mapped clock")
            }
        }
    }

    pub fn set_zx_name(&self, name: &[u8]) {
        match self {
            Self::Vmo(info) | Self::RingBuf(info) => set_zx_name(&*info.vmo, name),
            Self::ShmemVmo(info) => set_zx_name(&*info.vmo.vmo, name),
            Self::MemoryMappedClock { .. } => {
                // The memory mapped clock is a singleton, so it does not
                // seem appropriate to give it a zx name.
            }
        }
    }

    pub fn with_zx_name(self, name: &[u8]) -> Self {
        self.set_zx_name(name);
        self
    }

    /// Validates `[offset, offset + len)` against a ring buffer's mirrored logical size and
    /// normalizes `offset` into `[0, vmo_size]` (`[0, vmo_size)` when `len > 0`). Returns
    /// `(vmo_size, normalized_offset)`.
    fn ringbuf_normalize_range(
        info: &VmoAndBasicInfo,
        mut offset: u64,
        len: u64,
    ) -> Result<(u64, u64), zx::Status> {
        let vmo_size = info.vmo.get_size().map_err(impossible_error).unwrap();
        let data_size = vmo_size - (2 * *PAGE_SIZE);
        let memory_size = vmo_size + data_size;
        if offset.checked_add(len).ok_or(zx::Status::OUT_OF_RANGE)? > memory_size {
            return Err(zx::Status::OUT_OF_RANGE);
        }
        // If `offset` is in the mirrored data tail (`offset >= vmo_size`), the operation is
        // equivalent to the one done on the first copy of the data range.
        if offset >= vmo_size {
            offset -= data_size;
        }
        Ok((vmo_size, offset))
    }

    pub fn op_range(&self, op: zx::VmoOp, offset: u64, mut size: u64) -> Result<(), zx::Status> {
        match self {
            Self::Vmo(info) => info.vmo.op_range(op, offset, size),
            Self::ShmemVmo(info) => info.vmo.vmo.op_range(op, offset, size),
            Self::RingBuf(info) => {
                let (vmo_size, offset) = Self::ringbuf_normalize_range(info, offset, size)?;
                // If the operation spills over the end of the vmo, it must also be done on the
                // start of the data part of the vmo.
                if offset + size > vmo_size {
                    info.vmo.op_range(op, 2 * *PAGE_SIZE, offset + size - vmo_size)?;
                    size = vmo_size - offset;
                }
                info.vmo.op_range(op, offset, size)
            }
            Self::MemoryMappedClock { .. } => Err(zx::Status::NOT_SUPPORTED),
        }
    }

    pub fn replace_as_executable(self, vmex: &zx::Resource) -> Result<Self, zx::Status> {
        match self {
            Self::Vmo(info) => {
                // `zx_handle_replace` consumes the handle, so only duplicate it if it is still
                // shared with another `MemoryObject`.
                let vmo = info.into_owned_vmo()?;
                let exec_vmo = vmo.replace_as_executable(vmex)?;
                Ok(Self::from(exec_vmo))
            }
            Self::ShmemVmo(info) => {
                let ShmemVmoInfo { vmo, shmem } = *info;
                let owned = vmo.into_owned_vmo()?;
                let exec_vmo = owned.replace_as_executable(vmex)?;
                Ok(Self::ShmemVmo(Box::new(ShmemVmoInfo {
                    vmo: VmoAndBasicInfo::from(exec_vmo),
                    shmem,
                })))
            }
            Self::RingBuf(_) | Self::MemoryMappedClock { .. } => Err(zx::Status::NOT_SUPPORTED),
        }
    }

    pub fn map_in_vmar(
        &self,
        vmar: &zx::Vmar,
        vmar_offset: usize,
        memory_offset: u64,
        len: usize,
        flags: zx::VmarFlags,
    ) -> Result<usize, zx::Status> {
        match self {
            Self::Vmo(info) => vmar.map(vmar_offset, &info.vmo, memory_offset, len, flags),
            Self::ShmemVmo(info) => vmar.map(vmar_offset, &info.vmo.vmo, memory_offset, len, flags),
            Self::RingBuf(info) => {
                let (vmo_size, memory_offset) =
                    Self::ringbuf_normalize_range(info, memory_offset, len as u64)?;
                // The maximal amount of data that can have been mapped from the vmo with the
                // first operation.
                let max_mapped_len = (vmo_size - memory_offset) as usize;
                let base_address =
                    if len > max_mapped_len { Some(vmar.info()?.base) } else { None };
                // Map the vmo for the full length. This ensures the kernel will choose a range
                // that can accommodate the full length so that the second mapping will not erase
                // another mapping.
                let result = vmar.map(
                    vmar_offset,
                    &info.vmo,
                    memory_offset,
                    len,
                    flags | zx::VmarFlags::ALLOW_FAULTS,
                )?;
                // If more data is needed, the data part of the vmo must be mapped again, replacing
                // the part of the previous mapping that contained no data.
                if let Some(base_address) = base_address {
                    // Keep only permission and fault-handling flags for the second mapping:
                    // `ZX_VM_SPECIFIC_OVERWRITE` replaces placement flags (`ZX_VM_SPECIFIC`,
                    // `ZX_VM_OFFSET_IS_UPPER_LIMIT`, alignment) and is incompatible with
                    // `ZX_VM_MAP_RANGE`.
                    let second_flags = flags.intersection(
                        zx::VmarFlags::PERM_READ
                            | zx::VmarFlags::PERM_WRITE
                            | zx::VmarFlags::PERM_EXECUTE
                            | zx::VmarFlags::PERM_READ_IF_XOM_UNSUPPORTED
                            | zx::VmarFlags::REQUIRE_NON_RESIZABLE
                            | zx::VmarFlags::FAULT_BEYOND_STREAM_SIZE,
                    ) | zx::VmarFlags::ALLOW_FAULTS
                        | ZX_VM_SPECIFIC_OVERWRITE;
                    let second_len = len - max_mapped_len;
                    // The request should map the data part of the vmo a second time.
                    let second_mapping_address = match vmar.map(
                        result + max_mapped_len - base_address,
                        &info.vmo,
                        2 * *PAGE_SIZE,
                        second_len,
                        second_flags,
                    ) {
                        Ok(addr) => addr,
                        Err(e) => {
                            // SAFETY: `vmar` is a user-space VMAR with no live Rust references
                            // into `[result, result + len)`.
                            // Note: when `flags` includes `ZX_VM_SPECIFIC_OVERWRITE` (e.g. from
                            // `MAP_FIXED`), the first `vmar.map` call has already overwritten any
                            // existing mapping in `vmar`, so `vmar.unmap` removes the partial
                            // mapping but cannot restore what was previously mapped there (which
                            // would also leave `MemoryManagerState::mappings` out of sync).
                            let _ = unsafe { vmar.unmap(result, len) };
                            return Err(e);
                        }
                    };
                    debug_assert_eq!(second_mapping_address, result + max_mapped_len);
                    if flags.contains(zx::VmarFlags::MAP_RANGE) {
                        // Best-effort page table population: `ZX_VMAR_OP_MAP_RANGE` requires
                        // `ZX_RIGHT_READ`, which may be absent for `PROT_NONE` mappings.
                        let _ = vmar.op_range(
                            zx::VmarOp::MAP_RANGE,
                            second_mapping_address,
                            second_len,
                        );
                    }
                }
                Ok(result)
            }
            Self::MemoryMappedClock { utc_clock, .. } => {
                // The memory mapped clock API only allows memory offset of 0 and a `CLOCK_SIZE`
                // mapping length. No offset, partial, or expanded mappings are allowed.
                if memory_offset != 0 || len != CLOCK_SIZE {
                    return Err(zx::Status::INVALID_ARGS);
                }

                // We don't need to remember this, since vmar will know how to unmap it.
                let memory_mapped_clock = MappedClock::try_new_without_unmap(
                    &utc_clock,
                    vmar,
                    flags,
                    vmar_offset as u64,
                )?;
                Ok(memory_mapped_clock.raw_addr())
            }
        }
    }

    pub fn memmove(
        &self,
        options: zx::TransferDataOptions,
        dst_offset: u64,
        src_offset: u64,
        size: u64,
    ) -> Result<(), zx::Status> {
        match self.as_vmo_info() {
            Some(info) => info.vmo.transfer_data(options, dst_offset, size, &info.vmo, src_offset),
            None => Err(zx::Status::NOT_SUPPORTED),
        }
    }

    pub fn clone_memory(
        self: &Arc<Self>,
        rights: zx::Rights,
        options: MappingOptions,
    ) -> Result<Arc<Self>, Errno> {
        if self.is_clock() {
            return Err(errno!(ENOTSUP, "clone_memory not supported on memory mapped clock"));
        }

        // Non-anonymous memory is pager-backed, and we can clone it if we don't need write
        // rights.
        Ok(if !options.contains(MappingOptions::ANONYMOUS) && !rights.contains(zx::Rights::WRITE) {
            self.clone()
        } else {
            fuchsia_trace::duration!(CATEGORY_STARNIX_MM, "pager_backed_memory_snapshot");
            let mut cloned_memory = self
                .create_child(
                    zx::VmoChildOptions::SNAPSHOT_MODIFIED | zx::VmoChildOptions::RESIZABLE,
                    0,
                    self.get_size(),
                )
                .map_err(MemoryManager::get_errno_for_map_err)?;
            if rights.contains(zx::Rights::EXECUTE) {
                cloned_memory = cloned_memory
                    .replace_as_executable(&VMEX_RESOURCE)
                    .map_err(impossible_error)?;
            }

            Arc::new(cloned_memory)
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[::fuchsia::test]
    fn memory_mapped_clock_map_in_vmar_validates_offset_and_len() {
        let clock = UtcClock::create(zx::ClockOpts::MAPPABLE | zx::ClockOpts::MONOTONIC, None)
            .expect("create mappable clock");
        let memory = MemoryObject::from(clock);

        let (vmar, vmar_base) = fuchsia_runtime::vmar_root_self()
            .allocate(
                0,
                4 * CLOCK_SIZE,
                zx::VmarFlags::CAN_MAP_READ | zx::VmarFlags::CAN_MAP_SPECIFIC,
            )
            .expect("allocate child VMAR");
        let map_flags = zx::VmarFlags::PERM_READ | zx::VmarFlags::SPECIFIC;

        // Non-zero memory offsets and lengths other than `CLOCK_SIZE` must return an error
        // instead of panicking or creating a mismatched mapping.
        assert_eq!(
            memory.map_in_vmar(&vmar, 0, CLOCK_SIZE as u64, CLOCK_SIZE, map_flags),
            Err(zx::Status::INVALID_ARGS)
        );
        assert_eq!(memory.map_in_vmar(&vmar, 0, 0, 0, map_flags), Err(zx::Status::INVALID_ARGS));
        assert_eq!(
            memory.map_in_vmar(&vmar, 0, 0, CLOCK_SIZE / 2, map_flags),
            Err(zx::Status::INVALID_ARGS)
        );
        assert_eq!(
            memory.map_in_vmar(&vmar, 0, 0, 2 * CLOCK_SIZE, map_flags),
            Err(zx::Status::INVALID_ARGS)
        );
        assert_eq!(
            memory.map_in_vmar(&vmar, 0, CLOCK_SIZE as u64, 2 * CLOCK_SIZE, map_flags),
            Err(zx::Status::INVALID_ARGS)
        );

        // Mapping at offset 0 with exact `CLOCK_SIZE` succeeds.
        assert_eq!(memory.map_in_vmar(&vmar, 0, 0, CLOCK_SIZE, map_flags), Ok(vmar_base));

        // SAFETY: `vmar` is a private child VMAR created only for this test and is not referenced
        // afterwards.
        unsafe {
            vmar.destroy().expect("destroy child VMAR");
        }
    }

    fn create_test_ringbuf(data_pages: u64) -> (zx::Vmo, MemoryObject) {
        let page_size = *PAGE_SIZE;
        let vmo_size = (2 + data_pages) * page_size;
        let backing_vmo = zx::Vmo::create(vmo_size).expect("create ringbuf backing vmo");
        let ro_slice = backing_vmo
            .create_child(zx::VmoChildOptions::SLICE | zx::VmoChildOptions::NO_WRITE, 0, vmo_size)
            .expect("create ringbuf read-only slice");
        (backing_vmo, MemoryObject::RingBuf(VmoAndBasicInfo::from(ro_slice)))
    }

    /// Reads the first byte of each of `page_count` consecutive pages starting at `addr`.
    ///
    /// # Safety
    ///
    /// `addr..addr + page_count * *PAGE_SIZE as usize` must be validly mapped readable for the
    /// duration of this call.
    unsafe fn read_mapped_page_bytes(addr: usize, page_count: usize) -> Vec<u8> {
        let page_size = *PAGE_SIZE as usize;
        (0..page_count)
            .map(|page| {
                // SAFETY: The caller guarantees `addr..addr + page_count * page_size` is validly
                // mapped readable for the duration of this call.
                unsafe { std::ptr::read_volatile((addr + page * page_size) as *const u8) }
            })
            .collect()
    }

    #[::fuchsia::test]
    fn test_ringbuf_map_in_vmar_with_map_range() {
        let page_size = *PAGE_SIZE as usize;
        let (backing_vmo, ringbuf) = create_test_ringbuf(1);
        backing_vmo.write(&[0x11], 0).unwrap();
        backing_vmo.write(&[0x22], *PAGE_SIZE).unwrap();
        backing_vmo.write(&[0x33], 2 * *PAGE_SIZE).unwrap();

        let (vmar, vmar_base) = fuchsia_runtime::vmar_root_self()
            .allocate(
                0,
                64 * page_size,
                zx::VmarFlags::CAN_MAP_SPECIFIC | zx::VmarFlags::CAN_MAP_READ,
            )
            .expect("allocate child vmar");

        // Map producer + two mirrored data pages with SPECIFIC | MAP_RANGE.
        let addr = ringbuf
            .map_in_vmar(
                &vmar,
                0,
                *PAGE_SIZE,
                3 * page_size,
                zx::VmarFlags::PERM_READ
                    | zx::VmarFlags::SPECIFIC
                    | zx::VmarFlags::MAP_RANGE
                    | zx::VmarFlags::ALLOW_FAULTS,
            )
            .expect("map_in_vmar with MAP_RANGE across mirrored pages should succeed");

        // SAFETY: `addr..addr + 3 * page_size` is validly mapped readable.
        assert_eq!(unsafe { read_mapped_page_bytes(addr, 3) }, [0x22, 0x33, 0x33]);

        // Writes to the backing VMO's data page must be visible through both mirrored pages.
        backing_vmo.write(&[0x44], 2 * *PAGE_SIZE).unwrap();
        // SAFETY: Same valid readable mapping.
        assert_eq!(unsafe { read_mapped_page_bytes(addr, 3) }, [0x22, 0x44, 0x44]);

        // SAFETY: No references into `addr..addr + 3 * page_size` are live.
        unsafe { vmar.unmap(addr, 3 * page_size) }.unwrap();

        // Map all 4 pages from offset 0 with MAP_RANGE and without ALLOW_FAULTS or SPECIFIC.
        let full_addr = ringbuf
            .map_in_vmar(
                &vmar,
                0,
                0,
                4 * page_size,
                zx::VmarFlags::PERM_READ | zx::VmarFlags::MAP_RANGE,
            )
            .expect("full ringbuf map_in_vmar with MAP_RANGE should succeed");
        // SAFETY: `full_addr..full_addr + 4 * page_size` is validly mapped readable.
        assert_eq!(unsafe { read_mapped_page_bytes(full_addr, 4) }, [0x11, 0x22, 0x44, 0x44]);
        // SAFETY: No references into `full_addr..full_addr + 4 * page_size` are live.
        unsafe { vmar.unmap(full_addr, 4 * page_size) }.unwrap();

        // Map all 4 pages from offset 0 with OFFSET_IS_UPPER_LIMIT, verifying it is stripped for
        // the second SPECIFIC_OVERWRITE mapping.
        let upper_limit = 16 * page_size;
        let upper_addr = ringbuf
            .map_in_vmar(
                &vmar,
                upper_limit,
                0,
                4 * page_size,
                zx::VmarFlags::PERM_READ
                    | zx::VmarFlags::OFFSET_IS_UPPER_LIMIT
                    | zx::VmarFlags::MAP_RANGE,
            )
            .expect("map_in_vmar with OFFSET_IS_UPPER_LIMIT across mirrored pages should succeed");
        assert!(upper_addr >= vmar_base);
        assert!(upper_addr + 4 * page_size <= vmar_base + upper_limit);
        // SAFETY: `upper_addr..upper_addr + 4 * page_size` is validly mapped readable.
        assert_eq!(unsafe { read_mapped_page_bytes(upper_addr, 4) }, [0x11, 0x22, 0x44, 0x44]);
        // SAFETY: No references into `upper_addr..upper_addr + 4 * page_size` are live.
        unsafe { vmar.unmap(upper_addr, 4 * page_size) }.unwrap();

        // Map across mirrored pages with ALIGN_64KB where `result + max_mapped_len` (at +2 pages)
        // is not 64KB-aligned, verifying alignment bits are stripped for the second mapping.
        let align = 64 * 1024;
        let aligned_addr = ringbuf
            .map_in_vmar(
                &vmar,
                0,
                *PAGE_SIZE,
                3 * page_size,
                zx::VmarFlags::PERM_READ | zx::VmarFlags::ALIGN_64KB | zx::VmarFlags::MAP_RANGE,
            )
            .expect("map_in_vmar with ALIGN_64KB across mirrored pages should succeed");
        assert_eq!(aligned_addr % align, 0);
        if 2 * page_size < align {
            assert_ne!((aligned_addr + 2 * page_size) % align, 0);
        }
        // SAFETY: `aligned_addr..aligned_addr + 3 * page_size` is validly mapped readable.
        assert_eq!(unsafe { read_mapped_page_bytes(aligned_addr, 3) }, [0x22, 0x44, 0x44]);

        // SAFETY: `vmar` is exclusively owned by this test and no references into it are live.
        unsafe { vmar.destroy() }.unwrap();

        // A VMAR without CAN_MAP_SPECIFIC cannot create the mirrored overwrite mapping; verify it
        // returns an error cleanly and rolls back the first mapping rather than panicking.
        let (no_specific_vmar, _) = fuchsia_runtime::vmar_root_self()
            .allocate(0, 4 * page_size, zx::VmarFlags::CAN_MAP_READ)
            .expect("allocate non-specific vmar");
        assert_eq!(
            ringbuf.map_in_vmar(
                &no_specific_vmar,
                0,
                0,
                4 * page_size,
                zx::VmarFlags::PERM_READ | zx::VmarFlags::MAP_RANGE,
            ),
            Err(zx::Status::ACCESS_DENIED)
        );
        assert!(
            no_specific_vmar
                .maps_vec()
                .unwrap()
                .iter()
                .all(|info| info.details().as_mapping().is_none())
        );
        // SAFETY: `no_specific_vmar` is exclusively owned by this test and has no mappings.
        unsafe { no_specific_vmar.destroy() }.unwrap();
    }

    #[::fuchsia::test]
    fn test_ringbuf_multipage_map_and_op_range() {
        let page_size = *PAGE_SIZE as usize;
        // 2 data pages: backing VMO has 4 pages (C | P | D0 | D1), logical layout has 6 pages
        // (C | P | D0 | D1 | D0 | D1).
        let (backing_vmo, ringbuf) = create_test_ringbuf(2);
        assert_eq!(ringbuf.get_size(), 6 * *PAGE_SIZE);
        backing_vmo.write(&[0x11], 0).unwrap();
        backing_vmo.write(&[0x22], *PAGE_SIZE).unwrap();
        backing_vmo.write(&[0x33], 2 * *PAGE_SIZE).unwrap();
        backing_vmo.write(&[0x44], 3 * *PAGE_SIZE).unwrap();

        let (vmar, _) = fuchsia_runtime::vmar_root_self()
            .allocate(
                0,
                16 * page_size,
                zx::VmarFlags::CAN_MAP_SPECIFIC | zx::VmarFlags::CAN_MAP_READ,
            )
            .expect("allocate child vmar");

        // Full 6-page mapping across both data pages and their mirrored copies.
        let full_addr = ringbuf
            .map_in_vmar(
                &vmar,
                0,
                0,
                6 * page_size,
                zx::VmarFlags::PERM_READ | zx::VmarFlags::MAP_RANGE,
            )
            .expect("full multi-page ringbuf map should succeed");
        // SAFETY: `full_addr..full_addr + 6 * page_size` is validly mapped readable.
        assert_eq!(
            unsafe { read_mapped_page_bytes(full_addr, 6) },
            [0x11, 0x22, 0x33, 0x44, 0x33, 0x44]
        );

        // Updates to both data pages appear in both the primary and mirrored regions.
        backing_vmo.write(&[0x55], 2 * *PAGE_SIZE).unwrap();
        backing_vmo.write(&[0x66], 3 * *PAGE_SIZE).unwrap();
        // SAFETY: Same valid readable mapping.
        assert_eq!(
            unsafe { read_mapped_page_bytes(full_addr, 6) },
            [0x11, 0x22, 0x55, 0x66, 0x55, 0x66]
        );
        // SAFETY: No references into `full_addr..full_addr + 6 * page_size` are live.
        unsafe { vmar.unmap(full_addr, 6 * page_size) }.unwrap();

        // Mapping straddling the wrap boundary (D1 followed by mirrored D0).
        let wrap_addr = ringbuf
            .map_in_vmar(
                &vmar,
                0,
                3 * *PAGE_SIZE,
                2 * page_size,
                zx::VmarFlags::PERM_READ | zx::VmarFlags::SPECIFIC | zx::VmarFlags::MAP_RANGE,
            )
            .expect("wrap-boundary multi-page ringbuf map should succeed");
        // SAFETY: `wrap_addr..wrap_addr + 2 * page_size` is validly mapped readable.
        assert_eq!(unsafe { read_mapped_page_bytes(wrap_addr, 2) }, [0x66, 0x55]);
        // SAFETY: No references into `wrap_addr..wrap_addr + 2 * page_size` are live.
        unsafe { vmar.unmap(wrap_addr, 2 * page_size) }.unwrap();

        // Mapping starting inside the mirrored tail (`offset >= vmo_size`).
        let tail_addr = ringbuf
            .map_in_vmar(
                &vmar,
                0,
                4 * *PAGE_SIZE,
                2 * page_size,
                zx::VmarFlags::PERM_READ | zx::VmarFlags::MAP_RANGE,
            )
            .expect("mirrored-tail ringbuf map should succeed");
        // SAFETY: `tail_addr..tail_addr + 2 * page_size` is validly mapped readable.
        assert_eq!(unsafe { read_mapped_page_bytes(tail_addr, 2) }, [0x55, 0x66]);
        // SAFETY: No references into `tail_addr..tail_addr + 2 * page_size` are live.
        unsafe { vmar.unmap(tail_addr, 2 * page_size) }.unwrap();

        let second_tail_page = ringbuf
            .map_in_vmar(
                &vmar,
                0,
                5 * *PAGE_SIZE,
                page_size,
                zx::VmarFlags::PERM_READ | zx::VmarFlags::MAP_RANGE,
            )
            .expect("second mirrored-tail page ringbuf map should succeed");
        // SAFETY: `second_tail_page..second_tail_page + page_size` is validly mapped readable.
        assert_eq!(unsafe { read_mapped_page_bytes(second_tail_page, 1) }, [0x66]);
        assert_eq!(
            ringbuf.map_in_vmar(&vmar, 0, 5 * *PAGE_SIZE, 2 * page_size, zx::VmarFlags::PERM_READ),
            Err(zx::Status::OUT_OF_RANGE)
        );
        // SAFETY: `vmar` is exclusively owned by this test and no references into it are live.
        unsafe { vmar.destroy() }.unwrap();

        // `op_range` across wrap boundary and starting inside the mirrored tail (`offset >= vmo_size`).
        assert_eq!(ringbuf.op_range(zx::VmoOp::PREFETCH, 3 * *PAGE_SIZE, 2 * *PAGE_SIZE), Ok(()));
        assert_eq!(ringbuf.op_range(zx::VmoOp::PREFETCH, 4 * *PAGE_SIZE, 2 * *PAGE_SIZE), Ok(()));
        assert_eq!(ringbuf.op_range(zx::VmoOp::PREFETCH, 5 * *PAGE_SIZE, *PAGE_SIZE), Ok(()));
        assert_eq!(
            ringbuf.op_range(zx::VmoOp::PREFETCH, 5 * *PAGE_SIZE, 2 * *PAGE_SIZE),
            Err(zx::Status::OUT_OF_RANGE)
        );
    }

    #[::fuchsia::test]
    fn test_ringbuf_op_range_and_create_child() {
        let (_backing_vmo, ringbuf) = create_test_ringbuf(1);
        assert_eq!(ringbuf.get_size(), 4 * *PAGE_SIZE);

        assert_eq!(ringbuf.op_range(zx::VmoOp::PREFETCH, *PAGE_SIZE, 3 * *PAGE_SIZE), Ok(()));
        assert_eq!(ringbuf.op_range(zx::VmoOp::PREFETCH, 0, 4 * *PAGE_SIZE), Ok(()));
        assert_eq!(ringbuf.op_range(zx::VmoOp::PREFETCH, 3 * *PAGE_SIZE, *PAGE_SIZE), Ok(()));
        assert_eq!(
            ringbuf.op_range(zx::VmoOp::PREFETCH, 3 * *PAGE_SIZE, 2 * *PAGE_SIZE),
            Err(zx::Status::OUT_OF_RANGE)
        );
        assert_eq!(
            ringbuf.op_range(zx::VmoOp::PREFETCH, 0, 5 * *PAGE_SIZE),
            Err(zx::Status::OUT_OF_RANGE)
        );
        assert_eq!(
            ringbuf.op_range(zx::VmoOp::PREFETCH, u64::MAX, *PAGE_SIZE),
            Err(zx::Status::OUT_OF_RANGE)
        );

        assert_eq!(
            ringbuf.create_child(
                zx::VmoChildOptions::SNAPSHOT_AT_LEAST_ON_WRITE,
                0,
                ringbuf.get_size(),
            ),
            Err(zx::Status::NOT_SUPPORTED)
        );
        assert_eq!(ringbuf.create_private_child(), Err(zx::Status::NOT_SUPPORTED));
    }

    #[::fuchsia::test]
    fn test_vmo_and_basic_info_atomic_cache_and_share() {
        let vmo = zx::Vmo::create(4096).expect("create VMO");
        let expected = vmo.basic_info().expect("basic_info");
        let info = VmoAndBasicInfo::from(vmo);
        assert!(info.cached_info().is_none());

        // Sharing with SAME_RIGHTS before initialization preserves lazy state without syscall.
        let uninit_shared = info.share_or_duplicate(zx::Rights::SAME_RIGHTS).expect("share");
        assert!(uninit_shared.cached_info().is_none());
        assert_eq!(info, uninit_shared);

        // Sharing with explicit matching rights from an unpopulated cache populates the cache and
        // shares the underlying handle.
        let shared_from_uninit =
            uninit_shared.share_or_duplicate(expected.rights).expect("share explicit from uninit");
        assert_eq!(uninit_shared.cached_info(), Some((expected.koid, expected.rights)));
        assert_eq!(shared_from_uninit.cached_info(), Some((expected.koid, expected.rights)));
        assert_eq!(uninit_shared, shared_from_uninit);
        assert!(info.cached_info().is_none());

        // First query populates atomic koid + rights; subsequent share carries cached values.
        assert_eq!(info.get_koid(), expected.koid);
        assert_eq!(info.get_rights(), expected.rights);
        assert_eq!(info.cached_info(), Some((expected.koid, expected.rights)));

        let init_shared = info.share_or_duplicate(expected.rights).expect("share same rights");
        assert_eq!(init_shared.cached_info(), Some((expected.koid, expected.rights)));
        assert_eq!(info, init_shared);

        // Rights-reduced duplicate preserves koid and pre-seeds reduced rights.
        let reduced_rights = expected.rights - zx::Rights::WRITE;
        let reduced = info.share_or_duplicate(reduced_rights).expect("duplicate reduced");
        assert_ne!(info, reduced);
        assert_eq!(reduced.cached_info(), Some((expected.koid, reduced_rights)));
        assert_eq!(reduced.get_koid(), expected.koid);
        assert_eq!(reduced.get_rights(), reduced_rights);
    }

    #[::fuchsia::test]
    fn test_vmo_and_basic_info_concurrent_init() {
        const THREADS: usize = 8;
        for _ in 0..16 {
            let vmo = zx::Vmo::create(4096).expect("create VMO");
            let expected = vmo.basic_info().expect("basic_info");
            let info = VmoAndBasicInfo::from(vmo);
            let barrier = std::sync::Barrier::new(THREADS);

            std::thread::scope(|s| {
                for i in 0..THREADS {
                    let info = &info;
                    let barrier = &barrier;
                    s.spawn(move || {
                        barrier.wait();
                        if i % 2 == 0 {
                            assert_eq!(info.get_koid(), expected.koid);
                            assert_eq!(info.get_rights(), expected.rights);
                        } else {
                            assert_eq!(info.get_rights(), expected.rights);
                            assert_eq!(info.get_koid(), expected.koid);
                        }
                    });
                }
            });

            assert_eq!(info.cached_info(), Some((expected.koid, expected.rights)));
        }
    }
}

#[cfg(test)]
mod shmem_registry_tests {
    use super::*;

    #[::fuchsia::test]
    fn test_shmem_registry_counts_live_committed_pages() {
        let registry = ShmemRegistry::default();
        let page = zx::system_get_page_size() as u64;
        let memory =
            Arc::new(registry.register_memory(MemoryObject::from(
                zx::Vmo::create(4 * page).expect("create vmo"),
            )));
        assert!(matches!(&*memory, MemoryObject::ShmemVmo(_)));
        assert_eq!(registry.committed_bytes(), 0);

        memory.write(&vec![1u8; (2 * page) as usize], 0).expect("write");
        assert_eq!(registry.committed_bytes(), 2 * page);

        // Duplicated handles must share the single root registration (never double-counted) and
        // keep it alive after the original handle is dropped.
        let same_dup = Arc::new(
            memory.duplicate_handle(zx::Rights::SAME_RIGHTS).expect("duplicate SAME_RIGHTS"),
        );
        let ro_dup = Arc::new(
            memory
                .duplicate_handle(zx::Rights::VMO_DEFAULT - zx::Rights::WRITE)
                .expect("duplicate read-only"),
        );
        assert_eq!(registry.committed_bytes(), 2 * page);

        std::mem::drop(memory);
        assert_eq!(registry.committed_bytes(), 2 * page);

        let exec_mem = Arc::try_unwrap(ro_dup)
            .expect("unique handle")
            .replace_as_executable(&VMEX_RESOURCE)
            .expect("replace_as_executable");
        assert_eq!(registry.committed_bytes(), 2 * page);

        std::mem::drop(exec_mem);
        assert_eq!(registry.committed_bytes(), 2 * page);

        // CoW child retains the root registration after all parent/duplicated handles drop,
        // without counting its own private CoW writes into root shmem.
        let cow_child = same_dup
            .create_child(zx::VmoChildOptions::SNAPSHOT_MODIFIED, 0, 4 * page)
            .expect("create cow child");
        cow_child.write(&vec![2u8; page as usize], 2 * page).expect("write cow child");
        assert_eq!(registry.committed_bytes(), 2 * page);

        std::mem::drop(same_dup);
        assert_eq!(registry.committed_bytes(), 2 * page);
        std::mem::drop(cow_child);
        assert_eq!(registry.committed_bytes(), 0);

        // Fresh un-duplicated MemoryObject (`info.get().is_none()`) through replace_as_executable.
        let uncached = registry
            .register_memory(MemoryObject::from(zx::Vmo::create(2 * page).expect("create vmo")));
        uncached.write(&vec![3u8; page as usize], 0).expect("write");
        let exec_uncached = uncached.replace_as_executable(&VMEX_RESOURCE).expect("exec");
        assert_eq!(registry.committed_bytes(), page);
        std::mem::drop(exec_uncached);
        assert_eq!(registry.committed_bytes(), 0);
    }

    #[::fuchsia::test]
    fn test_shmem_registry_subsecond_alloc_and_free() {
        let registry = ShmemRegistry::default();
        let page = zx::system_get_page_size() as u64;
        assert_eq!(registry.committed_bytes(), 0);

        let memory = registry
            .register_memory(MemoryObject::from(zx::Vmo::create(4 * page).expect("create vmo")));
        memory.write(&vec![7u8; (3 * page) as usize], 0).expect("write");
        // Must be visible immediately on consecutive calls without waiting for a cache TTL.
        assert_eq!(registry.committed_bytes(), 3 * page);

        std::mem::drop(memory);
        assert_eq!(registry.committed_bytes(), 0);

        // Registering many short-lived objects without calling `committed_bytes()` must compact
        // stale weak entries rather than growing unboundedly.
        for _ in 0..130 {
            let _temp = registry
                .register_memory(MemoryObject::from(zx::Vmo::create(page).expect("create temp")));
        }
        assert!(registry.objects.lock().len() <= 64);
    }

    #[::fuchsia::test]
    fn test_shmem_registry_private_child_retains_parent_until_drop() {
        let registry = ShmemRegistry::default();
        let page = zx::system_get_page_size() as u64;
        let parent = Arc::new(
            registry.register_memory(
                MemoryObject::from(zx::Vmo::create(4 * page).expect("create vmo"))
                    .replace_as_executable(&VMEX_RESOURCE)
                    .expect("exec"),
            ),
        );
        parent.write(&vec![5u8; (2 * page) as usize], 0).expect("write");
        assert_eq!(registry.committed_bytes(), 2 * page);

        let private_child = parent.create_private_child().expect("create_private_child");
        let fork_child = parent
            .clone_memory(zx::Rights::VMO_DEFAULT, MappingOptions::empty())
            .expect("clone_memory");
        std::mem::drop(parent);

        // Dropping the parent handle must not drop its shmem registration while private CoW
        // children still reference its unmodified shared pages.
        assert_eq!(registry.committed_bytes(), 2 * page);
        private_child.write(&vec![9u8; page as usize], 0).expect("cow write private_child");
        fork_child.write(&vec![8u8; page as usize], page).expect("cow write fork_child");
        assert_eq!(registry.committed_bytes(), 2 * page);

        let same_child = private_child
            .duplicate_handle(zx::Rights::SAME_RIGHTS)
            .expect("duplicate private child SAME_RIGHTS");
        let exec_child = private_child.replace_as_executable(&VMEX_RESOURCE).expect("exec child");
        assert_eq!(registry.committed_bytes(), 2 * page);
        std::mem::drop(exec_child);
        assert_eq!(registry.committed_bytes(), 2 * page);

        let nested_child = fork_child.create_private_child().expect("nested private child");
        std::mem::drop(fork_child);
        assert_eq!(registry.committed_bytes(), 2 * page);

        std::mem::drop(nested_child);
        assert_eq!(registry.committed_bytes(), 2 * page);
        std::mem::drop(same_child);
        assert_eq!(registry.committed_bytes(), 0);
    }
}
