// Copyright 2024 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

#![recursion_limit = "512"]

use bitflags::bitflags;
use dm_verity::{
    DmVerityError, DmVerityTargetOptionalParams, DmVerityTargetParams, HashAlgorithm,
    MerkleVerifier,
};
use fuchsia_rcu::{RcuReadScope, RcuWeak};
use linux_uapi::DM_UUID_LEN;
use starnix_core::device::DeviceMode;
use starnix_core::device::kobject::{Device, DeviceMetadata};
use starnix_core::fs::sysfs::{BlockDeviceInfo, build_block_device_directory, get_sysfs};
use starnix_core::mm::memory::MemoryObject;
use starnix_core::mm::{MemoryAccessor, MemoryAccessorExt, ProtectionFlags};
use starnix_core::security;
use starnix_core::task::{CurrentTask, Kernel};
use starnix_core::vfs::buffers::{InputBuffer, VecOutputBuffer};
use starnix_core::vfs::pseudo::stub_bytes_file::StubBytesFile;
use starnix_core::vfs::{
    DirectoryMode, FdNumber, FileHandle, FileObject, FileObjectState, FileOps, FileReleaser,
    FileToken, FsStr, FsString, LookupContext, NamespaceNode, OutputBuffer, fileops_impl_dataless,
    fileops_impl_noop_sync, fileops_impl_seekable, fileops_impl_seekless,
};
use starnix_ext::map_ext::EntryExt;
use starnix_logging::{bug_ref, log_trace, track_stub};
use starnix_sync::{
    DeviceMapperRegistryDevicesLock, DmDeviceStateLock, LockDepGuard, LockDepMutex, LockGuarded,
};
use starnix_syscalls::{SUCCESS, SyscallArg, SyscallResult};
use starnix_uapi::auth::CAP_SYS_ADMIN;
use starnix_uapi::device_id::{DEVICE_MAPPER_MAJOR, DeviceId, LOOP_MAJOR};
use starnix_uapi::errors::{ENOTSUP, Errno};
use starnix_uapi::file_mode::mode;
use starnix_uapi::open_flags::OpenFlags;
use starnix_uapi::user_address::{UserAddress, UserRef};
use starnix_uapi::vfs::ResolveFlags;
use starnix_uapi::{
    DM_ACTIVE_PRESENT_FLAG, DM_BUFFER_FULL_FLAG, DM_DEV_ARM_POLL, DM_DEV_CREATE, DM_DEV_REMOVE,
    DM_DEV_RENAME, DM_DEV_SET_GEOMETRY, DM_DEV_STATUS, DM_DEV_SUSPEND, DM_DEV_WAIT,
    DM_GET_TARGET_VERSION, DM_IMA_MEASUREMENT_FLAG, DM_INACTIVE_PRESENT_FLAG, DM_LIST_DEVICES,
    DM_LIST_VERSIONS, DM_MAX_TYPE_NAME, DM_NAME_LEN, DM_NAME_LIST_FLAG_DOESNT_HAVE_UUID,
    DM_NAME_LIST_FLAG_HAS_UUID, DM_READONLY_FLAG, DM_REMOVE_ALL, DM_STATUS_TABLE_FLAG,
    DM_SUSPEND_FLAG, DM_TABLE_CLEAR, DM_TABLE_DEPS, DM_TABLE_LOAD, DM_TABLE_STATUS, DM_TARGET_MSG,
    DM_UEVENT_GENERATED_FLAG, DM_VERSION, DM_VERSION_MAJOR, DM_VERSION_MINOR,
    DM_VERSION_PATCHLEVEL, errno, error, uapi,
};
use std::cell::RefCell;
use std::collections::btree_map::{BTreeMap, Entry};
use std::marker::PhantomData;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Weak};
use zerocopy::{FromBytes, IntoBytes};

const MAX_DM_DELEGATION_DEPTH: usize = 8;

thread_local! {
    static ACTIVE_DM_DELEGATIONS: RefCell<Vec<usize>> = const { RefCell::new(Vec::new()) };
}

/// Per-thread RAII guard preventing cyclic or overly deep backing-file delegation once
/// `DmDeviceStateLock` has been released (for example, a `loop` -> `dm` -> `loop` cycle formed
/// after `DM_TABLE_LOAD`).
struct DmDelegationGuard {
    device_addr: usize,
    // Keep `!Send + !Sync` so a guard on a thread-local stack cannot cross `.await`.
    _not_send_sync: PhantomData<*const ()>,
}

impl DmDelegationGuard {
    fn enter(device: &DmDevice) -> Result<Self, Errno> {
        let device_addr = std::ptr::from_ref(device) as usize;
        ACTIVE_DM_DELEGATIONS.with(|active| {
            let mut active = active.borrow_mut();
            if active.contains(&device_addr) || active.len() >= MAX_DM_DELEGATION_DEPTH {
                return error!(ELOOP);
            }
            active.push(device_addr);
            Ok(Self { device_addr, _not_send_sync: PhantomData })
        })
    }
}

impl Drop for DmDelegationGuard {
    fn drop(&mut self) {
        let _ = ACTIVE_DM_DELEGATIONS.try_with(|active| {
            let popped = active.borrow_mut().pop();
            debug_assert_eq!(popped, Some(self.device_addr));
        });
    }
}

fn validate_verity_block_device(
    dm_device: &Arc<DmDevice>,
    block_device: &FileHandle,
) -> Result<(), Errno> {
    let mut visited: Vec<FileHandle> = Vec::new();
    let mut dm_depth = 1;
    let mut file = block_device.clone();
    loop {
        if let Some(dm_file) = file.downcast_file::<DmDeviceFile>() {
            if Arc::ptr_eq(&dm_file.device, dm_device) {
                return error!(ELOOP);
            }
            dm_depth += 1;
            if dm_depth > MAX_DM_DELEGATION_DEPTH {
                return error!(ELOOP);
            }
        }
        if visited.iter().any(|existing| Arc::ptr_eq(existing, &file)) {
            return error!(ELOOP);
        }
        let Some(next) = file.ops().backing_file() else {
            break;
        };
        visited.push(file);
        file = next;
    }
    Ok(())
}

const SECTOR_SIZE: u64 = 512;
// Linux dm-verity requires power-of-two block sizes of at least one sector (512 bytes) and
// supports block sizes up to 64 KiB.
const MIN_DM_VERITY_BLOCK_SIZE: u64 = SECTOR_SIZE;
const MAX_DM_VERITY_BLOCK_SIZE: u64 = 64 * 1024;
// Upper bound on `dm_ioctl.data_size` accepted by `DM_TABLE_LOAD` to prevent unbounded allocations.
const MAX_DM_IOCTL_DATA_SIZE: usize = 1024 * 1024;
// Upper bound on the leaf hash layer loaded into kernel memory for dm-verity verification
// (64 MiB covers up to 8 GiB of 4 KiB SHA-256 blocks or 4 GiB of 4 KiB SHA-512 blocks).
const MAX_VERITY_LEAF_NODES_SIZE: usize = 64 * 1024 * 1024;
// Bounded chunk size for verified reads through `DmDeviceFile::read`.
const MAX_DM_READ_CHUNK_SIZE: usize = 1024 * 1024;
// The value of the data_size field in the output dm_ioctl struct when no data is returned as per
// Linux 6.6.15 (the offset of `dm_ioctl.data`).
const DATA_SIZE: u32 = std::mem::offset_of!(uapi::dm_ioctl, data) as u32;
const DM_IOCTL_SIZE: u32 = std::mem::size_of::<uapi::dm_ioctl>() as u32;
const _: () = {
    assert!(std::mem::size_of::<uapi::dm_ioctl>() <= u32::MAX as usize);
};
// Observed version values for the dm-verity target as per Linux 6.6.15.
const DM_VERITY_VERSION_MAJOR: u32 = 1;
const DM_VERITY_VERSION_MINOR: u32 = 9;
const DM_VERITY_VERSION_PATCHLEVEL: u32 = 0;

bitflags! {
    #[derive(Clone, Copy, Debug, Default, PartialEq, Eq, PartialOrd, Ord, Hash)]
    struct DeviceMapperFlags: u32 {
        const ACTIVE_PRESENT = DM_ACTIVE_PRESENT_FLAG;
        const INACTIVE_PRESENT = DM_INACTIVE_PRESENT_FLAG;
        const READONLY = DM_READONLY_FLAG;
        const SUSPEND = DM_SUSPEND_FLAG;
        const UEVENT_GENERATED = DM_UEVENT_GENERATED_FLAG;
        const BUFFER_FULL = DM_BUFFER_FULL_FLAG;
        const STATUS_TABLE = DM_STATUS_TABLE_FLAG;
        const IMA_MEASUREMENT = DM_IMA_MEASUREMENT_FLAG;
        const DM_NAME_LIST_HAS_UUID = DM_NAME_LIST_FLAG_HAS_UUID;
        const DM_NAME_LIST_NO_UUID = DM_NAME_LIST_FLAG_DOESNT_HAVE_UUID;
    }
}

pub fn device_mapper_init(kernel: &Kernel) -> Result<(), Errno> {
    kernel.device_registry.register_major(
        "device-mapper".into(),
        DeviceMode::Block,
        DEVICE_MAPPER_MAJOR,
        get_or_create_dm_device,
    )?;

    let dir_mode = 0o755;
    kernel.device_registry.objects.root.edit(&get_sysfs(kernel), |root| {
        root.subdir("module", dir_mode, |dir| {
            dir.subdir("dm_bufio", dir_mode, |dir| {
                dir.subdir("parameters", dir_mode, |dir| {
                    dir.entry(
                        "max_age_seconds",
                        StubBytesFile::new_node_read_only(
                            bug_ref!("https://fxbug.dev/452096300"),
                            b"",
                        ),
                        mode!(IFREG, 0o644),
                    );
                });
            });
            dir.subdir("dm_verity", dir_mode, |dir| {
                dir.subdir("parameters", dir_mode, |dir| {
                    dir.entry(
                        "prefetch_cluster",
                        StubBytesFile::new_node_read_only(
                            bug_ref!("https://fxbug.dev/322893670"),
                            b"",
                        ),
                        mode!(IFREG, 0o644),
                    );
                });
            });
        });
    });

    Ok(())
}

fn normalize_cstr_array<const N: usize>(raw: [std::ffi::c_char; N]) -> [std::ffi::c_char; N] {
    const { assert!(N > 0) };
    let mut out = [0 as std::ffi::c_char; N];
    let len = raw[..N - 1].iter().position(|&c| c == 0).unwrap_or(N - 1);
    out[..len].copy_from_slice(&raw[..len]);
    out
}

fn is_valid_dm_name(name: &[std::ffi::c_char; DM_NAME_LEN as usize]) -> bool {
    let bytes = name.as_bytes();
    let len = bytes.iter().position(|&b| b == 0).unwrap_or(bytes.len());
    let prefix = &bytes[..len];
    !prefix.is_empty() && !prefix.contains(&b'/') && !matches!(prefix, b"control" | b"." | b"..")
}

#[derive(Debug, Default)]
pub struct DeviceMapperRegistry {
    devices: LockDepMutex<BTreeMap<u32, Arc<DmDevice>>, DeviceMapperRegistryDevicesLock>,
}

impl DeviceMapperRegistry {
    /// Looks up a dm-device based on strictly one of the following: name, uuid, or dev number.
    fn get(&self, io: &uapi::dm_ioctl) -> Result<Arc<DmDevice>, Errno> {
        let name = normalize_cstr_array(io.name);
        let uuid = normalize_cstr_array(io.uuid);
        if name[0] != 0 {
            if uuid[0] != 0 || io.dev > 0 {
                return error!(EINVAL);
            }
            return self.get_by_name(name);
        }
        if uuid[0] != 0 {
            if io.dev > 0 {
                return error!(EINVAL);
            }
            return self.get_by_uuid(uuid);
        }
        let dev = DeviceId::from_bits(io.dev);
        if dev.major() != DEVICE_MAPPER_MAJOR {
            return error!(ENXIO);
        }
        self.devices.lock().get(&dev.minor()).ok_or_else(|| errno!(ENXIO)).cloned()
    }

    fn get_by_name(
        &self,
        name: [std::ffi::c_char; DM_NAME_LEN as usize],
    ) -> Result<Arc<DmDevice>, Errno> {
        let devices = self.devices.lock();
        let entry = devices.iter().find(|(_, device)| {
            let state = device.state.lock();
            state.name == name
        });
        if let Some((_, device)) = entry { Ok(device.clone()) } else { error!(ENXIO) }
    }

    fn get_by_uuid(
        &self,
        uuid: [std::ffi::c_char; DM_UUID_LEN as usize],
    ) -> Result<Arc<DmDevice>, Errno> {
        let devices = self.devices.lock();
        let entry = devices.iter().find(|(_, device)| {
            let state = device.state.lock();
            state.uuid == uuid
        });
        if let Some((_, device)) = entry { Ok(device.clone()) } else { error!(ENXIO) }
    }

    fn get_or_create_by_minor(
        &self,
        current_task: &CurrentTask,
        minor: u32,
    ) -> Result<Arc<DmDevice>, Errno> {
        self.devices
            .lock()
            .entry(minor)
            .or_insert_with_fallible(|| DmDevice::new(current_task, minor))
            .cloned()
    }

    /// Finds a free minor number in the DeviceMapperRegistry, registers a newly initialized
    /// DmDevice under it, and returns both the device handle and initial `dm_ioctl` header.
    fn create(
        &self,
        current_task: &CurrentTask,
        name: [std::ffi::c_char; DM_NAME_LEN as usize],
        uuid: [std::ffi::c_char; DM_UUID_LEN as usize],
    ) -> Result<(Arc<DmDevice>, uapi::dm_ioctl), Errno> {
        let mut devices = self.devices.lock();
        if devices.values().any(|existing| {
            let state = existing.state.lock();
            state.name == name || (uuid[0] != 0 && state.uuid == uuid)
        }) {
            return error!(EBUSY);
        }
        for minor in 0..u32::MAX {
            match devices.entry(minor) {
                Entry::Vacant(e) => {
                    let device = DmDevice::new(current_task, minor)?;
                    let io = {
                        let mut state = device.state.lock();
                        state.set_version();
                        state.set_name(name);
                        state.set_uuid(uuid);
                        state.to_ioctl(device.number, DATA_SIZE, 0, DeviceMapperFlags::empty())
                    };
                    e.insert(device.clone());
                    return Ok((device, io));
                }
                Entry::Occupied(_) => {}
            }
        }
        error!(ENODEV)
    }

    /// Removes `device` from both the Device and DeviceMapper registries and returns the
    /// resulting `dm_ioctl` state for `DM_DEV_REMOVE`.
    fn remove(
        &self,
        current_task: &CurrentTask,
        device: &Arc<DmDevice>,
    ) -> Result<uapi::dm_ioctl, Errno> {
        let minor = device.number.minor();
        let mut devices = self.devices.lock();
        if !matches!(devices.get(&minor), Some(existing) if Arc::ptr_eq(existing, device)) {
            return error!(ENXIO);
        }
        let (k_device, io) = {
            let mut state = device.state.lock();
            if state.open_count > 0 {
                return error!(ENOTSUP);
            }
            let k_device = state.k_device.take().ok_or_else(|| errno!(EINVAL))?;
            devices.remove(&minor);
            device.remove_active_table(&mut state);
            let io =
                state.to_ioctl(device.number, DATA_SIZE, 0, DeviceMapperFlags::UEVENT_GENERATED);
            // Clear `inactive_table` after `to_ioctl` so the removal response intentionally
            // preserves `DM_INACTIVE_PRESENT_FLAG` (matching observable Linux behavior).
            state.inactive_table = None;
            (k_device, io)
        };
        current_task.kernel().device_registry.remove_device(current_task, k_device);
        Ok(io)
    }
}
#[derive(Debug, Default)]
pub struct DmDevice {
    number: DeviceId,
    state: LockDepMutex<DmDeviceState, DmDeviceStateLock>,
    active_verity_backing_file: LockGuarded<RcuWeak<FileReleaser>, DmDeviceState>,
}

impl DmDevice {
    fn new(current_task: &CurrentTask, minor: u32) -> Result<Arc<Self>, Errno> {
        let kernel = current_task.kernel();
        let registry = &kernel.device_registry;
        let dm_device_name = FsString::from(format!("dm-{minor}"));
        let block_class = registry.objects.block_class();
        let device = Arc::new(Self {
            number: DeviceId::new(DEVICE_MAPPER_MAJOR, minor),
            ..Default::default()
        });
        let device_weak = Arc::<DmDevice>::downgrade(&device);
        let k_device = registry.add_major_device(
            current_task.kernel(),
            dm_device_name.as_ref(),
            DeviceMetadata::new(
                dm_device_name.clone(),
                DeviceId::new(DEVICE_MAPPER_MAJOR, minor),
                DeviceMode::Block,
            )
            .with_devtype("disk"),
            /* parent = */ None,
            block_class,
            |device, dir| build_block_device_directory(device, device_weak, dir),
        )?;
        {
            let mut state = device.state.lock();
            state.set_k_device(k_device);
        }
        Ok(device)
    }

    fn create_file_ops(self: &Arc<Self>) -> Box<dyn FileOps> {
        let mut state = self.state.lock();
        state.open_count += 1;
        Box::new(DmDeviceFile { device: self.clone() })
    }

    fn sync_active_verity_backing_file(&self, state: &LockDepGuard<'_, DmDeviceState>) {
        let backing =
            state.active_verity_block_device().ok().map(Arc::downgrade).unwrap_or_else(Weak::new);
        self.active_verity_backing_file.write(state).update(backing);
    }

    fn suspend(&self, state: &mut LockDepGuard<'_, DmDeviceState>) {
        state.suspended = true;
        self.sync_active_verity_backing_file(state);
    }

    fn resume(&self, state: &mut LockDepGuard<'_, DmDeviceState>) {
        // Keep the displaced table alive until after `sync_active_verity_backing_file` updates
        // the RCU weak reference so readers never observe a newly expired pointer before the
        // replacement reference is published.
        let _old_table = if let Some(inactive_table) = state.inactive_table.take() {
            state.active_table.replace(inactive_table)
        } else {
            None
        };
        state.suspended = false;
        self.sync_active_verity_backing_file(state);
    }

    fn remove_active_table(&self, state: &mut LockDepGuard<'_, DmDeviceState>) {
        // Keep the removed table alive until after `sync_active_verity_backing_file` clears the
        // RCU weak reference.
        let _old_table = state.active_table.take();
        state.suspended = false;
        self.sync_active_verity_backing_file(state);
    }

    fn active_verity_block_device(&self) -> Result<FileHandle, Errno> {
        let state = self.state.lock();
        match state.active_verity_block_device() {
            Ok(block_device) => Ok(block_device.clone()),
            Err(e) => {
                if state.suspended {
                    track_stub!(
                        TODO("https://fxbug.dev/338241090"),
                        "Defer io for suspended devices."
                    );
                } else if e == ENOTSUP {
                    track_stub!(
                        TODO("https://fxbug.dev/339701082"),
                        "Support pager-backed vmos for multiple targets."
                    );
                }
                Err(e)
            }
        }
    }
}

impl BlockDeviceInfo for DmDevice {
    fn size(&self) -> Result<usize, Errno> {
        let state = self.state.lock();
        if !state.suspended {
            if let Some(active_table) = &state.active_table {
                Ok(active_table.size())
            } else {
                Ok(0)
            }
        } else {
            Ok(0)
        }
    }
}
struct DmDeviceFile {
    device: Arc<DmDevice>,
}

fn read_verity_chunk(
    current_task: &CurrentTask,
    block_device: &FileHandle,
    verifier: &MerkleVerifier,
    corrupted: &AtomicBool,
    block_size: usize,
    chunk_offset: usize,
    buffer: &mut VecOutputBuffer,
    data: &mut dyn OutputBuffer,
) -> Result<usize, Errno> {
    while buffer.available() > 0 {
        let read_offset =
            chunk_offset.checked_add(buffer.data().len()).ok_or_else(|| errno!(EINVAL))?;
        let read = block_device.ops().read(block_device, current_task, read_offset, buffer)?;
        if read == 0 {
            break;
        }
    }
    let chunk = buffer.data();
    if chunk.is_empty() {
        return Ok(0);
    }
    if !chunk.len().is_multiple_of(block_size) {
        return error!(EINVAL);
    }
    if verifier.verify(chunk_offset, chunk).is_err() {
        corrupted.store(true, Ordering::Relaxed);
        return error!(EINVAL);
    }
    data.write_all(chunk)
}

fn read_verity_chunks(
    current_task: &CurrentTask,
    block_device: &FileHandle,
    verifier: &MerkleVerifier,
    corrupted: &AtomicBool,
    base_offset: usize,
    to_read: usize,
    block_size: usize,
    data: &mut dyn OutputBuffer,
) -> Result<usize, Errno> {
    let chunk_cap = std::cmp::max(block_size, (MAX_DM_READ_CHUNK_SIZE / block_size) * block_size);
    let mut total_read = 0usize;
    let mut buffer = VecOutputBuffer::new(std::cmp::min(to_read, chunk_cap));
    while total_read < to_read {
        let Some(chunk_offset) = base_offset.checked_add(total_read) else {
            return if total_read > 0 { Ok(total_read) } else { error!(EINVAL) };
        };
        let remaining = to_read - total_read;
        let chunk_len = std::cmp::min(remaining, chunk_cap);
        buffer.reset();
        if buffer.available() > chunk_len {
            buffer = VecOutputBuffer::new(chunk_len);
        }
        match read_verity_chunk(
            current_task,
            block_device,
            verifier,
            corrupted,
            block_size,
            chunk_offset,
            &mut buffer,
            data,
        ) {
            Ok(0) => break,
            Ok(written) => {
                total_read += written;
                if written < chunk_len {
                    break;
                }
            }
            Err(_) if total_read > 0 => return Ok(total_read),
            Err(e) => return Err(e),
        }
    }
    Ok(total_read)
}

impl FileOps for DmDeviceFile {
    fileops_impl_seekable!();

    // Writes aren't supported for these files, no need to sync the data.
    fileops_impl_noop_sync!();

    fn backing_file(&self) -> Option<FileHandle> {
        // Note: Unlike FUSE passthrough (which transitions monotonically `Some -> None`),
        // `active_verity_backing_file` can transition `None -> Some` or `Some(A) -> Some(B)` on
        // `DM_DEV_SUSPEND` resume. `FileObject::can_map_executable()` and `default_mmap()`
        // currently snapshot `backing_files()` once up front, so a concurrent resume between that
        // snapshot and `ops().can_map_executable()` / `ops().get_memory()` can observe a stale
        // snapshot (`get_memory()` still validates the live backing file on delegation).
        // Re-validating non-monotonic `backing_file()` transitions in `FileObject` is left for a
        // follow-up in `FileObject`.
        self.device.active_verity_backing_file.upgrade()
    }

    fn can_map_executable(&self) -> bool {
        // Capability checks across backing chains are performed iteratively by
        // `FileObject::can_map_executable()` via `backing_files()` (see the non-monotonic resume
        // note on `backing_file()` above).
        self.device.active_verity_backing_file.strong_count(&RcuReadScope::new()) > 0
    }

    fn write(
        &self,
        _file: &FileObject,
        _current_task: &CurrentTask,
        _offset: usize,
        _data: &mut dyn InputBuffer,
    ) -> Result<usize, Errno> {
        error!(ENOTSUP)
    }

    fn read(
        &self,
        _file: &FileObject,
        current_task: &CurrentTask,
        offset: usize,
        data: &mut dyn OutputBuffer,
    ) -> Result<usize, Errno> {
        let _guard = DmDelegationGuard::enter(&self.device)?;
        let (block_device, verifier, corrupted, base_offset, to_read, block_size) = {
            let state = self.device.state.lock();
            if state.suspended {
                track_stub!(TODO("https://fxbug.dev/338241090"), "Defer io for suspended devices.");
                return Ok(0);
            }
            let Some(active_table) = &state.active_table else {
                return Ok(0);
            };
            if active_table.targets.is_empty() {
                return error!(EINVAL);
            }
            if active_table.targets.len() > 1 {
                track_stub!(
                    TODO("https://fxbug.dev/339701082"),
                    "Support reads for multiple targets."
                );
                return error!(ENOTSUP);
            }
            let target = &active_table.targets[0];
            match &target.target_type {
                TargetType::Error => {
                    let start = u128::from(target.sector_start) * u128::from(SECTOR_SIZE);
                    let end = start + u128::from(target.length) * u128::from(SECTOR_SIZE);
                    let offset_u128 = offset as u128;
                    if offset_u128 < start || offset_u128 >= end || data.available() == 0 {
                        return Ok(0);
                    }
                    return error!(EIO);
                }
                TargetType::Verity(verity_target) => {
                    let start = target
                        .sector_start
                        .checked_mul(SECTOR_SIZE)
                        .and_then(|v| usize::try_from(v).ok())
                        .ok_or_else(|| errno!(EINVAL))?;
                    let size = target
                        .length
                        .checked_mul(SECTOR_SIZE)
                        .and_then(|v| usize::try_from(v).ok())
                        .ok_or_else(|| errno!(EINVAL))?;
                    let end = start.checked_add(size).ok_or_else(|| errno!(EINVAL))?;
                    if offset < start || offset >= end || data.available() == 0 {
                        return Ok(0);
                    }
                    let to_read = std::cmp::min(data.available(), end - offset);
                    let block_size = usize::try_from(verity_target.params.hash_block_size)
                        .map_err(|_| errno!(EINVAL))?;
                    let base_offset = offset - start;
                    if block_size == 0
                        || !to_read.is_multiple_of(block_size)
                        || !base_offset.is_multiple_of(block_size)
                    {
                        return error!(EINVAL);
                    }
                    (
                        verity_target.block_device.clone(),
                        Arc::clone(&verity_target.verifier),
                        Arc::clone(&verity_target.corrupted),
                        base_offset,
                        to_read,
                        block_size,
                    )
                }
            }
        };

        read_verity_chunks(
            current_task,
            &block_device,
            &verifier,
            &corrupted,
            base_offset,
            to_read,
            block_size,
            data,
        )
    }

    fn get_memory(
        &self,
        _file: &FileObject,
        current_task: &CurrentTask,
        length: Option<usize>,
        prot: ProtectionFlags,
    ) -> Result<Arc<MemoryObject>, Errno> {
        let _guard = DmDelegationGuard::enter(&self.device)?;
        self.device.active_verity_block_device()?.get_memory(current_task, length, prot)
    }

    fn get_file_token(
        &self,
        _file: &FileObject,
        current_task: &CurrentTask,
    ) -> Result<FileToken, Errno> {
        let _guard = DmDelegationGuard::enter(&self.device)?;
        // `get_file_token` only succeeds when `block_device` is backed by a Fuchsia
        // package blob (`RemoteBundle` / `VmoBlob` in `pkg-cache`), which is already
        // cryptographically verified at page-in time against the Fuchsia blob's Merkle
        // tree by `BlobPagerAndVerifier` before any child VMO pages are supplied.
        // Furthermore, `VerityTarget::create_and_verify` has already verified the
        // dm-verity root digest and leaf hashes during `DM_TABLE_LOAD`.
        self.device.active_verity_block_device()?.get_file_token(current_task)
    }

    fn ioctl(
        &self,
        _file: &FileObject,
        current_task: &CurrentTask,
        request: u32,
        arg: SyscallArg,
    ) -> Result<SyscallResult, Errno> {
        let _guard = DmDelegationGuard::enter(&self.device)?;
        let block_device = self.device.state.lock().active_verity_block_device().ok().cloned();
        if let Some(block_device) = block_device {
            return block_device.ops().ioctl(&block_device, current_task, request, arg);
        }

        error!(ENOTTY)
    }

    fn close(self: Box<Self>, _file: &FileObjectState, _current_task: &CurrentTask) {
        let mut state = self.device.state.lock();
        state.open_count = state.open_count.saturating_sub(1);
    }
}
#[derive(Debug)]
struct DmDeviceState {
    version: [u32; 3],
    open_count: u64,
    name: [std::ffi::c_char; 128],
    uuid: [std::ffi::c_char; 129],
    active_table: Option<DmDeviceTable>,
    inactive_table: Option<DmDeviceTable>,
    suspended: bool,
    k_device: Option<Device>,
}

impl Default for DmDeviceState {
    fn default() -> Self {
        DmDeviceState {
            version: [0; 3],
            name: [0 as std::ffi::c_char; 128],
            uuid: [0 as std::ffi::c_char; 129],
            open_count: 0,
            active_table: None,
            inactive_table: None,
            suspended: false,
            k_device: None,
        }
    }
}

impl DmDeviceState {
    fn active_verity_block_device(&self) -> Result<&FileHandle, Errno> {
        if self.suspended {
            return error!(EINVAL);
        }
        let Some(active_table) = &self.active_table else {
            return error!(EINVAL);
        };
        if active_table.targets.is_empty() {
            return error!(EINVAL);
        }
        if active_table.targets.len() > 1 {
            return error!(ENOTSUP);
        }
        match &active_table.targets[0].target_type {
            TargetType::Verity(verity_target) => Ok(&verity_target.block_device),
            TargetType::Error => error!(EIO),
        }
    }

    fn set_version(&mut self) {
        self.version = [DM_VERSION_MAJOR, DM_VERSION_MINOR, DM_VERSION_PATCHLEVEL];
    }

    fn set_name(&mut self, name: [std::ffi::c_char; 128]) {
        self.name = name;
    }

    fn set_uuid(&mut self, uuid: [std::ffi::c_char; 129]) {
        self.uuid = uuid;
    }

    fn set_inactive_table(&mut self, inactive_table: DmDeviceTable) {
        self.inactive_table = Some(inactive_table);
    }

    fn get_target_count(&self) -> u32 {
        self.active_table.as_ref().map(|table| table.targets.len() as u32).unwrap_or(0)
    }

    fn get_flags(&self) -> DeviceMapperFlags {
        let mut flags = DeviceMapperFlags::empty();
        if let Some(active_table) = &self.active_table {
            flags |= DeviceMapperFlags::ACTIVE_PRESENT;
            if active_table.readonly {
                flags |= DeviceMapperFlags::READONLY;
            }
        }
        if let Some(_) = &self.inactive_table {
            flags |= DeviceMapperFlags::INACTIVE_PRESENT;
        }
        if self.suspended {
            flags |= DeviceMapperFlags::SUSPEND;
        }
        flags
    }

    fn set_k_device(&mut self, k_device: Device) {
        self.k_device = Some(k_device);
    }

    fn to_ioctl(
        &self,
        dev: DeviceId,
        data_size: u32,
        data_start: u32,
        extra_flags: DeviceMapperFlags,
    ) -> uapi::dm_ioctl {
        uapi::dm_ioctl {
            name: self.name,
            version: self.version,
            uuid: self.uuid,
            dev: dev.bits(),
            data_size,
            data_start,
            flags: (self.get_flags() | extra_flags).bits(),
            target_count: self.get_target_count(),
            ..Default::default()
        }
    }
}

fn copy_cstr_to_char_array<const N: usize>(cstr: &std::ffi::CStr) -> [std::ffi::c_char; N] {
    debug_assert!(cstr.to_bytes_with_nul().len() <= N);
    let mut out = [0 as std::ffi::c_char; N];
    for (dst, &byte) in out.iter_mut().zip(cstr.to_bytes_with_nul()) {
        *dst = byte as std::ffi::c_char;
    }
    out
}
#[derive(Debug, Clone)]
struct DmDeviceTarget {
    sector_start: u64,
    length: u64,
    status: i32,
    name: [std::ffi::c_char; DM_MAX_TYPE_NAME as usize],
    target_type: TargetType,
}

#[derive(Debug, Default, Clone)]
pub struct DmDeviceTable {
    targets: Vec<DmDeviceTarget>,
    readonly: bool,
}

impl DmDeviceTable {
    fn size(&self) -> usize {
        let mut size: usize = 0;
        for target in &self.targets {
            let target_bytes = (target.length as u128).saturating_mul(SECTOR_SIZE as u128);
            let target_size = usize::try_from(target_bytes).unwrap_or(usize::MAX);
            size = size.saturating_add(target_size);
        }
        size
    }
}

struct DeviceMapper {
    registry: Arc<DeviceMapperRegistry>,
}

impl DeviceMapper {
    pub fn new(registry: Arc<DeviceMapperRegistry>) -> Self {
        Self { registry: registry }
    }

    fn collect_device_list_payload(&self, space_for_data: usize) -> Result<Option<Vec<u8>>, Errno> {
        const DM_NAME_LIST_NAME_OFFSET: usize = std::mem::offset_of!(uapi::dm_name_list, name);
        let mut payload = Vec::new();
        let devices = self.registry.devices.lock();
        let num_devices = devices.len();
        for (idx, device) in devices.values().enumerate() {
            let state = device.state.lock();
            let name_c_str = std::ffi::CStr::from_bytes_until_nul(state.name.as_bytes())
                .map_err(|_| errno!(EINVAL))?;
            let name_with_nul = name_c_str.to_bytes_with_nul();
            // Reserve 8 bytes for event_nr and flags after the aligned name.
            let entry_len =
                (DM_NAME_LIST_NAME_OFFSET + name_with_nul.len()).next_multiple_of(8) + 8;
            if payload.len().checked_add(entry_len).is_none_or(|end| end > space_for_data) {
                return Ok(None);
            }
            let next = if idx + 1 == num_devices {
                0
            } else {
                u32::try_from(entry_len).map_err(|_| errno!(EINVAL))?
            };
            let header =
                uapi::dm_name_list { dev: device.number.bits(), next, ..Default::default() };
            let entry_start = payload.len();
            payload.resize(entry_start + entry_len, 0);
            payload[entry_start..entry_start + DM_NAME_LIST_NAME_OFFSET]
                .copy_from_slice(&header.as_bytes()[..DM_NAME_LIST_NAME_OFFSET]);
            payload[entry_start + DM_NAME_LIST_NAME_OFFSET
                ..entry_start + DM_NAME_LIST_NAME_OFFSET + name_with_nul.len()]
                .copy_from_slice(name_with_nul);
        }
        Ok(Some(payload))
    }

    fn list_devices(
        &self,
        current_task: &CurrentTask,
        user_info: UserRef<uapi::dm_ioctl>,
        info: &uapi::dm_ioctl,
        flags: DeviceMapperFlags,
    ) -> Result<SyscallResult, Errno> {
        if flags.contains(DeviceMapperFlags::DM_NAME_LIST_HAS_UUID)
            || flags.contains(DeviceMapperFlags::DM_NAME_LIST_NO_UUID)
        {
            return error!(ENOTSUP);
        }
        // Require `data_size >= DM_IOCTL_SIZE` via `checked_sub` so `DM_LIST_DEVICES` sets
        // `DM_BUFFER_FULL_FLAG` even when empty (never reporting `data_size < data_start` without
        // `DM_BUFFER_FULL_FLAG`), unlike `DM_TABLE_STATUS` which uses `saturating_sub` and returns
        // `DATA_SIZE` cleanly on an inactive table.
        let maybe_payload = if let Some(space_for_data) =
            (info.data_size as usize).checked_sub(DM_IOCTL_SIZE as usize)
        {
            self.collect_device_list_payload(space_for_data)?
        } else {
            None
        };
        let (payload, data_size, out_flags) = if let Some(payload) = maybe_payload {
            let out_data_size = DM_IOCTL_SIZE
                .checked_add(u32::try_from(payload.len()).map_err(|_| errno!(EINVAL))?)
                .ok_or_else(|| errno!(EINVAL))?;
            (payload, out_data_size, 0)
        } else {
            (Vec::new(), DATA_SIZE, DeviceMapperFlags::BUFFER_FULL.bits())
        };
        // Populate `version` in all responses (including `DM_BUFFER_FULL_FLAG` overflow) so
        // callers can reuse the returned header directly on retry.
        let i = uapi::dm_ioctl {
            version: [DM_VERSION_MAJOR, DM_VERSION_MINOR, DM_VERSION_PATCHLEVEL],
            data_size,
            data_start: DM_IOCTL_SIZE,
            flags: out_flags,
            ..Default::default()
        };
        write_dm_ioctl_response(current_task, user_info, "DM_LIST_DEVICES", &payload, &i)
    }

    fn list_versions(
        &self,
        current_task: &CurrentTask,
        user_info: UserRef<uapi::dm_ioctl>,
        info: &uapi::dm_ioctl,
    ) -> Result<SyscallResult, Errno> {
        const DM_TARGET_VERSIONS_SIZE: usize = std::mem::size_of::<uapi::dm_target_versions>();
        const VERITY_VERSION_NAME: &[u8] = b"verity\0";
        const VERITY_VERSION_ENTRY_SIZE: usize =
            (DM_TARGET_VERSIONS_SIZE + VERITY_VERSION_NAME.len()).next_multiple_of(8);
        const VERITY_VERSION_TOTAL_SIZE: u32 = DM_IOCTL_SIZE + VERITY_VERSION_ENTRY_SIZE as u32;
        const {
            assert!(matches!(
                (DM_IOCTL_SIZE as usize).checked_add(VERITY_VERSION_ENTRY_SIZE),
                Some(n) if n <= u32::MAX as usize
            ));
        }
        let space_for_data = (info.data_size as usize).saturating_sub(DM_IOCTL_SIZE as usize);
        let version_entry;
        let (payload, data_size, out_flags): (&[u8], u32, u32) =
            if space_for_data < VERITY_VERSION_ENTRY_SIZE {
                (&[], DATA_SIZE, DeviceMapperFlags::BUFFER_FULL.bits())
            } else {
                let target_versions = uapi::dm_target_versions {
                    next: 0,
                    version: [
                        DM_VERITY_VERSION_MAJOR,
                        DM_VERITY_VERSION_MINOR,
                        DM_VERITY_VERSION_PATCHLEVEL,
                    ],
                    ..Default::default()
                };
                let mut entry = [0u8; VERITY_VERSION_ENTRY_SIZE];
                entry[..DM_TARGET_VERSIONS_SIZE].copy_from_slice(target_versions.as_bytes());
                entry[DM_TARGET_VERSIONS_SIZE..DM_TARGET_VERSIONS_SIZE + VERITY_VERSION_NAME.len()]
                    .copy_from_slice(VERITY_VERSION_NAME);
                version_entry = entry;
                (&version_entry, VERITY_VERSION_TOTAL_SIZE, 0)
            };
        // Populate `version` in all responses (including `DM_BUFFER_FULL_FLAG` overflow) so
        // callers can reuse the returned header directly on retry.
        let i = uapi::dm_ioctl {
            version: [DM_VERSION_MAJOR, DM_VERSION_MINOR, DM_VERSION_PATCHLEVEL],
            data_size,
            data_start: DM_IOCTL_SIZE,
            flags: out_flags,
            ..Default::default()
        };
        write_dm_ioctl_response(current_task, user_info, "DM_LIST_VERSIONS", payload, &i)
    }

    fn table_status(
        &self,
        current_task: &CurrentTask,
        user_info: UserRef<uapi::dm_ioctl>,
        info: &uapi::dm_ioctl,
        flags: DeviceMapperFlags,
    ) -> Result<SyscallResult, Errno> {
        let space_for_data = (info.data_size as usize).saturating_sub(DM_IOCTL_SIZE as usize);
        let dm_device = self.registry.get(info)?;
        let (payload, i) = {
            let state = dm_device.state.lock();
            if state.k_device.is_none() {
                return error!(ENXIO);
            }
            let (payload, total_size, out_flags) = if let Some(active_table) = &state.active_table {
                build_table_status_payload(active_table, flags, space_for_data)?
            } else {
                (Vec::new(), DATA_SIZE, DeviceMapperFlags::empty())
            };
            let i = state.to_ioctl(dm_device.number, total_size, DM_IOCTL_SIZE, out_flags);
            (payload, i)
        };
        write_dm_ioctl_response(current_task, user_info, "DM_TABLE_STATUS", &payload, &i)
    }
}

fn encode_target_status_payload(
    target: &TargetType,
    flags: DeviceMapperFlags,
) -> Result<std::borrow::Cow<'static, [u8]>, Errno> {
    match target {
        TargetType::Error => Ok(std::borrow::Cow::Borrowed(b"\0")),
        TargetType::Verity(args) if flags.contains(DeviceMapperFlags::STATUS_TABLE) => {
            let param_cstring =
                std::ffi::CString::new(args.parameter_string()).map_err(|_| errno!(EINVAL))?;
            Ok(std::borrow::Cow::Owned(param_cstring.into_bytes_with_nul()))
        }
        TargetType::Verity(args) => {
            Ok(std::borrow::Cow::Borrowed(if args.corrupted.load(Ordering::Relaxed) {
                b"C\0"
            } else {
                b"V\0"
            }))
        }
    }
}

fn build_table_status_payload(
    active_table: &DmDeviceTable,
    flags: DeviceMapperFlags,
    space_for_data: usize,
) -> Result<(Vec<u8>, u32, DeviceMapperFlags), Errno> {
    if !flags.contains(DeviceMapperFlags::STATUS_TABLE)
        && flags.contains(DeviceMapperFlags::IMA_MEASUREMENT)
    {
        // Linux 6.6.15 does not currently support IMA for dm-verity.
        return error!(ENOTSUP);
    }
    let mut payload = Vec::new();
    let mut unpadded_payload_len = 0usize;
    let num_targets = active_table.targets.len();
    let spec_size = std::mem::size_of::<uapi::dm_target_spec>();
    for (idx, target) in active_table.targets.iter().enumerate() {
        let is_last = idx + 1 == num_targets;
        let raw_payload = encode_target_status_payload(&target.target_type, flags)?;
        let unpadded_len = raw_payload.len();
        let padded_len = unpadded_len.next_multiple_of(8);
        let base_end = payload.len().checked_add(spec_size).ok_or_else(|| errno!(EINVAL))?;
        let unpadded_end = base_end.checked_add(unpadded_len).ok_or_else(|| errno!(EINVAL))?;
        let padded_end = base_end.checked_add(padded_len).ok_or_else(|| errno!(EINVAL))?;
        // Non-final targets require 8-byte alignment so the following `dm_target_spec` is
        // 8-byte aligned; the final target only needs its unpadded payload to fit (allowing an
        // unpadded final-target fit, which diverges from Linux). Unlike `dm_name_list.next`
        // (which is a 0-terminated per-entry relative offset), `dm_target_spec.next` is a
        // cumulative byte offset from `data_start`.
        let min_end = if is_last { unpadded_end } else { padded_end };
        if min_end > space_for_data {
            return Ok((Vec::new(), DATA_SIZE, DeviceMapperFlags::BUFFER_FULL));
        }
        let next_total =
            if !is_last || padded_end <= space_for_data { padded_end } else { unpadded_end };
        unpadded_payload_len = unpadded_end;
        let next = u32::try_from(next_total).map_err(|_| errno!(EINVAL))?;
        let target_spec = uapi::dm_target_spec {
            sector_start: target.sector_start,
            length: target.length,
            status: target.status,
            target_type: target.name,
            next,
        };
        let entry_start = payload.len();
        payload.resize(next_total, 0);
        payload[entry_start..entry_start + spec_size].copy_from_slice(target_spec.as_bytes());
        payload[entry_start + spec_size..entry_start + spec_size + unpadded_len]
            .copy_from_slice(&raw_payload);
    }
    // Linux removes the size of the data padding when calculating the data size field returned.
    let total_size = if payload.is_empty() {
        DATA_SIZE
    } else {
        let unpadded = unpadded_payload_len
            .checked_add(DM_IOCTL_SIZE as usize)
            .ok_or_else(|| errno!(EINVAL))?;
        u32::try_from(unpadded).map_err(|_| errno!(EINVAL))?
    };
    Ok((payload, total_size, DeviceMapperFlags::empty()))
}

#[derive(Debug, Clone)]
enum TargetType {
    Verity(Box<VerityTarget>),
    Error,
}

#[derive(Debug, Clone)]
struct VerityTarget {
    verifier: Arc<MerkleVerifier>,
    params: DmVerityTargetParams,
    block_device: FileHandle,
    corrupted: Arc<AtomicBool>,
}

impl VerityTarget {
    fn create_and_verify(
        params: DmVerityTargetParams,
        block_device: FileHandle,
        leaf_hashes: Box<[u8]>,
    ) -> Result<Self, Errno> {
        let verifier = dm_verity::create_verifier(&params, leaf_hashes).map_err(|e| match &e {
            DmVerityError::RootHashMismatch => {
                starnix_logging::log_warn!(
                    "Merkle tree root hash mismatch. Expected: {}",
                    hex::encode(&params.root_digest)
                );
                errno!(EINVAL)
            }
            DmVerityError::UnsupportedAlgorithm(algorithm) => {
                starnix_logging::log_warn!(
                    "dm-verity verifier creation failed for unsupported algorithm: {}",
                    algorithm
                );
                errno!(ENOTSUP)
            }
            _ => {
                starnix_logging::log_warn!("dm-verity verifier creation failed: {:?}", e);
                errno!(EINVAL)
            }
        })?;
        Ok(Self {
            verifier: Arc::new(verifier),
            params,
            block_device,
            corrupted: Arc::new(AtomicBool::new(false)),
        })
    }

    fn parameter_string(&self) -> String {
        let params = &self.params;
        let salt = if params.salt.is_empty() { "-".to_string() } else { hex::encode(&params.salt) };
        let base_string = format!(
            "{} {} {} {} {} {} {} {} {} {}",
            params.version,
            params.block_device_path,
            params.hash_device_path,
            params.data_block_size,
            params.hash_block_size,
            params.num_data_blocks,
            params.hash_start_block,
            params.hash_algorithm.as_str(),
            hex::encode(&params.root_digest),
            salt
        );
        let mut optional_arg_count = 0;
        let mut optional_string = String::new();
        if params.optional_params.ignore_zero_blocks {
            optional_arg_count += 1;
            optional_string.push_str(" ignore_zero_blocks");
        }
        if params.optional_params.restart_on_corruption {
            optional_arg_count += 1;
            optional_string.push_str(" restart_on_corruption");
        }
        if optional_arg_count > 0 {
            format!("{base_string} {optional_arg_count}{optional_string}")
        } else {
            base_string
        }
    }
}

// Parses an unsigned decimal integer strictly from ASCII digits. Rust's `str::parse::<T>()`
// accepts a leading `'+'` on unsigned integer types, which dm-verity table parameters reject.
fn parse_decimal<T: std::str::FromStr>(s: &str) -> Result<T, Errno> {
    if s.is_empty() || !s.bytes().all(|b| b.is_ascii_digit()) {
        return error!(EINVAL);
    }
    s.parse::<T>().map_err(|_| errno!(EINVAL))
}

fn validate_verity_block_sizes(
    data_block_size: u64,
    hash_block_size: u64,
    hash_size: u64,
) -> Result<(), Errno> {
    for block_size in [data_block_size, hash_block_size] {
        if !block_size.is_power_of_two()
            || !(MIN_DM_VERITY_BLOCK_SIZE..=MAX_DM_VERITY_BLOCK_SIZE).contains(&block_size)
        {
            return error!(EINVAL);
        }
    }
    if hash_size == 0 || hash_block_size / hash_size < 2 || hash_block_size % hash_size != 0 {
        return error!(EINVAL);
    }
    if data_block_size != hash_block_size {
        track_stub!(
            TODO("https://fxbug.dev/598042860"),
            "dm-verity unequal data and hash block sizes"
        );
        return error!(ENOTSUP);
    }
    Ok(())
}

fn open_block_device_path(
    current_task: &CurrentTask,
    path: &FsStr,
    expected_dev_id: Option<DeviceId>,
) -> Result<(DeviceId, FileHandle), Errno> {
    let (dir, rel_path) =
        current_task.resolve_dir_fd(FdNumber::AT_FDCWD, path, ResolveFlags::empty())?;
    let mut context = LookupContext::default();
    context.update_for_path(rel_path);
    let node = current_task.lookup_path(&mut context, dir, rel_path)?;
    if !node.entry.node.is_dir() && context.directory_mode == DirectoryMode::MustBeDirectory {
        return error!(ENOTDIR);
    }
    let dev_id = {
        let info = node.entry.node.info();
        if !info.mode.is_blk() {
            return error!(ENOTBLK);
        }
        if let Some(expected) = expected_dev_id {
            if info.rdev != expected {
                return error!(ENODEV);
            }
        }
        info.rdev
    };
    let dev =
        node.open(current_task, OpenFlags::RDONLY | OpenFlags::NONBLOCK | OpenFlags::LARGEFILE)?;
    security::file_open(current_task, &dev)?;
    Ok((dev_id, dev))
}

// Opens the block device identified by `device_path`, formatted as either a device path
// (for example `/dev/loop0` or `/dev/block/loop0`) or `MAJOR:MINOR`.
fn open_device(
    current_task: &CurrentTask,
    device_path: &str,
) -> Result<(DeviceId, FileHandle), Errno> {
    if device_path.is_empty() {
        return error!(EINVAL);
    }
    if !device_path.contains('/') {
        if let Some((major_str, minor_str)) = device_path.split_once(':') {
            let major: u32 = parse_decimal(major_str)?;
            let minor: u32 = parse_decimal(minor_str)?;
            let (primary_path, fallback_path) = match major {
                LOOP_MAJOR => (format!("/dev/loop{minor}"), format!("/dev/block/loop{minor}")),
                DEVICE_MAPPER_MAJOR => {
                    (format!("/dev/dm-{minor}"), format!("/dev/block/dm-{minor}"))
                }
                _ => return error!(ENODEV),
            };
            let expected_dev_id = DeviceId::new(major, minor);
            return open_block_device_path(
                current_task,
                primary_path.as_str().into(),
                Some(expected_dev_id),
            )
            .or_else(|e| {
                if e == errno!(ENOENT) {
                    open_block_device_path(
                        current_task,
                        fallback_path.as_str().into(),
                        Some(expected_dev_id),
                    )
                } else {
                    Err(e)
                }
            });
        }
    }
    open_block_device_path(current_task, device_path.into(), None)
}

fn size_of_merkle_tree_preceding_leaf_nodes(
    leaf_nodes_size: u64,
    hash_size: u64,
    hash_block_size: u64,
) -> Result<u64, Errno> {
    if hash_size == 0 || !hash_block_size.is_power_of_two() {
        return error!(EINVAL);
    }
    let hashes_per_block = hash_block_size / hash_size;
    if hashes_per_block < 2 || hash_block_size % hash_size != 0 {
        return error!(EINVAL);
    }
    let mut total_size: u64 = 0;
    let mut data_size = leaf_nodes_size;
    while data_size > hash_block_size {
        let num_hashes = data_size.div_ceil(hash_block_size);
        let hash_blocks = num_hashes.div_ceil(hashes_per_block);
        data_size = hash_blocks.checked_mul(hash_block_size).ok_or_else(|| errno!(EINVAL))?;
        total_size = total_size.checked_add(data_size).ok_or_else(|| errno!(EINVAL))?;
    }
    Ok(total_size)
}

fn parse_verity_params(parameter_str: &str) -> Result<DmVerityTargetParams, Errno> {
    let mut tokens = parameter_str.split_ascii_whitespace();
    let version = tokens.next().ok_or_else(|| errno!(EINVAL))?;
    let block_device_path = tokens.next().ok_or_else(|| errno!(EINVAL))?;
    let hash_device_path = tokens.next().ok_or_else(|| errno!(EINVAL))?;
    let data_block_size_str = tokens.next().ok_or_else(|| errno!(EINVAL))?;
    let hash_block_size_str = tokens.next().ok_or_else(|| errno!(EINVAL))?;
    let num_data_blocks_str = tokens.next().ok_or_else(|| errno!(EINVAL))?;
    let hash_start_block_str = tokens.next().ok_or_else(|| errno!(EINVAL))?;
    let hash_algorithm_str = tokens.next().ok_or_else(|| errno!(EINVAL))?;
    let root_digest_str = tokens.next().ok_or_else(|| errno!(EINVAL))?;
    let salt_str = tokens.next().ok_or_else(|| errno!(EINVAL))?;

    match version {
        "1" => {}
        "0" => return error!(ENOTSUP),
        _ => return error!(EINVAL),
    }

    let data_block_size: u64 = parse_decimal(data_block_size_str)?;
    let hash_block_size: u64 = parse_decimal(hash_block_size_str)?;
    let num_data_blocks: u64 = parse_decimal(num_data_blocks_str)?;
    let hash_start_block: u64 = parse_decimal(hash_start_block_str)?;
    let hash_algorithm =
        hash_algorithm_str.parse::<HashAlgorithm>().map_err(|_| errno!(ENOTSUP))?;

    let hash_size = hash_algorithm.digest_len() as u64;
    validate_verity_block_sizes(data_block_size, hash_block_size, hash_size)?;
    let (root_digest, salt) =
        parse_verity_digest_and_salt(root_digest_str, salt_str, hash_algorithm)?;
    if num_data_blocks == 0 {
        return error!(EINVAL);
    }

    let mut optional_params = DmVerityTargetOptionalParams::default();
    if let Some(num_optional_args_str) = tokens.next() {
        let num_optional_args: usize = parse_decimal(num_optional_args_str)?;
        let mut unsupported = false;
        for _ in 0..num_optional_args {
            let arg = tokens.next().ok_or_else(|| errno!(EINVAL))?;
            match arg {
                "ignore_zero_blocks" => {
                    optional_params.ignore_zero_blocks = true;
                }
                "restart_on_corruption" => {
                    if optional_params.restart_on_corruption {
                        return error!(EINVAL);
                    }
                    optional_params.restart_on_corruption = true;
                }
                _ => unsupported = true,
            }
        }
        if tokens.next().is_some() {
            return error!(EINVAL);
        }
        if unsupported {
            return error!(ENOTSUP);
        }
        if optional_params.restart_on_corruption {
            track_stub!(TODO("https://fxbug.dev/338243823"), "Support restart on corruption.");
        }
    }

    Ok(DmVerityTargetParams {
        version: String::from(version),
        block_device_path: String::from(block_device_path),
        hash_device_path: String::from(hash_device_path),
        data_block_size,
        hash_block_size,
        num_data_blocks,
        hash_start_block,
        hash_algorithm,
        root_digest,
        salt,
        optional_params,
    })
}

fn read_verity_leaf_hashes(
    current_task: &CurrentTask,
    hash_device: &FileHandle,
    offset: usize,
    leaf_nodes_size: usize,
) -> Result<Box<[u8]>, Errno> {
    if leaf_nodes_size == 0 || leaf_nodes_size > MAX_VERITY_LEAF_NODES_SIZE {
        return error!(EINVAL);
    }
    let mut buf = VecOutputBuffer::new(leaf_nodes_size);
    while buf.available() > 0 {
        if hash_device.read_at(current_task, offset + buf.bytes_written(), &mut buf)? == 0 {
            return error!(EINVAL);
        }
    }
    Ok(Vec::from(buf).into_boxed_slice())
}

fn parse_verity_digest_and_salt(
    root_digest: &str,
    salt: &str,
    hash_algorithm: HashAlgorithm,
) -> Result<(Vec<u8>, Vec<u8>), Errno> {
    if root_digest.len() != hash_algorithm.digest_len() * 2 || salt.is_empty() {
        return error!(EINVAL);
    }
    let root_digest = hex::decode(root_digest).map_err(|_| errno!(EINVAL))?;
    let salt =
        if salt == "-" { Vec::new() } else { hex::decode(salt).map_err(|_| errno!(EINVAL))? };
    Ok((root_digest, salt))
}

// Parse the parameter string into a TargetType.
fn parse_parameter_string(
    current_task: &CurrentTask,
    dm_device: &Arc<DmDevice>,
    target_type: &str,
    parameter_str: &str,
    target_sectors: u64,
    flags: DeviceMapperFlags,
) -> Result<TargetType, Errno> {
    match target_type {
        "verity" => {
            if !flags.contains(DeviceMapperFlags::READONLY) {
                return error!(EINVAL);
            }
            let target_bytes_u64 =
                target_sectors.checked_mul(SECTOR_SIZE).ok_or_else(|| errno!(EINVAL))?;
            isize::try_from(target_bytes_u64).map_err(|_| errno!(EINVAL))?;

            let mut params = parse_verity_params(parameter_str)?;
            let hash_size = params.hash_algorithm.digest_len() as u64;

            let verity_data_size = params
                .num_data_blocks
                .checked_mul(params.data_block_size)
                .ok_or_else(|| errno!(EINVAL))?;
            if target_bytes_u64 > verity_data_size || target_bytes_u64 % params.data_block_size != 0
            {
                return error!(EINVAL);
            }

            // When num_data_blocks == 1, dm-verity uses a 0-level tree with root_digest directly
            // and never reads hash_device (still validating both block device paths below).
            let tree_read_params = if params.num_data_blocks == 1 {
                None
            } else {
                let hashes_per_block = params.hash_block_size / hash_size;
                let hash_blocks = params.num_data_blocks.div_ceil(hashes_per_block);
                let leaf_nodes_size = hash_blocks
                    .checked_mul(params.hash_block_size)
                    .ok_or_else(|| errno!(EINVAL))?;
                let leaf_nodes_size_usize =
                    usize::try_from(leaf_nodes_size).map_err(|_| errno!(EINVAL))?;
                if leaf_nodes_size_usize > MAX_VERITY_LEAF_NODES_SIZE {
                    return error!(EINVAL);
                }

                let preceding_tree_size = size_of_merkle_tree_preceding_leaf_nodes(
                    leaf_nodes_size,
                    hash_size,
                    params.hash_block_size,
                )?;
                let hash_start_offset = params
                    .hash_start_block
                    .checked_mul(params.hash_block_size)
                    .ok_or_else(|| errno!(EINVAL))?;
                let offset = hash_start_offset
                    .checked_add(preceding_tree_size)
                    .ok_or_else(|| errno!(EINVAL))?;
                let end_offset =
                    offset.checked_add(leaf_nodes_size).ok_or_else(|| errno!(EINVAL))?;
                isize::try_from(end_offset).map_err(|_| errno!(EINVAL))?;
                let offset_usize = usize::try_from(offset).map_err(|_| errno!(EINVAL))?;
                Some((offset_usize, leaf_nodes_size_usize))
            };

            let (block_dev_id, block_device) =
                open_device(current_task, &params.block_device_path)?;
            validate_verity_block_device(dm_device, &block_device)?;
            let (hash_dev_id, hash_device) = if params.hash_device_path == params.block_device_path
            {
                (block_dev_id, block_device.clone())
            } else {
                let (hash_dev_id, hash_device) =
                    open_device(current_task, &params.hash_device_path)?;
                validate_verity_block_device(dm_device, &hash_device)?;
                (hash_dev_id, hash_device)
            };
            params.block_device_path = block_dev_id.to_string();
            params.hash_device_path = hash_dev_id.to_string();

            let leaf_hashes = if let Some((offset_usize, leaf_nodes_size_usize)) = tree_read_params
            {
                read_verity_leaf_hashes(
                    current_task,
                    &hash_device,
                    offset_usize,
                    leaf_nodes_size_usize,
                )?
            } else {
                params.root_digest.clone().into_boxed_slice()
            };
            let verity_target = VerityTarget::create_and_verify(params, block_device, leaf_hashes)?;
            Ok(TargetType::Verity(Box::new(verity_target)))
        }
        "error" => Ok(TargetType::Error),
        _ => error!(ENOTSUP),
    }
}

fn check_version_compatibility(major: u32, minor: u32) -> Result<(), Errno> {
    // The version field of the input dm-ioctl struct should represent the version of the interface
    // that the client was compiled with. The major number must match the kernel's, the minor
    // number is backwards compatible, and the patchlevel is forwards and backwards compatible.
    if major != DM_VERSION_MAJOR || minor > DM_VERSION_MINOR {
        return error!(EINVAL);
    }
    return Ok(());
}

fn write_dm_ioctl_header(
    current_task: &CurrentTask,
    info_addr: UserAddress,
    io: &uapi::dm_ioctl,
) -> Result<(), Errno> {
    current_task.write_memory(info_addr, &io.as_bytes()[..DATA_SIZE as usize])?;
    Ok(())
}

// Callers must snapshot payloads and drop DM locks before calling this helper; it copies out
// any payload before writing the `DATA_SIZE`-byte header so a faulting payload copy cannot
// publish an updated header.
fn write_dm_ioctl_response(
    current_task: &CurrentTask,
    user_info: UserRef<uapi::dm_ioctl>,
    op_name: &str,
    payload: &[u8],
    io: &uapi::dm_ioctl,
) -> Result<SyscallResult, Errno> {
    if !payload.is_empty() {
        let payload_addr = user_info.next()?.addr();
        current_task.write_memory(payload_addr, payload)?;
    }
    write_dm_ioctl_header(current_task, user_info.addr(), io)?;
    log_trace!("{} returned dm_ioctl: {:?}", op_name, io);
    Ok(SUCCESS)
}

impl FileOps for DeviceMapper {
    fileops_impl_seekless!();
    fileops_impl_dataless!();
    fileops_impl_noop_sync!();

    fn ioctl(
        &self,
        _file: &FileObject,
        current_task: &CurrentTask,
        request: u32,
        arg: SyscallArg,
    ) -> Result<SyscallResult, Errno> {
        security::check_task_capable(current_task, CAP_SYS_ADMIN).map_err(|_| errno!(EACCES))?;
        let user_info = UserRef::<uapi::dm_ioctl>::from(arg);
        let info_addr: UserAddress = user_info.addr();
        let info = current_task.read_object_partial(user_info, DATA_SIZE as usize)?;
        if matches!(
            request,
            DM_DEV_CREATE
                | DM_TABLE_LOAD
                | DM_DEV_SUSPEND
                | DM_DEV_STATUS
                | DM_DEV_REMOVE
                | DM_LIST_DEVICES
                | DM_LIST_VERSIONS
                | DM_TABLE_STATUS
        ) {
            if info.data_size < DATA_SIZE {
                return error!(EINVAL);
            }
            check_version_compatibility(info.version[0], info.version[1])?;
        }
        let flags = DeviceMapperFlags::from_bits_truncate(info.flags);
        match request {
            DM_DEV_CREATE => {
                // Force the final byte to NUL (truncating non-NUL-terminated inputs like Linux)
                // and reject empty, slash-containing, or reserved names.
                let name = normalize_cstr_array(info.name);
                if !is_valid_dm_name(&name) {
                    return error!(EINVAL);
                }
                let uuid = normalize_cstr_array(info.uuid);
                let (dm_device, i) = self.registry.create(current_task, name, uuid)?;
                if let Err(e) = write_dm_ioctl_header(current_task, info_addr, &i) {
                    let _ = self.registry.remove(current_task, &dm_device);
                    return Err(e);
                }
                log_trace!("DM_DEV_CREATE returned dm_ioctl: {:?}", i);
                Ok(SUCCESS)
            }
            DM_TABLE_LOAD => {
                let dm_ioctl_size = std::mem::size_of::<uapi::dm_ioctl>();
                let data_size = info.data_size as usize;
                let data_start = info.data_start as usize;
                if data_size < dm_ioctl_size || data_size > MAX_DM_IOCTL_DATA_SIZE {
                    return error!(EINVAL);
                }
                let dm_device = self.registry.get(&info)?;
                if data_start < dm_ioctl_size || data_start % 8 != 0 || data_start >= data_size {
                    return error!(EINVAL);
                }
                if info.target_count == 0 {
                    return error!(EINVAL);
                }
                if info.target_count > 1 {
                    track_stub!(TODO("https://fxbug.dev/339701082"), "Support multiple targets.");
                    return error!(ENOTSUP);
                }

                let payload_addr = (info_addr + data_start)?;
                let payload_len = data_size - data_start;
                let payload = current_task.read_memory_to_vec(payload_addr, payload_len)?;

                let (target, param_slice) =
                    uapi::dm_target_spec::read_from_prefix(&payload).map_err(|_| errno!(EINVAL))?;

                if target.sector_start != 0 || target.length == 0 {
                    return error!(EINVAL);
                }

                let target_type_bytes: [u8; DM_MAX_TYPE_NAME as usize] =
                    target.target_type.map(|c| c as u8);
                let target_type_cstr = std::ffi::CStr::from_bytes_until_nul(&target_type_bytes)
                    .map_err(|_| errno!(EINVAL))?;
                let target_type_str = target_type_cstr.to_str().map_err(|_| errno!(EINVAL))?;

                let param_cstr = std::ffi::CStr::from_bytes_until_nul(param_slice)
                    .map_err(|_| errno!(EINVAL))?;
                let parameters_str = param_cstr.to_str().map_err(|_| errno!(EINVAL))?;

                let parsed_target_type = parse_parameter_string(
                    current_task,
                    &dm_device,
                    target_type_str,
                    parameters_str,
                    target.length,
                    flags,
                )?;

                let table = DmDeviceTable {
                    targets: vec![DmDeviceTarget {
                        sector_start: target.sector_start,
                        length: target.length,
                        status: target.status,
                        name: copy_cstr_to_char_array(target_type_cstr),
                        target_type: parsed_target_type,
                    }],
                    readonly: flags.contains(DeviceMapperFlags::READONLY),
                };

                // Update the metadata of the dm device only after the target validates.
                let i = {
                    let mut state = dm_device.state.lock();
                    if state.k_device.is_none() {
                        return error!(ENXIO);
                    }
                    state.set_inactive_table(table);
                    state.to_ioctl(dm_device.number, DATA_SIZE, 0, DeviceMapperFlags::empty())
                };
                write_dm_ioctl_header(current_task, info_addr, &i)?;
                log_trace!("DM_TABLE_LOAD returned dm_ioctl: {:?}", i);
                Ok(SUCCESS)
            }
            DM_DEV_SUSPEND => {
                let dm_device = self.registry.get(&info)?;
                let i = {
                    let mut state = dm_device.state.lock();
                    if state.k_device.is_none() {
                        return error!(ENXIO);
                    }
                    let extra_flags = if flags.contains(DeviceMapperFlags::SUSPEND) {
                        dm_device.suspend(&mut state);
                        DeviceMapperFlags::empty()
                    } else {
                        dm_device.resume(&mut state);
                        DeviceMapperFlags::UEVENT_GENERATED
                    };
                    state.to_ioctl(dm_device.number, DATA_SIZE, 0, extra_flags)
                };
                write_dm_ioctl_header(current_task, info_addr, &i)?;
                log_trace!("DM_DEV_SUSPEND returned dm_ioctl: {:?}", i);
                Ok(SUCCESS)
            }
            DM_DEV_STATUS => {
                let dm_device = self.registry.get(&info)?;
                let i = {
                    let state = dm_device.state.lock();
                    if state.k_device.is_none() {
                        return error!(ENXIO);
                    }
                    state.to_ioctl(dm_device.number, DATA_SIZE, 0, DeviceMapperFlags::empty())
                };
                write_dm_ioctl_header(current_task, info_addr, &i)?;
                log_trace!("DM_DEV_STATUS returned dm_ioctl: {:?}", i);
                Ok(SUCCESS)
            }
            DM_DEV_REMOVE => {
                let dm_device = self.registry.get(&info)?;
                let i = self.registry.remove(current_task, &dm_device)?;
                write_dm_ioctl_header(current_task, info_addr, &i)?;
                log_trace!("DM_DEV_REMOVE returned dm_ioctl: {:?}", i);
                Ok(SUCCESS)
            }
            DM_LIST_DEVICES => self.list_devices(current_task, user_info, &info, flags),
            DM_LIST_VERSIONS => self.list_versions(current_task, user_info, &info),
            DM_TABLE_STATUS => self.table_status(current_task, user_info, &info, flags),
            // These dm ioctls are not used by Android
            DM_VERSION
            | DM_DEV_RENAME
            | DM_DEV_WAIT
            | DM_TABLE_CLEAR
            | DM_TABLE_DEPS
            | DM_REMOVE_ALL
            | DM_TARGET_MSG
            | DM_DEV_SET_GEOMETRY
            | DM_DEV_ARM_POLL
            | DM_GET_TARGET_VERSION => return error!(ENOTSUP),
            _ => error!(ENOTTY),
        }
    }
}

pub fn create_device_mapper(
    current_task: &CurrentTask,
    _id: DeviceId,
    _node: &NamespaceNode,
    _flags: OpenFlags,
) -> Result<Box<dyn FileOps>, Errno> {
    Ok(Box::new(DeviceMapper::new(current_task.kernel().expando.get::<DeviceMapperRegistry>())))
}

fn get_or_create_dm_device(
    current_task: &CurrentTask,
    id: DeviceId,
    _node: &NamespaceNode,
    _flags: OpenFlags,
) -> Result<Box<dyn FileOps>, Errno> {
    Ok(current_task
        .kernel()
        .expando
        .get::<DeviceMapperRegistry>()
        .get_or_create_by_minor(current_task, id.minor())?
        .create_file_ops())
}

#[cfg(test)]
mod tests {
    use super::*;
    use mundane::hash::{Digest, Hasher, Sha256, Sha512};
    use starnix_core::fs::tmpfs::TmpFs;
    use starnix_core::mm::syscalls::do_mmap;
    use starnix_core::mm::{PAGE_SIZE, ProcSmapsFile, VMEX_RESOURCE};
    use starnix_core::task::TaskContainer;
    use starnix_core::testing::{anon_test_file, map_memory_anywhere, spawn_kernel_and_run};
    use starnix_core::vfs::buffers::UserBuffersOutputBuffer;
    use starnix_core::vfs::{
        Anon, DirectoryMode, FdFlags, FdNumber, FileMapping, FileWriteGuardMode, Namespace,
        UnlinkKind, WeakFileHandle, WhatToMount,
    };
    use starnix_uapi::auth::Credentials;
    use starnix_uapi::mount_flags::MountpointFlags;
    use starnix_uapi::personality::PersonalityFlags;
    use starnix_uapi::seal_flags::SealFlags;
    use starnix_uapi::{MAP_PRIVATE, MAP_SHARED, PROT_EXEC, PROT_READ, PROT_WRITE};

    struct OverPermissiveBackingOps {
        memory: Arc<MemoryObject>,
        can_map_executable: bool,
        backing: Option<WeakFileHandle>,
        file_token: Option<(zx::Event, u64)>,
    }

    impl OverPermissiveBackingOps {
        fn new(memory: Arc<MemoryObject>) -> Self {
            Self { memory, can_map_executable: true, backing: None, file_token: None }
        }

        fn with_can_map_executable(mut self, can_map_executable: bool) -> Self {
            self.can_map_executable = can_map_executable;
            self
        }

        fn with_backing(mut self, backing: WeakFileHandle) -> Self {
            self.backing = Some(backing);
            self
        }

        fn with_file_token(mut self, event: zx::Event, offset: u64) -> Self {
            self.file_token = Some((event, offset));
            self
        }
    }

    impl FileOps for OverPermissiveBackingOps {
        fileops_impl_dataless!();
        fileops_impl_seekable!();
        fileops_impl_noop_sync!();

        fn backing_file(&self) -> Option<FileHandle> {
            self.backing.as_ref().and_then(Weak::upgrade)
        }

        fn can_map_executable(&self) -> bool {
            self.can_map_executable
        }

        fn get_memory(
            &self,
            _file: &FileObject,
            _current_task: &CurrentTask,
            _length: Option<usize>,
            _prot: ProtectionFlags,
        ) -> Result<Arc<MemoryObject>, Errno> {
            Ok(Arc::clone(&self.memory))
        }

        fn get_file_token(
            &self,
            _file: &FileObject,
            _current_task: &CurrentTask,
        ) -> Result<FileToken, Errno> {
            let Some((event, offset)) = &self.file_token else {
                return error!(ENOTSUP);
            };
            let (client, _server) = zx::Channel::create();
            Ok(FileToken {
                token: event
                    .duplicate_handle(zx::Rights::SAME_RIGHTS)
                    .expect("duplicate token event"),
                offset: *offset,
                keep_alive: fidl_fuchsia_io::FileSynchronousProxy::new(client),
            })
        }
    }

    fn new_full_rights_memory() -> Arc<MemoryObject> {
        let vmo = zx::Vmo::create_with_opts(zx::VmoOptions::RESIZABLE, *PAGE_SIZE)
            .expect("create resizable VMO")
            .replace_as_executable(&VMEX_RESOURCE)
            .expect("make VMO executable");
        Arc::new(MemoryObject::from(vmo))
    }

    fn new_verity_target(block_device: FileHandle) -> DmDeviceTarget {
        let digest_len = HashAlgorithm::Sha256.digest_len();
        let params = DmVerityTargetParams {
            version: "1".to_string(),
            block_device_path: "7:0".to_string(),
            hash_device_path: "7:0".to_string(),
            data_block_size: *PAGE_SIZE,
            hash_block_size: *PAGE_SIZE,
            num_data_blocks: 1,
            hash_start_block: 1,
            hash_algorithm: HashAlgorithm::Sha256,
            root_digest: vec![0u8; digest_len],
            salt: Vec::new(),
            optional_params: DmVerityTargetOptionalParams::default(),
        };
        let verity = VerityTarget::create_and_verify(
            params,
            block_device,
            vec![0u8; digest_len].into_boxed_slice(),
        )
        .expect("create_and_verify test verity target");
        DmDeviceTarget {
            sector_start: 0,
            length: *PAGE_SIZE / SECTOR_SIZE,
            status: 0,
            name: [0; DM_MAX_TYPE_NAME as usize],
            target_type: TargetType::Verity(Box::new(verity)),
        }
    }

    fn new_error_target() -> DmDeviceTarget {
        DmDeviceTarget {
            sector_start: 0,
            length: *PAGE_SIZE / SECTOR_SIZE,
            status: 0,
            name: [0; DM_MAX_TYPE_NAME as usize],
            target_type: TargetType::Error,
        }
    }

    fn new_dm_device(active_table: Option<DmDeviceTable>, suspended: bool) -> Arc<DmDevice> {
        let device = Arc::new(DmDevice::default());
        {
            let mut state = device.state.lock();
            state.active_table = active_table;
            state.suspended = suspended;
            device.sync_active_verity_backing_file(&state);
        }
        device
    }

    fn open_dm_device_file(
        current_task: &CurrentTask,
        device: &Arc<DmDevice>,
        open_flags: OpenFlags,
    ) -> FileHandle {
        Anon::new_file(current_task, device.create_file_ops(), open_flags, "[dm_test]")
            .expect("create test dm device file")
    }

    fn new_dm_device_file(
        current_task: &CurrentTask,
        active_table: Option<DmDeviceTable>,
        suspended: bool,
        open_flags: OpenFlags,
    ) -> FileHandle {
        let device = new_dm_device(active_table, suspended);
        open_dm_device_file(current_task, &device, open_flags)
    }

    fn new_verity_dm_device(block_device: FileHandle) -> Arc<DmDevice> {
        new_dm_device(
            Some(DmDeviceTable { targets: vec![new_verity_target(block_device)], readonly: true }),
            false,
        )
    }

    fn new_verity_dm_file(
        current_task: &CurrentTask,
        block_device: FileHandle,
        open_flags: OpenFlags,
    ) -> FileHandle {
        let device = new_verity_dm_device(block_device);
        open_dm_device_file(current_task, &device, open_flags)
    }

    fn resume_with_table(dm_device: &DmDevice, table: DmDeviceTable) {
        let mut state = dm_device.state.lock();
        state.set_inactive_table(table);
        dm_device.resume(&mut state);
    }

    fn resume_verity_with_backing(
        dm_device: &DmDevice,
        template: &VerityTarget,
        sectors: u64,
        block_device: FileHandle,
    ) {
        let target = VerityTarget {
            verifier: Arc::clone(&template.verifier),
            params: template.params.clone(),
            block_device,
            corrupted: Arc::new(AtomicBool::new(false)),
        };
        resume_with_table(
            dm_device,
            DmDeviceTable {
                targets: vec![DmDeviceTarget {
                    sector_start: 0,
                    length: sectors,
                    status: 0,
                    name: [0; DM_MAX_TYPE_NAME as usize],
                    target_type: TargetType::Verity(Box::new(target)),
                }],
                readonly: true,
            },
        );
    }

    fn new_noexec_tmpfs_file(
        current_task: &CurrentTask,
        name: &str,
        open_flags: OpenFlags,
    ) -> FileHandle {
        let node = Namespace::new_with_flags(
            TmpFs::new_fs(current_task.kernel()),
            MountpointFlags::NOEXEC,
        )
        .root()
        .create_node(current_task, name.into(), mode!(IFREG, 0o600), DeviceId::NONE)
        .expect("create noexec tmpfs file");
        let reopened = {
            let rw = node.open(current_task, OpenFlags::RDWR).expect("open noexec tmpfs RW");
            rw.ftruncate(current_task, *PAGE_SIZE).expect("ftruncate noexec tmpfs file");
            node.open(current_task, open_flags).expect("reopen noexec tmpfs file")
        };
        current_task.trigger_delayed_releaser();
        reopened
    }

    fn mmap_page(
        current_task: &CurrentTask,
        fd: FdNumber,
        prot: u32,
        flags: u32,
    ) -> Result<UserAddress, Errno> {
        do_mmap(current_task, UserAddress::default(), *PAGE_SIZE as usize, prot, flags, fd, 0)
    }

    fn mmap_page_read_implies_exec(
        current_task: &CurrentTask,
        fd: FdNumber,
        flags: u32,
    ) -> Result<UserAddress, Errno> {
        current_task.write().personality.insert(PersonalityFlags::READ_IMPLIES_EXEC);
        let res = mmap_page(current_task, fd, PROT_READ, flags);
        current_task.write().personality.remove(PersonalityFlags::READ_IMPLIES_EXEC);
        res
    }

    fn protect_page(
        current_task: &CurrentTask,
        addr: UserAddress,
        prot: ProtectionFlags,
    ) -> Result<(), Errno> {
        current_task.mm().unwrap().protect(current_task, addr, *PAGE_SIZE as usize, prot)
    }

    fn unmap_page(current_task: &CurrentTask, addr: UserAddress) {
        current_task.mm().unwrap().unmap(addr, *PAGE_SIZE as usize).unwrap();
    }

    fn read_smaps_entry(current_task: &CurrentTask, addr: UserAddress) -> String {
        let mm = current_task.mm().unwrap();
        let smaps_file = anon_test_file(
            current_task,
            Box::new(ProcSmapsFile::new(
                Arc::downgrade(&mm),
                TaskContainer::from_task(&current_task.task),
            )),
            OpenFlags::RDONLY,
        );
        let mut buf = VecOutputBuffer::new(64 * 1024);
        let read = smaps_file.read(current_task, &mut buf).expect("read smaps");
        let smaps = std::str::from_utf8(&buf.data()[..read]).expect("smaps utf8");
        let header_prefix = format!("{:08x}-{:08x} ", addr.ptr(), addr.ptr() + *PAGE_SIZE as usize);
        let mut lines = smaps.lines().skip_while(|line| !line.starts_with(&header_prefix));
        let mut entry = String::new();
        let header = lines
            .next()
            .unwrap_or_else(|| panic!("missing smaps entry for {header_prefix} in:\n{smaps}"));
        entry.push_str(header);
        entry.push('\n');
        for line in lines {
            entry.push_str(line);
            entry.push('\n');
            if line.starts_with("VmFlags:") {
                break;
            }
        }
        entry
    }

    fn smaps_perms(entry: &str) -> &str {
        entry
            .lines()
            .next()
            .and_then(|header| header.split_whitespace().nth(1))
            .expect("smaps header permissions")
    }

    fn smaps_has_vm_flag(entry: &str, flag: &str) -> bool {
        entry
            .lines()
            .find_map(|line| line.strip_prefix("VmFlags:"))
            .expect("VmFlags line in smaps entry")
            .split_whitespace()
            .any(|f| f == flag)
    }

    #[::fuchsia::test]
    async fn device_mapper_init_registers_sysfs_module_parameters() {
        spawn_kernel_and_run(async |current_task| {
            let kernel = current_task.kernel();
            device_mapper_init(kernel).expect("device_mapper_init should succeed");

            let root = &kernel.device_registry.objects.root;
            let max_age_seconds = root
                .lookup("module/dm_bufio/parameters/max_age_seconds".into())
                .expect("dm_bufio max_age_seconds should exist");
            assert_eq!(max_age_seconds.info().mode, mode!(IFREG, 0o644));

            let prefetch_cluster = root
                .lookup("module/dm_verity/parameters/prefetch_cluster".into())
                .expect("dm_verity prefetch_cluster should exist");
            assert_eq!(prefetch_cluster.info().mode, mode!(IFREG, 0o644));
        })
        .await;
    }

    #[::fuchsia::test]
    async fn verity_get_memory_enforces_backing_open_flags_and_rights() {
        spawn_kernel_and_run(async |current_task| {
            let full_memory = new_full_rights_memory();

            // 1. An `O_RDWR` dm-verity device backed by an `O_RDONLY` block device whose
            // `FileOps::get_memory()` returns an over-permissive VMO must reject `WRITE` and
            // `MAP_SHARED | PROT_WRITE` with `EACCES`, strip unrequested rights on both
            // `FileObject::get_memory()` and `FileOps::get_memory()`, avoid holding a
            // `WriteMapping` guard on `MAP_SHARED | PROT_READ`, reject `mprotect(PROT_WRITE)`,
            // and allow `mprotect(PROT_EXEC)` and `MAP_PRIVATE | PROT_WRITE`.
            let ro_backing = anon_test_file(
                current_task,
                Box::new(OverPermissiveBackingOps::new(Arc::clone(&full_memory))),
                OpenFlags::RDONLY,
            );
            let dm_file = new_verity_dm_file(current_task, ro_backing.clone(), OpenFlags::RDWR);
            assert!(!dm_file.supports_shared_mmap_write_upgrade());

            assert_eq!(
                dm_file.get_memory(current_task, None, ProtectionFlags::WRITE).unwrap_err(),
                errno!(EACCES)
            );
            assert_eq!(
                dm_file
                    .ops()
                    .get_memory(&dm_file, current_task, None, ProtectionFlags::WRITE)
                    .unwrap_err(),
                errno!(EACCES)
            );

            for mem in [
                dm_file.get_memory(current_task, None, ProtectionFlags::READ).unwrap(),
                dm_file
                    .ops()
                    .get_memory(&dm_file, current_task, None, ProtectionFlags::READ)
                    .unwrap(),
            ] {
                assert!(mem.get_rights().contains(zx::Rights::READ));
                assert!(
                    !mem.get_rights()
                        .intersects(zx::Rights::WRITE | zx::Rights::RESIZE | zx::Rights::EXECUTE)
                );
            }

            for mem in [
                dm_file
                    .get_memory(current_task, None, ProtectionFlags::READ | ProtectionFlags::EXEC)
                    .unwrap(),
                dm_file
                    .ops()
                    .get_memory(
                        &dm_file,
                        current_task,
                        None,
                        ProtectionFlags::READ | ProtectionFlags::EXEC,
                    )
                    .unwrap(),
            ] {
                assert!(mem.get_rights().contains(zx::Rights::READ | zx::Rights::EXECUTE));
                assert!(!mem.get_rights().intersects(zx::Rights::WRITE | zx::Rights::RESIZE));
            }

            dm_file.node().write_guard_state.lock().enable_sealing(SealFlags::empty());
            let dm_fd = current_task.add_file(dm_file.clone(), FdFlags::empty()).unwrap();
            assert_eq!(
                mmap_page(current_task, dm_fd, PROT_READ | PROT_WRITE, MAP_SHARED),
                error!(EACCES)
            );

            let shared_addr = mmap_page(current_task, dm_fd, PROT_READ, MAP_SHARED).unwrap();
            assert_eq!(
                dm_file.node().write_guard_state.lock().try_add_seal(SealFlags::WRITE),
                Ok(())
            );
            assert_eq!(
                protect_page(
                    current_task,
                    shared_addr,
                    ProtectionFlags::READ | ProtectionFlags::WRITE,
                ),
                error!(EACCES)
            );
            protect_page(current_task, shared_addr, ProtectionFlags::READ | ProtectionFlags::EXEC)
                .unwrap();
            unmap_page(current_task, shared_addr);

            let priv_addr =
                mmap_page(current_task, dm_fd, PROT_READ | PROT_WRITE, MAP_PRIVATE).unwrap();
            unmap_page(current_task, priv_addr);

            // 2. An `O_RDWR` dm-verity device backed by an `O_WRONLY` block device must reject
            // `READ` and `mmap(PROT_READ)` with `EACCES`.
            let wo_backing = anon_test_file(
                current_task,
                Box::new(OverPermissiveBackingOps::new(Arc::clone(&full_memory))),
                OpenFlags::WRONLY,
            );
            let dm_over_wo = new_verity_dm_file(current_task, wo_backing, OpenFlags::RDWR);
            assert_eq!(
                dm_over_wo.get_memory(current_task, None, ProtectionFlags::READ).unwrap_err(),
                errno!(EACCES)
            );
            assert_eq!(
                dm_over_wo
                    .ops()
                    .get_memory(&dm_over_wo, current_task, None, ProtectionFlags::READ)
                    .unwrap_err(),
                errno!(EACCES)
            );
            let dm_over_wo_fd = current_task.add_file(dm_over_wo, FdFlags::empty()).unwrap();
            assert_eq!(
                mmap_page(current_task, dm_over_wo_fd, PROT_READ, MAP_SHARED),
                error!(EACCES)
            );
            assert_eq!(
                mmap_page(current_task, dm_over_wo_fd, PROT_READ, MAP_PRIVATE),
                error!(EACCES)
            );

            // 3. An `O_WRONLY` dm-verity device backed by an `O_RDONLY` block device rejects both
            // `READ` and `WRITE` with `EACCES` and strips all data rights for empty `prot`.
            let wo_dm_file = new_verity_dm_file(current_task, ro_backing, OpenFlags::WRONLY);
            assert_eq!(
                wo_dm_file.get_memory(current_task, None, ProtectionFlags::READ).unwrap_err(),
                errno!(EACCES)
            );
            assert_eq!(
                wo_dm_file.get_memory(current_task, None, ProtectionFlags::WRITE).unwrap_err(),
                errno!(EACCES)
            );
            let empty_mem =
                wo_dm_file.get_memory(current_task, None, ProtectionFlags::empty()).unwrap();
            assert!(!empty_mem.get_rights().intersects(
                zx::Rights::READ | zx::Rights::WRITE | zx::Rights::RESIZE | zx::Rights::EXECUTE
            ));
        })
        .await;
    }

    #[::fuchsia::test]
    async fn verity_get_memory_enforces_backing_exec_restrictions() {
        spawn_kernel_and_run(async |current_task| {
            let mm = current_task.mm().unwrap();
            let assert_exec_blocked = |label: &str, dm_file: &FileHandle| {
                assert!(
                    !dm_file.can_map_executable(),
                    "{label}: expected can_map_executable() == false"
                );
                assert_eq!(
                    dm_file
                        .get_memory(current_task, None, ProtectionFlags::READ | ProtectionFlags::EXEC)
                        .unwrap_err(),
                    errno!(EPERM),
                    "{label}: FileObject::get_memory(READ | EXEC) should fail with EPERM"
                );
                assert_eq!(
                    dm_file
                        .ops()
                        .get_memory(
                            dm_file,
                            current_task,
                            None,
                            ProtectionFlags::READ | ProtectionFlags::EXEC,
                        )
                        .unwrap_err(),
                    errno!(EPERM),
                    "{label}: FileOps::get_memory(READ | EXEC) should fail with EPERM"
                );

                let dm_fd = current_task.add_file(dm_file.clone(), FdFlags::empty()).unwrap();
                for flags in [MAP_PRIVATE, MAP_SHARED] {
                    assert_eq!(
                        mmap_page(current_task, dm_fd, PROT_READ | PROT_EXEC, flags),
                        error!(EPERM),
                        "{label}: mmap(PROT_READ | PROT_EXEC, {flags:#x}) should fail with EPERM"
                    );
                    let addr = mmap_page(current_task, dm_fd, PROT_READ, flags).unwrap();
                    let smaps_before = read_smaps_entry(current_task, addr);
                    assert!(
                        !smaps_has_vm_flag(&smaps_before, "me"),
                        "{label}: smaps should omit `me`:\n{smaps_before}"
                    );
                    assert_eq!(
                        protect_page(
                            current_task,
                            addr,
                            ProtectionFlags::READ | ProtectionFlags::EXEC,
                        ),
                        error!(EACCES),
                        "{label}: mprotect(READ | EXEC) should fail with EACCES"
                    );
                    if flags == MAP_PRIVATE {
                        assert_eq!(
                            protect_page(
                                current_task,
                                addr,
                                ProtectionFlags::READ
                                    | ProtectionFlags::WRITE
                                    | ProtectionFlags::EXEC,
                            ),
                            error!(EACCES),
                            "{label}: mprotect(READ | WRITE | EXEC) should fail with EACCES"
                        );
                        let smaps_after = read_smaps_entry(current_task, addr);
                        assert_eq!(
                            smaps_perms(&smaps_after),
                            "r--p",
                            "{label}: failed mprotect(READ | WRITE | EXEC) must not mutate lazy private mapping:\n{smaps_after}"
                        );
                        assert_eq!(
                            mm.get_mapping_memory(
                                addr,
                                ProtectionFlags::READ | ProtectionFlags::WRITE,
                            )
                            .unwrap_err(),
                            errno!(EACCES),
                            "{label}: failed mprotect must not make mapping writable"
                        );
                    }
                    unmap_page(current_task, addr);
                }

                // `READ_IMPLIES_EXEC` must map non-executable rather than failing with `EPERM`.
                let rie_addr = mmap_page_read_implies_exec(current_task, dm_fd, MAP_PRIVATE)
                    .unwrap_or_else(|e| panic!("{label}: READ_IMPLIES_EXEC mmap failed: {e:?}"));
                assert_eq!(
                    mm.get_mapping_memory(rie_addr, ProtectionFlags::READ | ProtectionFlags::EXEC)
                        .unwrap_err(),
                    errno!(EACCES),
                    "{label}: READ_IMPLIES_EXEC must not imply PROT_EXEC"
                );
                let (rie_mem, _) = mm
                    .get_mapping_memory(rie_addr, ProtectionFlags::READ)
                    .expect("READ_IMPLIES_EXEC mapping should remain readable");
                assert!(
                    !rie_mem.get_rights().contains(zx::Rights::EXECUTE),
                    "{label}: READ_IMPLIES_EXEC handle must lack EXECUTE right"
                );
                let rie_smaps = read_smaps_entry(current_task, rie_addr);
                assert!(
                    !smaps_has_vm_flag(&rie_smaps, "me"),
                    "{label}: READ_IMPLIES_EXEC smaps should omit `me`:\n{rie_smaps}"
                );
                unmap_page(current_task, rie_addr);
            };

            // 1. Backing file on a `NOEXEC` mount blocks `EXEC` through `get_memory()`, `mmap()`,
            // `mprotect()`, `READ_IMPLIES_EXEC`, and `/proc/self/smaps`.
            let noexec_backing =
                new_noexec_tmpfs_file(current_task, "dm_noexec_backing", OpenFlags::RDONLY);
            let dm_noexec =
                new_verity_dm_file(current_task, noexec_backing.clone(), OpenFlags::RDONLY);
            assert_exec_blocked("noexec_mount", &dm_noexec);

            // 2. Backing file whose `FileOps::can_map_executable()` is `false` blocks `EXEC` even
            // when its `ops().get_memory()` returns a VMO carrying `zx::Rights::EXECUTE`.
            let non_exec_ops_backing = anon_test_file(
                current_task,
                Box::new(
                    OverPermissiveBackingOps::new(new_full_rights_memory())
                        .with_can_map_executable(false),
                ),
                OpenFlags::RDONLY,
            );
            let dm_non_exec =
                new_verity_dm_file(current_task, non_exec_ops_backing, OpenFlags::RDONLY);
            let ro_mem = dm_non_exec.get_memory(current_task, None, ProtectionFlags::READ).unwrap();
            assert!(ro_mem.get_rights().contains(zx::Rights::READ));
            assert!(
                !ro_mem
                    .get_rights()
                    .intersects(zx::Rights::WRITE | zx::Rights::RESIZE | zx::Rights::EXECUTE)
            );
            assert_exec_blocked("non_exec_ops", &dm_non_exec);

            // 3. Backing file whose `FileOps::backing_file()` points to a `NOEXEC` `O_RDONLY` leaf
            // enforces the leaf's open flags and `NOEXEC` restrictions.
            let passthrough_backing = anon_test_file(
                current_task,
                Box::new(
                    OverPermissiveBackingOps::new(new_full_rights_memory())
                        .with_backing(Arc::downgrade(&noexec_backing)),
                ),
                OpenFlags::RDWR,
            );
            let dm_passthrough =
                new_verity_dm_file(current_task, passthrough_backing, OpenFlags::RDWR);
            assert_eq!(
                dm_passthrough.get_memory(current_task, None, ProtectionFlags::WRITE).unwrap_err(),
                errno!(EACCES)
            );
            assert_exec_blocked("backing_file_chain", &dm_passthrough);
        })
        .await;
    }

    fn unavailable_target_cases(
        backing: &FileHandle,
    ) -> [(&'static str, Option<DmDeviceTable>, bool, Errno); 5] {
        [
            ("no active table", None, false, errno!(EINVAL)),
            (
                "empty targets",
                Some(DmDeviceTable { targets: vec![], readonly: true }),
                false,
                errno!(EINVAL),
            ),
            (
                "suspended device",
                Some(DmDeviceTable {
                    targets: vec![new_verity_target(backing.clone())],
                    readonly: true,
                }),
                true,
                errno!(EINVAL),
            ),
            (
                "multiple targets",
                Some(DmDeviceTable {
                    targets: vec![
                        new_verity_target(backing.clone()),
                        new_verity_target(backing.clone()),
                    ],
                    readonly: true,
                }),
                false,
                errno!(ENOTSUP),
            ),
            (
                "error target",
                Some(DmDeviceTable { targets: vec![new_error_target()], readonly: true }),
                false,
                errno!(EIO),
            ),
        ]
    }

    #[::fuchsia::test]
    async fn dm_device_backing_file_and_exec_state_transitions() {
        spawn_kernel_and_run(async |current_task| {
            let mm = current_task.mm().unwrap();
            let backing = Anon::new_file(
                current_task,
                Box::new(OverPermissiveBackingOps::new(new_full_rights_memory())),
                OpenFlags::RDONLY,
                "[dm_backing]",
            )
            .expect("create backing file");

            // Unbacked, empty, multi-target, error-target, and suspended dm devices report no
            // backing file, `can_map_executable() == false`, and suppress `READ_IMPLIES_EXEC`.
            for (label, table, suspended, expected_err) in unavailable_target_cases(&backing) {
                let dm_file = new_dm_device_file(current_task, table, suspended, OpenFlags::RDONLY);
                assert!(
                    dm_file.ops().backing_file().is_none(),
                    "{label}: expected backing_file() == None"
                );
                assert!(
                    !dm_file.ops().can_map_executable(),
                    "{label}: expected ops().can_map_executable() == false"
                );
                assert!(
                    !dm_file.can_map_executable(),
                    "{label}: expected FileObject::can_map_executable() == false"
                );
                let dm_fd = current_task.add_file(dm_file, FdFlags::empty()).unwrap();
                let mmap_res = mmap_page_read_implies_exec(current_task, dm_fd, MAP_PRIVATE);
                assert_eq!(
                    mmap_res,
                    Err(expected_err),
                    "{label}: READ_IMPLIES_EXEC mmap should preserve target error rather than EPERM"
                );
            }

            // Active verity device mirrors its backing file lock-free and updates across suspend,
            // resume (with and without an `inactive_table` swap), and removal.
            let dm_device = new_verity_dm_device(backing.clone());
            let dm_file = open_dm_device_file(current_task, &dm_device, OpenFlags::RDONLY);
            let mirrored = dm_file.ops().backing_file().expect("active backing_file");
            assert!(Arc::ptr_eq(&mirrored, &backing));
            assert!(dm_file.ops().can_map_executable());
            assert!(dm_file.can_map_executable());

            let dm_fd = current_task.add_file(dm_file.clone(), FdFlags::empty()).unwrap();

            // `READ_IMPLIES_EXEC` implies `PROT_EXEC` on an active executable dm-verity device.
            let rie_addr = mmap_page_read_implies_exec(current_task, dm_fd, MAP_PRIVATE).unwrap();
            let (rie_mem, _) = mm
                .get_mapping_memory(rie_addr, ProtectionFlags::READ | ProtectionFlags::EXEC)
                .expect("READ_IMPLIES_EXEC should imply PROT_EXEC");
            assert!(rie_mem.get_rights().contains(zx::Rights::EXECUTE));
            assert!(smaps_has_vm_flag(&read_smaps_entry(current_task, rie_addr), "me"));
            unmap_page(current_task, rie_addr);

            // Create an active executable mapping and a non-executable mapping, plus an
            // `ExecMapping` guard on the dm device; verify behavior across suspend -> resume.
            let active_exec_addr =
                mmap_page(current_task, dm_fd, PROT_READ | PROT_EXEC, MAP_PRIVATE).unwrap();
            let non_exec_addr = mmap_page(current_task, dm_fd, PROT_READ, MAP_PRIVATE).unwrap();
            assert!(smaps_has_vm_flag(&read_smaps_entry(current_task, active_exec_addr), "me"));
            assert!(smaps_has_vm_flag(&read_smaps_entry(current_task, non_exec_addr), "me"));

            let assert_exec_preserved_and_non_exec_blocked = |label: &str| {
                assert!(
                    smaps_has_vm_flag(&read_smaps_entry(current_task, active_exec_addr), "me"),
                    "{label}: active exec mapping should preserve `me`"
                );
                protect_page(current_task, active_exec_addr, ProtectionFlags::READ).unwrap();
                protect_page(
                    current_task,
                    active_exec_addr,
                    ProtectionFlags::READ | ProtectionFlags::EXEC,
                )
                .unwrap();

                let non_exec_smaps = read_smaps_entry(current_task, non_exec_addr);
                assert!(
                    !smaps_has_vm_flag(&non_exec_smaps, "me"),
                    "{label}: non-exec mapping should lose `me`:\n{non_exec_smaps}"
                );
                assert_eq!(
                    protect_page(
                        current_task,
                        non_exec_addr,
                        ProtectionFlags::READ | ProtectionFlags::WRITE | ProtectionFlags::EXEC,
                    ),
                    error!(EACCES),
                    "{label}: mprotect(READ | WRITE | EXEC) should fail with EACCES"
                );
                assert_eq!(
                    smaps_perms(&read_smaps_entry(current_task, non_exec_addr)),
                    "r--p",
                    "{label}: failed mprotect must keep non-exec mapping r--p"
                );
                assert_eq!(
                    mm.get_mapping_memory(
                        non_exec_addr,
                        ProtectionFlags::READ | ProtectionFlags::WRITE,
                    )
                    .unwrap_err(),
                    errno!(EACCES),
                    "{label}: failed mprotect must not make non-exec mapping writable"
                );
            };

            let exec_mapping =
                FileMapping::new(dm_file.clone(), Some(FileWriteGuardMode::ExecMapping))
                    .expect("FileMapping ExecMapping");
            assert_eq!(
                backing.node().create_write_guard(FileWriteGuardMode::WriteFile).unwrap_err(),
                errno!(ETXTBSY)
            );

            {
                let mut state = dm_device.state.lock();
                dm_device.suspend(&mut state);
            }
            assert!(dm_file.ops().backing_file().is_none());
            assert!(!dm_file.ops().can_map_executable());
            assert!(!dm_file.can_map_executable());

            // The active executable mapping preserves `me` and allows toggling `PROT_EXEC`, while
            // the non-executable mapping loses `me` and rejects `mprotect(READ | WRITE | EXEC)`
            // without mutating it to writable.
            assert_exec_preserved_and_non_exec_blocked("suspended");

            // `ExecMapping` stays held on the backing node across suspend and releases on drop.
            assert_eq!(
                backing.node().create_write_guard(FileWriteGuardMode::WriteFile).unwrap_err(),
                errno!(ETXTBSY)
            );
            drop(exec_mapping);
            let _write_guard = backing
                .node()
                .create_write_guard(FileWriteGuardMode::WriteFile)
                .expect("WriteFile succeeds once ExecMapping is dropped");

            {
                let mut state = dm_device.state.lock();
                dm_device.resume(&mut state);
            }
            assert!(Arc::ptr_eq(&dm_file.ops().backing_file().unwrap(), &backing));
            assert!(dm_file.can_map_executable());
            assert!(smaps_has_vm_flag(&read_smaps_entry(current_task, non_exec_addr), "me"));

            // Populating `inactive_table` without resuming must not affect the active mirror.
            let noexec_backing =
                new_noexec_tmpfs_file(current_task, "dm_swap_noexec", OpenFlags::RDONLY);
            {
                let mut state = dm_device.state.lock();
                state.set_inactive_table(DmDeviceTable {
                    targets: vec![new_verity_target(noexec_backing.clone())],
                    readonly: true,
                });
            }
            assert!(Arc::ptr_eq(&dm_file.ops().backing_file().unwrap(), &backing));
            assert!(dm_file.can_map_executable());

            // Resuming with a `NOEXEC` verity `inactive_table` swaps `active_verity_backing_file`
            // to `noexec_backing`; existing non-exec mappings lose `me` and reject `mprotect`,
            // while existing exec mappings preserve `me`, and `READ_IMPLIES_EXEC` maps non-exec.
            {
                let mut state = dm_device.state.lock();
                dm_device.resume(&mut state);
            }
            assert!(Arc::ptr_eq(&dm_file.ops().backing_file().unwrap(), &noexec_backing));
            assert!(dm_file.ops().can_map_executable());
            assert!(!dm_file.can_map_executable());
            assert_exec_preserved_and_non_exec_blocked("noexec swap");
            assert_eq!(
                mmap_page(current_task, dm_fd, PROT_READ | PROT_EXEC, MAP_PRIVATE),
                error!(EPERM)
            );
            let swapped_rie_addr =
                mmap_page_read_implies_exec(current_task, dm_fd, MAP_PRIVATE).unwrap();
            assert!(!smaps_has_vm_flag(&read_smaps_entry(current_task, swapped_rie_addr), "me"));
            unmap_page(current_task, swapped_rie_addr);

            // Swapping to an error target or a multi-target table clears
            // `active_verity_backing_file` and updates target errors while preserving active exec
            // mappings.
            for (label, replacement_table, expected_err) in [
                (
                    "error target swap",
                    DmDeviceTable { targets: vec![new_error_target()], readonly: true },
                    errno!(EIO),
                ),
                (
                    "multi-target swap",
                    DmDeviceTable {
                        targets: vec![
                            new_verity_target(backing.clone()),
                            new_verity_target(backing.clone()),
                        ],
                        readonly: true,
                    },
                    errno!(ENOTSUP),
                ),
            ] {
                resume_with_table(&dm_device, replacement_table);
                assert!(
                    dm_file.ops().backing_file().is_none(),
                    "{label}: expected backing_file() == None"
                );
                assert!(
                    !dm_file.ops().can_map_executable(),
                    "{label}: expected ops().can_map_executable() == false"
                );
                assert!(
                    !dm_file.can_map_executable(),
                    "{label}: expected FileObject::can_map_executable() == false"
                );
                assert_eq!(
                    dm_file.get_memory(current_task, None, ProtectionFlags::READ).unwrap_err(),
                    expected_err,
                    "{label}: get_memory error mismatch"
                );
                assert_exec_preserved_and_non_exec_blocked(label);
            }

            // Swapping back to the executable verity target restores `backing_file()` and `me`.
            resume_with_table(
                &dm_device,
                DmDeviceTable { targets: vec![new_verity_target(backing.clone())], readonly: true },
            );
            assert!(Arc::ptr_eq(&dm_file.ops().backing_file().unwrap(), &backing));
            assert!(dm_file.can_map_executable());
            assert!(smaps_has_vm_flag(&read_smaps_entry(current_task, non_exec_addr), "me"));

            unmap_page(current_task, active_exec_addr);
            unmap_page(current_task, non_exec_addr);

            {
                let mut state = dm_device.state.lock();
                dm_device.remove_active_table(&mut state);
            }
            assert!(dm_file.ops().backing_file().is_none());
            assert!(!dm_file.can_map_executable());
        })
        .await;
    }

    #[::fuchsia::test]
    async fn nested_dm_device_releases_state_lock_before_delegation() {
        spawn_kernel_and_run(async |current_task| {
            let token_event = zx::Event::create();
            let expected_koid = token_event.koid().expect("token event koid");
            let expected_offset = *PAGE_SIZE * 2;
            let backing = anon_test_file(
                current_task,
                Box::new(
                    OverPermissiveBackingOps::new(new_full_rights_memory())
                        .with_file_token(token_event, expected_offset),
                ),
                OpenFlags::RDONLY,
            );
            let inner_device = new_verity_dm_device(backing);
            let inner_dm = open_dm_device_file(current_task, &inner_device, OpenFlags::RDONLY);
            let outer_dm = new_verity_dm_file(current_task, inner_dm.clone(), OpenFlags::RDWR);

            let mem = outer_dm.get_memory(current_task, None, ProtectionFlags::READ).unwrap();
            assert!(mem.get_rights().contains(zx::Rights::READ));
            assert!(
                !mem.get_rights()
                    .intersects(zx::Rights::WRITE | zx::Rights::RESIZE | zx::Rights::EXECUTE)
            );
            assert_eq!(
                outer_dm.get_memory(current_task, None, ProtectionFlags::WRITE).unwrap_err(),
                errno!(EACCES)
            );

            for (label, dm_file) in [("single", &inner_dm), ("nested", &outer_dm)] {
                let file_token = dm_file
                    .get_file_token(current_task)
                    .unwrap_or_else(|e| panic!("{label}: get_file_token failed: {e:?}"));
                assert_eq!(
                    file_token.token.koid().expect("returned token koid"),
                    expected_koid,
                    "{label}: returned token KOID mismatch"
                );
                assert_eq!(
                    file_token.offset, expected_offset,
                    "{label}: returned token offset mismatch"
                );
            }

            assert!(outer_dm.can_map_executable());
            {
                let mut state = inner_device.state.lock();
                inner_device.suspend(&mut state);
            }
            assert!(!outer_dm.can_map_executable());
            {
                let mut state = inner_device.state.lock();
                inner_device.resume(&mut state);
            }
            assert!(outer_dm.can_map_executable());
        })
        .await;
    }

    #[::fuchsia::test]
    async fn dm_device_rejects_cyclic_and_overly_deep_backing_chains() {
        spawn_kernel_and_run(async |current_task| {
            // 1. Direct self-cycle (`dm -> dm`): rejected by both table-load validation and
            // runtime delegation guards.
            let self_device = new_dm_device(None, false);
            let self_file = open_dm_device_file(current_task, &self_device, OpenFlags::RDONLY);
            assert_eq!(validate_verity_block_device(&self_device, &self_file), error!(ELOOP));
            resume_with_table(
                &self_device,
                DmDeviceTable {
                    targets: vec![new_verity_target(self_file.clone())],
                    readonly: true,
                },
            );
            assert_eq!(
                self_file.get_memory(current_task, None, ProtectionFlags::READ).unwrap_err(),
                errno!(ELOOP)
            );
            assert_eq!(self_file.get_file_token(current_task).err(), Some(errno!(ELOOP)));
            {
                let mut state = self_device.state.lock();
                self_device.remove_active_table(&mut state);
            }

            // 2. Indirect cycle formed after table load via an opaque wrapper without
            // `backing_file()` (modeling `dm -> loop -> dm` where `loop` is bound after
            // `DM_TABLE_LOAD`): rejected at runtime with `ELOOP`.
            let late_target = Arc::new(std::sync::OnceLock::new());
            let late_wrapper = anon_test_file(
                current_task,
                Box::new(LateBoundDelegatingOps { target: Arc::clone(&late_target) }),
                OpenFlags::RDONLY,
            );
            let cyclic_device = new_verity_dm_device(late_wrapper);
            let cyclic_file = open_dm_device_file(current_task, &cyclic_device, OpenFlags::RDONLY);
            late_target.set(cyclic_file.clone()).expect("bind late cycle");
            assert_eq!(
                cyclic_file.get_memory(current_task, None, ProtectionFlags::READ).unwrap_err(),
                errno!(ELOOP)
            );
            assert_eq!(cyclic_file.get_file_token(current_task).err(), Some(errno!(ELOOP)));
            {
                let mut state = cyclic_device.state.lock();
                cyclic_device.remove_active_table(&mut state);
            }

            // 3. Indirect 2-device cycle (`dm_a -> dm_b -> dm_a`): rejected by table-load
            // validation on `dm_b`, by `visited` duplicate detection for an unrelated device, and
            // by runtime delegation guards.
            let dm_a = new_dm_device(None, false);
            let dm_a_file = open_dm_device_file(current_task, &dm_a, OpenFlags::RDONLY);
            let dm_b = new_verity_dm_device(dm_a_file.clone());
            let dm_b_file = open_dm_device_file(current_task, &dm_b, OpenFlags::RDONLY);
            assert_eq!(validate_verity_block_device(&dm_a, &dm_b_file), error!(ELOOP));
            resume_with_table(
                &dm_a,
                DmDeviceTable { targets: vec![new_verity_target(dm_b_file)], readonly: true },
            );
            let unrelated_dm = new_dm_device(None, false);
            assert_eq!(validate_verity_block_device(&unrelated_dm, &dm_a_file), error!(ELOOP));
            assert_eq!(
                dm_a_file.get_memory(current_task, None, ProtectionFlags::READ).unwrap_err(),
                errno!(ELOOP)
            );
            assert_eq!(dm_a_file.get_file_token(current_task).err(), Some(errno!(ELOOP)));
            {
                let mut state = dm_a.state.lock();
                dm_a.remove_active_table(&mut state);
            }

            // 4. Bounded nesting depth: `MAX_DM_DELEGATION_DEPTH` nested devices succeed across
            // `get_memory`, `get_file_token`, `read`, and `ioctl`, while
            // `MAX_DM_DELEGATION_DEPTH + 1` fails both table-load validation and all runtime
            // delegation paths with `ELOOP`.
            struct DeepChainLeafOps {
                backing: OverPermissiveBackingOps,
                page_size: usize,
            }

            impl FileOps for DeepChainLeafOps {
                fileops_impl_seekable!();
                fileops_impl_noop_sync!();

                fn read(
                    &self,
                    _file: &FileObject,
                    _current_task: &CurrentTask,
                    offset: usize,
                    data: &mut dyn OutputBuffer,
                ) -> Result<usize, Errno> {
                    if offset >= self.page_size {
                        return Ok(0);
                    }
                    let to_copy = std::cmp::min(data.available(), self.page_size - offset);
                    data.write_all(&vec![0u8; to_copy])
                }

                fn write(
                    &self,
                    _file: &FileObject,
                    _current_task: &CurrentTask,
                    _offset: usize,
                    _data: &mut dyn InputBuffer,
                ) -> Result<usize, Errno> {
                    error!(EACCES)
                }

                fn ioctl(
                    &self,
                    _file: &FileObject,
                    _current_task: &CurrentTask,
                    request: u32,
                    _arg: SyscallArg,
                ) -> Result<SyscallResult, Errno> {
                    assert_eq!(request, 0x1234);
                    Ok(42usize.into())
                }

                fn can_map_executable(&self) -> bool {
                    self.backing.can_map_executable()
                }

                fn get_memory(
                    &self,
                    file: &FileObject,
                    current_task: &CurrentTask,
                    length: Option<usize>,
                    prot: ProtectionFlags,
                ) -> Result<Arc<MemoryObject>, Errno> {
                    self.backing.get_memory(file, current_task, length, prot)
                }

                fn get_file_token(
                    &self,
                    file: &FileObject,
                    current_task: &CurrentTask,
                ) -> Result<FileToken, Errno> {
                    self.backing.get_file_token(file, current_task)
                }
            }

            let token_event = zx::Event::create();
            let expected_koid = token_event.koid().expect("depth token event koid");
            let mut chain_file = anon_test_file(
                current_task,
                Box::new(DeepChainLeafOps {
                    backing: OverPermissiveBackingOps::new(new_full_rights_memory())
                        .with_file_token(token_event, *PAGE_SIZE),
                    page_size: *PAGE_SIZE as usize,
                }),
                OpenFlags::RDONLY,
            );
            let zero_page = vec![0u8; *PAGE_SIZE as usize];
            let mut sha256 = Sha256::default();
            sha256.update(&zero_page);
            let zero_digest = sha256.finish().bytes();
            let zero_params = DmVerityTargetParams {
                version: "1".to_string(),
                block_device_path: "7:0".to_string(),
                hash_device_path: "7:0".to_string(),
                data_block_size: *PAGE_SIZE,
                hash_block_size: *PAGE_SIZE,
                num_data_blocks: 1,
                hash_start_block: 1,
                hash_algorithm: HashAlgorithm::Sha256,
                root_digest: zero_digest.to_vec(),
                salt: Vec::new(),
                optional_params: DmVerityTargetOptionalParams::default(),
            };
            let leaf_template = VerityTarget::create_and_verify(
                zero_params,
                chain_file.clone(),
                zero_digest.to_vec().into_boxed_slice(),
            )
            .expect("create_and_verify deep-chain template");
            let chain_sectors = *PAGE_SIZE / SECTOR_SIZE;
            for _ in 0..MAX_DM_DELEGATION_DEPTH {
                let next_device = new_dm_device(None, false);
                assert_eq!(validate_verity_block_device(&next_device, &chain_file), Ok(()));
                resume_verity_with_backing(&next_device, &leaf_template, chain_sectors, chain_file);
                chain_file = open_dm_device_file(current_task, &next_device, OpenFlags::RDONLY);
            }
            let max_depth_mem =
                chain_file.get_memory(current_task, None, ProtectionFlags::READ).unwrap();
            assert!(max_depth_mem.get_rights().contains(zx::Rights::READ));
            let max_depth_token = chain_file.get_file_token(current_task).unwrap();
            assert_eq!(max_depth_token.token.koid().unwrap(), expected_koid);
            let mut chain_out = VecOutputBuffer::new(*PAGE_SIZE as usize);
            assert_eq!(
                chain_file.ops().read(&chain_file, current_task, 0, &mut chain_out),
                Ok(*PAGE_SIZE as usize)
            );
            assert_eq!(chain_out.data(), zero_page.as_slice());
            assert_eq!(
                chain_file.ops().ioctl(&chain_file, current_task, 0x1234, 0usize.into()),
                Ok(42usize.into())
            );

            let too_deep_device = new_dm_device(None, false);
            assert_eq!(validate_verity_block_device(&too_deep_device, &chain_file), error!(ELOOP));
            resume_verity_with_backing(&too_deep_device, &leaf_template, chain_sectors, chain_file);
            let too_deep_file =
                open_dm_device_file(current_task, &too_deep_device, OpenFlags::RDONLY);
            assert_eq!(
                too_deep_file.get_memory(current_task, None, ProtectionFlags::READ).unwrap_err(),
                errno!(ELOOP)
            );
            assert_eq!(too_deep_file.get_file_token(current_task).err(), Some(errno!(ELOOP)));
            let mut too_deep_out = VecOutputBuffer::new(*PAGE_SIZE as usize);
            assert_eq!(
                too_deep_file.ops().read(&too_deep_file, current_task, 0, &mut too_deep_out),
                error!(ELOOP)
            );
            assert_eq!(
                too_deep_file.ops().ioctl(&too_deep_file, current_task, 0x1234, 0usize.into()),
                error!(ELOOP)
            );
        })
        .await;
    }

    #[::fuchsia::test]
    async fn dm_device_memory_and_token_target_errors() {
        spawn_kernel_and_run(async |current_task| {
            let backing = anon_test_file(
                current_task,
                Box::new(OverPermissiveBackingOps::new(new_full_rights_memory())),
                OpenFlags::RDONLY,
            );

            for (label, table, suspended, expected_err) in unavailable_target_cases(&backing) {
                let dm_file = new_dm_device_file(current_task, table, suspended, OpenFlags::RDONLY);
                assert_eq!(
                    dm_file.get_memory(current_task, None, ProtectionFlags::READ).unwrap_err(),
                    expected_err,
                    "{label}: get_memory error mismatch"
                );
                assert_eq!(
                    dm_file.get_file_token(current_task).err(),
                    Some(expected_err),
                    "{label}: get_file_token error mismatch"
                );
            }
        })
        .await;
    }

    struct LateBoundDelegatingOps {
        target: Arc<std::sync::OnceLock<FileHandle>>,
    }

    impl FileOps for LateBoundDelegatingOps {
        fileops_impl_seekable!();
        fileops_impl_noop_sync!();

        fn read(
            &self,
            _file: &FileObject,
            current_task: &CurrentTask,
            offset: usize,
            data: &mut dyn OutputBuffer,
        ) -> Result<usize, Errno> {
            let target = self.target.get().ok_or_else(|| errno!(EBADF))?;
            target.ops().read(target, current_task, offset, data)
        }

        fn write(
            &self,
            _file: &FileObject,
            _current_task: &CurrentTask,
            _offset: usize,
            _data: &mut dyn InputBuffer,
        ) -> Result<usize, Errno> {
            error!(EACCES)
        }

        fn get_memory(
            &self,
            _file: &FileObject,
            current_task: &CurrentTask,
            length: Option<usize>,
            prot: ProtectionFlags,
        ) -> Result<Arc<MemoryObject>, Errno> {
            self.target.get().ok_or_else(|| errno!(EBADF))?.get_memory(current_task, length, prot)
        }

        fn get_file_token(
            &self,
            _file: &FileObject,
            current_task: &CurrentTask,
        ) -> Result<FileToken, Errno> {
            self.target.get().ok_or_else(|| errno!(EBADF))?.get_file_token(current_task)
        }

        fn ioctl(
            &self,
            _file: &FileObject,
            current_task: &CurrentTask,
            request: u32,
            arg: SyscallArg,
        ) -> Result<SyscallResult, Errno> {
            let target = self.target.get().ok_or_else(|| errno!(EBADF))?;
            target.ops().ioctl(target, current_task, request, arg)
        }
    }
    struct InMemoryBlockOps {
        data: Arc<Vec<u8>>,
        corrupt_first_byte: Arc<AtomicBool>,
        max_read_len: Option<usize>,
    }

    impl FileOps for InMemoryBlockOps {
        fileops_impl_seekable!();
        fileops_impl_noop_sync!();

        fn read(
            &self,
            _file: &FileObject,
            _current_task: &CurrentTask,
            offset: usize,
            data: &mut dyn OutputBuffer,
        ) -> Result<usize, Errno> {
            if offset >= self.data.len() {
                return Ok(0);
            }
            let mut available = std::cmp::min(data.available(), self.data.len() - offset);
            if let Some(cap) = self.max_read_len {
                available = std::cmp::min(available, cap);
            }
            if offset == 0 && available > 0 && self.corrupt_first_byte.load(Ordering::Relaxed) {
                let mut mutated = self.data[..available].to_vec();
                mutated[0] ^= 0xff;
                return data.write_all(&mutated);
            }
            data.write_all(&self.data[offset..offset + available])
        }

        fn write(
            &self,
            _file: &FileObject,
            _current_task: &CurrentTask,
            _offset: usize,
            _data: &mut dyn InputBuffer,
        ) -> Result<usize, Errno> {
            error!(EACCES)
        }
    }

    fn build_sha256_merkle_tree(data: &[u8], block_size: usize, salt: &[u8]) -> (Vec<u8>, String) {
        assert!(data.len() > block_size && data.len().is_multiple_of(block_size));
        let hash_block = |block: &[u8]| -> [u8; 32] {
            let mut hasher = Sha256::default();
            hasher.update(salt);
            hasher.update(block);
            hasher.finish().bytes()
        };
        let hash_level = |input: &[u8]| -> Vec<u8> {
            let mut level = Vec::new();
            for chunk in input.chunks(block_size) {
                level.extend_from_slice(&hash_block(chunk));
            }
            let padded_len = level.len().next_multiple_of(block_size);
            level.resize(padded_len, 0);
            level
        };

        let mut levels = vec![hash_level(data)];
        while levels.last().expect("non-empty levels").len() > block_size {
            levels.push(hash_level(levels.last().expect("non-empty levels")));
        }

        let root_hash = hash_block(levels.last().expect("non-empty levels"));
        // dm-verity stores levels top-down: root block first, leaf blocks last.
        let mut tree = Vec::new();
        for level in levels.iter().rev() {
            tree.extend_from_slice(level);
        }
        (tree, hex::encode(&root_hash))
    }

    fn install_test_block_devices(current_task: &CurrentTask, loop_devices: Vec<(u32, Vec<u8>)>) {
        let _ = install_test_block_devices_with_corrupt_flags(current_task, loop_devices);
    }

    fn install_test_block_devices_with_corrupt_flags(
        current_task: &CurrentTask,
        loop_devices: Vec<(u32, Vec<u8>)>,
    ) -> BTreeMap<u32, Arc<AtomicBool>> {
        install_test_block_devices_with_caps(
            current_task,
            loop_devices.into_iter().map(|(minor, bytes)| (minor, bytes, None)).collect(),
        )
    }

    fn install_test_block_devices_with_caps(
        current_task: &CurrentTask,
        loop_devices: Vec<(u32, Vec<u8>, Option<usize>)>,
    ) -> BTreeMap<u32, Arc<AtomicBool>> {
        let mut devices_map: BTreeMap<u32, (Arc<Vec<u8>>, Arc<AtomicBool>, Option<usize>)> =
            BTreeMap::new();
        let mut corrupt_flags = BTreeMap::new();
        for (minor, bytes, max_read_len) in loop_devices {
            let flag = Arc::new(AtomicBool::new(false));
            devices_map.insert(minor, (Arc::new(bytes), Arc::clone(&flag), max_read_len));
            corrupt_flags.insert(minor, flag);
        }

        let registry_map = Arc::new(devices_map);
        let registry_map_clone = Arc::clone(&registry_map);
        current_task
            .kernel()
            .device_registry
            .register_major(
                "test-loop".into(),
                DeviceMode::Block,
                LOOP_MAJOR,
                move |_current_task: &CurrentTask,
                      id: DeviceId,
                      _node: &NamespaceNode,
                      _flags: OpenFlags|
                      -> Result<Box<dyn FileOps>, Errno> {
                    let Some((data, corrupt_first_byte, max_read_len)) =
                        registry_map_clone.get(&id.minor())
                    else {
                        return error!(ENODEV);
                    };
                    Ok(Box::new(InMemoryBlockOps {
                        data: Arc::clone(data),
                        corrupt_first_byte: Arc::clone(corrupt_first_byte),
                        max_read_len: *max_read_len,
                    }))
                },
            )
            .expect("register test loop major");

        let root = current_task.fs().root();
        let dev_dir = root
            .create_node(current_task, "dev".into(), mode!(IFDIR, 0o755), DeviceId::NONE)
            .expect("create /dev");
        let block_dir = dev_dir
            .create_node(current_task, "block".into(), mode!(IFDIR, 0o755), DeviceId::NONE)
            .expect("create /dev/block");
        let tmp_dir = root
            .create_node(current_task, "tmp".into(), mode!(IFDIR, 0o755), DeviceId::NONE)
            .expect("create /tmp");
        dev_dir
            .create_node(current_task, "null".into(), mode!(IFCHR, 0o666), DeviceId::NULL)
            .expect("create /dev/null");
        tmp_dir
            .create_node(current_task, "regular".into(), mode!(IFREG, 0o644), DeviceId::NONE)
            .expect("create /tmp/regular");
        tmp_dir
            .create_node(current_task, "fifo".into(), mode!(IFIFO, 0o600), DeviceId::NONE)
            .expect("create /tmp/fifo");

        for &minor in registry_map.keys() {
            let name = format!("loop{minor}");
            let dev_id = DeviceId::new(LOOP_MAJOR, minor);
            dev_dir
                .create_node(current_task, name.as_str().into(), mode!(IFBLK, 0o600), dev_id)
                .expect("create /dev/loopN");
            block_dir
                .create_node(current_task, name.as_str().into(), mode!(IFBLK, 0o600), dev_id)
                .expect("create /dev/block/loopN");
        }
        corrupt_flags
    }

    #[::fuchsia::test]
    async fn verity_digest_and_salt_parsing_and_formatting() {
        let root_hex = "01".repeat(HashAlgorithm::Sha256.digest_len());
        let sha512_root_hex = "02".repeat(HashAlgorithm::Sha512.digest_len());
        let non_hex_sha256 = "zz".repeat(HashAlgorithm::Sha256.digest_len());
        let short_sha256 = "01".repeat(HashAlgorithm::Sha256.digest_len() - 1);
        let long_sha256 = "01".repeat(HashAlgorithm::Sha256.digest_len() + 1);
        let long_sha512 = "02".repeat(HashAlgorithm::Sha512.digest_len() + 1);

        // Empty, "-", non-hex, odd-length, or wrong-length digest/salt tokens are rejected
        // (including length mismatches for both SHA-256 and SHA-512 checked before hex decoding).
        for (algo, digest, salt) in [
            (HashAlgorithm::Sha256, "", "aa"),
            (HashAlgorithm::Sha256, "-", "aa"),
            (HashAlgorithm::Sha256, "zzzz", "aa"),
            (HashAlgorithm::Sha256, non_hex_sha256.as_str(), "aa"),
            (HashAlgorithm::Sha256, "abc", "aa"),
            (HashAlgorithm::Sha256, short_sha256.as_str(), "aa"),
            (HashAlgorithm::Sha256, long_sha256.as_str(), "aa"),
            (HashAlgorithm::Sha256, sha512_root_hex.as_str(), "aa"),
            (HashAlgorithm::Sha512, root_hex.as_str(), "aa"),
            (HashAlgorithm::Sha512, long_sha512.as_str(), "aa"),
            (HashAlgorithm::Sha256, root_hex.as_str(), ""),
            (HashAlgorithm::Sha256, root_hex.as_str(), "zzzz"),
            (HashAlgorithm::Sha256, root_hex.as_str(), "a"),
        ] {
            assert_eq!(
                parse_verity_digest_and_salt(digest, salt, algo).unwrap_err(),
                errno!(EINVAL),
                "algo={algo:?}, digest={digest:?}, salt={salt:?}"
            );
        }

        // "-" parses as an empty salt; hex strings (including uppercase) decode into raw bytes.
        let (decoded_digest, empty_salt) =
            parse_verity_digest_and_salt(&root_hex, "-", HashAlgorithm::Sha256)
                .expect("parse '-' salt");
        assert_eq!(decoded_digest, vec![0x01u8; HashAlgorithm::Sha256.digest_len()]);
        assert!(empty_salt.is_empty());

        let (decoded_digest, decoded_salt) =
            parse_verity_digest_and_salt(&root_hex, "aabb", HashAlgorithm::Sha256)
                .expect("parse hex salt");
        assert_eq!(decoded_digest, vec![0x01u8; HashAlgorithm::Sha256.digest_len()]);
        assert_eq!(decoded_salt, vec![0xaa, 0xbb]);

        let (sha512_digest, sha512_empty_salt) =
            parse_verity_digest_and_salt(&sha512_root_hex, "-", HashAlgorithm::Sha512)
                .expect("parse sha512 '-' salt");
        assert_eq!(sha512_digest, vec![0x02u8; HashAlgorithm::Sha512.digest_len()]);
        assert!(sha512_empty_salt.is_empty());

        let upper_root_hex = "AB".repeat(HashAlgorithm::Sha256.digest_len());
        let (upper_digest, upper_salt) =
            parse_verity_digest_and_salt(&upper_root_hex, "AAFF", HashAlgorithm::Sha256)
                .expect("parse uppercase hex");
        assert_eq!(upper_digest, vec![0xabu8; HashAlgorithm::Sha256.digest_len()]);
        assert_eq!(upper_salt, vec![0xaa, 0xff]);

        spawn_kernel_and_run(async |current_task| {
            // Positive multi-block (`num_data_blocks = 2`) `parse_parameter_string` tests with
            // real in-memory backing devices, ensuring `MerkleVerifier` hashes multiple leaves
            // with the empty (`"-"`) and hex salts and verifying `parameter_string()` formatting.
            let mut data = vec![0x11u8; 4096];
            data.extend_from_slice(&[0x22u8; 4096]);
            let (empty_salt_tree, empty_salt_root_hex) = build_sha256_merkle_tree(&data, 4096, b"");
            let (salted_tree, salted_root_hex) =
                build_sha256_merkle_tree(&data, 4096, &[0xaa, 0xff]);
            install_test_block_devices(
                current_task,
                vec![(0, data.clone()), (1, empty_salt_tree), (2, salted_tree)],
            );
            let dm_device = new_dm_device(None, false);

            let empty_salt_param =
                format!("1 /dev/loop0 /dev/loop1 4096 4096 2 0 sha256 {empty_salt_root_hex} -");
            let TargetType::Verity(empty_salt_target) = parse_parameter_string(
                current_task,
                &dm_device,
                "verity",
                &empty_salt_param,
                2 * 8,
                DeviceMapperFlags::READONLY,
            )
            .expect("parse multi-block verity target with '-' empty salt") else {
                panic!("expected verity target");
            };
            assert_eq!(
                empty_salt_target.parameter_string(),
                format!("1 7:0 7:1 4096 4096 2 0 sha256 {empty_salt_root_hex} -")
            );
            empty_salt_target
                .verifier
                .verify(0, &data[..4096])
                .expect("verify block 0 with empty salt");
            empty_salt_target
                .verifier
                .verify(4096, &data[4096..])
                .expect("verify block 1 with empty salt");
            let mut corrupted_block = data[..4096].to_vec();
            corrupted_block[0] ^= 0xff;
            assert!(
                empty_salt_target.verifier.verify(0, &corrupted_block).is_err(),
                "corrupted data block must fail verification"
            );

            // Supplying a non-empty salt against the empty-salt tree must fail root verification.
            let wrong_salt_param =
                format!("1 /dev/loop0 /dev/loop1 4096 4096 2 0 sha256 {empty_salt_root_hex} aaff");
            assert_eq!(
                parse_parameter_string(
                    current_task,
                    &dm_device,
                    "verity",
                    &wrong_salt_param,
                    2 * 8,
                    DeviceMapperFlags::READONLY,
                )
                .unwrap_err(),
                errno!(EINVAL)
            );

            // Uppercase hex root digest and salt parse cleanly and normalize to lowercase in
            // `parameter_string()`.
            let upper_salted_param = format!(
                "1 /dev/loop0 /dev/loop2 4096 4096 2 0 sha256 {} AAFF",
                salted_root_hex.to_ascii_uppercase()
            );
            let TargetType::Verity(upper_salted_target) = parse_parameter_string(
                current_task,
                &dm_device,
                "verity",
                &upper_salted_param,
                2 * 8,
                DeviceMapperFlags::READONLY,
            )
            .expect("parse multi-block verity target with uppercase hex digest and salt") else {
                panic!("expected verity target");
            };
            assert_eq!(
                upper_salted_target.parameter_string(),
                format!("1 7:0 7:2 4096 4096 2 0 sha256 {salted_root_hex} aaff")
            );
            upper_salted_target
                .verifier
                .verify(0, &data[..4096])
                .expect("verify block 0 with hex salt");
            upper_salted_target
                .verifier
                .verify(4096, &data[4096..])
                .expect("verify block 1 with hex salt");
        })
        .await;
    }

    #[::fuchsia::test]
    fn test_size_of_merkle_tree_preceding_leaf_nodes() {
        // Single-block leaf layer has no preceding levels.
        assert_eq!(size_of_merkle_tree_preceding_leaf_nodes(4096, 32, 4096), Ok(0));
        // 2 leaf blocks (8192 bytes) -> 1 parent block (4096 bytes) for SHA-256/4 KiB.
        assert_eq!(size_of_merkle_tree_preceding_leaf_nodes(8192, 32, 4096), Ok(4096));
        // 129 leaf blocks -> level 1 has 2 blocks (8192 bytes), level 0 has 1 block (4096 bytes).
        assert_eq!(
            size_of_merkle_tree_preceding_leaf_nodes(129 * 4096, 32, 4096),
            Ok(2 * 4096 + 4096)
        );
        // SHA-512 with 4 KiB blocks (64 hashes/block): 65 leaf blocks -> 2 + 1 preceding blocks.
        assert_eq!(
            size_of_merkle_tree_preceding_leaf_nodes(65 * 4096, 64, 4096),
            Ok(2 * 4096 + 4096)
        );

        // Degenerate or invalid parameters must return EINVAL immediately without looping or
        // dividing by zero.
        assert_eq!(size_of_merkle_tree_preceding_leaf_nodes(8192, 32, 0), error!(EINVAL));
        assert_eq!(size_of_merkle_tree_preceding_leaf_nodes(8192, 0, 4096), error!(EINVAL));
        assert_eq!(size_of_merkle_tree_preceding_leaf_nodes(8192, 32, 1), error!(EINVAL));
        assert_eq!(size_of_merkle_tree_preceding_leaf_nodes(8192, 32, 32), error!(EINVAL));
        assert_eq!(size_of_merkle_tree_preceding_leaf_nodes(8192, 64, 64), error!(EINVAL));
        assert_eq!(size_of_merkle_tree_preceding_leaf_nodes(8192, 32, 96), error!(EINVAL));
        assert_eq!(size_of_merkle_tree_preceding_leaf_nodes(8192, 32, 4097), error!(EINVAL));
    }

    #[::fuchsia::test]
    fn test_parse_verity_params_validation() {
        let root = "00".repeat(32);

        // Fewer than 10 mandatory tokens (including trailing whitespace).
        for short in [
            "",
            "1",
            "1 7:0 7:1 4096 4096 1 0 sha256",
            &format!("1 7:0 7:1 4096 4096 1 0 sha256 {root}"),
            &format!("1 7:0 7:1 4096 4096 1 0 sha256 {root}   "),
        ] {
            assert_eq!(parse_verity_params(short).unwrap_err(), errno!(EINVAL), "short={short:?}");
        }

        // Version checks.
        assert_eq!(
            parse_verity_params(&format!("0 7:0 7:1 4096 4096 1 0 sha256 {root} aa")).unwrap_err(),
            errno!(ENOTSUP)
        );
        assert_eq!(
            parse_verity_params(&format!("2 7:0 7:1 4096 4096 1 0 sha256 {root} aa")).unwrap_err(),
            errno!(EINVAL)
        );
        assert_eq!(
            parse_verity_params(&format!("bad 7:0 7:1 4096 4096 1 0 sha256 {root} aa"))
                .unwrap_err(),
            errno!(EINVAL)
        );

        // Non-numeric / negative / overflowing u64 fields.
        for bad_num in ["bad", "-1", "+1", "18446744073709551616"] {
            assert_eq!(
                parse_verity_params(&format!("1 7:0 7:1 {bad_num} 4096 1 0 sha256 {root} aa"))
                    .unwrap_err(),
                errno!(EINVAL)
            );
            assert_eq!(
                parse_verity_params(&format!("1 7:0 7:1 4096 {bad_num} 1 0 sha256 {root} aa"))
                    .unwrap_err(),
                errno!(EINVAL)
            );
            assert_eq!(
                parse_verity_params(&format!("1 7:0 7:1 4096 4096 {bad_num} 0 sha256 {root} aa"))
                    .unwrap_err(),
                errno!(EINVAL)
            );
            assert_eq!(
                parse_verity_params(&format!("1 7:0 7:1 4096 4096 1 {bad_num} sha256 {root} aa"))
                    .unwrap_err(),
                errno!(EINVAL)
            );
        }

        // Unsupported hash algorithm.
        assert_eq!(
            parse_verity_params(&format!("1 7:0 7:1 4096 4096 1 0 md5 {root} aa")).unwrap_err(),
            errno!(ENOTSUP)
        );

        // Optional argument counts and trailing tokens.
        assert_eq!(
            parse_verity_params(&format!("1 7:0 7:1 4096 4096 1 0 sha256 {root} aa 1"))
                .unwrap_err(),
            errno!(EINVAL)
        );
        assert_eq!(
            parse_verity_params(&format!(
                "1 7:0 7:1 4096 4096 1 0 sha256 {root} aa 2 ignore_zero_blocks"
            ))
            .unwrap_err(),
            errno!(EINVAL)
        );
        assert_eq!(
            parse_verity_params(&format!("1 7:0 7:1 4096 4096 1 0 sha256 {root} aa 0 trailing"))
                .unwrap_err(),
            errno!(EINVAL)
        );
        assert_eq!(
            parse_verity_params(&format!(
                "1 7:0 7:1 4096 4096 1 0 sha256 {root} aa 1 ignore_zero_blocks trailing"
            ))
            .unwrap_err(),
            errno!(EINVAL)
        );
        assert_eq!(
            parse_verity_params(&format!(
                "1 7:0 7:1 4096 4096 1 0 sha256 {root} aa badcount ignore_zero_blocks"
            ))
            .unwrap_err(),
            errno!(EINVAL)
        );
        assert_eq!(
            parse_verity_params(&format!(
                "1 7:0 7:1 4096 4096 1 0 sha256 {root} aa 18446744073709551615"
            ))
            .unwrap_err(),
            errno!(EINVAL)
        );
        assert_eq!(
            parse_verity_params(&format!(
                "1 7:0 7:1 4096 4096 1 0 sha256 {root} aa 2 restart_on_corruption restart_on_corruption"
            ))
            .unwrap_err(),
            errno!(EINVAL)
        );
        let p3 = parse_verity_params(&format!(
            "1 7:0 7:1 4096 4096 1 0 sha256 {root} aa 3 ignore_zero_blocks restart_on_corruption ignore_zero_blocks"
        ))
        .expect("repeated ignore_zero_blocks");
        assert!(p3.optional_params.ignore_zero_blocks);
        assert!(p3.optional_params.restart_on_corruption);
        assert_eq!(
            parse_verity_params(&format!(
                "1 7:0 7:1 4096 4096 1 0 sha256 {root} aa 1 unknown_flag"
            ))
            .unwrap_err(),
            errno!(ENOTSUP)
        );
        assert_eq!(
            parse_verity_params(&format!(
                "1 7:0 7:1 4096 4096 1 0 sha256 {root} aa 2 restart_on_corruption unknown_flag"
            ))
            .unwrap_err(),
            errno!(ENOTSUP)
        );

        // Invalid block sizes, malformed digest/salt, and zero data blocks fail before optional
        // flags are parsed.
        assert_eq!(
            parse_verity_params(&format!("1 7:0 7:1 0 4096 1 0 sha256 {root} aa 1 unknown_flag"))
                .unwrap_err(),
            errno!(EINVAL)
        );
        assert_eq!(
            parse_verity_params(&format!("1 7:0 7:1 4096 512 1 0 sha256 {root} aa 1")).unwrap_err(),
            errno!(ENOTSUP)
        );
        assert_eq!(
            parse_verity_params("1 7:0 7:1 4096 4096 1 0 sha256 00 aa 1 unknown_flag").unwrap_err(),
            errno!(EINVAL)
        );
        assert_eq!(
            parse_verity_params(&format!(
                "1 7:0 7:1 4096 4096 1 0 sha256 {root} zzzz 1 unknown_flag"
            ))
            .unwrap_err(),
            errno!(EINVAL)
        );
        assert_eq!(
            parse_verity_params(&format!(
                "1 7:0 7:1 4096 4096 0 0 sha256 {root} aa 1 unknown_flag"
            ))
            .unwrap_err(),
            errno!(EINVAL)
        );

        // Valid optional arguments: explicit 0 and 2 flags, plus hex / empty ("-") salt decoding.
        let p0 = parse_verity_params(&format!("1 7:0 7:1 4096 4096 1 0 sha256 {root} aa 0"))
            .expect("0 optional args");
        assert_eq!(p0.optional_params, DmVerityTargetOptionalParams::default());
        assert_eq!(p0.root_digest, vec![0u8; 32]);
        assert_eq!(p0.salt, vec![0xaa]);

        let p_no_salt = parse_verity_params(&format!("1  7:0  7:1  4096 4096 1 0 sha256 {root} -"))
            .expect("empty salt with extra spaces");
        assert_eq!(p_no_salt.root_digest, vec![0u8; 32]);
        assert!(p_no_salt.salt.is_empty());

        let p2 = parse_verity_params(&format!(
            "1 7:0 7:1 4096 4096 1 0 sha256 {root} aabb 2 ignore_zero_blocks restart_on_corruption"
        ))
        .expect("2 optional args");
        assert!(p2.optional_params.ignore_zero_blocks);
        assert!(p2.optional_params.restart_on_corruption);
        assert_eq!(p2.salt, vec![0xaa, 0xbb]);

        // "-", wrong-length, odd-length, or non-hex root digests and odd-length salts are rejected.
        let odd_root = "0".repeat(63);
        let non_hex_root = "zz".repeat(32);
        let short_root = "01".repeat(31);
        let long_root = "01".repeat(33);
        for bad_hex in [
            "1 7:0 7:1 4096 4096 1 0 sha256 - aa".to_string(),
            format!("1 7:0 7:1 4096 4096 1 0 sha256 {odd_root} aa"),
            format!("1 7:0 7:1 4096 4096 1 0 sha256 {non_hex_root} aa"),
            format!("1 7:0 7:1 4096 4096 1 0 sha256 {short_root} aa"),
            format!("1 7:0 7:1 4096 4096 1 0 sha256 {long_root} aa"),
            format!("1 7:0 7:1 4096 4096 1 0 sha512 {root} aa"),
            format!("1 7:0 7:1 4096 4096 1 0 sha256 {root} a"),
        ] {
            assert_eq!(
                parse_verity_params(&bad_hex).unwrap_err(),
                errno!(EINVAL),
                "bad_hex={bad_hex:?}"
            );
        }
    }

    #[::fuchsia::test]
    async fn test_open_device_validation() {
        spawn_kernel_and_run(async |current_task| {
            install_test_block_devices(
                current_task,
                vec![(0, vec![0u8; 4096]), (1, vec![0u8; 4096])],
            );

            // Register DEVICE_MAPPER_MAJOR for testing 254:N lookup (both /dev/dm-0 and
            // /dev/block/dm-1 fallback).
            device_mapper_init(current_task.kernel()).expect("device_mapper_init");

            let dev_dir = current_task.lookup_path_from_root("/dev".into()).expect("/dev");
            let block_dir =
                current_task.lookup_path_from_root("/dev/block".into()).expect("/dev/block");

            // Symlink to a block device must resolve and succeed.
            block_dir
                .create_symlink(current_task, "loop0-link".into(), "/dev/loop0".into())
                .expect("create /dev/block/loop0-link");

            // Remove /dev/loop1 so "7:1" exercises the /dev/block/loop1 fallback path.
            dev_dir
                .unlink(
                    current_task,
                    "loop1".into(),
                    UnlinkKind::NonDirectory,
                    DirectoryMode::AllowAny,
                )
                .expect("unlink /dev/loop1");

            // Create /dev/dm-0 (primary) and /dev/block/dm-1 (fallback only).
            dev_dir
                .create_node(
                    current_task,
                    "dm-0".into(),
                    mode!(IFBLK, 0o600),
                    DeviceId::new(DEVICE_MAPPER_MAJOR, 0),
                )
                .expect("create /dev/dm-0");
            block_dir
                .create_node(
                    current_task,
                    "dm-1".into(),
                    mode!(IFBLK, 0o600),
                    DeviceId::new(DEVICE_MAPPER_MAJOR, 1),
                )
                .expect("create /dev/block/dm-1");

            // Create /dev/loop2 with a mismatched rdev (minor 99) so "7:2" exercises the
            // `info.rdev != expected_dev_id` check without opening the node.
            dev_dir
                .create_node(
                    current_task,
                    "loop2".into(),
                    mode!(IFBLK, 0o600),
                    DeviceId::new(LOOP_MAJOR, 99),
                )
                .expect("create mismatched /dev/loop2");

            // Valid formats: /dev/loopN, /dev/block/loopN, symlink, and MAJOR:MINOR.
            for path in ["/dev/loop0", "/dev/block/loop0", "/dev/block/loop0-link", "7:0"] {
                let (dev_id, _handle) =
                    open_device(current_task, path).unwrap_or_else(|e| panic!("{path}: {e:?}"));
                assert_eq!(dev_id, DeviceId::new(LOOP_MAJOR, 0), "{path}");
            }

            // Fallback path for LOOP_MAJOR ("7:1" -> /dev/block/loop1).
            let (dev_id, _handle) = open_device(current_task, "7:1").expect("7:1 fallback");
            assert_eq!(dev_id, DeviceId::new(LOOP_MAJOR, 1));

            // DEVICE_MAPPER_MAJOR lookup: primary /dev/dm-0 and fallback /dev/block/dm-1.
            let (dev_id, _handle) = open_device(current_task, "254:0").expect("254:0 primary");
            assert_eq!(dev_id, DeviceId::new(DEVICE_MAPPER_MAJOR, 0));
            let (dev_id, _handle) = open_device(current_task, "254:1").expect("254:1 fallback");
            assert_eq!(dev_id, DeviceId::new(DEVICE_MAPPER_MAJOR, 1));

            // Mismatched rdev must be rejected with ENODEV.
            assert_eq!(open_device(current_task, "7:2").unwrap_err(), errno!(ENODEV));

            // Non-block nodes (char device without registered driver, regular file, and FIFO)
            // must return ENOTBLK without opening or blocking.
            assert_eq!(open_device(current_task, "/dev/null").unwrap_err(), errno!(ENOTBLK));
            assert_eq!(open_device(current_task, "/tmp/regular").unwrap_err(), errno!(ENOTBLK));
            assert_eq!(open_device(current_task, "/tmp/fifo").unwrap_err(), errno!(ENOTBLK));

            // Relative path containing a colon resolves as a filesystem path, not MAJOR:MINOR.
            let root = current_task.fs().root();
            root.create_node(
                current_task,
                "blk:0".into(),
                mode!(IFBLK, 0o600),
                DeviceId::new(LOOP_MAJOR, 0),
            )
            .expect("create ./blk:0");
            let (dev_id, _handle) = open_device(current_task, "./blk:0").expect("./blk:0");
            assert_eq!(dev_id, DeviceId::new(LOOP_MAJOR, 0));
            assert_eq!(open_device(current_task, "./missing:0").unwrap_err(), errno!(ENOENT));

            // Malformed paths and MAJOR:MINOR strings must return errors without panicking.
            assert_eq!(open_device(current_task, "").unwrap_err(), errno!(EINVAL));
            assert_eq!(open_device(current_task, "/dev/loop").unwrap_err(), errno!(ENOENT));
            assert_eq!(open_device(current_task, "/dev/loopbad").unwrap_err(), errno!(ENOENT));
            assert_eq!(open_device(current_task, "/dev/foo:bar").unwrap_err(), errno!(ENOENT));
            assert_eq!(open_device(current_task, "7:bad").unwrap_err(), errno!(EINVAL));
            assert_eq!(open_device(current_task, "7:0:1").unwrap_err(), errno!(EINVAL));
            assert_eq!(open_device(current_task, ":0").unwrap_err(), errno!(EINVAL));
            assert_eq!(open_device(current_task, "7:").unwrap_err(), errno!(EINVAL));
            assert_eq!(open_device(current_task, "-7:0").unwrap_err(), errno!(EINVAL));
            assert_eq!(
                open_device(current_task, "7:99999999999999999999").unwrap_err(),
                errno!(EINVAL)
            );
            assert_eq!(open_device(current_task, "1:3").unwrap_err(), errno!(ENODEV));
            assert_eq!(open_device(current_task, "8:0").unwrap_err(), errno!(ENODEV));
            assert_eq!(open_device(current_task, "7:99").unwrap_err(), errno!(ENOENT));

            // Access checks enforced on open (`MountFlags::NODEV` and unprivileged creds).
            let nodev_dir = root
                .create_node(current_task, "nodev_mnt".into(), mode!(IFDIR, 0o755), DeviceId::NONE)
                .expect("create /nodev_mnt");
            nodev_dir
                .mount(
                    WhatToMount::Fs(TmpFs::new_fs(current_task.kernel())),
                    MountpointFlags::NODEV,
                )
                .expect("mount nodev tmpfs");
            let mounted_nodev =
                current_task.lookup_path_from_root("/nodev_mnt".into()).expect("/nodev_mnt");
            mounted_nodev
                .create_node(
                    current_task,
                    "loop0".into(),
                    mode!(IFBLK, 0o600),
                    DeviceId::new(LOOP_MAJOR, 0),
                )
                .expect("create /nodev_mnt/loop0");
            assert_eq!(open_device(current_task, "/nodev_mnt/loop0").unwrap_err(), errno!(EACCES));

            current_task.set_creds(Credentials::with_ids(1000, 1000));
            let unpriv_err = open_device(current_task, "/dev/loop0").unwrap_err();
            current_task.set_creds(Credentials::clone(&Credentials::root()));
            assert_eq!(unpriv_err, errno!(EACCES));
        })
        .await;
    }

    #[::fuchsia::test]
    async fn test_parse_parameter_string_bounds_and_short_hash_device() {
        spawn_kernel_and_run(async |current_task| {
            let block_size = 4096usize;
            let data = vec![0x42u8; block_size * 2];
            let salt = b"\xaa\xbb";
            let (tree, root_hex) = build_sha256_merkle_tree(&data, block_size, salt);
            let short_tree = tree[..block_size / 2].to_vec();
            let mut combined_data_and_tree = data.clone();
            combined_data_and_tree.extend_from_slice(&tree);

            install_test_block_devices(
                current_task,
                vec![
                    (0, data.clone()),
                    (1, tree),
                    (2, short_tree),
                    (4, combined_data_and_tree),
                ],
            );
            device_mapper_init(current_task.kernel()).expect("device_mapper_init");
            let dev_dir = current_task.lookup_path_from_root("/dev".into()).expect("/dev");
            dev_dir
                .create_node(
                    current_task,
                    "dm-0".into(),
                    mode!(IFBLK, 0o600),
                    DeviceId::new(DEVICE_MAPPER_MAJOR, 0),
                )
                .expect("create /dev/dm-0");
            let registry = current_task.kernel().expando.get::<DeviceMapperRegistry>();
            let dm_device =
                registry.get_or_create_by_minor(current_task, 0).expect("dm-0");
            let valid_sectors = (block_size as u64 * 2) / SECTOR_SIZE;

            // Invalid block sizes (0, <= hash_size, non-power-of-two, out of range).
            for (dbs, hbs, algo, digest) in [
                ("0", "4096", "sha256", root_hex.as_str()),
                ("4096", "0", "sha256", root_hex.as_str()),
                ("4096", "1", "sha256", root_hex.as_str()),
                ("4096", "32", "sha256", root_hex.as_str()),
                ("4096", "64", "sha512", &"00".repeat(64)),
                ("256", "4096", "sha256", root_hex.as_str()),
                ("4096", "256", "sha256", root_hex.as_str()),
                ("513", "4096", "sha256", root_hex.as_str()),
                ("4096", "4097", "sha256", root_hex.as_str()),
                ("131072", "4096", "sha256", root_hex.as_str()),
                ("4096", "131072", "sha256", root_hex.as_str()),
            ] {
                let param = format!("1 7:0 7:1 {dbs} {hbs} 2 0 {algo} {digest} aabb");
                assert_eq!(
                    parse_parameter_string(
                        current_task,
                        &dm_device,
                        "verity",
                        &param,
                        valid_sectors,
                        DeviceMapperFlags::READONLY,
                    )
                    .unwrap_err(),
                    errno!(EINVAL),
                    "expected EINVAL for dbs={dbs}, hbs={hbs}, algo={algo}"
                );
            }

            // Individually valid but unequal data_block_size and hash_block_size return ENOTSUP.
            for (dbs, hbs) in [("4096", "512"), ("512", "4096")] {
                let param = format!("1 7:0 7:1 {dbs} {hbs} 2 0 sha256 {root_hex} aabb");
                assert_eq!(
                    parse_parameter_string(
                        current_task,
                        &dm_device,
                        "verity",
                        &param,
                        valid_sectors,
                        DeviceMapperFlags::READONLY,
                    )
                    .unwrap_err(),
                    errno!(ENOTSUP),
                    "expected ENOTSUP for dbs={dbs}, hbs={hbs}"
                );
            }

            // Malformed root_digest or salt must fail with EINVAL before opening devices (passing
            // nonexistent device paths that would otherwise return ENOENT).
            for (digest, salt_str) in [("-", "aabb"), (root_hex.as_str(), "zzzz")] {
                let param = format!(
                    "1 /nonexistent/data /nonexistent/hash 4096 4096 2 0 sha256 {digest} {salt_str}"
                );
                assert_eq!(
                    parse_parameter_string(
                        current_task,
                        &dm_device,
                        "verity",
                        &param,
                        valid_sectors,
                        DeviceMapperFlags::READONLY,
                    )
                    .unwrap_err(),
                    errno!(EINVAL),
                    "expected fast-fail EINVAL for digest={digest}, salt={salt_str}"
                );
            }

            // Overflowing end_offset (exceeding isize::MAX / MAX_LFS_FILESIZE) must also fail
            // with EINVAL before opening devices.
            let max_offset_hash_start = (isize::MAX as u64) / 4096;
            let overflow_end_param = format!(
                "1 /nonexistent/data /nonexistent/hash 4096 4096 2 {max_offset_hash_start} sha256 {root_hex} aabb"
            );
            assert_eq!(
                parse_parameter_string(
                    current_task,
                    &dm_device,
                    "verity",
                    &overflow_end_param,
                    valid_sectors,
                    DeviceMapperFlags::READONLY,
                )
                .unwrap_err(),
                errno!(EINVAL)
            );

            // Zero data blocks.
            assert_eq!(
                parse_parameter_string(
                    current_task,
                    &dm_device,
                    "verity",
                    &format!("1 7:0 7:1 4096 4096 0 0 sha256 {root_hex} aabb"),
                    valid_sectors,
                    DeviceMapperFlags::READONLY,
                )
                .unwrap_err(),
                errno!(EINVAL)
            );

            // Verity target without DM_READONLY_FLAG and target sector length checks (exceeding
            // verity data size, misaligned to data_block_size, or overflowing max sectors / byte
            // conversion) must fail with EINVAL before opening devices.
            let nonexistent_param = format!(
                "1 /nonexistent/data /nonexistent/hash 4096 4096 2 0 sha256 {root_hex} aabb"
            );
            assert_eq!(
                parse_parameter_string(
                    current_task,
                    &dm_device,
                    "verity",
                    &nonexistent_param,
                    valid_sectors,
                    DeviceMapperFlags::empty(),
                )
                .unwrap_err(),
                errno!(EINVAL)
            );
            for bad_sectors in [
                valid_sectors + 8,
                valid_sectors - 1,
                (i64::MAX as u64) / SECTOR_SIZE + 1,
                u64::MAX,
            ] {
                assert_eq!(
                    parse_parameter_string(
                        current_task,
                        &dm_device,
                        "verity",
                        &nonexistent_param,
                        bad_sectors,
                        DeviceMapperFlags::READONLY,
                    )
                    .unwrap_err(),
                    errno!(EINVAL),
                    "expected EINVAL for bad_sectors={bad_sectors}"
                );
            }

            // Overflowing num_data_blocks, overflowing hash_start_block, and leaf_nodes_size cap.
            for (num_blocks, hash_start) in [
                (u64::MAX.to_string(), "0".to_string()),
                ((u64::MAX / 4096 + 1).to_string(), "0".to_string()),
                ("1000000000".to_string(), "0".to_string()),
                ("2".to_string(), u64::MAX.to_string()),
                ("2".to_string(), (u64::MAX / 4096).to_string()),
            ] {
                let param =
                    format!("1 7:0 7:1 4096 4096 {num_blocks} {hash_start} sha256 {root_hex} aabb");
                assert_eq!(
                    parse_parameter_string(
                        current_task,
                        &dm_device,
                        "verity",
                        &param,
                        valid_sectors,
                        DeviceMapperFlags::READONLY,
                    )
                    .unwrap_err(),
                    errno!(EINVAL),
                    "expected EINVAL for num_blocks={num_blocks}, hash_start={hash_start}"
                );
            }

            // Short hash device read (only 2048 bytes available when 4096 required) and offset past
            // EOF must return EINVAL without hitting debug_assert!.
            let short_hash_param = format!("1 7:0 7:2 4096 4096 2 0 sha256 {root_hex} aabb");
            assert_eq!(
                parse_parameter_string(
                    current_task,
                    &dm_device,
                    "verity",
                    &short_hash_param,
                    valid_sectors,
                    DeviceMapperFlags::READONLY,
                )
                .unwrap_err(),
                errno!(EINVAL)
            );
            assert_eq!(
                parse_parameter_string(
                    current_task,
                    &dm_device,
                    "verity",
                    &format!("1 7:0 7:1 4096 4096 2 100 sha256 {root_hex} aabb"),
                    valid_sectors,
                    DeviceMapperFlags::READONLY,
                )
                .unwrap_err(),
                errno!(EINVAL)
            );

            // Self-referential dm backing device must fail with ELOOP before reading hashes (even
            // when the hash device is short and would otherwise fail with EINVAL).
            assert_eq!(
                parse_parameter_string(
                    current_task,
                    &dm_device,
                    "verity",
                    &format!("1 254:0 7:2 4096 4096 2 0 sha256 {root_hex} aabb"),
                    valid_sectors,
                    DeviceMapperFlags::READONLY,
                )
                .unwrap_err(),
                errno!(ELOOP)
            );
            // Self-referential dm hash device must also fail with ELOOP before reading hashes.
            assert_eq!(
                parse_parameter_string(
                    current_task,
                    &dm_device,
                    "verity",
                    &format!("1 7:0 254:0 4096 4096 2 0 sha256 {root_hex} aabb"),
                    valid_sectors,
                    DeviceMapperFlags::READONLY,
                )
                .unwrap_err(),
                errno!(ELOOP)
            );
            // Valid verity parameters parse and format optional flags cleanly.
            let valid_param = format!(
                "1 /dev/block/loop0 /dev/loop1 4096 4096 2 0 sha256 {root_hex} aabb 2 ignore_zero_blocks restart_on_corruption"
            );
            let TargetType::Verity(target) = parse_parameter_string(
                current_task,
                &dm_device,
                "verity",
                &valid_param,
                valid_sectors,
                DeviceMapperFlags::READONLY,
            )
            .expect("valid verity target") else {
                panic!("expected verity target");
            };
            assert_eq!(
                target.parameter_string(),
                format!(
                    "1 7:0 7:1 4096 4096 2 0 sha256 {root_hex} aabb 2 ignore_zero_blocks restart_on_corruption"
                )
            );

            // Shared data/hash block device (equal paths) must reuse the single opened file and
            // read the Merkle tree from `hash_start > 0`.
            let shared_param =
                format!("1 /dev/loop4 /dev/loop4 4096 4096 2 2 sha256 {root_hex} aabb");
            let TargetType::Verity(shared_target) = parse_parameter_string(
                current_task,
                &dm_device,
                "verity",
                &shared_param,
                (data.len() as u64) / SECTOR_SIZE,
                DeviceMapperFlags::READONLY,
            )
            .expect("shared data/hash verity target")
            else {
                panic!("expected verity target");
            };
            assert_eq!(
                shared_target.parameter_string(),
                format!("1 7:4 7:4 4096 4096 2 2 sha256 {root_hex} aabb")
            );
            shared_target
                .verifier
                .verify(0, &data[..block_size])
                .expect("verify block 0 on shared device");
            shared_target
                .verifier
                .verify(block_size, &data[block_size..])
                .expect("verify block 1 on shared device");
        })
        .await;
    }

    #[::fuchsia::test]
    async fn test_verity_single_data_block_zero_level_tree() {
        spawn_kernel_and_run(async |current_task| {
            let block_size = 4096usize;
            let data = vec![0x37u8; block_size];
            let salt = b"\xaa\xbb";

            let mut sha256 = Sha256::default();
            sha256.update(salt);
            sha256.update(&data);
            let root_sha256 = hex::encode(&sha256.finish().bytes());

            let mut sha512 = Sha512::default();
            sha512.update(salt);
            sha512.update(&data);
            let root_sha512 = hex::encode(&sha512.finish().bytes());

            let mut corrupted_data = data.clone();
            corrupted_data[0] ^= 0xff;

            // Hash device (7:1) is completely empty (0 bytes) to confirm no hash reads occur.
            install_test_block_devices(
                current_task,
                vec![(0, data.clone()), (1, Vec::new()), (2, corrupted_data)],
            );
            let dm_device = new_dm_device(None, false);
            let valid_sectors = (block_size as u64) / SECTOR_SIZE;

            // Device-path validation still applies to hash_device_path when num_data_blocks == 1.
            let bad_hash_param =
                format!("1 7:0 /nonexistent/hash 4096 4096 1 0 sha256 {root_sha256} aabb");
            assert_eq!(
                parse_parameter_string(
                    current_task,
                    &dm_device,
                    "verity",
                    &bad_hash_param,
                    valid_sectors,
                    DeviceMapperFlags::READONLY,
                )
                .unwrap_err(),
                errno!(ENOENT)
            );

            let open_single_block_verity = |target_type: TargetType| {
                let table = DmDeviceTable {
                    targets: vec![DmDeviceTarget {
                        sector_start: 0,
                        length: valid_sectors,
                        status: 0,
                        name: [0; DM_MAX_TYPE_NAME as usize],
                        target_type,
                    }],
                    readonly: true,
                };
                let dev = new_dm_device(Some(table), false);
                open_dm_device_file(current_task, &dev, OpenFlags::RDONLY)
            };

            // Both SHA-256 and SHA-512 single-block targets load cleanly with a 0-byte hash
            // device (even with non-zero hash_start_block) and verify block 0 directly against
            // root_digest.
            for (algo, root_hex, hash_start) in
                [("sha256", root_sha256.as_str(), 0), ("sha512", root_sha512.as_str(), 100)]
            {
                let param = format!(
                    "1 7:0 7:1 {block_size} {block_size} 1 {hash_start} {algo} {root_hex} aabb"
                );
                let target_type = parse_parameter_string(
                    current_task,
                    &dm_device,
                    "verity",
                    &param,
                    valid_sectors,
                    DeviceMapperFlags::READONLY,
                )
                .unwrap_or_else(|e| panic!("single-block {algo} failed: {e:?}"));

                let dm_file = open_single_block_verity(target_type);
                let mut out = VecOutputBuffer::new(block_size);
                assert_eq!(dm_file.ops().read(&dm_file, current_task, 0, &mut out), Ok(block_size));
                assert_eq!(out.data(), data.as_slice());
            }

            // Corrupted data on block 0 must fail verification on read.
            let corrupt_param =
                format!("1 7:2 7:1 {block_size} {block_size} 1 0 sha256 {root_sha256} aabb");
            let corrupt_target_type = parse_parameter_string(
                current_task,
                &dm_device,
                "verity",
                &corrupt_param,
                valid_sectors,
                DeviceMapperFlags::READONLY,
            )
            .expect("single-block corrupted data loads");
            let corrupt_file = open_single_block_verity(corrupt_target_type);
            let mut corrupt_out = VecOutputBuffer::new(block_size);
            assert_eq!(
                corrupt_file.ops().read(&corrupt_file, current_task, 0, &mut corrupt_out),
                error!(EINVAL)
            );

            // Mismatched root_digest loads (0-level tree has no hash tree) and rejects reads.
            let bad_root = "00".repeat(32);
            let mismatch_param =
                format!("1 7:0 7:1 {block_size} {block_size} 1 0 sha256 {bad_root} aabb");
            let mismatch_target_type = parse_parameter_string(
                current_task,
                &dm_device,
                "verity",
                &mismatch_param,
                valid_sectors,
                DeviceMapperFlags::READONLY,
            )
            .expect("single-block mismatch loads");
            let mismatch_file = open_single_block_verity(mismatch_target_type);
            let mut mismatch_out = VecOutputBuffer::new(block_size);
            assert_eq!(
                mismatch_file.ops().read(&mismatch_file, current_task, 0, &mut mismatch_out),
                error!(EINVAL)
            );
        })
        .await;
    }

    #[::fuchsia::test]
    async fn test_parse_parameter_string_multilevel_and_partial_reads() {
        spawn_kernel_and_run(async |current_task| {
            // 2049 blocks of 512 bytes with SHA-256 (16 hashes/block) yields:
            // - leaf layer: ceil(2049 / 16) = 129 blocks = 66,048 bytes
            // - preceding levels: level 1 = ceil(129 / 16) = 9 blocks, level 0 = 1 block
            //   -> preceding_tree_size = 10 * 512 = 5,120 bytes (> 0).
            let block_size = 512usize;
            let num_blocks = 2049usize;
            let data: Vec<u8> = (0..(block_size * num_blocks)).map(|i| (i % 251) as u8).collect();
            let valid_sectors = (data.len() as u64) / SECTOR_SIZE;
            let salt = b"\xaa\xbb";
            let (tree, root_hex) = build_sha256_merkle_tree(&data, block_size, salt);
            let leaf_nodes_size = 129 * block_size;
            assert_eq!(
                size_of_merkle_tree_preceding_leaf_nodes(
                    leaf_nodes_size as u64,
                    32,
                    block_size as u64,
                ),
                Ok((10 * block_size) as u64)
            );
            assert_eq!(tree.len(), (10 + 129) * block_size);

            // Minor 1 serves full reads; minor 2 caps each read at 10,000 bytes to exercise
            // partial reads accumulating across multiple `read_at` calls.
            install_test_block_devices_with_caps(
                current_task,
                vec![(0, data.clone(), None), (1, tree.clone(), None), (2, tree, Some(10_000))],
            );
            let dm_device = new_dm_device(None, false);

            for hash_minor in [1u32, 2u32] {
                let param = format!(
                    "1 7:0 7:{hash_minor} {block_size} {block_size} {num_blocks} 0 sha256 {root_hex} aabb"
                );
                let TargetType::Verity(target) = parse_parameter_string(
                    current_task,
                    &dm_device,
                    "verity",
                    &param,
                    valid_sectors,
                    DeviceMapperFlags::READONLY,
                )
                .unwrap_or_else(|e| {
                    panic!("multilevel parse failed for hash_minor={hash_minor}: {e:?}")
                }) else {
                    panic!("expected verity target");
                };
                target.verifier.verify(0, &data[..block_size]).expect("verify first block");
                let last_offset = (num_blocks - 1) * block_size;
                target
                    .verifier
                    .verify(last_offset, &data[last_offset..])
                    .expect("verify last block");
            }
        })
        .await;
    }

    fn init_dm_ioctl(name: &str) -> uapi::dm_ioctl {
        let mut io = uapi::dm_ioctl {
            version: [DM_VERSION_MAJOR, DM_VERSION_MINOR, DM_VERSION_PATCHLEVEL],
            data_size: std::mem::size_of::<uapi::dm_ioctl>() as u32,
            data_start: 0,
            ..Default::default()
        };
        for (dst, src) in io.name.iter_mut().zip(name.as_bytes().iter()) {
            *dst = *src as std::ffi::c_char;
        }
        io
    }

    fn make_dm_target_spec(
        sector_start: u64,
        length: u64,
        target_type: &[u8],
        next: u32,
    ) -> uapi::dm_target_spec {
        let mut spec = uapi::dm_target_spec {
            sector_start,
            length,
            status: 0,
            next,
            target_type: [0; DM_MAX_TYPE_NAME as usize],
        };
        for (dst, src) in spec.target_type.iter_mut().zip(target_type.iter()) {
            *dst = *src as std::ffi::c_char;
        }
        spec
    }

    fn dm_ioctl_call(
        current_task: &CurrentTask,
        dm_control: &FileHandle,
        request: u32,
        buf: &mut [u8],
    ) -> Result<(), Errno> {
        let map_len = (buf.len().max(1) as u64).next_multiple_of(*PAGE_SIZE);
        let addr = map_memory_anywhere(current_task, map_len);
        current_task.write_memory(addr, buf).expect("write ioctl buffer");
        let res = dm_control.ops().ioctl(dm_control, current_task, request, addr.into());
        if res.is_ok() {
            current_task.read_memory_to_slice(addr, buf).expect("read ioctl buffer");
        }
        current_task.mm().expect("mm").unmap(addr, map_len as usize).expect("unmap ioctl buffer");
        res.map(|_| ())
    }

    fn build_table_load_buf(
        name: &str,
        flags: u32,
        target_count: u32,
        data_start: u32,
        data_size_override: Option<u32>,
        payload: &[u8],
    ) -> Vec<u8> {
        let ioctl_size = std::mem::size_of::<uapi::dm_ioctl>();
        let payload_offset = std::cmp::max(data_start as usize, ioctl_size);
        let default_data_size = payload_offset + payload.len();

        let mut io = init_dm_ioctl(name);
        io.flags = flags;
        io.target_count = target_count;
        io.data_start = data_start;
        io.data_size = data_size_override.unwrap_or(default_data_size as u32);
        let mut buf = vec![0u8; default_data_size];
        buf[..ioctl_size].copy_from_slice(io.as_bytes());
        if !payload.is_empty() {
            buf[payload_offset..payload_offset + payload.len()].copy_from_slice(payload);
        }
        buf
    }

    fn build_single_target_payload(
        sector_start: u64,
        length: u64,
        target_type: &[u8],
        params: &[u8],
        next_override: Option<u32>,
    ) -> Vec<u8> {
        let mut param_bytes = params.to_vec();
        param_bytes.push(0);
        let spec_size = std::mem::size_of::<uapi::dm_target_spec>();
        let raw_len = spec_size + param_bytes.len();
        let aligned_len = raw_len.next_multiple_of(8);
        let spec = make_dm_target_spec(
            sector_start,
            length,
            target_type,
            next_override.unwrap_or(aligned_len as u32),
        );
        let mut payload = spec.as_bytes().to_vec();
        payload.extend_from_slice(&param_bytes);
        payload.resize(aligned_len, 0);
        payload
    }

    struct TestVeritySetup {
        registry: Arc<DeviceMapperRegistry>,
        dm_control: FileHandle,
        created_io: uapi::dm_ioctl,
        data: Vec<u8>,
        root_hex: String,
        corrupt_flags: BTreeMap<u32, Arc<AtomicBool>>,
    }

    fn setup_test_verity_dm_device(current_task: &CurrentTask, dev_name: &str) -> TestVeritySetup {
        let block_size = 4096usize;
        let data: Vec<u8> = (0..(block_size * 2)).map(|i| (i % 251) as u8).collect();
        let salt = b"\xaa\xbb";
        let (tree, root_hex) = build_sha256_merkle_tree(&data, block_size, salt);
        let corrupt_flags = install_test_block_devices_with_corrupt_flags(
            current_task,
            vec![(0, data.clone()), (1, tree)],
        );
        device_mapper_init(current_task.kernel()).expect("device_mapper_init");

        let registry = current_task.kernel().expando.get::<DeviceMapperRegistry>();
        let dm_control = anon_test_file(
            current_task,
            Box::new(DeviceMapper::new(registry.clone())),
            OpenFlags::RDWR,
        );

        let mut create_buf = init_dm_ioctl(dev_name).as_bytes().to_vec();
        dm_ioctl_call(current_task, &dm_control, DM_DEV_CREATE, &mut create_buf)
            .expect("DM_DEV_CREATE");
        let created_io = uapi::dm_ioctl::read_from_bytes(&create_buf).expect("parse ioctl");
        TestVeritySetup { registry, dm_control, created_io, data, root_hex, corrupt_flags }
    }

    fn query_dm_verity_status(
        current_task: &CurrentTask,
        dm_control: &FileHandle,
        dev_name: &str,
    ) -> (uapi::dm_target_spec, String) {
        let ioctl_size = std::mem::size_of::<uapi::dm_ioctl>() as u32;
        let spec_size = std::mem::size_of::<uapi::dm_target_spec>() as u32;
        let mut io = init_dm_ioctl(dev_name);
        io.data_start = ioctl_size;
        io.data_size = ioctl_size + 256;
        let mut buf = io.as_bytes().to_vec();
        buf.resize(io.data_size as usize, 0);
        dm_ioctl_call(current_task, dm_control, DM_TABLE_STATUS, &mut buf)
            .expect("DM_TABLE_STATUS");
        let spec = uapi::dm_target_spec::read_from_bytes(
            &buf[ioctl_size as usize..(ioctl_size + spec_size) as usize],
        )
        .expect("status spec");
        let status =
            std::ffi::CStr::from_bytes_until_nul(&buf[(ioctl_size + spec_size) as usize..])
                .expect("status cstr")
                .to_str()
                .expect("status utf8")
                .to_string();
        (spec, status)
    }

    #[::fuchsia::test]
    async fn test_dm_table_load_validation() {
        spawn_kernel_and_run(async |current_task| {
            let dev_name = "dm-test-validation";
            let TestVeritySetup { registry, dm_control, created_io, data, root_hex, .. } =
                setup_test_verity_dm_device(current_task, dev_name);
            let dm_minor = DeviceId::from_bits(created_io.dev).minor();

            let ioctl_size = std::mem::size_of::<uapi::dm_ioctl>() as u32;
            let spec_size = std::mem::size_of::<uapi::dm_target_spec>() as u32;
            let sectors = (data.len() as u64) / SECTOR_SIZE;
            let valid_params = format!("1 7:0 7:1 4096 4096 2 0 sha256 {root_hex} aabb");
            let valid_payload = build_single_target_payload(
                0,
                sectors,
                b"verity",
                valid_params.as_bytes(),
                None,
            );
            let total_size = ioctl_size + valid_payload.len() as u32;
            let truncated_payload = vec![0u8; (spec_size as usize) - 4];

            // Header-bounds, empty-table, and truncated-payload checks must return EINVAL.
            for (label, flags, target_count, data_start, data_size_override, payload) in [
                (
                    "data_size < sizeof(dm_ioctl)",
                    DM_READONLY_FLAG,
                    1,
                    ioctl_size,
                    Some(ioctl_size - 8),
                    valid_payload.as_slice(),
                ),
                (
                    "data_size > MAX_DM_IOCTL_DATA_SIZE",
                    DM_READONLY_FLAG,
                    1,
                    ioctl_size,
                    Some((MAX_DM_IOCTL_DATA_SIZE + 8) as u32),
                    valid_payload.as_slice(),
                ),
                (
                    "data_start < sizeof(dm_ioctl)",
                    DM_READONLY_FLAG,
                    1,
                    0,
                    None,
                    valid_payload.as_slice(),
                ),
                (
                    "unaligned data_start",
                    DM_READONLY_FLAG,
                    1,
                    ioctl_size + 1,
                    None,
                    valid_payload.as_slice(),
                ),
                (
                    "data_start > data_size",
                    DM_READONLY_FLAG,
                    1,
                    total_size + 8,
                    Some(total_size),
                    valid_payload.as_slice(),
                ),
                (
                    "data_start == data_size (empty payload with target_count == 1)",
                    DM_READONLY_FLAG,
                    1,
                    ioctl_size,
                    Some(ioctl_size),
                    &[],
                ),
                ("target_count == 0", 0, 0, ioctl_size, None, valid_payload.as_slice()),
                (
                    "payload shorter than dm_target_spec",
                    DM_READONLY_FLAG,
                    1,
                    ioctl_size,
                    None,
                    truncated_payload.as_slice(),
                ),
            ] {
                let mut bad_buf = build_table_load_buf(
                    dev_name,
                    flags,
                    target_count,
                    data_start,
                    data_size_override,
                    payload,
                );
                assert_eq!(
                    dm_ioctl_call(current_task, &dm_control, DM_TABLE_LOAD, &mut bad_buf),
                    error!(EINVAL),
                    "expected EINVAL for {label}"
                );
            }

            // Malformed `data_size` on a missing device must fail with EINVAL before device lookup,
            // while a well-sized header on a missing device fails lookup (`ENXIO`).
            for (label, data_size_override, expected_err) in [
                ("missing device data_size < sizeof(dm_ioctl)", Some(ioctl_size - 8), errno!(EINVAL)),
                (
                    "missing device data_size > MAX_DM_IOCTL_DATA_SIZE",
                    Some((MAX_DM_IOCTL_DATA_SIZE + 8) as u32),
                    errno!(EINVAL),
                ),
                ("missing device valid data_size", None, errno!(ENXIO)),
            ] {
                let mut missing_buf = build_table_load_buf(
                    "dm-nonexistent",
                    DM_READONLY_FLAG,
                    1,
                    ioctl_size,
                    data_size_override,
                    &valid_payload,
                );
                assert_eq!(
                    dm_ioctl_call(current_task, &dm_control, DM_TABLE_LOAD, &mut missing_buf),
                    Err(expected_err),
                    "unexpected result for {label}"
                );
            }

            // target_count > 1 is unsupported (ENOTSUP).
            {
                let mut multi_target_buf = build_table_load_buf(
                    dev_name,
                    DM_READONLY_FLAG,
                    2,
                    ioctl_size,
                    None,
                    &valid_payload,
                );
                assert_eq!(
                    dm_ioctl_call(current_task, &dm_control, DM_TABLE_LOAD, &mut multi_target_buf),
                    error!(ENOTSUP)
                );
            }

            // Unmapped ioctl struct pointer and truncated/unmapped payload buffer return EFAULT.
            {
                assert_eq!(
                    dm_control.ops().ioctl(
                        &dm_control,
                        current_task,
                        DM_TABLE_LOAD,
                        UserAddress::from(0x1000).into(),
                    ),
                    error!(EFAULT)
                );

                let page_size = *PAGE_SIZE;
                let addr = map_memory_anywhere(current_task, 2 * page_size);
                current_task
                    .mm()
                    .expect("mm")
                    .unmap((addr + page_size).expect("guard addr"), page_size as usize)
                    .expect("unmap guard page");
                let mut io = init_dm_ioctl(dev_name);
                io.flags = DM_READONLY_FLAG;
                io.target_count = 1;
                io.data_start = ioctl_size;
                io.data_size = (page_size as u32) + 64;
                current_task.write_memory(addr, io.as_bytes()).expect("write ioctl header");
                assert_eq!(
                    dm_control.ops().ioctl(&dm_control, current_task, DM_TABLE_LOAD, addr.into()),
                    error!(EFAULT)
                );
                current_task
                    .mm()
                    .expect("mm")
                    .unmap(addr, page_size as usize)
                    .expect("unmap first page");
            }

            // Malformed target specs & parameter payloads (must all return EINVAL).
            for (label, payload) in [
                (
                    "non-NUL-terminated target_type",
                    build_single_target_payload(
                        0,
                        sectors,
                        &[b'a'; DM_MAX_TYPE_NAME as usize],
                        valid_params.as_bytes(),
                        None,
                    ),
                ),
                (
                    "invalid UTF-8 target_type",
                    build_single_target_payload(
                        0,
                        sectors,
                        &[0xff, 0xfe, 0],
                        valid_params.as_bytes(),
                        None,
                    ),
                ),
                ("non-NUL-terminated parameters", {
                    let spec = make_dm_target_spec(0, 8, b"error", spec_size + 8);
                    let mut p = spec.as_bytes().to_vec();
                    p.extend_from_slice(b"12345678");
                    p
                }),
                (
                    "invalid UTF-8 parameters",
                    build_single_target_payload(0, 8, b"error", &[0xff, 0xfe, 0xfd], None),
                ),
                (
                    "non-zero sector_start",
                    build_single_target_payload(1, sectors, b"verity", valid_params.as_bytes(), None),
                ),
                (
                    "zero length",
                    build_single_target_payload(0, 0, b"verity", valid_params.as_bytes(), None),
                ),
                (
                    "verity target length above max valid sector count",
                    build_single_target_payload(
                        0,
                        (i64::MAX as u64) / SECTOR_SIZE + 1,
                        b"verity",
                        valid_params.as_bytes(),
                        None,
                    ),
                ),
                (
                    "overflowing verity target length",
                    build_single_target_payload(
                        0,
                        u64::MAX,
                        b"verity",
                        valid_params.as_bytes(),
                        None,
                    ),
                ),
                (
                    "verity target length exceeding verity data size",
                    build_single_target_payload(
                        0,
                        sectors + 8,
                        b"verity",
                        valid_params.as_bytes(),
                        None,
                    ),
                ),
                (
                    "verity target length not aligned to data_block_size",
                    build_single_target_payload(
                        0,
                        sectors - 1,
                        b"verity",
                        valid_params.as_bytes(),
                        None,
                    ),
                ),
            ] {
                let mut buf =
                    build_table_load_buf(dev_name, DM_READONLY_FLAG, 1, ioctl_size, None, &payload);
                assert_eq!(
                    dm_ioctl_call(current_task, &dm_control, DM_TABLE_LOAD, &mut buf),
                    error!(EINVAL),
                    "expected EINVAL for {label}"
                );
            }

            // Loading a valid "verity" target without DM_READONLY_FLAG must return EINVAL.
            {
                let mut rw_buf =
                    build_table_load_buf(dev_name, 0, 1, ioctl_size, None, &valid_payload);
                assert_eq!(
                    dm_ioctl_call(current_task, &dm_control, DM_TABLE_LOAD, &mut rw_buf),
                    error!(EINVAL)
                );
            }

            // End-to-end DM_TABLE_LOAD with a self-referential dm backing device (data or hash)
            // must reject with ELOOP without deadlocking or tripping LockDep.
            {
                let dev_dir = current_task.lookup_path_from_root("/dev".into()).expect("/dev");
                dev_dir
                    .create_node(
                        current_task,
                        format!("dm-{dm_minor}").as_str().into(),
                        mode!(IFBLK, 0o600),
                        DeviceId::from_bits(created_io.dev),
                    )
                    .expect("create /dev/dm-<minor>");
                for (label, self_params) in [
                    (
                        "self-referential data device",
                        format!("1 {DEVICE_MAPPER_MAJOR}:{dm_minor} 7:1 4096 4096 2 0 sha256 {root_hex} aabb"),
                    ),
                    (
                        "self-referential hash device",
                        format!("1 7:0 {DEVICE_MAPPER_MAJOR}:{dm_minor} 4096 4096 2 0 sha256 {root_hex} aabb"),
                    ),
                ] {
                    let self_payload = build_single_target_payload(
                        0,
                        sectors,
                        b"verity",
                        self_params.as_bytes(),
                        None,
                    );
                    let mut self_buf = build_table_load_buf(
                        dev_name,
                        DM_READONLY_FLAG,
                        1,
                        ioctl_size,
                        None,
                        &self_payload,
                    );
                    assert_eq!(
                        dm_ioctl_call(current_task, &dm_control, DM_TABLE_LOAD, &mut self_buf),
                        error!(ELOOP),
                        "expected ELOOP for {label}"
                    );
                }
            }

            // Failed DM_TABLE_LOAD must not mutate device flags or tables.
            let dm_device = registry.devices.lock().get(&dm_minor).expect("dm device").clone();
            {
                let state = dm_device.state.lock();
                assert!(state.inactive_table.is_none());
                assert_eq!(state.get_flags(), DeviceMapperFlags::empty());
            }
            let mut status_buf = init_dm_ioctl(dev_name).as_bytes().to_vec();
            dm_ioctl_call(current_task, &dm_control, DM_DEV_STATUS, &mut status_buf)
                .expect("DM_DEV_STATUS after failed loads");
            let status_io = uapi::dm_ioctl::read_from_bytes(&status_buf).expect("parse status");
            assert_eq!(status_io.flags, 0);
            assert_eq!(status_io.target_count, 0);
        })
        .await;
    }

    #[::fuchsia::test]
    async fn test_dm_table_load_error_target_bounds_and_reads() {
        spawn_kernel_and_run(async |current_task| {
            device_mapper_init(current_task.kernel()).expect("device_mapper_init");
            let registry = current_task.kernel().expando.get::<DeviceMapperRegistry>();
            let dm_control = anon_test_file(
                current_task,
                Box::new(DeviceMapper::new(registry.clone())),
                OpenFlags::RDWR,
            );

            let dev_name = "dm-test-error";
            let mut create_buf = init_dm_ioctl(dev_name).as_bytes().to_vec();
            dm_ioctl_call(current_task, &dm_control, DM_DEV_CREATE, &mut create_buf)
                .expect("DM_DEV_CREATE");
            let created_io = uapi::dm_ioctl::read_from_bytes(&create_buf).expect("parse ioctl");
            let dm_minor = DeviceId::from_bits(created_io.dev).minor();
            let dm_device = registry.devices.lock().get(&dm_minor).expect("dm device").clone();
            let ioctl_size = std::mem::size_of::<uapi::dm_ioctl>() as u32;

            // Single/last "error" target ignores target.next (matching Linux) and permits
            // sector_start = 0 up to u64::MAX.
            for next_override in [Some(0), Some(1), Some(4096)] {
                let err_payload = build_single_target_payload(0, 8, b"error", b"", next_override);
                let mut err_buf = build_table_load_buf(
                    dev_name,
                    DM_READONLY_FLAG,
                    1,
                    ioctl_size,
                    None,
                    &err_payload,
                );
                dm_ioctl_call(current_task, &dm_control, DM_TABLE_LOAD, &mut err_buf)
                    .unwrap_or_else(|e| panic!("error target next={next_override:?}: {e:?}"));
            }

            // Resuming the 8-sector "error" target and testing non-zero read offsets against
            // target end (`8 * SECTOR_SIZE`).
            {
                let mut resume_small_buf = init_dm_ioctl(dev_name).as_bytes().to_vec();
                dm_ioctl_call(current_task, &dm_control, DM_DEV_SUSPEND, &mut resume_small_buf)
                    .expect("DM_DEV_SUSPEND small error target");
                let dm_file = open_dm_device_file(current_task, &dm_device, OpenFlags::RDONLY);
                let mut out = VecOutputBuffer::new(4096);
                let end_offset = (8 * SECTOR_SIZE) as usize;
                assert_eq!(
                    dm_file.ops().read(&dm_file, current_task, end_offset - 1, &mut out),
                    error!(EIO)
                );
                assert_eq!(dm_file.ops().read(&dm_file, current_task, end_offset, &mut out), Ok(0));
                assert_eq!(
                    dm_file.ops().read(&dm_file, current_task, end_offset + 1, &mut out),
                    Ok(0)
                );
            }

            // Resuming and querying/reading large and max-sector "error" targets must not overflow
            // or panic.
            let max_valid_sectors = (i64::MAX as u64) / SECTOR_SIZE;
            for length in [max_valid_sectors, max_valid_sectors + 1, u64::MAX] {
                let err_payload = build_single_target_payload(0, length, b"error", b"", None);
                let mut err_buf = build_table_load_buf(
                    dev_name,
                    DM_READONLY_FLAG,
                    1,
                    ioctl_size,
                    None,
                    &err_payload,
                );
                dm_ioctl_call(current_task, &dm_control, DM_TABLE_LOAD, &mut err_buf)
                    .unwrap_or_else(|e| panic!("error target length={length}: {e:?}"));
                let mut resume_err_buf = init_dm_ioctl(dev_name).as_bytes().to_vec();
                dm_ioctl_call(current_task, &dm_control, DM_DEV_SUSPEND, &mut resume_err_buf)
                    .expect("DM_DEV_SUSPEND error target");
                let expected_size = usize::try_from(u128::from(length) * u128::from(SECTOR_SIZE))
                    .unwrap_or(usize::MAX);
                assert_eq!(dm_device.size(), Ok(expected_size));
                let dm_file = open_dm_device_file(current_task, &dm_device, OpenFlags::RDONLY);
                let mut out = VecOutputBuffer::new(4096);
                assert_eq!(dm_file.ops().read(&dm_file, current_task, 0, &mut out), error!(EIO));
                if length == u64::MAX {
                    assert_eq!(
                        dm_file.ops().read(&dm_file, current_task, usize::MAX, &mut out),
                        error!(EIO)
                    );
                } else {
                    assert_eq!(
                        dm_file.ops().read(&dm_file, current_task, expected_size - 1, &mut out),
                        error!(EIO)
                    );
                    assert_eq!(
                        dm_file.ops().read(&dm_file, current_task, expected_size, &mut out),
                        Ok(0)
                    );
                }
                let mut empty_out = VecOutputBuffer::new(0);
                assert_eq!(dm_file.ops().read(&dm_file, current_task, 0, &mut empty_out), Ok(0));
            }
        })
        .await;
    }

    #[::fuchsia::test]
    async fn test_dm_table_load_verity_valid_lifecycle() {
        spawn_kernel_and_run(async |current_task| {
            let dev_name = "dm-test-valid";
            let TestVeritySetup {
                registry,
                dm_control,
                created_io,
                data,
                root_hex,
                corrupt_flags,
            } = setup_test_verity_dm_device(current_task, dev_name);
            let dm_minor = DeviceId::from_bits(created_io.dev).minor();
            let dm_device = registry.devices.lock().get(&dm_minor).expect("dm device").clone();

            let ioctl_size = std::mem::size_of::<uapi::dm_ioctl>() as u32;
            let sectors = (data.len() as u64) / SECTOR_SIZE;
            let valid_params = format!("1 7:0 7:1 4096 4096 2 0 sha256 {root_hex} aabb");

            // Load valid verity target (including trailing garbage after NUL in target_type to
            // confirm DM_TABLE_STATUS echoes zero-padded bytes only), resume, read, verify
            // DM_TABLE_STATUS, corrupt, re-verify.
            let trailing_type_payload = build_single_target_payload(
                0,
                sectors,
                b"verity\0GARBAGE",
                valid_params.as_bytes(),
                None,
            );
            let mut load_buf = build_table_load_buf(
                dev_name,
                DM_READONLY_FLAG,
                1,
                ioctl_size,
                None,
                &trailing_type_payload,
            );
            dm_ioctl_call(current_task, &dm_control, DM_TABLE_LOAD, &mut load_buf)
                .expect("valid DM_TABLE_LOAD");
            let loaded_io = uapi::dm_ioctl::read_from_bytes(&load_buf[..ioctl_size as usize])
                .expect("parse load");
            assert_eq!(loaded_io.flags, DM_INACTIVE_PRESENT_FLAG);
            assert_eq!(loaded_io.target_count, 0);

            let mut resume_buf = init_dm_ioctl(dev_name).as_bytes().to_vec();
            dm_ioctl_call(current_task, &dm_control, DM_DEV_SUSPEND, &mut resume_buf)
                .expect("DM_DEV_SUSPEND resume");
            let resumed_io = uapi::dm_ioctl::read_from_bytes(&resume_buf).expect("parse resume");
            assert_eq!(
                resumed_io.flags,
                DM_ACTIVE_PRESENT_FLAG | DM_READONLY_FLAG | DM_UEVENT_GENERATED_FLAG
            );
            assert_eq!(resumed_io.target_count, 1);

            // A failing DM_TABLE_LOAD (e.g. without DM_READONLY_FLAG) must leave the existing
            // active table, DM_READONLY_FLAG, and target_count intact.
            {
                let bad_verity_payload = build_single_target_payload(
                    0,
                    sectors,
                    b"verity",
                    b"1 7:0 7:1 4096 0 2 0 sha256 00 aabb",
                    None,
                );
                let mut failing_load_buf =
                    build_table_load_buf(dev_name, 0, 1, ioctl_size, None, &bad_verity_payload);
                assert_eq!(
                    dm_ioctl_call(current_task, &dm_control, DM_TABLE_LOAD, &mut failing_load_buf),
                    error!(EINVAL)
                );

                let mut status_buf = init_dm_ioctl(dev_name).as_bytes().to_vec();
                dm_ioctl_call(current_task, &dm_control, DM_DEV_STATUS, &mut status_buf)
                    .expect("DM_DEV_STATUS after failed load on active table");
                let status_io =
                    uapi::dm_ioctl::read_from_bytes(&status_buf).expect("parse active status");
                assert_eq!(status_io.flags, DM_ACTIVE_PRESENT_FLAG | DM_READONLY_FLAG);
                assert_eq!(status_io.target_count, 1);
            }

            let dm_file = open_dm_device_file(current_task, &dm_device, OpenFlags::RDONLY);
            let mut out = VecOutputBuffer::new(data.len());
            let read =
                dm_file.ops().read(&dm_file, current_task, 0, &mut out).expect("verified read");
            assert_eq!(read, data.len());
            assert_eq!(out.data(), data.as_slice());

            // Query DM_TABLE_STATUS -> "V".
            let (status_spec, status_str) =
                query_dm_verity_status(current_task, &dm_control, dev_name);
            let mut expected_target_type = [0 as std::ffi::c_char; DM_MAX_TYPE_NAME as usize];
            for (dst, &b) in expected_target_type.iter_mut().zip(b"verity") {
                *dst = b as std::ffi::c_char;
            }
            assert_eq!(status_spec.target_type, expected_target_type);
            assert_eq!(status_str, "V");

            // Corrupt backing data block 0 -> read fails with EINVAL and status becomes "C".
            corrupt_flags.get(&0).expect("flag 0").store(true, Ordering::Relaxed);
            let mut corrupt_out = VecOutputBuffer::new(4096);
            assert_eq!(
                dm_file.ops().read(&dm_file, current_task, 0, &mut corrupt_out),
                error!(EINVAL)
            );

            let (_, status_str) = query_dm_verity_status(current_task, &dm_control, dev_name);
            assert_eq!(status_str, "C");
        })
        .await;
    }

    fn create_test_dm_control(
        current_task: &CurrentTask,
    ) -> (Arc<DeviceMapperRegistry>, FileHandle) {
        device_mapper_init(current_task.kernel()).expect("device_mapper_init");
        let registry = current_task.kernel().expando.get::<DeviceMapperRegistry>();
        let dm_control = anon_test_file(
            current_task,
            Box::new(DeviceMapper::new(registry.clone())),
            OpenFlags::RDWR,
        );
        (registry, dm_control)
    }

    #[::fuchsia::test]
    async fn test_dm_dev_create_validation_and_version_failure_cleanup() {
        spawn_kernel_and_run(async |current_task| {
            let (registry, dm_control) = create_test_dm_control(current_task);

            // Empty name (all zeroes).
            let mut empty_name = init_dm_ioctl("");
            assert_eq!(
                dm_ioctl_call(current_task, &dm_control, DM_DEV_CREATE, empty_name.as_mut_bytes(),),
                error!(EINVAL)
            );

            // Name starting with NUL followed by non-zero trailing bytes.
            let mut nul_prefix_name = init_dm_ioctl("");
            nul_prefix_name.name[0] = 0;
            nul_prefix_name.name[1] = b'a' as std::ffi::c_char;
            assert_eq!(
                dm_ioctl_call(
                    current_task,
                    &dm_control,
                    DM_DEV_CREATE,
                    nul_prefix_name.as_mut_bytes(),
                ),
                error!(EINVAL)
            );

            // Slash-containing and reserved names must be rejected with EINVAL.
            for bad_name in ["a/b", "control", ".", ".."] {
                let mut bad_io = init_dm_ioctl(bad_name);
                assert_eq!(
                    dm_ioctl_call(current_task, &dm_control, DM_DEV_CREATE, bad_io.as_mut_bytes()),
                    error!(EINVAL),
                    "expected EINVAL for name={bad_name:?}"
                );
            }

            // Zero version and incompatible major/minor versions must fail without leaking a
            // registered device in `DeviceMapperRegistry` (and before device lookup on other
            // single-device control ioctls).
            for bad_version in [
                [0, 0, 0],
                [DM_VERSION_MAJOR + 1, 0, 0],
                [DM_VERSION_MAJOR, DM_VERSION_MINOR + 1, 0],
            ] {
                for req in
                    [DM_DEV_CREATE, DM_TABLE_LOAD, DM_DEV_SUSPEND, DM_DEV_STATUS, DM_DEV_REMOVE]
                {
                    let mut bad_io = init_dm_ioctl("bad-ver-dev");
                    bad_io.version = bad_version;
                    assert_eq!(
                        dm_ioctl_call(current_task, &dm_control, req, bad_io.as_mut_bytes()),
                        error!(EINVAL),
                        "expected EINVAL for req={req:#x} version={bad_version:?}"
                    );
                }
            }

            assert!(
                registry.devices.lock().is_empty(),
                "failed DM_DEV_CREATE calls must not leak registered devices"
            );

            // EFAULT while writing back DM_DEV_CREATE output removes the newly created device.
            let mut valid_create = init_dm_ioctl("fault-on-write");
            valid_create.uuid[0] = b'u' as std::ffi::c_char;
            let addr = map_memory_anywhere(current_task, *PAGE_SIZE);
            current_task.write_memory(addr, valid_create.as_bytes()).expect("write ioctl to page");
            protect_page(current_task, addr, ProtectionFlags::READ).expect("protect ro");
            assert_eq!(
                dm_control.ops().ioctl(&dm_control, current_task, DM_DEV_CREATE, addr.into()),
                error!(EFAULT)
            );
            unmap_page(current_task, addr);
            assert!(
                registry.devices.lock().is_empty(),
                "DM_DEV_CREATE must remove device if write_dm_ioctl_header fails"
            );
            let mut recreate_io = init_dm_ioctl("fault-on-write");
            dm_ioctl_call(current_task, &dm_control, DM_DEV_CREATE, recreate_io.as_mut_bytes())
                .expect("writable DM_DEV_CREATE retry must succeed after EFAULT cleanup");
            assert_eq!(DeviceId::from_bits(recreate_io.dev).minor(), 0);
        })
        .await;
    }

    #[::fuchsia::test]
    async fn test_dm_dev_create_string_normalization_and_lookup() {
        spawn_kernel_and_run(async |current_task| {
            let (_registry, dm_control) = create_test_dm_control(current_task);

            // Non-NUL-terminated name is truncated at the final byte (matching Linux) and echoed
            // back cleanly.
            {
                let mut non_nul_name = init_dm_ioctl("");
                non_nul_name.name = [b'x' as std::ffi::c_char; DM_NAME_LEN as usize];
                let mut buf = non_nul_name.as_bytes().to_vec();
                dm_ioctl_call(current_task, &dm_control, DM_DEV_CREATE, &mut buf)
                    .expect("DM_DEV_CREATE non-NUL name");
                let out_io = uapi::dm_ioctl::read_from_bytes(&buf).expect("parse ioctl");
                let mut expected_name = [b'x' as std::ffi::c_char; DM_NAME_LEN as usize];
                expected_name[DM_NAME_LEN as usize - 1] = 0;
                assert_eq!(out_io.name, expected_name);

                // Querying with a non-NUL-terminated lookup buffer finds the truncated name.
                let mut status_buf = non_nul_name.as_bytes().to_vec();
                dm_ioctl_call(current_task, &dm_control, DM_DEV_STATUS, &mut status_buf)
                    .expect("DM_DEV_STATUS non-NUL lookup");
                let status_io = uapi::dm_ioctl::read_from_bytes(&status_buf).expect("parse status");
                assert_eq!(status_io.name, expected_name);

                let mut rm = init_dm_ioctl("");
                rm.name = expected_name;
                dm_ioctl_call(current_task, &dm_control, DM_DEV_REMOVE, rm.as_mut_bytes())
                    .expect("DM_DEV_REMOVE truncated name");
            }

            // Non-NUL-terminated uuid is truncated at the final byte (matching Linux).
            {
                let mut non_nul_uuid = init_dm_ioctl("trunc-uuid-dev");
                non_nul_uuid.uuid = [b'u' as std::ffi::c_char; DM_UUID_LEN as usize];
                let mut buf = non_nul_uuid.as_bytes().to_vec();
                dm_ioctl_call(current_task, &dm_control, DM_DEV_CREATE, &mut buf)
                    .expect("DM_DEV_CREATE non-NUL uuid");
                let out_io = uapi::dm_ioctl::read_from_bytes(&buf).expect("parse ioctl");
                let mut expected_uuid = [b'u' as std::ffi::c_char; DM_UUID_LEN as usize];
                expected_uuid[DM_UUID_LEN as usize - 1] = 0;
                assert_eq!(out_io.uuid, expected_uuid);

                let mut rm = init_dm_ioctl("trunc-uuid-dev");
                dm_ioctl_call(current_task, &dm_control, DM_DEV_REMOVE, rm.as_mut_bytes())
                    .expect("DM_DEV_REMOVE trunc-uuid-dev");
            }

            // Trailing non-zero bytes after NUL in name/uuid must be stripped when stored and
            // echoed back.
            let mut padded_create = init_dm_ioctl("clean-name");
            padded_create.name[11] = b'X' as std::ffi::c_char;
            padded_create.name[20] = b'Y' as std::ffi::c_char;
            padded_create.uuid[0..11]
                .copy_from_slice(&b"clean-uuid\0".map(|b| b as std::ffi::c_char));
            padded_create.uuid[12] = b'Z' as std::ffi::c_char;

            let mut create_buf = padded_create.as_bytes().to_vec();
            dm_ioctl_call(current_task, &dm_control, DM_DEV_CREATE, &mut create_buf)
                .expect("DM_DEV_CREATE with trailing bytes after NUL");
            let out_io = uapi::dm_ioctl::read_from_bytes(&create_buf).expect("parse ioctl");
            let expected = init_dm_ioctl("clean-name");
            assert_eq!(out_io.name, expected.name);
            let expected_uuid = copy_cstr_to_char_array(c"clean-uuid");
            assert_eq!(out_io.uuid, expected_uuid);

            let mut status_buf = init_dm_ioctl("clean-name").as_bytes().to_vec();
            dm_ioctl_call(current_task, &dm_control, DM_DEV_STATUS, &mut status_buf)
                .expect("DM_DEV_STATUS by clean name");
            let status_io = uapi::dm_ioctl::read_from_bytes(&status_buf).expect("parse status");
            assert_eq!(status_io.name, expected.name);
            assert_eq!(status_io.uuid, expected_uuid);

            // Querying with trailing garbage after NUL in `name` or `uuid` must still match
            // the stored NUL-terminated device strings and ignore trailing bytes after a leading NUL
            // in the unused field.
            let mut trailing_name_io = padded_create;
            trailing_name_io.uuid = [0; DM_UUID_LEN as usize];
            trailing_name_io.uuid[1] = b'x' as std::ffi::c_char;
            trailing_name_io.dev = 0;
            let mut trailing_name_status = trailing_name_io.as_bytes().to_vec();
            dm_ioctl_call(current_task, &dm_control, DM_DEV_STATUS, &mut trailing_name_status)
                .expect("DM_DEV_STATUS with trailing name garbage");
            let trailing_name_out =
                uapi::dm_ioctl::read_from_bytes(&trailing_name_status).expect("parse status");
            assert_eq!(trailing_name_out.name, expected.name);
            assert_eq!(trailing_name_out.uuid, expected_uuid);
            assert_eq!(trailing_name_out.dev, out_io.dev);

            let mut trailing_uuid_status = init_dm_ioctl("");
            trailing_uuid_status.name[1] = b'y' as std::ffi::c_char;
            trailing_uuid_status.uuid = padded_create.uuid;
            let mut trailing_uuid_status_buf = trailing_uuid_status.as_bytes().to_vec();
            dm_ioctl_call(current_task, &dm_control, DM_DEV_STATUS, &mut trailing_uuid_status_buf)
                .expect("DM_DEV_STATUS with trailing uuid garbage");
            let trailing_uuid_out =
                uapi::dm_ioctl::read_from_bytes(&trailing_uuid_status_buf).expect("parse status");
            assert_eq!(trailing_uuid_out.name, expected.name);
            assert_eq!(trailing_uuid_out.uuid, expected_uuid);
            assert_eq!(trailing_uuid_out.dev, out_io.dev);

            // Lookup with empty name, empty uuid, and zero `io.dev` or non-DM major must fail
            // with ENXIO even when a device exists, while valid DM major:minor succeeds.
            let mut zero_dev = init_dm_ioctl("");
            assert_eq!(
                dm_ioctl_call(current_task, &dm_control, DM_DEV_STATUS, zero_dev.as_mut_bytes()),
                error!(ENXIO)
            );
            let mut non_dm_dev = init_dm_ioctl("");
            non_dm_dev.dev =
                DeviceId::new(LOOP_MAJOR, DeviceId::from_bits(out_io.dev).minor()).bits();
            assert_eq!(
                dm_ioctl_call(current_task, &dm_control, DM_DEV_STATUS, non_dm_dev.as_mut_bytes(),),
                error!(ENXIO)
            );
            let mut dm_major_dev = init_dm_ioctl("");
            dm_major_dev.dev = out_io.dev;
            dm_ioctl_call(current_task, &dm_control, DM_DEV_STATUS, dm_major_dev.as_mut_bytes())
                .expect("DM_DEV_STATUS with valid DM major:minor");
        })
        .await;
    }

    #[::fuchsia::test]
    async fn test_dm_ioctl_data_size_bounds() {
        spawn_kernel_and_run(async |current_task| {
            let (_registry, dm_control) = create_test_dm_control(current_task);

            let mut create_existing = init_dm_ioctl("bound-dev");
            dm_ioctl_call(current_task, &dm_control, DM_DEV_CREATE, create_existing.as_mut_bytes())
                .expect("create bound-dev");

            // Control and load ioctls reject `data_size < DATA_SIZE` (EINVAL) before lookup.
            for name in ["bound-dev", "nonexistent-device"] {
                for req in
                    [DM_DEV_CREATE, DM_TABLE_LOAD, DM_DEV_SUSPEND, DM_DEV_STATUS, DM_DEV_REMOVE]
                {
                    let mut undersized = init_dm_ioctl(name);
                    undersized.data_size = DATA_SIZE - 1;
                    assert_eq!(
                        dm_ioctl_call(current_task, &dm_control, req, undersized.as_mut_bytes(),),
                        error!(EINVAL),
                        "expected EINVAL for data_size = DATA_SIZE - 1 on req={req:#x}, name={name}"
                    );
                }
            }

            // A `DATA_SIZE`-byte dm_ioctl buffer placed immediately before an unmapped guard
            // page must succeed without faulting on the 7-byte trailing padding, and when
            // followed by sentinel bytes, must not overwrite bytes past `DATA_SIZE`.
            let page_size = *PAGE_SIZE;
            let base = map_memory_anywhere(current_task, 2 * page_size);
            let guard_addr = (base + page_size).expect("guard addr");
            current_task
                .mm()
                .expect("mm")
                .unmap(guard_addr, page_size as usize)
                .expect("unmap guard page");
            let boundary_addr =
                (base + (page_size as usize - DATA_SIZE as usize)).expect("boundary addr");
            let mut exact_boundary_io = init_dm_ioctl("page-boundary-305");
            exact_boundary_io.data_size = DATA_SIZE;
            for req in [DM_DEV_CREATE, DM_DEV_SUSPEND, DM_DEV_STATUS, DM_DEV_REMOVE] {
                current_task
                    .write_memory(
                        boundary_addr,
                        &exact_boundary_io.as_bytes()[..DATA_SIZE as usize],
                    )
                    .expect("write boundary ioctl");
                dm_control
                    .ops()
                    .ioctl(&dm_control, current_task, req, boundary_addr.into())
                    .unwrap_or_else(|e| {
                        panic!("page-boundary DATA_SIZE ioctl failed on req={req:#x}: {e:?}")
                    });
            }
            for name in ["bound-dev", "nonexistent-device"] {
                let mut load_boundary_io = init_dm_ioctl(name);
                load_boundary_io.data_size = DATA_SIZE;
                current_task
                    .write_memory(boundary_addr, &load_boundary_io.as_bytes()[..DATA_SIZE as usize])
                    .expect("write boundary DM_TABLE_LOAD ioctl");
                assert_eq!(
                    dm_control.ops().ioctl(
                        &dm_control,
                        current_task,
                        DM_TABLE_LOAD,
                        boundary_addr.into(),
                    ),
                    error!(EINVAL),
                );
            }

            // Sentinel bytes immediately after DATA_SIZE must stay untouched.
            let mut sentinel_io = init_dm_ioctl("sentinel-305");
            sentinel_io.data_size = DATA_SIZE;
            current_task
                .write_memory(base, &sentinel_io.as_bytes()[..DATA_SIZE as usize])
                .expect("write sentinel ioctl");
            let tail_addr = (base + DATA_SIZE as usize).expect("tail addr");
            current_task.write_memory(tail_addr, &[0xaau8; 7]).expect("write tail");
            dm_control
                .ops()
                .ioctl(&dm_control, current_task, DM_DEV_CREATE, base.into())
                .expect("DM_DEV_CREATE sentinel");
            let mut tail = [0u8; 7];
            current_task.read_memory_to_slice(tail_addr, &mut tail).expect("read tail");
            assert_eq!(tail, [0xaau8; 7]);
            current_task
                .write_memory(base, &sentinel_io.as_bytes()[..DATA_SIZE as usize])
                .expect("rewrite sentinel ioctl");
            dm_control
                .ops()
                .ioctl(&dm_control, current_task, DM_DEV_REMOVE, base.into())
                .expect("DM_DEV_REMOVE sentinel");
            current_task.read_memory_to_slice(tail_addr, &mut tail).expect("read tail");
            assert_eq!(tail, [0xaau8; 7]);
            unmap_page(current_task, base);
        })
        .await;
    }

    #[::fuchsia::test]
    async fn test_dm_dev_create_duplicates_and_empty_uuids() {
        spawn_kernel_and_run(async |current_task| {
            let (_registry, dm_control) = create_test_dm_control(current_task);

            let mut create_clean = init_dm_ioctl("clean-name");
            create_clean.uuid = copy_cstr_to_char_array(c"clean-uuid");
            dm_ioctl_call(current_task, &dm_control, DM_DEV_CREATE, create_clean.as_mut_bytes())
                .expect("create clean-name");

            // Duplicate name or duplicate non-empty uuid must fail with EBUSY.
            let mut dup_name = init_dm_ioctl("clean-name");
            dup_name.uuid = copy_cstr_to_char_array(c"other-uid");
            assert_eq!(
                dm_ioctl_call(current_task, &dm_control, DM_DEV_CREATE, dup_name.as_mut_bytes()),
                error!(EBUSY)
            );

            let mut dup_uuid = init_dm_ioctl("other-name");
            dup_uuid.uuid = copy_cstr_to_char_array(c"clean-uuid");
            assert_eq!(
                dm_ioctl_call(current_task, &dm_control, DM_DEV_CREATE, dup_uuid.as_mut_bytes()),
                error!(EBUSY)
            );

            // Duplicate name with trailing bytes after NUL must fail with EBUSY.
            let mut dup_trailing = init_dm_ioctl("clean-name");
            dup_trailing.name[11] = b'X' as std::ffi::c_char;
            dup_trailing.uuid = copy_cstr_to_char_array(c"trailing-dup-uid");
            assert_eq!(
                dm_ioctl_call(
                    current_task,
                    &dm_control,
                    DM_DEV_CREATE,
                    dup_trailing.as_mut_bytes(),
                ),
                error!(EBUSY)
            );

            // Names longer than DM_NAME_LEN - 1 truncate at NUL, so distinct trailing bytes
            // in the final slot collide with the truncated stored name (EBUSY).
            let mut max_name = init_dm_ioctl("");
            max_name.name = [b'x' as std::ffi::c_char; DM_NAME_LEN as usize];
            dm_ioctl_call(current_task, &dm_control, DM_DEV_CREATE, max_name.as_mut_bytes())
                .expect("create max-length name device");
            let mut dup_max_exact = init_dm_ioctl("");
            dup_max_exact.name[..DM_NAME_LEN as usize - 1].fill(b'x' as std::ffi::c_char);
            assert_eq!(
                dm_ioctl_call(
                    current_task,
                    &dm_control,
                    DM_DEV_CREATE,
                    dup_max_exact.as_mut_bytes(),
                ),
                error!(EBUSY)
            );
            let mut dup_max_last_byte = init_dm_ioctl("");
            dup_max_last_byte.name = [b'x' as std::ffi::c_char; DM_NAME_LEN as usize];
            dup_max_last_byte.name[DM_NAME_LEN as usize - 1] = b'y' as std::ffi::c_char;
            assert_eq!(
                dm_ioctl_call(
                    current_task,
                    &dm_control,
                    DM_DEV_CREATE,
                    dup_max_last_byte.as_mut_bytes(),
                ),
                error!(EBUSY)
            );

            // Two distinct devices both with empty UUID succeed.
            let mut empty_uuid_a = init_dm_ioctl("empty-uuid-a");
            let mut empty_uuid_b = init_dm_ioctl("empty-uuid-b");
            dm_ioctl_call(current_task, &dm_control, DM_DEV_CREATE, empty_uuid_a.as_mut_bytes())
                .expect("first empty-uuid device");
            dm_ioctl_call(current_task, &dm_control, DM_DEV_CREATE, empty_uuid_b.as_mut_bytes())
                .expect("second empty-uuid device");

            // Two distinct devices whose `uuid` fields begin with NUL followed by non-zero
            // trailing bytes normalize to empty UUIDs and both succeed.
            for (name, trailing_byte) in [("nul-uuid-a", b'a'), ("nul-uuid-b", b'b')] {
                let mut nul_uuid = init_dm_ioctl(name);
                nul_uuid.uuid[0] = 0;
                nul_uuid.uuid[1] = trailing_byte as std::ffi::c_char;
                let mut create_buf = nul_uuid.as_bytes().to_vec();
                dm_ioctl_call(current_task, &dm_control, DM_DEV_CREATE, &mut create_buf)
                    .expect("nul-prefixed uuid device");
                let out_io = uapi::dm_ioctl::read_from_bytes(&create_buf).expect("parse ioctl");
                assert_eq!(out_io.uuid, [0; DM_UUID_LEN as usize]);
            }
        })
        .await;
    }

    #[::fuchsia::test]
    async fn test_dm_registry_remove_guards() {
        spawn_kernel_and_run(async |current_task| {
            let (registry, dm_control) = create_test_dm_control(current_task);

            // Removing a device with no registered `k_device` must return EINVAL without
            // dropping its entry from `registry.devices`.
            let missing_kdev = Arc::new(DmDevice {
                number: DeviceId::new(DEVICE_MAPPER_MAJOR, 99),
                ..Default::default()
            });
            registry.devices.lock().insert(99, Arc::clone(&missing_kdev));
            assert_eq!(registry.remove(current_task, &missing_kdev).map(|_| ()), error!(EINVAL));
            assert!(registry.devices.lock().contains_key(&99));

            // Single-device control ioctls must return ENXIO when `state.k_device.is_none()`
            // without mutating state (guarding against concurrent `DM_DEV_REMOVE`).
            let mut missing_status = init_dm_ioctl("");
            missing_status.dev = missing_kdev.number.bits();
            assert_eq!(
                dm_ioctl_call(
                    current_task,
                    &dm_control,
                    DM_DEV_STATUS,
                    missing_status.as_mut_bytes(),
                ),
                error!(ENXIO)
            );
            let mut missing_suspend = init_dm_ioctl("");
            missing_suspend.dev = missing_kdev.number.bits();
            missing_suspend.flags = DM_SUSPEND_FLAG;
            assert_eq!(
                dm_ioctl_call(
                    current_task,
                    &dm_control,
                    DM_DEV_SUSPEND,
                    missing_suspend.as_mut_bytes(),
                ),
                error!(ENXIO)
            );
            assert!(!missing_kdev.state.lock().suspended);
            let error_payload = build_single_target_payload(0, 8, b"error", b"", None);
            let mut missing_load = build_table_load_buf(
                "",
                0,
                1,
                std::mem::size_of::<uapi::dm_ioctl>() as u32,
                None,
                &error_payload,
            );
            let ioctl_size = std::mem::size_of::<uapi::dm_ioctl>();
            let mut load_hdr =
                uapi::dm_ioctl::read_from_bytes(&missing_load[..ioctl_size]).expect("load header");
            load_hdr.dev = missing_kdev.number.bits();
            missing_load[..ioctl_size].copy_from_slice(load_hdr.as_bytes());
            assert_eq!(
                dm_ioctl_call(current_task, &dm_control, DM_TABLE_LOAD, &mut missing_load),
                error!(ENXIO)
            );
            assert!(missing_kdev.state.lock().inactive_table.is_none());
            let mut missing_table_status = init_dm_ioctl("");
            missing_table_status.dev = missing_kdev.number.bits();
            assert_eq!(
                dm_ioctl_call(
                    current_task,
                    &dm_control,
                    DM_TABLE_STATUS,
                    missing_table_status.as_mut_bytes(),
                ),
                error!(ENXIO)
            );

            // Removing a stale `Arc<DmDevice>` after another device replaced the same minor
            // must fail with ENXIO, keep `stale_dev.state.k_device` intact, and leave the
            // replacement registered.
            let mut create_buf = init_dm_ioctl("stale-dev").as_bytes().to_vec();
            dm_ioctl_call(current_task, &dm_control, DM_DEV_CREATE, &mut create_buf)
                .expect("create stale-dev");
            let minor = DeviceId::from_bits(
                uapi::dm_ioctl::read_from_bytes(&create_buf).expect("parse ioctl").dev,
            )
            .minor();
            let stale_dev = registry.devices.lock().get(&minor).expect("registered minor").clone();
            let replacement_dev = Arc::new(DmDevice::default());
            registry.devices.lock().insert(minor, Arc::clone(&replacement_dev));
            assert_eq!(registry.remove(current_task, &stale_dev).map(|_| ()), error!(ENXIO));
            assert!(stale_dev.state.lock().k_device.is_some());
            assert!(Arc::ptr_eq(
                registry.devices.lock().get(&minor).expect("replacement still registered"),
                &replacement_dev,
            ));

            // Moving `stale_dev` back into the registry, opening it via `DmDeviceFile`, and
            // verifying removal fails with ENOTSUP while `open_count > 0` without clearing
            // the registry entry or `k_device`, before closing it and removing cleanly.
            registry.devices.lock().insert(minor, Arc::clone(&stale_dev));
            let dm_file = open_dm_device_file(current_task, &stale_dev, OpenFlags::RDONLY);
            assert_eq!(stale_dev.state.lock().open_count, 1);
            assert_eq!(registry.remove(current_task, &stale_dev).map(|_| ()), error!(ENOTSUP));
            assert!(Arc::ptr_eq(
                registry.devices.lock().get(&minor).expect("open device still registered"),
                &stale_dev,
            ));
            assert!(stale_dev.state.lock().k_device.is_some());
            drop(dm_file);
            current_task.trigger_delayed_releaser();
            assert_eq!(stale_dev.state.lock().open_count, 0);
            stale_dev.state.lock().set_inactive_table(DmDeviceTable::default());
            let removed_io = registry.remove(current_task, &stale_dev).expect("remove stale_dev");
            assert_eq!(removed_io.flags, DM_UEVENT_GENERATED_FLAG | DM_INACTIVE_PRESENT_FLAG);
            assert!(stale_dev.state.lock().inactive_table.is_none());
            assert!(stale_dev.state.lock().k_device.is_none());
            assert!(!registry.devices.lock().contains_key(&minor));
        })
        .await;
    }

    fn call_dm_ioctl_sized(
        current_task: &CurrentTask,
        dm_control: &FileHandle,
        request: u32,
        name: &str,
        flags: u32,
        data_size: u32,
    ) -> Result<(uapi::dm_ioctl, Vec<u8>), Errno> {
        let mut io = init_dm_ioctl(name);
        io.flags = flags;
        io.data_start = DM_IOCTL_SIZE;
        io.data_size = data_size;
        let mut buf = vec![0xaau8; std::cmp::max(data_size as usize, DM_IOCTL_SIZE as usize)];
        let io_bytes = io.as_bytes();
        buf[..io_bytes.len()].copy_from_slice(io_bytes);
        dm_ioctl_call(current_task, dm_control, request, &mut buf)?;
        let out_io = uapi::dm_ioctl::read_from_bytes(&buf[..DM_IOCTL_SIZE as usize])
            .expect("parse dm_ioctl");
        Ok((out_io, buf))
    }

    #[::fuchsia::test]
    async fn test_dm_table_status_boundary_sizing() {
        fn with_trailing_guard_page<F: FnOnce(UserAddress, u64)>(current_task: &CurrentTask, f: F) {
            let page_size = *PAGE_SIZE;
            let base = map_memory_anywhere(current_task, 2 * page_size);
            let guard_addr = (base + page_size).expect("guard addr");
            current_task
                .mm()
                .expect("mm")
                .unmap(guard_addr, page_size as usize)
                .expect("unmap guard page");
            f(base, page_size);
            unmap_page(current_task, base);
        }

        spawn_kernel_and_run(async |current_task| {
            let block_size = 4096usize;
            let data = vec![0x55u8; block_size * 2];
            let salt = b"\xaa\xbb";
            let (tree, root_hex) = build_sha256_merkle_tree(&data, block_size, salt);
            install_test_block_devices(current_task, vec![(0, data), (1, tree)]);
            let (registry, dm_control) = create_test_dm_control(current_task);

            let dev_name = "dm-status-bounds";
            let mut create_buf = init_dm_ioctl(dev_name).as_bytes().to_vec();
            dm_ioctl_call(current_task, &dm_control, DM_DEV_CREATE, &mut create_buf)
                .expect("DM_DEV_CREATE");

            let (empty_io, _) = call_dm_ioctl_sized(
                current_task,
                &dm_control,
                DM_TABLE_STATUS,
                dev_name,
                0,
                DATA_SIZE,
            )
            .expect("empty DM_TABLE_STATUS");
            assert_eq!(empty_io.flags & DM_BUFFER_FULL_FLAG, 0);
            assert_eq!(empty_io.data_size, DATA_SIZE);
            assert_eq!(empty_io.data_start, DM_IOCTL_SIZE);
            assert_eq!(empty_io.target_count, 0);

            let spec_size = std::mem::size_of::<uapi::dm_target_spec>() as u32;
            let params = format!("1 7:0 7:1 4096 4096 2 0 sha256 {root_hex} aabb");
            let payload = build_single_target_payload(0, 16, b"verity", params.as_bytes(), None);
            let mut load_buf =
                build_table_load_buf(dev_name, DM_READONLY_FLAG, 1, DM_IOCTL_SIZE, None, &payload);
            dm_ioctl_call(current_task, &dm_control, DM_TABLE_LOAD, &mut load_buf)
                .expect("DM_TABLE_LOAD");
            let mut resume_buf = init_dm_ioctl(dev_name).as_bytes().to_vec();
            dm_ioctl_call(current_task, &dm_control, DM_DEV_SUSPEND, &mut resume_buf)
                .expect("DM_DEV_SUSPEND");

            // DM_IMA_MEASUREMENT_FLAG (without DM_STATUS_TABLE_FLAG) must return ENOTSUP even on
            // a header-only `DATA_SIZE` buffer rather than setting DM_BUFFER_FULL_FLAG.
            assert_eq!(
                call_dm_ioctl_sized(
                    current_task,
                    &dm_control,
                    DM_TABLE_STATUS,
                    dev_name,
                    DM_IMA_MEASUREMENT_FLAG,
                    DATA_SIZE,
                )
                .unwrap_err(),
                errno!(ENOTSUP)
            );

            // Status (`"V\0"`): unpadded fit requires `DM_IOCTL_SIZE + spec_size + 2` bytes;
            // `min_status_size - 1` (and header-only `DATA_SIZE`/`DM_IOCTL_SIZE`) sets BUFFER_FULL.
            let min_status_size = DM_IOCTL_SIZE + spec_size + 2;
            for too_small in
                [DATA_SIZE, DM_IOCTL_SIZE, DM_IOCTL_SIZE + spec_size, min_status_size - 1]
            {
                let (out_io, buf) = call_dm_ioctl_sized(
                    current_task,
                    &dm_control,
                    DM_TABLE_STATUS,
                    dev_name,
                    0,
                    too_small,
                )
                .expect("DM_TABLE_STATUS too small");
                assert_ne!(
                    out_io.flags & DM_BUFFER_FULL_FLAG,
                    0,
                    "expected DM_BUFFER_FULL_FLAG for data_size={too_small}"
                );
                assert_eq!(out_io.data_size, DATA_SIZE);
                assert_eq!(out_io.data_start, DM_IOCTL_SIZE);
                assert_eq!(out_io.target_count, 1);
                assert!(buf[DM_IOCTL_SIZE as usize..].iter().all(|&b| b == 0xaa));
            }
            for exact_or_padded in [min_status_size, DM_IOCTL_SIZE + spec_size + 8] {
                let (out_io, buf) = call_dm_ioctl_sized(
                    current_task,
                    &dm_control,
                    DM_TABLE_STATUS,
                    dev_name,
                    0,
                    exact_or_padded,
                )
                .expect("DM_TABLE_STATUS fit");
                assert_eq!(out_io.flags & DM_BUFFER_FULL_FLAG, 0);
                assert_eq!(out_io.target_count, 1);
                assert_eq!(out_io.data_size, min_status_size);
                assert_eq!(out_io.data_start, DM_IOCTL_SIZE);
                assert_eq!(
                    &buf[(DM_IOCTL_SIZE + spec_size) as usize..min_status_size as usize],
                    b"V\0"
                );
            }

            // Verify an unpadded `DM_TABLE_STATUS` fit (`min_status_size`) placed immediately
            // before an unmapped guard page, and with trailing sentinel bytes, never reads or
            // writes past `data_size`.
            with_trailing_guard_page(current_task, |base, page_size| {
                let boundary_addr = (base + (page_size as usize - min_status_size as usize))
                    .expect("boundary addr");
                let mut io = init_dm_ioctl(dev_name);
                io.data_start = DM_IOCTL_SIZE;
                io.data_size = min_status_size;
                current_task
                    .write_memory(boundary_addr, &io.as_bytes()[..DATA_SIZE as usize])
                    .expect("write boundary ioctl");
                dm_control
                    .ops()
                    .ioctl(&dm_control, current_task, DM_TABLE_STATUS, boundary_addr.into())
                    .expect("page-boundary unpadded DM_TABLE_STATUS");
                let mut out_buf = vec![0u8; min_status_size as usize];
                current_task
                    .read_memory_to_slice(boundary_addr, &mut out_buf)
                    .expect("read boundary status");
                let out_io = uapi::dm_ioctl::read_from_bytes(&out_buf[..DM_IOCTL_SIZE as usize])
                    .expect("parse boundary dm_ioctl");
                assert_eq!(out_io.flags & DM_BUFFER_FULL_FLAG, 0);
                assert_eq!(out_io.data_size, min_status_size);
                assert_eq!(out_io.data_start, DM_IOCTL_SIZE);
                assert_eq!(
                    &out_buf[(DM_IOCTL_SIZE + spec_size) as usize..min_status_size as usize],
                    b"V\0"
                );

                // Sentinel bytes immediately after `min_status_size` must remain untouched.
                current_task
                    .write_memory(base, io.as_bytes())
                    .expect("write sentinel status ioctl");
                let tail_addr = (base + min_status_size as usize).expect("tail addr");
                current_task.write_memory(tail_addr, &[0xaau8; 6]).expect("write tail");
                dm_control
                    .ops()
                    .ioctl(&dm_control, current_task, DM_TABLE_STATUS, base.into())
                    .expect("sentinel unpadded DM_TABLE_STATUS");
                let mut tail = [0u8; 6];
                current_task.read_memory_to_slice(tail_addr, &mut tail).expect("read tail");
                assert_eq!(tail, [0xaau8; 6]);
            });

            // Table string (`DM_STATUS_TABLE_FLAG`) exact-1-byte-short vs unpadded vs padded fit.
            let unpadded_table_len = (params.len() + 1) as u32;
            let padded_param_len = unpadded_table_len.next_multiple_of(8);
            let min_table_size = DM_IOCTL_SIZE + spec_size + unpadded_table_len;
            for (size, expect_full) in [
                (min_table_size - 1, true),
                (min_table_size, false),
                (DM_IOCTL_SIZE + spec_size + padded_param_len, false),
            ] {
                let (out_io, buf) = call_dm_ioctl_sized(
                    current_task,
                    &dm_control,
                    DM_TABLE_STATUS,
                    dev_name,
                    DM_STATUS_TABLE_FLAG,
                    size,
                )
                .expect("DM_TABLE_STATUS table");
                assert_eq!((out_io.flags & DM_BUFFER_FULL_FLAG) != 0, expect_full, "size={size}");
                assert_eq!(out_io.data_start, DM_IOCTL_SIZE);
                if !expect_full {
                    assert_eq!(out_io.data_size, min_table_size);
                    assert_eq!(
                        std::ffi::CStr::from_bytes_until_nul(
                            &buf[(DM_IOCTL_SIZE + spec_size) as usize..min_table_size as usize],
                        )
                        .expect("table params")
                        .to_str()
                        .expect("utf8"),
                        params
                    );
                } else {
                    assert_eq!(out_io.data_size, DATA_SIZE);
                    assert!(buf[DM_IOCTL_SIZE as usize..].iter().all(|&b| b == 0xaa));
                }
            }

            // Error target emits `"\0"` (1 unpadded byte) in both status and DM_STATUS_TABLE_FLAG
            // modes, so `DM_IOCTL_SIZE + spec_size` sets DM_BUFFER_FULL_FLAG and
            // `DM_IOCTL_SIZE + spec_size + 1` (as well as `+ 8`) fits cleanly without writing
            // trailing padding when only the unpadded output fits.
            let err_name = "dm-err-status-bounds";
            let mut err_create = init_dm_ioctl(err_name).as_bytes().to_vec();
            dm_ioctl_call(current_task, &dm_control, DM_DEV_CREATE, &mut err_create)
                .expect("DM_DEV_CREATE error bounds");
            let err_payload = build_single_target_payload(0, 8, b"error", b"", None);
            let mut err_load = build_table_load_buf(
                err_name,
                DM_READONLY_FLAG,
                1,
                DM_IOCTL_SIZE,
                None,
                &err_payload,
            );
            dm_ioctl_call(current_task, &dm_control, DM_TABLE_LOAD, &mut err_load)
                .expect("DM_TABLE_LOAD error");
            let mut err_resume = init_dm_ioctl(err_name).as_bytes().to_vec();
            dm_ioctl_call(current_task, &dm_control, DM_DEV_SUSPEND, &mut err_resume)
                .expect("DM_DEV_SUSPEND error");
            for mode_flags in [0u32, DM_STATUS_TABLE_FLAG] {
                for (size, expect_full) in [
                    (DM_IOCTL_SIZE + spec_size, true),
                    (DM_IOCTL_SIZE + spec_size + 1, false),
                    (DM_IOCTL_SIZE + spec_size + 8, false),
                ] {
                    let (out_io, buf) = call_dm_ioctl_sized(
                        current_task,
                        &dm_control,
                        DM_TABLE_STATUS,
                        err_name,
                        mode_flags,
                        size,
                    )
                    .expect("DM_TABLE_STATUS error");
                    assert_eq!(
                        (out_io.flags & DM_BUFFER_FULL_FLAG) != 0,
                        expect_full,
                        "mode_flags={mode_flags:#x}, size={size}"
                    );
                    assert_eq!(out_io.data_start, DM_IOCTL_SIZE);
                    if !expect_full {
                        assert_eq!(out_io.data_size, DM_IOCTL_SIZE + spec_size + 1);
                        assert_eq!(buf[(DM_IOCTL_SIZE + spec_size) as usize], 0);
                    } else {
                        assert_eq!(out_io.data_size, DATA_SIZE);
                        assert!(
                            buf[DM_IOCTL_SIZE as usize..].iter().all(|&b| b == 0xaa),
                            "overflow modified payload for mode_flags={mode_flags:#x}, size={size}"
                        );
                    }
                }
            }

            // Multi-target table: target 1 requires full 8-byte alignment so target 2's
            // `dm_target_spec` is aligned, while target 2 (final) fits with 1 unpadded byte;
            // overflowing on target 2 sets DM_BUFFER_FULL_FLAG with zero bytes written.
            {
                let multi_name = "dm-multi-status-bounds";
                let mut multi_create = init_dm_ioctl(multi_name).as_bytes().to_vec();
                dm_ioctl_call(current_task, &dm_control, DM_DEV_CREATE, &mut multi_create)
                    .expect("DM_DEV_CREATE multi bounds");
                let multi_minor = DeviceId::from_bits(
                    uapi::dm_ioctl::read_from_bytes(&multi_create).expect("parse create").dev,
                )
                .minor();
                let multi_dm = registry.devices.lock().get(&multi_minor).expect("multi dm").clone();
                let first_target = new_error_target();
                let target_len = first_target.length;
                let mut second_target = new_error_target();
                second_target.sector_start = target_len;
                resume_with_table(
                    &multi_dm,
                    DmDeviceTable { targets: vec![first_target, second_target], readonly: true },
                );

                let entry_size = spec_size + 8;
                let two_targets_min = DM_IOCTL_SIZE + entry_size + spec_size + 1;
                for overflow_size in [DM_IOCTL_SIZE + entry_size, two_targets_min - 1] {
                    let (out_io, buf) = call_dm_ioctl_sized(
                        current_task,
                        &dm_control,
                        DM_TABLE_STATUS,
                        multi_name,
                        0,
                        overflow_size,
                    )
                    .expect("DM_TABLE_STATUS multi overflow");
                    assert_ne!(out_io.flags & DM_BUFFER_FULL_FLAG, 0);
                    assert_eq!(out_io.data_size, DATA_SIZE);
                    assert_eq!(out_io.data_start, DM_IOCTL_SIZE);
                    assert_eq!(out_io.target_count, 2);
                    assert!(
                        buf[DM_IOCTL_SIZE as usize..].iter().all(|&b| b == 0xaa),
                        "multi-target DM_TABLE_STATUS overflow must not write partial targets"
                    );
                }

                for (fit_size, expected_second_next) in [
                    (two_targets_min, entry_size + spec_size + 1),
                    (DM_IOCTL_SIZE + 2 * entry_size, 2 * entry_size),
                ] {
                    let (out_fit, buf) = call_dm_ioctl_sized(
                        current_task,
                        &dm_control,
                        DM_TABLE_STATUS,
                        multi_name,
                        0,
                        fit_size,
                    )
                    .expect("DM_TABLE_STATUS multi fit");
                    assert_eq!(out_fit.flags & DM_BUFFER_FULL_FLAG, 0);
                    assert_eq!(out_fit.target_count, 2);
                    assert_eq!(out_fit.data_size, two_targets_min);
                    assert_eq!(out_fit.data_start, DM_IOCTL_SIZE);

                    let spec1_off = DM_IOCTL_SIZE as usize;
                    let spec1 = uapi::dm_target_spec::read_from_bytes(
                        &buf[spec1_off..spec1_off + spec_size as usize],
                    )
                    .expect("parse target 1 spec");
                    assert_eq!(spec1.sector_start, 0);
                    assert_eq!(spec1.length, target_len);
                    assert_eq!(spec1.next, entry_size);
                    assert_eq!(buf[spec1_off + spec_size as usize], 0);

                    let spec2_off = DM_IOCTL_SIZE as usize + spec1.next as usize;
                    let spec2 = uapi::dm_target_spec::read_from_bytes(
                        &buf[spec2_off..spec2_off + spec_size as usize],
                    )
                    .expect("parse target 2 spec");
                    assert_eq!(spec2.sector_start, target_len);
                    assert_eq!(spec2.length, target_len);
                    assert_eq!(spec2.next, expected_second_next);
                    assert_eq!(buf[spec2_off + spec_size as usize], 0);
                }
            }
        })
        .await;
    }

    #[::fuchsia::test]
    async fn test_dm_list_devices_and_versions_boundary_sizing() {
        spawn_kernel_and_run(async |current_task| {
            let (_registry, dm_control) = create_test_dm_control(current_task);

            // Empty device list flags `DM_BUFFER_FULL_FLAG` when `data_size < DM_IOCTL_SIZE`
            // (never returning `data_size < data_start`), and returns `DM_IOCTL_SIZE` (312)
            // when `data_size >= DM_IOCTL_SIZE`, preserving header version.
            let expected_version = [DM_VERSION_MAJOR, DM_VERSION_MINOR, DM_VERSION_PATCHLEVEL];

            for (size, expect_full, expected_out_size) in [
                (DATA_SIZE, true, DATA_SIZE),
                (DM_IOCTL_SIZE - 1, true, DATA_SIZE),
                (DM_IOCTL_SIZE, false, DM_IOCTL_SIZE),
                (DM_IOCTL_SIZE + 64, false, DM_IOCTL_SIZE),
            ] {
                let (out_io, _) =
                    call_dm_ioctl_sized(current_task, &dm_control, DM_LIST_DEVICES, "", 0, size)
                        .expect("DM_LIST_DEVICES empty");
                assert_eq!(out_io.version, expected_version);
                assert_eq!(
                    (out_io.flags & DM_BUFFER_FULL_FLAG) != 0,
                    expect_full,
                    "DM_LIST_DEVICES empty size={size}"
                );
                assert_eq!(out_io.data_size, expected_out_size);
                assert_eq!(out_io.data_start, DM_IOCTL_SIZE);
            }

            // DM_LIST_VERSIONS: "verity\0" (7 bytes) after dm_target_versions (16 bytes) -> 24,
            // with `next == 0` on the final (only) entry.
            let version_entry_size = (std::mem::size_of::<uapi::dm_target_versions>()
                + b"verity\0".len())
            .next_multiple_of(8) as u32;
            for (size, expect_full) in [
                (DATA_SIZE, true),
                (DM_IOCTL_SIZE, true),
                (DM_IOCTL_SIZE + version_entry_size - 1, true),
                (DM_IOCTL_SIZE + version_entry_size, false),
            ] {
                let (out_io, buf) =
                    call_dm_ioctl_sized(current_task, &dm_control, DM_LIST_VERSIONS, "", 0, size)
                        .expect("DM_LIST_VERSIONS");
                assert_eq!(out_io.version, expected_version);
                assert_eq!(
                    (out_io.flags & DM_BUFFER_FULL_FLAG) != 0,
                    expect_full,
                    "DM_LIST_VERSIONS size={size}"
                );
                assert_eq!(out_io.data_start, DM_IOCTL_SIZE);
                if expect_full {
                    assert_eq!(out_io.data_size, DATA_SIZE);
                    assert!(buf[DM_IOCTL_SIZE as usize..].iter().all(|&b| b == 0xaa));
                } else {
                    assert_eq!(out_io.data_size, DM_IOCTL_SIZE + version_entry_size);
                    let tv = uapi::dm_target_versions::read_from_bytes(
                        &buf[DM_IOCTL_SIZE as usize
                            ..DM_IOCTL_SIZE as usize
                                + std::mem::size_of::<uapi::dm_target_versions>()],
                    )
                    .expect("parse dm_target_versions");
                    assert_eq!(tv.next, 0);
                    let name = std::ffi::CStr::from_bytes_until_nul(
                        &buf[DM_IOCTL_SIZE as usize
                            + std::mem::size_of::<uapi::dm_target_versions>()..],
                    )
                    .expect("version name");
                    assert_eq!(name.to_str().expect("utf8"), "verity");
                }
            }

            let name_offset = std::mem::offset_of!(uapi::dm_name_list, name);
            let dm_list_entry_size =
                |name: &str| ((name_offset + name.len() + 1).next_multiple_of(8) + 8) as u32;
            let assert_dm_list_devices_bounds =
                |sizes: &[(u32, bool)], expected: &[(&str, u64)]| {
                    let total_entries_size: u32 =
                        expected.iter().map(|&(name, _)| dm_list_entry_size(name)).sum();
                    let last_idx = expected.len().saturating_sub(1);
                    for &(size, expect_full) in sizes {
                        let (out_io, buf) = call_dm_ioctl_sized(
                            current_task,
                            &dm_control,
                            DM_LIST_DEVICES,
                            "",
                            0,
                            size,
                        )
                        .expect("DM_LIST_DEVICES");
                        assert_eq!(out_io.version, expected_version);
                        assert_eq!(
                            (out_io.flags & DM_BUFFER_FULL_FLAG) != 0,
                            expect_full,
                            "DM_LIST_DEVICES size={size}, devices={}",
                            expected.len()
                        );
                        assert_eq!(out_io.data_start, DM_IOCTL_SIZE);
                        if expect_full {
                            assert_eq!(out_io.data_size, DATA_SIZE);
                            assert!(
                                buf[DM_IOCTL_SIZE as usize..].iter().all(|&b| b == 0xaa),
                                "DM_LIST_DEVICES overflow modified buffer for size={size}"
                            );
                        } else {
                            assert_eq!(out_io.data_size, DM_IOCTL_SIZE + total_entries_size);
                            let mut parsed = Vec::new();
                            let mut cursor = DM_IOCTL_SIZE as usize;
                            for (idx, &(expected_name, _)) in expected.iter().enumerate() {
                                let nl = uapi::dm_name_list::read_from_bytes(
                                    &buf[cursor
                                        ..cursor + std::mem::size_of::<uapi::dm_name_list>()],
                                )
                                .expect("parse dm_name_list");
                                let name = std::ffi::CStr::from_bytes_until_nul(
                                    &buf[cursor + name_offset..],
                                )
                                .expect("device name")
                                .to_str()
                                .expect("utf8")
                                .to_string();
                                parsed.push((name, nl.dev));
                                if idx < last_idx {
                                    assert_eq!(nl.next, dm_list_entry_size(expected_name));
                                    assert_ne!(nl.next, 0);
                                    cursor += nl.next as usize;
                                } else {
                                    assert_eq!(nl.next, 0);
                                }
                            }
                            let expected_owned: Vec<(String, u64)> =
                                expected.iter().map(|&(n, d)| (n.to_string(), d)).collect();
                            assert_eq!(parsed, expected_owned);
                        }
                    }
                };

            // DM_LIST_DEVICES single-device exact fit (`next == 0` on final entry) vs overflow.
            let mut create_a = init_dm_ioctl("dm-a").as_bytes().to_vec();
            dm_ioctl_call(current_task, &dm_control, DM_DEV_CREATE, &mut create_a)
                .expect("create dm-a");
            let created_a = uapi::dm_ioctl::read_from_bytes(&create_a[..DM_IOCTL_SIZE as usize])
                .expect("parse create dm-a");
            let entry_a_size = dm_list_entry_size("dm-a");
            assert_dm_list_devices_bounds(
                &[
                    (DATA_SIZE, true),
                    (DM_IOCTL_SIZE, true),
                    (DM_IOCTL_SIZE + entry_a_size - 1, true),
                    (DM_IOCTL_SIZE + entry_a_size, false),
                ],
                &[("dm-a", created_a.dev)],
            );

            // Multi-device DM_LIST_DEVICES: overflows without modifying user payload when not all
            // devices fit; sets non-zero `next` on intermediate entries and `next == 0` on final.
            let mut create_b = init_dm_ioctl("dm-bb").as_bytes().to_vec();
            dm_ioctl_call(current_task, &dm_control, DM_DEV_CREATE, &mut create_b)
                .expect("create dm-bb");
            let created_b = uapi::dm_ioctl::read_from_bytes(&create_b[..DM_IOCTL_SIZE as usize])
                .expect("parse create dm-bb");
            let total_entries_size = entry_a_size + dm_list_entry_size("dm-bb");
            assert_dm_list_devices_bounds(
                &[
                    (DM_IOCTL_SIZE + entry_a_size, true),
                    (DM_IOCTL_SIZE + total_entries_size - 1, true),
                    (DM_IOCTL_SIZE + total_entries_size, false),
                ],
                &[("dm-a", created_a.dev), ("dm-bb", created_b.dev)],
            );
        })
        .await;
    }

    #[::fuchsia::test]
    async fn test_dm_device_read_bounds_sector_start_and_error_target() {
        spawn_kernel_and_run(async |current_task| {
            let block_size = 4096usize;
            let data: Vec<u8> = (0..(block_size * 2)).map(|i| ((i * 7) % 251) as u8).collect();
            let salt = b"\xaa\xbb";
            let (tree, root_hex) = build_sha256_merkle_tree(&data, block_size, salt);
            install_test_block_devices(current_task, vec![(0, data.clone()), (1, tree)]);
            device_mapper_init(current_task.kernel()).expect("device_mapper_init");

            // Valid length with non-zero sector_start returns Ok(0) before `start`, reads and
            // verifies data at `offset = start`, and returns Ok(0) at `offset = end`.
            let sectors = (data.len() as u64) / SECTOR_SIZE;
            let params = format!("1 7:0 7:1 4096 4096 2 0 sha256 {root_hex} aabb");
            let shifted_dm = Arc::new(DmDevice::default());
            let shifted_target_type = parse_parameter_string(
                current_task,
                &shifted_dm,
                "verity",
                &params,
                sectors,
                DeviceMapperFlags::READONLY,
            )
            .expect("shifted verity target");
            let shifted_target = DmDeviceTarget {
                sector_start: 8,
                length: sectors,
                status: 0,
                name: [0; DM_MAX_TYPE_NAME as usize],
                target_type: shifted_target_type,
            };
            let start_bytes = 8usize * SECTOR_SIZE as usize;
            let shifted_file = new_dm_device_file(
                current_task,
                Some(DmDeviceTable { targets: vec![shifted_target], readonly: true }),
                false,
                OpenFlags::RDONLY,
            );
            let mut out = VecOutputBuffer::new(block_size);
            assert_eq!(shifted_file.ops().read(&shifted_file, current_task, 0, &mut out), Ok(0));
            let mut in_range_out = VecOutputBuffer::new(data.len());
            assert_eq!(
                shifted_file.ops().read(
                    &shifted_file,
                    current_task,
                    start_bytes,
                    &mut in_range_out
                ),
                Ok(data.len())
            );
            assert_eq!(in_range_out.data(), data.as_slice());
            let mut at_end_out = VecOutputBuffer::new(block_size);
            assert_eq!(
                shifted_file.ops().read(
                    &shifted_file,
                    current_task,
                    start_bytes + data.len(),
                    &mut at_end_out,
                ),
                Ok(0)
            );

            // Overflowing Verity target length returns EINVAL cleanly.
            let backing = anon_test_file(
                current_task,
                Box::new(InMemoryBlockOps {
                    data: Arc::new(data.clone()),
                    corrupt_first_byte: Arc::new(AtomicBool::new(false)),
                    max_read_len: None,
                }),
                OpenFlags::RDONLY,
            );
            let mut overflow_target = new_verity_target(backing);
            overflow_target.length = u64::MAX;
            let overflow_table = DmDeviceTable { targets: vec![overflow_target], readonly: true };
            assert_eq!(overflow_table.size(), usize::MAX);
            let overflow_file =
                new_dm_device_file(current_task, Some(overflow_table), false, OpenFlags::RDONLY);
            let mut out = VecOutputBuffer::new(block_size);
            assert_eq!(
                overflow_file.ops().read(&overflow_file, current_task, 0, &mut out),
                error!(EINVAL)
            );

            // Error target with u64::MAX length returns EIO at offset 0, and shifted Error target
            // returns Ok(0) before sector_start.
            let mut max_err_target = new_error_target();
            max_err_target.length = u64::MAX;
            let max_err_file = new_dm_device_file(
                current_task,
                Some(DmDeviceTable { targets: vec![max_err_target], readonly: true }),
                false,
                OpenFlags::RDONLY,
            );
            let mut out = VecOutputBuffer::new(block_size);
            assert_eq!(
                max_err_file.ops().read(&max_err_file, current_task, 0, &mut out),
                error!(EIO)
            );

            let mut shifted_err_target = new_error_target();
            shifted_err_target.sector_start = 8;
            let shifted_err_file = new_dm_device_file(
                current_task,
                Some(DmDeviceTable { targets: vec![shifted_err_target], readonly: true }),
                false,
                OpenFlags::RDONLY,
            );
            let mut out = VecOutputBuffer::new(block_size);
            assert_eq!(
                shifted_err_file.ops().read(&shifted_err_file, current_task, 0, &mut out),
                Ok(0)
            );
        })
        .await;
    }

    #[::fuchsia::test]
    async fn test_dm_device_nested_read_without_state_lock() {
        struct ReadLockCheckingOps {
            backing: FileHandle,
            devices_to_lock: Vec<Arc<DmDevice>>,
            checked: Arc<AtomicBool>,
        }

        impl FileOps for ReadLockCheckingOps {
            fileops_impl_seekable!();
            fileops_impl_noop_sync!();

            fn read(
                &self,
                _file: &FileObject,
                current_task: &CurrentTask,
                offset: usize,
                data: &mut dyn OutputBuffer,
            ) -> Result<usize, Errno> {
                // Re-locking both devices verifies `DmDeviceFile::read` released
                // `DmDeviceStateLock` before delegating in both debug and release builds.
                for device in &self.devices_to_lock {
                    let _state = device.state.lock();
                }
                self.checked.store(true, Ordering::Relaxed);
                self.backing.ops().read(&*self.backing, current_task, offset, data)
            }

            fn write(
                &self,
                _file: &FileObject,
                _current_task: &CurrentTask,
                _offset: usize,
                _data: &mut dyn InputBuffer,
            ) -> Result<usize, Errno> {
                error!(EACCES)
            }
        }

        spawn_kernel_and_run(async |current_task| {
            let block_size = 4096usize;
            let data: Vec<u8> = (0..(block_size * 2)).map(|i| ((i * 7) % 251) as u8).collect();
            let salt = b"\xaa\xbb";
            let (tree, root_hex) = build_sha256_merkle_tree(&data, block_size, salt);
            install_test_block_devices(current_task, vec![(0, data.clone()), (1, tree)]);
            device_mapper_init(current_task.kernel()).expect("device_mapper_init");

            let sectors = (data.len() as u64) / SECTOR_SIZE;
            let params = format!("1 7:0 7:1 4096 4096 2 0 sha256 {root_hex} aabb");
            let inner_dm = Arc::new(DmDevice::default());
            let outer_dm = Arc::new(DmDevice::default());
            let checked = Arc::new(AtomicBool::new(false));
            let TargetType::Verity(inner_template) = parse_parameter_string(
                current_task,
                &inner_dm,
                "verity",
                &params,
                sectors,
                DeviceMapperFlags::READONLY,
            )
            .expect("inner verity target") else {
                panic!("expected verity target");
            };
            let lock_checking_backing = anon_test_file(
                current_task,
                Box::new(ReadLockCheckingOps {
                    backing: Arc::clone(&inner_template.block_device),
                    devices_to_lock: vec![Arc::clone(&outer_dm), Arc::clone(&inner_dm)],
                    checked: Arc::clone(&checked),
                }),
                OpenFlags::RDONLY,
            );
            resume_verity_with_backing(&inner_dm, &inner_template, sectors, lock_checking_backing);
            let inner_file = open_dm_device_file(current_task, &inner_dm, OpenFlags::RDONLY);

            let TargetType::Verity(outer_template) = parse_parameter_string(
                current_task,
                &outer_dm,
                "verity",
                &params,
                sectors,
                DeviceMapperFlags::READONLY,
            )
            .expect("outer verity template") else {
                panic!("expected verity target");
            };
            resume_verity_with_backing(&outer_dm, &outer_template, sectors, inner_file);

            let outer_file = open_dm_device_file(current_task, &outer_dm, OpenFlags::RDONLY);
            let mut nested_out = VecOutputBuffer::new(data.len());
            let read = outer_file
                .ops()
                .read(&outer_file, current_task, 0, &mut nested_out)
                .expect("nested dm -> dm read");
            assert_eq!(read, data.len());
            assert_eq!(nested_out.data(), data.as_slice());
            assert!(checked.load(Ordering::Relaxed));
        })
        .await;
    }

    struct MultichunkVeritySetup {
        dm_control: FileHandle,
        registry: Arc<DeviceMapperRegistry>,
        template_verity: Box<VerityTarget>,
        data: Vec<u8>,
        block_size: usize,
        sectors: u64,
    }

    fn setup_multichunk_verity(current_task: &CurrentTask) -> MultichunkVeritySetup {
        let block_size = 4096usize;
        let salt = b"\xaa\xbb";
        let large_blocks = (MAX_DM_READ_CHUNK_SIZE / block_size) + 4;
        let data: Vec<u8> =
            (0..(block_size * large_blocks)).map(|i| ((i * 13) % 251) as u8).collect();
        let (large_tree, large_root_hex) = build_sha256_merkle_tree(&data, block_size, salt);

        // Minor 0 serves `data` with a 5000-byte per-read cap (non-block-aligned) to
        // exercise multi-chunk verified reads and partial backing-read reassembly.
        install_test_block_devices_with_caps(
            current_task,
            vec![(0, data.clone(), Some(5000)), (1, large_tree, None)],
        );
        device_mapper_init(current_task.kernel()).expect("device_mapper_init");

        let registry = current_task.kernel().expando.get::<DeviceMapperRegistry>();
        let dm_control = anon_test_file(
            current_task,
            Box::new(DeviceMapper::new(registry.clone())),
            OpenFlags::RDWR,
        );
        let sectors = (data.len() as u64) / SECTOR_SIZE;
        let large_params = format!(
            "1 7:0 7:1 {block_size} {block_size} {large_blocks} 0 sha256 {large_root_hex} aabb"
        );
        assert!(data.len() > MAX_DM_READ_CHUNK_SIZE);

        let clean_dm = Arc::new(DmDevice::default());
        let TargetType::Verity(template_verity) = parse_parameter_string(
            current_task,
            &clean_dm,
            "verity",
            &large_params,
            sectors,
            DeviceMapperFlags::READONLY,
        )
        .expect("large verity target") else {
            panic!("expected verity target");
        };
        MultichunkVeritySetup { dm_control, registry, template_verity, data, block_size, sectors }
    }

    fn install_multichunk_verity_device(
        current_task: &CurrentTask,
        setup: &MultichunkVeritySetup,
        name: &str,
        backing: FileHandle,
    ) -> (Arc<DmDevice>, FileHandle) {
        let mut create_buf = init_dm_ioctl(name).as_bytes().to_vec();
        dm_ioctl_call(current_task, &setup.dm_control, DM_DEV_CREATE, &mut create_buf)
            .expect("DM_DEV_CREATE");
        let created_minor = DeviceId::from_bits(
            uapi::dm_ioctl::read_from_bytes(&create_buf).expect("create ioctl").dev,
        )
        .minor();
        let dm = setup.registry.devices.lock().get(&created_minor).expect("dm device").clone();
        resume_verity_with_backing(&dm, &setup.template_verity, setup.sectors, backing);
        let file = open_dm_device_file(current_task, &dm, OpenFlags::RDONLY);
        (dm, file)
    }

    #[::fuchsia::test]
    async fn test_dm_device_read_multichunk_partial_and_later_chunk_failures() {
        struct BackingFailAfterOffsetOps {
            data: Arc<Vec<u8>>,
            fail_from: usize,
            err: Errno,
        }

        impl FileOps for BackingFailAfterOffsetOps {
            fileops_impl_seekable!();
            fileops_impl_noop_sync!();

            fn read(
                &self,
                _file: &FileObject,
                _current_task: &CurrentTask,
                offset: usize,
                data: &mut dyn OutputBuffer,
            ) -> Result<usize, Errno> {
                if offset >= self.fail_from {
                    return Err(self.err.clone());
                }
                let avail_end = std::cmp::min(self.data.len(), self.fail_from);
                if offset >= avail_end {
                    return Ok(0);
                }
                let to_copy = std::cmp::min(data.available(), avail_end - offset);
                data.write_all(&self.data[offset..offset + to_copy])
            }

            fn write(
                &self,
                _file: &FileObject,
                _current_task: &CurrentTask,
                _offset: usize,
                _data: &mut dyn InputBuffer,
            ) -> Result<usize, Errno> {
                error!(EACCES)
            }
        }

        spawn_kernel_and_run(async |current_task| {
            let setup = setup_multichunk_verity(current_task);

            // Clean multi-chunk read over partial 5000-byte backing reads succeeds completely.
            let (_clean_dm, clean_file) = install_multichunk_verity_device(
                current_task,
                &setup,
                "dm-c2-clean",
                setup.template_verity.block_device.clone(),
            );
            let mut large_out = VecOutputBuffer::new(setup.data.len());
            let large_read = clean_file
                .ops()
                .read(&clean_file, current_task, 0, &mut large_out)
                .expect("multi-chunk read over partial backing");
            assert_eq!(large_read, setup.data.len());
            assert_eq!(large_out.data(), setup.data.as_slice());

            let chunk1_len = MAX_DM_READ_CHUNK_SIZE;
            let mid_chunk_len = chunk1_len + 2 * setup.block_size;
            let mut corrupt_c2_data = setup.data.clone();
            corrupt_c2_data[chunk1_len] ^= 0xff;
            let in_mem_backing = |bytes: Vec<u8>| {
                anon_test_file(
                    current_task,
                    Box::new(InMemoryBlockOps {
                        data: Arc::new(bytes),
                        corrupt_first_byte: Arc::new(AtomicBool::new(false)),
                        max_read_len: None,
                    }),
                    OpenFlags::RDONLY,
                )
            };

            struct Chunk2Case {
                name: &'static str,
                backing: FileHandle,
                expected_read_len: usize,
                expected_status: &'static str,
                tail_offset: usize,
                expected_tail_result: Result<usize, Errno>,
            }
            let chunk2_cases = [
                Chunk2Case {
                    name: "dm-c2-corrupt",
                    backing: in_mem_backing(corrupt_c2_data),
                    expected_read_len: chunk1_len,
                    expected_status: "C",
                    tail_offset: chunk1_len,
                    expected_tail_result: error!(EINVAL),
                },
                Chunk2Case {
                    name: "dm-c2-short-eof",
                    backing: in_mem_backing(setup.data[..chunk1_len + 100].to_vec()),
                    expected_read_len: chunk1_len,
                    expected_status: "V",
                    tail_offset: chunk1_len,
                    expected_tail_result: error!(EINVAL),
                },
                Chunk2Case {
                    name: "dm-c2-backing-err",
                    backing: anon_test_file(
                        current_task,
                        Box::new(BackingFailAfterOffsetOps {
                            data: Arc::new(setup.data.clone()),
                            fail_from: chunk1_len,
                            err: errno!(EIO),
                        }),
                        OpenFlags::RDONLY,
                    ),
                    expected_read_len: chunk1_len,
                    expected_status: "V",
                    tail_offset: chunk1_len,
                    expected_tail_result: error!(EIO),
                },
                Chunk2Case {
                    name: "dm-c2-aligned-boundary-eof",
                    backing: in_mem_backing(setup.data[..chunk1_len].to_vec()),
                    expected_read_len: chunk1_len,
                    expected_status: "V",
                    tail_offset: chunk1_len,
                    expected_tail_result: Ok(0),
                },
                Chunk2Case {
                    name: "dm-c2-aligned-mid-eof",
                    backing: in_mem_backing(setup.data[..mid_chunk_len].to_vec()),
                    expected_read_len: mid_chunk_len,
                    expected_status: "V",
                    tail_offset: mid_chunk_len,
                    expected_tail_result: Ok(0),
                },
            ];
            for case in chunk2_cases {
                let (_dm, file) =
                    install_multichunk_verity_device(current_task, &setup, case.name, case.backing);
                let mut out = VecOutputBuffer::new(setup.data.len());
                assert_eq!(
                    file.ops().read(&file, current_task, 0, &mut out),
                    Ok(case.expected_read_len),
                    "{}",
                    case.name
                );
                assert_eq!(out.data(), &setup.data[..case.expected_read_len], "{}", case.name);
                assert_eq!(
                    query_dm_verity_status(current_task, &setup.dm_control, case.name).1,
                    case.expected_status,
                    "{}",
                    case.name
                );
                let mut tail_out = VecOutputBuffer::new(setup.block_size);
                assert_eq!(
                    file.ops().read(&file, current_task, case.tail_offset, &mut tail_out),
                    case.expected_tail_result,
                    "{}",
                    case.name
                );
                assert_eq!(
                    query_dm_verity_status(current_task, &setup.dm_control, case.name).1,
                    case.expected_status,
                    "{}",
                    case.name
                );
            }
        })
        .await;
    }

    #[::fuchsia::test]
    async fn test_dm_device_read_multichunk_user_buffer_efault() {
        spawn_kernel_and_run(async |current_task| {
            let setup = setup_multichunk_verity(current_task);
            let total_len = setup.data.len();
            let chunk1_len = MAX_DM_READ_CHUNK_SIZE;
            assert!(total_len > chunk1_len);

            let (_dm, file) = install_multichunk_verity_device(
                current_task,
                &setup,
                "dm-user-efault",
                setup.template_verity.block_device.clone(),
            );

            // Multi-chunk `UserBuffersOutputBuffer` read across a full mapped range advances
            // across chunks and writes all bytes.
            let full_addr = map_memory_anywhere(current_task, total_len as u64);
            let mut full_user_out =
                UserBuffersOutputBuffer::unified_new_at(current_task, full_addr, total_len)
                    .expect("full UserBuffersOutputBuffer");
            assert_eq!(file.ops().read(&file, current_task, 0, &mut full_user_out), Ok(total_len));
            assert_eq!(full_user_out.bytes_written(), total_len);
            assert_eq!(full_user_out.available(), 0);
            let written = current_task.read_memory_to_vec(full_addr, total_len).expect("read full");
            assert_eq!(written, setup.data);
            current_task.mm().expect("mm").unmap(full_addr, total_len).expect("unmap full");

            // Unmapping the second chunk (`[chunk1_len .. total_len)`) lets chunk 1 succeed and
            // advance `UserBuffersOutputBuffer`, then returns `Ok(chunk1_len)` on chunk 2 `EFAULT`
            // while preserving `"V"` status.
            let partial_addr = map_memory_anywhere(current_task, total_len as u64);
            let chunk2_addr = (partial_addr + chunk1_len).expect("chunk2 addr");
            current_task
                .mm()
                .expect("mm")
                .unmap(chunk2_addr, total_len - chunk1_len)
                .expect("unmap chunk2");
            let mut partial_user_out =
                UserBuffersOutputBuffer::unified_new_at(current_task, partial_addr, total_len)
                    .expect("partial UserBuffersOutputBuffer");
            assert_eq!(
                file.ops().read(&file, current_task, 0, &mut partial_user_out),
                Ok(chunk1_len)
            );
            assert_eq!(partial_user_out.bytes_written(), chunk1_len);
            assert_eq!(partial_user_out.available(), total_len - chunk1_len);
            let partial_written =
                current_task.read_memory_to_vec(partial_addr, chunk1_len).expect("read chunk1");
            assert_eq!(partial_written, setup.data[..chunk1_len]);
            assert_eq!(
                query_dm_verity_status(current_task, &setup.dm_control, "dm-user-efault").1,
                "V"
            );

            // Reading directly into the unmapped range with zero prior progress returns `EFAULT`
            // and still preserves `"V"` status.
            let mut unmapped_out = UserBuffersOutputBuffer::unified_new_at(
                current_task,
                chunk2_addr,
                setup.block_size,
            )
            .expect("unmapped UserBuffersOutputBuffer");
            assert_eq!(
                file.ops().read(&file, current_task, chunk1_len, &mut unmapped_out),
                error!(EFAULT)
            );
            assert_eq!(
                query_dm_verity_status(current_task, &setup.dm_control, "dm-user-efault").1,
                "V"
            );
            current_task.mm().expect("mm").unmap(partial_addr, chunk1_len).expect("unmap chunk1");
        })
        .await;
    }

    #[::fuchsia::test]
    async fn test_dm_device_read_short_eof_vs_corrupted_status() {
        spawn_kernel_and_run(async |current_task| {
            let block_size = 4096usize;
            let data: Vec<u8> = (0..(block_size * 2)).map(|i| ((i * 7) % 251) as u8).collect();
            let salt = b"\xaa\xbb";
            let (tree, root_hex) = build_sha256_merkle_tree(&data, block_size, salt);
            let short_unaligned_data = data[..block_size + 100].to_vec();
            let corrupt_flags = install_test_block_devices_with_corrupt_flags(
                current_task,
                vec![(0, data.clone()), (1, tree), (2, short_unaligned_data)],
            );
            device_mapper_init(current_task.kernel()).expect("device_mapper_init");

            let registry = current_task.kernel().expando.get::<DeviceMapperRegistry>();
            let dm_control = anon_test_file(
                current_task,
                Box::new(DeviceMapper::new(registry.clone())),
                OpenFlags::RDWR,
            );
            let ioctl_size = std::mem::size_of::<uapi::dm_ioctl>() as u32;
            let sectors = (data.len() as u64) / SECTOR_SIZE;

            let setup_verity_dev = |name: &str, data_minor: u32| -> FileHandle {
                let mut create_buf = init_dm_ioctl(name).as_bytes().to_vec();
                dm_ioctl_call(current_task, &dm_control, DM_DEV_CREATE, &mut create_buf)
                    .expect("DM_DEV_CREATE");
                let minor = DeviceId::from_bits(
                    uapi::dm_ioctl::read_from_bytes(&create_buf).expect("parse create").dev,
                )
                .minor();
                let params = format!("1 7:{data_minor} 7:1 4096 4096 2 0 sha256 {root_hex} aabb");
                let payload =
                    build_single_target_payload(0, sectors, b"verity", params.as_bytes(), None);
                let mut load_buf =
                    build_table_load_buf(name, DM_READONLY_FLAG, 1, ioctl_size, None, &payload);
                dm_ioctl_call(current_task, &dm_control, DM_TABLE_LOAD, &mut load_buf)
                    .expect("DM_TABLE_LOAD");
                let mut resume_buf = init_dm_ioctl(name).as_bytes().to_vec();
                dm_ioctl_call(current_task, &dm_control, DM_DEV_SUSPEND, &mut resume_buf)
                    .expect("DM_DEV_SUSPEND");
                let dm = registry.devices.lock().get(&minor).expect("dm").clone();
                open_dm_device_file(current_task, &dm, OpenFlags::RDONLY)
            };

            // Unaligned short EOF returns EINVAL without marking the target corrupted (`"V"`).
            let short_file = setup_verity_dev("dm-short-eof", 2);
            let mut out = VecOutputBuffer::new(data.len());
            assert_eq!(
                short_file.ops().read(&short_file, current_task, 0, &mut out),
                error!(EINVAL)
            );
            assert_eq!(query_dm_verity_status(current_task, &dm_control, "dm-short-eof").1, "V");

            // Actual corrupted full block returns EINVAL and transitions status to `"C"`.
            let corrupt_file = setup_verity_dev("dm-corrupt-block", 0);
            corrupt_flags.get(&0).expect("flag 0").store(true, Ordering::Relaxed);
            let mut corrupt_out = VecOutputBuffer::new(block_size);
            assert_eq!(
                corrupt_file.ops().read(&corrupt_file, current_task, 0, &mut corrupt_out),
                error!(EINVAL)
            );
            assert_eq!(
                query_dm_verity_status(current_task, &dm_control, "dm-corrupt-block").1,
                "C"
            );
        })
        .await;
    }

    #[::fuchsia::test]
    async fn test_dm_device_read_cycle_returns_eloop() {
        spawn_kernel_and_run(async |current_task| {
            let block_size = 4096usize;
            let data: Vec<u8> = (0..(block_size * 2)).map(|i| ((i * 7) % 251) as u8).collect();
            let salt = b"\xaa\xbb";
            let (tree, root_hex) = build_sha256_merkle_tree(&data, block_size, salt);
            install_test_block_devices(current_task, vec![(0, data.clone()), (1, tree)]);
            device_mapper_init(current_task.kernel()).expect("device_mapper_init");

            let sectors = (data.len() as u64) / SECTOR_SIZE;
            let params = format!("1 7:0 7:1 4096 4096 2 0 sha256 {root_hex} aabb");
            let read_cycle_slot = Arc::new(std::sync::OnceLock::new());
            let late_read_wrapper = anon_test_file(
                current_task,
                Box::new(LateBoundDelegatingOps { target: Arc::clone(&read_cycle_slot) }),
                OpenFlags::RDONLY,
            );
            let cycle_dm = new_dm_device(None, false);
            let TargetType::Verity(cycle_template) = parse_parameter_string(
                current_task,
                &cycle_dm,
                "verity",
                &params,
                sectors,
                DeviceMapperFlags::READONLY,
            )
            .expect("cycle template") else {
                panic!("expected verity target");
            };
            resume_verity_with_backing(&cycle_dm, &cycle_template, sectors, late_read_wrapper);
            let cycle_file = open_dm_device_file(current_task, &cycle_dm, OpenFlags::RDONLY);
            read_cycle_slot.set(cycle_file.clone()).expect("bind read cycle");
            let mut out = VecOutputBuffer::new(block_size);
            assert_eq!(
                cycle_file.ops().read(&cycle_file, current_task, 0, &mut out),
                error!(ELOOP)
            );
            let mut state = cycle_dm.state.lock();
            cycle_dm.remove_active_table(&mut state);
        })
        .await;
    }

    #[::fuchsia::test]
    async fn test_dm_device_ioctl_delegation_cycles_and_errors() {
        struct IoctlLockCheckingOps {
            devices_to_lock: Vec<Arc<DmDevice>>,
            expected_request: u32,
            return_value: usize,
        }

        impl FileOps for IoctlLockCheckingOps {
            fileops_impl_dataless!();
            fileops_impl_seekable!();
            fileops_impl_noop_sync!();

            fn ioctl(
                &self,
                _file: &FileObject,
                _current_task: &CurrentTask,
                request: u32,
                _arg: SyscallArg,
            ) -> Result<SyscallResult, Errno> {
                assert_eq!(request, self.expected_request);
                // Re-locking these `DmDevice`s succeeds only if `DmDeviceFile::ioctl` dropped
                // `DmDeviceStateLock` before delegating.
                for device in &self.devices_to_lock {
                    let _state = device.state.lock();
                }
                Ok(self.return_value.into())
            }
        }

        spawn_kernel_and_run(async |current_task| {
            // 1. Nested `dm -> dm` delegation works without holding `DmDeviceStateLock`.
            let inner_dm = new_dm_device(None, false);
            let outer_dm = new_dm_device(None, false);
            let backing = anon_test_file(
                current_task,
                Box::new(IoctlLockCheckingOps {
                    devices_to_lock: vec![Arc::clone(&inner_dm), Arc::clone(&outer_dm)],
                    expected_request: 0x1234,
                    return_value: 42,
                }),
                OpenFlags::RDONLY,
            );
            resume_with_table(
                &inner_dm,
                DmDeviceTable { targets: vec![new_verity_target(backing.clone())], readonly: true },
            );
            let inner_file = open_dm_device_file(current_task, &inner_dm, OpenFlags::RDONLY);
            resume_with_table(
                &outer_dm,
                DmDeviceTable {
                    targets: vec![new_verity_target(inner_file.clone())],
                    readonly: true,
                },
            );
            let outer_file = open_dm_device_file(current_task, &outer_dm, OpenFlags::RDONLY);
            assert_eq!(
                outer_file.ops().ioctl(&outer_file, current_task, 0x1234, 0usize.into()),
                Ok(42.into())
            );

            // 2. `ENOTTY` when suspended, when no active table, when multiple targets, or on an
            // "error" target.
            {
                let mut state = outer_dm.state.lock();
                outer_dm.suspend(&mut state);
            }
            assert_eq!(
                outer_file.ops().ioctl(&outer_file, current_task, 0x1234, 0usize.into()),
                error!(ENOTTY)
            );
            {
                let mut state = outer_dm.state.lock();
                outer_dm.remove_active_table(&mut state);
                outer_dm.resume(&mut state);
            }
            assert_eq!(
                outer_file.ops().ioctl(&outer_file, current_task, 0x1234, 0usize.into()),
                error!(ENOTTY)
            );
            let err_file = new_dm_device_file(
                current_task,
                Some(DmDeviceTable { targets: vec![new_error_target()], readonly: true }),
                false,
                OpenFlags::RDONLY,
            );
            assert_eq!(
                err_file.ops().ioctl(&err_file, current_task, 0x1234, 0usize.into()),
                error!(ENOTTY)
            );
            let multi_file = new_dm_device_file(
                current_task,
                Some(DmDeviceTable {
                    targets: vec![new_verity_target(backing.clone()), new_verity_target(backing)],
                    readonly: true,
                }),
                false,
                OpenFlags::RDONLY,
            );
            assert_eq!(
                multi_file.ops().ioctl(&multi_file, current_task, 0x1234, 0usize.into()),
                error!(ENOTTY)
            );

            // 3. Direct and 2-device cycles fail with `ELOOP`.
            let self_dm = new_dm_device(None, false);
            let self_file = open_dm_device_file(current_task, &self_dm, OpenFlags::RDONLY);
            resume_with_table(
                &self_dm,
                DmDeviceTable {
                    targets: vec![new_verity_target(self_file.clone())],
                    readonly: true,
                },
            );
            assert_eq!(
                self_file.ops().ioctl(&self_file, current_task, 0x1234, 0usize.into()),
                error!(ELOOP)
            );
            {
                let mut state = self_dm.state.lock();
                self_dm.remove_active_table(&mut state);
            }

            let target_slot = Arc::new(std::sync::OnceLock::new());
            let late_wrapper = anon_test_file(
                current_task,
                Box::new(LateBoundDelegatingOps { target: Arc::clone(&target_slot) }),
                OpenFlags::RDONLY,
            );
            let dm_a = new_verity_dm_device(late_wrapper);
            let dm_a_file = open_dm_device_file(current_task, &dm_a, OpenFlags::RDONLY);
            let dm_b = new_verity_dm_device(dm_a_file.clone());
            let dm_b_file = open_dm_device_file(current_task, &dm_b, OpenFlags::RDONLY);
            target_slot.set(dm_b_file).expect("set cycle target");
            assert_eq!(
                dm_a_file.ops().ioctl(&dm_a_file, current_task, 0x1234, 0usize.into()),
                error!(ELOOP)
            );
            {
                let mut state = dm_a.state.lock();
                dm_a.remove_active_table(&mut state);
            }
        })
        .await;
    }
}
