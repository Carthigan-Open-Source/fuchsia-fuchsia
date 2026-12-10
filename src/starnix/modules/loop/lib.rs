// Copyright 2023 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

#![recursion_limit = "256"]

use bitflags::bitflags;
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
    Buffer, FdNumber, FileHandle, FileObject, FileOps, FileToken, FsNodeOps, FsString,
    InputBufferCallback, NamespaceNode, PeekBufferSegmentsCallback, fileops_impl_dataless,
    fileops_impl_noop_sync, fileops_impl_seekable, fileops_impl_seekless,
};
use starnix_ext::map_ext::EntryExt;
use starnix_logging::track_stub;
use starnix_sync::{LockDepMutex, LoopDeviceStateLock, LoopDevicesLock, allow_subclass};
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
use std::collections::btree_map::{BTreeMap, Entry};
use std::sync::{Arc, Weak};
use zx::VmoChildOptions;

// See LOOP_SET_BLOCK_SIZE in <https://man7.org/linux/man-pages/man4/loop.4.html>.
const MIN_BLOCK_SIZE: u32 = 512;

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
    backing_file: Option<FileHandle>,
    block_size: u32,
    k_device: Option<Device>,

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
            backing_file: Default::default(),
            block_size: MIN_BLOCK_SIZE,
            k_device: Default::default(),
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
    fn check_bound(&self) -> Result<(), Errno> {
        if self.backing_file.is_none() { error!(ENXIO) } else { Ok(()) }
    }

    fn set_backing_file(
        &mut self,
        current_task: &CurrentTask,
        device: &Arc<LoopDevice>,
        backing_file: FileHandle,
    ) -> Result<(), Errno> {
        if self.backing_file.is_some() {
            return error!(EBUSY);
        }
        let backing_stat = backing_file.node().stat(current_task)?;
        self.backing_file = Some(backing_file);
        self.size_limit = backing_stat.st_size as u64;
        if let Some(sysfs_dir) = self.k_device.as_ref().and_then(Device::dir) {
            let device_weak = Arc::downgrade(device);
            sysfs_dir.edit(&get_sysfs(current_task.kernel()), |dir| {
                dir.subdir("loop", 0o755, |dir| {
                    dir.entry(
                        "backing_file",
                        LoopDeviceBackingFile::new_node(device_weak),
                        mode!(IFREG, 0o644),
                    );
                });
            });
        }
        Ok(())
    }

    fn set_info(&mut self, info: &uapi::loop_info64) {
        let encrypt_key_size = info.lo_encrypt_key_size.clamp(0, LO_KEY_SIZE);
        self.offset = info.lo_offset;
        self.size_limit = info.lo_sizelimit;
        self.flags = LoopDeviceFlags::from_bits_truncate(info.lo_flags);
        self.encrypt_type = info.lo_encrypt_type;
        self.encrypt_key = info.lo_encrypt_key[0..(encrypt_key_size as usize)].to_owned();
        self.init = info.lo_init;
    }

    fn update_size_limit(&mut self, current_task: &CurrentTask) -> Result<(), Errno> {
        if let Some(backing_file) = &self.backing_file {
            let backing_stat = backing_file.node().stat(current_task)?;
            self.size_limit = backing_stat.st_size as u64;
        }
        Ok(())
    }

    fn set_k_device(&mut self, k_device: Device) {
        self.k_device = Some(k_device);
    }

    fn clear(&mut self) {
        if let Some(sysfs_dir) = self.k_device.as_ref().and_then(Device::dir) {
            sysfs_dir.remove(b"loop".into());
        }
        *self = Self { k_device: self.k_device.take(), ..Default::default() };
    }
}

#[derive(Debug, Default)]
struct LoopDevice {
    number: u32,
    state: LockDepMutex<LoopDeviceState, LoopDeviceStateLock>,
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
            .state
            .lock()
            .backing_file
            .as_ref()
            .ok_or_else(|| errno!(EINVAL))
            .map(|file| file.name.to_passive().path(&current_task.fs()))?;
        path.push(b'\n');
        Ok(Cow::Owned(path.into()))
    }
}

impl LoopDevice {
    fn new<'a>(kernel: &Kernel, minor: u32) -> Result<Arc<Self>, Errno> {
        let registry = &kernel.device_registry;
        let loop_device_name = FsString::from(format!("loop{minor}"));
        let block_class = registry.objects.block_class();
        let device = Arc::new(Self { number: minor, state: Default::default() });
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
        self.state.lock().backing_file.clone()
    }

    fn is_bound(&self) -> bool {
        self.state.lock().backing_file.is_some()
    }

    fn offset_for_backing_file(&self, offset: usize) -> usize {
        self.state.lock().offset.saturating_add(offset as u64) as usize
    }

    /// Validates that if `backing_file` is a loop device, its backing chain is bound and does not
    /// cycle through `self`.
    ///
    /// Must be called without holding `self.state` so that inspecting `LoopDevice::state` along
    /// the backing chain does not violate lock ordering or self-deadlock.
    fn validate_backing_file(self: &Arc<Self>, backing_file: &FileHandle) -> Result<(), Errno> {
        let mut current_file = Cow::Borrowed(backing_file);
        while let Some(loop_file) = current_file.downcast_file::<LoopDeviceFile>() {
            if Arc::ptr_eq(&loop_file.device, self) {
                return error!(EBADF);
            }
            let next_backing = loop_file.device.backing_file().ok_or_else(|| errno!(EINVAL))?;
            current_file = Cow::Owned(next_backing);
        }
        Ok(())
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

struct LoopDeviceFile {
    device: Arc<LoopDevice>,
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
        if let Some(backing_file) = self.device.backing_file() {
            backing_file.read_at(current_task, self.device.offset_for_backing_file(offset), data)
        } else {
            Ok(0)
        }
    }

    fn write(
        &self,
        _file: &FileObject,
        current_task: &CurrentTask,
        offset: usize,
        data: &mut dyn InputBuffer,
    ) -> Result<usize, Errno> {
        if let Some(backing_file) = self.device.backing_file() {
            let limit = self.device.state.lock().size_limit as usize;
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
            let backing_offset = self.device.offset_for_backing_file(offset);
            // Safe because LoopDevice::validate_backing_file ensures the loop backing chain is
            // acyclic.
            let _token = allow_subclass();
            let r = backing_file.write_at(current_task, backing_offset, data);
            r
        } else {
            error!(ENOSPC)
        }
    }

    fn supports_shared_mmap_write_upgrade(&self) -> bool {
        self.device.backing_file().is_some_and(|f| f.supports_shared_mmap_write_upgrade())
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
            let backing_file = state.backing_file.clone().ok_or_else(|| errno!(EBADF))?;
            let configured_size_limit = match state.size_limit {
                // If the size limit is 0, use all available bytes from the backing file.
                0 => None,
                n => Some(n),
            };
            (backing_file, state.offset, configured_size_limit)
        };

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
        let backing_file = self.device.backing_file().ok_or_else(|| errno!(EBADF))?;
        let configured_offset = self.device.state.lock().offset;
        backing_file.get_file_token(current_task)?.add_offset(configured_offset)
    }

    fn sync(&self, _file: &FileObject, current_task: &CurrentTask) -> Result<(), Errno> {
        if let Some(f) = self.device.backing_file() { f.sync(current_task) } else { Ok(()) }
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
                state.check_bound()?;
                let size = state.size_limit / (state.block_size as u64);
                std::mem::drop(state);
                current_task.write_object(user_size, &size)?;
                Ok(SUCCESS)
            }
            BLKGETSIZE64 => {
                let user_size = UserRef::<u64>::from(arg);
                let state = self.device.state.lock();
                state.check_bound()?;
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
                self.device.validate_backing_file(&backing_file)?;
                let mut state = self.device.state.lock();
                state.set_backing_file(current_task, &self.device, backing_file)?;
                Ok(SUCCESS)
            }
            LOOP_CLR_FD => {
                let mut state = self.device.state.lock();
                state.check_bound()?;
                state.clear();
                Ok(SUCCESS)
            }
            LOOP_SET_STATUS => {
                let modifiable_flags = LoopDeviceFlags::AUTOCLEAR | LoopDeviceFlags::PARTSCAN;

                let user_info = UserRef::<uapi::loop_info>::from(arg);
                let info = current_task.read_object(user_info)?;
                let flags = LoopDeviceFlags::from_bits_truncate(info.lo_flags as u32);
                let encrypt_key_size = info.lo_encrypt_key_size.clamp(0, LO_KEY_SIZE as i32);
                let mut state = self.device.state.lock();
                state.check_bound()?;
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
                state.check_bound()?;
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
                let _devices_lock = registry.devices.lock();
                self.device.validate_backing_file(&backing_file)?;
                let mut state = self.device.state.lock();
                if let Some(_existing_file) = &state.backing_file {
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
                    state.backing_file = Some(backing_file);
                    Ok(SUCCESS)
                } else {
                    error!(EINVAL)
                }
            }
            LOOP_SET_CAPACITY => {
                let mut state = self.device.state.lock();
                state.check_bound()?;
                state.update_size_limit(current_task)?;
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
                state.check_bound()?;
                state.block_size = block_size;
                Ok(SUCCESS)
            }
            LOOP_CONFIGURE => {
                let user_config = UserRef::<uapi::loop_config>::from(arg);
                let config = current_task.read_object(user_config)?;
                let fd = FdNumber::from_raw(config.fd as i32);
                check_block_size(config.block_size)?;
                let backing_file = if let Ok(backing_file) = current_task.files().get(fd) {
                    self.device.validate_backing_file(&backing_file)?;
                    Some(backing_file)
                } else {
                    None
                };
                let mut state = self.device.state.lock();
                if let Some(backing_file) = backing_file {
                    state.set_backing_file(current_task, &self.device, backing_file)?;
                }
                state.block_size = config.block_size;
                state.set_info(&config.info);
                std::mem::drop(state);
                Ok(SUCCESS)
            }
            LOOP_SET_STATUS64 => {
                let user_info = UserRef::<uapi::loop_info64>::from(arg);
                let info = current_task.read_object(user_info)?;
                let mut state = self.device.state.lock();
                state.check_bound()?;
                state.set_info(&info);
                std::mem::drop(state);
                Ok(SUCCESS)
            }
            LOOP_GET_STATUS64 => {
                let user_info = UserRef::<uapi::loop_info64>::from(arg);
                let node = file.node();
                let rdev = node.info().rdev;
                let state = self.device.state.lock();
                state.check_bound()?;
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
                    if state.backing_file.is_some() {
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
    use starnix_core::mm::syscalls::do_mmap;
    use starnix_core::testing::*;
    use starnix_core::vfs::buffers::*;
    use starnix_core::vfs::pseudo::dynamic_file::{DynamicFile, DynamicFileBuf, DynamicFileSource};
    use starnix_core::vfs::{FdFlags, FdNumber, FsNodeOps, MemoryRegularFile, new_memfd};
    use starnix_uapi::seal_flags::SealFlags;
    use starnix_uapi::user_address::UserAddress;
    use starnix_uapi::{MAP_SHARED, PROT_EXEC, PROT_NONE, PROT_READ, PROT_WRITE};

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

    fn bind_simple_loop_device(
        current_task: &CurrentTask,
        backing_file: FileHandle,
        open_flags: OpenFlags,
    ) -> FileHandle {
        let backing_fd = current_task.add_file(backing_file, FdFlags::empty()).unwrap();

        let loop_file = anon_test_file(
            &current_task,
            Box::new(LoopDeviceFile { device: Arc::new(LoopDevice::default()) }),
            open_flags,
        );

        let config_addr = map_object_anywhere(
            &current_task,
            &uapi::loop_config {
                block_size: MIN_BLOCK_SIZE,
                fd: backing_fd.raw() as u32,
                ..Default::default()
            },
        );
        loop_file.ioctl(&current_task, LOOP_CONFIGURE, config_addr.into()).unwrap();

        loop_file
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
                .insert(minor, Arc::new(LoopDevice { number: minor, state: Default::default() }));

            assert_eq!(registry.remove(current_task, minor), error!(EINVAL));
            assert!(registry.get(minor).is_ok());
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
}
