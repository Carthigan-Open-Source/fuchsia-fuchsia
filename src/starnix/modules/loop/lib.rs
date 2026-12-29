// Copyright 2023 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

#![recursion_limit = "256"]

use bitflags::bitflags;
use fuchsia_rcu::RcuArc;
use starnix_core::device::DeviceMode;
use starnix_core::device::kobject::{Device, DeviceMetadata};
use starnix_core::fs::sysfs::{BlockDeviceInfo, build_block_device_directory, get_sysfs};
use starnix_core::mm::memory::MemoryObject;
use starnix_core::mm::{
    MemoryAccessorExt, MemoryManager, PAGE_SIZE, ProtectionFlags, VMEX_RESOURCE,
};
use starnix_core::task::dynamic_thread_spawner::SpawnRequestBuilder;
use starnix_core::task::{CurrentTask, Kernel};
use starnix_core::vfs::buffers::{InputBuffer, OutputBuffer};
use starnix_core::vfs::pseudo::simple_file::{BytesFile, BytesFileOps};
use starnix_core::vfs::{
    Buffer, FdNumber, FileHandle, FileObject, FileOps, FileReleaser, FileToken, FsNodeOps,
    FsString, InputBufferCallback, NamespaceNode, PeekBufferSegmentsCallback,
    fileops_impl_dataless, fileops_impl_noop_sync, fileops_impl_seekable, fileops_impl_seekless,
};
use starnix_ext::map_ext::EntryExt;
use starnix_logging::track_stub;
use starnix_sync::{
    LockDepGuard, LockDepMutex, LockGuarded, LoopDeviceStateLock, LoopDevicesLock, allow_subclass,
};
use starnix_syscalls::{SUCCESS, SyscallArg, SyscallResult};
use starnix_types::user_buffer::UserBuffer;
use starnix_uapi::device_id::{DeviceId, LOOP_MAJOR};
use starnix_uapi::errors::Errno;
use starnix_uapi::open_flags::OpenFlags;
use starnix_uapi::user_address::UserRef;
use starnix_uapi::{
    __kernel_old_dev_t, BLKFLSBUF, BLKGETSIZE, BLKGETSIZE64, BLKRASET, LO_FLAGS_AUTOCLEAR,
    LO_FLAGS_DIRECT_IO, LO_FLAGS_PARTSCAN, LO_FLAGS_READ_ONLY, LO_KEY_SIZE, LOOP_CHANGE_FD,
    LOOP_CLR_FD, LOOP_CONFIGURE, LOOP_CTL_ADD, LOOP_CTL_GET_FREE, LOOP_CTL_REMOVE, LOOP_GET_STATUS,
    LOOP_GET_STATUS64, LOOP_SET_BLOCK_SIZE, LOOP_SET_CAPACITY, LOOP_SET_DIRECT_IO, LOOP_SET_FD,
    LOOP_SET_STATUS, LOOP_SET_STATUS64, errno, error, loop_info, loop_info64, mode, uapi,
};
use std::borrow::Cow;
use std::cell::RefCell;
use std::collections::btree_map::{BTreeMap, Entry};
use std::marker::PhantomData;
use std::sync::{Arc, Weak};
use zx::VmoChildOptions;

// See LOOP_SET_BLOCK_SIZE in <https://man7.org/linux/man-pages/man4/loop.4.html>.
const MIN_BLOCK_SIZE: u32 = 512;

// Maximum number of nested loop devices allowed in a backing chain.
const MAX_LOOP_BACKING_DEPTH: usize = 8;

bitflags! {
    #[derive(Clone, Copy, Debug, Default, PartialEq, Eq, PartialOrd, Ord, Hash)]
    struct LoopDeviceFlags: u32 {
        const READ_ONLY = LO_FLAGS_READ_ONLY;
        const AUTOCLEAR = LO_FLAGS_AUTOCLEAR;
        const PARTSCAN = LO_FLAGS_PARTSCAN;
        const DIRECT_IO = LO_FLAGS_DIRECT_IO;
    }
}

#[derive(Debug)]
struct LoopDeviceState {
    block_size: u32,
    k_device: Option<Device>,
    /// Incremented whenever the bound backing file or `size_limit` is attached, replaced,
    /// cleared, refreshed, or updated (`set_backing_file`, `clear`, `LOOP_CHANGE_FD`,
    /// `update_size_limit`, `set_info`), so lock-free stat paths like `LOOP_SET_CAPACITY` reject
    /// stale sizes after concurrent rebinds (including ABA rebinds to the same `FileHandle`),
    /// capacity refreshes, or `LOOP_SET_STATUS64`.
    backing_generation: u64,

    // See struct loop_info64 for details about these fields.
    offset: u64,
    size_limit: u64,
    flags: LoopDeviceFlags,

    // Encryption is not implemented.
    encrypt_type: u32,
    encrypt_key: Vec<u8>,
    init: [u64; 2],
}

impl Default for LoopDeviceState {
    fn default() -> Self {
        LoopDeviceState {
            block_size: MIN_BLOCK_SIZE,
            k_device: Default::default(),
            backing_generation: 0,
            offset: Default::default(),
            size_limit: Default::default(),
            flags: Default::default(),
            encrypt_type: Default::default(),
            encrypt_key: Default::default(),
            init: Default::default(),
        }
    }
}

impl LoopDeviceState {
    fn set_info(&mut self, info: &uapi::loop_info64) {
        let encrypt_key_size = info.lo_encrypt_key_size.clamp(0, LO_KEY_SIZE);
        self.offset = info.lo_offset;
        self.size_limit = info.lo_sizelimit;
        self.backing_generation = self.backing_generation.wrapping_add(1);
        self.flags = LoopDeviceFlags::from_bits_truncate(info.lo_flags);
        self.encrypt_type = info.lo_encrypt_type;
        self.encrypt_key = info.lo_encrypt_key[0..(encrypt_key_size as usize)].to_owned();
        self.init = info.lo_init;
    }

    fn set_k_device(&mut self, k_device: Device) {
        self.k_device = Some(k_device);
    }

    fn offset_for_backing_file(&self, offset: usize) -> usize {
        self.offset.saturating_add(offset as u64) as usize
    }
}

#[derive(Debug, Default)]
struct LoopDevice {
    number: u32,
    state: LockDepMutex<LoopDeviceState, LoopDeviceStateLock>,
    /// Current backing file handle, mutated only under `self.state.lock()` so lock-free readers
    /// (`can_map_executable`, `supports_shared_mmap_write_upgrade`, `backing_file`, `is_bound`)
    /// can read it without acquiring `LoopDeviceStateLock`.
    backing_file: LockGuarded<RcuArc<FileReleaser>, LoopDeviceState>,
}

struct LoopDeviceBackingFile(Weak<LoopDevice>);

impl LoopDeviceBackingFile {
    pub fn new_node(device: Weak<LoopDevice>) -> impl FsNodeOps {
        BytesFile::new_node(Self(device))
    }
}

impl BytesFileOps for LoopDeviceBackingFile {
    fn read(&self, current_task: &CurrentTask) -> Result<Cow<'_, [u8]>, Errno> {
        let mut path = self
            .0
            .upgrade()
            .ok_or_else(|| errno!(EINVAL))?
            .backing_file()
            .ok_or_else(|| errno!(EINVAL))
            .map(|file| file.name.path(&current_task.fs()))?;
        path.push(b'\n');
        Ok(Cow::Owned(path.into()))
    }
}

impl LoopDevice {
    fn new<'a>(kernel: &Kernel, minor: u32) -> Result<Arc<Self>, Errno> {
        let registry = &kernel.device_registry;
        let loop_device_name = FsString::from(format!("loop{minor}"));
        let block_class = registry.objects.block_class();
        let device = Arc::new(Self { number: minor, ..Default::default() });
        let device_weak = Arc::<LoopDevice>::downgrade(&device);
        let k_device = registry.add_major_device(
            kernel,
            loop_device_name.as_ref(),
            DeviceMetadata::new(
                loop_device_name.clone(),
                DeviceId::new(LOOP_MAJOR, minor),
                DeviceMode::Block,
            )
            // It is not generally true that all loop devices are disks, but it is true for
            // the ones we currently support. Future work should allow us to set this dynamically.
            .with_devtype("disk"),
            /* parent = */ None,
            block_class,
            |k_device, dir| build_block_device_directory(k_device, device_weak, dir),
        )?;
        {
            let mut state = device.state.lock();
            state.set_k_device(k_device);
        }
        Ok(device)
    }

    fn create_file_ops(self: &Arc<Self>) -> Box<dyn FileOps> {
        Box::new(LoopDeviceFile { device: self.clone() })
    }

    fn backing_file(&self) -> Option<FileHandle> {
        self.backing_file.upgrade()
    }

    fn is_bound(&self) -> bool {
        self.backing_file.is_some()
    }

    fn check_bound(&self, _state: &LoopDeviceState) -> Result<(), Errno> {
        if self.backing_file.is_none() { error!(ENXIO) } else { Ok(()) }
    }

    fn set_backing_file(
        self: &Arc<Self>,
        state: &mut LockDepGuard<'_, LoopDeviceState>,
        current_task: &CurrentTask,
        backing_file: FileHandle,
        backing_size: u64,
    ) -> Result<(), Errno> {
        if self.backing_file.is_some() {
            return error!(EBUSY);
        }
        if let Some(sysfs_dir) = state.k_device.as_ref().and_then(Device::dir) {
            let device_weak = Arc::downgrade(self);
            sysfs_dir.edit_with_task(current_task, &get_sysfs(current_task.kernel()), |dir| {
                dir.subdir("loop", 0o755, |dir| {
                    dir.entry(
                        "backing_file",
                        LoopDeviceBackingFile::new_node(device_weak),
                        mode!(IFREG, 0o644),
                    );
                });
            })?;
        }
        state.size_limit = backing_size;
        state.backing_generation = state.backing_generation.wrapping_add(1);
        let prev = self.backing_file.write(&*state).swap(Some(backing_file));
        debug_assert!(prev.is_none());
        Ok(())
    }

    /// Refreshes `size_limit` from the bound backing file without holding `LoopDeviceStateLock`
    /// across `FsNode::stat` (which may acquire locks ordered before `UninterruptibleLock`, such
    /// as remote filesystem pending atime updates).
    fn update_size_limit(&self, current_task: &CurrentTask) -> Result<(), Errno> {
        let (mut backing_file, mut generation) = {
            let state = self.state.lock();
            let backing_file = self.backing_file().ok_or_else(|| errno!(ENXIO))?;
            (backing_file, state.backing_generation)
        };
        // This loop only retries when another completed loop operation (`LOOP_SET_FD`,
        // `LOOP_CLR_FD`, `LOOP_CHANGE_FD`, `LOOP_SET_CAPACITY`, `LOOP_SET_STATUS64` /
        // `LOOP_CONFIGURE`) updated `backing_generation` while `stat()` ran unlocked.
        loop {
            let stat_res = backing_file.node().stat(current_task);
            let retry = {
                let mut state = self.state.lock();
                if !self.is_bound() {
                    return error!(ENXIO);
                }
                if state.backing_generation == generation {
                    let backing_size = stat_res?.st_size as u64;
                    state.size_limit = backing_size;
                    state.backing_generation = state.backing_generation.wrapping_add(1);
                    return Ok(());
                }
                let next_backing = self.backing_file().ok_or_else(|| errno!(ENXIO))?;
                (next_backing, state.backing_generation)
            };
            // Drop the previous `backing_file` (and `stat_res`) only after releasing `self.state`.
            std::mem::drop(stat_res);
            (backing_file, generation) = retry;
        }
    }

    fn clear(&self, state: &mut LockDepGuard<'_, LoopDeviceState>) -> Option<FileHandle> {
        if let Some(sysfs_dir) = state.k_device.as_ref().and_then(Device::dir) {
            sysfs_dir.remove(b"loop".into());
        }
        let prev = self.backing_file.write(&*state).swap(None);
        **state = LoopDeviceState {
            k_device: state.k_device.take(),
            backing_generation: state.backing_generation.wrapping_add(1),
            ..Default::default()
        };
        prev
    }

    /// Resolves `backing_file`'s size before acquiring loop locks, validates loop nesting/cycle
    /// constraints, binds `backing_file` under `self.state`, and runs `on_bound` before releasing
    /// the locks.
    fn bind_backing_file(
        self: &Arc<Self>,
        current_task: &CurrentTask,
        backing_file: FileHandle,
        on_bound: impl FnOnce(&mut LoopDeviceState),
    ) -> Result<(), Errno> {
        if self.is_bound() {
            return error!(EBUSY);
        }
        let backing_size = backing_file.node().stat(current_task)?.st_size as u64;
        let registry = current_task.kernel().expando.get::<LoopDeviceRegistry>();
        let _devices = self.lock_and_validate_backing_file(&registry, &backing_file)?;
        let mut state = self.state.lock();
        self.set_backing_file(&mut state, current_task, backing_file, backing_size)?;
        on_bound(&mut state);
        Ok(())
    }

    /// Returns the maximum number of loop devices in `devices` stacked directly or transitively
    /// above `self`.
    fn max_depth_above(self: &Arc<Self>, devices: &BTreeMap<u32, Arc<LoopDevice>>) -> usize {
        let mut max_hops = 0;
        for device in devices.values() {
            if Arc::ptr_eq(device, self) {
                continue;
            }
            let mut hops = 0;
            let mut next = device.backing_file();
            while let Some(file) = next {
                let Some(loop_file) = file.downcast_file::<LoopDeviceFile>() else {
                    break;
                };
                hops += 1;
                if Arc::ptr_eq(&loop_file.device, self) {
                    max_hops = max_hops.max(hops);
                    break;
                }
                if hops >= MAX_LOOP_BACKING_DEPTH {
                    break;
                }
                next = loop_file.device.backing_file();
            }
        }
        max_hops
    }

    /// If `backing_file` is a loop device, locks `registry.devices` and validates that binding
    /// `self` to `backing_file` does not reference an unbound device, form a cycle, or exceed
    /// [`MAX_LOOP_BACKING_DEPTH`] nested loop devices (including any loop devices in
    /// `registry.devices` already stacked above `self`). Returns `Ok(None)` without locking for
    /// non-loop backing files.
    ///
    /// Backing links along the chain are read lock-free via RCU (`backing_file()`).
    fn lock_and_validate_backing_file<'a>(
        self: &Arc<Self>,
        registry: &'a LoopDeviceRegistry,
        backing_file: &FileHandle,
    ) -> Result<Option<LockDepGuard<'a, BTreeMap<u32, Arc<LoopDevice>>>>, Errno> {
        let Some(first_loop) = backing_file.downcast_file::<LoopDeviceFile>() else {
            return Ok(None);
        };
        let devices = registry.devices.lock();
        let mut depth = 1;
        let mut current_device = first_loop.device.clone();
        loop {
            if Arc::ptr_eq(&current_device, self) {
                return error!(EBADF);
            }
            depth += 1;
            if depth > MAX_LOOP_BACKING_DEPTH {
                return error!(ELOOP);
            }
            let next_backing = current_device.backing_file().ok_or_else(|| errno!(EINVAL))?;
            let Some(next_loop) = next_backing.downcast_file::<LoopDeviceFile>() else {
                break;
            };
            current_device = next_loop.device.clone();
        }
        if depth + self.max_depth_above(&devices) > MAX_LOOP_BACKING_DEPTH {
            return error!(ELOOP);
        }
        Ok(Some(devices))
    }
}

fn check_block_size(block_size: u32) -> Result<(), Errno> {
    let page_size = *PAGE_SIZE as u32;
    let mut allowed_size = MIN_BLOCK_SIZE;
    while allowed_size <= page_size {
        if block_size == allowed_size {
            return Ok(());
        }
        allowed_size *= 2;
    }
    error!(EINVAL)
}

impl BlockDeviceInfo for LoopDevice {
    fn size(&self) -> Result<usize, Errno> {
        Ok(self.state.lock().size_limit as usize)
    }
}

#[derive(Debug)]
struct CroppedInputBuffer<'a> {
    base: &'a mut dyn InputBuffer,
    size: usize,
    drained: bool,
}

impl<'a> CroppedInputBuffer<'a> {
    fn new(base: &'a mut dyn InputBuffer, size: usize) -> Self {
        debug_assert!(size <= base.bytes_read() + base.available());
        CroppedInputBuffer { base, size, drained: false }
    }
}

impl<'a> Buffer for CroppedInputBuffer<'a> {
    fn segments_count(&self) -> Result<usize, Errno> {
        if self.drained { Ok(0) } else { self.base.segments_count() }
    }

    fn peek_each_segment(
        &mut self,
        callback: &mut PeekBufferSegmentsCallback<'_>,
    ) -> Result<(), Errno> {
        if self.drained {
            return Ok(());
        }
        let mut pos = self.base.bytes_read();
        self.base.peek_each_segment(&mut |buffer: &UserBuffer| {
            if pos >= self.size {
                return;
            } else if pos + buffer.length > self.size {
                let cropped_size = self.size - pos;
                pos += buffer.length;
                callback(&UserBuffer { address: buffer.address, length: cropped_size });
            } else {
                pos += buffer.length;
                callback(buffer);
            }
        })
    }
}

impl<'a> InputBuffer for CroppedInputBuffer<'a> {
    fn peek_each(&mut self, callback: &mut InputBufferCallback<'_>) -> Result<usize, Errno> {
        if self.drained {
            return Ok(0);
        }
        let mut pos = self.base.bytes_read();
        self.base.peek_each(&mut |buf: &[u8]| {
            if pos >= self.size {
                return Ok(0);
            }
            let size = std::cmp::min(buf.len(), self.size - pos);
            pos += size;
            callback(&buf[..size])
        })
    }
    fn advance(&mut self, length: usize) -> Result<(), Errno> {
        if length > self.available() {
            return error!(EINVAL);
        }
        self.base.advance(length)
    }
    fn available(&self) -> usize {
        if self.drained || self.size < self.bytes_read() {
            0
        } else {
            self.size - self.bytes_read()
        }
    }
    fn bytes_read(&self) -> usize {
        self.base.bytes_read()
    }
    fn drain(&mut self) -> usize {
        let size = self.available();
        self.drained = true;
        size
    }
}

/// Per-thread stack of active [`LoopDevice`] addresses providing cycle and depth protection for
/// delegated [`LoopDeviceFile`] operations even across non-loop wrapper layers.
struct LoopDelegationStack {
    active: [usize; MAX_LOOP_BACKING_DEPTH],
    len: usize,
}

impl LoopDelegationStack {
    const fn new() -> Self {
        Self { active: [0; MAX_LOOP_BACKING_DEPTH], len: 0 }
    }
}

thread_local! {
    static LOOP_DELEGATION_STACK: RefCell<LoopDelegationStack> =
        const { RefCell::new(LoopDelegationStack::new()) };
}

struct LoopDelegationGuard(PhantomData<*const ()>);

impl LoopDelegationGuard {
    fn enter(device: &Arc<LoopDevice>) -> Option<Self> {
        let addr = Arc::as_ptr(device) as usize;
        LOOP_DELEGATION_STACK.with(|stack| {
            let mut stack = stack.borrow_mut();
            if stack.len >= MAX_LOOP_BACKING_DEPTH || stack.active[..stack.len].contains(&addr) {
                return None;
            }
            let idx = stack.len;
            stack.active[idx] = addr;
            stack.len = idx + 1;
            Some(Self(PhantomData))
        })
    }
}

impl Drop for LoopDelegationGuard {
    fn drop(&mut self) {
        let _ = LOOP_DELEGATION_STACK.try_with(|stack| {
            let mut stack = stack.borrow_mut();
            debug_assert!(stack.len > 0);
            stack.len -= 1;
        });
    }
}

struct LoopDeviceFile {
    device: Arc<LoopDevice>,
}

impl LoopDeviceFile {
    fn check_backing_capability(&self, check: impl FnOnce(&FileObject) -> bool) -> bool {
        let Some(backing_file) = self.device.backing_file() else {
            return false;
        };
        let Some(_guard) = LoopDelegationGuard::enter(&self.device) else {
            return false;
        };
        check(&backing_file)
    }
}

impl FileOps for LoopDeviceFile {
    fileops_impl_seekable!();

    fn read(
        &self,
        _file: &FileObject,
        current_task: &CurrentTask,
        offset: usize,
        data: &mut dyn OutputBuffer,
    ) -> Result<usize, Errno> {
        let Some((backing_file, backing_offset)) = ({
            let state = self.device.state.lock();
            self.device.backing_file().map(|f| (f, state.offset_for_backing_file(offset)))
        }) else {
            return Ok(0);
        };
        let _guard = LoopDelegationGuard::enter(&self.device).ok_or_else(|| errno!(ELOOP))?;
        backing_file.read_at(current_task, backing_offset, data)
    }

    fn write(
        &self,
        _file: &FileObject,
        current_task: &CurrentTask,
        offset: usize,
        data: &mut dyn InputBuffer,
    ) -> Result<usize, Errno> {
        let (backing_file, limit, backing_offset) = {
            let state = self.device.state.lock();
            let backing_file = self.device.backing_file().ok_or_else(|| errno!(ENOSPC))?;
            (backing_file, state.size_limit as usize, state.offset_for_backing_file(offset))
        };
        let _guard = LoopDelegationGuard::enter(&self.device).ok_or_else(|| errno!(ELOOP))?;
        if offset >= limit {
            // Can't write past the size limit.
            return Ok(0);
        }
        let mut cropped_buf;
        let data = if offset + data.available() > limit {
            // If the write would exceed the size limit, then crop the input buffer to write
            // to the limit without exceeding it.
            let bytes_to_write = limit - offset;
            let cropped_size = data.bytes_read() + bytes_to_write;
            cropped_buf = CroppedInputBuffer::new(data, cropped_size);
            &mut cropped_buf
        } else {
            data
        };
        // Safe because `LoopDevice::lock_and_validate_backing_file` and `LoopDelegationGuard`
        // ensure the loop backing chain is acyclic and bounded in depth.
        let _token = allow_subclass();
        let r = backing_file.write_at(current_task, backing_offset, data);
        r
    }

    fn can_map_executable(&self) -> bool {
        self.check_backing_capability(FileObject::can_map_executable)
    }

    fn supports_shared_mmap_write_upgrade(&self) -> bool {
        self.check_backing_capability(FileObject::supports_shared_mmap_write_upgrade)
    }

    fn get_memory(
        &self,
        file: &FileObject,
        current_task: &CurrentTask,
        requested_length: Option<usize>,
        prot: ProtectionFlags,
    ) -> Result<Arc<MemoryObject>, Errno> {
        let (backing_file, configured_offset, configured_size_limit) = {
            let state = self.device.state.lock();
            let backing_file = self.device.backing_file().ok_or_else(|| errno!(EBADF))?;
            let configured_size_limit = match state.size_limit {
                // If the size limit is 0, use all available bytes from the backing file.
                0 => None,
                n => Some(n),
            };
            (backing_file, state.offset, configured_size_limit)
        };
        let _guard = LoopDelegationGuard::enter(&self.device).ok_or_else(|| errno!(ELOOP))?;

        // Both `VmoChildOptions::SNAPSHOT_AT_LEAST_ON_WRITE` and `VmoChildOptions::SLICE` require
        // `zx::Rights::READ` on the parent handle in `zx_vmo_create_child`, so always request
        // `READ` from the backing file and strip it below when omitted by `prot` and
        // `!file.can_read()` (matching `FileObject::get_memory()`).
        let backing_memory = backing_file.get_memory(
            current_task,
            requested_length.map(|l| l.saturating_add(configured_offset as usize)),
            prot | ProtectionFlags::READ,
        )?;
        let backing_memory_size = backing_memory.get_size();

        let clone_len = backing_memory_size
            .min(configured_size_limit.unwrap_or(u64::MAX))
            .min(requested_length.unwrap_or(usize::MAX) as u64);

        let backing_content_size = backing_memory.get_content_size();

        let mut mem = if backing_content_size < clone_len {
            // If we need to set a content size then the backing memory must not be writable since
            // we are going to create a snapshot clone, which will prevent any writes from becoming
            // visible in the backing memory.
            if backing_file.can_write() {
                track_stub!(
                    TODO("https://fxbug.dev/408048145"),
                    "Loop device mutable loop backing files with smaller content"
                );
                return error!(EINVAL);
            }
            let mut memory_clone = backing_memory
                .create_child(
                    VmoChildOptions::SNAPSHOT_AT_LEAST_ON_WRITE,
                    configured_offset,
                    clone_len,
                )
                .map_err(|e| errno!(EINVAL, e))?;
            let new_content_size = backing_content_size.saturating_sub(configured_offset);
            memory_clone.set_content_size(new_content_size).map_err(|e| errno!(EINVAL, e))?;
            // `SNAPSHOT_AT_LEAST_ON_WRITE` grants `zx::Rights::WRITE` (needed for
            // `set_content_size()`) and omits `zx::Rights::EXECUTE`; restore `EXECUTE` when
            // requested (verified by `backing_file.get_memory()`). Unrequested rights are stripped
            // below.
            if prot.contains(ProtectionFlags::EXEC) {
                memory_clone = memory_clone
                    .replace_as_executable(&VMEX_RESOURCE)
                    .map_err(MemoryManager::get_errno_for_map_err)?;
            }
            memory_clone
        } else {
            backing_memory
                .create_child(VmoChildOptions::SLICE, configured_offset, clone_len)
                .map_err(|e| errno!(EINVAL, e))?
        };
        let mut rights_to_remove = zx::Rights::empty();
        if !prot.contains(ProtectionFlags::READ) && !file.can_read() {
            rights_to_remove |= zx::Rights::READ;
        }
        if !prot.contains(ProtectionFlags::WRITE) {
            rights_to_remove |= zx::Rights::WRITE | zx::Rights::RESIZE;
        }
        if !prot.contains(ProtectionFlags::EXEC) {
            rights_to_remove |= zx::Rights::EXECUTE;
        }
        if !rights_to_remove.is_empty() {
            let rights = mem.get_rights();
            if rights.intersects(rights_to_remove) {
                mem = mem
                    .duplicate_handle(rights - rights_to_remove)
                    .map_err(MemoryManager::get_errno_for_map_err)?;
            }
        }
        Ok(Arc::new(mem))
    }

    fn get_file_token(
        &self,
        _file: &FileObject,
        current_task: &CurrentTask,
    ) -> Result<FileToken, Errno> {
        let (backing_file, configured_offset) = {
            let state = self.device.state.lock();
            let backing_file = self.device.backing_file().ok_or_else(|| errno!(EBADF))?;
            (backing_file, state.offset)
        };
        let _guard = LoopDelegationGuard::enter(&self.device).ok_or_else(|| errno!(ELOOP))?;
        backing_file.get_file_token(current_task)?.add_offset(configured_offset)
    }

    fn sync(&self, _file: &FileObject, current_task: &CurrentTask) -> Result<(), Errno> {
        if let Some(f) = self.device.backing_file() {
            let _guard = LoopDelegationGuard::enter(&self.device).ok_or_else(|| errno!(ELOOP))?;
            f.sync(current_task)
        } else {
            Ok(())
        }
    }

    fn ioctl(
        &self,
        file: &FileObject,
        current_task: &CurrentTask,
        request: u32,
        arg: SyscallArg,
    ) -> Result<SyscallResult, Errno> {
        match request {
            BLKGETSIZE => {
                let user_size = UserRef::<u64>::from(arg);
                let state = self.device.state.lock();
                self.device.check_bound(&state)?;
                let size = state.size_limit / (state.block_size as u64);
                std::mem::drop(state);
                current_task.write_object(user_size, &size)?;
                Ok(SUCCESS)
            }
            BLKGETSIZE64 => {
                let user_size = UserRef::<u64>::from(arg);
                let state = self.device.state.lock();
                self.device.check_bound(&state)?;
                let size = state.size_limit;
                std::mem::drop(state);
                current_task.write_object(user_size, &size)?;
                Ok(SUCCESS)
            }
            BLKFLSBUF => {
                track_stub!(TODO("https://fxbug.dev/322873756"), "Loop device BLKFLSBUF");
                Ok(SUCCESS)
            }
            BLKRASET => {
                track_stub!(TODO("https://fxbug.dev/408500542"), "Loop device BLKRASET");
                Ok(SUCCESS)
            }
            LOOP_SET_FD => {
                let fd = arg.into();
                let backing_file = current_task.files().get(fd)?;
                self.device.bind_backing_file(current_task, backing_file, |_| {})?;
                Ok(SUCCESS)
            }
            LOOP_CLR_FD => {
                let mut state = self.device.state.lock();
                self.device.check_bound(&state)?;
                let prev = self.device.clear(&mut state);
                std::mem::drop(state);
                std::mem::drop(prev);
                Ok(SUCCESS)
            }
            LOOP_SET_STATUS => {
                let modifiable_flags = LoopDeviceFlags::AUTOCLEAR | LoopDeviceFlags::PARTSCAN;

                let user_info = UserRef::<uapi::loop_info>::from(arg);
                let info = current_task.read_object(user_info)?;
                let flags = LoopDeviceFlags::from_bits_truncate(info.lo_flags as u32);
                let encrypt_key_size = info.lo_encrypt_key_size.clamp(0, LO_KEY_SIZE as i32);
                let mut state = self.device.state.lock();
                self.device.check_bound(&state)?;
                state.flags = (state.flags & !modifiable_flags) | (flags & modifiable_flags);
                state.encrypt_type = info.lo_encrypt_type as u32;
                state.encrypt_key = info.lo_encrypt_key[0..(encrypt_key_size as usize)].to_owned();
                state.init = info.lo_init;
                state.offset = info.lo_offset as u64;
                std::mem::drop(state);
                Ok(SUCCESS)
            }
            LOOP_GET_STATUS => {
                let user_info = UserRef::<uapi::loop_info>::from(arg);
                let node = file.node();
                let rdev = node.info().rdev;
                let state = self.device.state.lock();
                self.device.check_bound(&state)?;
                let info = loop_info {
                    lo_number: self.device.number as i32,
                    lo_device: node.dev().bits() as __kernel_old_dev_t,
                    lo_inode: node.ino,
                    lo_rdevice: rdev.bits() as __kernel_old_dev_t,
                    lo_offset: state.offset as i32,
                    lo_encrypt_type: state.encrypt_type as i32,
                    lo_flags: state.flags.bits() as i32,
                    lo_init: state.init,
                    ..Default::default()
                };
                std::mem::drop(state);
                current_task.write_object(user_info, &info)?;
                Ok(SUCCESS)
            }
            LOOP_CHANGE_FD => {
                let fd = arg.into();
                let backing_file = current_task.files().get(fd)?;
                let registry = current_task.kernel().expando.get::<LoopDeviceRegistry>();
                let devices =
                    self.device.lock_and_validate_backing_file(&registry, &backing_file)?;
                let mut state = self.device.state.lock();
                if self.device.is_bound() {
                    // https://man7.org/linux/man-pages/man4/loop.4.html says:
                    //
                    //   This operation is possible only if the loop device is read-only and the
                    //   new backing store is the same size and type as the old backing store.
                    if !state.flags.contains(LoopDeviceFlags::READ_ONLY) {
                        return error!(EINVAL);
                    }
                    track_stub!(
                        TODO("https://fxbug.dev/322874313"),
                        "check backing store size before change loop fd"
                    );
                    state.backing_generation = state.backing_generation.wrapping_add(1);
                    let prev = self.device.backing_file.write(&state).swap(Some(backing_file));
                    std::mem::drop(state);
                    std::mem::drop(devices);
                    std::mem::drop(prev);
                    Ok(SUCCESS)
                } else {
                    error!(EINVAL)
                }
            }
            LOOP_SET_CAPACITY => {
                self.device.update_size_limit(current_task)?;
                Ok(SUCCESS)
            }
            LOOP_SET_DIRECT_IO => {
                track_stub!(TODO("https://fxbug.dev/322873418"), "Loop device LOOP_SET_DIRECT_IO");
                error!(ENOTTY)
            }
            LOOP_SET_BLOCK_SIZE => {
                let block_size = arg.into();
                check_block_size(block_size)?;
                let mut state = self.device.state.lock();
                self.device.check_bound(&state)?;
                state.block_size = block_size;
                Ok(SUCCESS)
            }
            LOOP_CONFIGURE => {
                let user_config = UserRef::<uapi::loop_config>::from(arg);
                let config = current_task.read_object(user_config)?;
                let fd = FdNumber::from_raw(config.fd as i32);
                check_block_size(config.block_size)?;
                let update_config = |state: &mut LoopDeviceState| {
                    state.block_size = config.block_size;
                    state.set_info(&config.info);
                };
                if let Ok(backing_file) = current_task.files().get(fd) {
                    self.device.bind_backing_file(current_task, backing_file, update_config)?;
                } else {
                    let mut state = self.device.state.lock();
                    update_config(&mut state);
                }
                Ok(SUCCESS)
            }
            LOOP_SET_STATUS64 => {
                let user_info = UserRef::<uapi::loop_info64>::from(arg);
                let info = current_task.read_object(user_info)?;
                let mut state = self.device.state.lock();
                self.device.check_bound(&state)?;
                state.set_info(&info);
                std::mem::drop(state);
                Ok(SUCCESS)
            }
            LOOP_GET_STATUS64 => {
                let user_info = UserRef::<uapi::loop_info64>::from(arg);
                let node = file.node();
                let rdev = node.info().rdev;
                let state = self.device.state.lock();
                self.device.check_bound(&state)?;
                let info = loop_info64 {
                    lo_device: node.dev().bits(),
                    lo_inode: node.ino,
                    lo_rdevice: rdev.bits(),
                    lo_offset: state.offset as u64,
                    lo_sizelimit: state.size_limit,
                    lo_number: self.device.number,
                    lo_encrypt_type: state.encrypt_type,
                    lo_flags: state.flags.bits(),
                    lo_init: state.init,
                    ..Default::default()
                };
                std::mem::drop(state);
                current_task.write_object(user_info, &info)?;
                Ok(SUCCESS)
            }
            _ => error!(ENOTTY),
        }
    }
}

pub fn loop_device_init(kernel: &Kernel) -> Result<(), Errno> {
    // Device registry.
    kernel
        .device_registry
        .register_major("loop".into(), DeviceMode::Block, LOOP_MAJOR, get_or_create_loop_device)
        .expect("loop device register failed.");

    // Ensure initial loop devices.
    kernel.expando.get::<LoopDeviceRegistry>().ensure_initial_devices(kernel)
}

#[derive(Debug, Default)]
pub struct LoopDeviceRegistry {
    devices: LockDepMutex<BTreeMap<u32, Arc<LoopDevice>>, LoopDevicesLock>,
}

impl LoopDeviceRegistry {
    /// Ensure initial loop devices.
    fn ensure_initial_devices(&self, kernel: &Kernel) -> Result<(), Errno> {
        for minor in 0..8 {
            self.get_or_create(kernel, minor)?;
        }
        Ok(())
    }

    #[cfg(test)]
    fn get(&self, minor: u32) -> Result<Arc<LoopDevice>, Errno> {
        self.devices.lock().get(&minor).ok_or_else(|| errno!(ENODEV)).cloned()
    }

    fn get_or_create<'a>(&self, kernel: &Kernel, minor: u32) -> Result<Arc<LoopDevice>, Errno> {
        self.devices
            .lock()
            .entry(minor)
            .or_insert_with_fallible(|| LoopDevice::new(kernel, minor))
            .cloned()
    }

    fn find(&self, current_task: &CurrentTask) -> Result<u32, Errno> {
        let mut devices = self.devices.lock();
        for minor in 0..u32::MAX {
            match devices.entry(minor) {
                Entry::Vacant(e) => {
                    e.insert(LoopDevice::new(current_task.kernel(), minor)?);
                    return Ok(minor);
                }
                Entry::Occupied(e) => {
                    if !e.get().is_bound() {
                        return Ok(minor);
                    }
                }
            }
        }
        error!(ENODEV)
    }

    fn add(&self, current_task: &CurrentTask, minor: u32) -> Result<(), Errno> {
        match self.devices.lock().entry(minor) {
            Entry::Vacant(e) => {
                e.insert(LoopDevice::new(current_task.kernel(), minor)?);
                Ok(())
            }
            Entry::Occupied(_) => {
                error!(EEXIST)
            }
        }
    }

    fn remove(&self, current_task: &CurrentTask, minor: u32) -> Result<(), Errno> {
        match self.devices.lock().entry(minor) {
            Entry::Vacant(_) => error!(ENODEV),
            Entry::Occupied(e) => {
                let dev = {
                    let mut state = e.get().state.lock();
                    // Reject removal while the device is bound or still referenced by open handles
                    // (matching loop(4) and ensuring live devices stay visible in `self.devices`
                    // for `MAX_LOOP_BACKING_DEPTH` checks).
                    if e.get().is_bound() || Arc::strong_count(e.get()) > 1 {
                        return error!(EBUSY);
                    }
                    state.k_device.take().ok_or_else(|| errno!(EINVAL))?
                };
                e.remove();
                let kernel = current_task.kernel();
                let registry = &kernel.device_registry;
                registry.remove_device(current_task, dev);
                Ok(())
            }
        }
    }
}

pub fn create_loop_control_device(
    current_task: &CurrentTask,
    _id: DeviceId,
    _node: &NamespaceNode,
    _flags: OpenFlags,
) -> Result<Box<dyn FileOps>, Errno> {
    Ok(Box::new(LoopControlDevice::new(current_task.kernel().expando.get::<LoopDeviceRegistry>())))
}

struct LoopControlDevice {
    registry: Arc<LoopDeviceRegistry>,
}

impl LoopControlDevice {
    pub fn new(registry: Arc<LoopDeviceRegistry>) -> Self {
        Self { registry }
    }
}

impl FileOps for LoopControlDevice {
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
        match request {
            LOOP_CTL_GET_FREE => Ok(self.registry.find(current_task)?.into()),
            LOOP_CTL_ADD => {
                let minor = arg.into();
                let registry = Arc::clone(&self.registry);
                // Delegate to the system task to have the permission to create the loop device.
                let closure = move |task: &CurrentTask| registry.add(task, minor);
                let (result, req) = SpawnRequestBuilder::new()
                    .with_debug_name("loop-control-add")
                    .with_sync_closure(closure)
                    .build_with_sync_result();
                current_task.kernel().kthreads.spawner().spawn_from_request(req);

                result()??;

                Ok(minor.into())
            }
            LOOP_CTL_REMOVE => {
                let minor = arg.into();
                self.registry.remove(current_task, minor)?;
                Ok(minor.into())
            }
            _ => error!(ENOTTY),
        }
    }
}

fn get_or_create_loop_device(
    current_task: &CurrentTask,
    id: DeviceId,
    _node: &NamespaceNode,
    _flags: OpenFlags,
) -> Result<Box<dyn FileOps>, Errno> {
    Ok(current_task
        .kernel()
        .expando
        .get::<LoopDeviceRegistry>()
        .get_or_create(current_task.kernel(), id.minor())?
        .create_file_ops())
}

#[cfg(test)]
mod tests {
    use super::*;
    use fidl::endpoints::Proxy;
    use fidl_fuchsia_io as fio;
    use starnix_core::fs::fuchsia::new_remote_file;
    use starnix_core::fs::tmpfs::TmpFs;
    use starnix_core::mm::ProcSmapsFile;
    use starnix_core::mm::syscalls::do_mmap;
    use starnix_core::task::TaskContainer;
    use starnix_core::testing::*;
    use starnix_core::vfs::buffers::*;
    use starnix_core::vfs::pseudo::dynamic_file::{DynamicFile, DynamicFileBuf, DynamicFileSource};
    use starnix_core::vfs::{
        Anon, DirEntry, FdFlags, FdNumber, FsNodeInfo, FsNodeOps, MemoryRegularFile, Mount,
        Namespace, new_memfd,
    };
    use starnix_sync::{
        LockLevel, SimpleDirectoryEntriesLock, UninterruptibleLock, Unlocked, assert_lock_level,
    };
    use starnix_uapi::mount_flags::MountpointFlags;
    use starnix_uapi::personality::PersonalityFlags;
    use starnix_uapi::seal_flags::SealFlags;
    use starnix_uapi::user_address::UserAddress;
    use starnix_uapi::{MAP_PRIVATE, MAP_SHARED, PROT_EXEC, PROT_NONE, PROT_READ, PROT_WRITE};
    use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
    use std::sync::{Barrier, OnceLock};

    #[derive(Clone)]
    struct PassthroughTestFile(Vec<u8>);

    impl PassthroughTestFile {
        pub fn new_node(bytes: &[u8]) -> impl FsNodeOps {
            DynamicFile::new_node(Self(bytes.to_owned()))
        }
    }

    impl DynamicFileSource for PassthroughTestFile {
        fn generate(
            &self,
            _current_task: &CurrentTask,
            sink: &mut DynamicFileBuf,
        ) -> Result<(), Errno> {
            sink.write(&self.0);
            Ok(())
        }
    }

    fn bind_loop_device_with_flags(
        current_task: &CurrentTask,
        backing_file: FileHandle,
        open_flags: OpenFlags,
        lo_flags: u32,
    ) -> FileHandle {
        let backing_fd = current_task.add_file(backing_file, FdFlags::empty()).unwrap();
        let loop_file = anon_test_file(
            current_task,
            Box::new(LoopDeviceFile { device: Arc::new(LoopDevice::default()) }),
            open_flags,
        );
        let config_addr = map_object_anywhere(
            current_task,
            &uapi::loop_config {
                block_size: MIN_BLOCK_SIZE,
                fd: backing_fd.raw() as u32,
                info: uapi::loop_info64 { lo_flags, ..Default::default() },
                ..Default::default()
            },
        );
        loop_file.ioctl(current_task, LOOP_CONFIGURE, config_addr.into()).unwrap();
        loop_file
    }

    fn bind_simple_loop_device(
        current_task: &CurrentTask,
        backing_file: FileHandle,
        open_flags: OpenFlags,
    ) -> FileHandle {
        bind_loop_device_with_flags(current_task, backing_file, open_flags, 0)
    }

    fn mmap_page(
        current_task: &CurrentTask,
        fd: FdNumber,
        prot: u32,
        flags: u32,
    ) -> Result<UserAddress, Errno> {
        do_mmap(current_task, UserAddress::default(), *PAGE_SIZE as usize, prot, flags, fd, 0)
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

    struct SubPageBackingOps(Arc<MemoryObject>);
    impl FileOps for SubPageBackingOps {
        fileops_impl_dataless!();
        fileops_impl_seekable!();
        fileops_impl_noop_sync!();

        fn get_memory(
            &self,
            _file: &FileObject,
            _current_task: &CurrentTask,
            _length: Option<usize>,
            _prot: ProtectionFlags,
        ) -> Result<Arc<MemoryObject>, Errno> {
            Ok(Arc::clone(&self.0))
        }
    }

    #[::fuchsia::test]
    async fn basic_read() {
        spawn_kernel_and_run(async |current_task| {
            let fs = create_testfs(&current_task.kernel());
            let expected_contents = b"hello, world!";

            let ops = PassthroughTestFile::new_node(expected_contents);
            let backing_node = create_fs_node_for_testing(&fs, ops);
            let file_ops = backing_node.create_file_ops(current_task, OpenFlags::RDONLY).unwrap();
            let backing_file = anon_test_file(current_task, file_ops, OpenFlags::RDONLY);
            let loop_file = bind_simple_loop_device(current_task, backing_file, OpenFlags::RDONLY);

            let mut buf = VecOutputBuffer::new(expected_contents.len());
            loop_file.read(current_task, &mut buf).unwrap();

            assert_eq!(buf.data(), expected_contents);
        })
        .await;
    }

    #[::fuchsia::test]
    async fn offset_works() {
        spawn_kernel_and_run(async |current_task| {
            let fs = create_testfs(&current_task.kernel());
            let ops = PassthroughTestFile::new_node(b"hello, world!");
            let backing_node = create_fs_node_for_testing(&fs, ops);
            let file_ops = backing_node.create_file_ops(current_task, OpenFlags::RDONLY).unwrap();
            let backing_file = anon_test_file(current_task, file_ops, OpenFlags::RDONLY);
            let loop_file = bind_simple_loop_device(current_task, backing_file, OpenFlags::RDONLY);

            let info_addr = map_object_anywhere(
                current_task,
                &uapi::loop_info64 { lo_offset: 3, ..Default::default() },
            );
            loop_file.ioctl(current_task, LOOP_SET_STATUS64, info_addr.into()).unwrap();

            let mut buf = VecOutputBuffer::new(25);
            loop_file.read(current_task, &mut buf).unwrap();

            assert_eq!(buf.data(), b"lo, world!");
        })
        .await;
    }

    #[::fuchsia::test]
    async fn basic_get_memory() {
        let test_data_path = "/pkg/data/testfile.txt";
        let expected_contents = std::fs::read(test_data_path).unwrap();

        let txt_channel: zx::Channel =
            fuchsia_fs::file::open_in_namespace(test_data_path, fio::PERM_READABLE)
                .unwrap()
                .into_channel()
                .unwrap()
                .into();

        spawn_kernel_and_run(async move |current_task| {
            let backing_file =
                new_remote_file(current_task, txt_channel.into(), OpenFlags::RDONLY).unwrap();
            let loop_file = bind_simple_loop_device(current_task, backing_file, OpenFlags::RDONLY);

            let memory = loop_file.get_memory(current_task, None, ProtectionFlags::READ).unwrap();
            assert!(!memory.get_rights().intersects(zx::Rights::WRITE | zx::Rights::RESIZE));
            let size = memory.get_content_size();
            let memory_contents = memory.read_to_vec(0, size).unwrap();
            assert_eq!(memory_contents, expected_contents);
        })
        .await;
    }

    #[::fuchsia::test]
    async fn rdwr_loop_over_rdonly_backing_clears_write_mapping_and_rejects_mprotect_write() {
        let test_data_path = "/pkg/data/testfile.txt";
        let txt_channel: zx::Channel =
            fuchsia_fs::file::open_in_namespace(test_data_path, fio::PERM_READABLE)
                .unwrap()
                .into_channel()
                .unwrap()
                .into();

        spawn_kernel_and_run(async move |current_task| {
            let backing_file =
                new_remote_file(current_task, txt_channel.into(), OpenFlags::RDONLY).unwrap();
            let loop_file = bind_simple_loop_device(current_task, backing_file, OpenFlags::RDWR);
            assert!(!loop_file.supports_shared_mmap_write_upgrade());

            // Confirm the `backing_content_size < clone_len` snapshot-clone path ran and stripped
            // `WRITE | RESIZE`.
            let memory = loop_file.get_memory(current_task, None, ProtectionFlags::READ).unwrap();
            assert!(memory.get_content_size() < memory.get_size());
            assert!(!memory.get_rights().intersects(zx::Rights::WRITE | zx::Rights::RESIZE));

            loop_file.node().write_guard_state.lock().enable_sealing(SealFlags::empty());
            let loop_fd = current_task.add_file(loop_file.clone(), FdFlags::empty()).unwrap();
            assert_eq!(
                mmap_page(current_task, loop_fd, PROT_READ | PROT_WRITE, MAP_SHARED),
                error!(EACCES)
            );

            let addr = mmap_page(current_task, loop_fd, PROT_READ, MAP_SHARED).unwrap();
            assert_eq!(
                protect_page(current_task, addr, ProtectionFlags::READ | ProtectionFlags::WRITE),
                error!(EACCES)
            );
            assert_eq!(
                loop_file.node().write_guard_state.lock().try_add_seal(SealFlags::WRITE),
                Ok(())
            );
            unmap_page(current_task, addr);

            // Verify `LoopDeviceFile::supports_shared_mmap_write_upgrade()` checks the backing
            // `FileObject` (honoring `O_RDONLY` and `O_WRONLY`) rather than only `FileOps`.
            struct UpgradableBackingOps;
            impl FileOps for UpgradableBackingOps {
                fileops_impl_dataless!();
                fileops_impl_seekable!();
                fileops_impl_noop_sync!();

                fn supports_shared_mmap_write_upgrade(&self) -> bool {
                    true
                }
            }
            let upgradable_ro_backing =
                anon_test_file(current_task, Box::new(UpgradableBackingOps), OpenFlags::RDONLY);
            assert!(upgradable_ro_backing.ops().supports_shared_mmap_write_upgrade());
            assert!(!upgradable_ro_backing.supports_shared_mmap_write_upgrade());
            let loop_over_upgradable_ro =
                bind_simple_loop_device(current_task, upgradable_ro_backing, OpenFlags::RDWR);
            assert!(!loop_over_upgradable_ro.supports_shared_mmap_write_upgrade());

            let upgradable_wo_backing =
                anon_test_file(current_task, Box::new(UpgradableBackingOps), OpenFlags::WRONLY);
            assert!(upgradable_wo_backing.ops().supports_shared_mmap_write_upgrade());
            assert!(!upgradable_wo_backing.supports_shared_mmap_write_upgrade());
            let loop_over_upgradable_wo =
                bind_simple_loop_device(current_task, upgradable_wo_backing, OpenFlags::RDWR);
            assert!(!loop_over_upgradable_wo.supports_shared_mmap_write_upgrade());

            let upgradable_rw_backing =
                anon_test_file(current_task, Box::new(UpgradableBackingOps), OpenFlags::RDWR);
            assert!(upgradable_rw_backing.supports_shared_mmap_write_upgrade());
            let loop_over_upgradable_rw =
                bind_simple_loop_device(current_task, upgradable_rw_backing, OpenFlags::RDWR);
            assert!(loop_over_upgradable_rw.supports_shared_mmap_write_upgrade());
        })
        .await;
    }

    #[::fuchsia::test]
    async fn get_memory_without_read_and_wronly_backing() {
        struct StrictProtBackingOps(Arc<MemoryObject>);
        impl FileOps for StrictProtBackingOps {
            fileops_impl_dataless!();
            fileops_impl_seekable!();
            fileops_impl_noop_sync!();

            fn get_memory(
                &self,
                _file: &FileObject,
                _current_task: &CurrentTask,
                _length: Option<usize>,
                prot: ProtectionFlags,
            ) -> Result<Arc<MemoryObject>, Errno> {
                let mut rights = self.0.get_rights();
                if !prot.contains(ProtectionFlags::READ) {
                    rights.remove(zx::Rights::READ);
                }
                if !prot.contains(ProtectionFlags::WRITE) {
                    rights.remove(zx::Rights::WRITE | zx::Rights::RESIZE);
                }
                if !prot.contains(ProtectionFlags::EXEC) {
                    rights.remove(zx::Rights::EXECUTE);
                }
                Ok(Arc::new(self.0.duplicate_handle(rights).unwrap()))
            }
        }

        spawn_kernel_and_run(async move |current_task| {
            let page_size = *PAGE_SIZE as usize;

            // 1. An `O_RDWR` loop device backed by an `O_WRONLY` `memfd` must fail both
            // `MAP_SHARED` (`PROT_NONE`, `PROT_READ`, `PROT_WRITE`, `PROT_EXEC`) and direct
            // `get_memory()` omitting `READ` with `EACCES` rather than `EINVAL` or `EPERM`.
            let rw_memfd =
                new_memfd(current_task, "loop_wo".into(), SealFlags::empty(), OpenFlags::RDWR)
                    .unwrap();
            rw_memfd.ftruncate(current_task, page_size as u64).unwrap();
            let wo_memfd = rw_memfd.name.open(current_task, OpenFlags::WRONLY).unwrap();
            let loop_over_wo_memfd =
                bind_simple_loop_device(current_task, wo_memfd, OpenFlags::RDWR);
            assert!(!loop_over_wo_memfd.supports_shared_mmap_write_upgrade());
            for prot in [ProtectionFlags::empty(), ProtectionFlags::WRITE, ProtectionFlags::EXEC] {
                assert_eq!(
                    loop_over_wo_memfd.get_memory(current_task, None, prot).unwrap_err(),
                    errno!(EACCES),
                    "expected get_memory({prot:?}) over O_WRONLY memfd to fail with EACCES"
                );
            }
            let loop_over_wo_fd =
                current_task.add_file(loop_over_wo_memfd, FdFlags::empty()).unwrap();
            for prot in [PROT_NONE, PROT_READ, PROT_WRITE, PROT_EXEC] {
                assert_eq!(
                    mmap_page(current_task, loop_over_wo_fd, prot, MAP_SHARED),
                    error!(EACCES),
                    "expected MAP_SHARED prot={prot:#x} over O_WRONLY memfd to fail with EACCES"
                );
            }

            // 2. Direct `get_memory()` omitting `READ` (`empty` / `WRITE` / `EXEC`) must request
            // `READ` from the backing file so `zx_vmo_create_child` succeeds across both `SLICE`
            // and `SNAPSHOT_AT_LEAST_ON_WRITE`. Readable loop devices retain `zx::Rights::READ`
            // (matching `FileObject::get_memory()` so `file_server.rs`'s `PRIVATE_CLONE` can
            // clone the returned VMO) while stripping unrequested `WRITE | RESIZE` and `EXECUTE`.
            let page_vmo = zx::Vmo::create(page_size as u64)
                .unwrap()
                .replace_as_executable(&VMEX_RESOURCE)
                .unwrap();
            page_vmo.set_content_size(&(page_size as u64)).unwrap();
            let strict_rw_backing = anon_test_file(
                current_task,
                Box::new(StrictProtBackingOps(Arc::new(MemoryObject::from(page_vmo)))),
                OpenFlags::RDWR,
            );
            let strict_loop =
                bind_simple_loop_device(current_task, strict_rw_backing.clone(), OpenFlags::RDWR);

            let empty_mem =
                strict_loop.get_memory(current_task, None, ProtectionFlags::empty()).unwrap();
            assert!(empty_mem.get_rights().contains(zx::Rights::READ));
            assert!(
                !empty_mem
                    .get_rights()
                    .intersects(zx::Rights::WRITE | zx::Rights::RESIZE | zx::Rights::EXECUTE)
            );

            let write_only_mem =
                strict_loop.get_memory(current_task, None, ProtectionFlags::WRITE).unwrap();
            assert!(write_only_mem.get_rights().contains(zx::Rights::READ | zx::Rights::WRITE));
            assert!(!write_only_mem.get_rights().contains(zx::Rights::EXECUTE));

            let exec_only_mem =
                strict_loop.get_memory(current_task, None, ProtectionFlags::EXEC).unwrap();
            assert!(exec_only_mem.get_rights().contains(zx::Rights::READ | zx::Rights::EXECUTE));
            assert!(!exec_only_mem.get_rights().intersects(zx::Rights::WRITE | zx::Rights::RESIZE));

            let subpage_vmo = zx::Vmo::create(page_size as u64)
                .unwrap()
                .replace_as_executable(&VMEX_RESOURCE)
                .unwrap();
            subpage_vmo.set_content_size(&46u64).unwrap();
            let strict_subpage_backing = anon_test_file(
                current_task,
                Box::new(StrictProtBackingOps(Arc::new(MemoryObject::from(subpage_vmo)))),
                OpenFlags::RDONLY,
            );
            let strict_subpage_loop =
                bind_simple_loop_device(current_task, strict_subpage_backing, OpenFlags::RDONLY);
            let subpage_exec_only =
                strict_subpage_loop.get_memory(current_task, None, ProtectionFlags::EXEC).unwrap();
            assert!(
                subpage_exec_only.get_rights().contains(zx::Rights::READ | zx::Rights::EXECUTE)
            );
            assert!(
                !subpage_exec_only.get_rights().intersects(zx::Rights::WRITE | zx::Rights::RESIZE)
            );

            // 3. An `O_WRONLY` loop device over an `O_RDWR` backing file must not leak
            // `zx::Rights::READ` through `get_memory(WRITE)`.
            let wo_loop_over_rw =
                bind_simple_loop_device(current_task, strict_rw_backing, OpenFlags::WRONLY);
            assert_eq!(
                wo_loop_over_rw.get_memory(current_task, None, ProtectionFlags::READ).unwrap_err(),
                errno!(EACCES)
            );
            for mem in [
                wo_loop_over_rw.get_memory(current_task, None, ProtectionFlags::WRITE).unwrap(),
                wo_loop_over_rw
                    .ops()
                    .get_memory(&wo_loop_over_rw, current_task, None, ProtectionFlags::WRITE)
                    .unwrap(),
            ] {
                assert!(mem.get_rights().contains(zx::Rights::WRITE));
                assert!(!mem.get_rights().intersects(zx::Rights::READ | zx::Rights::EXECUTE));
            }
        })
        .await;
    }

    #[::fuchsia::test]
    async fn sub_page_get_memory_restores_execute_right() {
        spawn_kernel_and_run(async move |current_task| {
            let page_size = *PAGE_SIZE as usize;
            let content_size = 46u64;

            for exec_content_size in [content_size, page_size as u64] {
                let exec_vmo = zx::Vmo::create(page_size as u64).unwrap();
                exec_vmo.set_content_size(&exec_content_size).unwrap();
                let exec_memory = Arc::new(MemoryObject::from(
                    exec_vmo.replace_as_executable(&VMEX_RESOURCE).unwrap(),
                ));
                assert!(exec_memory.get_rights().contains(zx::Rights::WRITE | zx::Rights::EXECUTE));
                let exec_backing = anon_test_file(
                    current_task,
                    Box::new(SubPageBackingOps(exec_memory)),
                    OpenFlags::RDONLY,
                );
                let exec_loop =
                    bind_simple_loop_device(current_task, exec_backing, OpenFlags::RDONLY);

                // Assert directly against `FileOps::get_memory()` (bypassing
                // `FileObject::get_memory()`) so `LoopDeviceFile::get_memory()`'s own rights
                // stripping is directly verified on the `SNAPSHOT_AT_LEAST_ON_WRITE` branch
                // (which grants `WRITE` for `set_content_size()`); on `SLICE`, `backing_file`
                // already strips unrequested `WRITE | RESIZE` and `EXECUTE` via
                // `FileObject::get_memory()`, while `LoopDeviceFile`'s `READ` stripping on `SLICE`
                // is verified in `get_memory_without_read_and_wronly_backing`.
                let ops_exec_mem = exec_loop
                    .ops()
                    .get_memory(
                        &exec_loop,
                        current_task,
                        None,
                        ProtectionFlags::READ | ProtectionFlags::EXEC,
                    )
                    .unwrap();
                assert_eq!(ops_exec_mem.get_content_size(), exec_content_size);
                assert!(ops_exec_mem.get_rights().contains(zx::Rights::EXECUTE));
                assert!(
                    !ops_exec_mem.get_rights().intersects(zx::Rights::WRITE | zx::Rights::RESIZE)
                );

                let ops_ro_mem = exec_loop
                    .ops()
                    .get_memory(&exec_loop, current_task, None, ProtectionFlags::READ)
                    .unwrap();
                assert!(
                    !ops_ro_mem
                        .get_rights()
                        .intersects(zx::Rights::WRITE | zx::Rights::RESIZE | zx::Rights::EXECUTE)
                );

                let exec_mem = exec_loop
                    .get_memory(current_task, None, ProtectionFlags::READ | ProtectionFlags::EXEC)
                    .unwrap();
                assert_eq!(exec_mem.get_content_size(), exec_content_size);
                assert_eq!(
                    exec_mem.get_content_size() < exec_mem.get_size(),
                    exec_content_size < page_size as u64
                );
                assert!(exec_mem.get_rights().contains(zx::Rights::EXECUTE));
                assert!(!exec_mem.get_rights().intersects(zx::Rights::WRITE | zx::Rights::RESIZE));

                let ro_mem =
                    exec_loop.get_memory(current_task, None, ProtectionFlags::READ).unwrap();
                assert!(
                    !ro_mem
                        .get_rights()
                        .intersects(zx::Rights::WRITE | zx::Rights::RESIZE | zx::Rights::EXECUTE)
                );

                let exec_loop_fd = current_task.add_file(exec_loop, FdFlags::empty()).unwrap();
                let addr = mmap_page(current_task, exec_loop_fd, PROT_READ | PROT_EXEC, MAP_SHARED)
                    .unwrap();
                let (mapped_mem, _) = current_task
                    .mm()
                    .unwrap()
                    .get_mapping_memory(addr, ProtectionFlags::READ | ProtectionFlags::EXEC)
                    .unwrap();
                assert!(mapped_mem.get_rights().contains(zx::Rights::EXECUTE));
                assert!(
                    !mapped_mem.get_rights().intersects(zx::Rights::WRITE | zx::Rights::RESIZE)
                );
                unmap_page(current_task, addr);
            }

            // A backing memory object lacking `EXECUTE` must fail `EXEC` requests with `EPERM`
            // across both the sub-page snapshot-clone branch and the page-aligned slice branch,
            // and must not allow a later `mprotect(PROT_READ | PROT_EXEC)` upgrade.
            for non_exec_content_size in [content_size, page_size as u64] {
                let non_exec_vmo = zx::Vmo::create(page_size as u64).unwrap();
                non_exec_vmo.set_content_size(&non_exec_content_size).unwrap();
                let non_exec_backing = anon_test_file(
                    current_task,
                    Box::new(SubPageBackingOps(Arc::new(MemoryObject::from(non_exec_vmo)))),
                    OpenFlags::RDONLY,
                );
                let non_exec_loop =
                    bind_simple_loop_device(current_task, non_exec_backing, OpenFlags::RDONLY);
                assert_eq!(
                    non_exec_loop
                        .get_memory(
                            current_task,
                            None,
                            ProtectionFlags::READ | ProtectionFlags::EXEC
                        )
                        .unwrap_err(),
                    errno!(EPERM)
                );
                let non_exec_ro =
                    non_exec_loop.get_memory(current_task, None, ProtectionFlags::READ).unwrap();
                assert!(
                    !non_exec_ro
                        .get_rights()
                        .intersects(zx::Rights::WRITE | zx::Rights::RESIZE | zx::Rights::EXECUTE)
                );

                let non_exec_loop_fd =
                    current_task.add_file(non_exec_loop, FdFlags::empty()).unwrap();
                assert_eq!(
                    mmap_page(current_task, non_exec_loop_fd, PROT_READ | PROT_EXEC, MAP_SHARED),
                    error!(EPERM)
                );
                let ro_addr =
                    mmap_page(current_task, non_exec_loop_fd, PROT_READ, MAP_SHARED).unwrap();
                assert_eq!(
                    protect_page(
                        current_task,
                        ro_addr,
                        ProtectionFlags::READ | ProtectionFlags::EXEC
                    ),
                    error!(EACCES)
                );
                unmap_page(current_task, ro_addr);
            }
        })
        .await;
    }

    #[::fuchsia::test]
    async fn nested_loop_get_memory_does_not_deadlock() {
        spawn_kernel_and_run(async move |current_task| {
            let page_size = *PAGE_SIZE as usize;
            let content_size = 46u64;

            // Nested loop devices must not hold `LoopDeviceStateLock` across
            // `backing_file.get_memory()` on either the sub-page snapshot or slice paths.
            for exec_content_size in [content_size, page_size as u64] {
                let vmo = zx::Vmo::create(page_size as u64).unwrap();
                vmo.set_content_size(&exec_content_size).unwrap();
                let memory = Arc::new(MemoryObject::from(
                    vmo.replace_as_executable(&VMEX_RESOURCE).unwrap(),
                ));
                let backing = anon_test_file(
                    current_task,
                    Box::new(SubPageBackingOps(memory)),
                    OpenFlags::RDONLY,
                );
                let inner_loop = bind_simple_loop_device(current_task, backing, OpenFlags::RDONLY);
                let nested_loop =
                    bind_simple_loop_device(current_task, inner_loop, OpenFlags::RDONLY);
                let nested_mem =
                    nested_loop.get_memory(current_task, None, ProtectionFlags::READ).unwrap();
                assert_eq!(nested_mem.get_content_size(), exec_content_size);
                assert!(
                    !nested_mem
                        .get_rights()
                        .intersects(zx::Rights::WRITE | zx::Rights::RESIZE | zx::Rights::EXECUTE)
                );
            }
        })
        .await;
    }

    #[::fuchsia::test]
    async fn rdwr_loop_over_memory_regular_holds_write_mapping_and_upgrades() {
        spawn_kernel_and_run(async move |current_task| {
            let page_size = *PAGE_SIZE as usize;

            // An `O_RDWR` loop device over an `O_RDWR` `MemoryRegularFile` (using a non-resizable
            // VMO so `VmoChildOptions::SLICE` succeeds) strips unrequested `WRITE | RESIZE |
            // EXECUTE` rights, holds `WriteMapping` on `MAP_SHARED | PROT_READ`, and upgrades via
            // `mprotect(PROT_READ | PROT_WRITE)`.
            let rw_vmo = zx::Vmo::create(page_size as u64).unwrap();
            let rw_memory =
                Arc::new(MemoryObject::from(rw_vmo.replace_as_executable(&VMEX_RESOURCE).unwrap()));
            let rw_backing = MemoryRegularFile::new_private_file(
                current_task,
                rw_memory,
                OpenFlags::RDWR,
                "rw_loop_backing",
            );
            let rw_loop = bind_simple_loop_device(current_task, rw_backing, OpenFlags::RDWR);
            assert!(rw_loop.supports_shared_mmap_write_upgrade());
            let ops_rw_mem = rw_loop
                .ops()
                .get_memory(
                    &rw_loop,
                    current_task,
                    None,
                    ProtectionFlags::READ | ProtectionFlags::WRITE,
                )
                .unwrap();
            assert!(ops_rw_mem.get_rights().contains(zx::Rights::WRITE));
            assert!(!ops_rw_mem.get_rights().contains(zx::Rights::EXECUTE));
            let ops_rw_ro_mem = rw_loop
                .ops()
                .get_memory(&rw_loop, current_task, None, ProtectionFlags::READ)
                .unwrap();
            assert!(
                !ops_rw_ro_mem
                    .get_rights()
                    .intersects(zx::Rights::WRITE | zx::Rights::RESIZE | zx::Rights::EXECUTE)
            );
            let rw_mem = rw_loop
                .get_memory(current_task, None, ProtectionFlags::READ | ProtectionFlags::WRITE)
                .unwrap();
            assert!(rw_mem.get_rights().contains(zx::Rights::WRITE));
            assert!(!rw_mem.get_rights().contains(zx::Rights::EXECUTE));

            rw_loop.node().write_guard_state.lock().enable_sealing(SealFlags::empty());
            let rw_loop_fd = current_task.add_file(rw_loop.clone(), FdFlags::empty()).unwrap();
            let rw_ro_addr = mmap_page(current_task, rw_loop_fd, PROT_READ, MAP_SHARED).unwrap();
            assert_eq!(
                rw_loop.node().write_guard_state.lock().try_add_seal(SealFlags::WRITE),
                error!(EBUSY)
            );
            protect_page(current_task, rw_ro_addr, ProtectionFlags::READ | ProtectionFlags::WRITE)
                .unwrap();
            unmap_page(current_task, rw_ro_addr);
            assert_eq!(
                rw_loop.node().write_guard_state.lock().try_add_seal(SealFlags::WRITE),
                Ok(())
            );
        })
        .await;
    }

    #[::fuchsia::test]
    async fn get_memory_offset_and_size_limit_work() {
        // VMO slice children require a page-aligned offset, so we need a file that's big enough to
        // have multiple pages to support creating a child with a meaningful offset, our own
        // binary should do the trick.
        let test_data_path = std::env::args().next().unwrap();
        let expected_offset = *PAGE_SIZE;
        let expected_size_limit = *PAGE_SIZE;
        let expected_contents = std::fs::read(&test_data_path).unwrap();
        let expected_contents = expected_contents
            [expected_offset as usize..(expected_offset + expected_size_limit) as usize]
            .to_vec();

        let txt_channel: zx::Channel =
            fuchsia_fs::file::open_in_namespace(&test_data_path, fio::PERM_READABLE)
                .unwrap()
                .into_channel()
                .unwrap()
                .into();

        spawn_kernel_and_run(async move |current_task| {
            let backing_file =
                new_remote_file(current_task, txt_channel.into(), OpenFlags::RDONLY).unwrap();
            let loop_file = bind_simple_loop_device(current_task, backing_file, OpenFlags::RDONLY);

            let info_addr = map_object_anywhere(
                current_task,
                &uapi::loop_info64 {
                    lo_offset: expected_offset,
                    lo_sizelimit: expected_size_limit,
                    ..Default::default()
                },
            );
            loop_file.ioctl(current_task, LOOP_SET_STATUS64, info_addr.into()).unwrap();

            let memory = loop_file.get_memory(current_task, None, ProtectionFlags::READ).unwrap();
            let size = memory.get_content_size();
            let memory_contents = memory.read_to_vec(0, size).unwrap();
            assert_eq!(memory_contents, expected_contents);
        })
        .await;
    }

    #[::fuchsia::test]
    async fn get_memory_large_offset_does_not_overflow() {
        let test_data_path = "/pkg/data/testfile.txt";
        let txt_channel: zx::Channel =
            fuchsia_fs::file::open_in_namespace(test_data_path, fio::PERM_READABLE)
                .unwrap()
                .into_channel()
                .unwrap()
                .into();

        spawn_kernel_and_run(async move |current_task| {
            let backing_file =
                new_remote_file(current_task, txt_channel.into(), OpenFlags::RDONLY).unwrap();
            let loop_file = bind_simple_loop_device(current_task, backing_file, OpenFlags::RDONLY);

            for lo_offset in [u64::MAX, u64::MAX - (*PAGE_SIZE - 1)] {
                let info_addr = map_object_anywhere(
                    current_task,
                    &uapi::loop_info64 { lo_offset, ..Default::default() },
                );
                loop_file.ioctl(current_task, LOOP_SET_STATUS64, info_addr.into()).unwrap();

                assert_eq!(
                    loop_file
                        .get_memory(current_task, Some(*PAGE_SIZE as usize), ProtectionFlags::READ)
                        .unwrap_err(),
                    errno!(EINVAL)
                );
            }
        })
        .await;
    }

    #[::fuchsia::test]
    async fn remove_without_k_device_preserves_registry_entry() {
        spawn_kernel_and_run(async |current_task| {
            let registry = LoopDeviceRegistry::default();
            let minor = 42;
            registry
                .devices
                .lock()
                .insert(minor, Arc::new(LoopDevice { number: minor, ..Default::default() }));

            assert_eq!(registry.remove(current_task, minor), error!(EINVAL));
            assert!(registry.get(minor).is_ok());
        })
        .await;
    }

    fn smaps_entry_for_addr(
        current_task: &CurrentTask,
        addr: UserAddress,
    ) -> (String, Vec<String>) {
        let mm = current_task.mm().expect("mm");
        let smaps_file = Anon::new_private_file(
            current_task,
            Box::new(ProcSmapsFile::new(
                Arc::downgrade(&mm),
                TaskContainer::from_task(&current_task.task),
            )),
            OpenFlags::RDONLY,
            "smaps",
        );
        let mut output = VecOutputBuffer::new(64 * 1024);
        smaps_file.read(current_task, &mut output).expect("read smaps");
        let smaps = String::from_utf8(output.into()).expect("utf8 smaps");

        let mut current_perms: Option<String> = None;
        for line in smaps.lines() {
            if let Some((range, rest)) = line.split_once(' ')
                && let Some((start_hex, end_hex)) = range.split_once('-')
                && let (Ok(start), Ok(end)) =
                    (usize::from_str_radix(start_hex, 16), usize::from_str_radix(end_hex, 16))
            {
                if addr.ptr() >= start && addr.ptr() < end {
                    current_perms = rest.split_whitespace().next().map(str::to_owned);
                } else {
                    current_perms = None;
                }
            } else if let Some(perms) = current_perms.as_ref()
                && let Some(flags_str) = line.strip_prefix("VmFlags:")
            {
                let flags = flags_str.split_whitespace().map(str::to_owned).collect();
                return (perms.clone(), flags);
            }
        }
        panic!("mapping at {addr:?} not found in smaps:\n{smaps}");
    }

    struct NonExecutableMemoryOps(Arc<MemoryObject>);
    impl FileOps for NonExecutableMemoryOps {
        fileops_impl_dataless!();
        fileops_impl_seekable!();
        fileops_impl_noop_sync!();

        fn can_map_executable(&self) -> bool {
            false
        }

        fn get_memory(
            &self,
            _file: &FileObject,
            _current_task: &CurrentTask,
            _length: Option<usize>,
            _prot: ProtectionFlags,
        ) -> Result<Arc<MemoryObject>, Errno> {
            Ok(Arc::clone(&self.0))
        }
    }

    fn make_mounted_exec_backing(
        current_task: &CurrentTask,
        name: &str,
        flags: MountpointFlags,
    ) -> (Arc<Mount>, impl Fn(&CurrentTask) -> FileHandle) {
        let page_size = *PAGE_SIZE;
        let fs = TmpFs::new_fs(current_task.kernel());
        let root = Namespace::new_with_flags(fs.clone(), flags).root();
        let mount = Arc::clone(root.mount.as_ref().expect("mounted tmpfs"));
        let vmo = zx::Vmo::create(page_size)
            .expect("create vmo")
            .replace_as_executable(&VMEX_RESOURCE)
            .expect("replace_as_executable");
        vmo.set_content_size(&page_size).expect("set_content_size");
        let memory = Arc::new(MemoryObject::from(vmo));
        let node = create_fs_node_for_testing(&fs, PassthroughTestFile::new_node(&[]));
        let dir_entry = DirEntry::new(node, Some(fs.root().clone()), name.into());
        let namespace_node = NamespaceNode { mount: root.mount, entry: dir_entry };
        let open_ro = move |task: &CurrentTask| {
            FileObject::new(
                task,
                Box::new(SubPageBackingOps(Arc::clone(&memory))),
                namespace_node.clone(),
                OpenFlags::RDONLY,
            )
            .expect("FileObject::new backing")
        };
        (mount, open_ro)
    }

    #[::fuchsia::test]
    async fn unbound_loop_device_cannot_map_executable() {
        spawn_kernel_and_run(async move |current_task| {
            let unbound_loop = anon_test_file(
                current_task,
                Box::new(LoopDeviceFile { device: Arc::new(LoopDevice::default()) }),
                OpenFlags::RDWR,
            );
            assert!(unbound_loop.can_exec());
            assert!(!unbound_loop.ops().can_map_executable());
            assert!(!unbound_loop.can_map_executable());
            assert!(!unbound_loop.supports_shared_mmap_write_upgrade());

            let unbound_fd =
                current_task.add_file(unbound_loop, FdFlags::empty()).expect("add unbound loop");
            current_task.write().personality.insert(PersonalityFlags::READ_IMPLIES_EXEC);
            assert_eq!(mmap_page(current_task, unbound_fd, PROT_READ, MAP_SHARED), error!(EBADF));
            current_task.write().personality.remove(PersonalityFlags::READ_IMPLIES_EXEC);
        })
        .await;
    }

    #[::fuchsia::test]
    async fn can_map_executable_tracks_backing_mount_noexec() {
        spawn_kernel_and_run(async move |current_task| {
            let (backing_mount, open_backing_ro) =
                make_mounted_exec_backing(current_task, "loop_img", MountpointFlags::NOEXEC);
            let backing_ro = open_backing_ro(current_task);
            assert!(!backing_ro.can_exec());

            let loop_file = bind_loop_device_with_flags(
                current_task,
                backing_ro,
                OpenFlags::RDONLY,
                LO_FLAGS_READ_ONLY,
            );
            assert!(loop_file.can_exec());
            assert!(!loop_file.can_map_executable());
            let loop_fd =
                current_task.add_file(loop_file.clone(), FdFlags::empty()).expect("add loop");
            assert_eq!(
                mmap_page(current_task, loop_fd, PROT_READ | PROT_EXEC, MAP_SHARED),
                error!(EPERM)
            );

            for (flags, expected_perms) in [(MAP_SHARED, "r--s"), (MAP_PRIVATE, "r--p")] {
                let addr = mmap_page(current_task, loop_fd, PROT_READ, flags)
                    .expect("PROT_READ mmap over NOEXEC backing");
                let (perms, vm_flags) = smaps_entry_for_addr(current_task, addr);
                assert_eq!(perms, expected_perms);
                assert!(!vm_flags.iter().any(|f| f == "me"), "expected no me: {vm_flags:?}");
                assert_eq!(
                    protect_page(current_task, addr, ProtectionFlags::READ | ProtectionFlags::EXEC),
                    error!(EACCES)
                );
                unmap_page(current_task, addr);
            }

            current_task.write().personality.insert(PersonalityFlags::READ_IMPLIES_EXEC);
            let rie_noexec_addr = mmap_page(current_task, loop_fd, PROT_READ, MAP_SHARED)
                .expect("READ_IMPLIES_EXEC mmap(PROT_READ) must succeed without PROT_EXEC");
            let (perms, vm_flags) = smaps_entry_for_addr(current_task, rie_noexec_addr);
            assert_eq!(perms, "r--s");
            assert!(!vm_flags.iter().any(|f| f == "me"), "expected no me under RIE: {vm_flags:?}");
            unmap_page(current_task, rie_noexec_addr);
            current_task.write().personality.remove(PersonalityFlags::READ_IMPLIES_EXEC);

            // Clearing `NOEXEC` on the backing mount dynamically enables `can_map_executable()`.
            backing_mount
                .update_flags(MountpointFlags::empty())
                .expect("clear NOEXEC on backing mount");
            assert!(loop_file.can_map_executable());
            let ro_addr = mmap_page(current_task, loop_fd, PROT_READ, MAP_SHARED)
                .expect("PROT_READ mmap on exec backing");
            let active_exec_addr =
                mmap_page(current_task, loop_fd, PROT_READ | PROT_EXEC, MAP_PRIVATE)
                    .expect("PROT_READ | PROT_EXEC mmap on exec backing");
            let (_, vm_flags) = smaps_entry_for_addr(current_task, ro_addr);
            assert!(vm_flags.iter().any(|f| f == "me"), "expected me on exec backing");

            current_task.write().personality.insert(PersonalityFlags::READ_IMPLIES_EXEC);
            let rie_exec_addr = mmap_page(current_task, loop_fd, PROT_READ, MAP_SHARED)
                .expect("READ_IMPLIES_EXEC mmap(PROT_READ) on exec backing");
            let (perms, vm_flags) = smaps_entry_for_addr(current_task, rie_exec_addr);
            assert_eq!(perms, "r-xs");
            assert!(vm_flags.iter().any(|f| f == "me"), "expected me under RIE on exec backing");
            unmap_page(current_task, rie_exec_addr);
            current_task.write().personality.remove(PersonalityFlags::READ_IMPLIES_EXEC);

            // Remounting the backing mount `NOEXEC` drops `me` on the non-exec mapping while
            // preserving `me` on the already-active executable mapping.
            backing_mount
                .update_flags(MountpointFlags::NOEXEC)
                .expect("remount backing mount NOEXEC");
            assert!(!loop_file.can_map_executable());
            let (_, vm_flags) = smaps_entry_for_addr(current_task, ro_addr);
            assert!(!vm_flags.iter().any(|f| f == "me"), "expected no me after remount NOEXEC");
            assert_eq!(
                protect_page(current_task, ro_addr, ProtectionFlags::READ | ProtectionFlags::EXEC),
                error!(EACCES)
            );
            let (perms, vm_flags) = smaps_entry_for_addr(current_task, active_exec_addr);
            assert_eq!(perms, "r-xp");
            assert!(vm_flags.iter().any(|f| f == "me"), "active exec mapping must preserve me");
            protect_page(current_task, active_exec_addr, ProtectionFlags::READ)
                .expect("mprotect active exec down to PROT_READ");
            protect_page(
                current_task,
                active_exec_addr,
                ProtectionFlags::READ | ProtectionFlags::EXEC,
            )
            .expect("mprotect active exec back to PROT_READ | PROT_EXEC");

            unmap_page(current_task, ro_addr);
            unmap_page(current_task, active_exec_addr);
        })
        .await;
    }

    #[::fuchsia::test]
    async fn can_map_executable_tracks_loop_change_fd_and_clr_fd() {
        spawn_kernel_and_run(async move |current_task| {
            let (_noexec_mount, open_noexec_ro) =
                make_mounted_exec_backing(current_task, "noexec_img", MountpointFlags::NOEXEC);
            let (_exec_mount, open_exec_ro) =
                make_mounted_exec_backing(current_task, "exec_img", MountpointFlags::empty());

            let loop_file = bind_loop_device_with_flags(
                current_task,
                open_exec_ro(current_task),
                OpenFlags::RDONLY,
                LO_FLAGS_READ_ONLY,
            );
            let loop_fd =
                current_task.add_file(loop_file.clone(), FdFlags::empty()).expect("add loop");
            let ro_addr = mmap_page(current_task, loop_fd, PROT_READ, MAP_SHARED)
                .expect("PROT_READ mmap on exec backing");
            let active_exec_addr =
                mmap_page(current_task, loop_fd, PROT_READ | PROT_EXEC, MAP_PRIVATE)
                    .expect("PROT_READ | PROT_EXEC mmap on exec backing");
            assert!(loop_file.can_map_executable());
            let (_, vm_flags) = smaps_entry_for_addr(current_task, ro_addr);
            assert!(vm_flags.iter().any(|f| f == "me"), "expected me on exec backing");

            let noexec_ro_fd = current_task
                .add_file(open_noexec_ro(current_task), FdFlags::empty())
                .expect("add noexec_ro fd");
            loop_file
                .ioctl(current_task, LOOP_CHANGE_FD, (noexec_ro_fd.raw() as u64).into())
                .expect("LOOP_CHANGE_FD to NOEXEC backing");
            assert!(!loop_file.can_map_executable());
            let (_, vm_flags) = smaps_entry_for_addr(current_task, ro_addr);
            assert!(!vm_flags.iter().any(|f| f == "me"), "expected no me after swap to NOEXEC");

            let exec_ro_fd = current_task
                .add_file(open_exec_ro(current_task), FdFlags::empty())
                .expect("add exec_ro fd");
            loop_file
                .ioctl(current_task, LOOP_CHANGE_FD, (exec_ro_fd.raw() as u64).into())
                .expect("LOOP_CHANGE_FD back to exec backing");
            assert!(loop_file.can_map_executable());
            let (_, vm_flags) = smaps_entry_for_addr(current_task, ro_addr);
            assert!(vm_flags.iter().any(|f| f == "me"), "expected me after LOOP_CHANGE_FD to exec");

            loop_file.ioctl(current_task, LOOP_CLR_FD, 0u64.into()).expect("LOOP_CLR_FD");
            assert!(!loop_file.can_map_executable());
            assert!(!loop_file.supports_shared_mmap_write_upgrade());
            let (_, vm_flags) = smaps_entry_for_addr(current_task, ro_addr);
            assert!(!vm_flags.iter().any(|f| f == "me"), "expected no me after LOOP_CLR_FD");
            assert_eq!(
                protect_page(current_task, ro_addr, ProtectionFlags::READ | ProtectionFlags::EXEC),
                error!(EACCES)
            );
            let (_, vm_flags) = smaps_entry_for_addr(current_task, active_exec_addr);
            assert!(vm_flags.iter().any(|f| f == "me"), "active exec must preserve me after clear");
            protect_page(current_task, active_exec_addr, ProtectionFlags::READ)
                .expect("mprotect active exec down after clear");
            protect_page(
                current_task,
                active_exec_addr,
                ProtectionFlags::READ | ProtectionFlags::EXEC,
            )
            .expect("mprotect active exec back after clear");

            unmap_page(current_task, ro_addr);
            unmap_page(current_task, active_exec_addr);
        })
        .await;
    }

    #[::fuchsia::test]
    async fn can_map_executable_propagates_non_executable_backing_ops() {
        spawn_kernel_and_run(async move |current_task| {
            let page_size = *PAGE_SIZE;
            let non_exec_vmo = zx::Vmo::create(page_size)
                .expect("create vmo")
                .replace_as_executable(&VMEX_RESOURCE)
                .expect("replace_as_executable");
            non_exec_vmo.set_content_size(&page_size).expect("set_content_size");
            let non_exec_ops_backing = anon_test_file(
                current_task,
                Box::new(NonExecutableMemoryOps(Arc::new(MemoryObject::from(non_exec_vmo)))),
                OpenFlags::RDONLY,
            );
            assert!(non_exec_ops_backing.can_exec());
            assert!(!non_exec_ops_backing.ops().can_map_executable());

            let loop_non_exec_ops =
                bind_simple_loop_device(current_task, non_exec_ops_backing, OpenFlags::RDONLY);
            assert!(!loop_non_exec_ops.can_map_executable());
            let loop_non_exec_fd =
                current_task.add_file(loop_non_exec_ops, FdFlags::empty()).expect("add");
            assert_eq!(
                mmap_page(current_task, loop_non_exec_fd, PROT_READ | PROT_EXEC, MAP_SHARED),
                error!(EPERM)
            );
            current_task.write().personality.insert(PersonalityFlags::READ_IMPLIES_EXEC);
            let addr = mmap_page(current_task, loop_non_exec_fd, PROT_READ, MAP_SHARED)
                .expect("READ_IMPLIES_EXEC mmap over non-exec FileOps");
            let (perms, vm_flags) = smaps_entry_for_addr(current_task, addr);
            assert_eq!(perms, "r--s");
            assert!(!vm_flags.iter().any(|f| f == "me"));
            unmap_page(current_task, addr);
            current_task.write().personality.remove(PersonalityFlags::READ_IMPLIES_EXEC);
        })
        .await;
    }

    #[::fuchsia::test]
    async fn nested_loop_devices_propagate_can_map_executable_lock_free() {
        spawn_kernel_and_run(async move |current_task| {
            let (backing_mount, open_backing_ro) =
                make_mounted_exec_backing(current_task, "nested_img", MountpointFlags::NOEXEC);
            let nested_leaf = open_backing_ro(current_task);
            let inner_loop = bind_simple_loop_device(current_task, nested_leaf, OpenFlags::RDONLY);
            let outer_loop =
                bind_simple_loop_device(current_task, inner_loop.clone(), OpenFlags::RDONLY);
            assert!(!outer_loop.can_map_executable());
            let outer_fd =
                current_task.add_file(outer_loop.clone(), FdFlags::empty()).expect("add");
            let nested_addr = mmap_page(current_task, outer_fd, PROT_READ, MAP_SHARED)
                .expect("PROT_READ mmap on nested loop");
            let (_, vm_flags) = smaps_entry_for_addr(current_task, nested_addr);
            assert!(!vm_flags.iter().any(|f| f == "me"));

            backing_mount
                .update_flags(MountpointFlags::empty())
                .expect("clear NOEXEC on nested backing mount");
            assert!(outer_loop.can_map_executable());
            let (_, vm_flags) = smaps_entry_for_addr(current_task, nested_addr);
            assert!(vm_flags.iter().any(|f| f == "me"));

            inner_loop.ioctl(current_task, LOOP_CLR_FD, 0u64.into()).expect("clear inner loop");
            assert!(!outer_loop.can_map_executable());
            let (_, vm_flags) = smaps_entry_for_addr(current_task, nested_addr);
            assert!(!vm_flags.iter().any(|f| f == "me"));
            unmap_page(current_task, nested_addr);
        })
        .await;
    }

    fn open_loop_file(
        current_task: &CurrentTask,
        file_ops: Box<dyn FileOps>,
        open_flags: OpenFlags,
    ) -> FileHandle {
        Anon::new_file_extended(
            current_task,
            file_ops,
            open_flags,
            "[test:loop]",
            FsNodeInfo::new(mode!(IFBLK, 0o600), current_task.current_fscred()),
        )
        .expect("open loop file")
    }

    fn open_registered_loop(
        current_task: &CurrentTask,
        registry: &LoopDeviceRegistry,
        minor: u32,
        open_flags: OpenFlags,
    ) -> FileHandle {
        let file_ops = registry
            .get_or_create(current_task.kernel(), minor)
            .expect("get_or_create")
            .create_file_ops();
        open_loop_file(current_task, file_ops, open_flags)
    }

    fn configure_loop(
        current_task: &CurrentTask,
        loop_file: &FileHandle,
        backing_fd: FdNumber,
        lo_flags: u32,
        lo_sizelimit: u64,
    ) -> Result<SyscallResult, Errno> {
        let config_addr = map_object_anywhere(
            current_task,
            &uapi::loop_config {
                block_size: MIN_BLOCK_SIZE,
                fd: backing_fd.raw() as u32,
                info: uapi::loop_info64 { lo_flags, lo_sizelimit, ..Default::default() },
                ..Default::default()
            },
        );
        loop_file.ioctl(current_task, LOOP_CONFIGURE, config_addr.into())
    }

    fn configure_readonly_loop(
        current_task: &CurrentTask,
        loop_file: &FileHandle,
        backing_fd: FdNumber,
    ) -> Result<SyscallResult, Errno> {
        configure_loop(current_task, loop_file, backing_fd, LO_FLAGS_READ_ONLY, 0)
    }

    fn build_loop_chain(
        current_task: &CurrentTask,
        registry: &LoopDeviceRegistry,
        base_minor: u32,
        len: usize,
        leaf_fd: FdNumber,
        lo_flags: u32,
        lo_sizelimit: u64,
    ) -> Vec<(FileHandle, FdNumber)> {
        let mut nodes = Vec::with_capacity(len);
        let mut backing_fd = leaf_fd;
        for i in 0..len {
            let loop_file = open_registered_loop(
                current_task,
                registry,
                base_minor + i as u32,
                OpenFlags::RDWR,
            );
            configure_loop(current_task, &loop_file, backing_fd, lo_flags, lo_sizelimit)
                .expect("configure loop chain");
            let fd = current_task.add_file(loop_file.clone(), FdFlags::empty()).expect("add");
            backing_fd = fd;
            nodes.push((loop_file, fd));
        }
        nodes
    }

    fn build_readonly_loop_chain(
        current_task: &CurrentTask,
        registry: &LoopDeviceRegistry,
        base_minor: u32,
        len: usize,
        leaf_fd: FdNumber,
    ) -> Vec<(FileHandle, FdNumber)> {
        build_loop_chain(current_task, registry, base_minor, len, leaf_fd, LO_FLAGS_READ_ONLY, 0)
    }

    #[::fuchsia::test]
    async fn validate_backing_file_enforces_max_nesting_depth() {
        spawn_kernel_and_run(async move |current_task| {
            loop_device_init(current_task.kernel()).expect("loop_device_init");
            let registry = current_task.kernel().expando.get::<LoopDeviceRegistry>();

            let vmo = zx::Vmo::create(*PAGE_SIZE).expect("create vmo");
            let leaf = MemoryRegularFile::new_private_file(
                current_task,
                Arc::new(MemoryObject::from(vmo)),
                OpenFlags::RDWR,
                "depth_backing",
            );
            let leaf_fd = current_task.add_file(leaf, FdFlags::empty()).expect("add leaf");

            // Stacking up to `MAX_LOOP_BACKING_DEPTH` loop devices succeeds, and delegated `write`
            // (with `allow_subclass()` under LockDep), `read`, `get_memory`, and
            // `supports_shared_mmap_write_upgrade` all work across the full chain.
            let chain = build_loop_chain(
                current_task,
                &registry,
                0,
                MAX_LOOP_BACKING_DEPTH,
                leaf_fd,
                0,
                *PAGE_SIZE,
            );
            let (top, top_fd) = chain.last().expect("non-empty chain");
            let payload = b"nested loop payload";
            assert_eq!(
                top.write_at(current_task, 0, &mut VecInputBuffer::new(payload))
                    .expect("write across max depth"),
                payload.len()
            );
            let mut read_buf = VecOutputBuffer::new(payload.len());
            assert_eq!(
                top.read_at(current_task, 0, &mut read_buf).expect("read across max depth"),
                payload.len()
            );
            assert_eq!(read_buf.data(), payload);
            let memory = top
                .get_memory(current_task, None, ProtectionFlags::READ)
                .expect("get_memory across max depth");
            assert_eq!(memory.read_to_vec(0, payload.len() as u64).expect("read memory"), payload);
            assert!(top.can_map_executable());
            assert!(top.supports_shared_mmap_write_upgrade());

            // Rebinding an already-bound device fails with `EBUSY` before stat/validation.
            assert_eq!(
                top.ioctl(current_task, LOOP_SET_FD, (leaf_fd.raw() as u64).into()),
                error!(EBUSY)
            );
            assert_eq!(configure_readonly_loop(current_task, top, leaf_fd), error!(EBUSY));

            // Exceeding `MAX_LOOP_BACKING_DEPTH` is rejected with `ELOOP` for both `LOOP_SET_FD`
            // and `LOOP_CONFIGURE`.
            let extra_minor = MAX_LOOP_BACKING_DEPTH as u32;
            let extra_loop =
                open_registered_loop(current_task, &registry, extra_minor, OpenFlags::RDWR);
            assert_eq!(
                extra_loop.ioctl(current_task, LOOP_SET_FD, (top_fd.raw() as u64).into()),
                error!(ELOOP)
            );
            assert_eq!(configure_readonly_loop(current_task, &extra_loop, *top_fd), error!(ELOOP));
            assert!(!registry.get(extra_minor).expect("extra device").is_bound());
            assert!(!extra_loop.can_map_executable());

            // A cycle at `MAX_LOOP_BACKING_DEPTH` still fails with `EBADF` rather than `ELOOP`.
            chain[0].0.ioctl(current_task, LOOP_CLR_FD, 0u64.into()).expect("LOOP_CLR_FD");
            configure_readonly_loop(current_task, &chain[0].0, leaf_fd)
                .expect("rebind chain[0] read-only");
            assert_eq!(
                chain[0].0.ioctl(current_task, LOOP_CHANGE_FD, (top_fd.raw() as u64).into()),
                error!(EBADF)
            );

            // Stitching two shorter chains via `LOOP_CHANGE_FD`, `LOOP_SET_FD`, or
            // `LOOP_CONFIGURE` must also respect `MAX_LOOP_BACKING_DEPTH`.
            let upper_len = MAX_LOOP_BACKING_DEPTH / 2;
            let lower_len = MAX_LOOP_BACKING_DEPTH - upper_len + 1;
            let upper = build_readonly_loop_chain(current_task, &registry, 100, upper_len, leaf_fd);
            let lower = build_readonly_loop_chain(current_task, &registry, 200, lower_len, leaf_fd);

            let (upper_bottom, _) = &upper[0];
            let (upper_top, _) = upper.last().expect("upper non-empty");
            let (_, lower_too_deep_fd) = lower.last().expect("lower non-empty");
            let (_, lower_exact_fit_fd) = &lower[lower_len - 2];

            // `upper_len + lower_len == MAX_LOOP_BACKING_DEPTH + 1` must fail with `ELOOP`.
            assert_eq!(
                upper_bottom.ioctl(
                    current_task,
                    LOOP_CHANGE_FD,
                    (lower_too_deep_fd.raw() as u64).into(),
                ),
                error!(ELOOP)
            );
            // `upper_len + (lower_len - 1) == MAX_LOOP_BACKING_DEPTH` must succeed.
            upper_bottom
                .ioctl(current_task, LOOP_CHANGE_FD, (lower_exact_fit_fd.raw() as u64).into())
                .expect("LOOP_CHANGE_FD at exact max depth");
            assert!(upper_top.supports_shared_mmap_write_upgrade());

            // Detaching `upper_bottom` and rebinding via `LOOP_SET_FD` or `LOOP_CONFIGURE`
            // enforces the same bound.
            upper_bottom.ioctl(current_task, LOOP_CLR_FD, 0u64.into()).expect("LOOP_CLR_FD");
            assert_eq!(
                upper_bottom.ioctl(
                    current_task,
                    LOOP_SET_FD,
                    (lower_too_deep_fd.raw() as u64).into(),
                ),
                error!(ELOOP)
            );
            assert_eq!(
                configure_readonly_loop(current_task, upper_bottom, *lower_too_deep_fd),
                error!(ELOOP)
            );
            upper_bottom
                .ioctl(current_task, LOOP_SET_FD, (lower_exact_fit_fd.raw() as u64).into())
                .expect("LOOP_SET_FD at exact max depth");
            assert!(upper_top.supports_shared_mmap_write_upgrade());
        })
        .await;
    }

    #[::fuchsia::test]
    async fn remove_rejects_open_device_to_prevent_depth_bypass() {
        spawn_kernel_and_run(async move |current_task| {
            loop_device_init(current_task.kernel()).expect("loop_device_init");
            let registry = current_task.kernel().expando.get::<LoopDeviceRegistry>();

            // Removing an unbound loop device while a handle is open must fail with `EBUSY` so
            // open devices remain tracked in `LoopDeviceRegistry::devices` and cannot bypass
            // `MAX_LOOP_BACKING_DEPTH`.
            let open_minor = 300;
            let open_file =
                open_registered_loop(current_task, &registry, open_minor, OpenFlags::RDWR);
            assert_eq!(registry.remove(current_task, open_minor), error!(EBUSY));
            assert!(registry.get(open_minor).is_ok());

            // Open devices that survived a rejected `LOOP_CTL_REMOVE` remain subject to the
            // combined nesting-depth check when spliced with `LOOP_CHANGE_FD` or `LOOP_SET_FD`.
            let vmo = zx::Vmo::create(*PAGE_SIZE).expect("create vmo");
            let leaf = MemoryRegularFile::new_private_file(
                current_task,
                Arc::new(MemoryObject::from(vmo)),
                OpenFlags::RDWR,
                "remove_depth_backing",
            );
            let leaf_fd = current_task.add_file(leaf, FdFlags::empty()).expect("add leaf");

            let upper_len = MAX_LOOP_BACKING_DEPTH / 2;
            let lower_len = MAX_LOOP_BACKING_DEPTH - upper_len + 1;
            let upper = build_readonly_loop_chain(current_task, &registry, 310, upper_len, leaf_fd);
            let lower = build_readonly_loop_chain(current_task, &registry, 320, lower_len, leaf_fd);
            for minor in (310..310 + upper_len as u32).chain(320..320 + lower_len as u32) {
                assert_eq!(registry.remove(current_task, minor), error!(EBUSY));
            }
            let (_, lower_top_fd) = lower.last().expect("lower non-empty");
            assert_eq!(
                upper[0].0.ioctl(current_task, LOOP_CHANGE_FD, (lower_top_fd.raw() as u64).into()),
                error!(ELOOP)
            );
            upper[0].0.ioctl(current_task, LOOP_CLR_FD, 0u64.into()).expect("LOOP_CLR_FD");
            assert_eq!(registry.remove(current_task, 310), error!(EBUSY));
            assert_eq!(
                upper[0].0.ioctl(current_task, LOOP_SET_FD, (lower_top_fd.raw() as u64).into()),
                error!(ELOOP)
            );

            // Once all handles to an unbound device are closed and released, removal succeeds.
            drop(open_file);
            current_task.trigger_delayed_releaser();
            assert_eq!(registry.remove(current_task, open_minor), Ok(()));
            assert_eq!(registry.get(open_minor).unwrap_err(), errno!(ENODEV));
        })
        .await;
    }

    #[::fuchsia::test]
    async fn cross_layer_cycle_and_depth_guard_prevent_overflow() {
        struct DelegationLeafOps(Arc<MemoryObject>);
        impl FileOps for DelegationLeafOps {
            fileops_impl_seekable!();

            fn sync(&self, _file: &FileObject, _current_task: &CurrentTask) -> Result<(), Errno> {
                Ok(())
            }

            fn read(
                &self,
                _file: &FileObject,
                _current_task: &CurrentTask,
                offset: usize,
                data: &mut dyn OutputBuffer,
            ) -> Result<usize, Errno> {
                let bytes = self
                    .0
                    .read_to_vec(offset as u64, data.available() as u64)
                    .map_err(|_| errno!(EIO))?;
                data.write_all(&bytes)
            }

            fn write(
                &self,
                _file: &FileObject,
                _current_task: &CurrentTask,
                offset: usize,
                data: &mut dyn InputBuffer,
            ) -> Result<usize, Errno> {
                let bytes = data.read_all()?;
                self.0.write(&bytes, offset as u64).map_err(|_| errno!(EIO))?;
                Ok(bytes.len())
            }

            fn get_memory(
                &self,
                _file: &FileObject,
                _current_task: &CurrentTask,
                _length: Option<usize>,
                _prot: ProtectionFlags,
            ) -> Result<Arc<MemoryObject>, Errno> {
                Ok(Arc::clone(&self.0))
            }

            fn get_file_token(
                &self,
                _file: &FileObject,
                _current_task: &CurrentTask,
            ) -> Result<FileToken, Errno> {
                let (keep_alive, _server) = fidl::endpoints::create_sync_proxy::<fio::FileMarker>();
                Ok(FileToken { token: zx::Event::create(), offset: 0, keep_alive })
            }

            fn supports_shared_mmap_write_upgrade(&self) -> bool {
                true
            }
        }

        struct DelegatingWrapperOps(Arc<OnceLock<Weak<FileReleaser>>>);
        impl DelegatingWrapperOps {
            fn target(&self) -> Option<FileHandle> {
                self.0.get().and_then(Weak::upgrade)
            }
        }
        impl FileOps for DelegatingWrapperOps {
            fileops_impl_seekable!();

            fn has_persistent_offsets(&self) -> bool {
                false
            }

            fn read(
                &self,
                _file: &FileObject,
                current_task: &CurrentTask,
                offset: usize,
                data: &mut dyn OutputBuffer,
            ) -> Result<usize, Errno> {
                self.target().ok_or_else(|| errno!(EBADF))?.read_at(current_task, offset, data)
            }

            fn write(
                &self,
                _file: &FileObject,
                current_task: &CurrentTask,
                offset: usize,
                data: &mut dyn InputBuffer,
            ) -> Result<usize, Errno> {
                self.target().ok_or_else(|| errno!(EBADF))?.write_at(current_task, offset, data)
            }

            fn get_memory(
                &self,
                _file: &FileObject,
                current_task: &CurrentTask,
                length: Option<usize>,
                prot: ProtectionFlags,
            ) -> Result<Arc<MemoryObject>, Errno> {
                self.target().ok_or_else(|| errno!(EBADF))?.get_memory(current_task, length, prot)
            }

            fn get_file_token(
                &self,
                _file: &FileObject,
                current_task: &CurrentTask,
            ) -> Result<FileToken, Errno> {
                self.target().ok_or_else(|| errno!(EBADF))?.get_file_token(current_task)
            }

            fn sync(&self, _file: &FileObject, current_task: &CurrentTask) -> Result<(), Errno> {
                self.target().ok_or_else(|| errno!(EBADF))?.sync(current_task)
            }

            fn can_map_executable(&self) -> bool {
                self.target().is_some_and(|f| f.can_map_executable())
            }

            fn supports_shared_mmap_write_upgrade(&self) -> bool {
                self.target().is_some_and(|f| f.supports_shared_mmap_write_upgrade())
            }
        }

        struct PassthroughBackingWrapperOps(Arc<OnceLock<Weak<FileReleaser>>>);
        impl PassthroughBackingWrapperOps {
            fn target(&self) -> Option<FileHandle> {
                self.0.get().and_then(Weak::upgrade)
            }
        }
        impl FileOps for PassthroughBackingWrapperOps {
            fileops_impl_dataless!();
            fileops_impl_seekable!();
            fileops_impl_noop_sync!();

            fn backing_file(&self) -> Option<FileHandle> {
                self.target()
            }

            fn can_map_executable(&self) -> bool {
                self.target().is_some()
            }

            fn supports_shared_mmap_write_upgrade(&self) -> bool {
                self.target().is_some()
            }
        }

        spawn_kernel_and_run(async move |current_task| {
            let bind_rw_loop = |backing_file: FileHandle| -> FileHandle {
                let backing_fd =
                    current_task.add_file(backing_file, FdFlags::empty()).expect("add backing");
                let loop_file = open_loop_file(
                    current_task,
                    Box::new(LoopDeviceFile { device: Arc::new(LoopDevice::default()) }),
                    OpenFlags::RDWR,
                );
                configure_loop(current_task, &loop_file, backing_fd, 0, *PAGE_SIZE)
                    .expect("configure rw loop");
                loop_file
            };

            let assert_delegation_eloop = |loop_file: &FileHandle| {
                assert_eq!(
                    loop_file.read_at(current_task, 0, &mut VecOutputBuffer::new(16)),
                    error!(ELOOP)
                );
                assert_eq!(
                    loop_file.write_at(current_task, 0, &mut VecInputBuffer::new(b"cycle")),
                    error!(ELOOP)
                );
                assert_eq!(
                    loop_file.get_memory(current_task, None, ProtectionFlags::READ).unwrap_err(),
                    errno!(ELOOP)
                );
                assert_eq!(loop_file.get_file_token(current_task).err(), Some(errno!(ELOOP)));
                assert_eq!(loop_file.sync(current_task), error!(ELOOP));
                assert!(!loop_file.can_map_executable());
                assert!(!loop_file.supports_shared_mmap_write_upgrade());
            };

            // 1. Direct-delegation cross-layer cycle (`loop0 -> wrapper -> loop0`) rejects every
            // delegated operation cleanly (`ELOOP` / `false`) without overflowing the stack.
            let direct_target = Arc::new(OnceLock::new());
            let direct_wrapper = anon_test_file(
                current_task,
                Box::new(DelegatingWrapperOps(Arc::clone(&direct_target))),
                OpenFlags::RDWR,
            );
            let direct_wrapper_fd =
                current_task.add_file(direct_wrapper, FdFlags::empty()).expect("add wrapper");
            let direct_device = Arc::new(LoopDevice::default());
            let direct_cycle_loop =
                open_loop_file(current_task, direct_device.create_file_ops(), OpenFlags::RDWR);
            let direct_cycle_alias =
                open_loop_file(current_task, direct_device.create_file_ops(), OpenFlags::RDWR);
            configure_loop(current_task, &direct_cycle_loop, direct_wrapper_fd, 0, *PAGE_SIZE)
                .expect("configure cycle loop");
            direct_target.set(Arc::downgrade(&direct_cycle_alias)).expect("set cycle target");
            assert_delegation_eloop(&direct_cycle_loop);

            // 2. `FileOps::backing_file()` passthrough cycle (`loop0 -> passthrough -> loop0`)
            // also returns `false` cleanly.
            let passthrough_target = Arc::new(OnceLock::new());
            let passthrough_wrapper = anon_test_file(
                current_task,
                Box::new(PassthroughBackingWrapperOps(Arc::clone(&passthrough_target))),
                OpenFlags::RDWR,
            );
            let passthrough_cycle_loop = bind_rw_loop(passthrough_wrapper);
            passthrough_target
                .set(Arc::downgrade(&passthrough_cycle_loop))
                .expect("set passthrough target");
            assert!(!passthrough_cycle_loop.can_map_executable());
            assert!(!passthrough_cycle_loop.supports_shared_mmap_write_upgrade());

            // 3. Alternating `loop -> wrapper -> loop` chain bypassing
            // `lock_and_validate_backing_file` succeeds at `MAX_LOOP_BACKING_DEPTH` loop hops and
            // rejects at `MAX_LOOP_BACKING_DEPTH + 1`, leaving the guard unwound cleanly.
            let vmo = zx::Vmo::create(*PAGE_SIZE).expect("create vmo");
            let leaf = Anon::new_file(
                current_task,
                Box::new(DelegationLeafOps(Arc::new(MemoryObject::from(vmo)))),
                OpenFlags::RDWR,
                "[test:delegation_leaf]",
            )
            .expect("create leaf");
            let mut keep_alive = vec![leaf.clone()];
            let mut current = leaf;
            for _ in 0..MAX_LOOP_BACKING_DEPTH {
                let target = Arc::new(OnceLock::from(Arc::downgrade(&current)));
                let wrapper = anon_test_file(
                    current_task,
                    Box::new(DelegatingWrapperOps(target)),
                    OpenFlags::RDWR,
                );
                current = bind_rw_loop(wrapper);
                keep_alive.push(current.clone());
            }
            let exact_limit = current;
            let payload = b"alternating chain";
            assert_eq!(
                exact_limit
                    .write_at(current_task, 0, &mut VecInputBuffer::new(payload))
                    .expect("write at exact limit"),
                payload.len()
            );
            let mut read_buf = VecOutputBuffer::new(payload.len());
            assert_eq!(
                exact_limit.read_at(current_task, 0, &mut read_buf).expect("read at exact limit"),
                payload.len()
            );
            assert_eq!(read_buf.data(), payload);
            let mem = exact_limit
                .get_memory(current_task, None, ProtectionFlags::READ)
                .expect("get_memory at exact limit");
            assert_eq!(mem.read_to_vec(0, payload.len() as u64).expect("read memory"), payload);
            assert!(exact_limit.get_file_token(current_task).is_ok());
            assert_eq!(exact_limit.sync(current_task), Ok(()));
            assert!(exact_limit.can_map_executable());
            assert!(exact_limit.supports_shared_mmap_write_upgrade());

            let over_wrapper = anon_test_file(
                current_task,
                Box::new(DelegatingWrapperOps(Arc::new(OnceLock::from(Arc::downgrade(
                    &exact_limit,
                ))))),
                OpenFlags::RDWR,
            );
            let over_limit = bind_rw_loop(over_wrapper);
            assert_delegation_eloop(&over_limit);

            // Confirm the thread-local stack unwound cleanly after cycle/depth rejections.
            let mut verify_buf = VecOutputBuffer::new(payload.len());
            assert_eq!(exact_limit.read_at(current_task, 0, &mut verify_buf), Ok(payload.len()));
            assert_eq!(verify_buf.data(), payload);
            assert!(exact_limit.can_map_executable());
            assert!(exact_limit.supports_shared_mmap_write_upgrade());
            drop(keep_alive);
        })
        .await;
    }

    #[::fuchsia::test]
    async fn cropped_input_buffer_segments() {
        spawn_kernel_and_run(async |current_task| {
            let addr1 = map_object_anywhere(current_task, b"0123456789");
            let addr2 = map_object_anywhere(current_task, b"abcdef");
            let buffers = starnix_types::user_buffer::UserBuffers::from_iter([
                UserBuffer { address: addr1, length: 10 },
                UserBuffer { address: addr2, length: 6 },
            ]);
            let mut base = UserBuffersInputBuffer::unified_new(current_task, buffers).unwrap();
            base.advance(4).unwrap();

            // Crop to 8 unread bytes (total size = 4 bytes_read + 8 = 12):
            // 6 remaining bytes from addr1 + 2 bytes from addr2.
            let mut cropped = CroppedInputBuffer::new(&mut base, 12);
            assert_eq!(cropped.segments_count().unwrap(), 2);

            let iovecs = cropped.peek_all_segments_as_iovecs().unwrap();
            assert_eq!(iovecs.len(), 2);
            assert_eq!(iovecs[0].iov_base as usize, (addr1 + 4usize).unwrap().ptr());
            assert_eq!(iovecs[0].iov_len, 6);
            assert_eq!(iovecs[1].iov_base as usize, addr2.ptr());
            assert_eq!(iovecs[1].iov_len, 2);
            drop(iovecs);

            cropped.drain();
            assert_eq!(cropped.segments_count().unwrap(), 0);
            assert!(cropped.peek_all_segments_as_iovecs().unwrap().is_empty());
        })
        .await;
    }

    struct StatHookFileOps;
    impl FileOps for StatHookFileOps {
        fileops_impl_dataless!();
        fileops_impl_seekable!();
        fileops_impl_noop_sync!();
    }

    struct StatHookBackingOps {
        size: Arc<AtomicUsize>,
        stat_calls: Arc<AtomicUsize>,
        on_stat: Arc<dyn Fn() -> Result<(), Errno> + Send + Sync>,
    }

    impl FsNodeOps for StatHookBackingOps {
        starnix_core::vfs::fs_node_impl_not_dir!();

        fn create_file_ops(
            &self,
            _node: &starnix_core::vfs::FsNode,
            _current_task: &CurrentTask,
            _flags: OpenFlags,
        ) -> Result<Box<dyn FileOps>, Errno> {
            Ok(Box::new(StatHookFileOps))
        }

        fn fetch_and_refresh_info<'a>(
            &self,
            _node: &starnix_core::vfs::FsNode,
            _current_task: &CurrentTask,
            info: &'a starnix_sync::DynamicLockDepRwLock<FsNodeInfo>,
            _flags: starnix_core::vfs::StatxFlags,
        ) -> Result<starnix_sync::LockDepReadGuard<'a, FsNodeInfo>, Errno> {
            // Capture size before the test hook runs so concurrent rebind/ABA tests can verify
            // stale pre-rebind `st_size` values are rejected and retried.
            let observed_size = self.size.load(Ordering::SeqCst);
            self.stat_calls.fetch_add(1, Ordering::SeqCst);
            (self.on_stat)()?;
            {
                let mut guard = info.write();
                guard.size = observed_size;
            }
            Ok(info.read())
        }
    }

    fn make_stat_hook_backing_file(
        current_task: &CurrentTask,
        initial_size: usize,
        on_stat: Arc<dyn Fn() -> Result<(), Errno> + Send + Sync>,
    ) -> (FileHandle, Arc<AtomicUsize>, Arc<AtomicUsize>) {
        let size = Arc::new(AtomicUsize::new(initial_size));
        let stat_calls = Arc::new(AtomicUsize::new(0));
        let mut info = FsNodeInfo::new(mode!(IFREG, 0o644), current_task.current_fscred());
        info.size = initial_size;
        let node = starnix_core::vfs::anon_fs(current_task.kernel())
            .create_node_and_allocate_node_id(
                StatHookBackingOps {
                    size: Arc::clone(&size),
                    stat_calls: Arc::clone(&stat_calls),
                    on_stat,
                },
                info,
            );
        let file = FileObject::new_anonymous(
            current_task,
            Box::new(StatHookFileOps),
            node,
            OpenFlags::RDWR,
        );
        (file, size, stat_calls)
    }

    #[::fuchsia::test]
    async fn loop_set_capacity_stats_outside_state_lock_and_checks_lockdep() {
        assert!(UninterruptibleLock::LOCK_ID < LoopDevicesLock::LOCK_ID);
        assert!(LoopDevicesLock::LOCK_ID < LoopDeviceStateLock::LOCK_ID);
        assert!(LoopDeviceStateLock::LOCK_ID < SimpleDirectoryEntriesLock::LOCK_ID);

        spawn_kernel_and_run(async move |current_task| {
            let device = Arc::new(LoopDevice::default());
            let loop_file = open_loop_file(current_task, device.create_file_ops(), OpenFlags::RDWR);

            // Unbound loop device must return `ENXIO`.
            assert_eq!(
                loop_file.ioctl(current_task, LOOP_SET_CAPACITY, 0u64.into()),
                error!(ENXIO)
            );

            let device_for_hook = Arc::clone(&device);
            let (backing_file, backing_size, stat_calls) = make_stat_hook_backing_file(
                current_task,
                4096,
                Arc::new(move || {
                    // `LoopDeviceStateLock` must NOT be held across backing-file `stat()`, so
                    // locks ordered before `UninterruptibleLock` (such as remote filesystem
                    // pending atime updates) can be acquired without a LockDep inversion.
                    assert!(
                        device_for_hook.state.try_lock().is_some(),
                        "LoopDeviceStateLock must not be held during backing-file stat"
                    );
                    assert_lock_level::<Unlocked>();
                    let _uninterruptible = assert_lock_level::<UninterruptibleLock>();
                    Ok(())
                }),
            );

            let backing_fd =
                current_task.add_file(backing_file, FdFlags::empty()).expect("add backing fd");
            loop_file
                .ioctl(current_task, LOOP_SET_FD, (backing_fd.raw() as u64).into())
                .expect("LOOP_SET_FD");
            assert_eq!(device.size().expect("initial size"), 4096);
            assert_eq!(stat_calls.load(Ordering::SeqCst), 1);

            backing_size.store(8192, Ordering::SeqCst);
            loop_file
                .ioctl(current_task, LOOP_SET_CAPACITY, 0u64.into())
                .expect("LOOP_SET_CAPACITY");
            assert_eq!(device.size().expect("updated size"), 8192);
            assert_eq!(stat_calls.load(Ordering::SeqCst), 2);
        })
        .await;
    }

    #[::fuchsia::test]
    async fn loop_set_capacity_concurrent_mutations_reject_stale_size() {
        spawn_kernel_and_run(async move |current_task| {
            let spawner = current_task.kernel().kthreads.spawner();

            // Helper creating a backing file whose `on_stat` parks once when armed, synchronizing
            // on `(entered, resume)` barriers so another thread can mutate the loop device while
            // `LOOP_SET_CAPACITY` is unlocked in `stat()`.
            let make_parkable_backing = |initial_size: usize| {
                let armed = Arc::new(AtomicBool::new(false));
                let barriers: Arc<OnceLock<(Arc<Barrier>, Arc<Barrier>)>> =
                    Arc::new(OnceLock::new());
                let armed_clone = Arc::clone(&armed);
                let barriers_clone = Arc::clone(&barriers);
                let (file, size, stat_calls) = make_stat_hook_backing_file(
                    current_task,
                    initial_size,
                    Arc::new(move || {
                        if armed_clone.swap(false, Ordering::SeqCst) {
                            let (entered, resume) =
                                barriers_clone.get().expect("barriers installed before arming");
                            entered.wait();
                            resume.wait();
                        }
                        Ok(())
                    }),
                );
                (file, size, stat_calls, armed, barriers)
            };

            // 1. Concurrent `LOOP_CLR_FD` during `LOOP_SET_CAPACITY`: must not deadlock, must
            //    return `ENXIO`, and must not write the stale pre-clear size into `size_limit`.
            {
                let device = Arc::new(LoopDevice::default());
                let loop_file =
                    open_loop_file(current_task, device.create_file_ops(), OpenFlags::RDWR);
                let (file_a, size_a, _calls_a, armed_a, barriers_a) = make_parkable_backing(4096);
                let fd_a = current_task.add_file(file_a, FdFlags::empty()).expect("add file_a");
                loop_file
                    .ioctl(current_task, LOOP_SET_FD, (fd_a.raw() as u64).into())
                    .expect("bind file_a");
                size_a.store(8192, Ordering::SeqCst);

                let entered = Arc::new(Barrier::new(2));
                let resume = Arc::new(Barrier::new(2));
                barriers_a
                    .set((Arc::clone(&entered), Arc::clone(&resume)))
                    .expect("install barriers");
                armed_a.store(true, Ordering::SeqCst);

                let loop_for_worker = loop_file.clone();
                let (worker_done, worker_req) = SpawnRequestBuilder::new()
                    .with_sync_closure(move |worker_task: &CurrentTask| {
                        entered.wait();
                        loop_for_worker
                            .ioctl(worker_task, LOOP_CLR_FD, 0u64.into())
                            .expect("concurrent LOOP_CLR_FD");
                        resume.wait();
                    })
                    .build_with_sync_result();
                spawner.spawn_from_request(worker_req);

                assert_eq!(
                    loop_file.ioctl(current_task, LOOP_SET_CAPACITY, 0u64.into()),
                    error!(ENXIO)
                );
                worker_done().expect("worker joined");
                assert_eq!(device.size().expect("cleared size"), 0);
            }

            // 2. Concurrent `LOOP_CHANGE_FD` during `LOOP_SET_CAPACITY`: must reject `file_a`'s
            //    stale `st_size`, retry `stat()` on `file_b`, and install `file_b`'s size.
            {
                let device = Arc::new(LoopDevice::default());
                let loop_file =
                    open_loop_file(current_task, device.create_file_ops(), OpenFlags::RDWR);
                let (file_a, size_a, _calls_a, armed_a, barriers_a) = make_parkable_backing(4096);
                let (file_b, _size_b, calls_b, _armed_b, _barriers_b) =
                    make_parkable_backing(12288);
                let fd_a = current_task.add_file(file_a, FdFlags::empty()).expect("add file_a");
                configure_loop(current_task, &loop_file, fd_a, LO_FLAGS_READ_ONLY, 4096)
                    .expect("configure RO loop");
                size_a.store(8192, Ordering::SeqCst);

                let entered = Arc::new(Barrier::new(2));
                let resume = Arc::new(Barrier::new(2));
                barriers_a
                    .set((Arc::clone(&entered), Arc::clone(&resume)))
                    .expect("install barriers");
                armed_a.store(true, Ordering::SeqCst);

                let loop_for_worker = loop_file.clone();
                let file_b_for_worker = file_b.clone();
                let (worker_done, worker_req) = SpawnRequestBuilder::new()
                    .with_sync_closure(move |worker_task: &CurrentTask| {
                        entered.wait();
                        let fd_b = worker_task
                            .add_file(file_b_for_worker, FdFlags::empty())
                            .expect("add file_b");
                        loop_for_worker
                            .ioctl(worker_task, LOOP_CHANGE_FD, (fd_b.raw() as u64).into())
                            .expect("concurrent LOOP_CHANGE_FD");
                        resume.wait();
                    })
                    .build_with_sync_result();
                spawner.spawn_from_request(worker_req);

                loop_file
                    .ioctl(current_task, LOOP_SET_CAPACITY, 0u64.into())
                    .expect("LOOP_SET_CAPACITY retries onto file_b");
                worker_done().expect("worker joined");
                assert_eq!(device.size().expect("updated size from file_b"), 12288);
                assert_eq!(calls_b.load(Ordering::SeqCst), 1);
            }

            // 3. Concurrent `LOOP_CLR_FD` + `LOOP_SET_FD` ABA rebind to the same `FileHandle`:
            //    `backing_generation` must detect the rebind, reject the stale `8192` stat, and
            //    retry to install the post-rebind `16384` size.
            {
                let device = Arc::new(LoopDevice::default());
                let loop_file =
                    open_loop_file(current_task, device.create_file_ops(), OpenFlags::RDWR);
                let (file_a, size_a, calls_a, armed_a, barriers_a) = make_parkable_backing(4096);
                let fd_a =
                    current_task.add_file(file_a.clone(), FdFlags::empty()).expect("add file_a");
                loop_file
                    .ioctl(current_task, LOOP_SET_FD, (fd_a.raw() as u64).into())
                    .expect("bind file_a");
                size_a.store(8192, Ordering::SeqCst);

                let entered = Arc::new(Barrier::new(2));
                let resume = Arc::new(Barrier::new(2));
                barriers_a
                    .set((Arc::clone(&entered), Arc::clone(&resume)))
                    .expect("install barriers");
                armed_a.store(true, Ordering::SeqCst);

                let loop_for_worker = loop_file.clone();
                let file_a_for_worker = file_a.clone();
                let size_a_for_worker = Arc::clone(&size_a);
                let (worker_done, worker_req) = SpawnRequestBuilder::new()
                    .with_sync_closure(move |worker_task: &CurrentTask| {
                        entered.wait();
                        loop_for_worker
                            .ioctl(worker_task, LOOP_CLR_FD, 0u64.into())
                            .expect("concurrent LOOP_CLR_FD");
                        size_a_for_worker.store(16384, Ordering::SeqCst);
                        let worker_fd_a = worker_task
                            .add_file(file_a_for_worker, FdFlags::empty())
                            .expect("add same file_a");
                        loop_for_worker
                            .ioctl(worker_task, LOOP_SET_FD, (worker_fd_a.raw() as u64).into())
                            .expect("concurrent LOOP_SET_FD rebind");
                        resume.wait();
                    })
                    .build_with_sync_result();
                spawner.spawn_from_request(worker_req);

                loop_file
                    .ioctl(current_task, LOOP_SET_CAPACITY, 0u64.into())
                    .expect("LOOP_SET_CAPACITY retries after ABA rebind");
                worker_done().expect("worker joined");
                assert_eq!(device.size().expect("post-rebind size"), 16384);
                // 1 initial bind + 1 stale attempt + 1 rebind stat + 1 retry stat = 4.
                assert_eq!(calls_a.load(Ordering::SeqCst), 4);
            }

            // 4. Concurrent `LOOP_SET_CAPACITY` resize while another `LOOP_SET_CAPACITY` is parked
            //    in `stat()` with a stale `8192` size: `update_size_limit` must increment
            //    `backing_generation` so the slower call rejects stale `8192`, retries `stat()`,
            //    and preserves the newer `16384` size.
            {
                let device = Arc::new(LoopDevice::default());
                let loop_file =
                    open_loop_file(current_task, device.create_file_ops(), OpenFlags::RDWR);
                let (file_a, size_a, calls_a, armed_a, barriers_a) = make_parkable_backing(4096);
                let fd_a = current_task.add_file(file_a, FdFlags::empty()).expect("add file_a");
                loop_file
                    .ioctl(current_task, LOOP_SET_FD, (fd_a.raw() as u64).into())
                    .expect("bind file_a");
                size_a.store(8192, Ordering::SeqCst);

                let entered = Arc::new(Barrier::new(2));
                let resume = Arc::new(Barrier::new(2));
                barriers_a
                    .set((Arc::clone(&entered), Arc::clone(&resume)))
                    .expect("install barriers");
                armed_a.store(true, Ordering::SeqCst);

                let loop_for_worker = loop_file.clone();
                let size_a_for_worker = Arc::clone(&size_a);
                let (worker_done, worker_req) = SpawnRequestBuilder::new()
                    .with_sync_closure(move |worker_task: &CurrentTask| {
                        entered.wait();
                        size_a_for_worker.store(16384, Ordering::SeqCst);
                        loop_for_worker
                            .ioctl(worker_task, LOOP_SET_CAPACITY, 0u64.into())
                            .expect("concurrent LOOP_SET_CAPACITY");
                        resume.wait();
                    })
                    .build_with_sync_result();
                spawner.spawn_from_request(worker_req);

                loop_file
                    .ioctl(current_task, LOOP_SET_CAPACITY, 0u64.into())
                    .expect("slower LOOP_SET_CAPACITY retries after concurrent resize");
                worker_done().expect("worker joined");
                assert_eq!(device.size().expect("newer size preserved"), 16384);
                // 1 initial bind + 1 stale parked stat + 1 worker resize stat + 1 retry stat = 4.
                assert_eq!(calls_a.load(Ordering::SeqCst), 4);
            }

            // 5. Concurrent `LOOP_SET_STATUS64` while `LOOP_SET_CAPACITY` is parked in `stat()`
            //    with a stale pre-resize `8192` size while the backing file shrinks to `4096`:
            //    `set_info` must increment `backing_generation` so the parked call rejects stale
            //    `8192`, retries `stat()`, and never overwrites the post-resize size with `8192`.
            {
                let device = Arc::new(LoopDevice::default());
                let loop_file =
                    open_loop_file(current_task, device.create_file_ops(), OpenFlags::RDWR);
                let (file_a, size_a, calls_a, armed_a, barriers_a) = make_parkable_backing(4096);
                let fd_a = current_task.add_file(file_a, FdFlags::empty()).expect("add file_a");
                loop_file
                    .ioctl(current_task, LOOP_SET_FD, (fd_a.raw() as u64).into())
                    .expect("bind file_a");
                size_a.store(8192, Ordering::SeqCst);

                let entered = Arc::new(Barrier::new(2));
                let resume = Arc::new(Barrier::new(2));
                barriers_a
                    .set((Arc::clone(&entered), Arc::clone(&resume)))
                    .expect("install barriers");
                armed_a.store(true, Ordering::SeqCst);

                // Run `LOOP_SET_CAPACITY` on the worker kthread so `current_task` (which owns a
                // user address space) can invoke `LOOP_SET_STATUS64` while the worker is parked.
                let loop_for_worker = loop_file.clone();
                let (worker_done, worker_req) = SpawnRequestBuilder::new()
                    .with_sync_closure(move |worker_task: &CurrentTask| {
                        loop_for_worker
                            .ioctl(worker_task, LOOP_SET_CAPACITY, 0u64.into())
                            .expect("parked LOOP_SET_CAPACITY retries after LOOP_SET_STATUS64");
                    })
                    .build_with_sync_result();
                spawner.spawn_from_request(worker_req);

                entered.wait();
                size_a.store(4096, Ordering::SeqCst);
                let info_addr = map_object_anywhere(
                    current_task,
                    &uapi::loop_info64 { lo_sizelimit: 4096, ..Default::default() },
                );
                loop_file
                    .ioctl(current_task, LOOP_SET_STATUS64, info_addr.into())
                    .expect("concurrent LOOP_SET_STATUS64");
                resume.wait();

                worker_done().expect("worker joined");
                assert_eq!(device.size().expect("post-status64 size"), 4096);
                // 1 initial bind + 1 stale parked stat + 1 retry stat after set_info = 3.
                assert_eq!(calls_a.load(Ordering::SeqCst), 3);
            }
        })
        .await;
    }

    #[::fuchsia::test]
    async fn loop_set_capacity_stat_errors_respect_generation() {
        spawn_kernel_and_run(async move |current_task| {
            let spawner = current_task.kernel().kthreads.spawner();

            // Helper creating a backing file whose `on_stat` parks once when armed and optionally
            // returns `EIO` when `fail_next` is armed.
            let make_failing_parkable_backing = |initial_size: usize| {
                let armed = Arc::new(AtomicBool::new(false));
                let fail_next = Arc::new(AtomicBool::new(false));
                let barriers: Arc<OnceLock<(Arc<Barrier>, Arc<Barrier>)>> =
                    Arc::new(OnceLock::new());
                let armed_clone = Arc::clone(&armed);
                let fail_clone = Arc::clone(&fail_next);
                let barriers_clone = Arc::clone(&barriers);
                let (file, size, stat_calls) = make_stat_hook_backing_file(
                    current_task,
                    initial_size,
                    Arc::new(move || {
                        if armed_clone.swap(false, Ordering::SeqCst) {
                            let (entered, resume) =
                                barriers_clone.get().expect("barriers installed before arming");
                            entered.wait();
                            resume.wait();
                        }
                        if fail_clone.swap(false, Ordering::SeqCst) {
                            return error!(EIO);
                        }
                        Ok(())
                    }),
                );
                (file, size, stat_calls, armed, fail_next, barriers)
            };

            // 1. Concurrent `LOOP_CLR_FD` detaches `backing_file` while unlocked `stat()` fails
            //    with `EIO`: must return `ENXIO` rather than the detached file's stale error.
            {
                let device = Arc::new(LoopDevice::default());
                let loop_file =
                    open_loop_file(current_task, device.create_file_ops(), OpenFlags::RDWR);
                let (file_a, _size_a, _calls_a, armed_a, fail_a, barriers_a) =
                    make_failing_parkable_backing(4096);
                let fd_a = current_task.add_file(file_a, FdFlags::empty()).expect("add file_a");
                loop_file
                    .ioctl(current_task, LOOP_SET_FD, (fd_a.raw() as u64).into())
                    .expect("bind file_a");

                let entered = Arc::new(Barrier::new(2));
                let resume = Arc::new(Barrier::new(2));
                barriers_a
                    .set((Arc::clone(&entered), Arc::clone(&resume)))
                    .expect("install barriers");
                armed_a.store(true, Ordering::SeqCst);
                fail_a.store(true, Ordering::SeqCst);

                let loop_for_worker = loop_file.clone();
                let (worker_done, worker_req) = SpawnRequestBuilder::new()
                    .with_sync_closure(move |worker_task: &CurrentTask| {
                        entered.wait();
                        loop_for_worker
                            .ioctl(worker_task, LOOP_CLR_FD, 0u64.into())
                            .expect("concurrent LOOP_CLR_FD");
                        resume.wait();
                    })
                    .build_with_sync_result();
                spawner.spawn_from_request(worker_req);

                assert_eq!(
                    loop_file.ioctl(current_task, LOOP_SET_CAPACITY, 0u64.into()),
                    error!(ENXIO)
                );
                worker_done().expect("worker joined");
                assert_eq!(device.size().expect("cleared size"), 0);
            }

            // 2. Concurrent `LOOP_CHANGE_FD` swaps to a healthy `file_b` while `file_a`'s unlocked
            //    `stat()` fails with `EIO`: must retry on `file_b` and install `file_b`'s size.
            {
                let device = Arc::new(LoopDevice::default());
                let loop_file =
                    open_loop_file(current_task, device.create_file_ops(), OpenFlags::RDWR);
                let (file_a, _size_a, _calls_a, armed_a, fail_a, barriers_a) =
                    make_failing_parkable_backing(4096);
                let (file_b, _size_b, calls_b, _armed_b, _fail_b, _barriers_b) =
                    make_failing_parkable_backing(12288);
                let fd_a = current_task.add_file(file_a, FdFlags::empty()).expect("add file_a");
                configure_loop(current_task, &loop_file, fd_a, LO_FLAGS_READ_ONLY, 4096)
                    .expect("configure RO loop");

                let entered = Arc::new(Barrier::new(2));
                let resume = Arc::new(Barrier::new(2));
                barriers_a
                    .set((Arc::clone(&entered), Arc::clone(&resume)))
                    .expect("install barriers");
                armed_a.store(true, Ordering::SeqCst);
                fail_a.store(true, Ordering::SeqCst);

                let loop_for_worker = loop_file.clone();
                let file_b_for_worker = file_b.clone();
                let (worker_done, worker_req) = SpawnRequestBuilder::new()
                    .with_sync_closure(move |worker_task: &CurrentTask| {
                        entered.wait();
                        let fd_b = worker_task
                            .add_file(file_b_for_worker, FdFlags::empty())
                            .expect("add file_b");
                        loop_for_worker
                            .ioctl(worker_task, LOOP_CHANGE_FD, (fd_b.raw() as u64).into())
                            .expect("concurrent LOOP_CHANGE_FD");
                        resume.wait();
                    })
                    .build_with_sync_result();
                spawner.spawn_from_request(worker_req);

                loop_file
                    .ioctl(current_task, LOOP_SET_CAPACITY, 0u64.into())
                    .expect("LOOP_SET_CAPACITY retries onto file_b after stale EIO");
                worker_done().expect("worker joined");
                assert_eq!(device.size().expect("updated size from file_b"), 12288);
                assert_eq!(calls_b.load(Ordering::SeqCst), 1);
            }

            // 3. Failing `stat()` with no concurrent generation change propagates `EIO` and leaves
            //    `size_limit` unchanged without retrying.
            {
                let device = Arc::new(LoopDevice::default());
                let loop_file =
                    open_loop_file(current_task, device.create_file_ops(), OpenFlags::RDWR);
                let (file_a, size_a, calls_a, _armed_a, fail_a, _barriers_a) =
                    make_failing_parkable_backing(4096);
                let fd_a = current_task.add_file(file_a, FdFlags::empty()).expect("add file_a");
                loop_file
                    .ioctl(current_task, LOOP_SET_FD, (fd_a.raw() as u64).into())
                    .expect("bind file_a");
                size_a.store(8192, Ordering::SeqCst);
                fail_a.store(true, Ordering::SeqCst);

                assert_eq!(
                    loop_file.ioctl(current_task, LOOP_SET_CAPACITY, 0u64.into()),
                    error!(EIO)
                );
                assert_eq!(device.size().expect("size unchanged after EIO"), 4096);
                // 1 initial bind + 1 failing stat (no retry when generation did not change).
                assert_eq!(calls_a.load(Ordering::SeqCst), 2);
            }
        })
        .await;
    }
}
