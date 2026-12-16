// Copyright 2023 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

#![recursion_limit = "256"]

use linux_uapi::{
    ASHMEM_GET_NAME, ASHMEM_GET_PIN_STATUS, ASHMEM_GET_PROT_MASK, ASHMEM_GET_SIZE,
    ASHMEM_IS_PINNED, ASHMEM_IS_UNPINNED, ASHMEM_NOT_PURGED, ASHMEM_PIN, ASHMEM_PURGE_ALL_CACHES,
    ASHMEM_SET_NAME, ASHMEM_SET_PROT_MASK, ASHMEM_SET_SIZE, ASHMEM_UNPIN, ASHMEM_WAS_PURGED,
};
use range_map::RangeMap;
use starnix_core::device::DeviceOps;
use starnix_core::mm::memory::{MemoryObject, ShmemRegistry};
use starnix_core::mm::{
    DesiredAddress, MappingName, MappingOptions, MemoryAccessor, MemoryAccessorExt, PAGE_SIZE,
    ProtectionFlags, VMEX_RESOURCE,
};
use starnix_core::task::{CurrentTask, Kernel};
use starnix_core::vfs::{
    FileObject, FileOps, InputBuffer, NamespaceNode, OutputBuffer, SeekTarget, default_seek,
    fileops_impl_noop_sync,
};
use starnix_lifecycle::AtomicCounter;
use starnix_sync::{AshmemStateLock, LockDepMutex};
use starnix_syscalls::{SUCCESS, SyscallArg, SyscallResult};
use starnix_uapi::errors::Errno;
use starnix_uapi::math::round_up_to_increment;
use starnix_uapi::open_flags::OpenFlags;
use starnix_uapi::personality::PersonalityFlags;
use starnix_uapi::user_address::{UserAddress, UserCString, UserRef};
use starnix_uapi::{
    ASHMEM_NAME_DEF, ASHMEM_NAME_LEN, ashmem_pin, device_id, errno, error, off_t, uapi,
};
use std::ffi::CString;
use std::sync::Arc;

/// Initializes the ashmem device.
pub fn ashmem_device_init(kernel: &Kernel) {
    let registry = &kernel.device_registry;

    registry.add_misc_device(kernel, "ashmem".into(), AshmemDevice::new()).expect("can add ashmem");
}

#[derive(Clone)]
pub struct AshmemDevice {
    pub next_id: Arc<AtomicCounter<u32>>,
}

pub struct Ashmem {
    state: LockDepMutex<AshmemState, AshmemStateLock>,
}

struct AshmemState {
    memory: Option<Arc<MemoryObject>>,
    size: usize,
    name: CString,
    prot_flags: ProtectionFlags,
    unpinned: RangeMap<u32, bool>,
    id: u32,
    is_mapped: bool,
    is_shared_mapped: bool,
    /// Counts of `mmap()` calls that passed validation and are calling into the memory manager
    /// without holding the state lock. Size and name must not change while any `mmap()` is in
    /// progress, and speculative `memory` is only cleared if no shared mapping exists or is in
    /// progress.
    private_mmaps_in_progress: usize,
    shared_mmaps_in_progress: usize,
}

impl AshmemState {
    fn create_memory(&self, current_task: &CurrentTask) -> Result<Arc<MemoryObject>, Errno> {
        // Round up to page boundary
        let size_paged_aligned = round_up_to_increment(self.size, *PAGE_SIZE as usize)?;
        let vmo = zx::Vmo::create(size_paged_aligned as u64)
            .map_err(|_| errno!(ENOMEM))?
            // The region may be mapped with `PROT_EXEC`, which the protection mask allows
            // by default.
            .replace_as_executable(&VMEX_RESOURCE)
            .map_err(|_| errno!(ENOMEM))?;
        let memory = MemoryObject::from(vmo).with_zx_name(b"starnix:ashmem");
        let memory = current_task.kernel().expando.get::<ShmemRegistry>().register_memory(memory);
        Ok(Arc::new(memory))
    }

    /// Returns whether the region is mapped, or is in the process of being mapped by a concurrent
    /// `mmap()` call.
    fn is_mapped_or_mapping(&self) -> bool {
        self.is_mapped || self.private_mmaps_in_progress > 0 || self.shared_mmaps_in_progress > 0
    }
}

impl AshmemDevice {
    pub fn new() -> AshmemDevice {
        AshmemDevice { next_id: Arc::new(AtomicCounter::new(1)) }
    }
}

impl DeviceOps for AshmemDevice {
    fn open(
        &self,
        _current_task: &CurrentTask,
        _id: device_id::DeviceId,
        _node: &NamespaceNode,
        _flags: OpenFlags,
    ) -> Result<Box<dyn FileOps>, Errno> {
        let ashmem = Ashmem::new(self.next_id.next());
        Ok(Box::new(ashmem))
    }
}

impl Ashmem {
    fn new(id: u32) -> Ashmem {
        let state = AshmemState {
            memory: None,
            size: 0,
            name: ASHMEM_NAME_DEF.to_owned(),
            prot_flags: ProtectionFlags::ACCESS_FLAGS,
            unpinned: RangeMap::<u32, bool>::default(),
            id: id,
            is_mapped: false,
            is_shared_mapped: false,
            private_mmaps_in_progress: 0,
            shared_mmaps_in_progress: 0,
        };

        Ashmem { state: state.into() }
    }
}

impl FileOps for Ashmem {
    fileops_impl_noop_sync!();

    fn is_seekable(&self) -> bool {
        true
    }

    fn seek(
        &self,
        _file: &FileObject,
        _current_task: &CurrentTask,
        current_offset: off_t,
        target: SeekTarget,
    ) -> Result<off_t, Errno> {
        let eof_offset = {
            let state = self.state.lock();
            if !state.is_mapped {
                return error!(EBADF);
            }
            state.size
        };
        default_seek(current_offset, target, || Ok(eof_offset.try_into().unwrap()))
    }

    fn read(
        &self,
        _file: &FileObject,
        _current_task: &CurrentTask,
        offset: usize,
        data: &mut dyn OutputBuffer,
    ) -> Result<usize, Errno> {
        let (memory, file_length) = {
            let state = self.state.lock();
            if !state.is_mapped {
                return error!(EBADF);
            }
            (state.memory.clone(), state.size)
        };
        if offset >= file_length {
            return Ok(0);
        }
        let to_read = std::cmp::min(data.available(), file_length - offset);
        if to_read == 0 {
            return Ok(0);
        }
        let Some(memory) = memory else {
            // Write zeros from a fixed page rather than `write_each()`, which allocates a buffer
            // sized to the caller's iovec rather than `to_read`.
            const ZEROS: [u8; 4096] = [0; 4096];
            let mut remaining = to_read;
            while remaining > 0 {
                let count = remaining.min(ZEROS.len());
                data.write_all(&ZEROS[..count])?;
                remaining -= count;
            }
            return Ok(to_read);
        };
        let buf = memory.read_to_vec(offset as u64, to_read as u64).map_err(|_| errno!(EIO))?;
        data.write_all(&buf[..])?;
        Ok(to_read)
    }

    fn write(
        &self,
        _file: &FileObject,
        _current_task: &CurrentTask,
        _offset: usize,
        _data: &mut dyn InputBuffer,
    ) -> Result<usize, Errno> {
        error!(EINVAL)
    }

    fn mmap(
        &self,
        file: &FileObject,
        current_task: &CurrentTask,
        addr: DesiredAddress,
        memory_offset: u64,
        length: usize,
        prot_flags: ProtectionFlags,
        mut mapping_options: MappingOptions,
    ) -> Result<UserAddress, Errno> {
        let is_shared = mapping_options.contains(MappingOptions::SHARED);

        // Validate the request and reserve the region with the state lock held, then release the
        // lock before calling into the memory manager: mapping over existing mappings (e.g. with
        // `MAP_FIXED`) drops them, which can acquire other locks or block (e.g. when dropping the
        // mapping of an `AioContext`).
        let (name, shared_memory, allow_write, allow_exec) = {
            let mut state = self.state.lock();
            let size_paged_aligned = round_up_to_increment(state.size, *PAGE_SIZE as usize)?;

            // Filter protections
            if !state.prot_flags.contains(prot_flags) {
                return error!(EINVAL);
            }
            // Filter size
            if size_paged_aligned < length {
                return error!(EINVAL);
            }

            if size_paged_aligned == 0 {
                return error!(EINVAL);
            }

            let allow_read = state.prot_flags.contains(ProtectionFlags::READ);
            let allow_write = state.prot_flags.contains(ProtectionFlags::WRITE)
                && (!is_shared || file.can_write());
            let allow_exec = state.prot_flags.contains(ProtectionFlags::EXEC) && file.can_exec();

            if !allow_read {
                // Retain `zx::Rights::READ` on the VMO handle because Zircon requires it for
                // writable or executable mappings, and enforce `!VM_MAYREAD` via
                // `MappingOptions::NO_MAY_READ`.
                mapping_options |= MappingOptions::NO_MAY_READ;
            }

            if memory_offset % *PAGE_SIZE != 0 {
                return error!(EINVAL);
            }
            let mapping_size =
                round_up_to_increment(length, *PAGE_SIZE as usize).map_err(|_| errno!(ENOMEM))?;
            memory_offset.checked_add(mapping_size as u64).ok_or_else(|| errno!(ENOMEM))?;

            let shared_memory = if is_shared {
                // Concurrent `MAP_SHARED` calls must map the same memory, so store it before
                // releasing the lock. It is discarded below if no shared mapping succeeds.
                let memory = match &state.memory {
                    Some(memory) => memory.clone(),
                    None => {
                        let memory = state.create_memory(current_task)?;
                        state.memory = Some(memory.clone());
                        memory
                    }
                };
                state.shared_mmaps_in_progress += 1;
                Some(memory)
            } else {
                // On Linux, `MAP_PRIVATE` ashmem mappings are always anonymous and zero-filled,
                // regardless of whether `state.memory` already exists, avoiding an ashmem VMO
                // pair. Preserve `!PROT_READ` / `!PROT_WRITE` / `!PROT_EXEC` restrictions without
                // setting `MappingOptions::ANONYMOUS`.
                state.private_mmaps_in_progress += 1;
                None
            };

            (
                MappingName::Ashmem(state.name.as_bytes().into()),
                shared_memory,
                allow_write,
                allow_exec,
            )
        };

        let result = (|| {
            let mm = current_task.mm()?;
            let Some(shared_memory) = shared_memory else {
                if !allow_write {
                    mapping_options |= MappingOptions::NO_MAY_WRITE;
                }
                if !allow_exec {
                    mapping_options |= MappingOptions::NO_MAY_EXEC;
                }
                return mm.map_anonymous(addr, length, prot_flags, mapping_options, name);
            };
            // Strip rights disallowed by the protection mask or open/mount mode so the mapping
            // cannot later gain them via `mprotect()`.
            let mut rights_to_strip = zx::Rights::empty();
            if !allow_write {
                rights_to_strip |= zx::Rights::WRITE | zx::Rights::RESIZE;
            }
            if !allow_exec {
                rights_to_strip |= zx::Rights::EXECUTE;
            }
            let memory = if rights_to_strip.is_empty() {
                shared_memory
            } else {
                let rights = shared_memory.get_rights() - rights_to_strip;
                Arc::new(shared_memory.duplicate_handle(rights).map_err(|_| errno!(ENOMEM))?)
            };
            mm.map_memory(addr, memory, memory_offset, length, prot_flags, mapping_options, name)
        })();

        let mut state = self.state.lock();
        if is_shared {
            state.shared_mmaps_in_progress -= 1;
            if result.is_ok() {
                state.is_mapped = true;
                state.is_shared_mapped = true;
            } else if !state.is_shared_mapped && state.shared_mmaps_in_progress == 0 {
                // No `MAP_SHARED` succeeded or is still in progress: drop the speculative VMO
                // (even if a `MAP_PRIVATE` mapping already exists or succeeded concurrently).
                state.memory = None;
            }
        } else {
            state.private_mmaps_in_progress -= 1;
            if result.is_ok() {
                state.is_mapped = true;
            }
        }
        result
    }

    fn ioctl(
        &self,
        _file: &FileObject,
        current_task: &CurrentTask,
        request: u32,
        arg: SyscallArg,
    ) -> Result<SyscallResult, Errno> {
        match request {
            ASHMEM_SET_SIZE => {
                let mut state = self.state.lock();

                if state.is_mapped_or_mapping() {
                    return error!(EINVAL);
                }
                state.size = arg.into();
                Ok(SUCCESS)
            }
            ASHMEM_GET_SIZE => Ok(self.state.lock().size.into()),
            ASHMEM_SET_NAME => {
                let mut state = self.state.lock();

                if state.is_mapped_or_mapping() {
                    return error!(EINVAL);
                }
                let name = current_task
                    .read_c_string_to_vec(UserCString::from(arg), ASHMEM_NAME_LEN as usize)?;
                state.name = CString::new(name).map_err(|_| errno!(EINVAL))?;
                Ok(SUCCESS)
            }
            ASHMEM_GET_NAME => {
                let state = self.state.lock();
                current_task.write_memory(arg.into(), state.name.as_bytes_with_nul())?;
                Ok(SUCCESS)
            }
            ASHMEM_SET_PROT_MASK => {
                let mut prot_flags =
                    ProtectionFlags::from_access_bits(arg.into()).ok_or_else(|| errno!(EINVAL))?;
                let read_implies_exec =
                    current_task.read().personality.contains(PersonalityFlags::READ_IMPLIES_EXEC);
                let mut state = self.state.lock();

                // Do not allow protections to be increased
                if !state.prot_flags.contains(prot_flags) {
                    return error!(EINVAL);
                }

                // With `READ_IMPLIES_EXEC`, `PROT_READ` implies `PROT_EXEC` (see personality(2)),
                // so that the region can be mapped with `PROT_READ`. This is the only case in
                // which the protections of the region can be increased.
                if read_implies_exec && prot_flags.contains(ProtectionFlags::READ) {
                    prot_flags |= ProtectionFlags::EXEC;
                }

                state.prot_flags = prot_flags;
                Ok(SUCCESS)
            }
            ASHMEM_GET_PROT_MASK => Ok(self.state.lock().prot_flags.bits().into()),
            ASHMEM_PIN | ASHMEM_UNPIN | ASHMEM_GET_PIN_STATUS => {
                let mut state = self.state.lock();

                if !state.is_mapped {
                    return error!(EINVAL);
                }

                let user_ref = UserRef::<ashmem_pin>::new(arg.into());
                let pin = current_task.read_object(user_ref)?;
                let (lo, hi) =
                    (pin.offset, pin.offset.checked_add(pin.len).ok_or_else(|| errno!(EFAULT))?);

                // Bounds check
                if (lo as usize) >= state.size || (hi as usize) > state.size {
                    return error!(EINVAL);
                }

                // Aligned to page size
                if (lo as u64) % *PAGE_SIZE != 0 || (hi as u64) % *PAGE_SIZE != 0 {
                    return error!(EINVAL);
                }

                match request {
                    ASHMEM_PIN => {
                        for is_purged in state.unpinned.remove(lo..hi).iter() {
                            if *is_purged {
                                return Ok(ASHMEM_WAS_PURGED.into());
                            }
                        }

                        return Ok(ASHMEM_NOT_PURGED.into());
                    }
                    ASHMEM_UNPIN => {
                        // This method has must_use but we don't actually need to do any explicit
                        // cleanup.
                        let _ = state.unpinned.insert(lo..hi, false);
                        return Ok(ASHMEM_IS_UNPINNED.into());
                    }
                    ASHMEM_GET_PIN_STATUS => {
                        let mut intervals = state.unpinned.range(lo..hi);
                        return match intervals.next() {
                            Some(_) => Ok(ASHMEM_IS_UNPINNED.into()),
                            None => Ok(ASHMEM_IS_PINNED.into()),
                        };
                    }
                    _ => unreachable!(),
                }
            }
            ASHMEM_PURGE_ALL_CACHES => {
                let mut state = self.state.lock();
                if !state.is_mapped {
                    return error!(EINVAL);
                }

                if state.unpinned.is_empty() {
                    return Ok(ASHMEM_IS_PINNED.into());
                }
                let memory = state.memory.clone();
                let unpinned: Vec<_> = state.unpinned.iter().map(|(k, _)| k.clone()).collect();
                for range in unpinned.into_iter() {
                    if let Some(ref memory) = memory {
                        let (lo, hi) = (range.start as u64, range.end as u64);
                        memory.op_range(zx::VmoOp::ZERO, lo, hi - lo).unwrap_or(());
                    }

                    // This method has must_use but we don't actually need to do any explicit
                    // cleanup.
                    let _ = state.unpinned.insert(range, true);
                }
                return Ok(ASHMEM_IS_UNPINNED.into());
            }
            uapi::ASHMEM_GET_FILE_ID => {
                let state = self.state.lock();
                current_task.write_object(arg.into(), &(state.id))?;
                Ok(SUCCESS)
            }
            _ => error!(ENOTTY),
        }
    }
}
